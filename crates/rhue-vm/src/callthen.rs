//! `call_then`: a native hands the VM a function to call and what to do with
//! its results, instead of calling it nested. When a script called the native
//! straight from its dispatch loop, the call gets a frame in that same loop
//! (flagged [`After::Then`]) and the continuation waits in the thread's `thens` until
//! the frame returns, so the callee can yield like anything else the script
//! calls. Its results then go through the continuation, and what that returns
//! lands where the native's results would have.

use smallvec::smallvec;

use crate::coroutine::{Catch, Parked, Pending};
use crate::heap::Function;
use crate::meta::MetaDest;
use crate::{After, CallThen, Frame, NativeError, Rets, SPENT_THEN, ThenWait, Thrown, Value, Vm};

impl Vm {
    /// The running thread's waiting continuations.
    pub(crate) fn thens(&mut self) -> &mut Vec<ThenWait> {
        &mut self.heap.thread_state_mut(self.current).thens
    }

    /// Makes the call a native's `call_then` asked for, the native's results
    /// going to `dest`.
    #[cold]
    #[inline(never)]
    pub(crate) fn call_then(
        &mut self,
        f: &mut Frame,
        pc: usize,
        ct: Box<CallThen>,
        dest: Parked,
        top: &mut usize,
    ) -> Result<(), Thrown> {
        self.call_then_to(f, pc, ct, dest, None, top)
    }

    fn call_then_to(
        &mut self,
        f: &mut Frame,
        pc: usize,
        ct: Box<CallThen>,
        dest: Parked,
        meta: Option<MetaDest>,
        top: &mut usize,
    ) -> Result<(), Thrown> {
        let (func, args, then) = ct.take();
        let Some(then) = then else {
            return Err(self.throw(f, pc, SPENT_THEN.into()));
        };
        // above the native's own slot, where `xpcall`'s handler waits
        let slot = dest.slot + 1;
        if !self.ensure_stack(slot + 1 + args.len()) {
            return Err(self.throw(f, pc, "stack overflow".into()));
        }
        self.stack[slot] = func;
        self.stack[slot + 1..slot + 1 + args.len()].copy_from_slice(&args);
        let nargs = self
            .resolve_call(slot, args.len())
            .map_err(|m| self.throw(f, pc, m))?;
        if let Value::Function(r) = self.stack[slot]
            && matches!(self.heap.function(r), Function::Lua(_))
        {
            let mut frame = self
                .enter_lua(r, slot, nargs, None, false, false)
                .map_err(|m| self.throw(f, pc, m))?;
            frame.after = After::Then;
            self.frames.push(std::mem::replace(f, frame));
            let depth = self.frames.len();
            self.thens().push(ThenWait {
                then,
                dest,
                meta,
                depth,
            });
            return Ok(());
        }
        // a native (or a special) runs nested, to the end
        let placeholder = self.placeholder_frame(f.closure);
        self.frames.push(std::mem::replace(f, placeholder));
        let result = self.invoke_at(slot, nargs, false);
        *f = self.frames.pop().expect("the native's caller");
        let wait = ThenWait {
            then,
            dest,
            meta,
            depth: 0,
        };
        match result {
            Ok(values) => self.finish_then(f, pc, wait, &values, top),
            Err(t) if dest.catch == Catch::None || !t.catchable => Err(t),
            Err(t) => self.catch_then(f, dest, t, top),
        }
    }

    /// A `call_then` frame returned (its results at `ret_to..top`, `f` its
    /// caller again), so its continuation runs.
    pub(crate) fn then_returned(
        &mut self,
        f: &mut Frame,
        ret_to: usize,
        top: &mut usize,
    ) -> Result<(), Thrown> {
        let values = Rets::from_slice(&self.stack[ret_to..*top]);
        let wait = self
            .thens()
            .pop()
            .expect("a call_then frame's continuation");
        // the caller picks up after the call
        let pc = f.pc().saturating_sub(1);
        self.finish_then(f, pc, wait, &values, top)
    }

