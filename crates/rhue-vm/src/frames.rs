//! A thread's calls in progress.
//!
//! The list keeps the frames of finished calls past its live end, and the next
//! call at that depth uses them again. So a call swaps the running frame with
//! the one there, a return swaps it back, and neither moves or allocates
//! anything bigger than a pointer.

use std::ops::Deref;
use std::rc::Rc;

use crate::{ALL_RESULTS, After, FnRef, Frame, FrameData, LuaClosure};

/// The biggest `...` buffer a spare frame holds on to.
const KEPT_VARARGS: usize = 32;

/// The waiting frames, outermost first. Reads like a slice of them, the spare
/// ones don't show.
#[derive(Default)]
pub(crate) struct Frames {
    /// Waiting frames up to `live`, spare ones after. A spare has nothing
    /// special set on it (see [`FrameData::reset`]), but it still has its `cl`,
    /// so calling the same function again doesn't touch the refcount.
    slots: Vec<Frame>,
    /// A `u32` (depth is capped) so it doesn't get moved together with the
    /// list's length, see [`swap`](Self::swap).
    live: u32,
}

impl Deref for Frames {
    type Target = [Frame];

    #[inline(always)]
    fn deref(&self) -> &[Frame] {
        &self.slots[..self.len()]
    }
}

impl Frames {
    /// Trades lists with a parked thread. One field at a time: `live` and the
    /// list's length were only just written, and the CPU has to wait on that to
    /// move them as one.
    #[inline]
    pub(crate) fn swap(&mut self, other: &mut Frames) {
        std::mem::swap(&mut self.live, &mut other.live);
        std::mem::swap(&mut self.slots, &mut other.slots);
    }

    /// How many frames are waiting (the slice's `len`, without slicing).
    #[inline(always)]
    pub(crate) fn len(&self) -> usize {
        self.live as usize
    }

    /// `f` waits, and `new` runs in its place.
    #[inline]
    pub(crate) fn enter(&mut self, f: &mut Frame, new: Frame) {
        self.push(std::mem::replace(f, new));
    }

    /// The spare frame a call from here would use, if there is one.
    #[inline(always)]
    pub(crate) fn next(&mut self) -> Option<&mut Frame> {
        self.slots.get_mut(self.live as usize)
    }

    /// `f` waits, and the frame [`next`](Self::next) gave runs in its place.
    #[inline(always)]
    pub(crate) fn enter_next(&mut self, f: &mut Frame) {
        std::mem::swap(f, &mut self.slots[self.live as usize]);
        self.live += 1;
    }

    /// Back to the frame that waited last. `f` becomes a spare.
    #[inline]
    pub(crate) fn leave(&mut self, f: &mut Frame) {
        f.reset();
        self.leave_plain(f);
    }

    /// [`leave`](Self::leave) for a frame that has nothing to reset.
    #[inline(always)]
    pub(crate) fn leave_plain(&mut self, f: &mut Frame) {
        debug_assert!(f.is_blank(), "a spare frame with something left on it");
        // (wrapping, the index catches it)
        self.live = self.live.wrapping_sub(1);
        std::mem::swap(f, &mut self.slots[self.live as usize]);
    }

    pub(crate) fn push(&mut self, f: Frame) {
        match self.slots.get_mut(self.live as usize) {
            Some(slot) => {
                let spare = std::mem::replace(slot, f);
                self.slots.push(spare);
            }
            None => self.slots.push(f),
        }
        self.live += 1;
    }

    pub(crate) fn pop(&mut self) -> Option<Frame> {
        self.live = self.live.checked_sub(1)?;
        Some(self.slots.swap_remove(self.live as usize))
    }

    /// [`next`](Self::next) holding `closure`, made if there isn't one.
    #[inline]
    pub(crate) fn next_for(&mut self, closure: FnRef, cl: &Rc<LuaClosure>) -> &mut Frame {
        if self.slots.len() == self.len() {
            self.slots.push(Frame::blank(closure, cl));
        }
        let spare = &mut self.slots[self.live as usize];
        if !Rc::ptr_eq(&spare.cl, cl) {
            set_closure(spare, cl);
        }
        spare.closure = closure;
        spare.pc = 0;
        spare.plain = false;
        spare
    }

