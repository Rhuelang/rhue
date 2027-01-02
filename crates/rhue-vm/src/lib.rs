//! The Rhue virtual machine, a register-based interpreter for [`Proto`]s.
//!
//! This is part of [Rhue](https://docs.rs/rhue)'s guts. If you're embedding
//! Rhue, use the `rhue` crate, that's the API that stays stable.
//!
//! **Stack and frames.** All registers live in one `Vec<Value>`. Calling a Lua
//! function pushes a `Frame` whose registers start right above the callee's
//! slot (`base`), so the arguments are already where the callee's parameters
//! are. Results get copied back down to the callee's slot. Calls never recurse
//! on the Rust stack, so deep Lua recursion is bounded by [`MAX_FRAMES`] (or a
//! lower cap from [`Vm::set_max_call_depth`]) and not the host's stack size.
//!
//! **Upvalues.** While a captured variable's register is live, closures reach
//! it through an *open* upvalue (a stack index). `CLOSE`, or returning from the
//! frame, copies the value into the cell (*closed*). Open upvalues are kept in
//! a map by stack index, so two closures over the same variable share one cell.
//!
//! **Errors.** A raised error carries a Lua value (for `pcall`) and a
//! [`RuntimeError`] (for the host). `pcall` marks the frame it starts as
//! *protected*, and raising unwinds frames (closing their upvalues) until it
//! hits one, whose caller then gets `false, value`.
//!
//! **Garbage collection.** At the top of the dispatch loop (a safe point, every
//! live value is in a register, a frame, a global, an upvalue cell or a host
//! pin) the VM collects once the heap grows past its threshold.

// the only unsafe is the dispatch loop's, and only with `unsafe-dispatch` on
#![cfg_attr(not(feature = "unsafe-dispatch"), forbid(unsafe_code))]

mod bitlib;
mod buffer;
mod callback;
mod callthen;
#[cfg(feature = "unsafe-dispatch")]
mod checked;
mod clock;
mod closures;
mod coroutine;
mod debug;
mod debuglib;
mod envname;
mod fastcall;
mod frames;
pub mod hash;
mod hashpart;
pub mod heap;
mod meta;
mod oslib;
pub mod pattern;
mod random;
mod regs;
mod reload;
mod stdlib;
mod strpack;
mod strpat;
pub mod table;
mod value;
mod vectorlib;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use hash::{FxHashMap, FxIndexMap};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Waker;

pub use coroutine::Pause;
use debug::Spot;
pub use debug::{DebugCtx, DebugEvent, DebugHook, FrameInfo, HookMask};
pub use envname::EnvName;
use frames::Frames;
pub use heap::{
    BufRef, CoStatus, Constants, Fast, FastFn, FnRef, Function, GcRoot, Heap, HeapStats,
    LuaClosure, Native, NativeFn, Plain, PlainFn, Rets, Special, StrRef, TableRef, Thread,
    ThreadEnd, ThreadRef, UdRef, UpvalRef, Upvalue, UserData,
};
pub use reload::SwapStats;
pub use smallvec::{SmallVec, smallvec};
pub use stdlib::Deprecated;
pub use table::{Key, KeyError, Table};
pub use value::{Value, vector_text};

use rhue_bytecode::{
    ArithOp, Constant, Instr, Op, Proto, arith, format_number, push_number, write_number,
};
use rhue_common::{Diagnostic, SourceFile, Span};

/// Max call depth before `stack overflow`, unless a host sets a lower one
/// with [`Vm::set_max_call_depth`].
pub const MAX_FRAMES: usize = 10_000;
/// Max stack slots across all frames.
pub const MAX_STACK: usize = 1_000_000;

/// One entry of a runtime error's traceback: a function and where it was (for
/// callers, the call site).
#[derive(Clone, Debug, PartialEq)]
pub struct TraceEntry {
    /// How the traceback shows it: `` `name` ``, `<main>`, plus any tail call
    /// notes.
    pub function: String,
    /// Just the name: `<main>` for a chunk, `<anonymous>` if it has none.
    pub name: String,
    pub span: Span,
    pub source: Rc<SourceFile>,
}

/// An error raised while running bytecode.
#[derive(Clone, Debug, PartialEq)]
pub struct RuntimeError {
    pub message: String,
    pub span: Span,
    /// The source `span` refers to.
    pub source: Rc<SourceFile>,
    /// Innermost first, the failing function and then each caller.
    pub traceback: Vec<TraceEntry>,
}

impl RuntimeError {
    pub fn to_diagnostic(&self) -> Diagnostic {
        let mut d = Diagnostic::error(&self.message, self.span).with_label("error raised here");
        if self.traceback.len() > 1 {
            d = d.with_note(self.traceback_text());
        }
        d
    }

    /// `stack traceback:` and then one line per frame. Runs of identical frames
    /// (deep recursion) collapse into one line with a count, and really long
    /// traces keep their first and last few entries.
    pub fn traceback_text(&self) -> String {
        let mut groups: Vec<(usize, &TraceEntry, usize)> = Vec::new();
        for (i, e) in self.traceback.iter().enumerate() {
            match groups.last_mut() {
                Some((_, last, count))
                    if i > 1 && last.function == e.function && last.span == e.span =>
                {
                    *count += 1
                }
                _ => groups.push((i, e, 1)),
            }
        }
        const HEAD: usize = 8;
        const TAIL: usize = 3;
        let mut lines = vec!["stack traceback:".to_string()];
        let line = |(i, e, count): &(usize, &TraceEntry, usize)| {
            let mut l = trace_line(e, *i > 0);
            if *count > 1 {
                l.push_str(&format!(" (repeated {count} times)"));
            }
            l
        };
        if groups.len() <= HEAD + TAIL + 1 {
            lines.extend(groups.iter().map(line));
        } else {
            lines.extend(groups[..HEAD].iter().map(line));
            lines.push(format!("  ... {} more", groups.len() - HEAD - TAIL));
            lines.extend(groups[groups.len() - TAIL..].iter().map(line));
        }
        lines.join("\n")
    }
}

fn trace_line(e: &TraceEntry, is_caller: bool) -> String {
    let (line, col) = e.source.line_col(e.span.start);
    let verb = if is_caller { "called from" } else { "in" };
    format!("  {verb} {} ({}:{line}:{col})", e.function, e.source.name)
}

impl std::fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RuntimeError {}

/// An error raised by a native function.
#[derive(Clone, Debug, PartialEq)]
pub enum NativeError {
    /// A message. Becomes `"file:line: message"` when `pcall` catches it.
    Message(String),
    /// `error(value, level)`, raise any value. Strings get a position prefix
    /// for `level` 1 (where `error` was called) or 2 (the caller of that
    /// function), level 0 adds none.
    Raise { value: Value, level: u32 },
    /// An error from a function the native called through [`NativeCtx::call`],
    /// passed on as-is (same value, same traceback).
    Rethrow(Box<Rethrown>),
    /// The memory limit would be exceeded (see [`NativeCtx::reserve`]). Scripts
    /// can't catch it.
    OutOfMemory,
    /// An error scripts can't catch, like running out of instructions or
    /// getting interrupted (see [`NativeCtx::charge`]).
    Uncatchable(String),
    /// Not an error. Suspends the running coroutine and hands these values to
    /// whoever resumed it (like `coroutine.yield`), and the values the next
    /// resume passes become the native's results. Only works when a script
    /// called the native directly, in a coroutine. Anywhere else it fails the
    /// same way yielding across an R-call boundary would.
    Yield(Rets),
    /// Not an error. Calls a function and hands its results to a continuation,
    /// whose own results become the native's (see [`NativeError::call_then`]).
    CallThen(Box<CallThen>),
}

/// What runs after a [`NativeError::call_then`] call returns.
pub type Then = Box<dyn FnOnce(&mut NativeCtx<'_>, &[Value]) -> Result<Rets, NativeError>>;

/// A call for the VM to make on a native's behalf, and what to do with its
/// results (see [`NativeError::call_then`]).
#[derive(Clone)]
pub struct CallThen {
    func: Value,
    args: Rets,
    then: Rc<Cell<Option<Then>>>,
    /// Set when the native catches errors itself, like `coroutine.resume`: it
    /// gives `true` and the results, or `false` and the error. What's in here
    /// stays alive until then.
    caught: Option<Value>,
}

impl CallThen {
    /// A call whose results go through as they are.
    fn pass(func: Value, args: &[Value]) -> Self {
        let then: Then = Box::new(|_, values| Ok(Rets::from_slice(values)));
        CallThen {
            func,
            args: Rets::from_slice(args),
            then: Rc::new(Cell::new(Some(then))),
            caught: None,
        }
    }

    /// The function and its arguments, and the continuation (`None` once a
    /// copy of this already ran it).
    fn take(self) -> (Value, Rets, Option<Then>) {
        (self.func, self.args, self.then.take())
    }
}

impl std::fmt::Debug for CallThen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CallThen")
            .field("func", &self.func)
            .field("args", &self.args)
            .finish_non_exhaustive()
    }
}

impl PartialEq for CallThen {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.then, &other.then)
    }
}

impl NativeError {
    /// Calls `func` with `args`, then runs `then` with its results, and what
    /// `then` returns is what the native returns. Unlike [`NativeCtx::call`]
    /// the call isn't nested in the native: when a script called the native
    /// directly, `func` runs in the script's own dispatch loop, so it can yield
    /// (or wait on the host) like anything else the script calls. `then` can
    /// chain another `call_then` or yield itself. An error in `func` goes up as
    /// if the native raised it. Called any other way (from another native, as
    /// a property getter) it still works, `func` just runs to the end first.
    ///
    /// Values `then` captures aren't rooted while `func` runs, keep them
    /// somewhere the collector can see.
    pub fn call_then(
        func: Value,
        args: &[Value],
        then: impl FnOnce(&mut NativeCtx<'_>, &[Value]) -> Result<Rets, NativeError> + 'static,
    ) -> Self {
        NativeError::CallThen(Box::new(CallThen {
            func,
            args: Rets::from_slice(args),
            then: Rc::new(Cell::new(Some(Box::new(then)))),
            caught: None,
        }))
    }
}

/// A continuation waiting on its call's frame (see [`NativeError::call_then`]).
pub(crate) struct ThenWait {
    then: Then,
    /// Where the native's results go, and whether `pcall` sits around it.
    dest: coroutine::Parked,
    /// Set when the native ran as a metamethod, the result goes on from there.
    meta: Option<meta::MetaDest>,
    /// `frames.len()` while the call's frame runs.
    depth: usize,
}

/// An error that escaped a [`NativeCtx::call`]. Return it (as
/// `NativeError::Rethrow`, which `?` does) to let it keep going up, or inspect
/// it to handle it.
#[derive(Clone, Debug, PartialEq)]
pub struct Rethrown(Thrown);

impl Rethrown {
    /// The value `pcall` would see.
    pub fn value(&self) -> Value {
        self.0.value()
    }

    /// The host-facing error, with its traceback.
    pub fn error(&self) -> &RuntimeError {
        self.0.error()
    }

    /// `false` for errors scripts can't catch (the instruction limit).
    pub fn catchable(&self) -> bool {
        self.0.catchable()
    }

    /// Whether this is a thread being killed or cancelled (see
    /// [`Vm::kill_thread`]) rather than an error.
    pub fn killed(&self) -> bool {
        self.0.is_kill()
    }
}

impl From<String> for NativeError {
    fn from(m: String) -> Self {
        NativeError::Message(m)
    }
}

impl From<&str> for NativeError {
    fn from(m: &str) -> Self {
        NativeError::Message(m.to_string())
    }
}

/// What a native can touch while it runs: the heap, output, and (through
/// [`call`](Self::call)) other functions, scripts included.
///
/// **Rooting.** The arguments a native gets stay rooted for the whole call. A
/// value the native makes or takes out of a table isn't rooted by itself, so if
/// the native calls back into a script while holding one only in a Rust
/// variable, the collector might free it. Keep it in a rooted table, or pass it
/// to [`root`](Self::root).
pub struct NativeCtx<'a> {
    vm: &'a mut Vm,
    /// The Lua frame that called this native, if any. It only moves into the
    /// VM's frame list when the native reaches the whole VM (to call a
    /// function, say), since tracebacks and the collector have to see it there,
    /// but most natives never get that far so they skip the move.
    caller: Option<&'a mut Frame>,
    parked: bool,
}

impl Drop for NativeCtx<'_> {
    fn drop(&mut self) {
        if self.parked
            && let Some(f) = self.caller.as_deref_mut()
        {
            self.vm.unpark(f);
        }
    }
}

/// A native's calling frame, split off from its [`NativeCtx`] so the host
/// layer can hold the VM and park the frame later, only when it needs to.
#[doc(hidden)]
pub struct Parker<'a> {
    caller: Option<&'a mut Frame>,
    parked: &'a mut bool,
}

impl Parker<'_> {
    /// Moves the calling frame into `vm`'s frame list (once). `vm` has to be
    /// the one the native runs in.
    #[inline]
    pub fn park(&mut self, vm: &mut Vm) {
        if !*self.parked
            && let Some(f) = self.caller.as_deref_mut()
        {
            park_frame(vm, f);
            *self.parked = true;
        }
    }
}

/// Arguments past the parameters, for `...` in `new`.
#[inline(never)]
fn keep_varargs(new: &mut FrameData, extra: &[Value]) {
    new.varargs.extend_from_slice(extra);
}

#[inline(never)]
fn park_frame(vm: &mut Vm, f: &mut Frame) {
    vm.park(f);
}

impl NativeCtx<'_> {
    /// Moves the calling frame into the VM's frame list (once).
    fn park(&mut self) {
        if !self.parked
            && let Some(f) = self.caller.as_deref_mut()
        {
            park_frame(self.vm, f);
            self.parked = true;
        }
    }

    /// The VM without parking the caller, plus what parks it later. Whoever
    /// holds the VM has to park before running a script, collecting garbage
    /// or looking at the call stack.
    #[doc(hidden)]
    pub fn split(&mut self) -> (&mut Vm, Parker<'_>) {
        (
            self.vm,
            Parker {
                caller: self.caller.as_deref_mut(),
                parked: &mut self.parked,
            },
        )
    }

    pub fn heap(&self) -> &Heap {
        &self.vm.heap
    }

    pub fn heap_mut(&mut self) -> &mut Heap {
        &mut self.vm.heap
    }

    /// `tostring` through `__tostring`. The string it returned, or `None` when
    /// `v` has no `__tostring`.
    pub fn tostring_meta(&mut self, v: Value) -> Result<Option<Value>, NativeError> {
        let has_meta = match v {
            Value::Table(t) => self.vm.heap.table(t).meta().is_some(),
            Value::UserData(u) => self.vm.ud_meta(u).is_some(),
            _ => false,
        };
        if has_meta {
            self.park();
            return self.vm.tostring_meta(v);
        }
        Ok(None)
    }

    /// Checks that `bytes` more can be allocated under the memory limit, for a
    /// native about to build something big (`string.rep`, `table.concat`).
    /// Fails with [`NativeError::OutOfMemory`].
    pub fn reserve(&self, bytes: usize) -> Result<(), NativeError> {
        if self.vm.heap.would_exceed(bytes) {
            Err(NativeError::OutOfMemory)
        } else {
            Ok(())
        }
    }

    /// Charges `n` instructions to the script's budget, for a native whose work
    /// grows with its arguments (`table.move` over a huge range, say). Without
    /// this, time spent in a native is free and an interrupt can't reach it.
    /// Fails once the budget's gone or the script got interrupted.
    pub fn charge(&mut self, n: u64) -> Result<(), NativeError> {
        self.vm.charge(n)
    }

    /// [`charge`](Self::charge) for work that's bounded by something already in
    /// memory (one pass over a string or a table). It never fails, the next
    /// instruction stops instead.
    #[inline]
    pub(crate) fn spend(&mut self, n: u64) {
        self.vm.spend(n);
    }

    /// Spends what going over `n` bytes once costs.
    #[inline]
    pub(crate) fn spend_bytes(&mut self, n: usize) {
        self.vm.spend_bytes(n);
    }

    /// Takes the rest of the script's budget out of the VM, for a loop that
    /// counts its own steps (see [`Meter`]). Give it back with
    /// [`return_budget`](Self::return_budget) before calling anything.
    pub fn meter(&mut self) -> Rc<Meter> {
        // the VM keeps one around, so taking it doesn't touch the interrupt's
        // reference count
        let vm = &mut *self.vm;
        let meter = vm.meter.clone();
        meter.load(vm.budget, vm.reserve);
        vm.budget = 0;
        vm.reserve = 0;
        meter
    }

    /// Puts what's left of `meter`'s budget back into the VM. The meter is
    /// empty afterwards, refill it with [`refill`](Self::refill).
    pub fn return_budget(&mut self, meter: &Meter) {
        // what the native spent comes out of the slice it started on, so a loop
        // that keeps calling natives still runs it dry and gets the interrupt
        // checked
        let left = meter.drain();
        let used = meter.taken.get().saturating_sub(left);
        let vm = &mut *self.vm;
        vm.budget = meter.slice.get().saturating_sub(used).min(left);
        vm.reserve = left - vm.budget;
    }

    /// Takes the budget back out into `meter` (after a
    /// [`return_budget`](Self::return_budget)).
    pub fn refill(&mut self, meter: &Meter) {
        let vm = &mut *self.vm;
        meter.load(vm.budget, vm.reserve);
        vm.budget = 0;
        vm.reserve = 0;
    }

    /// The VM this native runs in.
    pub fn vm(&mut self) -> &mut Vm {
        self.park();
        self.vm
    }

    /// Formats a value like `tostring`.
    pub fn display(&self, v: Value) -> String {
        v.display(&self.vm.heap)
    }

    pub fn string(&mut self, text: &str) -> Value {
        self.spend_bytes(text.len());
        Value::String(self.vm.heap.intern(text))
    }

    /// `n` as a string, like `tostring` does it.
    pub(crate) fn number_string(&mut self, n: f64) -> StrRef {
        let mut text = take_scratch(&mut self.vm.scratch);
        push_number(&mut text, n);
        let s = self.vm.heap.intern_utf8(&text);
        self.vm.scratch = text;
        s
    }

    /// A string with these bytes, which don't have to be UTF-8.
    pub fn string_from_bytes(&mut self, bytes: &[u8]) -> Value {
        self.spend_bytes(bytes.len());
        Value::String(self.vm.heap.intern_bytes(bytes))
    }

    pub fn str(&self, v: Value) -> Option<&str> {
        match v {
            Value::String(s) => Some(self.vm.heap.get(s)),
            _ => None,
        }
    }

    pub fn new_table(&mut self, table: Table) -> Value {
        Value::Table(self.vm.heap.alloc_table(table))
    }

    /// Writes a line of output (where `print` goes).
    pub fn print(&mut self, line: &str) {
        (self.vm.output)(line);
    }

    /// Keeps `v` alive until this native returns.
    pub fn root(&mut self, v: Value) {
        self.vm.native_roots.push(v);
    }

    /// Calls any function value (a script function, a native, `pcall`) and
    /// returns all its results. An error comes back as `NativeError::Rethrow`,
    /// and returning it with `?` lets it propagate.
    pub fn call(&mut self, func: Value, args: &[Value]) -> Result<Rets, NativeError> {
        self.park();
        self.vm
            .call_top_thrown(func, args)
            .map_err(|t| NativeError::Rethrow(Box::new(Rethrown(t))))
    }
}

const SPENT_THEN: &str = "a call_then's continuation can only run once";

/// A `GETIMPORT`'s value (`math.floor`), good while `Vm::globals_epoch` is
/// still `epoch`.
#[derive(Clone, Copy)]
struct Import {
    global: StrRef,
    field: StrRef,
    value: Value,
    epoch: u64,
}

/// A call in progress. Boxed so calls and returns swap a pointer, the frame
/// itself never moves. [`Frames`] has the waiting ones and reuses the rest.
pub(crate) struct Frame(Box<FrameData>);

impl std::ops::Deref for Frame {
    type Target = FrameData;

    #[inline(always)]
    fn deref(&self) -> &FrameData {
        &self.0
    }
}

impl std::ops::DerefMut for Frame {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut FrameData {
        &mut self.0
    }
}

pub(crate) struct FrameData {
    closure: FnRef,
    /// The closure's prototype, constants and upvalues.
    cl: Rc<LuaClosure>,
    pc: u32,
    /// Absolute stack index of register 0.
    base: u32,
    /// Arguments past the declared parameters, for `...`. The next call to use
    /// this frame gets the buffer too.
    varargs: Vec<Value>,
    /// Where results go (the callee's own slot) and how many the caller wants
    /// (`ALL_RESULTS` means all, which sets `top`).
    ret_to: u32,
    ret_want: u32,
    /// Started by `pcall`. Errors stop here, and normal results get a leading
    /// `true`.
    protected: bool,
    /// Started by `xpcall` (and protected): an error goes through the handler
    /// waiting at `ret_to` first.
    xpcall: bool,
    /// What happens once the frame returns, past handing back its results.
    after: After,
    /// The debug hook was told about this call.
    call_reported: bool,
    /// `RETURN` can take its short way out: the caller wants one result, and
    /// there's nothing to do besides handing it over. Only `push_plain` sets
    /// this, so there's always a caller in the same `run`.
    plain: bool,
    /// Set when this frame got entered by tail calls: where they came from, for
    /// tracebacks (their frames are gone). Reused, not reallocated, by each
    /// tail call after.
    trail: Option<Box<TailTrail>>,
}

/// The most recent tail calls that led to a frame, newest first.
#[derive(Default)]
struct TailTrail {
    sites: [Option<TailSite>; 2],
    /// Older tail calls that don't fit anymore.
    elided: u32,
}

#[derive(Clone, Copy)]
struct TailSite {
    closure: FnRef,
    /// Past the `TAILCALL`, like a waiting caller's `pc`.
    pc: u32,
}

impl TailTrail {
    fn push(&mut self, site: TailSite) {
        if self.sites[1].is_some() {
            self.elided += 1;
        }
        self.sites[1] = self.sites[0];
        self.sites[0] = Some(site);
    }
}

/// What a frame's return does besides handing its results back.
#[derive(Clone, Copy, PartialEq, Eq)]
enum After {
    Nothing,
    /// A metamethod frame for `__eq`/`__lt`/`__le`, its first result decides
    /// the caller's jump (`Cond(expected)`).
    Cond(bool),
    /// A `__len` frame, its first result has to be a number.
    Len,
    /// A `call_then`'s call, the native's continuation runs next (it's the
    /// last in the thread's `thens`).
    Then,
}

const ALL_RESULTS: u32 = u32::MAX;

/// The VM's scratch buffer, emptied. One that got huge gets dropped instead of
/// holding on to its memory (a free function so the register window can stay
/// borrowed)
#[inline]
fn take_scratch(scratch: &mut Vec<u8>) -> Vec<u8> {
    let mut out = std::mem::take(scratch);
    if out.capacity() > 64 * 1024 {
        out = Vec::new();
    }
    out.clear();
    out
}

