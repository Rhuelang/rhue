//! `math.random` and its seeds.
//!
//! Every environment has a generator of its own, so a script that seeds one
//! doesn't change the numbers anybody else gets. The engine's globals have one
//! too, and the seeds of new environments come from its seed (not its numbers,
//! making an environment doesn't change those).

use std::rc::Rc;

use crate::hash::FxHashMap;
use crate::{NativeCtx, TableRef, Vm};

const FIRST_SEED: u64 = 0x2545_F491_4F6C_DD1D;
const GOLDEN: u64 = 0x9E37_79B9_7F4A_7C15;

/// xorshift64*. Small, fast, deterministic per seed. Not cryptographic.
#[derive(Debug, Clone, Copy)]
struct Generator(u64);

impl Generator {
    fn seeded(seed: f64) -> Self {
        // all zeros would stay that way
        Generator((seed.to_bits() ^ GOLDEN) | 1)
    }

    /// From 0 up to 1, 1 not included.
    fn next(&mut self) -> f64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// Everyone's generators.
#[derive(Debug)]
pub(crate) struct Generators {
    engine: Generator,
    /// What the engine's got seeded with, and how many environments got a seed
    /// out of it.
    seed: u64,
    made: u64,
    /// For calls that don't come from any script. A script can hand
    /// `math.randomseed` itself to the host as a callback, and nothing says
    /// whose it was by the time it runs.
    nobody: Generator,
    /// By globals table. Holds nothing alive, same as the heap's `env_names`.
    envs: FxHashMap<TableRef, Generator>,
}

impl Default for Generators {
    fn default() -> Self {
        Generators {
            engine: Generator(FIRST_SEED),
            seed: FIRST_SEED,
            made: 0,
            nobody: Generator(FIRST_SEED),
            envs: FxHashMap::default(),
        }
    }
}

impl Generators {
    /// The next seed for an environment, splitmix64 over the engine's.
    fn derive(seed: u64, made: &mut u64) -> Generator {
        *made += 1;
        let mut z = seed.wrapping_add(made.wrapping_mul(GOLDEN));
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        Generator((z ^ (z >> 31)) | 1)
    }

    fn of_env(&mut self, env: TableRef) -> &mut Generator {
        let (seed, made) = (self.seed, &mut self.made);
        self.envs
            .entry(env)
            .or_insert_with(|| Self::derive(seed, made))
    }

    /// Forgets the ones whose environment died.
    pub(crate) fn keep(&mut self, alive: impl Fn(TableRef) -> bool) {
        self.envs.retain(|&env, _| alive(env));
    }
}

/// Whose generator a call uses.
#[derive(Clone, Copy)]
enum Whose {
    Engine,
    Env(TableRef),
    Nobody,
}

impl From<Option<TableRef>> for Whose {
    fn from(env: Option<TableRef>) -> Self {
        env.map_or(Whose::Engine, Whose::Env)
    }
}

fn whose(ctx: &NativeCtx<'_>) -> Whose {
    match &ctx.caller {
        Some(f) => f.cl.env.into(),
        None => ctx.vm.script_behind(),
    }
}

impl Vm {
    /// Gives the environment whose globals are `env` its random numbers. One
    /// that never got any does on its first `math.random`.
    pub fn seed_env(&mut self, env: TableRef) {
        self.heap.random.of_env(env);
    }

    /// The innermost script function, looking past this thread into the ones
    /// that resumed it. `coroutine.wrap(math.randomseed)(1)` has no script in
    /// its own thread.
    #[cold]
    #[inline(never)]
    fn script_behind(&self) -> Whose {
        let outer = self.resumers.iter().rev();
        std::iter::once(&self.frames)
            .chain(outer.map(|&t| &self.heap.thread(t).state.frames))
            .flat_map(|frames| frames.iter().rev())
            .find(|f| !Rc::ptr_eq(&f.cl, &self.placeholder))
            .map_or(Whose::Nobody, |f| f.cl.env.into())
    }
}

/// The calling script's next number, from 0 up to 1.
pub(crate) fn next(ctx: &mut NativeCtx<'_>) -> f64 {
    let whose = whose(ctx);
    let all = &mut ctx.vm.heap.random;
    match whose {
        Whose::Engine => &mut all.engine,
        Whose::Env(env) => all.of_env(env),
        Whose::Nobody => &mut all.nobody,
    }
    .next()
}

/// `math.randomseed`, for the calling script's numbers only.
pub(crate) fn seed(ctx: &mut NativeCtx<'_>, seed: f64) {
    let whose = whose(ctx);
    let all = &mut ctx.vm.heap.random;
    let new = Generator::seeded(seed);
    match whose {
        Whose::Engine => {
            all.engine = new;
            all.seed = new.0;
            all.made = 0;
        }
        Whose::Env(env) => *all.of_env(env) = new,
        Whose::Nobody => all.nobody = new,
    }
}

#[cfg(test)]
mod tests {
    use crate::{Heap, Table, Value, heap::GcRoot};

    #[test]
    fn environments_take_their_numbers_with_them() {
        let mut h = Heap::new();
        let kept = h.alloc_table(Table::default());
        let gone = h.alloc_table(Table::default());
        let first = *h.random.of_env(kept);
        assert_ne!(first.0, h.random.of_env(gone).0);
        h.collect([GcRoot::Value(Value::Table(kept))]);
        assert_eq!(h.random.envs.keys().collect::<Vec<_>>(), [&kept]);
        assert_eq!(h.random.of_env(kept).0, first.0);
    }
}
