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
        ct: CallThen,
        dest: Parked,
        top: &mut usize,
    ) -> Result<(), Thrown> {
        self.call_then_for(f, pc, ct, dest, None, top)
    }

    /// [`call_then`](Self::call_then) for a native that might be a metamethod.
    pub(crate) fn call_then_for(
        &mut self,
        f: &mut Frame,
        pc: usize,
        ct: CallThen,
        mut dest: Parked,
        meta: Option<MetaDest>,
        top: &mut usize,
    ) -> Result<(), Thrown> {
        // like there's a `pcall` right around it. an `xpcall` further out has
        // nothing left to handle, so its handler's slot is free
        if let Some(keep) = ct.caught {
            if dest.catch != Catch::None {
                dest.around += 1;
            }
            dest.catch = Catch::Pcall;
            self.stack[dest.slot] = keep;
        }
        self.call_then_to(f, pc, ct, dest, meta, top)
    }

    /// Makes the call, and the ones its continuation asks for. That's a loop
    /// and not a call back into here, since a chain of natives can be as long
    /// as it wants.
    fn call_then_to(
        &mut self,
        f: &mut Frame,
        pc: usize,
        ct: CallThen,
        dest: Parked,
        meta: Option<MetaDest>,
        top: &mut usize,
    ) -> Result<(), Thrown> {
        let mut ct = ct;
        loop {
            let thrown = match self.start_then(f, pc, ct, dest, meta) {
                // its frame's running now
                Ok(None) => return Ok(()),
                Ok(Some((wait, values))) => match self.after_then(f, pc, wait, &values, top)? {
                    Some(next) => {
                        ct = next;
                        continue;
                    }
                    None => return Ok(()),
                },
                Err(t) => t,
            };
            if dest.catch == Catch::None || !thrown.catchable() {
                return Err(thrown);
            }
            return self.catch_then(f, dest, thrown, None, top);
        }
    }

    /// Calls `ct`'s function. A script one gets a frame (that's the `None`),
    /// anything else runs to the end and its continuation is up next.
    fn start_then(
        &mut self,
        f: &mut Frame,
        pc: usize,
        ct: CallThen,
        dest: Parked,
        meta: Option<MetaDest>,
    ) -> Result<Option<(ThenWait, Rets)>, Thrown> {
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
        let mut wait = ThenWait {
            then,
            dest,
            meta,
            depth: 0,
        };
        if let Value::Function(r) = self.stack[slot]
            && matches!(self.heap.function(r), Function::Lua(_))
        {
            let mut frame = self
                .enter_lua(r, slot, nargs, None)
                .map_err(|m| self.throw(f, pc, m))?;
            frame.after = After::Then;
            self.frames.enter(f, frame);
            wait.depth = self.frames.len();
            self.thens().push(wait);
            return Ok(None);
        }
        // a native (or a special) runs nested, to the end
        self.park(f);
        let result = self.invoke_at(slot, nargs);
        self.unpark(f);
        result.map(|values| Some((wait, values)))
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

    fn finish_then(
        &mut self,
        f: &mut Frame,
        pc: usize,
        wait: ThenWait,
        values: &[Value],
        top: &mut usize,
    ) -> Result<(), Thrown> {
        let (dest, meta) = (wait.dest, wait.meta);
        match self.after_then(f, pc, wait, values, top)? {
            Some(next) => self.call_then_to(f, pc, next, dest, meta, top),
            None => Ok(()),
        }
    }

    /// Runs the continuation and puts what it returns where the native's
    /// results go, unless it wants another call first.
    fn after_then(
        &mut self,
        f: &mut Frame,
        pc: usize,
        wait: ThenWait,
        values: &[Value],
        top: &mut usize,
    ) -> Result<Option<CallThen>, Thrown> {
        let ThenWait {
            then, dest, meta, ..
        } = wait;
        let result = self.run_then(then, values, Some(&mut *f));
        let thrown = match result {
            Ok(mut results) => {
                dest.succeeded(&mut results);
                let end = self.place_results(dest.slot, &results, dest.want);
                match meta {
                    None if dest.want.is_none() => *top = end,
                    None | Some(MetaDest::Discard) => {}
                    Some(MetaDest::Reg(r)) => self.stack[r] = self.stack[dest.slot],
                    Some(MetaDest::Len(r)) => {
                        self.stack[r] = self.stack[dest.slot];
                        self.finish_len(f, r)?;
                    }
                    Some(MetaDest::Cond(expect)) => {
                        let result = self.stack[dest.slot].is_truthy();
                        self.finish_cond(f, result, expect)?;
                    }
                }
                return Ok(None);
            }
            Err(NativeError::CallThen(ct)) => return Ok(Some(*ct)),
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
        if dest.catch == Catch::None || !thrown.catchable() {
            return Err(thrown);
        }
        self.catch_then(f, dest, thrown, None, top)?;
        Ok(None)
    }

    /// An error reached a `call_then` that `pcall` or `xpcall` sits around:
    /// their `false` and the error (or the handler's results) go where the
    /// native's results would have. `handled` is that already, if `xpcall`'s
    /// handler ran before the frames went away.
    pub(crate) fn catch_then(
        &mut self,
        f: &mut Frame,
        dest: Parked,
        thrown: Thrown,
        handled: Option<Rets>,
        top: &mut usize,
    ) -> Result<(), Thrown> {
        let mut values = match handled {
            Some(values) => values,
            None if dest.catch == Catch::Xpcall => {
                let handler = self.stack[dest.slot];
                self.run_handler(f, handler, thrown.value())?
            }
            None => smallvec![Value::Bool(false), thrown.value()],
        };
        if dest.around > 0 {
            dest.wrap(&mut values);
        }
        let end = self.place_results(dest.slot, &values, dest.want);
        if dest.want.is_none() {
            *top = end;
        }
        Ok(())
    }

    /// Makes a `call_then` nested, for a native the host or another native
    /// called (nothing to wait on a frame for it).
    #[cold]
    pub(crate) fn settle_here(&mut self, mut ct: CallThen) -> Result<Rets, Thrown> {
        if let Some(keep) = ct.caught.take() {
            let roots = self.native_roots.len();
            self.native_roots.push(keep);
            let result = self.settle_here(ct);
            self.native_roots.truncate(roots);
            return match result {
                Ok(mut values) => {
                    values.insert(0, Value::Bool(true));
                    Ok(values)
                }
                Err(t) if t.catchable() => Ok(smallvec![Value::Bool(false), t.value()]),
                Err(t) => Err(t),
            };
        }
        loop {
            let (func, args, then) = ct.take();
            let Some(then) = then else {
                return Err(self.throw_here(SPENT_THEN.into()));
            };
            let values = self.invoke(func, &args)?;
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
        if ct.caught.is_some() {
            self.park(f);
            let result = self.settle_here(ct);
            self.unpark(f);
            return result;
        }
        let mut ct = ct;
        loop {
            let (func, args, then) = ct.take();
            let Some(then) = then else {
                return Err(self.throw(f, pc, SPENT_THEN.into()));
            };
            self.park(f);
            let values = self.invoke(func, &args);
            self.unpark(f);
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
