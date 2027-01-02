//! Coroutines. Each one is a [`Thread`] with its own value stack, call frames
//! and open upvalues. The running thread's state lives in the `Vm` itself.
//! `resume` parks the resumer's state in its thread object, loads the
//! coroutine's, and runs it in a nested interpreter loop until it yields,
//! returns or fails, then swaps back.
//!
//! **Yielding.** `coroutine.yield` doesn't unwind the Rust stack through
//! anything clever. It's only allowed at the depth the coroutine was resumed at
//! (`Vm::depth`), so the only Rust frames between the yield and the resume are
//! the coroutine's own dispatch loop. That loop puts its current frame back on
//! the coroutine's frame list and returns a yield signal, then the next resume
//! pops that frame, drops the resume arguments where the `yield` call's results
//! go, and keeps going. Yielding from inside a native's callback (like a
//! `table.sort` comparator) raises "attempt to yield across an R-call boundary",
//! naming the native in the way (found by walking the parked frames, so only
//! the error pays for it). Metamethods run in the same dispatch loop, so they
//! can yield. So can a native right inside `pcall` or `xpcall`, since those
//! call it from the dispatch loop too and the [`Parked`] record says to add
//! the `true`.
//!
//! **Pausing.** A task can also stop somewhere that isn't a call: when it runs
//! out of instructions (with [`Vm::set_pause_on_budget`]) or a debug hook asks
//! to park it. Every instruction charges before it changes anything, and a
//! hook runs before its instruction too, so the frame goes back the same way a
//! yield's does and the next resume starts that instruction over.
//!
//! A coroutine a script resumed pauses everything waiting on it too, up to the
//! one the host resumed. Each of those stops in its `resume` (or `wrap`) call
//! with a [`Pending::Inside`], and the host's next resume goes back down the
//! same way, so a script never sees one of its coroutines stop somewhere it
//! didn't yield. They all have to be at their base depth.

use std::rc::Rc;

use rhue_bytecode::Op;
use smallvec::smallvec;

use crate::debug::DebugEvent;
use crate::few;
use crate::heap::{CoStatus, Mark, Thread, ThreadEnd, ThreadRef, ThreadState};
use crate::meta::MetaDest;
use crate::{
    CANCELLED, Frame, Function, KILLED, MAX_NATIVE_DEPTH, Native, NativeCtx, NativeError, Rethrown,
    Rets, Special, Table, TableRef, Thrown, Upvalue, Value, Vm,
};

type R = Result<Rets, NativeError>;

/// How many finished threads' stacks get kept for new ones. A host starting a
/// handler at a time needs one, nested resumes a few more.
const SPARE_STACKS: usize = 8;

/// Stacks longer than this (in slots, 16 bytes each) go back to the allocator
/// instead, so one deep recursion doesn't pin its stack for good. With
/// `SPARE_STACKS` that's 128 KB at most sitting outside the heap's count.
const SPARE_STACK_SLOTS: usize = 1024;

/// Where a parked call's results go when its thread resumes.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Parked {
    /// The call's slot, its results land here.
    pub(crate) slot: usize,
    /// How many results the caller wants (`None` is all of them).
    pub(crate) want: Option<usize>,
    /// Whether `pcall` or `xpcall` sits right around the call.
    pub(crate) catch: Catch,
    /// How many more of them sit around that one (`pcall(pcall, f)`). They've
    /// got nothing left to catch, so each is just another `true` in front.
    pub(crate) around: u8,
}

impl Parked {
    /// What a call that worked gives its caller.
    pub(crate) fn succeeded(&self, values: &mut Rets) {
        if self.catch != Catch::None {
            values.insert(0, Value::Bool(true));
            if self.around > 0 {
                self.wrap(values);
            }
        }
    }

    /// Puts the outer calls' `true`s in front of what the innermost gave.
    #[cold]
    pub(crate) fn wrap(&self, values: &mut Rets) {
        let trues = std::iter::repeat_n(Value::Bool(true), self.around.into());
        values.insert_many(0, trues);
    }
}

/// Why a thread is waiting somewhere other than a `yield` (see
/// [`Vm::thread_paused`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Pause {
    /// It ran out of instructions (see [`Vm::set_pause_on_budget`]).
    Budget,
    /// A debug hook parked it (see [`DebugCtx::park`](crate::DebugCtx::park)).
    Hook,
}

/// Where a suspended thread picks up.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Pending {
    /// In a `yield` (or a native that waits), its results go here.
    Call(Parked),
    /// Paused before the instruction at `pc`, which runs again from the start.
    /// `top` is the frame's top then, for a call that takes all of the values
    /// before it, and `event` is what the hook that parked it was told about.
    At {
        pc: usize,
        top: usize,
        why: Pause,
        event: Option<DebugEvent>,
    },
    /// In a `resume` or `wrap` call whose coroutine paused. Which one is in
    /// the thread's `inside`, since every switch copies one of these and almost
    /// none are this.
    Inside(Pause),
}

/// A `resume` or `wrap` call (`special` is which) whose coroutine `co` paused.
/// That one picks up first, and `call` is where its results go (then on to
/// `meta`, if the call was a metamethod's).
#[derive(Debug)]
pub(crate) struct Inside {
    pub(crate) co: ThreadRef,
    special: Special,
    call: Parked,
    pub(crate) meta: Option<MetaDest>,
}

/// Who's resuming a thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Resumer {
    /// The host, or a native through [`Vm::resume`].
    Host,
    /// `coroutine.resume` or a `coroutine.wrap` function.
    Script,
    /// The thread it paused inside of, which is picking up again.
    Outer,
}

/// What catches errors for a parked call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Catch {
    None,
    /// `pcall`, so the results get a leading `true`.
    Pcall,
    /// `xpcall`, the same, and its handler waits at the call's slot.
    Xpcall,
}

impl Vm {
    /// A new suspended coroutine that will run `body`.
    pub fn new_thread(&mut self, body: Value) -> Value {
        // a finished thread's stack keeps its length. only `..stack_top` gets
        // scanned and every slot above gets written before it's read, so the
        // old values can stay and the register window doesn't need filling
        let (mut stack, frames) = self.spare_stacks.pop().unwrap_or_default();
        match stack.first_mut() {
            Some(slot) => *slot = body,
            None => stack.push(body),
        }
        let state = ThreadState {
            stack,
            stack_top: 1,
            frames,
            ..ThreadState::default()
        };
        let t = self.heap.alloc_thread(state, CoStatus::Suspended);
        if let Value::Function(f) = body
            && matches!(self.heap.function(f), Function::Native(_))
        {
            self.remember_maker(t);
        }
        Value::Thread(t)
    }