/// `l .. r` for text and numbers, `None` if [`Vm::concat_slow`] has to do it.
/// The result's bytes stay in `scratch`.
#[inline(never)]
fn concat_text(heap: &mut Heap, scratch: &mut Vec<u8>, l: Value, r: Value) -> Option<StrRef> {
    let mut out = take_scratch(scratch);
    let mut plain = true;
    for v in [l, r] {
        match v {
            // one lookup for all of it, they add up
            Value::String(s) => match heap.text_bytes(s) {
                Some(t) if !heap.would_exceed(out.len() + t.len()) => out.extend_from_slice(t),
                _ => plain = false,
            },
            Value::Number(n) => push_number(&mut out, n),
            _ => plain = false,
        }
    }
    let s = plain.then(|| heap.intern_utf8(&out));
    *scratch = out;
    s
}

impl FrameData {
    /// The values this frame keeps alive besides its registers.
    pub(crate) fn for_each_root(&self, mut mark: impl FnMut(Value)) {
        mark(Value::Function(self.closure));
        if let Some(trail) = &self.trail {
            for site in trail.sites.iter().flatten() {
                mark(Value::Function(site.closure));
            }
        }
        for &v in &self.varargs {
            mark(v);
        }
    }

    fn proto(&self) -> &Proto {
        &self.cl.proto
    }

    fn pc(&self) -> usize {
        self.pc as usize
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "pcs stay far under u32, code is capped"
    )]
    fn set_pc(&mut self, pc: usize) {
        self.pc = pc as u32;
    }

    fn base(&self) -> usize {
        self.base as usize
    }

    fn ret_to(&self) -> usize {
        self.ret_to as usize
    }

    fn ret_want(&self) -> Option<usize> {
        (self.ret_want != ALL_RESULTS).then_some(self.ret_want as usize)
    }
}

/// Something on its way up the stack: a raised error, or `None` for a
/// `coroutine.yield` suspending the running coroutine (that passes through to
/// the coroutine's base dispatch loop). One pointer, so calls that don't fail
/// hand back next to nothing and a yield doesn't build anything.
#[derive(Clone, Debug, PartialEq)]
struct Thrown(Option<Box<Raised>>);

#[derive(Clone, Debug, PartialEq)]
struct Raised {
    error: RuntimeError,
    /// The Lua value `pcall` hands back.
    value: Value,
    /// Instruction-limit errors can't be caught by scripts.
    catchable: bool,
    /// The instruction that failed, if it's one of the running frame's own. The
    /// frame's `pc` isn't kept up to date for those.
    at: Option<usize>,
}

impl Thrown {
    fn new(error: RuntimeError, value: Value, catchable: bool) -> Thrown {
        Thrown(Some(Box::new(Raised {
            error,
            value,
            catchable,
            at: None,
        })))
    }

    fn failed_at(mut self, pc: usize) -> Thrown {
        if let Some(r) = &mut self.0 {
            r.at = Some(pc);
        }
        self
    }

    fn take_at(&mut self) -> Option<usize> {
        self.0.as_mut()?.at.take()
    }

    fn yield_signal() -> Thrown {
        Thrown(None)
    }

    fn yielding(&self) -> bool {
        self.0.is_none()
    }

    /// Whether `pcall` stops it. Nothing catches a yield.
    fn catchable(&self) -> bool {
        self.0.as_ref().is_some_and(|r| r.catchable)
    }

    fn make_uncatchable(&mut self) {
        if let Some(r) = &mut self.0 {
            r.catchable = false;
        }
    }

    fn value(&self) -> Value {
        self.0.as_ref().map_or(Value::Nil, |r| r.value)
    }

    fn set_value(&mut self, value: Value) {
        if let Some(r) = &mut self.0 {
            r.value = value;
        }
    }

    fn message(&self) -> &str {
        self.0.as_ref().map_or("", |r| &r.error.message)
    }

    /// Only for errors. A yield stops at `resume_thread`, before anything looks
    /// at what it is.
    fn error(&self) -> &RuntimeError {
        &self.0.as_ref().expect("a yield isn't an error").error
    }

    /// Same.
    fn into_error(self) -> RuntimeError {
        self.0.expect("a yield isn't an error").error
    }

    /// A thread being killed or cancelled, which stops at the thread's edge.
    fn is_kill(&self) -> bool {
        self.0.as_ref().is_some_and(|r| {
            !r.catchable && (r.error.message == KILLED || r.error.message == CANCELLED)
        })
    }
}

/// An object kept alive for the host (see [`Vm::pin`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PinKey {
    Table(TableRef),
    Function(FnRef),
    UserData(UdRef),
    Thread(ThreadRef),
    Buffer(BufRef),
}

/// A userdata class: how scripts see its objects. `obj.field` calls a
/// getter, `obj.field = v` a setter, and `obj:method(...)` finds a function
/// here. Natives get the object itself as their first argument.
struct Class {
    name: Rc<str>,
    parent: Option<u32>,
    children: Vec<u32>,
    /// The Rust type every object in this class tree holds.
    holds: std::any::TypeId,
    /// Own and inherited members, flattened. A slot never moves: inherited
    /// members keep their parent's slot and new ones get appended.
    members: Vec<(StrRef, Member)>,
    by_name: FxHashMap<StrRef, u32>,
    /// The names this class defines itself, which a parent's member of the
    /// same name doesn't replace.
    own: std::collections::HashSet<StrRef, hash::FxBuildHasher>,
    /// Called with the object and the name when a read finds no member. Its
    /// own or the nearest ancestor's, copied down like members are.
    index: Option<NativeFn>,
    own_index: bool,
    /// The operators (`__add`, `__eq`, ...), as a metatable scripts can't get
    /// at. Made with the first one, copied down like members are.
    meta: Option<TableRef>,
    /// The operators this class defines itself.
    own_ops: std::collections::HashSet<StrRef, hash::FxBuildHasher>,
}

/// The metamethods a host class can have.
pub const CLASS_OPERATORS: [&str; 16] = [
    "__add",
    "__sub",
    "__mul",
    "__div",
    "__idiv",
    "__mod",
    "__pow",
    "__unm",
    "__concat",
    "__len",
    "__eq",
    "__lt",
    "__le",
    "__tostring",
    "__call",
    "__iter",
];

#[derive(Clone)]
enum Member {
    Method(Value),
    Property {
        get: Option<Accessor<FieldGet>>,
        set: Option<Accessor<FieldSet>>,
    },
}

/// A property's getter or setter: the native, plus maybe a shortcut that
/// skips the native call for the values it can handle.
#[derive(Clone)]
struct Accessor<F> {
    full: NativeFn,
    field: Option<F>,
}

impl<F> Accessor<F> {
    fn new(full: NativeFn, field: Option<F>) -> Self {
        Accessor { full, field }
    }
}

/// A getter that reads a host object's data directly, no native call. `None`
/// hands the read to the property's full getter (which also makes any error).
pub type FieldGet = Rc<dyn Fn(&dyn std::any::Any) -> Option<Value>>;

/// A setter that writes a host object's data directly. `false` hands the write
/// to the full setter.
pub type FieldSet = Rc<dyn Fn(&dyn std::any::Any, Value) -> bool>;

impl Class {
    fn member(&self, k: StrRef) -> Option<&Member> {
        self.by_name
            .get(&k)
            .map(|&slot| &self.members[slot as usize].1)
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "a class has nowhere near u32::MAX members"
    )]
    fn put(&mut self, k: StrRef, m: Member) {
        match self.by_name.get(&k) {
            Some(&slot) => self.members[slot as usize].1 = m,
            None => {
                self.by_name.insert(k, self.members.len() as u32);
                self.members.push((k, m));
            }
        }
    }
}

type PinTable = Rc<RefCell<Pins>>;

/// How many unused pin allocations the table keeps for reuse.
const SPARE_PINS: usize = 64;

/// What the host has pinned.
#[derive(Default)]
struct Pins {
    /// One slot per [`PinData`], `None` once its pin's gone. Something pinned
    /// twice is in here twice.
    keys: Vec<Option<PinKey>>,
    /// Slots nothing owns (a spare allocation keeps its own).
    free: Vec<usize>,
    /// Allocations from dropped pins, so passing a table or object to a
    /// native over and over doesn't malloc every time. Nothing else holds
    /// them (strong count 1, no weak ones), so they can be reused in place.
    spare: Vec<Rc<PinData>>,
}

/// The bit marking an instruction cache cell as a userdata method's class and
/// slot, see [`ud_method`].
const UD_CACHED: u32 = 1 << 31;

/// Method `k` of userdata `u` for `SELF`, through the instruction's cache
/// cell `hint`, or `None` if `k` isn't a method (then the usual path
/// handles it). A userdata cell is [`UD_CACHED`], a 15-bit class id and a
/// 16-bit slot. Slots never move, so a matching class mostly means the
/// slot's right, but a chunk can run in more than one VM, so the slot's
/// name gets checked too. Tables keep a hash index in the same cell and
/// it's never this big, so the two just miss each other. Classes past 32,767
/// and members past 65,535 don't get cached.
///
/// Only `SELF` has this. An arm like it in `GETFIELD` and `SETFIELD` made
/// the dispatch loop slower for every script, userdata or not.
#[inline]
fn ud_method(
    heap: &Heap,
    classes: &[Class],
    u: UdRef,
    k: StrRef,
    hint: &Cell<u32>,
) -> Option<Value> {
    let id = heap.userdata(u).type_id;
    let class = &classes[id as usize];
    let h = hint.get();
    if h & UD_CACHED != 0
        && (h >> 16) & 0x7fff == id
        && let Some((name, Member::Method(m))) = class.members.get((h & 0xffff) as usize)
        && *name == k
    {
        return Some(*m);
    }
    let slot = *class.by_name.get(&k)?;
    if id <= 0x7fff && slot <= 0xffff {
        hint.set(UD_CACHED | id << 16 | slot);
    }
    match &class.members[slot as usize].1 {
        Member::Method(m) => Some(*m),
        Member::Property { .. } => None,
    }
}

/// How much of the instruction budget gets handed out at once. Every time a
/// slice runs out the VM checks for an [`Interrupt`], so scripts notice one
/// within about this many loop iterations or calls.
const BUDGET_SLICE: u64 = 1 << 14;

/// The error a script stops with when it gets interrupted.
pub const INTERRUPTED: &str = "script interrupted";

/// The error a thread dies with when [`Vm::kill_thread`] gets it. Scripts
/// can't catch it, and it stops at the thread's edge.
pub const KILLED: &str = "thread killed";

/// The same for [`Vm::cancel_thread`].
pub const CANCELLED: &str = "thread cancelled";

fn limit_message(limit: Option<u64>) -> String {
    format!(
        "script exceeded its instruction limit ({})",
        limit.unwrap_or(u64::MAX)
    )
}

/// How many steps a [`Meter`] takes between looks at the interrupt flag.
const METER_CHECK: u64 = 1 << 12;

/// What a frame in a traceback costs, they all get their names and positions
/// looked up.
pub(crate) const TRACE_COST: u64 = 4;

/// How many bytes a built-in goes over for one instruction's worth of budget.
pub(crate) const BYTES_PER_INSTRUCTION: usize = 64;

/// Instruction budget a native takes out of the VM (see [`NativeCtx::meter`])
/// to count steps of its own long loop without going through the
/// [`NativeCtx`] every time, the pattern matcher's backtracking say. Hand it
/// back with [`NativeCtx::return_budget`] before anything else runs, scripts
/// included.
#[derive(Debug)]
pub struct Meter {
    /// Steps left before the next look at the interrupt flag.
    chunk: Cell<u64>,
    /// The rest of the budget, past `chunk`.
    rest: Cell<u64>,
    limit: Cell<Option<u64>>,
    interrupt: Option<Arc<Interrupt>>,
    /// Whether it ran out (or got interrupted), so the error it gave isn't
    /// one scripts can catch.
    stopped: Cell<bool>,
    /// What was left of the VM's slice, and of the whole budget, when the
    /// meter took it. Handing back a fresh slice instead would mean the VM
    /// never runs one dry, and the interrupt only gets read when it does.
    slice: Cell<u64>,
    taken: Cell<u64>,
}

impl Meter {
    fn with_budget(left: u64, limit: Option<u64>, interrupt: Option<Arc<Interrupt>>) -> Self {
        // the first chunk skips the interrupt check, the VM just did one or is
        // about to
        let chunk = left.min(METER_CHECK);
        Meter {
            chunk: Cell::new(chunk),
            rest: Cell::new(left - chunk),
            limit: Cell::new(limit),
            interrupt,
            stopped: Cell::new(false),
            slice: Cell::new(0),
            taken: Cell::new(0),
        }
    }

    /// A meter that never runs out, for code with no VM around.
    pub fn unlimited() -> Self {
        Self::with_budget(u64::MAX, None, None)
    }

    /// Spends one step. Fails once the budget's gone or the script got
    /// interrupted. The error's a plain `String` so a matcher's results stay
    /// small, turn it into the right [`NativeError`] with [`fail`](Self::fail).
    #[inline]
    pub fn tick(&self) -> Result<(), String> {
        let c = self.chunk.get();
        if c == 0 {
            return self.next_chunk();
        }
        self.chunk.set(c - 1);
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn next_chunk(&self) -> Result<(), String> {
        if self.interrupt.as_ref().is_some_and(|i| i.take()) {
            self.stopped.set(true);
            return Err(INTERRUPTED.into());
        }
        let rest = self.rest.get();
        if rest == 0 {
            self.stopped.set(true);
            return Err(limit_message(self.limit.get()));
        }
        let take = rest.min(METER_CHECK);
        self.rest.set(rest - take);
        // this step comes out of the new chunk
        self.chunk.set(take - 1);
        Ok(())
    }

    /// Spends `n` steps at once, fails like [`tick`](Self::tick).
    pub fn charge(&self, mut n: u64) -> Result<(), String> {
        while n > self.chunk.get() {
            n -= self.chunk.replace(0);
            // this one takes a step too
            self.next_chunk()?;
            n -= 1;
        }
        self.chunk.set(self.chunk.get() - n);
        Ok(())
    }

    /// Takes up to a chunk of steps out at once, for a loop that keeps its own
    /// count (give back what it doesn't use with [`give_back`](Self::give_back)).
    /// Fails like [`tick`](Self::tick) when there's nothing left.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "stack slots and pcs stay far under u32 (the stack and code are capped), opcodes are a byte"
    )]
    pub fn take_chunk(&self) -> Result<u32, String> {
        if self.chunk.get() == 0 {
            self.next_chunk()?;
            // next_chunk spent one step for its caller, this one's the caller
            self.chunk.set(self.chunk.get() + 1);
        }
        Ok(self.chunk.replace(0) as u32)
    }

    /// Returns steps taken with [`take_chunk`](Self::take_chunk) and not used.
    pub fn give_back(&self, steps: u32) {
        self.chunk.set(self.chunk.get() + u64::from(steps));
    }

    /// The error for a message that came out of code using this meter: one
    /// scripts can't catch if the meter's the one that stopped it.
    pub fn fail(&self, message: String) -> NativeError {
        if self.stopped.get() {
            NativeError::Uncatchable(message)
        } else {
            NativeError::Message(message)
        }
    }

    /// Loads the VM's budget into the meter, for a fresh use: `slice` is what
    /// was left of the current slice, `reserve` the rest.
    fn load(&self, slice: u64, reserve: u64) {
        let left = slice.saturating_add(reserve);
        let chunk = left.min(METER_CHECK);
        self.chunk.set(chunk);
        self.rest.set(left - chunk);
        self.stopped.set(false);
        self.slice.set(slice);
        self.taken.set(left);
    }

    /// Takes everything that's left out of the meter.
    fn drain(&self) -> u64 {
        self.chunk.replace(0).saturating_add(self.rest.replace(0))
    }
}

/// Stops a VM's running script from another task or thread. The script fails
/// with [`INTERRUPTED`] (which `pcall` can't catch) the next time it loops or
/// calls something. If nothing's running, the next script run is the one that
/// gets stopped. Hosts waiting on a script can register a waker to hear about
/// it.
#[derive(Debug, Default)]
pub struct Interrupt {
    flag: AtomicBool,
    waker: Mutex<Option<Waker>>,
}

impl Interrupt {
    /// Asks the script to stop.
    pub fn interrupt(&self) {
        self.flag.store(true, Ordering::Release);
        if let Some(w) = self.waker.lock().unwrap_or_else(|e| e.into_inner()).take() {
            w.wake();
        }
    }

    /// Whether there's an interrupt waiting to be delivered.
    pub fn is_set(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    /// Takes a waiting interrupt, for a host that delivers it itself (a script
    /// waiting on the host instead of running).
    pub fn take(&self) -> bool {
        self.flag.swap(false, Ordering::AcqRel)
    }

    /// Wakes `waker` when [`interrupt`](Self::interrupt) is called.
    pub fn register(&self, waker: &Waker) {
        *self.waker.lock().unwrap_or_else(|e| e.into_inner()) = Some(waker.clone());
    }
}

/// Keeps a table or function alive across garbage collections while the host
/// holds it. Clones share it, the last one to go unpins.
#[derive(Clone)]
pub struct Pin(Option<Rc<PinData>>);

struct PinData {
    key: PinKey,
    /// Where it is in [`Pins::keys`].
    slot: usize,
    pins: Weak<RefCell<Pins>>,
    vm_id: u64,
}

impl Pin {
    fn data(&self) -> &PinData {
        self.0.as_ref().expect("only drop takes it")
    }

    pub fn vm_id(&self) -> u64 {
        self.data().vm_id
    }
}

impl std::fmt::Debug for Pin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Pin({:?})", self.data().key)
    }
}

impl Drop for Pin {
    fn drop(&mut self) {
        let Some(rc) = self.0.take() else {
            return;
        };
        // a clone's still around
        if Rc::strong_count(&rc) > 1 {
            return;
        }
        let Some(pins) = rc.pins.upgrade() else {
            return;
        };
        let mut pins = pins.borrow_mut();
        pins.keys[rc.slot] = None;
        if pins.spare.len() < SPARE_PINS {
            pins.spare.push(rc);
        } else {
            pins.free.push(rc.slot);
        }
    }
}

static NEXT_VM_ID: AtomicU64 = AtomicU64::new(1);

pub struct Vm {
    id: u64,
    heap: Heap,
    /// Insertion-ordered so `GETGLOBAL` can use inline-cache hints.
    globals: FxIndexMap<StrRef, Value>,
    /// Bumped when a global that held a table gets reassigned or removed. That's
    /// all that can make a cached import stale, since only frozen tables with
    /// no metatable get cached and their fields never change.
    globals_epoch: u64,
    /// Cached `GETIMPORT`s. The instruction's inline cache slot holds an index
    /// into this, plus one. Prototypes can be shared between VMs, so a hit
    /// still checks the names.
    imports: Vec<Import>,
    import_ids: FxHashMap<(StrRef, StrRef), u32>,
    stack: Vec<Value>,
    /// How much of `stack` is in use, frames and pending calls live below it.
    /// Slots above it are spare (allocated for register windows, maybe stale)
    /// and aren't collector roots. Every slot gets written before `stack_top`
    /// grows over it.
    stack_top: usize,
    frames: Frames,
    /// Open upvalues sorted by stack index (new ones are almost always above
    /// the old ones, so it's a push).
    open_upvalues: Vec<(usize, UpvalRef)>,
    /// What `pairs` and `ipairs` hand out as iterators. The loop does their
    /// steps itself instead of calling them.
    next_fn: Option<FnRef>,
    ipairs_fn: Option<FnRef>,
    /// Trails from returned frames, so tail calls don't malloc a new one each
    /// time
    #[expect(
        clippy::vec_box,
        reason = "frames hold the box, so handing a pooled one back is what saves the malloc"
    )]
    trail_pool: Vec<Box<TailTrail>>,
    /// Where `..` and interpolation build their result, kept between uses so a
    /// result that's already interned costs no allocation at all
    scratch: Vec<u8>,
    instruction_limit: Option<u64>,
    /// How deep calls can nest in one thread ([`Vm::set_max_call_depth`]).
    max_frames: usize,
    output: Box<dyn FnMut(&str)>,
    pins: PinTable,
    /// The table string methods are looked up in (`("x"):upper()`).
    string_methods: Option<TableRef>,
    /// The metatable every string shares (`{__index = string}`).
    string_meta: Option<TableRef>,
    /// Every library table (`math`, `string`, `task`...), for `freeze_libraries`.
    libraries: Vec<TableRef>,
    /// Set once `freeze_libraries` ran, so libraries added later get frozen too.
    libraries_frozen: bool,
    /// Interned metamethod names (`__index`, …).
    events: meta::Events,
    /// Values the standard library holds on the Rust side (like the `next` that
    /// `pairs` returns), kept alive no matter what scripts do.
    internal_roots: Vec<Value>,
    /// Values natives asked to keep alive ([`NativeCtx::root`]).
    native_roots: Vec<Value>,
    /// `frames.len()` when the innermost `run` started. A `RETURN` or an unwind
    /// that reaches it ends that `run` instead of popping further.
    boundary: usize,
    /// How many natives are running inside each other (each one that calls back
    /// into the VM uses Rust stack).
    native_depth: usize,
    /// Instructions left in the current slice of the budget, shared by nested
    /// runs. When it runs out, `charge_slow` checks for an interrupt and
    /// refills it from `reserve`.
    budget: u64,
    /// The rest of the instruction limit that hasn't been handed out yet.
    reserve: u64,
    /// Set from anywhere to stop the running script (see [`Interrupt`]).
    interrupt: Arc<Interrupt>,
    /// Where the time comes from, see [`Vm::set_clock`].
    clock: clock::Clock,
    /// Lent to natives that count their own steps (see [`NativeCtx::meter`]).
    meter: Rc<Meter>,
    /// The main thread, and the thread running now (the main thread or a
    /// coroutine). The running thread's state is in the fields above.
    main_thread: ThreadRef,
    current: ThreadRef,
    /// Threads waiting in `coroutine.resume` for the one they resumed,
    /// outermost first.
    resumers: Vec<ThreadRef>,
    /// Stacks and frame lists of threads that finished, for new threads to
    /// start on instead of growing their own from nothing (see
    /// [`Vm::new_thread`]).
    spare_stacks: Vec<(Vec<Value>, Frames)>,
    /// How many interpreter loops are nested on the Rust stack (natives calling
    /// back, nested metamethods, resumes). A coroutine can only yield from the
    /// depth it was resumed at.
    depth: usize,
    /// The values a `yield` passes out, on their way to `resume`. Whatever's
    /// left here after that is stale.
    yielded: Rets,
    /// Where the suspended `yield` call's results go, or where a paused
    /// thread picks up again.
    yield_dest: Option<coroutine::Pending>,
    /// The `coroutine.finally` callbacks of the coroutine that just finished.
    /// Only good right after `resume_thread`.
    finalizing: Option<TableRef>,
    /// Their first call, for the `resume` that has to make it.
    finalize_call: Option<Box<CallThen>>,
    /// A thread just paused, and whoever's waiting on it pauses too, up to the
    /// one the host resumed.
    pausing: bool,
    /// Whether running out of instructions pauses a task instead of killing
    /// it (see [`Vm::set_pause_on_budget`]).
    pause_on_budget: bool,
    /// How many live threads have a kill or cancel waiting, so the places that
    /// look for one cost a compare while there are none.
    marked: u32,
    /// How many of those are kills. While there are any, budget slices are
    /// one charge long, so a thread waiting on a coroutine it resumed finds
    /// its kill as soon as it charges again.
    kills: u32,
    /// The error `resume_error` wants raised at the parked call, until the
    /// thread's resume takes it.
    raise_on_resume: Option<Value>,
    /// The debug hook, if any (see [`Vm::set_debug_hook`]).
    hooks: debug::HookState,
    /// Stands in for the current frame while it sits in `frames` during a
    /// native call.
    placeholder: Rc<LuaClosure>,
    #[cfg(feature = "unsafe-dispatch")]
    checked: checked::Checked,
    ud_types: Vec<Class>,
    ud_type_ids: HashMap<std::any::TypeId, u32>,
    /// What the host put on `vector` past `x`, `y` and `z`.
    vector_members: FxHashMap<StrRef, Member>,
    /// Data the embedding layer keeps with the VM (the `rhue` crate keeps its
    /// type-checking environment here).
    host_data: Option<Box<dyn std::any::Any>>,
}