    /// A frame at the start of `callee`, out of the list (the last spare, or a
    /// new one). The rest is up to the caller.
    #[inline]
    pub(crate) fn take(&mut self, callee: FnRef, cl: &Rc<LuaClosure>) -> Frame {
        let mut f = if self.slots.len() > self.len()
            && let Some(mut spare) = self.slots.pop()
        {
            if !Rc::ptr_eq(&spare.cl, cl) {
                set_closure(&mut spare, cl);
            }
            spare
        } else {
            Frame::blank(callee, cl)
        };
        f.closure = callee;
        f.pc = 0;
        f.plain = false;
        f
    }

    /// Keeps a finished frame that isn't in the list.
    #[inline]
    pub(crate) fn keep(&mut self, mut f: Frame) {
        f.reset();
        self.slots.push(f);
    }

    /// Drops every waiting frame past the first `len`, and the spares.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "it's under `live`, a `u32`"
    )]
    pub(crate) fn truncate(&mut self, len: usize) {
        if len < self.len() {
            self.slots.truncate(len);
            self.live = len as u32;
        }
        self.drop_spares();
    }

    /// Drops every waiting frame. The spares stay if nothing was waiting.
    pub(crate) fn clear(&mut self) {
        if self.live > 0 {
            self.truncate(0);
        }
    }

    /// Makes the list small enough to sit around in a parked thread: a few
    /// spares at most, holding `blank` and not somebody's closure or a `...`
    /// buffer.
    #[inline]
    pub(crate) fn trim_spares(&mut self, blank: &Rc<LuaClosure>) {
        if self.slots.len() == self.len() {
            return;
        }
        self.slots.truncate(self.len() + 4);
        let live = self.len();
        for spare in &mut self.slots[live..] {
            spare.varargs = Vec::new();
            if !Rc::ptr_eq(&spare.cl, blank) {
                set_closure(spare, blank);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn spares(&self) -> usize {
        self.slots.len() - self.len()
    }

    /// Drops the spares, they hold on to closures the collector might want.
    pub(crate) fn drop_spares(&mut self) {
        self.slots.truncate(self.len());
    }
}

impl Frame {
    #[cold]
    #[inline(never)]
    fn blank(closure: FnRef, cl: &Rc<LuaClosure>) -> Frame {
        Frame(Box::new(FrameData {
            closure,
            cl: cl.clone(),
            pc: 0,
            base: 0,
            varargs: Vec::new(),
            ret_to: 0,
            ret_want: 0,
            protected: false,
            xpcall: false,
            after: After::Nothing,
            call_reported: false,
            plain: false,
            trail: None,
        }))
    }
}

impl FrameData {
    /// Sets up a call whose callee sits at `func_slot`, on top of what
    /// [`Frames::take`] and [`Frames::next_for`] did.
    #[inline]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "stack slots stay far under u32, the stack is capped"
    )]
    pub(crate) fn start(&mut self, func_slot: usize, want: Option<usize>) {
        self.base = (func_slot + 1) as u32;
        self.ret_to = func_slot as u32;
        self.ret_want = want.map_or(ALL_RESULTS, |w| w as u32);
    }

    /// Whether there's nothing on it that a plain call wouldn't overwrite.
    fn is_blank(&self) -> bool {
        self.varargs.is_empty()
            && self.trail.is_none()
            && !self.protected
            && !self.xpcall
            && self.after == After::Nothing
            && !self.call_reported
    }

    /// Clears what a plain call doesn't set.
    #[inline]
    pub(crate) fn reset(&mut self) {
        self.varargs.clear();
        if self.varargs.capacity() > KEPT_VARARGS {
            self.varargs = Vec::new();
        }
        self.trail = None;
        self.protected = false;
        self.xpcall = false;
        self.after = After::Nothing;
        self.call_reported = false;
    }
}

impl Frame {
    /// Back to the start of `callee`, for a finished frame that never went into
    /// the list.
    #[inline]
    pub(crate) fn reuse(&mut self, callee: FnRef, cl: &Rc<LuaClosure>) {
        debug_assert!(
            self.is_blank(),
            "a finished frame with something left on it"
        );
        // a hot reload or a tail call left it with another one
        if !Rc::ptr_eq(&self.cl, cl) {
            set_closure(self, cl);
        }
        self.closure = callee;
        self.pc = 0;
        self.plain = false;
    }
}

/// Points a spare frame at another closure. Out of line, it's rare in recursion
/// and dropping the old one is a lot of code for the dispatch loop.
#[inline(never)]
pub(crate) fn set_closure(spare: &mut Frame, cl: &Rc<LuaClosure>) {
    spare.cl = cl.clone();
}