    #[cold]
    #[inline(never)]
    fn remember_maker(&mut self, t: ThreadRef) {
        self.heap.thread_mut(t).maker = self.script_behind();
    }

    /// Keeps a finished thread's stack and frame list for the next
    /// [`new_thread`](Self::new_thread), unless there are enough spare or the
    /// stack grew big.
    fn keep_spare(&mut self, state: ThreadState) {
        if self.spare_stacks.len() < SPARE_STACKS && state.stack.len() <= SPARE_STACK_SLOTS {
            let mut frames = state.frames;
            frames.clear();
            frames.trim_spares(&self.placeholder);
            self.spare_stacks.push((state.stack, frames));
        }
    }

    /// Resumes coroutine `co` from the host (or a native). Gives back its
    /// yielded or returned values, or the error that killed it.
    pub fn resume(&mut self, co: ThreadRef, args: &[Value]) -> Result<Vec<Value>, Rethrown> {
        self.resume_host(co, args)
    }

    /// [`resume`](Self::resume), but the call `co` is parked in raises `error`
    /// instead of returning. Under `pcall` that's `false, error`, otherwise it
    /// unwinds like any error and kills `co` if nothing catches it. A string
    /// gets the call's position, like `error("msg")` there would.
    pub fn resume_error(&mut self, co: ThreadRef, error: Value) -> Result<Vec<Value>, Rethrown> {
        // nothing's parked yet, so there's no call to raise at
        let t = self.heap.thread(co);
        if t.status == CoStatus::Suspended && self.heap.thread_state_mut(co).pending.is_none() {
            let m = "cannot resume a coroutine that hasn't started with an error";
            return Err(Rethrown(self.throw_here(m.into())));
        }
        // run_thread takes it. it's a field and not an argument so a plain
        // resume doesn't pay for carrying it
        self.raise_on_resume = Some(error);
        let result = self.resume_host(co, &[]);
        self.raise_on_resume = None;
        result
    }

    fn resume_host(&mut self, co: ThreadRef, args: &[Value]) -> Result<Vec<Value>, Rethrown> {
        if !self.is_running() {
            self.reset_budget();
        }
        let outcome = self.resume_thread(co, args, Resumer::Host);
        // as far out as a pause goes
        self.pausing = false;
        // a native resumed it, and something killed that native's thread
        if self.current_mark() == Mark::Kill {
            return Err(Rethrown(self.stop_thrown(None)));
        }
        // it's done, so nobody else is left to run these
        if let Ok(Ok(Some(_)) | Err(_)) = &outcome
            && let Some(list) = self.finalizing.take()
        {
            let finalizers = match &outcome {
                Ok(Ok(Some(values))) => Finalizers::new(self, list, FINISHED, values),
                Ok(Err(t)) => Finalizers::new(self, list, FAILED, &[t.value()]),
                _ => unreachable!("checked above"),
            };
            self.run_finalizers(finalizers).map_err(Rethrown)?;
        }
        match outcome {
            Ok(Ok(values)) => Ok(values
                .unwrap_or_else(|| std::mem::take(&mut self.yielded))
                .into_vec()),
            Ok(Err(t)) => Err(Rethrown(t)),
            Err(m) => Err(Rethrown(self.throw_here(m))),
        }
    }

    /// Whether the running coroutine was last resumed by the host (or a native,
    /// through [`resume`](Self::resume)) instead of a script's
    /// `coroutine.resume` or `wrap`. If so, a yield goes back to the host.
    pub fn resumed_by_host(&self) -> bool {
        self.current != self.main_thread && self.heap.thread(self.current).by_host
    }

    /// Hangs a value on thread `t` for the host (which script it's running,
    /// say), replacing what was there. It goes away with the thread. A value
    /// that pins the thread itself keeps it alive.
    pub fn set_thread_data(&mut self, t: ThreadRef, data: Option<Rc<dyn std::any::Any>>) {
        self.heap.thread_mut(t).host = data;
    }

    /// What [`set_thread_data`](Self::set_thread_data) hung on thread `t`.
    pub fn thread_data(&self, t: ThreadRef) -> Option<Rc<dyn std::any::Any>> {
        self.heap.thread(t).host.clone()
    }

    /// The environment table of the innermost script function that's
    /// running, which inside a native is the function that called it. A native
    /// that's a coroutine's whole body goes by whoever made the coroutine.
    /// `None` for one on the VM's own globals, or with no script behind it.
    pub fn caller_env(&self) -> Option<crate::TableRef> {
        self.script_behind().flatten()
    }

    /// [`caller_env`](Self::caller_env), but the outer `None` is no script at
    /// all. Goes from this thread out through the ones that resumed it.
    pub(crate) fn script_behind(&self) -> Option<Option<crate::TableRef>> {
        let innermost = |frames: &crate::frames::Frames| {
            let mut frames = frames.iter().rev();
            let frame = frames.find(|f| !Rc::ptr_eq(&f.cl, &self.placeholder))?;
            Some(frame.cl.env)
        };
        innermost(&self.frames)
            .or_else(|| self.heap.thread(self.current).maker)
            .or_else(|| {
                self.resumers.iter().rev().find_map(|&t| {
                    let t = self.heap.thread(t);
                    innermost(&t.state.frames).or(t.maker)
                })
            })
    }

    /// `coroutine.status`, from the running thread's point of view.
    pub fn thread_status(&self, t: ThreadRef) -> CoStatus {
        self.heap.thread(t).status()
    }

    /// The running coroutine, or `None` on the main thread.
    pub fn running_coroutine(&self) -> Option<ThreadRef> {
        (self.current != self.main_thread).then_some(self.current)
    }

    /// The thread running right now.
    pub fn current_thread(&self) -> ThreadRef {
        self.current
    }

    pub fn is_main_thread(&self, t: ThreadRef) -> bool {
        t == self.main_thread
    }

    fn take_state(&mut self) -> ThreadState {
        ThreadState {
            stack: std::mem::take(&mut self.stack),
            stack_top: std::mem::replace(&mut self.stack_top, 0),
            frames: std::mem::take(&mut self.frames),
            open_upvalues: std::mem::take(&mut self.open_upvalues),
            boundary: std::mem::replace(&mut self.boundary, 0),
            pending: None,
            thens: Vec::new(),
        }
    }

    /// Swaps the running state with thread `r`'s parked one, field by field.
    /// That's the cheap way to park the running thread into an empty slot, or
    /// take a parked thread's state out (leaving the slot empty). Gives back
    /// the thread and the heap's byte count, so a switch only looks it up once.
    #[inline]
    fn swap_state(&mut self, r: ThreadRef) -> (&mut Thread, &mut usize) {
        let (thread, bytes) = self.heap.thread_and_bytes(r);
        let t = &mut thread.state;
        std::mem::swap(&mut self.stack, &mut t.stack);
        std::mem::swap(&mut self.stack_top, &mut t.stack_top);
        self.frames.swap(&mut t.frames);
        std::mem::swap(&mut self.open_upvalues, &mut t.open_upvalues);
        std::mem::swap(&mut self.boundary, &mut t.boundary);
        (thread, bytes)
    }