/// How deep natives can call back into scripts that call natives (Lua's C-stack
/// limit does the same job).
pub const MAX_NATIVE_DEPTH: usize = 200;

/// The error raised when the memory limit is reached.
pub const OUT_OF_MEMORY: &str = "not enough memory";

/// How many stack slots above a Lua frame's base always exist: every register a
/// `u8` operand can name, plus the few above `R(A)` that `FORLOOP`, `TFORCALL`
/// and `SELF` touch. With the window this size, register accesses don't need
/// bounds checks.
pub(crate) const REG_WINDOW: usize = 256 + 8;

/// A native's arguments, copied off the stack (inline for up to 8).
type ArgBuf = SmallVec<[Value; 8]>;

/// `values` in a list. None or one (nearly always) skip the `memcpy`.
#[inline]
fn few(values: &[Value]) -> Rets {
    match values {
        [] => Rets::new(),
        [v] => Rets::from_buf_and_len([*v, Value::Nil, Value::Nil], 1),
        _ => Rets::from_slice(values),
    }
}

/// Whether closure `last` captured what a new closure of the same prototype,
/// made under `parent` with registers `regs`, would: the same shared cells, and
/// copies of identical values.
fn same_captures(last: &LuaClosure, parent: &LuaClosure, regs: &[Value]) -> bool {
    last.proto
        .upvalues
        .iter()
        .zip(last.upvalues.iter())
        .all(|(d, cell)| {
            if !d.in_stack {
                Rc::ptr_eq(cell, &parent.upvalues[d.index as usize])
            } else {
                d.by_value
                    && matches!(cell.get(), Upvalue::Closed(v) if identical(v, regs[d.index as usize]))
            }
        })
}

/// The same value, bit for bit (`0` and `-0` aren't, a NaN is itself).
fn identical(a: Value, b: Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.to_bits() == y.to_bits(),
        (Value::Vector(x), Value::Vector(y)) => x.map(f32::to_bits) == y.map(f32::to_bits),
        _ => a == b,
    }
}

impl Default for Vm {
    fn default() -> Self {
        Self::new()
    }
}

impl Vm {
    /// A VM with the standard library installed.
    pub fn new() -> Self {
        let mut vm = Self::bare();
        stdlib::install(&mut vm);
        fastcall::install(&mut vm);
        vm
    }

    /// A VM with no globals at all.
    pub fn bare() -> Self {
        let mut heap = Heap::new();
        let events = meta::Events::intern(&mut heap);
        heap.set_mode_key(events.get(meta::Event::Mode));
        let main_thread = heap.alloc_thread(heap::ThreadState::default(), CoStatus::Running);
        let interrupt: Arc<Interrupt> = Arc::default();
        Vm {
            main_thread,
            current: main_thread,
            resumers: Vec::new(),
            spare_stacks: Vec::new(),
            depth: 0,
            yielded: Rets::new(),
            yield_dest: None,
            finalizing: None,
            finalize_call: None,
            pausing: false,
            pause_on_budget: false,
            marked: 0,
            kills: 0,
            raise_on_resume: None,
            hooks: debug::HookState::default(),
            id: NEXT_VM_ID.fetch_add(1, Ordering::Relaxed),
            heap,
            events,
            string_meta: None,
            libraries: Vec::new(),
            libraries_frozen: false,
            globals: FxIndexMap::default(),
            globals_epoch: 0,
            imports: Vec::new(),
            import_ids: FxHashMap::default(),
            stack: Vec::new(),
            stack_top: 0,
            frames: Frames::default(),
            open_upvalues: Vec::new(),
            next_fn: None,
            ipairs_fn: None,
            trail_pool: Vec::new(),
            scratch: Vec::new(),
            instruction_limit: None,
            max_frames: MAX_FRAMES,
            output: Box::new(|line| println!("{line}")),
            pins: Rc::new(RefCell::new(Pins::default())),
            string_methods: None,
            internal_roots: Vec::new(),
            native_roots: Vec::new(),
            boundary: 0,
            native_depth: 0,
            budget: 0,
            reserve: u64::MAX,
            meter: Rc::new(Meter::with_budget(0, None, Some(interrupt.clone()))),
            clock: clock::Clock::default(),
            interrupt,
            placeholder: Rc::new(LuaClosure {
                // never runs, but it's still a whole function, so the
                // dispatch loop could take it
                proto: Rc::new(Proto {
                    code: vec![Instr::abc(Op::Return, 0, 1, 0)],
                    spans: vec![Span::default()],
                    ..Proto::default()
                }),
                upvalues: Rc::from(Vec::new()),
                constants: Rc::from(Vec::new()),
                tree: Rc::default(),
                env: None,
                main: false,
            }),
            #[cfg(feature = "unsafe-dispatch")]
            checked: checked::Checked::default(),
            ud_types: Vec::new(),
            ud_type_ids: HashMap::new(),
            vector_members: FxHashMap::default(),
            host_data: None,
        }
    }

    /// A slot for the embedding layer's own data.
    pub fn host_data(&mut self) -> &mut Option<Box<dyn std::any::Any>> {
        &mut self.host_data
    }

    /// Tells VMs apart, so a handle from one never gets used in another.
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn heap(&self) -> &Heap {
        &self.heap
    }

    pub fn heap_mut(&mut self) -> &mut Heap {
        &mut self.heap
    }

    /// Interns `text` and gives it back as a string value.
    pub fn string(&mut self, text: &str) -> Value {
        Value::String(self.heap.intern(text))
    }

    pub fn set_global(&mut self, name: &str, value: Value) {
        let key = self.heap.intern(name);
        self.write_global(key, value);
    }

    /// Every write to `globals` goes through here, for `globals_epoch`.
    fn write_global(&mut self, name: StrRef, value: Value) {
        let old = if value == Value::Nil {
            self.globals.swap_remove(&name)
        } else {
            self.globals.insert(name, value)
        };
        if matches!(old, Some(Value::Table(_))) {
            self.globals_epoch += 1;
        }
    }