    /// Runs the continuation and puts what it returns where the native's
    /// results go.
    fn finish_then(
        &mut self,
        f: &mut Frame,
        pc: usize,
        wait: ThenWait,
        values: &[Value],
        top: &mut usize,
    ) -> Result<(), Thrown> {
        let ThenWait {
            then, dest, meta, ..
        } = wait;
        let result = self.run_then(then, values, Some(&mut *f));
        let thrown = match result {
            Ok(mut results) => {
                if dest.catch != Catch::None {
                    results.insert(0, Value::Bool(true));
                }
                let end = self.place_results(dest.slot, &results, dest.want);
                match meta {
                    None if dest.want.is_none() => *top = end,
                    None | Some(MetaDest::Discard) => {}
                    Some(MetaDest::Reg(r)) => self.stack[r] = self.stack[dest.slot],
                    Some(MetaDest::Cond(expect)) => {
                        let result = self.stack[dest.slot].is_truthy();
                        self.finish_cond(f, result, expect)?;
                    }
                }
                return Ok(());
            }
            Err(NativeError::CallThen(ct)) => {
                return self.call_then_to(f, pc, ct, dest, meta, top);
            }
            Err(NativeError::Yield(values)) if meta.is_none() => match self.check_yield() {
                Ok(()) => {
                    self.yielded = values;
                    self.yield_dest = Some(Pending::Call(dest));
                    return Err(Thrown::yield_signal());
                }
                Err(m) => {
                    self.stop_at_pause(f, pc)?;
                    self.throw(f, pc, m)
                }
            },
            Err(e) if dest.catch == Catch::None => self.native_throw(f, pc, e),
            // like a native `pcall` called, so `error("x")` gets no position
            Err(e) => {
                let error = self.error_at(f, pc, String::new());
                self.raise(error, e, 1)
            }
        };
        if dest.catch == Catch::None || !thrown.catchable {
            return Err(thrown);
        }
        self.catch_then(f, dest, thrown, top)
    }

    /// An error reached a `call_then` that `pcall` or `xpcall` sits around:
    /// their `false` and the error (or the handler's results) go where the
    /// native's results would have.
    pub(crate) fn catch_then(
        &mut self,
        f: &mut Frame,
        dest: Parked,
        thrown: Thrown,
        top: &mut usize,
    ) -> Result<(), Thrown> {
        let values = if dest.catch == Catch::Xpcall {
            let handler = self.stack[dest.slot];
            self.run_handler(f, handler, thrown.value)?
        } else {
            smallvec![Value::Bool(false), thrown.value]
        };
        let end = self.place_results(dest.slot, &values, dest.want);
        if dest.want.is_none() {
            *top = end;
        }
        Ok(())
    }

    /// Makes a `call_then` nested, for a native the host or another native
    /// called (nothing to wait on a frame for it).
    #[cold]
    pub(crate) fn settle_here(&mut self, ct: CallThen) -> Result<Rets, Thrown> {
        let mut ct = ct;
        loop {
            let (func, args, then) = ct.take();
            let Some(then) = then else {
                return Err(self.throw_here(SPENT_THEN.into()));
            };
            let values = self.invoke(func, &args, false)?;
            match self.run_then(then, &values, None) {
                Err(NativeError::CallThen(next)) => ct = *next,
                r => return r.map_err(|e| self.native_throw_here(e)),
            }
        }
    }

    /// The same for a native a script reached without calling it (a property
    /// getter or setter), whose result is needed right away.
    #[cold]
    pub(crate) fn settle_from(
        &mut self,
        f: &mut Frame,
        pc: usize,
        ct: CallThen,
    ) -> Result<Rets, Thrown> {
        let mut ct = ct;
        loop {
            let (func, args, then) = ct.take();
            let Some(then) = then else {
                return Err(self.throw(f, pc, SPENT_THEN.into()));
            };
            let placeholder = self.placeholder_frame(f.closure);
            self.frames.push(std::mem::replace(f, placeholder));
            let values = self.invoke(func, &args, false);
            *f = self.frames.pop().expect("the native's caller");
            match self.run_then(then, &values?, Some(&mut *f)) {
                Err(NativeError::CallThen(next)) => ct = *next,
                r => return r.map_err(|e| self.native_throw(f, pc, e)),
            }
        }
    }

    /// A metamethod's native asked for a `call_then`, whose frame is running
    /// now: its result goes on to `dest` once the continuation's done.
    pub(crate) fn then_for_meta(&mut self, dest: MetaDest) {
        if let Some(wait) = self.thens().last_mut() {
            wait.meta = Some(dest);
        }
    }
}