    /// What a resume gave back, for anything that wants it as a list. `None` is
    /// a yield, whose values are still in `yielded`.
    pub(crate) fn resumed(&mut self, special: Special, values: Option<Rets>) -> Rets {
        values.unwrap_or_else(|| {
            let mut values = std::mem::take(&mut self.yielded);
            if special == Special::Resume {
                values.insert(0, Value::Bool(true));
            }
            values
        })
    }

    /// Runs coroutine `co` until it yields, returns or fails. The outer `Err`
    /// is a refusal (it isn't suspended), the inner one is an error raised
    /// inside it, which also kills it. `Ok(Ok(None))` is a yield, its values are
    /// in `yielded`.
    pub(crate) fn resume_thread(
        &mut self,
        co: ThreadRef,
        args: &[Value],
        by: Resumer,
    ) -> Result<Result<Option<Rets>, Thrown>, String> {
        let t = self.heap.thread(co);
        match t.status {
            // only the host knows why it stopped, and when it should go on
            CoStatus::Suspended
                if matches!(
                    t.state.pending,
                    Some(Pending::At { .. } | Pending::Inside(_))
                ) =>
            {
                match by {
                    Resumer::Script => {
                        return Err("cannot resume a coroutine the host paused".into());
                    }
                    Resumer::Host if !t.by_host => {
                        return Err("cannot resume a coroutine that's paused inside another one, resume the outer one instead".into());
                    }
                    Resumer::Host | Resumer::Outer => {}
                }
            }
            CoStatus::Suspended => {}
            CoStatus::Dead => return Err("cannot resume dead coroutine".into()),
            CoStatus::Running if co == self.current => {
                return Err("cannot resume non-suspended coroutine".into());
            }
            _ => return Err("cannot resume non-suspended coroutine".into()),
        }
        if self.depth >= MAX_NATIVE_DEPTH {
            return Err("stack overflow (coroutines nested too deeply)".into());
        }
        // put the running thread aside, it waits as `normal`. the running
        // thread's slot is empty while it runs, and so is the VM's state
        // between the two swaps
        let prev = self.current;
        let (t, bytes) = self.swap_state(prev);
        t.account(bytes);
        t.status = CoStatus::Normal;
        self.resumers.push(prev);

        self.current = co;
        self.depth += 1;
        let depth = self.depth;
        let (t, _) = self.swap_state(co);
        t.status = CoStatus::Running;
        t.by_host = by == Resumer::Host;
        t.base_depth = depth;
        let pending = t.state.pending.take();
        let outcome = stacker::maybe_grow(128 * 1024, 2 * 1024 * 1024, || {
            self.run_thread(pending, args)
        });
        self.depth -= 1;

        // `None` while it's only suspended
        let (result, end) = match outcome {
            Err(t) if t.yielding() => (Ok(None), None),
            // marked by a native it called and returned before its next call
            // or back-edge, it still counts as killed
            Ok(_) if self.marked != 0 && self.current_mark() == Mark::Kill => {
                (Err(self.stop_thrown(None)), Some(ThreadEnd::Killed))
            }
            Ok(values) => (Ok(Some(values)), Some(ThreadEnd::Finished)),
            Err(t) => {
                let end = match () {
                    () if !t.is_kill() => ThreadEnd::Failed,
                    () if t.message() == CANCELLED => ThreadEnd::Cancelled,
                    () => ThreadEnd::Killed,
                };
                (Err(t), Some(end))
            }
        };
        match end {
            Some(end) => {
                // what the host stopped doesn't get to run anything else
                let catchable = result.as_ref().err().is_none_or(Thrown::catchable);
                let list = self.heap.thread_mut(co).finalizers.take();
                self.finalizing = list.filter(|_| catchable);
                self.close_upvalues(0);
                let state = self.take_state();
                self.keep_spare(state);
                let st = self.heap.thread_state_mut(co);
                st.thens.clear();
                // for `coroutine.close`
                if let (ThreadEnd::Failed, Err(e)) = (end, &result)
                    && e.catchable()
                {
                    st.stack = vec![e.value()];
                    st.stack_top = 1;
                }
                let (t, bytes) = self.heap.thread_and_bytes(co);
                t.account(bytes);
                self.finish_thread(co, end);
            }
            None => {
                // it might stay parked for good, and spares hold closures
                self.frames.trim_spares(&self.placeholder);
                let dest = self.yield_dest.take();
                let (t, bytes) = self.swap_state(co);
                t.state.pending = dest;
                t.account(bytes);
                t.status = CoStatus::Suspended;
            }
        }

        self.resumers.pop();
        self.current = prev;
        self.swap_state(prev).0.status = CoStatus::Running;
        Ok(result)
    }

    /// Starts the loaded coroutine, or continues it from its `yield` (raising
    /// there instead if `resume_error` left an error).
    fn run_thread(&mut self, pending: Option<Pending>, args: &[Value]) -> Result<Rets, Thrown> {
        match pending {
            None => {
                let n = args.len();
                if !self.ensure_stack(1 + n) {
                    return Err(self.throw_here("stack overflow".into()));
                }
                self.stack[1..1 + n].copy_from_slice(args);
                let n = self.resolve_call(0, n).map_err(|m| self.throw_here(m))?;
                let Value::Function(callee) = self.stack[0] else {
                    unreachable!("resolve_call leaves a function")
                };
                match self.heap.function(callee) {
                    Function::Lua(_) => {
                        let frame = self
                            .enter_lua(callee, 0, n, None)
                            .map_err(|m| self.throw_here(m))?;
                        self.run(frame, 0)
                    }
                    // a native body runs nested, so it can't yield
                    Function::Native(_) => self.invoke_at(0, n),
                }
            }
            // whatever it was resumed with has nowhere to go
            Some(Pending::At { pc, top, event, .. }) => {
                let mut f = self.frames.pop().expect("a paused coroutine's frame");
                f.set_pc(pc);
                if let Some(event) = event {
                    // or the hook that parked it gets told again
                    self.hooks.skip = Some((self.frames.len(), pc, event));
                }
                let mut top = top;
                if let Some(value) = self.raise_on_resume.take() {
                    let error = self.error_at(&f, pc, String::new());
                    let thrown = self.raise(error, NativeError::Raise { value, level: 1 }, 0);
                    self.unwind(&mut f, &mut top, thrown)?;
                }
                self.run(f, top)
            }
            Some(Pending::Inside(_)) => self.run_inside(),
            Some(Pending::Call(parked)) => {
                let f = self.frames.pop().expect("a suspended coroutine's frame");
                if let Some(value) = self.raise_on_resume.take() {
                    return self.raise_parked(f, parked, value);
                }
                let end = if parked.catch == Catch::None {
                    self.place_results(parked.slot, args, parked.want)
                } else {
                    let mut values = Rets::with_capacity(args.len() + 1);
                    values.push(Value::Bool(true));
                    values.extend_from_slice(args);
                    if parked.around > 0 {
                        parked.wrap(&mut values);
                    }
                    self.place_results(parked.slot, &values, parked.want)
                };
                self.run(f, if parked.want.is_none() { end } else { 0 })
            }
        }
    }