    /// Every global, in definition order.
    pub fn globals(&self) -> impl Iterator<Item = (StrRef, Value)> + '_ {
        self.globals.iter().map(|(&k, &v)| (k, v))
    }

    pub fn global(&mut self, name: &str) -> Value {
        let key = self.heap.intern(name);
        self.globals.get(&key).copied().unwrap_or(Value::Nil)
    }

    /// Wraps a native function in a function value.
    pub fn native(&mut self, name: &str, func: NativeFn) -> Value {
        Value::Function(self.heap.alloc_function(Function::Native(Native {
            name: name.into(),
            func,
            fast: None,
            plain: None,
            special: None,
            bound: Value::Nil,
        })))
    }

    /// [`native`](Self::native) for a host function that might have a
    /// [`PlainFn`] to call instead.
    pub fn host_native(&mut self, name: &str, func: NativeFn, plain: Option<PlainFn>) -> Value {
        Value::Function(self.heap.alloc_function(Function::Native(Native {
            name: name.into(),
            func,
            fast: None,
            plain: plain.map(Box::new),
            special: None,
            bound: Value::Nil,
        })))
    }

    /// Registers a native function as a global.
    pub fn register_native(&mut self, name: &str, func: NativeFn) {
        let f = self.native(name, func);
        self.set_global(name, f);
    }

    pub(crate) fn register_special(&mut self, name: &str, special: Special) {
        let f = self.special_function(name, special, Value::Nil);
        self.set_global(name, f);
    }

    /// A global the VM runs itself when a script calls it, and that runs as
    /// `func` when a native or the host does.
    pub(crate) fn register_special_native(&mut self, name: &str, special: Special, func: NativeFn) {
        let f = Value::Function(self.heap.alloc_function(Function::Native(Native {
            name: name.into(),
            func,
            fast: None,
            plain: None,
            special: Some(special),
            bound: Value::Nil,
        })));
        self.set_global(name, f);
    }

    /// A function the VM runs itself (see [`Special`]).
    pub(crate) fn special_function(&mut self, name: &str, special: Special, bound: Value) -> Value {
        let func: NativeFn = Rc::new(|_, _| unreachable!("special natives are run by the VM"));
        Value::Function(self.heap.alloc_function(Function::Native(Native {
            name: name.into(),
            func,
            fast: None,
            plain: None,
            special: Some(special),
            bound,
        })))
    }

    pub(crate) fn set_string_methods(&mut self, t: TableRef) {
        self.string_methods = Some(t);
        let meta = self.heap.alloc_table(Table::with_capacity(0, 1));
        let index = Value::String(self.events.get(meta::Event::Index));
        let _ = self
            .heap
            .with_table(meta, |m| m.set(index, Value::Table(t)));
        self.string_meta = Some(meta);
    }

    /// Marks `t` as a library table for [`freeze_libraries`](Self::freeze_libraries).
    pub fn add_library(&mut self, t: TableRef) {
        if self.libraries_frozen {
            self.heap.table_mut(t).freeze();
        }
        self.libraries.push(t);
    }

    /// Freezes every library table and the string metatable. Libraries added
    /// later get frozen as they're added, and there's no undo.
    pub fn freeze_libraries(&mut self) {
        self.libraries_frozen = true;
        for &t in &self.libraries {
            self.heap.table_mut(t).freeze();
        }
        if let Some(meta) = self.string_meta {
            self.heap.table_mut(meta).freeze();
        }
    }

    /// Puts a function Luau deprecated back (see [`Deprecated`]), into its
    /// library even if that's frozen. Does nothing if the library global isn't
    /// a table (a [`bare`](Self::bare) VM, say).
    pub fn allow_deprecated(&mut self, which: Deprecated) {
        let (lib, name) = which.path();
        let Value::Table(t) = self.global(lib) else {
            return;
        };
        let key = Value::String(self.heap.intern(name));
        let f = self.native(name, which.native());
        let _ = self.heap.with_table(t, |t| t.set_past_freeze(key, f));
    }

    /// Whether [`freeze_libraries`](Self::freeze_libraries) has run.
    pub fn libraries_frozen(&self) -> bool {
        self.libraries_frozen
    }

    pub(crate) fn keep_alive(&mut self, v: Value) {
        self.internal_roots.push(v);
    }

    /// Caps how much memory scripts can keep allocated (roughly, in bytes, as
    /// the collector counts it). Hitting it is an error scripts can't catch,
    /// raised after a collection fails to free enough, or before building a
    /// string or table that wouldn't fit. `None` means no limit.
    pub fn set_memory_limit(&mut self, limit: Option<usize>) {
        self.heap.set_limit(limit);
    }

    /// Turns the collector's own runs on or off (on by default). Off, nothing
    /// gets collected until [`collect_garbage`](Self::collect_garbage), a
    /// script's `collectgarbage()`, or the heap going over the memory limit.
    pub fn set_auto_gc(&mut self, on: bool) {
        self.heap.set_auto(on);
    }

    /// Whether allocating `bytes` more would go over the memory limit.
    pub fn would_exceed(&self, bytes: usize) -> bool {
        self.heap.would_exceed(bytes)
    }

    /// How much memory the heap's holding, as the collector counts it.
    pub fn memory_used(&self) -> usize {
        self.heap.stats().bytes
    }

    #[cold]
    #[inline(never)]
    fn out_of_memory(&mut self, f: &Frame, pc: usize) -> Thrown {
        let mut t = self.throw(f, pc, OUT_OF_MEMORY.to_string());
        t.make_uncatchable();
        t
    }

    /// Where `print` output goes (stdout by default).
    pub fn set_output(&mut self, output: impl FnMut(&str) + 'static) {
        self.output = Box::new(output);
    }

    /// Caps how many instructions one `execute` call can run, so a host can
    /// stop runaway scripts (`while true do end`). `None` means no limit, and
    /// scripts can't catch this error with `pcall`. The budget gets charged at
    /// every backward jump (the distance jumped) and every call (one), so the
    /// count's approximate but no loop or recursion gets past it.
    pub fn set_instruction_limit(&mut self, limit: Option<u64>) {
        self.instruction_limit = limit;
        self.meter.limit.set(limit);
    }

    /// With an instruction limit set, a task (a coroutine the host resumed)
    /// that runs out pauses where it is instead of dying, and picks up from
    /// the same instruction with a fresh budget the next time the host
    /// resumes it. [`thread_paused`](Self::thread_paused) tells a pause from a
    /// yield. Code that can't pause partway (inside a native's callback, or a
    /// coroutine a script resumed) still dies at the limit.
    pub fn set_pause_on_budget(&mut self, on: bool) {
        self.pause_on_budget = on;
    }

    /// Caps how deep script calls can nest in one thread before `stack
    /// overflow`, which `pcall` can catch like it always could. Anything from
    /// 2 (the chunk and one call under it) to [`MAX_FRAMES`], the default.
    /// Outside that it gets clamped.
    pub fn set_max_call_depth(&mut self, depth: usize) {
        self.max_frames = depth.clamp(2, MAX_FRAMES);
    }

    /// Formats a value like Luau's `tostring`.
    pub fn display(&self, value: Value) -> String {
        value.display(&self.heap)
    }

    /// Keeps a table or function alive while the returned [`Pin`] (or a clone
    /// of it) exists. Other values don't need pinning.
    pub fn pin(&self, value: Value) -> Option<Pin> {
        let key = match value {
            Value::Table(t) => PinKey::Table(t),
            Value::Function(f) => PinKey::Function(f),
            Value::UserData(u) => PinKey::UserData(u),
            Value::Thread(t) => PinKey::Thread(t),
            Value::Buffer(b) => PinKey::Buffer(b),
            _ => return None,
        };
        let mut pins = self.pins.borrow_mut();
        // a spare one has the same slot, table and VM, only the key changes
        if let Some(mut rc) = pins.spare.pop()
            && let Some(data) = Rc::get_mut(&mut rc)
        {
            data.key = key;
            pins.keys[data.slot] = Some(key);
            return Some(Pin(Some(rc)));
        }
        let slot = pins.free.pop().unwrap_or(pins.keys.len());
        if slot == pins.keys.len() {
            pins.keys.push(None);
        }
        pins.keys[slot] = Some(key);
        Some(Pin(Some(Rc::new(PinData {
            key,
            slot,
            pins: Rc::downgrade(&self.pins),
            vm_id: self.id,
        }))))
    }

    pub fn heap_stats(&self) -> HeapStats {
        self.heap.stats()
    }

    /// Runs a full collection now. Safe any time no script is running.
    pub fn collect_garbage(&mut self) {
        self.collect(None);
    }

    /// Automatic collections in steps between instructions instead of all at
    /// once (off by default), see [`Heap::set_incremental`].
    pub fn set_incremental_gc(&mut self, on: bool) {
        self.heap.set_incremental(on);
    }

    /// Does about `work` bytes' worth of collecting, starting a cycle if none
    /// is running. True if that finished one. Safe any time no script is
    /// running.
    pub fn gc_step(&mut self, work: usize) -> bool {
        self.step(None, work)
    }

    fn collect(&mut self, current: Option<&Frame>) {
        self.drop_spare_frames();
        let roots = self.gc_roots(current);
        self.heap.collect(roots);
        self.drop_dead_env_data();
    }

    /// Finished calls' frames still have their closures, which would keep dead
    /// ones around outside the heap's count. Threads that yielded did this when
    /// they stopped.
    fn drop_spare_frames(&mut self) {
        self.frames.drop_spares();
        for &t in &self.resumers {
            self.heap.thread_state_mut(t).frames.drop_spares();
        }
    }

    /// The heap's in one piece again, so whatever the host's `Drop`s do is fine.
    fn drop_dead_env_data(&mut self) {
        drop(std::mem::take(&mut self.heap.dead_env_data));
    }

    fn step(&mut self, current: Option<&Frame>, work: usize) -> bool {
        if self.heap.idle() {
            self.drop_spare_frames();
            let roots = self.gc_roots(current);
            self.heap.start(roots);
        }
        let done = self.heap.step(work);
        // the one stop left, it gets its own step
        if self.heap.mark_done() {
            let roots = self.gc_roots(current);
            self.heap.finish_mark(roots);
            self.drop_dead_env_data();
        }
        done
    }

    // what gc! does once the heap says it's time
    #[inline(never)]
    fn safe_point(&mut self, current: Option<&Frame>) {
        if self.heap.wants_step() {
            let work = self.heap.auto_step_work();
            self.step(current, work);
            // over the limit, a full one before giving up
            if self.heap.over_limit() {
                self.collect(current);
            }
        } else {
            self.collect(current);
        }
    }

    /// Everything the collector has to keep alive besides what the heap
    /// objects reach themselves.
    fn gc_roots(&self, current: Option<&Frame>) -> Vec<GcRoot> {
        let mut roots: Vec<GcRoot> = self.stack[..self.stack_top]
            .iter()
            .map(|&v| GcRoot::Value(v))
            .collect();
        for frame in self.frames.iter().chain(current) {
            frame.for_each_root(|v| roots.push(GcRoot::Value(v)));
            if self.heap.swapped_out(frame) {
                roots.push(GcRoot::Closure(frame.cl.clone()));
            }
        }
        // the running thread and every thread waiting on a resume
        roots.push(GcRoot::Value(Value::Thread(self.main_thread)));
        roots.push(GcRoot::Value(Value::Thread(self.current)));
        roots.extend(
            self.resumers
                .iter()
                .map(|&t| GcRoot::Value(Value::Thread(t))),
        );
        for (&k, &v) in &self.globals {
            roots.push(GcRoot::Value(Value::String(k)));
            roots.push(GcRoot::Value(v));
        }
        for key in self.pins.borrow().keys.iter().flatten() {
            roots.push(GcRoot::Value(match *key {
                PinKey::Table(t) => Value::Table(t),
                PinKey::Function(f) => Value::Function(f),
                PinKey::UserData(u) => Value::UserData(u),
                PinKey::Thread(t) => Value::Thread(t),
                PinKey::Buffer(b) => Value::Buffer(b),
            }));
        }
        if let Some(t) = self.string_methods {
            roots.push(GcRoot::Value(Value::Table(t)));
        }
        if let Some(t) = self.string_meta {
            roots.push(GcRoot::Value(Value::Table(t)));
        }
        // a host can drop a library's global, but the handle stays in `libraries`
        roots.extend(
            self.libraries
                .iter()
                .map(|&t| GcRoot::Value(Value::Table(t))),
        );
        roots.extend(self.events.all().map(|s| GcRoot::Value(Value::String(s))));
        roots.extend(self.internal_roots.iter().map(|&v| GcRoot::Value(v)));
        roots.extend(self.native_roots.iter().map(|&v| GcRoot::Value(v)));
        for class in &self.ud_types {
            for (k, m) in &class.members {
                roots.push(GcRoot::Value(Value::String(*k)));
                if let Member::Method(v) = m {
                    roots.push(GcRoot::Value(*v));
                }
            }
        }
        for class in &self.ud_types {
            if let Some(m) = class.meta {
                roots.push(GcRoot::Value(Value::Table(m)));
            }
        }
        for (k, m) in &self.vector_members {
            roots.push(GcRoot::Value(Value::String(*k)));
            if let Member::Method(v) = m {
                roots.push(GcRoot::Value(*v));
            }
        }
        roots
    }

    // ─ Userdata ──────────────────────────────────────────────────────────────

    /// The id of the root class for Rust type `rust` (what derive types use),
    /// making it (named `name`) on first use. The flag's `true` when it was
    /// just made.
    pub fn userdata_type(&mut self, rust: std::any::TypeId, name: &str) -> (u32, bool) {
        if let Some(&id) = self.ud_type_ids.get(&rust) {
            return (id, false);
        }
        let id = self.new_class(name, None, rust);
        self.ud_type_ids.insert(rust, id);
        (id, true)
    }

    /// A new class named `name` whose objects hold a `holds`, under `parent`
    /// if there is one. It starts with everything the parent has, and `typeof`
    /// gives its root class's name. A parent holding a different Rust type is
    /// an error, every class in a tree holds the same one.
    pub fn define_class(
        &mut self,
        name: &str,
        parent: Option<u32>,
        holds: std::any::TypeId,
    ) -> Result<u32, String> {
        if let Some(p) = parent {
            let pc = &self.ud_types[p as usize];
            if pc.holds != holds {
                return Err(format!(
                    "'{name}' can't be a child of '{}', whose objects hold a different Rust type",
                    pc.name
                ));
            }
        }
        Ok(self.new_class(name, parent, holds))
    }

    fn new_class(&mut self, name: &str, parent: Option<u32>, holds: std::any::TypeId) -> u32 {
        let name: Rc<str> = Rc::from(name);
        let (members, by_name, typeof_name, index, parent_meta) = match parent {
            Some(p) => {
                let pc = &self.ud_types[p as usize];
                let root = self.class_root(p);
                (
                    pc.members.clone(),
                    pc.by_name.clone(),
                    self.ud_types[root as usize].name.clone(),
                    pc.index.clone(),
                    pc.meta,
                )
            }
            None => (Vec::new(), FxHashMap::default(), name.clone(), None, None),
        };
        // a child gets its own copy, so its own operators don't land on the parent
        let meta = parent_meta.map(|m| {
            let copy = self.heap.table(m).clone();
            self.heap.alloc_table(copy)
        });
        let id = self.heap.add_userdata_type(typeof_name, name.clone());
        self.ud_types.push(Class {
            name,
            parent,
            children: Vec::new(),
            holds,
            members,
            by_name,
            own: Default::default(),
            index,
            own_index: false,
            meta,
            own_ops: Default::default(),
        });
        if let Some(p) = parent {
            self.ud_types[p as usize].children.push(id);
        }
        id
    }

    fn class_root(&self, mut c: u32) -> u32 {
        while let Some(p) = self.ud_types[c as usize].parent {
            c = p;
        }
        c
    }

    /// The parent of class `c`.
    pub fn class_parent(&self, c: u32) -> Option<u32> {
        self.ud_types[c as usize].parent
    }

    /// The name of class `c`.
    pub fn class_name(&self, c: u32) -> &str {
        &self.ud_types[c as usize].name
    }

    /// The class called `name`, if there is one.
    pub fn class_by_name(&self, name: &str) -> Option<u32> {
        self.ud_types
            .iter()
            .position(|c| &*c.name == name)
            .and_then(|i| u32::try_from(i).ok())
    }

    /// Whether class `c` is `ancestor` or under it.
    pub fn class_is_under(&self, mut c: u32, ancestor: u32) -> bool {
        loop {
            if c == ancestor {
                return true;
            }
            match self.ud_types[c as usize].parent {
                Some(p) => c = p,
                None => return false,
            }
        }
    }

    /// Changes member `name` of class `c` with `change`, and gives every class
    /// under it that doesn't define `name` itself the result too.
    fn change_member(
        &mut self,
        c: u32,
        name: &str,
        change: impl FnOnce(Option<&Member>) -> Member,
    ) {
        let k = self.heap.intern(name);
        let class = &mut self.ud_types[c as usize];
        let m = change(class.member(k));
        class.put(k, m.clone());
        class.own.insert(k);
        let mut todo = class.children.clone();
        while let Some(child) = todo.pop() {
            let class = &mut self.ud_types[child as usize];
            if class.own.contains(&k) {
                continue;
            }
            class.put(k, m.clone());
            todo.extend_from_slice(&class.children);
        }
    }

    /// Gives class `ty` (and the classes under it without their own) an index
    /// hook: a read of a name that isn't a member calls `hook(obj, name)`, and
    /// its first result is the value. No results means there's no such member
    /// after all, and the read errors the way it would without a hook.
    pub fn set_index_hook(&mut self, ty: u32, hook: NativeFn) {
        let class = &mut self.ud_types[ty as usize];
        class.index = Some(hook.clone());
        class.own_index = true;
        let mut todo = class.children.clone();
        while let Some(child) = todo.pop() {
            let class = &mut self.ud_types[child as usize];
            if class.own_index {
                continue;
            }
            class.index = Some(hook.clone());
            todo.extend_from_slice(&class.children);
        }
    }

    /// Gives class `ty` (and the classes under it without their own) operator
    /// `event`, one of [`CLASS_OPERATORS`]: `__add` makes `a + b` call
    /// `handler(a, b)` when either side is one of these objects, and so on,
    /// the way a table's metatable does it. `getmetatable` on the objects
    /// gives a string, so scripts can't change them.
    pub fn set_class_operator(
        &mut self,
        ty: u32,
        event: &str,
        handler: Value,
    ) -> Result<(), String> {
        if !CLASS_OPERATORS.contains(&event) {
            return Err(format!("'{event}' isn't an operator a class can have"));
        }
        let k = self.heap.intern(event);
        self.ud_types[ty as usize].own_ops.insert(k);
        let mut todo = vec![ty];
        while let Some(c) = todo.pop() {
            if c != ty && self.ud_types[c as usize].own_ops.contains(&k) {
                continue;
            }
            let meta = self.class_meta(c);
            let _ = self.heap.table_mut(meta).set(Value::String(k), handler);
            todo.extend_from_slice(&self.ud_types[c as usize].children);
        }
        Ok(())
    }

    /// Class `c`'s operator metatable, made (and locked) if it has none yet.
    fn class_meta(&mut self, c: u32) -> TableRef {
        if let Some(m) = self.ud_types[c as usize].meta {
            return m;
        }
        let lock = self.events.get(meta::Event::Metatable);
        let text = Value::String(self.heap.intern("The metatable is locked"));
        let mut t = Table::default();
        let _ = t.set(Value::String(lock), text);
        let m = self.heap.alloc_table(t);
        self.ud_types[c as usize].meta = Some(m);
        m
    }

    /// The operator metatable of host object `u`'s class.
    #[inline]
    pub(crate) fn ud_meta(&self, u: UdRef) -> Option<TableRef> {
        self.ud_types[self.heap.userdata(u).type_id as usize].meta
    }

    /// Makes `obj:name(...)` find `method` on objects of class `ty` (and the
    /// classes under it).
    pub fn add_method(&mut self, ty: u32, name: &str, method: Value) {
        self.change_member(ty, name, |_| Member::Method(method));
    }

    /// `obj.name` calls `get(obj)` and takes its first result.
    pub fn add_getter(&mut self, ty: u32, name: &str, get: NativeFn) {
        self.add_field_getter(ty, name, get, None);
    }

    /// [`add_getter`](Self::add_getter) with a shortcut that reads the object
    /// without calling `get`, see [`FieldGet`].
    pub fn add_field_getter(
        &mut self,
        ty: u32,
        name: &str,
        get: NativeFn,
        field: Option<FieldGet>,
    ) {
        let get = Some(Accessor::new(get, field));
        self.change_member(ty, name, |old| match old {
            Some(Member::Property { set, .. }) => Member::Property {
                get,
                set: set.clone(),
            },
            _ => Member::Property { get, set: None },
        });
    }

    /// `v:name(...)` on every vector. Components (`x`, `y`, `z` and the
    /// capitals) always win over a member with the same name.
    pub fn add_vector_method(&mut self, name: &str, method: Value) {
        let k = self.heap.intern(name);
        self.vector_members.insert(k, Member::Method(method));
    }

    /// `v.name` on every vector calls `get(v)` and takes its first result.
    pub fn add_vector_getter(&mut self, name: &str, get: NativeFn) {
        let k = self.heap.intern(name);
        self.vector_members.insert(
            k,
            Member::Property {
                get: Some(Accessor::new(get, None)),
                set: None,
            },
        );
    }

    /// A host member of `vector`, for when `key` isn't a component.
    #[cold]
    pub(crate) fn vector_member(
        &mut self,
        f: &mut Frame,
        pc: usize,
        v: [f32; 3],
        key: Value,
    ) -> Result<Value, Thrown> {
        let get = match key {
            Value::String(k) => match self.vector_members.get(&k) {
                Some(Member::Method(m)) => return Ok(*m),
                Some(Member::Property { get: Some(get), .. }) => Some(get.full.clone()),
                _ => None,
            },
            _ => None,
        };
        let Some(get) = get else {
            let m = format!("attempt to index vector with {}", self.describe_key(key));
            return Err(self.throw(f, pc, m));
        };
        match self.native_from(f, &get, &[Value::Vector(v)]) {
            Ok(values) => Ok(values.first().copied().unwrap_or(Value::Nil)),
            Err(NativeError::CallThen(ct)) => Ok(self
                .settle_from(f, pc, *ct)?
                .first()
                .copied()
                .unwrap_or(Value::Nil)),
            Err(e) => Err(self.native_throw(f, pc, e)),
        }
    }

    /// `obj.name = v` calls `set(obj, v)`.
    pub fn add_setter(&mut self, ty: u32, name: &str, set: NativeFn) {
        self.add_field_setter(ty, name, set, None);
    }

    /// [`add_setter`](Self::add_setter) with a shortcut that writes the
    /// object without calling `set`, see [`FieldSet`].
    pub fn add_field_setter(
        &mut self,
        ty: u32,
        name: &str,
        set: NativeFn,
        field: Option<FieldSet>,
    ) {
        let set = Some(Accessor::new(set, field));
        self.change_member(ty, name, |old| match old {
            Some(Member::Property { get, .. }) => Member::Property {
                get: get.clone(),
                set,
            },
            _ => Member::Property { get: None, set },
        });
    }

    pub fn new_userdata(&mut self, ty: u32, data: Rc<dyn std::any::Any>) -> Value {
        assert!((ty as usize) < self.ud_types.len(), "unknown userdata type");
        Value::UserData(self.heap.alloc_userdata(UserData {
            type_id: ty,
            data,
            key: None,
        }))
    }

    /// The live userdata for host object `id` in class `ty`'s tree, made with
    /// `make` if there isn't one. Asking for the same id again gives the same
    /// userdata (so `==` and table keys work) for as long as a script holds
    /// it. The id is scoped to the tree's root class, so classes in one tree
    /// share ids and different trees don't.
    pub fn interned_userdata(
        &mut self,
        ty: u32,
        id: u64,
        make: impl FnOnce() -> Rc<dyn std::any::Any>,
    ) -> Value {
        assert!((ty as usize) < self.ud_types.len(), "unknown userdata type");
        let key = (self.class_root(ty), id);
        if let Some(u) = self.heap.interned_object(key) {
            return Value::UserData(u);
        }
        let ud = UserData {
            type_id: ty,
            data: make(),
            key: None,
        };
        Value::UserData(self.heap.alloc_interned(ud, key))
    }

    fn ud_member(
        &mut self,
        f: &mut Frame,
        pc: usize,
        u: UdRef,
        key: Value,
    ) -> Result<Value, Thrown> {
        let ty = &self.ud_types[self.heap.userdata(u).type_id as usize];
        let Value::String(k) = key else {
            let msg = format!(
                "attempt to index {} with {}",
                ty.name,
                self.describe_key(key)
            );
            return Err(self.throw(f, pc, msg));
        };
        let get = match ty.member(k) {
            Some(Member::Method(m)) => return Ok(*m),
            Some(Member::Property { get: Some(get), .. }) => {
                if let Some(field) = &get.field
                    && let Some(v) = field(&*self.heap.userdata(u).data)
                {
                    return Ok(v);
                }
                get.full.clone()
            }
            Some(Member::Property { get: None, .. }) => return Err(self.no_member(f, pc, u, k)),
            None => match ty.index.clone() {
                Some(hook) => return self.ud_index_hook(f, pc, u, k, &hook),
                None => return Err(self.no_member(f, pc, u, k)),
            },
        };
        match self.native_from(f, &get, &[Value::UserData(u)]) {
            Ok(values) => Ok(values.first().copied().unwrap_or(Value::Nil)),
            Err(NativeError::CallThen(ct)) => Ok(self
                .settle_from(f, pc, *ct)?
                .first()
                .copied()
                .unwrap_or(Value::Nil)),
            Err(e) => Err(self.native_throw(f, pc, e)),
        }
    }

    #[cold]
    fn ud_index_hook(
        &mut self,
        f: &mut Frame,
        pc: usize,
        u: UdRef,
        k: StrRef,
        hook: &NativeFn,
    ) -> Result<Value, Thrown> {
        let found = match self.native_from(f, hook, &[Value::UserData(u), Value::String(k)]) {
            Err(NativeError::CallThen(ct)) => Ok(self.settle_from(f, pc, *ct)?),
            r => r,
        };
        match found {
            Ok(values) => match values.first() {
                Some(&v) => Ok(v),
                None => Err(self.no_member(f, pc, u, k)),
            },
            Err(e) => Err(self.native_throw(f, pc, e)),
        }
    }

    #[cold]
    fn no_member(&mut self, f: &mut Frame, pc: usize, u: UdRef, k: StrRef) -> Thrown {
        let ty = &self.ud_types[self.heap.userdata(u).type_id as usize];
        let msg = format!(
            "'{}' is not a valid member of {}",
            self.heap.get(k),
            ty.name
        );
        self.throw(f, pc, msg)
    }

    fn ud_assign(
        &mut self,
        f: &mut Frame,
        pc: usize,
        u: UdRef,
        key: Value,
        value: Value,
    ) -> Result<(), Thrown> {
        let ty = &self.ud_types[self.heap.userdata(u).type_id as usize];
        let Value::String(k) = key else {
            let msg = format!(
                "attempt to index {} with {}",
                ty.name,
                self.describe_key(key)
            );
            return Err(self.throw(f, pc, msg));
        };
        let set = match ty.member(k) {
            Some(Member::Property { set: Some(set), .. }) => {
                if let Some(field) = &set.field
                    && field(&*self.heap.userdata(u).data, value)
                {
                    return Ok(());
                }
                set.full.clone()
            }
            other => {
                let what = match other {
                    Some(Member::Property { .. }) => "a read-only member",
                    Some(Member::Method(_)) => "a method, and can't be assigned,",
                    None => "not a valid member",
                };
                let msg = format!("'{}' is {what} of {}", self.heap.get(k), ty.name);
                return Err(self.throw(f, pc, msg));
            }
        };
        match self.native_from(f, &set, &[Value::UserData(u), value]) {
            Ok(_) => Ok(()),
            Err(NativeError::CallThen(ct)) => self.settle_from(f, pc, *ct).map(|_| ()),
            Err(e) => Err(self.native_throw(f, pc, e)),
        }
    }

    /// `obj[key] = value` for any value, userdata included.
    #[inline]
    fn set(
        &mut self,
        f: &mut Frame,
        pc: usize,
        obj: Value,
        key: Value,
        value: Value,
    ) -> Result<(), Thrown> {
        self.newindex_meta(f, pc, obj, key, value)
    }

    /// The runtime constants of `proto` and everything nested in it.
    fn load_constants(&mut self, proto: &Proto) -> Rc<Constants> {
        let values = proto
            .constants
            .iter()
            .map(|c| match c {
                Constant::Number(n) => Value::Number(*n),
                Constant::String(s) => Value::String(self.heap.intern(s)),
                Constant::Bytes(b) => Value::String(self.heap.intern_bytes(b)),
            })
            .collect::<Vec<_>>()
            .into();
        let children = proto
            .protos
            .iter()
            .map(|p| self.load_constants(p))
            .collect();
        Rc::new(Constants::new(values, children))
    }

    /// `CLOSURE`, a closure over nested prototype `index` of `parent` capturing
    /// registers from the frame at `base`. Kept out of line so the dispatch
    /// loop stays small.
    ///
    /// For a prototype the compiler marked `shared`, the last closure made
    /// here comes back instead of a new one when it captured the same cells
    /// and identical copies, like Luau's `DUPCLOSURE`.
    #[inline(never)]
    fn new_closure(&mut self, parent: &LuaClosure, index: usize, base: usize) -> FnRef {
        let child = &parent.proto.protos[index];
        let tree = &parent.tree.children[index];
        if child.shared
            && let Some(r) = tree.last_closure.get()
            && let Some(Function::Lua(last)) = self.heap.live_function(r)
            && Rc::ptr_eq(&last.proto, child)
            && last.env == parent.env
            && same_captures(last, parent, &self.stack[base..])
        {
            return r;
        }
        let mut reusable = child.shared;
        let mut spare = self.heap.spare_closures.list(child.upvalues.len());
        let upvalues = if let Some(list) = spare.as_mut().and_then(Rc::get_mut) {
            for (slot, d) in list.iter_mut().zip(&child.upvalues) {
                if !d.in_stack {
                    *slot = parent.upvalues[d.index as usize].clone();
                } else if d.by_value {
                    let v = self.stack[base + d.index as usize];
                    closures::reuse_cell(slot, Upvalue::Closed(v));
                } else {
                    reusable = false;
                    self.find_upvalue_in(base + d.index as usize, slot);
                }
            }
            spare.unwrap_or_default()
        } else {
            child
                .upvalues
                .iter()
                .map(|d| {
                    if !d.in_stack {
                        parent.upvalues[d.index as usize].clone()
                    } else if d.by_value {
                        let v = self.stack[base + d.index as usize];
                        self.heap.alloc_upvalue(Upvalue::Closed(v))
                    } else {
                        reusable = false;
                        self.find_upvalue(base + d.index as usize)
                    }
                })
                .collect()
        };
        let tree = tree.clone();
        let closure = self.heap.spare_closures.closure(LuaClosure {
            proto: child.clone(),
            upvalues,
            constants: tree.values.clone(),
            tree: tree.clone(),
            env: parent.env,
            main: false,
        });
        let r = self.heap.alloc_function(Function::Lua(closure));
        if reusable {
            tree.last_closure.set(Some(r));
        }
        r
    }

    /// Runs a main-chunk prototype to the end and returns what it returned.
    pub fn execute(&mut self, proto: &Rc<Proto>) -> Result<Vec<Value>, RuntimeError> {
        let f = self.load(proto);
        self.call_top(f, &[])
    }

    /// [`execute`](Self::execute) in an environment (see
    /// [`load_in`](Self::load_in)).
    pub fn execute_in(
        &mut self,
        proto: &Rc<Proto>,
        env: TableRef,
    ) -> Result<Vec<Value>, RuntimeError> {
        let f = self.load_in(proto, env);
        self.call_top(f, &[])
    }

    /// A main chunk's prototype as a function value (not rooted, call it or
    /// store it before anything can collect). The prototype has to have passed
    /// the verifier.
    ///
    /// # Panics
    ///
    /// With the `unsafe-dispatch` feature, if `proto` doesn't pass
    /// [`verify`](rhue_bytecode::verify), since that's what makes skipping the
    /// checks in the dispatch loop sound. It gets checked the first time this
    /// VM loads it. The VM keeps a weak reference after that, so `Rc::get_mut`
    /// won't hand out a loaded prototype anymore (`Rc::make_mut` still works).
    pub fn load(&mut self, proto: &Rc<Proto>) -> Value {
        self.load_with(proto, None)
    }

    /// Like [`load`](Self::load), but the chunk (and every function it makes)
    /// reads and writes globals in `env`. A read that finds nothing there falls
    /// back to the VM's globals (the standard library, say), and every write
    /// stays in `env`.
    pub fn load_in(&mut self, proto: &Rc<Proto>, env: TableRef) -> Value {
        self.load_with(proto, Some(env))
    }

    fn load_with(&mut self, proto: &Rc<Proto>, env: Option<TableRef>) -> Value {
        // the unchecked dispatch loop needs verified code
        #[cfg(feature = "unsafe-dispatch")]
        self.checked.check(proto);
        let tree = self.load_constants(proto);
        Value::Function(self.heap.alloc_function(Function::Lua(Rc::new(LuaClosure {
            proto: proto.clone(),
            upvalues: Rc::from(Vec::new()),
            constants: tree.values.clone(),
            tree,
            env,
            main: true,
        }))))
    }

    /// A global read in environment `env` (rare, so it's out of line).
    #[cold]
    #[inline(never)]
    fn env_get(
        heap: &Heap,
        globals: &FxIndexMap<StrRef, Value>,
        env: TableRef,
        name: StrRef,
    ) -> Value {
        match heap.table(env).get_str(name) {
            Value::Nil => globals.get(&name).copied().unwrap_or(Value::Nil),
            v => v,
        }
    }

    /// Calls a function value with `args` and returns all its results.
    ///
    /// From the host (no script running) this starts a fresh instruction
    /// budget, like [`execute`](Self::execute). From inside a native (through
    /// [`NativeCtx::vm`]) it runs nested in the current call and shares its
    /// budget. Prefer [`NativeCtx::call`] there, it keeps the error's Lua value
    /// for `pcall`.
    pub fn call_function(
        &mut self,
        func: Value,
        args: &[Value],
    ) -> Result<Vec<Value>, RuntimeError> {
        self.call_top(func, args)
    }

    /// `true` while a script or native is running in this VM.
    pub fn is_running(&self) -> bool {
        !self.frames.is_empty() || self.native_depth > 0 || self.depth > 0
    }

    /// Like [`call_function`](Self::call_function), but an error keeps its Lua
    /// value so a native can pass it on as-is.
    pub fn try_call(&mut self, func: Value, args: &[Value]) -> Result<Vec<Value>, Rethrown> {
        self.call_top_thrown(func, args)
            .map(Rets::into_vec)
            .map_err(Rethrown)
    }

    /// [`try_call`](Self::try_call) without copying the results into a `Vec`.
    #[doc(hidden)]
    pub fn try_call_rets(&mut self, func: Value, args: &[Value]) -> Result<Rets, Rethrown> {
        self.call_top_thrown(func, args).map_err(Rethrown)
    }

    fn call_top(&mut self, func: Value, args: &[Value]) -> Result<Vec<Value>, RuntimeError> {
        self.call_top_thrown(func, args)
            .map(Rets::into_vec)
            .map_err(Thrown::into_error)
    }

    fn call_top_thrown(&mut self, func: Value, args: &[Value]) -> Result<Rets, Thrown> {
        let outermost = !self.is_running();
        if outermost {
            self.reset_budget();
            self.stack_top = 0;
            self.open_upvalues.clear();
            self.boundary = 0;
        }
        let result = self.invoke(func, args);
        if outermost {
            // forget the registers so they don't keep garbage alive. the slots
            // stay allocated, like in `invoke`
            self.close_upvalues(0);
            self.frames.clear();
            self.stack_top = 0;
            self.native_roots.clear();
        }
        result
    }

    fn invoke(&mut self, func: Value, args: &[Value]) -> Result<Rets, Thrown> {
        // everything below `stack_top` might belong to a frame that's waiting
        // on us, so the new call goes above it
        let slot = self.stack_top;
        if !self.ensure_stack(slot + 1 + args.len()) {
            return Err(self.throw_here("stack overflow".into()));
        }
        self.stack[slot] = func;
        self.stack[slot + 1..slot + 1 + args.len()].copy_from_slice(args);
        let result = self.invoke_at(slot, args.len());
        // give the slots back. they stay allocated (and initialised), so a
        // native calling a script in a loop doesn't refill them every time
        self.stack_top = slot;
        result
    }

    /// Runs the function at `slot` (arguments above it) to the end.
    fn invoke_at(&mut self, slot: usize, nargs: usize) -> Result<Rets, Thrown> {
        // natives and coroutines count themselves (and get there first), this
        // is for what nests without either, like an `xpcall` handler that ends
        // up in its own `xpcall`
        if self.depth > MAX_NATIVE_DEPTH {
            return Err(self.throw_here("stack overflow (calls nested too deeply)".into()));
        }
        // a native that calls back into the VM nests a whole interpreter loop
        // on the Rust stack, so grow it in segments instead of counting on the
        // host thread's stack size
        self.depth += 1;
        let result = stacker::maybe_grow(128 * 1024, 2 * 1024 * 1024, || {
            self.invoke_at_inner(slot, nargs)
        });
        self.depth -= 1;
        result
    }

    fn invoke_at_inner(&mut self, slot: usize, nargs: usize) -> Result<Rets, Thrown> {
        let callee = match self.stack[slot] {
            Value::Function(r) => r,
            _ => {
                let n = self
                    .resolve_call(slot, nargs)
                    .map_err(|m| self.throw_here(m))?;
                return self.invoke_at_inner(slot, n);
            }
        };
        match self.heap.function(callee) {
            Function::Native(Native {
                special: Some(special @ (Special::Resume | Special::Wrapped)),
                bound,
                ..
            }) => {
                let (special, bound) = (*special, *bound);
                self.resume_here(special, bound, slot, nargs)
            }
            Function::Native(Native {
                special: Some(Special::Yield),
                ..
            }) => {
                let m = self.nested_yield_message();
                Err(self.throw_here(m))
            }
            Function::Native(native) if native.special == Some(Special::Pcall) => {
                if nargs == 0 {
                    return Err(self.throw_here("missing argument #1 to 'pcall'".into()));
                }
                match self.invoke_at(slot + 1, nargs - 1) {
                    Ok(mut values) => {
                        values.insert(0, Value::Bool(true));
                        Ok(values)
                    }
                    Err(t) if t.catchable() => Ok(smallvec![Value::Bool(false), t.value()]),
                    Err(t) => Err(t),
                }
            }
            Function::Native(native) => {
                let func = native.func.clone();
                let args = ArgBuf::from_slice(&self.stack[slot + 1..slot + 1 + nargs]);
                match self.run_native(&func, &args, None) {
                    Err(NativeError::CallThen(ct)) => self.settle_here(*ct),
                    r => r.map_err(|e| self.native_throw_here(e)),
                }
            }
            Function::Lua(_) => {
                let frame = match self.enter_lua(callee, slot, nargs, None) {
                    Ok(frame) => frame,
                    Err(m) => return Err(self.throw_here(m)),
                };
                let saved = self.boundary;
                self.boundary = self.frames.len();
                let result = self.run(frame, 0);
                self.boundary = saved;
                result
            }
        }
    }

    #[inline]
    fn run_native(
        &mut self,
        func: &NativeFn,
        args: &[Value],
        caller: Option<&mut Frame>,
    ) -> Result<Rets, NativeError> {
        if self.native_depth >= MAX_NATIVE_DEPTH {
            return Err("stack overflow (natives nested too deeply)".into());
        }
        let roots = self.native_roots.len();
        self.native_depth += 1;
        let result = func(
            &mut NativeCtx {
                vm: self,
                caller,
                parked: false,
            },
            args,
        );
        self.native_depth -= 1;
        self.native_roots.truncate(roots);
        result
    }

    /// [`run_native`](Self::run_native) for a `call_then`'s continuation.
    fn run_then(
        &mut self,
        then: Then,
        args: &[Value],
        caller: Option<&mut Frame>,
    ) -> Result<Rets, NativeError> {
        if self.native_depth >= MAX_NATIVE_DEPTH {
            return Err("stack overflow (natives nested too deeply)".into());
        }
        let roots = self.native_roots.len();
        self.native_depth += 1;
        let result = then(
            &mut NativeCtx {
                vm: self,
                caller,
                parked: false,
            },
            args,
        );
        self.native_depth -= 1;
        self.native_roots.truncate(roots);
        result
    }

    /// Puts `f` in `frames`, so tracebacks and the collector see it while
    /// something else runs. A frame holding nothing stands in for it until
    /// [`unpark`](Self::unpark).
    #[inline]
    fn park(&mut self, f: &mut Frame) {
        let stand_in = self.frames.next_for(f.closure, &self.placeholder);
        stand_in.base = 0;
        stand_in.ret_to = 0;
        stand_in.ret_want = ALL_RESULTS;
        self.frames.enter_next(f);
    }

    #[inline]
    fn unpark(&mut self, f: &mut Frame) {
        self.frames.leave_plain(f);
    }

    /// Goes back to the calling frame from a finished one.
    #[inline(never)]
    fn leave(&mut self, f: &mut Frame) {
        if let Some(trail) = f.trail.take() {
            self.recycle_trail(trail);
        }
        self.frames.leave(f);
    }

    /// Runs a native called from `f` (parked in `frames` if it needs to be).
    #[inline]
    fn native_from(
        &mut self,
        f: &mut Frame,
        func: &NativeFn,
        args: &[Value],
    ) -> Result<Rets, NativeError> {
        self.run_native(func, args, Some(f))
    }

    /// Builds the frame for a call of Lua closure `callee` sitting at
    /// `func_slot` with `nargs` arguments above it.
    #[inline]
    fn enter_lua(
        &mut self,
        callee: FnRef,
        func_slot: usize,
        nargs: usize,
        want: Option<usize>,
    ) -> Result<Frame, String> {
        let Function::Lua(cl) = self.heap.function(callee) else {
            unreachable!("enter_lua on a native")
        };
        let mut frame = self.frames.take(callee, cl);
        self.frame_setup(&mut frame, func_slot, nargs, 1)?;
        frame.start(func_slot, want);
        Ok(frame)
    }

    /// The stack side of entering `new` at `func_slot + 1`: room for its
    /// registers, nil in the ones the arguments don't fill, and any arguments
    /// past its parameters go in `varargs`. `waiting` is 1 if the caller isn't
    /// in `frames` yet.
    #[inline(always)]
    fn frame_setup(
        &mut self,
        new: &mut FrameData,
        func_slot: usize,
        nargs: usize,
        waiting: usize,
    ) -> Result<(), String> {
        if self.frames.len() + waiting >= self.max_frames {
            return Err("stack overflow".into());
        }
        let proto = &new.cl.proto;
        let new_base = func_slot + 1;
        let np = proto.num_params as usize;
        let frame_top = new_base + (proto.max_stack as usize).max(nargs);
        if !self.ensure_stack(frame_top) {
            return Err("stack overflow".into());
        }
        if proto.is_vararg && nargs > np {
            keep_varargs(new, &self.stack[new_base + np..new_base + nargs]);
        }
        // the register window just has to exist, it isn't in use (or rooted)
        // past `frame_top`
        if self.stack.len() < new_base + REG_WINDOW {
            self.stack.resize(new_base + REG_WINDOW, Value::Nil);
        }
        // missing parameters are nil, registers above them start clean
        for slot in &mut self.stack[new_base + nargs.min(np)..frame_top] {
            *slot = Value::Nil;
        }
        Ok(())
    }

    /// Starts a call to a Lua function that isn't variadic, with nothing special
    /// about it (no `pcall`, no metamethod), in the next spare frame. That one
    /// already has the callee's `cl`. `false` when the stack's full.
    #[inline]
    fn push_plain(
        &mut self,
        f: &mut Frame,
        callee: FnRef,
        func_slot: usize,
        nargs: usize,
        ret_want: u32,
    ) -> bool {
        self.push_plain_here(f, callee, func_slot, nargs, ret_want)
    }

    /// [`push_plain`](Self::push_plain), but always inlined.
    #[inline(always)]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "stack slots stay far under u32, the stack is capped"
    )]
    fn push_plain_here(
        &mut self,
        f: &mut Frame,
        callee: FnRef,
        func_slot: usize,
        nargs: usize,
        ret_want: u32,
    ) -> bool {
        let base = func_slot + 1;
        if self.frames.len() + 1 >= self.max_frames {
            return false;
        }
        let Some(new) = self.frames.next() else {
            return false;
        };
        let proto = &new.cl.proto;
        let used = (proto.max_stack as usize).max(nargs);
        let clean = nargs.min(proto.num_params as usize);
        if base + used > MAX_STACK {
            return false;
        }
        self.stack_top = self.stack_top.max(base + used);
        if self.stack.len() < base + REG_WINDOW {
            self.stack.resize(base + REG_WINDOW, Value::Nil);
        }
        // missing parameters are nil, registers above them start clean
        self.stack[base + clean..base + used].fill(Value::Nil);
        new.closure = callee;
        new.pc = 0;
        new.base = base as u32;
        new.ret_to = func_slot as u32;
        new.ret_want = ret_want;
        new.plain = ret_want == 1;
        self.frames.enter_next(f);
        true
    }

    /// Closes open upvalues at `from` and above. Most frames don't have any, so
    /// that check is inline and the loop isn't.
    #[inline]
    fn close_upvalues(&mut self, from: usize) {
        if self.open_upvalues.last().is_some_and(|&(i, _)| i >= from) {
            self.close_upvalues_slow(from);
        }
    }

    #[inline(never)]
    fn close_upvalues_slow(&mut self, from: usize) {
        while let Some((i, u)) = self.open_upvalues.last() {
            let (i, u) = (*i, u.clone());
            if i < from {
                break;
            }
            let v = self.stack.get(i).copied().unwrap_or(Value::Nil);
            // off the stack (a root) into a cell the closures own
            if self.heap.marking() {
                self.heap.mark_now(v);
            }
            u.set(Upvalue::Closed(v));
            self.open_upvalues.pop();
        }
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "stack slots and pcs stay far under u32 (the stack and code are capped), opcodes are a byte"
    )]
    fn find_upvalue(&mut self, index: usize) -> UpvalRef {
        match self.open_upvalues.binary_search_by_key(&index, |&(i, _)| i) {
            Ok(at) => self.open_upvalues[at].1.clone(),
            Err(at) => {
                let u = self.heap.alloc_upvalue(Upvalue::Open {
                    index: index as u32,
                    thread: self.current,
                });
                self.open_upvalues.insert(at, (index, u.clone()));
                u
            }
        }
    }

    /// [`find_upvalue`](Self::find_upvalue) into `slot`, whose old cell gets
    /// used if it takes a new one.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "stack slots stay far under u32 (the stack is capped)"
    )]
    fn find_upvalue_in(&mut self, index: usize, slot: &mut UpvalRef) {
        match self.open_upvalues.binary_search_by_key(&index, |&(i, _)| i) {
            Ok(at) => *slot = self.open_upvalues[at].1.clone(),
            Err(at) => {
                let open = Upvalue::Open {
                    index: index as u32,
                    thread: self.current,
                };
                closures::reuse_cell(slot, open);
                self.open_upvalues.insert(at, (index, slot.clone()));
            }
        }
    }

    fn span_of(frame: &Frame, pc: usize) -> Span {
        frame.proto().spans.get(pc).copied().unwrap_or_default()
    }

    /// Traceback entries for `frame` at `pc`: itself, under whatever's inlined
    /// there and over the tail calls that led to it.
    fn frame_trace(&self, frame: &Frame, pc: usize) -> Vec<TraceEntry> {
        let mut entries = Vec::with_capacity(1);
        let mut entry = |spot: Spot<'_>, tail: bool| {
            let name = spot.name(frame);
            let mut function = match spot {
                Spot::Own | Spot::Around(_) if frame.cl.main => name.clone(),
                _ => format!("`{name}`"),
            };
            if tail {
                function.push_str(" (tail call)");
            }
            entries.push(TraceEntry {
                function,
                name,
                span: spot.span(frame, pc),
                source: self.source_of(&frame.cl),
            });
        };
        for spot in frame.spots(pc) {
            entry(spot, false);
            if let Spot::Inlined(c) = spot
                && c.tail
            {
                entry(Spot::Around(c), true);
            }
        }
        entries.extend(self.trail_trace(frame));
        entries
    }

    /// Traceback entries for the tail calls that led to `frame`.
    fn trail_trace(&self, frame: &Frame) -> Vec<TraceEntry> {
        let Some(trail) = &frame.trail else {
            return Vec::new();
        };
        let sites: Vec<TailSite> = trail.sites.iter().flatten().copied().collect();
        let last = sites.len().saturating_sub(1);
        sites
            .iter()
            .enumerate()
            .filter_map(|(i, site)| {
                let Function::Lua(c) = self.heap.function(site.closure) else {
                    return None;
                };
                let name = if c.main {
                    "<main>".to_string()
                } else {
                    c.proto.display_name().to_string()
                };
                let mut function = if c.main {
                    name.clone()
                } else {
                    format!("`{name}`")
                };
                function.push_str(" (tail call)");
                if i == last && trail.elided > 0 {
                    function.push_str(&format!(
                        " (after {} more tail call{})",
                        trail.elided,
                        if trail.elided == 1 { "" } else { "s" }
                    ));
                }
                let pc = (site.pc as usize).saturating_sub(1);
                Some(TraceEntry {
                    function,
                    name,
                    span: c.proto.spans.get(pc).copied().unwrap_or_default(),
                    source: self.source_of(c),
                })
            })
            .collect()
    }

    /// Builds the host-facing error, with a traceback of every frame.
    fn error_at(&self, frame: &Frame, pc: usize, message: String) -> RuntimeError {
        let mut traceback = self.frame_trace(frame, pc);
        traceback.extend(self.caller_trace());
        RuntimeError {
            message,
            span: Self::span_of(frame, pc),
            source: self.source_of(&frame.cl),
            traceback,
        }
    }

    /// Every waiting frame, innermost first, at its call site.
    fn caller_trace(&self) -> impl Iterator<Item = TraceEntry> + '_ {
        // a caller's `pc` already points past its CALL
        self.frames
            .iter()
            .rev()
            .flat_map(|caller| self.frame_trace(caller, caller.pc().saturating_sub(1)))
    }

    /// An error raised outside any running Lua frame (in a native called
    /// through [`NativeCtx::call`] or by the host). It points at the Lua call
    /// site that led here, if there is one.
    fn error_here(&self, message: String) -> RuntimeError {
        let traceback: Vec<TraceEntry> = self.caller_trace().collect();
        match traceback.first() {
            Some(site) => RuntimeError {
                message,
                span: site.span,
                source: site.source.clone(),
                traceback,
            },
            None => RuntimeError {
                message,
                span: Span::default(),
                source: SourceFile::new("[host]", ""),
                traceback,
            },
        }
    }

    /// `"file:line: "`, Lua's position prefix for error messages.
    fn position(source: &SourceFile, span: Span) -> String {
        format!("{}:{}: ", source.name, source.line_col(span.start).0)
    }

    /// A runtime error at `pc` in `frame`, `pcall` sees `"file:line: msg"`.
    fn throw(&mut self, frame: &Frame, pc: usize, message: String) -> Thrown {
        let error = self.error_at(frame, pc, String::new());
        self.raise(error, NativeError::Message(message), 0)
            .failed_at(pc)
    }

    fn throw_here(&mut self, message: String) -> Thrown {
        let error = self.error_here(String::new());
        self.raise(error, NativeError::Message(message), 1)
    }

    /// Turns a native's error into a throw at the call site in `frame`.
    fn native_throw(&mut self, frame: &Frame, pc: usize, e: NativeError) -> Thrown {
        let error = self.error_at(frame, pc, String::new());
        self.raise(error, e, 0).failed_at(pc)
    }

    fn native_throw_here(&mut self, e: NativeError) -> Thrown {
        let error = self.error_here(String::new());
        self.raise(error, e, 1)
    }

    /// Turns `e` into a throw, using `error` for the position and traceback.
    /// `skip` is how many levels of `error(v, level)` are natives with no
    /// position: 0 when a script called the native that raised, 1 when another
    /// native (or the host) did, like in `pcall(error, "x")`.
    fn raise(&mut self, mut error: RuntimeError, e: NativeError, skip: u32) -> Thrown {
        // the traceback has every frame in it, or catching errors deep down in
        // a loop is nearly free for the script and slow for us
        self.spend(error.traceback.len() as u64 * TRACE_COST);
        let positioned = |error: &RuntimeError, text: &str| {
            if error.traceback.is_empty() {
                text.to_string()
            } else {
                format!("{}{text}", Self::position(&error.source, error.span))
            }
        };
        let e = match e {
            // a yield that can't happen here (a native called from another
            // native, a metamethod, `pcall`...)
            NativeError::Yield(_) => NativeError::Message(self.nested_yield_message()),
            NativeError::CallThen(_) => NativeError::Message("call_then can't be used here".into()),
            e => e,
        };
        match e {
            NativeError::Yield(_) | NativeError::CallThen(_) => {
                unreachable!("turned into a message above")
            }
            NativeError::Rethrow(r) => r.0,
            NativeError::OutOfMemory => {
                error.message = OUT_OF_MEMORY.to_string();
                let value = Value::String(self.heap.intern(OUT_OF_MEMORY));
                Thrown::new(error, value, false)
            }
            NativeError::Uncatchable(m) => {
                let value = Value::String(self.heap.intern(&m));
                error.message = m;
                Thrown::new(error, value, false)
            }
            NativeError::Message(m) => {
                self.spend_bytes(m.len());
                let text = positioned(&error, &m);
                error.message = m;
                Thrown::new(error, Value::String(self.heap.intern_owned(text)), true)
            }
            NativeError::Raise { value, level } => {
                if let Value::String(s) = value {
                    self.spend_bytes(self.heap.bytes(s).len());
                }
                // level 1 is where `error` was called, level 2 the call site of
                // the function that called `error`
                let at = level
                    .checked_sub(1 + skip)
                    .map(|i| error.traceback.get(i as usize));
                let positioned_level = matches!(at, Some(Some(_)));
                if let Some(Some(entry)) = at {
                    error.span = entry.span;
                    error.source = entry.source.clone();
                }
                error.message = match value {
                    Value::String(s) => self.heap.get(s).to_string(),
                    Value::Nil => "nil".to_string(),
                    Value::Bool(_) | Value::Number(_) => value.display(&self.heap),
                    other => format!("(error object is a {} value)", other.type_name()),
                };
                let value = match value {
                    Value::String(s) if positioned_level => {
                        let text = positioned(&error, self.heap.get(s));
                        Value::String(self.heap.intern_owned(text))
                    }
                    v => v,
                };
                Thrown::new(error, value, true)
            }
        }
    }

    #[cold]
    #[inline(never)]
    /// Starts a run's budget: the whole instruction limit in reserve and an
    /// empty slice, so the first charge also checks for an interrupt.
    fn reset_budget(&mut self) {
        self.budget = 0;
        self.reserve = self.instruction_limit.unwrap_or(u64::MAX);
    }

    /// Takes `n` off the budget without failing. If that's all of it, the next
    /// instruction is the one that stops.
    pub(crate) fn spend(&mut self, n: u64) {
        take_budget(&mut self.budget, &mut self.reserve, n);
    }

    /// Spends what copying, hashing or comparing `n` bytes costs, an
    /// instruction for every 64 (nothing for short strings).
    #[inline]
    pub(crate) fn spend_bytes(&mut self, n: usize) {
        if n >= BYTES_PER_INSTRUCTION {
            self.spend((n / BYTES_PER_INSTRUCTION) as u64);
        }
    }

    /// The current slice can't pay for `n`, so stop for an interrupt or the
    /// limit, otherwise refill it. Out of line so the check in the dispatch
    /// loop stays a compare and a subtract.
    pub(crate) fn charge_slow(&mut self, f: &Frame, pc: usize, n: u64) -> Result<(), Thrown> {
        self.refill_budget(f, pc, n, None)?;
        self.budget -= n;
        Ok(())
    }

    /// Makes the slice big enough for `n` without spending it, unless the
    /// script got interrupted or hit the limit. With `pause_at` the
    /// instruction there hasn't changed anything yet, so hitting the limit
    /// can pause the thread there instead (see
    /// [`set_pause_on_budget`](Self::set_pause_on_budget)).
    #[cold]
    #[inline(never)]
    fn refill_budget(
        &mut self,
        f: &Frame,
        pc: usize,
        n: u64,
        pause_at: Option<usize>,
    ) -> Result<(), Thrown> {
        if self.interrupt.flag.swap(false, Ordering::AcqRel) {
            let mut t = self.throw(f, pc, INTERRUPTED.into());
            t.make_uncatchable();
            return Err(t);
        }
        if self.current_mark() == heap::Mark::Kill {
            return Err(self.stop_thrown(Some((f, pc))));
        }
        let slice = if self.kills == 0 { BUDGET_SLICE } else { n };
        while self.budget < n {
            if self.reserve == 0 {
                if let Some(at) = pause_at
                    && self.pause_on_budget
                {
                    // nothing spent since it got resumed, so one charge costs
                    // more than the whole limit. pausing again would never get
                    // anywhere, let it go over this once
                    if Some(self.budget) == self.instruction_limit && self.can_pause().is_ok() {
                        self.budget = n;
                        return Ok(());
                    }
                    return self.budget_pause(f, pc, at);
                }
                return Err(self.limit_reached(f, pc));
            }
            let take = self.reserve.min(slice);
            self.reserve -= take;
            self.budget += take;
        }
        Ok(())
    }

    /// Charges `n` instructions to the running script's budget (see
    /// [`NativeCtx::charge`]).
    #[inline]
    pub fn charge(&mut self, n: u64) -> Result<(), NativeError> {
        if self.budget >= n {
            self.budget -= n;
            return Ok(());
        }
        self.charge_native(n)
    }

    /// [`Vm::charge`] when the current slice can't pay: an interrupt or the
    /// limit stop the native, otherwise the slice gets refilled.
    #[cold]
    #[inline(never)]
    fn charge_native(&mut self, n: u64) -> Result<(), NativeError> {
        if self.interrupt.flag.swap(false, Ordering::AcqRel) {
            return Err(NativeError::Uncatchable(INTERRUPTED.into()));
        }
        if self.current_mark() == heap::Mark::Kill {
            self.drain_slice();
            return Err(NativeError::Uncatchable(KILLED.into()));
        }
        while self.budget < n {
            if self.reserve == 0 {
                return Err(NativeError::Uncatchable(limit_message(
                    self.instruction_limit,
                )));
            }
            let slice = if self.kills == 0 {
                BUDGET_SLICE.max(n)
            } else {
                n
            };
            let take = self.reserve.min(slice);
            self.reserve -= take;
            self.budget += take;
        }
        self.budget -= n;
        Ok(())
    }

    /// Where `os.time`, `os.date`, `os.clock` and the task timers get the time
    /// from: a function giving the time since the Unix epoch. Without one the
    /// VM uses std's clocks, which don't exist on `wasm32-unknown-unknown`, so
    /// set one there (from `Date.now()`, say). `os.clock` starts again from 0.
    pub fn set_clock(&mut self, clock: Rc<dyn Fn() -> std::time::Duration>) {
        self.clock.set(clock);
    }

    /// The time since the Unix epoch, or `None` with no clock to read.
    pub fn wall_time(&self) -> Option<std::time::Duration> {
        self.clock.wall_time()
    }

    /// The time since the VM was made (or since its clock was set), what
    /// `os.clock` gives. `None` with no clock to read.
    pub fn uptime(&self) -> Option<std::time::Duration> {
        self.clock.uptime()
    }

    /// A function giving the time since the VM was made (or since its clock
    /// was set), never going backwards. `None` with no clock to read.
    pub fn uptime_fn(&self) -> Rc<dyn Fn() -> Option<std::time::Duration>> {
        self.clock.uptime_fn()
    }

    /// The flag that interrupts this VM's scripts, to hand off to other tasks
    /// or threads.
    pub fn interrupt_handle(&self) -> Arc<Interrupt> {
        self.interrupt.clone()
    }

    /// Out of instructions with pausing on: a task the host resumed parks
    /// at `at` and waits for its next resume, anything else dies like it
    /// would without.
    #[cold]
    fn budget_pause(&mut self, f: &Frame, pc: usize, at: usize) -> Result<(), Thrown> {
        self.stop_at_pause(f, pc)?;
        if self.can_pause().is_err() {
            return Err(self.limit_reached(f, pc));
        }
        self.pause_at(at, coroutine::Pause::Budget, None)
    }

    fn limit_reached(&mut self, f: &Frame, pc: usize) -> Thrown {
        let message = limit_message(self.instruction_limit);
        let mut t = self.throw(f, pc, message);
        t.make_uncatchable();
        t
    }

    /// Whether `l == r` (not raw-equal) might go to `__eq`: both tables and at
    /// least one has a metatable.
    #[inline]
    fn may_have_eq(&self, l: Value, r: Value) -> bool {
        match (l, r) {
            (Value::Table(x), Value::Table(y)) => {
                self.heap.table(x).meta().is_some() || self.heap.table(y).meta().is_some()
            }
            (Value::UserData(x), Value::UserData(y)) => {
                self.ud_meta(x).is_some() || self.ud_meta(y).is_some()
            }
            _ => false,
        }
    }

    /// The rest of a `RETURN` from a comparison metamethod or a `call_then`
    /// frame, out of the dispatch loop since almost no return needs it.
    #[cold]
    #[inline(never)]
    fn after_return(
        &mut self,
        f: &mut Frame,
        after: After,
        ret_to: usize,
        top: &mut usize,
    ) -> Result<(), Thrown> {
        match after {
            After::Nothing => Ok(()),
            // its result picks the jump
            After::Cond(expect) => {
                let result = self.stack[ret_to].is_truthy();
                self.finish_cond(f, result, expect)
            }
            After::Len => self.finish_len(f, ret_to),
            After::Then => self.then_returned(f, ret_to, top),
        }
    }

    /// Finishes a comparison decided out of line (by a metamethod). Skips the
    /// `JMP` after it, or takes it, like the dispatch loop would.
    fn finish_cond(&mut self, f: &mut Frame, result: bool, expect: bool) -> Result<(), Thrown> {
        if result != expect {
            let next = f.pc() + 1;
            f.set_pc(next);
            return Ok(());
        }
        let jump = f.cl.proto.code.get(f.pc()).copied();
        if let Some(j) = jump.filter(|j| j.op() == Some(Op::Jmp)) {
            let by = j.sax();
            if by < 0 {
                let n = by.unsigned_abs() as u64;
                if self.budget < n {
                    let pc = f.pc();
                    self.charge_slow(f, pc, n)?;
                } else {
                    self.budget -= n;
                }
            }
            let next = f.pc() + 1;
            f.set_pc(offset(next, by));
        }
        Ok(())
    }

    fn ensure_stack(&mut self, len: usize) -> bool {
        if len > MAX_STACK {
            return false;
        }
        // callers write every slot they claim here before anything reads it (or
        // the collector scans it), so spare slots don't need clearing
        if self.stack_top < len {
            self.stack_top = len;
            if self.stack.len() < len {
                self.stack.resize(len, Value::Nil);
            }
        }
        true
    }

    /// Copies `values` to `dest`, adjusted to `want` (padding with nil or
    /// truncating). Returns the new `top` (one past the last value written).
    fn place_results(&mut self, dest: usize, values: &[Value], want: Option<usize>) -> usize {
        let n = want.unwrap_or(values.len());
        self.ensure_stack(dest + n);
        for i in 0..n {
            self.stack[dest + i] = values.get(i).copied().unwrap_or(Value::Nil);
        }
        dest + n
    }

    /// [`place_results`](Self::place_results) for what a coroutine just
    /// yielded, after a `true` if it was `coroutine.resume` that asked.
    fn place_yielded(&mut self, dest: usize, ok: bool, want: Option<usize>) -> usize {
        let skip = usize::from(ok);
        // `for v in gen` and `local ok, v = coroutine.resume(co)`
        if want == Some(1 + skip) && self.yielded.len() == 1 {
            self.ensure_stack(dest + 1 + skip);
            if ok {
                self.stack[dest] = Value::Bool(true);
            }
            self.stack[dest + skip] = self.yielded[0];
            return dest + 1 + skip;
        }
        let n = want.unwrap_or(self.yielded.len() + skip);
        self.ensure_stack(dest + n);
        for i in 0..n {
            self.stack[dest + i] = if i < skip {
                Value::Bool(true)
            } else {
                self.yielded.get(i - skip).copied().unwrap_or(Value::Nil)
            };
        }
        if self.yielded.spilled() {
            self.yielded = Rets::new();
        }
        dest + n
    }

    fn index(&self, obj: Value, key: Value) -> Result<Value, String> {
        match obj {
            Value::Table(t) => Ok(self.heap.table(t).get(key)),
            Value::String(_) => match (self.string_methods, key) {
                (Some(m), Value::String(k)) => Ok(self.heap.table(m).get_str(k)),
                _ => Ok(Value::Nil),
            },
            other => Err(format!(
                "attempt to index {} with {}",
                other.type_name(),
                self.describe_key(key)
            )),
        }
    }

    fn set_index(&mut self, obj: Value, key: Value, value: Value) -> Result<(), String> {
        match obj {
            Value::Table(t) => self
                .heap
                .with_table(t, |tbl| tbl.set(key, value))
                .map_err(|e| e.message().to_string()),
            other => Err(format!(
                "attempt to index {} with {}",
                other.type_name(),
                self.describe_key(key)
            )),
        }
    }

    fn describe_key(&self, key: Value) -> String {
        match key {
            Value::String(s) => format!("'{}'", self.heap.get(s)),
            Value::Number(n) => format_number(n),
            other => other.type_name().to_string(),
        }
    }

    /// Runs `entry` until it returns. Frames below `self.boundary` belong to
    /// whoever called us and never get popped here.
    fn run(&mut self, entry: Frame, top: usize) -> Result<Rets, Thrown> {
        let mut f = entry;
        let mut top = top;
        loop {
            let step = if self.hooks.hook.is_some() {
                self.dispatch::<true>(&mut f, &mut top)
            } else {
                self.dispatch::<false>(&mut f, &mut top)
            };
            match step {
                Ok(Some(values)) => {
                    self.frames.keep(f);
                    return Ok(values);
                }
                Ok(None) => {}
                // a coroutine suspends, its frame waits for the next resume
                Err(thrown) if thrown.yielding() => {
                    // a pause starts its instruction over, which might read top
                    if let Some(coroutine::Pending::At { top: t, .. }) = &mut self.yield_dest {
                        *t = top;
                    }
                    self.frames.push(f);
                    return Err(thrown);
                }
                Err(thrown) => self.raised(&mut f, &mut top, thrown)?,
            }
        }
    }

    /// [`dispatch`](Self::dispatch) for `callback.rs`. That gets inlined all
    /// over, and calling `dispatch` from there changes how it gets compiled
    /// (`fib` is 1% slower).
    #[inline(never)]
    fn dispatch_callback(
        &mut self,
        f: &mut Frame,
        top: &mut usize,
    ) -> Result<Option<Rets>, Thrown> {
        self.dispatch::<false>(f, top)
    }

    /// `f` raised an error. `Ok` if a `pcall` in this run caught it, and `f` is
    /// where to carry on.
    fn raised(&mut self, f: &mut Frame, top: &mut usize, thrown: Thrown) -> Result<(), Thrown> {
        if thrown.catchable() {
            return self.unwind(f, top, thrown);
        }
        let base = self
            .frames
            .get(self.boundary)
            .map_or(f.base(), |fr| fr.base());
        self.close_upvalues(base);
        self.frames.truncate(self.boundary);
        let boundary = self.boundary;
        let thens = self.thens();
        while thens.last().is_some_and(|t| t.depth > boundary) {
            thens.pop();
        }
        Err(thrown)
    }

    /// Pops frames until a protected one, whose caller gets `false, value`.
    /// Reaching this run's boundary passes the error on.
    fn unwind(&mut self, f: &mut Frame, top: &mut usize, mut thrown: Thrown) -> Result<(), Thrown> {
        if let Some(pc) = thrown.take_at() {
            f.set_pc(pc + 1);
        }
        // `xpcall`'s handler goes first, so it can see where it failed
        let mut handled = None;
        if let Some(handler) = self.waiting_handler(f)
            && self.has_room_for_handler()
        {
            match self.run_handler(f, handler, thrown.value()) {
                Ok(values) => handled = Some(values),
                Err(t) => return self.raised(f, top, t),
            }
        }
        loop {
            self.close_upvalues(f.base());
            if f.after == After::Then {
                let wait = self
                    .thens()
                    .pop()
                    .expect("a call_then frame's continuation");
                if wait.dest.catch != coroutine::Catch::None {
                    self.leave(f);
                    return self.catch_then(f, wait.dest, thrown, handled, top);
                }
            }
            if f.protected {
                let (dest, want, xpcall) = (f.ret_to(), f.ret_want(), f.xpcall);
                self.leave(f);
                let values = match handled {
                    Some(values) => values,
                    None if xpcall => {
                        let handler = self.stack[dest];
                        self.run_handler(f, handler, thrown.value())?
                    }
                    None => smallvec![Value::Bool(false), thrown.value()],
                };
                let end = self.place_results(dest, &values, want);
                if want.is_none() {
                    *top = end;
                }
                return Ok(());
            }
            if self.frames.len() == self.boundary {
                return Err(thrown);
            }
            self.leave(f);
        }
    }

    /// The handler an error in `f` goes to, if what catches it is an `xpcall`
    /// in this run.
    fn waiting_handler(&mut self, f: &Frame) -> Option<Value> {
        let mut then = self.thens().len();
        let mut depth = self.frames.len();
        let mut frame = f;
        loop {
            if frame.after == After::Then {
                then -= 1;
                let dest = self.heap.thread(self.current).state.thens[then].dest;
                match dest.catch {
                    coroutine::Catch::None => {}
                    coroutine::Catch::Pcall => return None,
                    coroutine::Catch::Xpcall => return Some(self.stack[dest.slot]),
                }
            }
            if frame.protected {
                return frame.xpcall.then(|| self.stack[frame.ret_to()]);
            }
            if depth == self.boundary {
                return None;
            }
            depth -= 1;
            frame = self.frames.get(depth)?;
        }
    }

    /// Whether a handler can run on top of the frames that failed. After a
    /// stack overflow it can't, so it waits until they're gone.
    fn has_room_for_handler(&self) -> bool {
        let frames = (self.max_frames / 8).clamp(4, 64);
        self.frames.len() + frames < self.max_frames
            && self.stack_top + frames * REG_WINDOW < MAX_STACK
            && self.depth + 8 < MAX_NATIVE_DEPTH
            && self.native_depth + 8 < MAX_NATIVE_DEPTH
    }

    /// Calls the function at `func_slot` with `nargs` arguments above it.
    /// Natives run to the end right here, Lua functions get a new frame and run
    /// when the dispatch loop carries on.
    #[allow(clippy::too_many_arguments)]
    fn call(
        &mut self,
        f: &mut Frame,
        pc: usize,
        func_slot: usize,
        nargs: usize,
        want: Option<usize>,
        top: &mut usize,
        protected: bool,
    ) -> Result<(), Thrown> {
        let callee = match self.stack[func_slot] {
            Value::Function(r) => r,
            _ => {
                let n = self
                    .resolve_call(func_slot, nargs)
                    .map_err(|m| self.throw(f, pc, m))?;
                return self.call(f, pc, func_slot, n, want, top, protected);
            }
        };
        self.call_resolved(f, pc, callee, func_slot, nargs, want, top, protected)
    }

    /// [`call`](Self::call) once the callee is known to be a function. Its own
    /// function only for the dispatch loop's layout (`loops` is 1% faster).
    #[allow(clippy::too_many_arguments)]
    fn call_resolved(
        &mut self,
        f: &mut Frame,
        pc: usize,
        callee: FnRef,
        func_slot: usize,
        nargs: usize,
        want: Option<usize>,
        top: &mut usize,
        protected: bool,
    ) -> Result<(), Thrown> {
        match self.heap.function(callee) {
            Function::Lua(cl) => {
                // `f` waits, and is the new frame from here
                self.frames.next_for(callee, cl);
                self.frames.enter_next(f);
                match self.frame_setup(f, func_slot, nargs, 0) {
                    Ok(()) => {
                        f.start(func_slot, want);
                        f.protected = protected;
                        Ok(())
                    }
                    Err(m) => {
                        self.unpark(f);
                        Err(self.throw(f, pc, m))
                    }
                }
            }
            Function::Native(native) if native.special == Some(Special::Pcall) => {
                self.pcall(f, pc, func_slot, nargs, want, top)
            }
            Function::Native(native) if native.special == Some(Special::Xpcall) => {
                self.xpcall(f, pc, func_slot, nargs, want, top)
            }
            Function::Native(Native {
                special: Some(Special::Yield),
                ..
            }) => self.yield_from(f, pc, func_slot, nargs, want),
            Function::Native(Native {
                special: Some(special @ (Special::Resume | Special::Wrapped)),
                bound,
                ..
            }) => {
                let (special, bound) = (*special, *bound);
                let call = coroutine::Parked {
                    slot: func_slot,
                    want,
                    catch: coroutine::Catch::None,
                    around: 0,
                };
                let end = match self.resume_from(f, pc, special, bound, func_slot, nargs, call) {
                    Ok(Some(results)) => self.place_results(func_slot, &results, want),
                    Ok(None) => self.place_yielded(func_slot, special == Special::Resume, want),
                    Err(t) => return self.resume_ended(f, pc, t, call, top),
                };
                if want.is_none() {
                    *top = end;
                }
                Ok(())
            }
            Function::Native(native) => {
                if let (Some(fast), false, 0..=3) = (native.fast, protected, nargs) {
                    // where they are, not a copy. they were only just written, and
                    // the CPU has to wait on that to copy them whole
                    let args = func_slot + 1..func_slot + 1 + nargs;
                    if let Some(out) = fast(self, args) {
                        // one result into the callee's slot, almost every
                        // `math.floor(x)`. the slot's in the frame already
                        if let (Fast::One(v), Some(1)) = (out, want) {
                            self.stack[func_slot] = v;
                            return Ok(());
                        }
                        let end = match out {
                            Fast::One(v) => self.place_results(func_slot, &[v], want),
                            Fast::Two(v, w) => self.place_results(func_slot, &[v, w], want),
                        };
                        if want.is_none() {
                            *top = end;
                        }
                        return Ok(());
                    }
                }
                let Function::Native(native) = self.heap.function(callee) else {
                    unreachable!("matched as a native above")
                };
                if let (Some(plain), false) = (&native.plain, protected)
                    && let Some(out) = plain(&self.stack[func_slot + 1..func_slot + 1 + nargs])
                {
                    if let (Plain::One(v), Some(1)) = (out, want) {
                        self.stack[func_slot] = v;
                        return Ok(());
                    }
                    let end = match out {
                        Plain::One(v) => self.place_results(func_slot, &[v], want),
                        Plain::Nothing => self.place_results(func_slot, &[], want),
                    };
                    if want.is_none() {
                        *top = end;
                    }
                    return Ok(());
                }
                let func = native.func.clone();
                let args = ArgBuf::from_slice(&self.stack[func_slot + 1..func_slot + 1 + nargs]);
                match self.native_from(f, &func, &args) {
                    Err(NativeError::Yield(values)) if !protected => {
                        if let Err(m) = self.check_yield() {
                            self.stop_at_pause(f, pc)?;
                            return Err(self.throw(f, pc, m));
                        }
                        self.yielded = values;
                        self.yield_dest = Some(coroutine::Pending::Call(coroutine::Parked {
                            slot: func_slot,
                            want,
                            catch: coroutine::Catch::None,
                            around: 0,
                        }));
                        Err(Thrown::yield_signal())
                    }
                    Ok(mut results) => {
                        if protected {
                            results.insert(0, Value::Bool(true));
                        }
                        let end = self.place_results(func_slot, &results, want);
                        if want.is_none() {
                            *top = end;
                        }
                        Ok(())
                    }
                    Err(e) => self.native_failed(f, pc, e, func_slot, want, top),
                }
            }
        }
    }

    /// A native a script called returned an error, or a `call_then` (which is
    /// out here so the call path stays the shape it was).
    #[inline(never)]
    fn native_failed(
        &mut self,
        f: &mut Frame,
        pc: usize,
        e: NativeError,
        func_slot: usize,
        want: Option<usize>,
        top: &mut usize,
    ) -> Result<(), Thrown> {
        match e {
            NativeError::CallThen(ct) => {
                let dest = coroutine::Parked {
                    slot: func_slot,
                    want,
                    catch: coroutine::Catch::None,
                    around: 0,
                };
                self.call_then(f, pc, *ct, dest, top)
            }
            e => Err(self.native_throw(f, pc, e)),
        }
    }

    /// `return g(...)`. A Lua `g` takes over this frame (same caller, same
    /// result slot, still protected if this frame was), so tail recursion runs
    /// in constant stack. Anything else is a normal call whose results the
    /// `RETURN` after it passes on.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "stack slots and pcs stay far under u32 (the stack and code are capped), opcodes are a byte"
    )]
    fn tail_call(
        &mut self,
        f: &mut Frame,
        pc: usize,
        func_slot: usize,
        nargs: usize,
        top: &mut usize,
    ) -> Result<(), Thrown> {
        let nargs = self
            .resolve_call(func_slot, nargs)
            .map_err(|m| self.throw(f, pc, m))?;
        let Value::Function(callee) = self.stack[func_slot] else {
            unreachable!("resolve_call leaves a function")
        };
        let Function::Lua(cl) = self.heap.function(callee) else {
            return self.call(f, pc, func_slot, nargs, None, top, false);
        };
        let cl = cl.clone();
        self.close_upvalues(f.base());
        let own_slot = f.base() - 1;
        self.stack
            .copy_within(func_slot..func_slot + 1 + nargs, own_slot);
        let site = TailSite {
            closure: f.closure,
            pc: f.pc() as u32,
        };
        // the callee gets this frame. where it returns to and what happens
        // then stay the way they are
        let caller = std::mem::replace(&mut f.cl, cl);
        f.varargs.clear();
        if let Err(m) = self.frame_setup(f, own_slot, nargs, 1) {
            // it's still the caller's error
            f.cl = caller;
            return Err(self.throw(f, pc, m));
        }
        f.closure = callee;
        f.pc = 0;
        f.call_reported = false;
        f.plain = false;
        f.trail
            .get_or_insert_with(|| self.trail_pool.pop().unwrap_or_default())
            .push(site);
        Ok(())
    }

    #[inline(never)]
    fn recycle_trail(&mut self, mut trail: Box<TailTrail>) {
        if self.trail_pool.len() < 16 {
            *trail = TailTrail::default();
            self.trail_pool.push(trail);
        }
    }

    /// `pcall(g, ...)`, calls `g` so errors come back as `false, value` instead
    /// of propagating.
    fn pcall(
        &mut self,
        f: &mut Frame,
        pc: usize,
        func_slot: usize,
        nargs: usize,
        want: Option<usize>,
        top: &mut usize,
    ) -> Result<(), Thrown> {
        if nargs == 0 {
            return Err(self.throw(f, pc, "missing argument #1 to 'pcall'".into()));
        }
        let dest = coroutine::Parked {
            slot: func_slot,
            want,
            catch: coroutine::Catch::Pcall,
            around: 0,
        };
        self.protected_call(f, pc, nargs - 1, dest, top)
    }

    /// `xpcall(g, handler, ...)`, `pcall` with the error value going through
    /// `handler` first. It runs before the stack unwinds, so it can look at the
    /// frames that failed (see [`unwind`](Self::unwind)).
    fn xpcall(
        &mut self,
        f: &mut Frame,
        pc: usize,
        func_slot: usize,
        nargs: usize,
        want: Option<usize>,
        top: &mut usize,
    ) -> Result<(), Thrown> {
        let args = &self.stack[func_slot + 1..func_slot + 1 + nargs];
        let checked = match (stdlib::arg(args, 0, "xpcall"), args.get(1)) {
            (Err(e), _) => Err(e),
            (Ok(_), Some(&h @ Value::Function(_))) => Ok(h),
            (Ok(_), Some(&other)) => Err(stdlib::bad_arg(2, "xpcall", "function", other)),
            (Ok(_), None) => Err("missing argument #2 to 'xpcall'".into()),
        };
        let handler = checked.map_err(|e| self.native_throw(f, pc, e))?;
        // the handler waits in xpcall's own slot, where the results go, so it
        // stays on the stack (and alive) while `g` runs or sits parked
        self.stack[func_slot] = handler;
        self.stack
            .copy_within(func_slot + 3..func_slot + 1 + nargs, func_slot + 2);
        let dest = coroutine::Parked {
            slot: func_slot,
            want,
            catch: coroutine::Catch::Xpcall,
            around: 0,
        };
        self.protected_call(f, pc, nargs - 2, dest, top)
    }

    /// The shared part of `pcall` and `xpcall`: calls the function at
    /// `dest.slot + 1` with `nargs` arguments above it, and puts `true` and its
    /// results, or what the error turned into, at `dest`. Lua functions
    /// and plain natives run right here, so they can yield like any call.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "stack slots and pcs stay far under u32 (the stack and code are capped), opcodes are a byte"
    )]
    fn protected_call(
        &mut self,
        f: &mut Frame,
        pc: usize,
        nargs: usize,
        dest: coroutine::Parked,
        top: &mut usize,
    ) -> Result<(), Thrown> {
        let coroutine::Parked {
            slot: func_slot,
            want,
            catch,
            around,
        } = dest;
        let target_slot = func_slot + 1;
        // a callable table runs through its `__call`, like any call
        let nargs = self.resolve_call(target_slot, nargs).unwrap_or(nargs);
        let target = self.stack[target_slot];
        let finish = |vm: &mut Vm, values: &[Value], top: &mut usize| {
            let end = vm.place_results(func_slot, values, want);
            if want.is_none() {
                *top = end;
            }
        };
        let caught = match target {
            // a Lua function runs in this dispatch loop, in a protected frame
            // whose results go to the protected call's own slot
            Value::Function(r) if matches!(self.heap.function(r), Function::Lua(_)) => {
                // a frame only has room for one of them, so the rest of the
                // `true`s wait with a `call_then`
                if around > 0 {
                    let args = &self.stack[target_slot + 1..target_slot + 1 + nargs];
                    let ct = CallThen::pass(target, args);
                    return self.call_then(f, pc, ct, dest, top);
                }
                let r = self.call(f, pc, target_slot, nargs, want, top, true);
                if r.is_ok() {
                    f.ret_to = func_slot as u32;
                    f.xpcall = catch == coroutine::Catch::Xpcall;
                }
                return r;
            }
            Value::Function(r) => match self.heap.function(r) {
                // `pcall(coroutine.yield, ...)` yields, and resuming it gives
                // `true` and the resume's values
                Function::Native(Native {
                    special: Some(Special::Yield),
                    ..
                }) => match self.check_yield() {
                    Ok(()) => {
                        let args = &self.stack[target_slot + 1..target_slot + 1 + nargs];
                        self.yielded = few(args);
                        self.yield_dest = Some(coroutine::Pending::Call(dest));
                        return Err(Thrown::yield_signal());
                    }
                    Err(m) => {
                        self.stop_at_pause(f, pc)?;
                        self.throw(f, pc, m)
                    }
                },
                // a plain native runs the way any call runs it, with nothing
                // nested in between, so it can yield
                Function::Native(native) if native.special.is_none() => {
                    let func = native.func.clone();
                    let args =
                        ArgBuf::from_slice(&self.stack[target_slot + 1..target_slot + 1 + nargs]);
                    match self.native_from(f, &func, &args) {
                        Ok(mut values) => {
                            dest.succeeded(&mut values);
                            finish(self, &values, top);
                            return Ok(());
                        }
                        Err(NativeError::Yield(values)) => match self.check_yield() {
                            Ok(()) => {
                                self.yielded = values;
                                self.yield_dest = Some(coroutine::Pending::Call(dest));
                                return Err(Thrown::yield_signal());
                            }
                            Err(m) => {
                                self.stop_at_pause(f, pc)?;
                                self.throw(f, pc, m)
                            }
                        },
                        Err(NativeError::CallThen(ct)) => {
                            return self.call_then(f, pc, *ct, dest, top);
                        }
                        // like a native that called it, so `pcall(error, "x")`
                        // gets no position
                        Err(e) => {
                            let error = self.error_at(f, pc, String::new());
                            self.raise(error, e, 1)
                        }
                    }
                }
                // neither is `pcall(coroutine.resume, co)`, so `co` can pause
                Function::Native(Native {
                    special: Some(special @ (Special::Resume | Special::Wrapped)),
                    bound,
                    ..
                }) => {
                    let (special, bound) = (*special, *bound);
                    match self.resume_caught(f, pc, special, bound, target_slot, nargs, dest) {
                        Ok(values) => {
                            let mut values = self.resumed(special, values);
                            dest.succeeded(&mut values);
                            finish(self, &values, top);
                            return Ok(());
                        }
                        Err(t) if t.yielding() => {
                            return self.resume_ended(f, pc, t, dest, top);
                        }
                        Err(t) => t,
                    }
                }
                // `pcall(pcall, g)`: only the inner one can catch anything, so
                // `g` gets called right here too
                _ => {
                    if around == 0
                        && let Some((nargs, dest)) = self.nested_protected(nargs, dest)
                    {
                        return self.protected_call(f, pc, nargs, dest, top);
                    }
                    // the inner one's arguments are wrong (or it's too many
                    // of them). nested, it says so
                    self.park(f);
                    let result = self.invoke_at(target_slot, nargs);
                    self.unpark(f);
                    match result {
                        Ok(mut values) => {
                            dest.succeeded(&mut values);
                            finish(self, &values, top);
                            return Ok(());
                        }
                        Err(t) => t,
                    }
                }
            },
            other => {
                // a plain message, like the nested call used to give
                let msg = format!("attempt to call a {} value", other.type_name());
                let v = self.string(&msg);
                let mut t = self.throw(f, pc, msg);
                t.set_value(v);
                t
            }
        };
        if !caught.catchable() {
            return Err(caught);
        }
        let mut values = if catch == coroutine::Catch::Xpcall {
            let handler = self.stack[func_slot];
            self.run_handler(f, handler, caught.value())?
        } else {
            smallvec![Value::Bool(false), caught.value()]
        };
        if around > 0 {
            dest.wrap(&mut values);
        }
        finish(self, &values, top);
        Ok(())
    }

    /// `pcall` or `xpcall` around more of them. Goes in to the innermost, moves
    /// what that one calls to `dest.slot + 1`, and gives back how many arguments
    /// it has and the new `dest`. `None` if the first one in can't be called
    /// like that.
    #[cold]
    #[inline(never)]
    fn nested_protected(
        &mut self,
        mut nargs: usize,
        mut dest: coroutine::Parked,
    ) -> Option<(usize, coroutine::Parked)> {
        let first = dest.slot + 1;
        let mut at = first;
        while usize::from(dest.around) < MAX_NATIVE_DEPTH {
            let Value::Function(r) = self.stack[at] else {
                break;
            };
            let Function::Native(native) = self.heap.function(r) else {
                break;
            };
            match native.special {
                Some(Special::Pcall) if nargs > 0 => {
                    at += 1;
                    nargs -= 1;
                    dest.catch = coroutine::Catch::Pcall;
                }
                Some(Special::Xpcall)
                    if nargs > 1 && matches!(self.stack[at + 2], Value::Function(_)) =>
                {
                    // the handler goes where `xpcall` keeps it, and what it
                    // calls takes its place
                    self.stack[dest.slot] = self.stack[at + 2];
                    self.stack[at + 2] = self.stack[at + 1];
                    at += 2;
                    nargs -= 2;
                    dest.catch = coroutine::Catch::Xpcall;
                }
                _ => break,
            }
            dest.around += 1;
            // a callable table might be there, its `__call` could be a `pcall`
            nargs = self.resolve_call(at, nargs).unwrap_or(nargs);
        }
        if at == first {
            return None;
        }
        self.stack.copy_within(at..at + 1 + nargs, first);
        Some((nargs, dest))
    }

    /// `xpcall`'s handler on error value `value`, nested. Gives back what
    /// `xpcall` returns: `false` and the handler's first result, or `false` and
    /// the handler's own error if it failed too.
    fn run_handler(&mut self, f: &mut Frame, handler: Value, value: Value) -> Result<Rets, Thrown> {
        self.park(f);
        let result = self.call_top_thrown(handler, &[value]);
        self.unpark(f);
        let mut out = smallvec![Value::Bool(false)];
        match result {
            Ok(values) => out.push(values.first().copied().unwrap_or(Value::Nil)),
            Err(t) if t.catchable() => out.push(t.value()),
            Err(t) => return Err(t),
        }
        Ok(out)
    }

    /// `INTERP`: `c` values from `from` turned into one string at `dest`. Out of
    /// the dispatch loop, it's big and nowhere near as common as `CONCAT`.
    #[inline(never)]
    fn interp(
        &mut self,
        f: &mut Frame,
        at: usize,
        dest: usize,
        from: usize,
        c: usize,
    ) -> Result<(), Thrown> {
        let size: usize = (0..c)
            .map(|i| match self.stack[from + i] {
                Value::String(s) => self.heap.bytes(s).len(),
                _ => 24,
            })
            .sum();
        if self.heap.would_exceed(size) {
            return Err(self.out_of_memory(f, at));
        }
        let mut out = take_scratch(&mut self.scratch);
        for i in 0..c {
            match self.stack[from + i] {
                Value::String(s) => match self.heap.text_bytes(s) {
                    Some(t) => out.extend_from_slice(t),
                    // a later piece can still have `__tostring`
                    None => {
                        self.scratch = out;
                        let v = self.interp_meta(f, at, from, c)?;
                        self.stack[dest] = v;
                        return Ok(());
                    }
                },
                Value::Number(x) => push_number(&mut out, x),
                // might have `__tostring`
                v @ (Value::Table(_) | Value::UserData(_)) if self.metatable_of(v).is_some() => {
                    self.scratch = out;
                    let v = self.interp_meta(f, at, from, c)?;
                    self.stack[dest] = v;
                    return Ok(());
                }
                other => out.extend_from_slice(self.display(other).as_bytes()),
            }
        }
        self.spend_bytes(out.len());
        self.stack[dest] = Value::String(self.heap.intern_utf8(&out));
        self.scratch = out;
        Ok(())
    }

    /// `..` when there's not enough memory, a piece isn't UTF-8 or it needs a
    /// metamethod.
    #[cold]
    #[inline(never)]
    fn concat_slow(
        &mut self,
        f: &mut Frame,
        at: usize,
        (l, r): (Value, Value),
        dest: usize,
    ) -> Result<(), Thrown> {
        if let (Value::String(x), Value::String(y)) = (l, r) {
            let size = self.heap.bytes(x).len() + self.heap.bytes(y).len();
            if self.heap.would_exceed(size) {
                return Err(self.out_of_memory(f, at));
            }
        }
        let plain = |v| matches!(v, Value::String(_) | Value::Number(_));
        if plain(l) && plain(r) {
            self.stack[dest] = self.concat_bytes(&[l, r]);
            return Ok(());
        }
        self.concat_meta(f, at, (l, r), dest)
    }

    /// `GETIMPORT` at `at` without a usable cached value: the global, then its
    /// field the way `GETFIELD` gets it, into `dest`. A non-nil field of a
    /// frozen table with no metatable gets cached for next time.
    #[inline(never)]
    fn import(&mut self, f: &mut Frame, at: usize, dest: usize) -> Result<(), Thrown> {
        let code = &f.cl.proto.code;
        let (ins, data) = (code[at], code[at + 1]);
        f.set_pc(at + 2);
        let k = &f.cl.constants;
        let (Value::String(name), Value::String(field)) =
            (k[ins.bx() as usize], k[data.sax() as usize])
        else {
            return Err(self.throw(f, at, "import names are not strings".into()));
        };
        let env = f.cl.env;
        let global = match env {
            Some(env) => Self::env_get(&self.heap, &self.globals, env, name),
            None => self.globals.get(&name).copied().unwrap_or(Value::Nil),
        };
        if let Value::Table(t) = global {
            let table = self.heap.table(t);
            let value = table.get_str(field);
            if value != Value::Nil {
                if env.is_none() && table.is_frozen() && table.meta().is_none() {
                    let id = match self.import_ids.get(&(name, field)) {
                        Some(&id) => id,
                        None => {
                            let id = u32::try_from(self.imports.len()).unwrap_or(u32::MAX - 1);
                            self.imports.push(Import {
                                global: name,
                                field,
                                value,
                                epoch: self.globals_epoch,
                            });
                            self.import_ids.insert((name, field), id);
                            id
                        }
                    };
                    if let Some(import) = self.imports.get_mut(id as usize) {
                        *import = Import {
                            global: name,
                            field,
                            value,
                            epoch: self.globals_epoch,
                        };
                        let len = f.cl.proto.code.len();
                        f.cl.proto.cache.slot(at, len).set(id + 1);
                    }
                }
                self.stack[dest] = value;
                return Ok(());
            }
        }
        self.index_meta(f, at, global, Value::String(field), dest, false)
    }

    /// Runs `f` until it returns from the frame `run` started with. There are
    /// two copies of this, `HOOKED` is the one that asks the debug hook about
    /// every instruction. `Ok(None)` means a hook got set or cleared, so it's
    /// the other one's turn.
    fn dispatch<const HOOKED: bool>(
        &mut self,
        f: &mut Frame,
        top: &mut usize,
    ) -> Result<Option<Rets>, Thrown> {
        macro_rules! fail {
            ($pc:expr, $($msg:tt)*) => {{
                let msg = format!($($msg)*);
                return Err(self.throw(f, $pc, msg));
            }};
        }
        // the compiler only jumps backwards with JMP, FORLOOP and TFORLOOP, but
        // any backward jump could loop, so every one gets charged
        macro_rules! back_edge {
            ($pc:expr, $by:expr) => {
                if $by < 0 {
                    charge!($pc, $by.unsigned_abs());
                }
            };
        }

        // the outer loop runs once per frame switch (call, return, or any slow
        // path that hands the whole frame to a helper). the inner loop keeps
        // the frame's code, constants, base and pc in locals so the common
        // instructions never touch `f` at all, and `f.pc()` only gets written
        // back before something that reads it
        'frame: loop {
            // debug hooks, the details are in `debug.rs`
            if self.hooks.hook.is_some() != HOOKED {
                return Ok(None);
            }
            if HOOKED && self.hook_mask().call && f.pc() == 0 && !f.call_reported {
                f.call_reported = true;
                f.plain = false;
                self.call_event(f)?;
                continue 'frame;
            }
            let base = f.base();
            let code: &[Instr] = &f.cl.proto.code;
            let cache = f.cl.proto.cache.slots(code.len());
            let k: &[Value] = &f.cl.constants;
            let mut pc = f.pc();
            // the frame's registers, taken again after anything below that
            // could move or write the stack (see `regs.rs`)
            #[cfg(feature = "unsafe-dispatch")]
            let mut win = regs::Regs::new(&mut self.stack, base);
            #[cfg(not(feature = "unsafe-dispatch"))]
            let mut win = regs::window(&mut self.stack, base);
            // takes `win` again, after anything that might have moved or
            // written the stack
            macro_rules! refresh {
                () => {
                    #[cfg(feature = "unsafe-dispatch")]
                    {
                        win = regs::Regs::new(&mut self.stack, base);
                    }
                    #[cfg(not(feature = "unsafe-dispatch"))]
                    {
                        win = regs::window(&mut self.stack, base);
                    }
                };
            }

            loop {
                let at = pc;
                // charges `n` instructions to the budget (see
                // `set_instruction_limit`). when the slice runs out it gets
                // refilled (or the script stopped) and the instruction runs
                // again from the start, which is why every instruction charges
                // before it changes anything
                macro_rules! charge {
                    ($pc:expr, $n:expr) => {{
                        let n = $n as u64;
                        if self.budget < n {
                            self.refill_budget(f, $pc, n, Some(at))?;
                            refresh!();
                            pc = at;
                            continue;
                        }
                        self.budget -= n;
                    }};
                }
                if HOOKED {
                    if let Some(event) = self.hook_due(&f.cl.proto, at) {
                        self.hook_event(f, at, event)?;
                        continue 'frame;
                    }
                    refresh!();
                }
                #[cfg(not(feature = "unsafe-dispatch"))]
                let (ins, op) = {
                    let Some(&ins) = code.get(at) else {
                        fail!(at.saturating_sub(1), "fell off the end of the bytecode");
                    };
                    let Some(op) = ins.op() else {
                        fail!(at, "invalid opcode {:#04x}", ins.0 & 0xff);
                    };
                    (ins, op)
                };
                #[cfg(feature = "unsafe-dispatch")]
                let (ins, op) = {
                    debug_assert!(at < code.len(), "fell off the end of verified bytecode");
                    #[allow(unsafe_code)]
                    // SAFETY: every closure's code passed the verifier (`load`
                    // checks the chunk, nested protos come with it, and only
                    // this crate can make a `LuaClosure`). it ends with RETURN
                    // or JMP and every jump and skip lands inside it, so `pc`
                    // is always in range, and every word decodes to an opcode
                    unsafe {
                        let ins = *code.get_unchecked(at);
                        (ins, ins.op().unwrap_unchecked())
                    }
                };
                pc += 1;
                // operands index a fixed-size window over the frame's
                // registers. a `u8` (plus a small offset) always fits, so the
                // compiler drops the bounds checks
                // one copy of each, masked out of the word. through `u8`s (or an
                // `i16`) the compiler keeps the unmasked ones around too, and
                // that's two registers gone in every instruction
                let (a, b, c) = (
                    ((ins.0 >> 8) & 0xff) as usize,
                    ((ins.0 >> 16) & 0xff) as usize,
                    (ins.0 >> 24) as usize,
                );
                #[cfg(all(feature = "unsafe-dispatch", debug_assertions))]
                win.check(&self.stack, base);
                // the registers, for one use at a time. every spot below that
                // writes the stack another way, or calls something that might,
                // takes `win` again before the next use. without
                // `unsafe-dispatch` the borrow checker makes sure of it
                #[cfg(feature = "unsafe-dispatch")]
                macro_rules! regs {
                    () => {
                        ({
                            #[allow(unsafe_code)]
                            // SAFETY: `win` was taken after the last write to
                            // the stack that didn't go through it (see
                            // `regs.rs`), and the reference ends with the
                            // expression it's in
                            let w = unsafe { win.window() };
                            w
                        })
                    };
                }
                #[cfg(not(feature = "unsafe-dispatch"))]
                macro_rules! regs {
                    () => {
                        win
                    };
                }
                // `l < r` / `l <= r`, numbers inline, strings and errors out of
                // line
                macro_rules! spend {
                    ($n:expr) => {
                        take_budget(&mut self.budget, &mut self.reserve, $n)
                    };
                }
                macro_rules! less {
                    ($pc:expr, $op:ident, $l:expr, $r:expr, $cmp:tt) => {{
                        if let Value::Number(x) = $l
                            && let Value::Number(y) = $r
                        {
                            x $cmp y
                        } else {
                            let (l, r) = ($l, $r);
                            match (l, r) {
                                (Value::String(x), Value::String(y)) => {
                                    // as far as the shorter one goes, and that's
                                    // quicker than copying
                                    let n = self.heap.bytes(x).len().min(self.heap.bytes(y).len());
                                    if n >= 4 * BYTES_PER_INSTRUCTION {
                                        spend!((n / (4 * BYTES_PER_INSTRUCTION)) as u64);
                                    }
                                    match compare(Op::$op, l, r, &self.heap) {
                                        Ok(b) => b,
                                        Err(m) => fail!($pc, "{m}"),
                                    }
                                }
                                // `__lt` / `__le`, or the error
                                _ => {
                                    f.set_pc(pc);
                                    self.compare_meta(f, $pc, Op::$op, (l, r), a != 0)?;
                                    continue 'frame;
                                }
                            }
                        }
                    }};
                }
                // a comparison is always followed by the `JMP` it guards, skip
                // it or take it here without dispatching it
                macro_rules! cond {
                    ($pc:expr, $result:expr) => {{
                        if $result != (a != 0) {
                            pc += 1;
                        } else if let Some(j) = code.get(pc).filter(|j| j.op() == Some(Op::Jmp)) {
                            let by = j.sax();
                            if by < 0 {
                                charge!(pc, by.unsigned_abs());
                            }
                            pc = offset(pc + 1, by);
                        }
                    }};
                }
                // leaves the fast loop: saves `pc` so helpers that park the
                // frame (or tracebacks through it) see where it was
                macro_rules! sync {
                    () => {
                        f.set_pc(pc)
                    };
                }
                // a safe point for the collector, every live value is in a
                // register, a frame, or a root. only instructions that can
                // allocate check it
                macro_rules! gc {
                    () => {
                        if self.heap.should_collect() {
                            self.safe_point(Some(f));
                            if self.heap.over_limit() {
                                return Err(self.out_of_memory(f, at));
                            }
                            refresh!();
                        }
                    };
                }
                // arithmetic on two numbers inline, anything else (metamethods,
                // errors) out of line. the operands only get copied whole for
                // that, matching on a copy moves their padding around too
                macro_rules! arith {
                    ($op:ident, $l:expr, $r:expr) => {{
                        if let Value::Number(x) = $l
                            && let Value::Number(y) = $r
                        {
                            regs!()[a] = Value::Number(arith(ArithOp::$op, x, y));
                        } else {
                            let operands = ($l, $r);
                            sync!();
                            self.arith_meta(f, at, ArithOp::$op, operands, base + a)?;
                            continue 'frame;
                        }
                    }};
                }
                // a table read that missed on a table with a metatable has to
                // go through `__index`
                macro_rules! index_slow {
                    ($obj:expr, $key:expr, $missed:expr) => {{
                        sync!();
                        self.index_meta(f, at, $obj, $key, base + a, $missed)?;
                        gc!();
                        continue 'frame;
                    }};
                }

                match op {
                    Op::LoadNil => regs!()[a] = Value::Nil,
                    Op::LoadB => {
                        regs!()[a] = Value::Bool(b != 0);
                        if c != 0 {
                            pc += 1;
                        }
                    }
                    Op::LoadN => regs!()[a] = Value::Number(ins.by() as f64),
                    Op::LoadK => regs!()[a] = k[ins.bx() as usize],
                    Op::Move => regs!()[a] = regs!()[b],
                    Op::GetGlobal => {
                        let Value::String(name) = k[ins.bx() as usize] else {
                            fail!(at, "global name is not a string");
                        };
                        if let Some(env) = f.cl.env {
                            regs!()[a] = Self::env_get(&self.heap, &self.globals, env, name);
                            continue;
                        }
                        let hint = &cache[at];
                        regs!()[a] = match self.globals.get_index(hint.get() as usize) {
                            Some((&key, &v)) if key == name => v,
                            _ => match self.globals.get_full(&name) {
                                Some((i, _, &v)) => {
                                    hint.set(u32::try_from(i).unwrap_or(u32::MAX));
                                    v
                                }
                                None => Value::Nil,
                            },
                        };
                    }
                    Op::SetGlobal => {
                        let Value::String(name) = k[ins.bx() as usize] else {
                            fail!(at, "global name is not a string");
                        };
                        if let Some(env) = f.cl.env {
                            let v = regs!()[a];
                            if let Err(e) =
                                self.heap.with_table(env, |t| t.set(Value::String(name), v))
                            {
                                fail!(at, "{}", e.message());
                            }
                            gc!();
                            continue;
                        }
                        let v = regs!()[a];
                        self.write_global(name, v);
                        refresh!();
                    }
                    Op::GetImport => {
                        // `pc` is on the DATA word already
                        let field = k[code[pc].sax() as usize];
                        let slot = cache[at].get();
                        match self.imports.get(slot.wrapping_sub(1) as usize) {
                            Some(import)
                                if import.epoch == self.globals_epoch
                                    && Value::String(import.field) == field
                                    && Value::String(import.global) == k[ins.bx() as usize]
                                    && f.cl.env.is_none() =>
                            {
                                regs!()[a] = import.value;
                                pc += 1;
                            }
                            _ => {
                                self.import(f, at, base + a)?;
                                continue 'frame;
                            }
                        }
                    }

                    Op::Add => arith!(Add, regs!()[b], regs!()[c]),
                    Op::Sub => arith!(Sub, regs!()[b], regs!()[c]),
                    Op::Mul => arith!(Mul, regs!()[b], regs!()[c]),
                    Op::Div => arith!(Div, regs!()[b], regs!()[c]),
                    Op::IDiv => arith!(IDiv, regs!()[b], regs!()[c]),
                    Op::Mod => arith!(Mod, regs!()[b], regs!()[c]),
                    Op::Pow => arith!(Pow, regs!()[b], regs!()[c]),
                    Op::AddK => arith!(Add, regs!()[b], k[c]),
                    Op::SubK => arith!(Sub, regs!()[b], k[c]),
                    Op::MulK => arith!(Mul, regs!()[b], k[c]),
                    Op::DivK => arith!(Div, regs!()[b], k[c]),
                    Op::IDivK => arith!(IDiv, regs!()[b], k[c]),
                    Op::ModK => arith!(Mod, regs!()[b], k[c]),
                    Op::PowK => arith!(Pow, regs!()[b], k[c]),
                    Op::Unm => match regs!()[b] {
                        Value::Number(n) => regs!()[a] = Value::Number(-n),
                        other => {
                            sync!();
                            self.unm_meta(f, at, other, base + a)?;
                            continue 'frame;
                        }
                    },
                    Op::Not => regs!()[a] = Value::Bool(!regs!()[b].is_truthy()),
                    Op::Len => match regs!()[b] {
                        Value::String(s) => {
                            regs!()[a] = Value::Number(self.heap.bytes(s).len() as f64)
                        }
                        Value::Table(t) if self.heap.table(t).meta().is_none() => {
                            regs!()[a] = Value::Number(self.heap.table(t).len() as f64)
                        }
                        other => {
                            sync!();
                            self.len_meta(f, at, other, base + a)?;
                            continue 'frame;
                        }
                    },
                    Op::Concat => {
                        let (l, r) = (regs!()[b], regs!()[c]);
                        let Some(out) = concat_text(&mut self.heap, &mut self.scratch, l, r) else {
                            sync!();
                            self.concat_slow(f, at, (l, r), base + a)?;
                            continue 'frame;
                        };
                        let len = self.scratch.len();
                        if len >= BYTES_PER_INSTRUCTION {
                            spend!((len / BYTES_PER_INSTRUCTION) as u64);
                        }
                        regs!()[a] = Value::String(out);
                        gc!();
                    }

                    Op::Eq => {
                        let (l, r) = (regs!()[b], regs!()[c]);
                        let equal = l.raw_eq(r);
                        if !equal {
                            if self.may_have_eq(l, r) {
                                sync!();
                                self.eq_meta(f, at, (l, r), a != 0)?;
                                continue 'frame;
                            }
                            refresh!();
                        }
                        cond!(at, equal)
                    }
                    Op::Lt => cond!(at, less!(at, Lt, regs!()[b], regs!()[c], <)),
                    Op::Le => cond!(at, less!(at, Le, regs!()[b], regs!()[c], <=)),
                    Op::EqK => cond!(at, regs!()[b].raw_eq(k[c])),
                    Op::LtK => cond!(at, less!(at, Lt, regs!()[b], k[c], <)),
                    Op::LeK => cond!(at, less!(at, Le, regs!()[b], k[c], <=)),
                    // `R > K` is `K < R` (that's how its error reads)
                    Op::GtK => cond!(at, less!(at, Lt, k[c], regs!()[b], <)),
                    Op::GeK => cond!(at, less!(at, Le, k[c], regs!()[b], <=)),
                    Op::Jmp => {
                        let by = ins.sax();
                        if by < 0 {
                            // a loop's back-edge, charge the body it repeats
                            charge!(at, by.unsigned_abs());
                        }
                        pc = offset(pc, by);
                    }
                    Op::JmpIf => {
                        if regs!()[a].is_truthy() {
                            back_edge!(at, ins.by());
                            pc = offset(pc, ins.by());
                        }
                    }
                    Op::JmpIfNot => {
                        if !regs!()[a].is_truthy() {
                            back_edge!(at, ins.by());
                            pc = offset(pc, ins.by());
                        }
                    }

                    Op::ForPrep => {
                        let (Value::Number(start), Value::Number(limit), Value::Number(step)) =
                            (regs!()[a], regs!()[a + 1], regs!()[a + 2])
                        else {
                            // strings become numbers in place, then it runs
                            // again
                            self.for_text(f, at, base + a)?;
                            pc = at;
                            sync!();
                            continue 'frame;
                        };
                        if if step > 0.0 {
                            start <= limit
                        } else {
                            start >= limit
                        } {
                            // Luau goes round forever here
                            if step == 0.0 {
                                fail!(at, "'for' step is zero");
                            }
                            regs!()[a + 3] = regs!()[a];
                        } else {
                            back_edge!(at, ins.by());
                            pc = offset(pc, ins.by());
                        }
                    }
                    Op::ForLoop => {
                        let (Value::Number(idx), Value::Number(limit), Value::Number(step)) =
                            (regs!()[a], regs!()[a + 1], regs!()[a + 2])
                        else {
                            // FORPREP checked these, only bytecode that wasn't
                            // compiled from source gets here
                            fail!(at, "'for' loop state is not numeric");
                        };
                        let next = idx + step;
                        if if step > 0.0 {
                            next <= limit
                        } else {
                            next >= limit
                        } {
                            charge!(at, ins.by().unsigned_abs());
                            regs!()[a] = Value::Number(next);
                            regs!()[a + 3] = Value::Number(next);
                            pc = offset(pc, ins.by());
                        }
                    }

                    Op::GetUpval => {
                        regs!()[a] = match f.cl.upvalues[b].get() {
                            Upvalue::Open { index, thread } if thread == self.current => {
                                let v = self.stack[index as usize];
                                refresh!();
                                v
                            }
                            Upvalue::Open { index, thread } => {
                                self.heap.thread(thread).state.stack[index as usize]
                            }
                            Upvalue::Closed(v) => v,
                        };
                    }
                    Op::SetUpval => {
                        let u = &f.cl.upvalues[b];
                        let v = regs!()[a];
                        match u.get() {
                            Upvalue::Open { index, thread } if thread == self.current => {
                                self.stack[index as usize] = v
                            }
                            Upvalue::Open { index, thread } => {
                                self.heap.thread_mut(thread).state.stack[index as usize] = v
                            }
                            Upvalue::Closed(_) => {
                                if self.heap.marking() {
                                    self.heap.mark_now(v);
                                }
                                u.set(Upvalue::Closed(v))
                            }
                        }
                        refresh!();
                    }
                    Op::Close => {
                        self.close_upvalues(base + a);
                        refresh!();
                    }
                    Op::Closure => {
                        let closure = self.new_closure(&f.cl, ins.bx() as usize, base);
                        refresh!();
                        regs!()[a] = Value::Function(closure);
                        gc!();
                    }
                    Op::Vararg => {
                        let n = if b == 0 { f.varargs.len() } else { b - 1 };
                        let a = base + a;
                        if !self.ensure_stack(a + n) {
                            fail!(at, "stack overflow");
                        }
                        // one at a time. a slice copy here (or in a function of its
                        // own) made the compiler spill `a` in every instruction
                        for i in 0..n {
                            self.stack[a + i] = f.varargs.get(i).copied().unwrap_or(Value::Nil);
                        }
                        refresh!();
                        if n >= 16 {
                            spend!(n as u64 / 16);
                        }
                        if b == 0 {
                            *top = a + n;
                        }
                    }

                    Op::NewTable => {
                        let t = self.heap.new_table(b, c);
                        regs!()[a] = Value::Table(t);
                        gc!();
                    }
                    Op::DupTable => {
                        let t = &f.cl.proto.templates[ins.bx() as usize];
                        let keys = t.keys.iter().map(|&i| match k[i as usize] {
                            Value::String(s) => s,
                            _ => unreachable!("the verifier checks template keys are strings"),
                        });
                        let t =
                            self.heap
                                .new_from_template(t.array as usize, t.hash as usize, keys);
                        regs!()[a] = Value::Table(t);
                        gc!();
                    }
                    Op::GetTable => {
                        if let Value::Table(t) = regs!()[b]
                            && let Value::Number(n) = regs!()[c]
                            && let Some(v) = self.heap.table(t).element(n)
                        {
                            regs!()[a] = *v;
                            continue;
                        }
                        let (obj, key) = (regs!()[b], regs!()[c]);
                        match obj {
                            Value::Table(t) => {
                                let table = self.heap.table(t);
                                let v = table.get(key);
                                if v.is_nil() && table.meta().is_some() {
                                    index_slow!(obj, key, true);
                                }
                                regs!()[a] = v;
                            }
                            _ => index_slow!(obj, key, false),
                        }
                    }
                    Op::GetField => {
                        if let Value::Table(t) = regs!()[b]
                            && let Value::String(s) = k[c]
                            && let Some(v) = self.heap.table(t).cached(s, cache[at].get())
                        {
                            regs!()[a] = *v;
                            continue;
                        }
                        let (obj, key) = (regs!()[b], k[c]);
                        match (obj, key) {
                            (Value::Table(t), Value::String(s)) => {
                                let hint = &cache[at];
                                let table = self.heap.table(t);
                                let mut v = table.get_str_hinted(s, hint);
                                if v.is_nil()
                                    && let Some(m) = table.meta()
                                {
                                    match meta::class_lookup(&self.heap, &self.events, m, s, hint) {
                                        Some(found) => v = found,
                                        None => index_slow!(obj, key, true),
                                    }
                                }
                                regs!()[a] = v;
                            }
                            _ => index_slow!(obj, key, false),
                        }
                    }
                    Op::SetTable => {
                        if let Value::Table(t) = regs!()[a]
                            && let Value::Number(n) = regs!()[b]
                            && self.heap.table_mut(t).set_element(n, &regs!()[c])
                        {
                            continue;
                        }
                        let (obj, key, v) = (regs!()[a], regs!()[b], regs!()[c]);
                        match obj {
                            Value::Table(t) if self.heap.table(t).meta().is_none() => {
                                if let Err(e) = self.heap.set_growing(t, key, v) {
                                    fail!(at, "{}", e.message());
                                }
                                gc!();
                            }
                            _ => {
                                sync!();
                                self.set(f, at, obj, key, v)?;
                                gc!();
                                continue 'frame;
                            }
                        }
                    }
                    Op::SetField => {
                        if let Value::Table(t) = regs!()[a]
                            && let Value::String(s) = k[b]
                            && !regs!()[c].is_nil()
                            && self
                                .heap
                                .table_mut(t)
                                .set_cached(s, cache[at].get(), &regs!()[c])
                        {
                            continue;
                        }
                        let (obj, key) = (regs!()[a], k[b]);
                        let v = regs!()[c];
                        match (obj, key) {
                            (Value::Table(t), Value::String(s)) => {
                                let hint = &cache[at];
                                if !self.heap.table_mut(t).set_existing_str(s, v, hint) {
                                    if self.heap.table(t).meta().is_some() {
                                        sync!();
                                        self.set(f, at, obj, key, v)?;
                                        gc!();
                                        continue 'frame;
                                    }
                                    if let Err(e) = self.heap.with_table(t, |tbl| tbl.set(key, v)) {
                                        fail!(at, "{}", e.message());
                                    }
                                    gc!();
                                }
                            }
                            _ => {
                                sync!();
                                self.set(f, at, obj, key, v)?;
                                gc!();
                                continue 'frame;
                            }
                        }
                    }
                    Op::SelfOp => {
                        let (obj, key) = (regs!()[b], k[c]);
                        if let (Value::Table(t), Value::String(s)) = (obj, key)
                            && let Some(&v) = self.heap.table(t).cached(s, cache[at].get())
                        {
                            regs!()[a] = v;
                            regs!()[a + 1] = obj;
                            continue;
                        }
                        match (obj, key) {
                            (Value::Table(t), Value::String(s)) => {
                                let hint = &cache[at];
                                let table = self.heap.table(t);
                                let mut method = table.get_str_hinted(s, hint);
                                let class_method = match (method, table.meta()) {
                                    (Value::Nil, Some(m)) => {
                                        meta::class_lookup(&self.heap, &self.events, m, s, hint)
                                    }
                                    _ => Some(method),
                                };
                                if let Some(found) = class_method {
                                    method = found;
                                } else {
                                    sync!();
                                    self.stack[base + a + 1] = obj;
                                    self.index_meta(f, at, obj, key, base + a, true)?;
                                    gc!();
                                    continue 'frame;
                                }
                                regs!()[a] = method;
                                regs!()[a + 1] = obj;
                            }
                            // a match instead of an `if let` guard, those need a newer Rust than the MSRV
                            (Value::UserData(u), Value::String(s)) => {
                                match ud_method(&self.heap, &self.ud_types, u, s, &cache[at]) {
                                    Some(m) => {
                                        regs!()[a] = m;
                                        regs!()[a + 1] = obj;
                                    }
                                    None => {
                                        sync!();
                                        self.stack[base + a + 1] = obj;
                                        self.index_meta(f, at, obj, key, base + a, false)?;
                                        gc!();
                                        continue 'frame;
                                    }
                                }
                            }
                            _ => {
                                sync!();
                                self.stack[base + a + 1] = obj;
                                self.index_meta(f, at, obj, key, base + a, false)?;
                                gc!();
                                continue 'frame;
                            }
                        }
                    }
                    Op::SetList => {
                        let start = match code.get(pc) {
                            Some(data) if data.op() == Some(Op::Data) => data.sax() as usize,
                            _ => fail!(at, "SETLIST without its DATA word"),
                        };
                        pc += 1;
                        let count = if b == 0 { *top - (base + a + 1) } else { b };
                        let Value::Table(t) = regs!()[a] else {
                            fail!(at, "SETLIST target is not a table")
                        };
                        let values = &self.stack[base + a + 1..base + a + 1 + count];
                        // a table that's still being made isn't frozen
                        let _ = self
                            .heap
                            .with_table(t, |tbl| tbl.set_run(start as i64 + 1, values, c != 0));
                        refresh!();
                        gc!();
                    }
                    Op::Data => fail!(at, "executed a DATA word"),
                    Op::TForCall => {
                        let nvars = c;
                        // the table it's going through, if it's a plain one or
                        // comes from `pairs` or `ipairs`. those cost what the
                        // call would
                        let (walk, cost) = match regs!()[a] {
                            Value::Table(t) if self.heap.table(t).meta().is_none() => (Some(t), 0),
                            Value::Function(it) if !HOOKED => {
                                let is_next = self.next_fn == Some(it);
                                match regs!()[a + 1] {
                                    Value::Table(t)
                                        if is_next
                                            || (self.ipairs_fn == Some(it)
                                                && matches!(regs!()[a + 2], Value::Number(_))) =>
                                    {
                                        (Some(t), 1)
                                    }
                                    _ => (None, 0),
                                }
                            }
                            _ => (None, 0),
                        };
                        if let Some(t) = walk
                            && nvars <= 2
                        {
                            let table = self.heap.table(t);
                            if let Some((i, &v)) = table.element_after(&regs!()[a + 2]) {
                                charge!(at, cost);
                                regs!()[a + 3] = Value::Number(i);
                                if nvars == 2 {
                                    regs!()[a + 4] = v;
                                }
                                continue;
                            }
                            if let Some((key, &v)) = table.entry_after(&regs!()[a + 2], &cache[at])
                            {
                                charge!(at, cost);
                                regs!()[a + 3] = key;
                                if nvars == 2 {
                                    regs!()[a + 4] = v;
                                }
                                continue;
                            }
                            if table.is_cleared() {
                                charge!(at, cost);
                                regs!()[a + 3] = Value::Nil;
                                continue;
                            }
                        }
                        match regs!()[a] {
                            // `__iter` gives the iterator triple once on the
                            // first step, then the loop calls it
                            v @ (Value::Table(_) | Value::UserData(_))
                                if has_event(
                                    &self.heap,
                                    &self.ud_types,
                                    &self.events,
                                    v,
                                    meta::Event::Iter,
                                ) =>
                            {
                                sync!();
                                self.iter_meta(f, at, base + a)?;
                                let a = base + a;
                                self.stack.copy_within(a..a + 3, a + 3);
                                // `__iter` already ran, no going back
                                if self.budget < 1 {
                                    self.refill_budget(f, at, 1, None)?;
                                }
                                self.budget -= 1;
                                self.call(f, at, a + 3, 2, Some(nvars), top, false)?;
                                gc!();
                                continue 'frame;
                            }
                            // luau's generalized iteration, `for k, v in t`
                            v @ Value::Table(t)
                                if !has_event(
                                    &self.heap,
                                    &self.ud_types,
                                    &self.events,
                                    v,
                                    meta::Event::Call,
                                ) =>
                            {
                                match self.heap.table(t).step(regs!()[a + 2], &cache[at]) {
                                    Ok((entry, skipped)) => {
                                        if skipped >= table::SKIPS_PER_INSTRUCTION {
                                            spend!((skipped / table::SKIPS_PER_INSTRUCTION) as u64);
                                        }
                                        let (key, v) = entry.unwrap_or((Value::Nil, Value::Nil));
                                        regs!()[a + 3] = key;
                                        for i in 1..nvars {
                                            regs!()[a + 3 + i] =
                                                if i == 1 { v } else { Value::Nil };
                                        }
                                    }
                                    Err(table::InvalidKey) if self.heap.table(t).is_cleared() => {
                                        regs!()[a + 3] = Value::Nil;
                                    }
                                    Err(table::InvalidKey) => fail!(at, "invalid key to 'next'"),
                                }
                            }
                            // a callable one is the iterator itself
                            v @ (Value::Function(_) | Value::Table(_) | Value::UserData(_))
                                if !matches!(v, Value::UserData(_))
                                    || has_event(
                                        &self.heap,
                                        &self.ud_types,
                                        &self.events,
                                        v,
                                        meta::Event::Call,
                                    ) =>
                            {
                                regs!()[a + 3] = regs!()[a];
                                regs!()[a + 4] = regs!()[a + 1];
                                regs!()[a + 5] = regs!()[a + 2];
                                charge!(at, 1);
                                sync!();
                                self.call(f, at, base + a + 3, 2, Some(nvars), top, false)?;
                                gc!();
                                continue 'frame;
                            }
                            other => {
                                fail!(at, "attempt to iterate over a {} value", other.type_name())
                            }
                        }
                    }
                    Op::TForLoop => {
                        if !regs!()[a + 3].is_nil() {
                            charge!(at, ins.by().unsigned_abs());
                            regs!()[a + 2] = regs!()[a + 3];
                            pc = offset(pc, ins.by());
                        }
                    }

                    Op::Interp => {
                        sync!();
                        self.interp(f, at, base + a, base + b, c)?;
                        gc!();
                        continue 'frame;
                    }
                    Op::TailCall => {
                        let a = base + a;
                        let nargs = if b == 0 { *top - a - 1 } else { b - 1 };
                        charge!(at, 1);
                        sync!();
                        self.tail_call(f, at, a, nargs, top)?;
                        gc!();
                        continue 'frame;
                    }
                    Op::Call => {
                        if b != 0
                            && let Value::Function(callee) = regs!()[a]
                            && let Function::Lua(cl) = self.heap.function(callee)
                            && !cl.proto.is_vararg
                            && let Some(spare) = self.frames.next()
                        {
                            // recursion mostly gets the same one back
                            if !Rc::ptr_eq(&spare.cl, cl) {
                                frames::set_closure(spare, cl);
                            }
                            charge!(at, 1);
                            sync!();
                            // 0 (all of them) wraps around to `ALL_RESULTS`
                            let want = u32::from(ins.c()).wrapping_sub(1);
                            if !self.push_plain(f, callee, base + a, b - 1, want) {
                                return Err(self.throw(f, at, "stack overflow".into()));
                            }
                            continue 'frame;
                        }
                        let a = base + a;
                        let nargs = if b == 0 { *top - a - 1 } else { b - 1 };
                        let want = if c == 0 { None } else { Some(c - 1) };
                        charge!(at, 1);
                        sync!();
                        self.call(f, at, a, nargs, want, top, false)?;
                        gc!();
                        continue 'frame;
                    }

                    Op::Return => {
                        // one result to a caller that wants one
                        if b == 1 && c == 0 && f.plain {
                            debug_assert!(self.frames.len() > self.boundary);
                            let v = regs!()[a];
                            self.close_upvalues(base);
                            self.stack[f.ret_to()] = v;
                            self.frames.leave_plain(f);
                            continue 'frame;
                        }
                        let a = base + a;
                        let end = if c != 0 { *top } else { a + b };
                        self.close_upvalues(base);
                        if self.frames.len() == self.boundary {
                            let n = end - a;
                            if n <= 3 && !f.protected {
                                // a callback's few results (a sort comparator's
                                // one), by hand into the inline buffer
                                let mut buf = [Value::Nil; 3];
                                for (i, slot) in buf.iter_mut().enumerate().take(n) {
                                    *slot = self.stack[a + i];
                                }
                                return Ok(Some(Rets::from_buf_and_len(buf, n)));
                            }
                            let mut values = Rets::with_capacity(n + 1);
                            if f.protected {
                                values.push(Value::Bool(true));
                            }
                            values.extend_from_slice(&self.stack[a..end]);
                            return Ok(Some(values));
                        }
                        // results move down to the callee's slot, which is
                        // below them, so a forward copy never overwrites one
                        // that hasn't been read
                        let ret_to = f.ret_to();
                        // no more than the caller wants, right after a
                        // metamethod's one are the caller's own registers
                        let end = match f.ret_want() {
                            Some(want) => end.min(a + want),
                            None => end,
                        };
                        let mut dest = ret_to;
                        let count = end - a + f.protected as usize;
                        if f.protected {
                            self.stack[dest] = Value::Bool(true);
                            dest += 1;
                        }
                        if end - a <= 3 {
                            // one to three results (almost every return), moved
                            // by hand instead of through `memmove`
                            for i in 0..end - a {
                                self.stack[dest + i] = self.stack[a + i];
                            }
                        } else {
                            self.stack.copy_within(a..end, dest);
                        }
                        match f.ret_want() {
                            Some(want) if want > count => {
                                self.ensure_stack(ret_to + want);
                                self.stack[ret_to + count..ret_to + want].fill(Value::Nil);
                            }
                            Some(_) => {}
                            None => *top = ret_to + count,
                        }
                        let after = f.after;
                        self.leave(f);
                        if after != After::Nothing {
                            self.after_return(f, after, ret_to, top)?;
                        }
                        continue 'frame;
                    }
                }
            }
        }
    }
}

