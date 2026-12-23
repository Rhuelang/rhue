//! Which chunks passed the verifier in this VM, for `unsafe-dispatch`. Checking
//! one again on every run costs more than running it when it's small.
//!
//! The `verified` flag on a [`Proto`] can't be trusted for this, a host can
//! verify one, change its code through `Rc::get_mut` and run it. Holding a
//! [`Weak`] closes that: `get_mut` fails while there is one, and
//! `Rc::make_mut` and `Rc::try_unwrap` move the prototype to a new allocation,
//! which isn't in here. A nested prototype only has its parent's `Rc` to go
//! through, so the chunk covers it too.

use std::collections::hash_map::Entry;
use std::rc::{Rc, Weak};

use rhue_bytecode::Proto;

use crate::hash::FxHashMap;

/// How many chunks get remembered before looking for dropped ones.
const SWEEP_AT: usize = 64;

#[derive(Default)]
pub(crate) struct Checked {
    /// By address. The `Weak` keeps the allocation, so nothing else can turn up
    /// at the same one.
    seen: FxHashMap<*const Proto, Weak<Proto>>,
    sweep_at: usize,
}

impl Checked {
    /// Panics if `proto` doesn't pass.
    pub(crate) fn check(&mut self, proto: &Rc<Proto>) {
        if let Entry::Vacant(e) = self.seen.entry(Rc::as_ptr(proto)) {
            if let Err(e) = rhue_bytecode::verify(proto) {
                panic!("{e}");
            }
            e.insert(Rc::downgrade(proto));
            if self.seen.len() > self.sweep_at {
                self.sweep();
            }
        }
    }

    // a dropped chunk's allocation can't go until its `Weak` does
    #[cold]
    fn sweep(&mut self) {
        self.seen.retain(|_, p| p.strong_count() > 0);
        self.sweep_at = SWEEP_AT.max(self.seen.len() * 2);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.seen.len()
    }
}