    /// Continues the loaded coroutine from a `resume` call whose coroutine `co`
    /// paused: `co` picks up first, then this one carries on with whatever it
    /// gave back.
    #[cold]
    #[inline(never)]
    fn run_inside(&mut self) -> Result<Rets, Thrown> {
        let inside = self.heap.thread_mut(self.current).inside.take();
        let Inside {
            co,
            special,
            call,
            meta,
        } = *inside.expect("the call it paused in");
        let mut f = self.frames.pop().expect("a paused coroutine's frame");
        let pc = f.pc().saturating_sub(1);
        let dead = self.heap.thread(co).status == CoStatus::Dead;
        // an error the host resumed with goes to the innermost one, unless
        // something killed that while it was paused
        if dead && let Some(value) = self.raise_on_resume.take() {
            return self.raise_parked(f, call, value);
        }
        match self.resume_in(&mut f, pc, special, co, &[], Resumer::Outer, call) {
            Ok(values) => {
                let mut values = self.resumed(special, values);
                call.succeeded(&mut values);
                let end = self.place_results(call.slot, &values, call.want);
                match meta {
                    None | Some(MetaDest::Discard) => {}
                    Some(MetaDest::Reg(r)) => self.stack[r] = self.stack[call.slot],
                    Some(MetaDest::Len(r)) => {
                        self.stack[r] = self.stack[call.slot];
                        if let Err(t) = self.finish_len(&mut f, r) {
                            return self.land(f, call, t);
                        }
                    }
                    Some(MetaDest::Cond(expect)) => {
                        let result = self.stack[call.slot].is_truthy();
                        self.finish_cond(&mut f, result, expect)?;
                    }
                }
                self.run(f, if call.want.is_none() { end } else { 0 })
            }
            // it's done, and what `finally` left runs before this goes on
            Err(t) if t.yielding() && self.finalize_call.is_some() => {
                let ct = *self.finalize_call.take().expect("checked above");
                let mut top = 0;
                self.call_then_for(&mut f, pc, ct, call, meta, &mut top)?;
                self.run(f, top)
            }
            // it paused again
            Err(t) if t.yielding() => {
                if let Some(inside) = &mut self.heap.thread_mut(self.current).inside {
                    inside.meta = meta;
                }
                self.frames.push(f);
                Err(t)
            }
            Err(t) if !t.catchable() => Err(t),
            Err(t) => self.land(f, call, t),
        }
    }

    /// Raises `value` at the call frame `f` is parked in, then carries on from
    /// wherever that lands.
    fn raise_parked(&mut self, f: Frame, parked: Parked, value: Value) -> Result<Rets, Thrown> {
        // the frame resumes after the call, so the call is the one before
        let pc = f.pc().saturating_sub(1);
        let error = self.error_at(&f, pc, String::new());
        // level 1 so a string gets the call's position, like error("msg")
        let thrown = self.raise(error, NativeError::Raise { value, level: 1 }, 0);
        self.land(f, parked, thrown)
    }

    /// The call frame `f` is parked in failed with `thrown`. Carries on from
    /// whatever catches it.
    fn land(&mut self, mut f: Frame, parked: Parked, thrown: Thrown) -> Result<Rets, Thrown> {
        let mut top = 0;
        match parked.catch {
            Catch::None => self.unwind(&mut f, &mut top, thrown)?,
            catch => {
                let mut values = if catch == Catch::Xpcall {
                    let handler = self.stack[parked.slot];
                    self.run_handler(&mut f, handler, thrown.value())?
                } else {
                    smallvec![Value::Bool(false), thrown.value()]
                };
                if parked.around > 0 {
                    parked.wrap(&mut values);
                }
                let end = self.place_results(parked.slot, &values, parked.want);
                if parked.want.is_none() {
                    top = end;
                }
            }
        }
        self.run(f, top)
    }

    /// `coroutine.yield(...)` called from `f`. Hands the arguments to the
    /// resumer and tells the dispatch loop to suspend.
    pub(crate) fn yield_from(
        &mut self,
        f: &Frame,
        pc: usize,
        func_slot: usize,
        nargs: usize,
        want: Option<usize>,
    ) -> Result<(), Thrown> {
        if let Err(m) = self.check_yield() {
            self.stop_at_pause(f, pc)?;
            return Err(self.throw(f, pc, m));
        }
        self.yielded = few(&self.stack[func_slot + 1..func_slot + 1 + nargs]);
        self.yield_dest = Some(Pending::Call(Parked {
            slot: func_slot,
            want,
            catch: Catch::None,
            around: 0,
        }));
        Err(Thrown::yield_signal())
    }

    /// Parks the running thread before the instruction at `pc` of the frame
    /// that's dispatching, the way a yield parks it after a call.
    pub(crate) fn pause_at(
        &mut self,
        pc: usize,
        why: Pause,
        event: Option<DebugEvent>,
    ) -> Result<(), Thrown> {
        self.yielded = Rets::new();
        self.pausing = true;
        // `run` fills in the top
        self.yield_dest = Some(Pending::At {
            pc,
            top: 0,
            why,
            event,
        });
        Err(Thrown::yield_signal())
    }

    /// The running thread's `resume` call came back since `co` paused, so this
    /// one pauses there too.
    #[cold]
    fn pause_inside(
        &mut self,
        f: &Frame,
        pc: usize,
        co: ThreadRef,
        special: Special,
        call: Parked,
        why: Pause,
    ) -> Thrown {
        // killed by the hook that parked `co`. nothing's left to pick that up
        if let Err(t) = self.stop_at_pause(f, pc) {
            self.end_parked(co, ThreadEnd::Killed);
            return t;
        }
        self.heap.thread_mut(self.current).inside = Some(Box::new(Inside {
            co,
            special,
            call,
            meta: None,
        }));
        self.yield_dest = Some(Pending::Inside(why));
        Thrown::yield_signal()
    }