#[inline]
#[expect(
    clippy::cast_possible_truncation,
    reason = "stack slots and pcs stay far under u32 (the stack and code are capped), opcodes are a byte"
)]
fn offset(pc: usize, by: i32) -> usize {
    (pc as i64 + by as i64) as usize
}

#[inline]
fn arith_values(op: ArithOp, l: Value, r: Value) -> Result<Value, String> {
    match (l, r) {
        (Value::Number(x), Value::Number(y)) => Ok(Value::Number(arith(op, x, y))),
        (Value::Vector(_), _) | (_, Value::Vector(_)) => vector_arith(op, l, r),
        (Value::Number(_), bad) | (bad, Value::Number(_)) => Err(format!(
            "attempt to perform arithmetic ({}) on {}",
            op.name(),
            bad.type_name()
        )),
        (l, r) => Err(format!(
            "attempt to perform arithmetic ({}) on {} and {}",
            op.name(),
            l.type_name(),
            r.type_name()
        )),
    }
}

/// Arithmetic with vectors, the way Luau defines it: componentwise between two
/// vectors (`+ - * / //`), and `* / //` with a number on either side. Done in
/// `f32`.
#[expect(
    clippy::cast_possible_truncation,
    reason = "stack slots and pcs stay far under u32 (the stack and code are capped), opcodes are a byte"
)]
fn vector_arith(op: ArithOp, l: Value, r: Value) -> Result<Value, String> {
    let apply = |x: f32, y: f32| -> f32 {
        match op {
            ArithOp::Add => x + y,
            ArithOp::Sub => x - y,
            ArithOp::Mul => x * y,
            ArithOp::Div => x / y,
            // divided as `f64`, an `f32` could round up to the next whole number
            ArithOp::IDiv => (f64::from(x) / f64::from(y)).floor() as f32,
            ArithOp::Mod | ArithOp::Pow => unreachable!("rejected below"),
        }
    };
    let scalable = matches!(op, ArithOp::Mul | ArithOp::Div | ArithOp::IDiv);
    let v = match (l, r) {
        _ if matches!(op, ArithOp::Mod | ArithOp::Pow) => None,
        (Value::Vector(a), Value::Vector(b)) => Some([0, 1, 2].map(|i| apply(a[i], b[i]))),
        (Value::Vector(a), Value::Number(n)) if scalable => Some(a.map(|c| apply(c, n as f32))),
        (Value::Number(n), Value::Vector(b)) if scalable => Some(b.map(|c| apply(n as f32, c))),
        _ => None,
    };
    v.map(Value::Vector).ok_or_else(|| {
        format!(
            "attempt to perform arithmetic ({}) on {} and {}",
            op.name(),
            l.type_name(),
            r.type_name()
        )
    })
}

