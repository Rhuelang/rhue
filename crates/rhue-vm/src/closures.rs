//! Parts of collected closures, for new ones to use. Making one takes up to
//! three allocations (the closure, its list of upvalues and a cell for each
//! variable), and a script that makes lots of callbacks would spend most of
//! that time in `malloc` and `free`.

use std::cell::Cell;
use std::rc::Rc;

use rhue_bytecode::Proto;

use crate::heap::{Constants, LuaClosure, UpvalRef, Upvalue};

/// Lists longer than this don't get kept.
const MAX_LEN: usize = 4;

/// How many cells the kept lists of each length have between them. If
/// everything's full it's a bit over 1 MB.
const CELLS: usize = 4096;

/// How many empty closures get kept.
const SHELLS: usize = 4096;

#[derive(Debug, Default)]
pub struct SpareClosures {
    /// By length, starting at 1. Their cells come along, holding whatever they
    /// did last.
    lists: [Vec<Rc<[UpvalRef]>>; MAX_LEN],
    /// Only `Blank`'s fields in these, so they don't keep any code around.
    shells: Vec<Rc<LuaClosure>>,
    blank: Blank,
}

/// What an empty closure points at.
#[derive(Debug, Default)]
struct Blank {
    proto: Rc<Proto>,
    upvalues: Rc<[UpvalRef]>,
    tree: Rc<Constants>,
}

impl SpareClosures {
    /// A list of `len` upvalues to overwrite (see [`reuse_cell`]).
    #[inline]
    pub fn list(&mut self, len: usize) -> Option<Rc<[UpvalRef]>> {
        self.lists.get_mut(len.checked_sub(1)?)?.pop()
    }

    #[inline]
    pub fn closure(&mut self, c: LuaClosure) -> Rc<LuaClosure> {
        if let Some(mut rc) = self.shells.pop()
            && let Some(shell) = Rc::get_mut(&mut rc)
        {
            *shell = c;
            return rc;
        }
        Rc::new(c)
    }

    #[cfg(test)]
    pub fn kept(&self) -> ([usize; MAX_LEN], usize) {
        (self.lists.each_ref().map(Vec::len), self.shells.len())
    }

    /// Keeps what it can of a closure that got collected. A call can still be
    /// running it after a reload, then there's nothing to take.
    pub fn give(&mut self, rc: &mut Rc<LuaClosure>) {
        let Some(c) = Rc::get_mut(rc) else {
            return;
        };
        let len = c.upvalues.len();
        if let Some(kept) = len.checked_sub(1).and_then(|i| self.lists.get_mut(i))
            && kept.len() < CELLS / len
        {
            let mut list = std::mem::replace(&mut c.upvalues, self.blank.upvalues.clone());
            if Rc::get_mut(&mut list).is_some() {
                kept.push(list);
            }
        }
        if self.shells.len() < SHELLS {
            *c = LuaClosure {
                proto: self.blank.proto.clone(),
                upvalues: self.blank.upvalues.clone(),
                constants: self.blank.tree.values.clone(),
                tree: self.blank.tree.clone(),
                env: None,
                main: false,
            };
            self.shells.push(rc.clone());
        }
    }
}

/// Puts `u` in a cell of its own at `slot`, the one that's there if no other
/// closure has it.
#[inline]
pub fn reuse_cell(slot: &mut UpvalRef, u: Upvalue) {
    match Rc::get_mut(slot) {
        Some(cell) => cell.set(u),
        None => *slot = Rc::new(Cell::new(u)),
    }
}