    /// Whether the running thread could pause right here (along with every one
    /// waiting on it, up to the one the host resumed), or why not.
    pub(crate) fn can_pause(&self) -> Result<(), String> {
        let (mut t, mut depth) = (self.current, self.depth);
        let mut outer = self.resumers.iter().rev();
        loop {
            if t == self.main_thread {
                return Err("the main thread can't be paused, run it as a task instead".into());
            }
            let th = self.heap.thread(t);
            if th.mark != Mark::None {
                return Err("can't pause here: the host is stopping this thread".into());
            }
            if th.base_depth != depth {
                let native = if t == self.current {
                    self.native_in_the_way()
                } else {
                    self.native_in(&th.state.frames, &th.state.stack)
                };
                return Err(match native {
                    Some(name) => format!(
                        "can't pause here: '{name}' called this and can't be paused partway"
                    ),
                    None => {
                        "can't pause here: a native called this and can't be paused partway".into()
                    }
                });
            }
            if th.by_host {
                return Ok(());
            }
            // a `resume` in its dispatch loop nests exactly one deeper
            depth = th.base_depth - 1;
            t = *outer.next().expect("a running coroutine's resumer");
        }
    }

    /// Why thread `t` is waiting, if something paused it (or a coroutine it
    /// resumed) instead of it yielding (`None` for a yield, or if it's not
    /// waiting at all).
    pub fn thread_paused(&self, t: ThreadRef) -> Option<Pause> {
        match self.heap.thread(t).state.pending {
            Some(Pending::At { why, .. } | Pending::Inside(why)) => Some(why),
            _ => None,
        }
    }

    pub(crate) fn check_yield(&self) -> Result<(), String> {
        if self.current == self.main_thread {
            Err(OUTSIDE_COROUTINE.into())
        } else if self.depth != self.heap.thread(self.current).base_depth {
            Err(self.boundary_message())
        } else {
            Ok(())
        }
    }

    /// Why a `yield` reached through a nested call can't happen: outside any
    /// coroutine, or a native in the way.
    pub(crate) fn nested_yield_message(&self) -> String {
        if self.current == self.main_thread {
            OUTSIDE_COROUTINE.into()
        } else {
            self.boundary_message()
        }
    }

    pub(crate) fn is_yieldable(&self) -> bool {
        self.current != self.main_thread && self.depth == self.heap.thread(self.current).base_depth
    }

    /// The R-call boundary error, naming the native that can't be paused.
    #[cold]
    fn boundary_message(&self) -> String {
        match self.native_in_the_way() {
            Some(name) => format!(
                "attempt to yield across an R-call boundary: '{name}' called this and can't be paused partway, so wait before or after calling '{name}' instead"
            ),
            None => "attempt to yield across an R-call boundary: a native called this and can't be paused partway, so wait before or after that call instead".into(),
        }
    }

    /// The nearest native a script frame on this thread is waiting on, which
    /// is what a yield would have to pause partway through. A native that
    /// calls back into scripts parks its caller in `frames`, and that
    /// frame's last instruction is the call, with the native in its slot.
    fn native_in_the_way(&self) -> Option<Rc<str>> {
        self.native_in(&self.frames, &self.stack)
    }

    /// The same for any thread's frames and stack.
    fn native_in(&self, frames: &[Frame], stack: &[Value]) -> Option<Rc<str>> {
        frames.iter().rev().find_map(|f| {
            // placeholders sit at pc 0
            let ins = *f.cl.proto.code.get(f.pc().checked_sub(1)?)?;
            if !matches!(ins.op()?, Op::Call | Op::TailCall | Op::TForCall) {
                return None;
            }
            match stack.get(f.base() + usize::from(ins.a()))? {
                Value::Function(r) => match self.heap.function(*r) {
                    // a coroutine it resumed is another thread, not in the way
                    Function::Native(Native {
                        special: Some(Special::Resume | Special::Wrapped),
                        ..
                    }) => None,
                    Function::Native(n) => Some(n.name.clone()),
                    Function::Lua(_) => None,
                },
                _ => None,
            }
        })
    }

    /// `coroutine.resume(co, ...)` or a `coroutine.wrap` function, called from
    /// `f` with its arguments above `slot`. Returns the results to put where
    /// `call` says, which is also where they go if it pauses on the way.
    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    pub(crate) fn resume_from(
        &mut self,
        f: &mut Frame,
        pc: usize,
        special: Special,
        bound: Value,
        slot: usize,
        nargs: usize,
        call: Parked,
    ) -> Result<Option<Rets>, Thrown> {
        let args = &self.stack[slot + 1..slot + 1 + nargs];
        let (co, args) = match special {
            Special::Wrapped => (bound, few(args)),
            _ => (
                args.first().copied().unwrap_or(Value::Nil),
                few(args.get(1..).unwrap_or(&[])),
            ),
        };
        let Value::Thread(co) = co else {
            let m = resume_arg_error(co, nargs);
            return Err(self.throw(f, pc, m));
        };
        self.resume_in(f, pc, special, co, &args, Resumer::Script, call)
    }

    /// [`resume_from`](Self::resume_from) for a `pcall` or `xpcall` right
    /// around the call. Out of line so the plain one stays in the call path.
    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    pub(crate) fn resume_caught(
        &mut self,
        f: &mut Frame,
        pc: usize,
        special: Special,
        bound: Value,
        slot: usize,
        nargs: usize,
        call: Parked,
    ) -> Result<Option<Rets>, Thrown> {
        self.resume_from(f, pc, special, bound, slot, nargs, call)
    }

    /// The part of a `resume` call that's the same whether `f` is making it or
    /// picking it up again after a pause.
    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn resume_in(
        &mut self,
        f: &mut Frame,
        pc: usize,
        special: Special,
        co: ThreadRef,
        args: &[Value],
        by: Resumer,
        call: Parked,
    ) -> Result<Option<Rets>, Thrown> {
        // the caller waits in `frames` (now part of its thread's state), where
        // the collector and tracebacks can see it
        self.park(f);
        let outcome = if by == Resumer::Outer && self.heap.thread(co).status == CoStatus::Dead {
            // same as if it got killed while it ran
            Ok(Err(self.killed_thrown(co)))
        } else {
            self.resume_thread(co, args, by)
        };
        self.unpark(f);
        match &outcome {
            Ok(Ok(_)) if self.pausing => {
                if let Some(why) = self.thread_paused(co) {
                    return Err(self.pause_inside(f, pc, co, special, call, why));
                }
            }
            // too deep to pick it up from here, and nothing else can
            Err(_) if by == Resumer::Outer => {
                self.raise_on_resume = None;
                self.end_parked(co, ThreadEnd::Killed);
            }
            _ => {}
        }
        // a resumer killed while it waited dies at its next charge, since
        // budget slices are one charge long while a kill's waiting
        self.finish_resume(special, outcome)
            .map_err(|e| e.unwrap_or_else(|m| self.throw(f, pc, m)))
    }