/// A vector's component by name (`x`, `y`, `z`, or Roblox's `X`, `Y`, `Z`).
fn vector_component(v: [f32; 3], key: Value, heap: &Heap) -> Option<f64> {
    let Value::String(s) = key else { return None };
    let i = match heap.get(s) {
        "x" | "X" => 0,
        "y" | "Y" => 1,
        "z" | "Z" => 2,
        _ => return None,
    };
    Some(f64::from(v[i]))
}

impl Vm {
    /// `..` when a piece isn't UTF-8, the rare case, done in bytes. Pieces
    /// are strings and numbers (whatever else `display` shows).
    #[cold]
    fn concat_bytes(&mut self, parts: &[Value]) -> Value {
        let mut out = Vec::new();
        for &v in parts {
            match v {
                Value::String(s) => out.extend_from_slice(self.heap.bytes(s)),
                Value::Number(n) => {
                    let mut t = String::new();
                    write_number(&mut t, n);
                    out.extend_from_slice(t.as_bytes());
                }
                other => out.extend_from_slice(self.display(other).as_bytes()),
            }
        }
        self.spend_bytes(out.len());
        Value::String(self.heap.intern_bytes(&out))
    }
}

/// [`Vm::spend`] on the fields alone, for the dispatch loop (it has the
/// registers borrowed).
#[inline]
fn take_budget(budget: &mut u64, reserve: &mut u64, n: u64) {
    let rest = n.saturating_sub(*budget);
    *budget = budget.saturating_sub(n);
    *reserve = reserve.saturating_sub(rest);
}

/// Whether `v` has metamethod `e`, for the dispatch loop (it has the registers
/// borrowed).
#[inline]
fn has_event(
    heap: &Heap,
    ud_types: &[Class],
    events: &meta::Events,
    v: Value,
    e: meta::Event,
) -> bool {
    let meta = match v {
        Value::Table(t) => heap.table(t).meta(),
        Value::UserData(u) => ud_types[heap.userdata(u).type_id as usize].meta,
        _ => None,
    };
    meta.is_some_and(|m| heap.table(m).get_str(events.get(e)) != Value::Nil)
}

fn compare(op: Op, l: Value, r: Value, heap: &Heap) -> Result<bool, String> {
    let lt = op == Op::Lt;
    match (l, r) {
        (Value::Number(x), Value::Number(y)) => Ok(if lt { x < y } else { x <= y }),
        (Value::String(x), Value::String(y)) => {
            let (x, y) = (heap.bytes(x), heap.bytes(y));
            Ok(if lt { x < y } else { x <= y })
        }
        _ => Err(format!(
            "attempt to compare {} {} {}",
            l.type_name(),
            if lt { "<" } else { "<=" },
            r.type_name()
        )),
    }
}

#[cfg(test)]
mod tests;
