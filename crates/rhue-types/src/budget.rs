//! How much work one check gets to do. Types share a lot (`{ a = t, b = t }`
//! holds `t` once), and anything that walks one as if it didn't takes twice as
//! long per level. The walks that matter remember where they've been, and this
//! is for the ones nobody's thought of: a script can't hang its host by being
//! hard to check, it gets an error.
//!
//! It counts steps instead of time, so the same script always gets the same
//! answer.

use std::cell::Cell;

/// What any chunk gets, however short.
const BASE: u64 = 4_000_000;

/// And this much more per byte of source.
const PER_BYTE: u64 = 100;

thread_local! {
    // a thread local since the walks that count are on types, and those don't
    // all have a checker to hand
    static LEFT: Cell<u64> = const { Cell::new(u64::MAX) };
}

/// Limits the work on this thread until it's dropped. Outside of one there's no
/// limit.
pub(crate) struct Budget {
    outer: u64,
}

impl Budget {
    pub(crate) fn for_source(bytes: u32) -> Self {
        Budget {
            outer: LEFT.replace(BASE + PER_BYTE * u64::from(bytes)),
        }
    }
}

impl Drop for Budget {
    fn drop(&mut self) {
        LEFT.set(self.outer);
    }
}

/// Counts one step. `false` means there's nothing left, and whoever asked
/// should give the laziest answer that isn't an error.
pub(crate) fn step() -> bool {
    match LEFT.get() {
        0 => false,
        u64::MAX => true,
        n => {
            LEFT.set(n - 1);
            true
        }
    }
}

/// Counts going over `n` things that are quick to go over, 16 to a step.
pub(crate) fn scan(n: usize) {
    let left = LEFT.get();
    if left != u64::MAX {
        LEFT.set(left.saturating_sub(n as u64 / 16));
    }
}

pub(crate) fn spent() -> bool {
    LEFT.get() == 0
}

/// Runs `f` with room on the stack. Types nest up to
/// [`MAX_DEPTH`](crate::types::MAX_DEPTH) and an alias can have as much again
/// behind it, so everything that recurses into them goes through here.
pub(crate) fn grow<R>(f: impl FnOnce() -> R) -> R {
    stacker::maybe_grow(64 * 1024, 1024 * 1024, f)
}