    /// Same thing for a resume that runs nested (from a native, the host, or
    /// `pcall(coroutine.resume, ...)`).
    pub(crate) fn resume_here(
        &mut self,
        special: Special,
        bound: Value,
        slot: usize,
        nargs: usize,
    ) -> Result<Rets, Thrown> {
        let args = &self.stack[slot + 1..slot + 1 + nargs];
        let (co, args) = match special {
            Special::Wrapped => (bound, few(args)),
            _ => (
                args.first().copied().unwrap_or(Value::Nil),
                few(args.get(1..).unwrap_or(&[])),
            ),
        };
        let Value::Thread(co) = co else {
            let m = resume_arg_error(co, nargs);
            return Err(self.throw_here(m));
        };
        let outcome = self.resume_thread(co, &args, Resumer::Script);
        if self.current_mark() == Mark::Kill {
            return Err(self.stop_thrown(None));
        }
        match self.finish_resume(special, outcome) {
            Ok(values) => Ok(self.resumed(special, values)),
            Err(e) => match self.finalize_call.take() {
                Some(ct) => self.settle_here(*ct),
                None => Err(e.unwrap_or_else(|m| self.throw_here(m))),
            },
        }
    }

    /// `resume` reports the outcome as `true, ...` / `false, error`, a `wrap`
    /// function returns the values or raises the error. Errors scripts can't
    /// catch always propagate. `None` is still a yield, whoever takes the values
    /// adds the `true` ([`resumed`](Self::resumed)). `Err(Err(m))` is a message
    /// to raise at the call site. With `coroutine.finally` callbacks to run
    /// first, `finalize_call` is the call to make and the error a yield signal.
    fn finish_resume(
        &mut self,
        special: Special,
        outcome: Result<Result<Option<Rets>, Thrown>, String>,
    ) -> Result<Option<Rets>, Result<Thrown, String>> {
        match (special, outcome) {
            (_, Ok(Ok(None))) => Ok(None),
            (_, Ok(outcome)) if self.finalizing.is_some() => {
                Err(self.finalize_resumed(special, outcome))
            }
            (Special::Wrapped, Ok(Ok(values))) => Ok(values),
            (Special::Wrapped, Err(m)) => Err(Err(m)),
            (_, Ok(Ok(Some(mut values)))) => {
                values.insert(0, Value::Bool(true));
                Ok(Some(values))
            }
            (_, Err(m)) => Ok(Some(smallvec![Value::Bool(false), self.string(&m)])),
            // a killed coroutine is just dead to whoever resumed it
            (Special::Wrapped, Ok(Err(t))) if t.is_kill() => Err(Err(t.into_error().message)),
            (Special::Wrapped, Ok(Err(t))) => Err(Ok(t)),
            (_, Ok(Err(t))) if t.catchable() || t.is_kill() => {
                Ok(Some(smallvec![Value::Bool(false), t.value()]))
            }
            (_, Ok(Err(t))) => Err(Ok(t)),
        }
    }

    /// A coroutine a script resumed is done and it's got `coroutine.finally`
    /// callbacks. Sets up the first one's call in `finalize_call`, or gives
    /// back why not.
    #[cold]
    #[inline(never)]
    fn finalize_resumed(
        &mut self,
        special: Special,
        outcome: Result<Option<Rets>, Thrown>,
    ) -> Result<Thrown, String> {
        let list = self.finalizing.take().expect("the caller checked");
        // it gives back values or raises, there's no room for how these went
        if special == Special::Wrapped {
            return Err("cannot run finalizers from a wrapped coroutine".into());
        }
        let finalizers = match &outcome {
            Ok(values) => {
                let values = values.as_deref().unwrap_or_default();
                Finalizers::new(self, list, FINISHED, values)
            }
            Err(t) => Finalizers::new(self, list, FAILED, &[t.value()]),
        };
        match finalizers.start(self) {
            NativeError::CallThen(ct) => {
                self.finalize_call = Some(ct);
                Ok(Thrown::yield_signal())
            }
            e => Ok(self.native_throw_here(e)),
        }
    }

    /// A `resume` call in `f` came back with an error: the coroutine paused,
    /// it's a real one, or there are `coroutine.finally` callbacks to run
    /// before its results go where `call` says.
    #[cold]
    #[inline(never)]
    pub(crate) fn resume_ended(
        &mut self,
        f: &mut Frame,
        pc: usize,
        thrown: Thrown,
        call: Parked,
        top: &mut usize,
    ) -> Result<(), Thrown> {
        match self.finalize_call.take() {
            Some(ct) => self.call_then(f, pc, *ct, call, top),
            None => Err(thrown),
        }
    }

    /// Runs them all right here, for the host (or a native) that ended the
    /// coroutine. The first one to fail is the last one to run.
    #[cold]
    fn run_finalizers(&mut self, mut finalizers: Finalizers) -> Result<(), Thrown> {
        let outermost = !self.is_running();
        let roots = self.native_roots.len();
        self.native_roots.push(Value::Table(finalizers.list));
        let mut result = Ok(());
        while result.is_ok() && finalizers.left > 0 {
            result = match finalizers.next(self) {
                Ok((func, args)) => self.invoke(func, &args).map(|_| ()),
                Err(e) => Err(self.native_throw_here(e)),
            };
        }
        self.native_roots.truncate(roots);
        if outermost {
            // same as after any call from the host
            self.close_upvalues(0);
            self.frames.clear();
            self.stack_top = 0;
        }
        result
    }

    /// The error a coroutine died of, if it did and nothing closed it since. It
    /// stays in the dead thread's stack, so the collector already finds it.
    pub(crate) fn thread_error(&self, co: ThreadRef) -> Option<Value> {
        let t = self.heap.thread(co);
        match t.end {
            Some(ThreadEnd::Failed) => t.state.stack.first().copied(),
            _ => None,
        }
    }

    /// `coroutine.close`, kills a suspended (or dead) coroutine and closes the
    /// upvalues still open on its stack. What `coroutine.finally` left on a
    /// suspended one runs then, and an error in there is the one this gives.
    pub fn close_thread(&mut self, co: ThreadRef) -> Result<(), String> {
        if !self.is_running() {
            self.reset_budget();
        }
        match self.end_thread(co)? {
            Some(finalizers) => self
                .run_finalizers(finalizers)
                .map_err(|t| t.into_error().message),
            None => Ok(()),
        }
    }

