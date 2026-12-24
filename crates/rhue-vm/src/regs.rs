//! The dispatch loop's handle on the running frame's registers.
//!
//! With the `unsafe-dispatch` feature this is one of the two bits of `unsafe`
//! in Rhue (the other is the instruction fetch in `dispatch`). Without it
//! there's no [`Regs`], the loop holds on to the borrow from [`window`].
//!
//! Every instruction reads and writes registers, and taking them as
//! `&mut self.stack[base..base + REG_WINDOW]` each time costs two bounds checks
//! plus reloading `base`, the stack's length and `self` (about 15% of `fib`).
//! [`Regs`] does the bounds check once, when the loop picks up a frame, and
//! keeps a pointer after that.
//!
//! The checked loop does the same with a plain `&mut`, taken again at the same
//! spots. The borrow checker catches a missed one there.
//!
//! [`Regs`] stays valid as long as nothing reallocates or writes the stack through
//! `self.stack` between taking it and using it. The loop takes a new one
//! whenever that might have happened: on every frame switch, and after every
//! helper call or direct stack write that comes back into the same frame.
//! Debug builds check on every instruction that the stack hasn't moved, so the
//! test suite and the fuzzers catch a missed refresh.

use crate::{REG_WINDOW, Value};

/// A pointer to the running frame's register window. See the module docs for
/// when it has to be taken again.
#[cfg(feature = "unsafe-dispatch")]
#[derive(Clone, Copy)]
pub(crate) struct Regs {
    at: *mut Value,
    #[cfg(debug_assertions)]
    stack: *const Value,
}

#[cfg(feature = "unsafe-dispatch")]
impl Regs {
    /// The window starting at `base`. Panics if the stack is too short for it,
    /// which `frame_setup` makes sure never happens under a live frame.
    #[inline(always)]
    pub(crate) fn new(stack: &mut Vec<Value>, base: usize) -> Regs {
        assert!(
            stack.len() >= base + REG_WINDOW,
            "the register window is REG_WINDOW long"
        );
        Regs {
            // `as_mut_ptr` doesn't make a reference to the elements, so it
            // doesn't invalidate pointers taken before
            at: stack.as_mut_ptr().wrapping_add(base),
            #[cfg(debug_assertions)]
            stack: stack.as_ptr(),
        }
    }

    /// The registers, as the array they always were.
    ///
    /// Takes `self` by value and hands back whatever lifetime the caller asks
    /// for, since the reference points into the stack and was never tied to
    /// the `Regs` (it's just a copied pointer).
    ///
    /// # Safety
    ///
    /// No write to the stack through anything but this window, and nothing
    /// that could reallocate it, since this `Regs` was made. And the returned
    /// reference has to be gone before anything else touches the stack.
    #[inline(always)]
    #[allow(unsafe_code)]
    pub(crate) unsafe fn window<'a>(self) -> &'a mut [Value; REG_WINDOW] {
        // SAFETY: `new` checked the stack had REG_WINDOW slots from `at`, the
        // caller promises it hasn't moved or been written around us since, and
        // that this is the only reference into it while it lives
        unsafe { &mut *self.at.cast::<[Value; REG_WINDOW]>() }
    }

    /// Debug builds: panics if the stack moved since this was made, which
    /// means the loop missed taking a new one.
    #[cfg(debug_assertions)]
    #[inline(always)]
    pub(crate) fn check(&self, stack: &[Value], base: usize) {
        assert!(
            std::ptr::eq(stack.as_ptr(), self.stack) && stack.len() >= base + REG_WINDOW,
            "the stack moved under a register window (a missed refresh in dispatch)"
        );
    }
}

// ─ Checked ───────────────────────────────────────────────────────────────────
/// The registers from `base`, bounds checked.
#[cfg(not(feature = "unsafe-dispatch"))]
#[inline(always)]
pub(crate) fn window(stack: &mut [Value], base: usize) -> &mut [Value; REG_WINDOW] {
    (&mut stack[base..base + REG_WINDOW])
        .try_into()
        .expect("the register window is REG_WINDOW long")
}