    /// [`close_thread`](Self::close_thread) up to the callbacks, which it gives
    /// back.
    fn end_thread(&mut self, co: ThreadRef) -> Result<Option<Finalizers>, String> {
        let list = self.heap.thread(co).finalizers;
        match self.heap.thread(co).status {
            CoStatus::Suspended => self.end_parked(co, ThreadEnd::Killed),
            CoStatus::Dead => {
                let end = self.heap.thread(co).end.unwrap_or(ThreadEnd::Killed);
                self.end_parked(co, end);
            }
            s => return Err(format!("cannot close a {} coroutine", s.name())),
        }
        Ok(list.map(|list| Finalizers::new(self, list, CLOSED, &[])))
    }

    /// Kills thread `t`, in any state. A suspended one dies right away without
    /// running any of its code. One that's running (a native killing its own
    /// thread), or waiting on a coroutine it resumed, dies the next time it
    /// runs: at its next call, loop back-edge or pause, or when it returns, so
    /// only straight-line code can run in between. Scripts can't
    /// catch it, and it stops at the thread's edge: `coroutine.resume` gives
    /// `false, "thread killed"`, a `coroutine.wrap` function raises that in
    /// its caller, and the host gets an error whose [`Rethrown::killed`] is
    /// `true`. A native killing its own thread should also return
    /// `NativeError::Uncatchable(KILLED)` so nothing runs after it.
    ///
    /// `false` for the main thread (there's
    /// [`interrupt_handle`](Self::interrupt_handle) for that) or one that's
    /// already dead.
    pub fn kill_thread(&mut self, t: ThreadRef) -> bool {
        self.stop_thread(t, Mark::Kill)
    }

    /// [`kill_thread`](Self::kill_thread), but a thread that's running gets to
    /// keep going until it next pauses (a `yield` or a native that waits), and
    /// dies there instead. One that finishes without pausing just finishes. A
    /// suspended one dies right away.
    pub fn cancel_thread(&mut self, t: ThreadRef) -> bool {
        self.stop_thread(t, Mark::Cancel)
    }

    /// How thread `t` ended, or `None` while it's alive.
    pub fn thread_end(&self, t: ThreadRef) -> Option<ThreadEnd> {
        self.heap.thread(t).end
    }

    fn stop_thread(&mut self, t: ThreadRef, mark: Mark) -> bool {
        if t == self.main_thread {
            return false;
        }
        match self.heap.thread(t).status {
            CoStatus::Dead => false,
            CoStatus::Suspended => {
                let end = if mark == Mark::Cancel {
                    ThreadEnd::Cancelled
                } else {
                    ThreadEnd::Killed
                };
                self.end_parked(t, end);
                true
            }
            CoStatus::Running | CoStatus::Normal => {
                let th = self.heap.thread_mut(t);
                // its next yield fails check_yield, which is where a pause
                // looks for the mark, so plain yields don't pay for it
                th.base_depth = usize::MAX;
                match (th.mark, mark) {
                    (Mark::None, _) => {
                        th.mark = mark;
                        self.marked += 1;
                        if mark == Mark::Kill {
                            self.kills += 1;
                        }
                    }
                    // a kill wins over a cancel
                    (Mark::Cancel, Mark::Kill) => {
                        th.mark = Mark::Kill;
                        self.kills += 1;
                    }
                    _ => {}
                }
                // whoever runs next charges straight away, and from then on
                // slices are one charge long until the kill happens
                if mark == Mark::Kill {
                    self.drain_slice();
                }
                true
            }
        }
    }

    /// A parked (or dead) thread dies on the spot: its upvalues close, its
    /// frames go, and none of its code runs. If it's paused inside a coroutine
    /// it resumed, that one goes too, since nothing else can pick it up.
    fn end_parked(&mut self, t: ThreadRef, end: ThreadEnd) {
        let st = self.heap.unpark_thread(t);
        if let Some(inside) = self.heap.thread_mut(t).inside.take()
            && self.heap.thread(inside.co).status == CoStatus::Suspended
        {
            self.end_parked(inside.co, end);
        }
        for (i, u) in &st.open_upvalues {
            let i = *i;
            let v = st.stack.get(i).copied().unwrap_or(Value::Nil);
            u.set(Upvalue::Closed(v));
        }
        self.heap.park_thread(t, ThreadState::default());
        self.finish_thread(t, end);
    }

    /// Records that `t` is dead and how, and clears its mark.
    fn finish_thread(&mut self, t: ThreadRef, end: ThreadEnd) {
        let th = self.heap.thread_mut(t);
        th.status = CoStatus::Dead;
        th.end = Some(end);
        th.finalizers = None;
        th.maker = None;
        if th.mark != Mark::None {
            if th.mark == Mark::Kill {
                self.kills -= 1;
            }
            th.mark = Mark::None;
            self.marked -= 1;
        }
    }

    /// The running thread's mark. A compare while no thread has one.
    #[inline]
    pub(crate) fn current_mark(&self) -> Mark {
        if self.marked == 0 {
            Mark::None
        } else {
            self.heap.thread(self.current).mark
        }
    }

    /// A thread about to park with a kill or cancel waiting dies instead.
    #[inline]
    pub(crate) fn stop_at_pause(&mut self, f: &Frame, pc: usize) -> Result<(), Thrown> {
        if self.current_mark() == Mark::None {
            return Ok(());
        }
        Err(self.stop_thrown(Some((f, pc))))
    }

    /// The error the running thread dies with, raised at `f`'s `pc` (or
    /// wherever it is). The value scripts see is the plain message.
    #[cold]
    pub(crate) fn stop_thrown(&mut self, at: Option<(&Frame, usize)>) -> Thrown {
        let m = if self.current_mark() == Mark::Cancel {
            CANCELLED
        } else {
            KILLED
        };
        let mut t = match at {
            Some((f, pc)) => self.throw(f, pc, m.into()),
            None => self.throw_here(m.into()),
        };
        t.make_uncatchable();
        t.set_value(Value::String(self.heap.intern(m)));
        self.drain_slice();
        t
    }

    /// What resuming `co` gives whoever was paused around it, when it got
    /// killed in the meantime.
    #[cold]
    fn killed_thrown(&mut self, co: ThreadRef) -> Thrown {
        let m = match self.heap.thread(co).end {
            Some(ThreadEnd::Cancelled) => CANCELLED,
            _ => KILLED,
        };
        let mut t = self.throw_here(m.into());
        t.make_uncatchable();
        t.set_value(Value::String(self.heap.intern(m)));
        t
    }

    /// Hands the current budget slice back to the reserve, so the next charge
    /// refills and looks for a kill. The instruction limit stays exact.
    pub(crate) fn drain_slice(&mut self) {
        self.reserve = self.reserve.saturating_add(self.budget);
        self.budget = 0;
    }
}

/// Yielding on the main thread, with what to do about it.
const OUTSIDE_COROUTINE: &str = "attempt to yield from outside a coroutine. Run it inside coroutine.wrap or coroutine.create, or have the host run it as a task";

fn resume_arg_error(got: Value, nargs: usize) -> String {
    let got = if nargs == 0 {
        "no value"
    } else {
        got.type_name()
    };
    format!("invalid argument #1 to 'resume' (thread expected, got {got})")
}

// ─ coroutine.finally ─────────────────────────────────────────────────────────

/// How a coroutine ended, the first argument its callbacks get.
const FINISHED: &str = "finished";
const FAILED: &str = "error";
const CLOSED: &str = "cancelled";

/// The `coroutine.finally` callbacks of a coroutine that's done, newest first.
struct Finalizers {
    /// The callbacks, and then the values, which is only to keep those alive.
    /// Whoever runs these has to root it.
    list: TableRef,
    /// How many still have to run.
    left: usize,
    status: &'static str,
    /// What it returned, or its error.
    values: Rc<[Value]>,
}

impl Finalizers {
    fn new(vm: &mut Vm, list: TableRef, status: &'static str, values: &[Value]) -> Self {
        let left = vm.heap.table(list).len();
        vm.spend(values.len() as u64);
        vm.heap.with_table(list, |t| {
            for &v in values.iter().filter(|v| **v != Value::Nil) {
                let _ = t.push(v);
            }
        });
        Finalizers {
            list,
            left,
            status,
            values: values.into(),
        }
    }

    /// The next one to call, with its arguments. Costs what copying those
    /// does, a native callback wouldn't charge for anything itself.
    fn next(&mut self, vm: &mut Vm) -> Result<(Value, Rets), NativeError> {
        vm.charge(1 + self.values.len() as u64)?;
        let func = vm.heap.table(self.list).get_int(self.left);
        self.left -= 1;
        let mut args = Rets::with_capacity(1 + self.values.len());
        args.push(vm.string(self.status));
        args.extend_from_slice(&self.values);
        Ok((func, args))
    }

    /// The first call, for a `resume` or `close` that gives back `true` and the
    /// coroutine's results, or `false` and an error (a callback's goes first).
    fn start(self, vm: &mut Vm) -> NativeError {
        let keep = Value::Table(self.list);
        match self.step(vm) {
            Err(NativeError::CallThen(mut ct)) => {
                ct.caught = Some(keep);
                NativeError::CallThen(ct)
            }
            Err(e) => e,
            Ok(_) => unreachable!("there's always at least one"),
        }
    }

    fn step(mut self, vm: &mut Vm) -> R {
        if self.left > 0 {
            let (func, args) = self.next(vm)?;
            return Err(NativeError::call_then(func, &args, move |ctx, _| {
                self.step(ctx.vm())
            }));
        }
        if self.status == FAILED {
            return Err(NativeError::Raise {
                value: self.values[0],
                level: 0,
            });
        }
        Ok(Rets::from_slice(&self.values))
    }
}

/// `coroutine.finally(co, callback)`
fn finally(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let co = thread_arg(args, "finally")?;
    let callback = args.get(1).copied().unwrap_or(Value::Nil);
    if callback == Value::Nil {
        return Err("missing argument #2 to 'finally'".into());
    }
    let vm = ctx.vm();
    if vm.is_main_thread(co) {
        return Err("cannot register a finalizer on the main thread".into());
    }
    let thread = vm.heap.thread(co);
    if thread.status == CoStatus::Dead {
        return Err("cannot register a finalizer on dead coroutine".into());
    }
    let list = match thread.finalizers {
        Some(list) => list,
        None => {
            let list = vm.heap.alloc_table(Table::default());
            vm.heap.thread_mut(co).finalizers = Some(list);
            list
        }
    };
    let _ = vm.heap.with_table(list, |t| t.push(callback));
    Ok(Rets::new())
}

// ─ The Library ───────────────────────────────────────────────────────────────

pub(crate) fn install(vm: &mut Vm) {
    let mut table = Table::default();
    let entries: [(&str, crate::NativeFn); 7] = [
        ("create", Rc::new(create)),
        ("status", Rc::new(status)),
        ("running", Rc::new(running)),
        ("isyieldable", Rc::new(isyieldable)),
        ("close", Rc::new(close)),
        ("finally", Rc::new(finally)),
        ("wrap", Rc::new(wrap)),
    ];
    for (name, func) in entries {
        let key = vm.string(name);
        let f = vm.native(name, func);
        let _ = table.set(key, f);
    }
    for (name, special) in [("resume", Special::Resume), ("yield", Special::Yield)] {
        let key = vm.string(name);
        let f = vm.special_function(name, special, Value::Nil);
        let _ = table.set(key, f);
    }
    let t = vm.heap_mut().alloc_table(table);
    vm.add_library(t);
    vm.set_global("coroutine", Value::Table(t));
}

fn thread_arg(args: &[Value], fname: &str) -> Result<ThreadRef, NativeError> {
    match args.first().copied() {
        Some(Value::Thread(t)) => Ok(t),
        other => Err(NativeError::Message(format!(
            "invalid argument #1 to '{fname}' (thread expected, got {})",
            other.map_or("no value", Value::type_name)
        ))),
    }
}

fn body_arg(args: &[Value], fname: &str) -> Result<Value, NativeError> {
    match args.first().copied() {
        Some(f @ Value::Function(_)) => Ok(f),
        other => Err(NativeError::Message(format!(
            "invalid argument #1 to '{fname}' (function expected, got {})",
            other.map_or("no value", Value::type_name)
        ))),
    }
}

fn create(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let body = body_arg(args, "create")?;
    Ok(smallvec![ctx.vm().new_thread(body)])
}

fn wrap(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let body = body_arg(args, "wrap")?;
    let vm = ctx.vm();
    let co = vm.new_thread(body);
    Ok(smallvec![vm.special_function("wrap", Special::Wrapped, co)])
}

fn status(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let t = thread_arg(args, "status")?;
    let name = ctx.heap().thread(t).status().name();
    Ok(smallvec![ctx.string(name)])
}

/// Just the thread, like Luau's (Lua 5.2's also says whether it's the main
/// one)
fn running(ctx: &mut NativeCtx<'_>, _args: &[Value]) -> R {
    Ok(smallvec![Value::Thread(ctx.vm().current)])
}

fn isyieldable(ctx: &mut NativeCtx<'_>, _args: &[Value]) -> R {
    Ok(smallvec![Value::Bool(ctx.vm().is_yieldable())])
}

fn close(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let t = thread_arg(args, "close")?;
    let error = ctx.vm().thread_error(t);
    let vm = ctx.vm();
    if let Some(finalizers) = vm.end_thread(t)? {
        return Err(finalizers.start(vm));
    }
    Ok(match error {
        Some(e) => smallvec![Value::Bool(false), e],
        None => smallvec![Value::Bool(true)],
    })
}
