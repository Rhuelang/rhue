//! The object heap (strings, tables, functions and upvalue cells) and the
//! mark-and-sweep garbage collector.
//!
//! **Handles, not pointers.** Every object lives in a `Slab` and gets named by
//! `index + generation`. Freeing a slot bumps its generation, so a stale handle
//! fails a check instead of quietly aliasing whatever reused the slot. `Value`
//! stays `Copy`, and the workspace forbids `unsafe` (see `Cargo.toml`).
//!
//! **Interning.** Every string is interned, equal text means an equal handle,
//! so string equality and table-key hashing are O(1). The intern map is weak,
//! the collector drops entries for strings it frees.
//!
//! **Collection.** [`Heap::collect`] marks from the roots the VM hands it
//! (stack, frames, globals, open upvalues, host pins) with an explicit worklist
//! (no recursion, so deep structures can't blow the stack), then sweeps every
//! slab. The VM only collects at *safe points* (the top of its dispatch loop),
//! when every live value can be reached from a root.

use std::cell::Cell;
use std::fmt;
use std::hash::BuildHasher;
use std::rc::Rc;

use rhue_bytecode::Proto;

use crate::closures::SpareClosures;
use crate::hashpart::Spare;
use crate::table::{KeyError, Table, WEAK_KEYS, WEAK_VALUES};
use crate::{EnvName, FxHashMap};
use crate::{NativeCtx, NativeError, Value};

macro_rules! handle {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        pub struct $name {
            index: u32,
            generation: u32,
        }

        impl $name {
            /// A stable number for `tostring` (`table: 0x0000002a`).
            pub fn id(self) -> u32 {
                self.index
            }
        }
    };
}

handle!(
    /// A handle to an interned string.
    StrRef
);
handle!(
    /// A handle to a function (Lua closure or native).
    FnRef
);
handle!(
    /// A handle to a table.
    TableRef
);
/// An upvalue cell, shared by every closure that captures the variable
/// (reference-counted, so reading one is a single `Cell::get` with no heap
/// lookup). A closed cell holds a `Value` handle, which doesn't own anything,
/// so cells can't make reference cycles. The collector marks what closed cells
/// hold through the closures that reach them.
pub type UpvalRef = Rc<Cell<Upvalue>>;
handle!(
    /// A handle to a userdata object (a Rust value owned by the VM).
    UdRef
);
handle!(
    /// A handle to a thread (a coroutine, or the main thread).
    ThreadRef
);
handle!(
    /// A handle to a buffer, a fixed-size mutable array of bytes.
    BufRef
);

/// Where a coroutine is in its life (`coroutine.status`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoStatus {
    /// Made and not started yet, or stopped in `coroutine.yield`.
    Suspended,
    /// The thread running right now.
    Running,
    /// Waiting for a coroutine it resumed.
    Normal,
    /// Returned, errored, or got closed.
    Dead,
}

impl CoStatus {
    pub fn name(self) -> &'static str {
        match self {
            CoStatus::Suspended => "suspended",
            CoStatus::Running => "running",
            CoStatus::Normal => "normal",
            CoStatus::Dead => "dead",
        }
    }
}

/// A stop the host asked for that hasn't happened yet (see
/// [`Vm::kill_thread`](crate::Vm::kill_thread)).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Mark {
    #[default]
    None,
    /// Dies the next time it runs, wherever it is.
    Kill,
    /// Dies the next time it tries to pause.
    Cancel,
}

/// How a dead thread ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ThreadEnd {
    /// Returned.
    Finished,
    /// An error nothing caught.
    Failed,
    /// [`Vm::kill_thread`](crate::Vm::kill_thread), or `coroutine.close`.
    Killed,
    /// [`Vm::cancel_thread`](crate::Vm::cancel_thread).
    Cancelled,
}

/// A thread's execution state while it isn't the one running: its value stack,
/// call frames and open upvalues. The running thread's state lives in the VM
/// itself, and resuming and yielding swap these.
#[derive(Default)]
pub(crate) struct ThreadState {
    pub(crate) stack: Vec<Value>,
    pub(crate) stack_top: usize,
    pub(crate) frames: crate::frames::Frames,
    /// Continuations waiting on `call_then` frames, innermost last. Unlike
    /// the rest these stay here while the thread runs, so resuming doesn't
    /// move them (almost every thread has none).
    pub(crate) thens: Vec<crate::ThenWait>,
    pub(crate) open_upvalues: Vec<(usize, UpvalRef)>,
    pub(crate) boundary: usize,
    /// For a coroutine stopped in `yield`: where that call's results go. For
    /// one that got paused (or whose coroutine did): where it picks up again.
    pub(crate) pending: Option<crate::coroutine::Pending>,
}

/// A coroutine (or the main thread).
pub struct Thread {
    pub(crate) state: ThreadState,
    pub(crate) status: CoStatus,
    /// The VM's nesting depth while this thread runs at its base. `yield` only
    /// works there (not from inside a native's callback).
    pub(crate) base_depth: usize,
    /// Bytes counted for this thread's saved stack.
    pub(crate) bytes: usize,
    /// Last resumed by the host instead of a script (see
    /// [`Vm::resumed_by_host`](crate::Vm::resumed_by_host)).
    pub(crate) by_host: bool,
    /// Whatever the host hung on it (see
    /// [`Vm::set_thread_data`](crate::Vm::set_thread_data)).
    pub(crate) host: Option<Rc<dyn std::any::Any>>,
    /// Whose script made it, when its body is a native (a script function
    /// says that itself). The inner `None` is the engine's globals.
    pub(crate) maker: Option<Option<TableRef>>,
    /// The coroutine it's paused inside of, if it is.
    pub(crate) inside: Option<Box<crate::coroutine::Inside>>,
    /// What to call once it's done, in the order they got added (see
    /// `coroutine.finally`).
    pub(crate) finalizers: Option<TableRef>,
    /// A kill or cancel waiting to happen.
    pub(crate) mark: Mark,
    /// How it ended, once it's dead.
    pub(crate) end: Option<ThreadEnd>,
}

impl Thread {
    /// Updates the bytes counted for it (and in `total`, the heap's) after its
    /// state changed in place, what [`Heap::park_thread`] does for a new state.
    #[inline]
    pub(crate) fn account(&mut self, total: &mut usize) {
        let bytes = THREAD_BYTES + self.state.stack.capacity() * 16;
        if bytes != self.bytes {
            *total = (*total + bytes).saturating_sub(self.bytes);
            self.bytes = bytes;
        }
    }

    pub fn status(&self) -> CoStatus {
        self.status
    }

    /// How it ended, or `None` while it's alive.
    pub fn end(&self) -> Option<ThreadEnd> {
        self.end
    }
}

impl fmt::Debug for Thread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<thread {}>", self.status.name())
    }
}

/// A Rust value a script can hold. `data` is whatever the host stored (the
/// `rhue` crate stores an `Rc<RefCell<T>>` for derive types and an `Rc<H>` for
/// handle classes), and `type_id` is its class, which says how scripts index
/// it.
pub struct UserData {
    pub type_id: u32,
    pub data: Rc<dyn std::any::Any>,
    /// The (root class, host id) it's interned under, if it is.
    pub(crate) key: Option<(u32, u64)>,
}

impl fmt::Debug for UserData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<userdata type {}>", self.type_id)
    }
}

/// An upvalue is *open* while the variable it captures is still alive in a
/// stack register, and *closed* once that register's scope ends (then the value
/// lives in the cell itself). Every closure capturing the same variable shares
/// one cell, so they all see each other's writes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Upvalue {
    /// Register `index` of `thread`'s stack.
    Open {
        index: u32,
        thread: ThreadRef,
    },
    Closed(Value),
}

/// What a native returns. Up to three values are stored inline, so most native
/// calls don't allocate.
pub type Rets = smallvec::SmallVec<[Value; 3]>;

/// A native function. Gets its arguments, returns its results or an error.
pub type NativeFn = Rc<dyn Fn(&mut NativeCtx<'_>, &[Value]) -> Result<Rets, NativeError>>;

/// Natives the VM implements itself, since they need to call back into the
/// interpreter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Special {
    Pcall,
    /// `xpcall`. Its `func` is what runs when a native or the host calls it.
    Xpcall,
    /// `coroutine.resume`.
    Resume,
    /// `coroutine.yield`.
    Yield,
    /// A function made by `coroutine.wrap` (its coroutine is `bound`).
    Wrapped,
}

pub struct Native {
    pub name: Rc<str>,
    pub func: NativeFn,
    /// A shortcut for the common case of a builtin (see [`FastFn`]).
    pub fast: Option<FastFn>,
    /// What a script calls instead when the host function only deals in plain
    /// values (see [`PlainFn`]). Boxed again to keep functions small, closures
    /// live in slots of the same size.
    #[allow(clippy::redundant_allocation)]
    pub plain: Option<Box<PlainFn>>,
    pub special: Option<Special>,
    /// A value the native carries around (the coroutine of a `coroutine.wrap`
    /// function), the collector keeps it alive.
    pub bound: Value,
}

impl fmt::Debug for Native {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<native {}>", self.name)
    }
}

/// A builtin's fast path. Given where its arguments are on the stack (up to
/// three) it returns its results, or `None` to run the full native instead (for
/// anything unusual, every error included, so messages come from one place). It
/// runs without a native context, argument buffer or result vector.
pub type FastFn = fn(&mut crate::Vm, std::ops::Range<usize>) -> Option<Fast>;

/// What a fast path returns, one result or two (an iterator's step).
#[derive(Clone, Copy, Debug)]
pub enum Fast {
    One(Value),
    Two(Value, Value),
}

/// A host function that takes and returns nothing but plain values (numbers,
/// booleans, vectors), so it can read its arguments right off the stack and
/// doesn't need a context. `None` if they aren't what it takes, and then it
/// hasn't run: the full native does, which also makes the error.
pub type PlainFn = Box<dyn Fn(&[Value]) -> Option<Plain>>;

/// What a [`PlainFn`] returns.
#[derive(Clone, Copy, Debug)]
pub enum Plain {
    Nothing,
    One(Value),
}

/// Only this crate makes these, so every one runs code that passed the
/// verifier (see `Vm::load`).
#[derive(Debug)]
#[non_exhaustive]
pub struct LuaClosure {
    pub proto: Rc<Proto>,
    pub upvalues: Rc<[UpvalRef]>,
    /// The prototype's constants as runtime values (strings interned).
    pub constants: Rc<[Value]>,
    /// The same, plus those of the prototypes nested in it (what `CLOSURE`
    /// gives the closures it makes).
    pub tree: Rc<Constants>,
    /// The table its global reads and writes go to when it runs in an
    /// environment (see [`crate::Vm::load_in`]). `None` for the VM's own
    /// globals. Closures it makes inherit it.
    pub env: Option<TableRef>,
    /// It's a chunk's own code (what [`crate::Vm::load`] gives), shown as
    /// `<main>` however it gets run.
    pub main: bool,
}

impl LuaClosure {
    fn mark(&self, epoch: u64, marks: &mut Marks) {
        for u in self.upvalues.iter() {
            match u.get() {
                Upvalue::Closed(v) => marks.value(v),
                // an open upvalue's value lives on its thread's stack, so the
                // thread stays alive with it (the running one's a root)
                Upvalue::Open { thread, .. } => marks.value(Value::Thread(thread)),
            }
        }
        self.tree.mark(epoch, marks);
        if let Some(env) = self.env {
            marks.value(Value::Table(env));
        }
    }
}

/// A prototype's constants as runtime values, and (in the same order as
/// [`Proto::protos`]) its nested prototypes'. Built once when a chunk loads and
/// shared by every closure made from it, so making a closure doesn't convert or
/// intern anything.
#[derive(Debug, Default)]
pub struct Constants {
    pub values: Rc<[Value]>,
    pub children: Box<[Rc<Constants>]>,
    /// The collection that last marked this tree (so a tree shared by a ton of
    /// closures only gets walked once per collection).
    marked: Cell<u64>,
    /// The last closure `CLOSURE` made of this prototype, if it only captured
    /// copies and shared cells, so the next one can be it again. Weak: it
    /// doesn't keep the closure alive, the handle just goes stale.
    pub(crate) last_closure: Cell<Option<FnRef>>,
}

impl Constants {
    pub fn new(values: Rc<[Value]>, children: Box<[Rc<Constants>]>) -> Self {
        Constants {
            values,
            children,
            marked: Cell::new(u64::MAX),
            last_closure: Cell::new(None),
        }
    }

    fn mark(&self, epoch: u64, marks: &mut Marks) {
        if self.marked.replace(epoch) == epoch {
            return;
        }
        for &v in self.values.iter() {
            marks.value(v);
        }
        for c in self.children.iter() {
            c.mark(epoch, marks);
        }
    }
}

#[derive(Debug)]
pub enum Function {
    /// Shared so a call frame can hold the closure with one refcount.
    Lua(Rc<LuaClosure>),
    Native(Native),
}

#[derive(Debug)]
struct Slot<T> {
    generation: u32,
    value: Option<T>,
}

/// A vector of slots with a free list.
#[derive(Debug)]
struct Slab<T> {
    slots: Vec<Slot<T>>,
    free: Vec<u32>,
}

impl<T> Default for Slab<T> {
    fn default() -> Self {
        Slab {
            slots: Vec::new(),
            free: Vec::new(),
        }
    }
}

/// Out of line, so looking up a handle is one compare in the dispatch loop.
#[cold]
#[inline(never)]
fn stale(what: &str) -> ! {
    panic!("stale {what} handle (a VM or GC bug)")
}

impl<T> Slab<T> {
    fn alloc(&mut self, value: T) -> (u32, u32) {
        let (i, slot) = self.vacant();
        slot.value = Some(value);
        (i, slot.generation)
    }

    /// [`alloc`](Self::alloc) with an empty value, made right in the slot.
    #[inline]
    fn alloc_empty(&mut self) -> (u32, u32)
    where
        T: Default,
    {
        let (i, slot) = self.vacant();
        slot.value = Some(T::default());
        (i, slot.generation)
    }

    #[inline]
    fn vacant(&mut self) -> (u32, &mut Slot<T>) {
        let i = match self.free.pop() {
            Some(i) => i,
            None => self.grow(),
        };
        (i, &mut self.slots[i as usize])
    }

    /// Adds an empty slot.
    #[inline(never)]
    fn grow(&mut self) -> u32 {
        let i = u32::try_from(self.slots.len()).expect("more than 4 billion objects of one kind");
        self.slots.push(Slot {
            generation: 0,
            value: None,
        });
        i
    }

    #[inline]
    fn get(&self, index: u32, generation: u32, what: &'static str) -> &T {
        let slot = &self.slots[index as usize];
        if slot.generation != generation {
            stale(what);
        }
        slot.value.as_ref().expect("live slot")
    }

    /// The value at a handle, or `None` if it's been freed (and maybe reused).
    fn try_get(&self, index: u32, generation: u32) -> Option<&T> {
        let slot = self.slots.get(index as usize)?;
        if slot.generation == generation {
            slot.value.as_ref()
        } else {
            None
        }
    }

    #[inline]
    fn get_mut(&mut self, index: u32, generation: u32, what: &'static str) -> &mut T {
        let slot = &mut self.slots[index as usize];
        if slot.generation != generation {
            stale(what);
        }
        slot.value.as_mut().expect("live slot")
    }

    fn live(&self) -> usize {
        self.slots.len() - self.free.len()
    }

    /// Frees every live slot from `from` on that `keep` says no to, calling
    /// `on_free` with each (it can take parts of them), until `budget` runs out
    /// (if it's `BOUNDED`, a full collection skips the counting). Returns where
    /// to pick up, or `None` once it got to the end.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "slab slots and type ids are capped well under u32"
    )]
    fn sweep<const BOUNDED: bool>(
        &mut self,
        keep: &[bool],
        from: usize,
        budget: &mut isize,
        mut on_free: impl FnMut(usize, &mut T),
    ) -> Option<usize> {
        for i in from..self.slots.len() {
            if BOUNDED {
                if *budget <= 0 {
                    return Some(i);
                }
                *budget -= SWEEP_COST;
            }
            let slot = &mut self.slots[i];
            // past the end of keep means it was made after marking, so it stays
            if let Some(v) = &mut slot.value
                && !keep.get(i).copied().unwrap_or(true)
            {
                on_free(i, v);
                slot.value = None;
                slot.generation = slot.generation.wrapping_add(1);
                self.free.push(i as u32);
            }
        }
        None
    }
}

/// Where a collection cycle is. A full collection goes through all of it in
/// one go, an incremental one a step at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    Mark,
    /// Sweeping slab `kind` (in the order [`Heap::sweep_some`] goes), from
    /// slot `pos`.
    Sweep {
        kind: u8,
        pos: usize,
    },
}

/// Live object counts and memory use, for `collectgarbage("count")` and
/// [`crate::Vm::heap_stats`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct HeapStats {
    pub strings: usize,
    pub tables: usize,
    pub functions: usize,
    pub userdata: usize,
    pub threads: usize,
    pub buffers: usize,
    /// Approximate bytes in use.
    pub bytes: usize,
    /// Collections run so far.
    pub collections: u64,
}

const STRING_BYTES: usize = 32;
const FUNCTION_BYTES: usize = 64;
const USERDATA_BYTES: usize = 48;
const THREAD_BYTES: usize = 128;
const BUFFER_BYTES: usize = 32;
const MIN_THRESHOLD: usize = 256 * 1024;
/// While a cycle runs, a step happens every time this much more gets allocated.
const STEP_BYTES: usize = 16 * 1024;
/// How much work a step does per byte allocated since the last one, in
/// percent. Over 100 so marking outruns the script and the cycle ends.
const STEP_MUL: usize = 400;
/// What sweeping one slot costs, in the same units as marking (bytes).
const SWEEP_COST: isize = 16;
/// The work a stress step does, about one small object.
const STRESS_STEP: usize = 64;

/// What a string holds. Nearly always text, `Bytes` is only for contents that
/// aren't valid UTF-8 (byte escapes, `string.char(200)`, `string.pack`), so a
/// given run of bytes only ever has one of the two forms.
// 24 bytes, the rare stuff sits behind the `Rc`
#[derive(Debug)]
pub(crate) enum StrData {
    /// Text that fits right here, which is most of it. No allocation, and
    /// reading it doesn't leave the slot. [`Heap::share`] makes it a `Text`.
    Short {
        len: u8,
        bytes: [u8; SHORT_TEXT],
    },
    Text(Rc<str>),
    Bytes(Rc<ByteStr>),
}

/// The longest text that goes in [`StrData::Short`].
const SHORT_TEXT: usize = 22;

/// A string that isn't UTF-8, plus a lossy copy as text, made the first time
/// something asks for text.
#[derive(Debug)]
pub(crate) struct ByteStr {
    bytes: Box<[u8]>,
    lossy: std::cell::OnceCell<Box<str>>,
}

impl StrData {
    #[inline]
    fn new(text: &str) -> StrData {
        StrData::short(text.as_bytes()).unwrap_or_else(|| StrData::Text(Rc::from(text)))
    }

    /// `text` (it has to be UTF-8) if it's short enough to go in the slot.
    #[inline]
    #[expect(clippy::cast_possible_truncation, reason = "at most `SHORT_TEXT`")]
    fn short(text: &[u8]) -> Option<StrData> {
        let mut bytes = [0; SHORT_TEXT];
        bytes.get_mut(..text.len())?.copy_from_slice(text);
        Some(StrData::Short {
            len: text.len() as u8,
            bytes,
        })
    }

    #[inline]
    fn bytes(&self) -> &[u8] {
        match self {
            StrData::Short { len, bytes } => &bytes[..*len as usize],
            StrData::Text(s) => s.as_bytes(),
            StrData::Bytes(b) => &b.bytes,
        }
    }

    #[inline]
    fn is_text(&self) -> bool {
        !matches!(self, StrData::Bytes(_))
    }

    /// `None` if it isn't UTF-8.
    #[inline]
    fn text(&self) -> Option<&str> {
        match self {
            // it always is, but checking 22 bytes beats needing `unsafe`
            StrData::Short { .. } => std::str::from_utf8(self.bytes()).ok(),
            StrData::Text(s) => Some(s),
            StrData::Bytes(_) => None,
        }
    }
}

/// The weak intern map, string contents → handle. Hashed with foldhash, seeded
/// randomly per heap (so scripts can't pick colliding keys ahead of time), and
/// looked up by bytes with the hash computed once.
struct InternTable {
    /// With the hash, so growing doesn't look at the strings again.
    table: hashbrown::HashTable<(u64, StrRef)>,
    state: foldhash::fast::RandomState,
}

impl Default for InternTable {
    fn default() -> Self {
        InternTable {
            table: hashbrown::HashTable::new(),
            state: foldhash::fast::RandomState::default(),
        }
    }
}

impl fmt::Debug for InternTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "InternTable({} strings)", self.table.len())
    }
}

impl InternTable {
    #[inline]
    fn hash(&self, bytes: &[u8]) -> u64 {
        self.state.hash_one(bytes)
    }

    // one copy, with the search inlined into it
    #[inline(never)]
    fn get(&self, strings: &Slab<StrData>, hash: u64, bytes: &[u8]) -> Option<StrRef> {
        // freed strings leave the table right away, so whatever's in the slot
        // is the string this entry is for
        self.table
            .find(hash, |&(h, r)| {
                h == hash
                    && strings.slots[r.index as usize]
                        .value
                        .as_ref()
                        .is_some_and(|s| s.bytes() == bytes)
            })
            .map(|&(_, r)| r)
    }

    fn insert(&mut self, hash: u64, r: StrRef) {
        self.table.insert_unique(hash, (hash, r), |&(h, _)| h);
    }

    /// Takes out the string in slot `index`.
    fn remove(&mut self, index: usize, data: &StrData) {
        let hash = self.hash(data.bytes());
        if let Ok(entry) = self
            .table
            .find_entry(hash, |(_, r)| r.index as usize == index)
        {
            entry.remove();
        }
    }
}

#[derive(Debug)]
pub struct Heap {
    strings: Slab<StrData>,
    interned: InternTable,
    tables: Slab<Table>,
    /// Storage from collected tables, not part of `bytes`.
    spare: Box<Spare>,
    functions: Slab<Function>,
    /// Parts of collected closures, not part of `bytes` either.
    pub(crate) spare_closures: Box<SpareClosures>,
    userdata: Slab<UserData>,
    threads: Slab<Thread>,
    buffers: Slab<Box<[u8]>>,
    /// Reused by every collection.
    marks: Marks,
    /// Names of the userdata types, indexed by `UserData::type_id`.
    /// Per class: what `typeof` says (the root class's name) and the class's
    /// own name (what `tostring` shows).
    ud_type_names: Vec<(Rc<str>, Rc<str>)>,
    /// Interned host objects: the live userdata for a (root class, host id).
    /// Holds nothing alive, the userdata sweep takes an object's entry out.
    objects: FxHashMap<(u32, u64), UdRef>,
    /// What environments are called, by their globals table. Holds nothing
    /// alive, a dead table's entry goes once marking's done.
    pub(crate) env_names: FxHashMap<TableRef, Rc<EnvName>>,
    /// What the host hung on environments, same deal.
    pub(crate) env_data: FxHashMap<TableRef, Rc<dyn std::any::Any>>,
    /// Everyone's random numbers.
    pub(crate) random: crate::random::Generators,
    /// Data whose environment just died. It's the host's, so it gets dropped
    /// after the collector is done with the heap and not halfway through.
    pub(crate) dead_env_data: Vec<Rc<dyn std::any::Any>>,
    /// The interned `"__mode"`, for weak tables.
    mode_key: Option<StrRef>,
    /// Approximate live bytes (updated on allocation and table growth).
    bytes: usize,
    /// Collect when `bytes` passes this.
    threshold: usize,
    /// `threshold`, the limit and stress folded into one number, so the check
    /// after every allocating instruction is a single compare
    trigger: usize,
    /// After a collection, `threshold = live bytes * pause / 100`.
    pause_percent: usize,
    collections: u64,
    /// Collect at every safe point (a testing aid for finding missing roots).
    stress: bool,
    /// Collect on our own as the heap grows. Off, only the limit, a host call
    /// or `collectgarbage()` starts one.
    auto: bool,
    /// The memory limit, if any (see [`Heap::set_limit`]).
    limit: Option<usize>,
    phase: Phase,
    /// The phase is `Mark`, so stores need the write barrier.
    marking: bool,
    /// The phase is `Sweep`, so lookups through the weak maps (interned
    /// strings, host objects, closure caches) need a read barrier.
    sweeping: bool,
    /// Automatic collections run in steps instead of all at once.
    incremental: bool,
    /// A tiny step at every safe point (a testing aid for missing barriers).
    step_stress: bool,
    /// `collectgarbage()` asked for a full collection.
    full_wanted: bool,
    /// Cycles started, for [`Constants`]' mark (an abandoned cycle counts,
    /// so the next one doesn't skip a tree it never finished).
    epoch: u64,
    /// `bytes` at the last step, to pace the next one.
    step_base: usize,
}

impl Default for Heap {
    fn default() -> Self {
        Heap {
            strings: Slab::default(),
            interned: InternTable::default(),
            tables: Slab::default(),
            spare: Box::default(),
            functions: Slab::default(),
            spare_closures: Box::default(),
            userdata: Slab::default(),
            threads: Slab::default(),
            buffers: Slab::default(),
            marks: Marks::default(),
            ud_type_names: Vec::new(),
            objects: FxHashMap::default(),
            env_names: FxHashMap::default(),
            env_data: FxHashMap::default(),
            random: crate::random::Generators::default(),
            dead_env_data: Vec::new(),
            mode_key: None,
            bytes: 0,
            threshold: MIN_THRESHOLD,
            trigger: MIN_THRESHOLD,
            pause_percent: 200,
            collections: 0,
            stress: false,
            auto: true,
            limit: None,
            phase: Phase::Idle,
            marking: false,
            sweeping: false,
            incremental: false,
            step_stress: false,
            full_wanted: false,
            epoch: 0,
            step_base: 0,
        }
    }
}

impl Heap {
    pub fn new() -> Self {
        Self::default()
    }

    // ─ Strings ───────────────────────────────────────────────────────────────

    /// The handle for `text`, allocating it if it isn't interned yet.
    pub fn intern(&mut self, text: &str) -> StrRef {
        let hash = self.interned.hash(text.as_bytes());
        if let Some(r) = self.interned.get(&self.strings, hash, text.as_bytes()) {
            self.revive_string(r);
            return r;
        }
        self.insert_string(hash, StrData::new(text))
    }

    /// [`intern`](Self::intern) for bytes put together from text. They only get
    /// checked when it's a new string that's too long for its slot.
    pub(crate) fn intern_utf8(&mut self, text: &[u8]) -> StrRef {
        let hash = self.interned.hash(text);
        if let Some(r) = self.interned.get(&self.strings, hash, text) {
            self.revive_string(r);
            return r;
        }
        let data = StrData::short(text).unwrap_or_else(|| {
            StrData::Text(Rc::from(std::str::from_utf8(text).expect("made from text")))
        });
        self.insert_string(hash, data)
    }

    /// Same as [`Heap::intern`], for a `String` you already have. It doesn't save
    /// a copy, `Rc<str>` needs its own allocation either way
    pub fn intern_owned(&mut self, text: String) -> StrRef {
        self.intern(&text)
    }

    /// The handle for a string with these bytes, which don't have to be UTF-8.
    pub fn intern_bytes(&mut self, bytes: &[u8]) -> StrRef {
        if let Ok(text) = std::str::from_utf8(bytes) {
            return self.intern(text);
        }
        let hash = self.interned.hash(bytes);
        if let Some(r) = self.interned.get(&self.strings, hash, bytes) {
            self.revive_string(r);
            return r;
        }
        self.insert_string(
            hash,
            StrData::Bytes(Rc::new(ByteStr {
                bytes: bytes.into(),
                lossy: std::cell::OnceCell::new(),
            })),
        )
    }

    /// The handle for bytes `a..b` of `r`, what `sub` makes. Text cut on
    /// character boundaries is still text, so it skips checking it again, and
    /// a piece that's already interned doesn't get copied at all.
    pub fn intern_slice(&mut self, r: StrRef, a: usize, b: usize) -> StrRef {
        let s = self.strings.get(r.index, r.generation, "string");
        let whole = s.bytes();
        let piece = &whole[a..b];
        // a byte like 0b10xxxxxx is the middle of a character
        let boundary = |i: usize| whole.get(i).is_none_or(|b| b & 0xc0 != 0x80);
        if !(s.is_text() && boundary(a) && boundary(b)) {
            let piece = piece.to_vec();
            return self.intern_bytes(&piece);
        }
        let hash = self.interned.hash(piece);
        if let Some(found) = self.interned.get(&self.strings, hash, piece) {
            self.revive_string(found);
            return found;
        }
        let data = StrData::short(piece).unwrap_or_else(|| {
            let text = s.text().and_then(|t| t.get(a..b));
            StrData::Text(Rc::from(text.expect("cut between characters")))
        });
        self.insert_string(hash, data)
    }

    fn insert_string(&mut self, hash: u64, data: StrData) -> StrRef {
        self.bytes += STRING_BYTES + data.bytes().len();
        let (index, generation) = self.strings.alloc(data);
        if self.cycling() {
            born(&mut self.marks.strings, index, self.sweeping);
        }
        let r = StrRef { index, generation };
        self.interned.insert(hash, r);
        r
    }

    // a string still in the intern table during sweep might be one the sweep
    // hasn't got to yet, handing it out again means it has to stay
    #[inline]
    fn revive_string(&mut self, r: StrRef) {
        if self.sweeping {
            self.marks.strings[r.index as usize] = true;
        }
    }

    /// The text behind a handle. A string that isn't UTF-8 comes back with
    /// U+FFFD where the bad bytes are, so this is for showing a string or
    /// using it as a name. [`bytes`](Self::bytes) is what it really holds.
    pub fn get(&self, r: StrRef) -> &str {
        match self.strings.get(r.index, r.generation, "string") {
            s @ StrData::Short { .. } => s.text().expect("short strings are text"),
            StrData::Text(t) => t,
            StrData::Bytes(b) => b
                .lossy
                .get_or_init(|| String::from_utf8_lossy(&b.bytes).into()),
        }
    }

    /// The string's text, `None` if it isn't valid UTF-8.
    pub fn text(&self, r: StrRef) -> Option<&str> {
        self.strings.get(r.index, r.generation, "string").text()
    }

    /// The string's bytes if it's valid UTF-8, without looking through it.
    #[inline]
    pub(crate) fn text_bytes(&self, r: StrRef) -> Option<&[u8]> {
        let data = self.strings.get(r.index, r.generation, "string");
        data.is_text().then(|| data.bytes())
    }

    /// The bytes behind a handle, exactly.
    pub fn bytes(&self, r: StrRef) -> &[u8] {
        self.strings.get(r.index, r.generation, "string").bytes()
    }

    /// The text as an `Rc`, `None` if it isn't valid UTF-8.
    pub fn get_rc(&self, r: StrRef) -> Option<Rc<str>> {
        match self.strings.get(r.index, r.generation, "string") {
            StrData::Text(t) => Some(t.clone()),
            s => s.text().map(Rc::from),
        }
    }

    /// [`get_rc`](Self::get_rc), and a short string moves out of its slot so
    /// the next one only bumps a refcount. Hosts ask for the same few names a
    /// lot.
    pub fn share(&mut self, r: StrRef) -> Option<Rc<str>> {
        let slot = &mut self.strings.slots[r.index as usize];
        if slot.generation != r.generation {
            stale("string");
        }
        let data = slot.value.as_mut().expect("live slot");
        if let StrData::Short { .. } = data {
            *data = StrData::Text(Rc::from(data.text()?));
        }
        match data {
            StrData::Text(t) => Some(t.clone()),
            _ => None,
        }
    }

    // ─ Userdata ──────────────────────────────────────────────────────────────

    pub fn alloc_userdata(&mut self, ud: UserData) -> UdRef {
        self.bytes += USERDATA_BYTES + std::mem::size_of_val(&*ud.data);
        let (index, generation) = self.userdata.alloc(ud);
        if self.cycling() {
            born(&mut self.marks.userdata, index, self.sweeping);
        }
        UdRef { index, generation }
    }

    /// The live userdata interned under `key`, if there is one.
    pub(crate) fn interned_object(&mut self, key: (u32, u64)) -> Option<UdRef> {
        let r = self.objects.get(&key).copied()?;
        // same as interned strings
        if self.sweeping {
            self.marks.userdata[r.index as usize] = true;
        }
        Some(r)
    }

    /// Allocates `ud` and interns it under `key`, (root class, host id).
    pub(crate) fn alloc_interned(&mut self, mut ud: UserData, key: (u32, u64)) -> UdRef {
        ud.key = Some(key);
        let r = self.alloc_userdata(ud);
        self.objects.insert(key, r);
        r
    }

    /// Gives the collector the interned `"__mode"`, which the VM keeps alive.
    pub(crate) fn set_mode_key(&mut self, key: StrRef) {
        self.mode_key = Some(key);
    }

    /// What table `t`'s metatable's `__mode` makes weak, [`WEAK_KEYS`] and
    /// [`WEAK_VALUES`]. Read every collection, as Luau does, so it's one
    /// lookup per live table with a metatable instead of one per
    /// `setmetatable`.
    pub fn weak_mode(&self, t: &Table) -> u8 {
        let (Some(m), Some(key)) = (t.meta(), self.mode_key) else {
            return 0;
        };
        let Value::String(s) = self.table(m).get_str(key) else {
            return 0;
        };
        let s = self.get(s);
        let mut weak = 0;
        if s.contains('k') {
            weak |= crate::table::WEAK_KEYS;
        }
        if s.contains('v') {
            weak |= crate::table::WEAK_VALUES;
        }
        weak
    }

    pub fn userdata(&self, r: UdRef) -> &UserData {
        self.userdata.get(r.index, r.generation, "userdata")
    }

    /// Adds a class's names and returns its id: `typeof_name` for `typeof`
    /// (the root class's name) and `name` for `tostring`.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "slab slots and type ids are capped well under u32"
    )]
    pub fn add_userdata_type(&mut self, typeof_name: Rc<str>, name: Rc<str>) -> u32 {
        self.ud_type_names.push((typeof_name, name));
        (self.ud_type_names.len() - 1) as u32
    }

    /// What `typeof` says for a userdata: its root class's name (`"Node"` for
    /// a `Box`, `"Player"` for a derive type).
    pub fn userdata_type_name(&self, r: UdRef) -> &str {
        &self.ud_type_names[self.userdata(r).type_id as usize].0
    }

    /// [`userdata_type_name`](Self::userdata_type_name), shared instead of
    /// copied.
    pub fn userdata_type_name_rc(&self, r: UdRef) -> Rc<str> {
        self.ud_type_names[self.userdata(r).type_id as usize]
            .0
            .clone()
    }

    /// A userdata's own class name (`"Box"`), what `tostring` shows.
    pub fn userdata_class_name(&self, r: UdRef) -> &str {
        &self.ud_type_names[self.userdata(r).type_id as usize].1
    }

    // ─ Buffers ───────────────────────────────────────────────────────────────

    /// A buffer of `len` zero bytes (callers check the memory limit).
    pub fn alloc_buffer(&mut self, bytes: Box<[u8]>) -> BufRef {
        self.bytes += BUFFER_BYTES + bytes.len();
        let (index, generation) = self.buffers.alloc(bytes);
        if self.cycling() {
            born(&mut self.marks.buffers, index, self.sweeping);
        }
        BufRef { index, generation }
    }

    pub fn buffer(&self, r: BufRef) -> &[u8] {
        self.buffers.get(r.index, r.generation, "buffer")
    }

    pub fn buffer_mut(&mut self, r: BufRef) -> &mut [u8] {
        self.buffers.get_mut(r.index, r.generation, "buffer")
    }

    // ─ Tables ────────────────────────────────────────────────────────────────

    /// A new table with room for `array` and `hash` entries.
    #[inline(never)]
    pub(crate) fn new_table(&mut self, array: usize, hash: usize) -> TableRef {
        self.make_table(|t, spare| t.reserve(array, hash, spare))
    }

    /// A new table from a constructor's template (see
    /// [`Table::shape`]).
    #[inline(never)]
    pub(crate) fn new_from_template(
        &mut self,
        array: usize,
        hash: usize,
        keys: impl ExactSizeIterator<Item = StrRef>,
    ) -> TableRef {
        self.make_table(|t, spare| t.shape(array, hash, keys, spare))
    }

    pub fn alloc_table(&mut self, table: Table) -> TableRef {
        self.make_table(|t, _| *t = table)
    }

    /// Puts an empty table in a slot and has `fill` set it up there. Building
    /// it first and then copying it over costs more than the rest of making a
    /// small object.
    #[inline]
    fn make_table(&mut self, fill: impl FnOnce(&mut Table, &mut Spare)) -> TableRef {
        let (index, generation) = self.tables.alloc_empty();
        let table = self.tables.get_mut(index, generation, "table");
        fill(table, &mut self.spare);
        self.bytes += table.bytes();
        if self.cycling() {
            born(&mut self.marks.tables, index, self.sweeping);
        }
        TableRef { index, generation }
    }

    #[inline]
    pub fn table(&self, r: TableRef) -> &Table {
        self.tables.get(r.index, r.generation, "table")
    }

    /// A table to change in a way that can't grow it (overwriting an existing
    /// entry). Anything else goes through [`with_table`](Self::with_table).
    #[inline]
    pub(crate) fn table_mut(&mut self, r: TableRef) -> &mut Table {
        if self.marking {
            self.table_barrier(r);
        }
        self.tables.get_mut(r.index, r.generation, "table")
    }

    /// Mutates a table, keeping the byte count in step with how it grew.
    #[inline]
    pub fn with_table<R>(&mut self, r: TableRef, f: impl FnOnce(&mut Table) -> R) -> R {
        if self.marking {
            self.table_barrier(r);
        }
        let t = self.tables.get_mut(r.index, r.generation, "table");
        let before = t.bytes();
        let result = f(t);
        let after = t.bytes();
        self.bytes = (self.bytes + after).saturating_sub(before);
        result
    }

    /// A table for `table.create`, not in the heap yet.
    pub(crate) fn filled_table(&mut self, n: usize, value: Value) -> Table {
        Table::filled_from(n, value, &mut self.spare)
    }

    /// `t[key] = value` with no metamethods, for tables a script is filling up.
    pub(crate) fn set_growing(
        &mut self,
        r: TableRef,
        key: Value,
        value: Value,
    ) -> Result<(), KeyError> {
        if self.marking {
            self.table_barrier(r);
        }
        let t = self.tables.get_mut(r.index, r.generation, "table");
        let before = t.bytes();
        if !value.is_nil() {
            t.grow_into(key, &mut self.spare);
        }
        let result = t.set(key, value);
        self.bytes = (self.bytes + t.bytes()).saturating_sub(before);
        result
    }

    // ─ Functions ─────────────────────────────────────────────────────────────

    pub fn alloc_function(&mut self, f: Function) -> FnRef {
        self.bytes += FUNCTION_BYTES
            + match &f {
                Function::Lua(c) => closure_bytes(c),
                Function::Native(_) => 0,
            };
        let (index, generation) = self.functions.alloc(f);
        if self.cycling() {
            born(&mut self.marks.functions, index, self.sweeping);
        }
        FnRef { index, generation }
    }

    #[inline]
    pub fn function(&self, r: FnRef) -> &Function {
        self.functions.get(r.index, r.generation, "function")
    }

    /// [`function`](Self::function) for a handle that might be stale (a weak
    /// cache's).
    pub(crate) fn live_function(&self, r: FnRef) -> Option<&Function> {
        // during sweep an unmarked one is dead, just not freed yet, and what it
        // points at might already be gone
        if self.sweeping && !self.marks.functions[r.index as usize] {
            return None;
        }
        self.functions.try_get(r.index, r.generation)
    }

    /// Puts `cl` in function `r`'s slot, so every handle to it runs `cl` from
    /// now on (hot reload).
    pub(crate) fn replace_closure(&mut self, r: FnRef, cl: Rc<LuaClosure>) {
        if self.marking {
            self.function_barrier(r);
        }
        let slot = self.functions.get_mut(r.index, r.generation, "function");
        let before = match slot {
            Function::Lua(c) => closure_bytes(c),
            Function::Native(_) => 0,
        };
        let after = closure_bytes(&cl);
        *slot = Function::Lua(cl);
        self.bytes = (self.bytes + after).saturating_sub(before);
    }

    /// Whether `frame` runs code a hot reload already swapped out, so marking
    /// its function doesn't get to it.
    pub(crate) fn swapped_out(&self, frame: &crate::Frame) -> bool {
        matches!(self.function(frame.closure), Function::Lua(c) if !Rc::ptr_eq(c, &frame.cl))
    }

    /// Gives native `r` a fast path.
    pub(crate) fn set_fast(&mut self, r: FnRef, fast: FastFn) {
        if let Function::Native(n) = self.functions.get_mut(r.index, r.generation, "function") {
            n.fast = Some(fast);
        }
    }

    // ─ Threads ───────────────────────────────────────────────────────────────

    pub(crate) fn alloc_thread(&mut self, state: ThreadState, status: CoStatus) -> ThreadRef {
        let bytes = THREAD_BYTES + state.stack.capacity() * 16;
        self.bytes += bytes;
        let (index, generation) = self.threads.alloc(Thread {
            state,
            status,
            base_depth: 0,
            bytes,
            by_host: false,
            inside: None,
            finalizers: None,
            host: None,
            maker: None,
            mark: Mark::None,
            end: None,
        });
        if self.cycling() {
            born(&mut self.marks.threads, index, self.sweeping);
        }
        ThreadRef { index, generation }
    }

    pub fn thread(&self, r: ThreadRef) -> &Thread {
        self.threads.get(r.index, r.generation, "thread")
    }

    #[inline]
    pub(crate) fn thread_mut(&mut self, r: ThreadRef) -> &mut Thread {
        self.threads.get_mut(r.index, r.generation, "thread")
    }

    /// Stores a thread's state while it isn't running, counting its stack.
    #[inline]
    pub(crate) fn park_thread(&mut self, r: ThreadRef, state: ThreadState) {
        let bytes = THREAD_BYTES + state.stack.capacity() * 16;
        let t = self.threads.get_mut(r.index, r.generation, "thread");
        let before = t.bytes;
        t.state = state;
        t.bytes = bytes;
        self.bytes = (self.bytes + bytes).saturating_sub(before);
    }

    /// A parked thread's state, to swap with the running one in place.
    #[inline]
    pub(crate) fn thread_state_mut(&mut self, r: ThreadRef) -> &mut ThreadState {
        &mut self.threads.get_mut(r.index, r.generation, "thread").state
    }

    /// Thread `r` and the bytes counted for the whole heap, for
    /// [`Thread::account`].
    #[inline]
    pub(crate) fn thread_and_bytes(&mut self, r: ThreadRef) -> (&mut Thread, &mut usize) {
        (
            self.threads.get_mut(r.index, r.generation, "thread"),
            &mut self.bytes,
        )
    }

    /// Takes a thread's state out to run it.
    pub(crate) fn unpark_thread(&mut self, r: ThreadRef) -> ThreadState {
        std::mem::take(&mut self.threads.get_mut(r.index, r.generation, "thread").state)
    }

    // ─ Upvalues ──────────────────────────────────────────────────────────────

    /// A new upvalue cell (its memory counts as part of the closures holding
    /// it).
    pub fn alloc_upvalue(&mut self, u: Upvalue) -> UpvalRef {
        Rc::new(Cell::new(u))
    }

    // ─ Collection ────────────────────────────────────────────────────────────

    /// Whether enough's been allocated since the last collection.
    #[inline]
    pub fn should_collect(&self) -> bool {
        self.bytes >= self.trigger
    }

    // stress collects at every safe point, and a limit as soon as it's passed.
    // mid-cycle, an incremental collector steps every STEP_BYTES
    fn retrigger(&mut self) {
        let over = self.limit.map_or(usize::MAX, |l| l.saturating_add(1));
        self.trigger = if self.stress || self.step_stress {
            0
        } else if !self.auto {
            over
        } else if self.incremental && self.cycling() {
            self.bytes.saturating_add(STEP_BYTES).min(over)
        } else {
            self.threshold.min(over)
        };
    }

    /// Whether automatic collections run a step at a time (off by default).
    pub fn set_incremental(&mut self, on: bool) {
        self.incremental = on;
        self.retrigger();
    }

    pub fn incremental(&self) -> bool {
        self.incremental
    }

    /// Step stress mode, a tiny step at every safe point. Slow, for tests
    /// hunting down a missing write barrier.
    pub fn set_step_stress(&mut self, on: bool) {
        self.step_stress = on;
        self.retrigger();
    }

    /// What the VM should do at a safe point once [`should_collect`] says so:
    /// a step, or a full collection.
    ///
    /// [`should_collect`]: Self::should_collect
    pub fn wants_step(&self) -> bool {
        (self.incremental || self.step_stress) && !self.full_wanted && !self.stress
    }

    /// The work an automatic step does, from what got allocated since the
    /// last one.
    pub fn auto_step_work(&self) -> usize {
        if self.step_stress {
            return STRESS_STEP;
        }
        // what got allocated before a cycle starts isn't debt, it's what
        // started it
        if self.phase == Phase::Idle {
            return STEP_BYTES / 100 * STEP_MUL;
        }
        let debt = self.bytes.saturating_sub(self.step_base).max(STEP_BYTES);
        debt / 100 * STEP_MUL
    }

    /// A cycle is under way (marking or sweeping).
    #[inline]
    fn cycling(&self) -> bool {
        self.phase != Phase::Idle
    }

    /// No cycle has started yet, so the next step starts one (needs roots).
    pub fn idle(&self) -> bool {
        self.phase == Phase::Idle
    }

    /// Marking's done, the next step finishes it (needs roots again).
    pub fn mark_done(&self) -> bool {
        self.phase == Phase::Mark && self.marks.work.is_empty()
    }

    /// Whether a cycle is marking, for the barrier on upvalue writes.
    #[inline]
    pub fn marking(&self) -> bool {
        self.marking
    }

    /// Whether the heap collects on its own as it grows (on by default). Off,
    /// a collection only runs when something asks for one or the heap goes
    /// over its limit.
    pub fn set_auto(&mut self, on: bool) {
        self.auto = on;
        self.retrigger();
    }

    pub fn auto(&self) -> bool {
        self.auto
    }

    /// Caps (roughly) how many bytes scripts can keep allocated.
    pub fn set_limit(&mut self, limit: Option<usize>) {
        self.limit = limit;
        self.retrigger();
    }

    pub fn limit(&self) -> Option<usize> {
        self.limit
    }

    /// More allocated than the limit allows.
    #[inline]
    pub fn over_limit(&self) -> bool {
        self.limit.is_some_and(|l| self.bytes > l)
    }

    /// Whether allocating `extra` more bytes would pass the limit.
    #[inline]
    pub fn would_exceed(&self, extra: usize) -> bool {
        self.limit
            .is_some_and(|l| self.bytes.saturating_add(extra) > l)
    }

    /// Stress mode, collect at every safe point. Really slow, it's for tests
    /// hunting down objects the collector can't see.
    pub fn set_stress(&mut self, on: bool) {
        self.stress = on;
        self.retrigger();
    }

    /// Makes the VM collect at its next safe point (`collectgarbage()`).
    pub fn request_collection(&mut self) {
        self.full_wanted = true;
        self.threshold = 0;
        self.retrigger();
        // asked for, so it runs with automatic collection off too
        self.trigger = 0;
    }

    /// Sets the pause. After a collection the next one starts once the heap
    /// grows to `percent`% of what survived (default 200, so double).
    pub fn set_pause(&mut self, percent: usize) {
        self.pause_percent = percent.max(100);
    }

    pub fn stats(&self) -> HeapStats {
        HeapStats {
            strings: self.strings.live(),
            tables: self.tables.live(),
            functions: self.functions.live(),
            userdata: self.userdata.live(),
            threads: self.threads.live(),
            buffers: self.buffers.live(),
            bytes: self.bytes,
            collections: self.collections,
        }
    }

    /// Marks everything reachable from `roots` and frees the rest, all in one
    /// go. A cycle that was under way gets dropped first, which is safe since
    /// this one finds everything again.
    pub fn collect(&mut self, roots: impl IntoIterator<Item = GcRoot>) {
        self.abandon();
        self.start(roots);
        self.propagate::<false>(&mut 0);
        self.finish_mark(std::iter::empty());
        self.sweep_some::<false>(&mut 0);
    }

    /// Drops the cycle under way, if there is one. Marking hasn't freed
    /// anything and a half-done sweep just leaves garbage for the next cycle.
    fn abandon(&mut self) {
        self.phase = Phase::Idle;
        self.marking = false;
        self.sweeping = false;
    }

    /// Starts a cycle: clears the marks and marks the roots gray.
    pub fn start(&mut self, roots: impl IntoIterator<Item = GcRoot>) {
        // the mark vectors stick around between collections, allocating (and
        // freeing) them every time costs more than clearing them
        let marks = &mut self.marks;
        let reset = |v: &mut Vec<bool>, n: usize| {
            v.clear();
            v.resize(n, false);
        };
        reset(&mut marks.strings, self.strings.slots.len());
        reset(&mut marks.tables, self.tables.slots.len());
        reset(&mut marks.functions, self.functions.slots.len());
        reset(&mut marks.userdata, self.userdata.slots.len());
        reset(&mut marks.threads, self.threads.slots.len());
        reset(&mut marks.buffers, self.buffers.slots.len());
        marks.work.clear();
        marks.weak.clear();
        marks.again.clear();
        marks.again_tables.clear();
        marks.again_functions.clear();
        marks.again_threads.clear();
        self.epoch += 1;
        for root in roots {
            marks.push(root, self.epoch);
        }
        self.phase = Phase::Mark;
        self.marking = true;
        self.full_wanted = false;
        self.step_base = self.bytes;
        self.retrigger();
    }

    /// Runs one step of `work` (about that many bytes of heap gone through).
    /// Returns true once the cycle's finished. The VM calls
    /// [`start`](Self::start) first when [`idle`](Self::idle) and
    /// [`finish_mark`](Self::finish_mark) when [`mark_done`](Self::mark_done),
    /// since both need the roots.
    pub fn step(&mut self, work: usize) -> bool {
        let mut budget = isize::try_from(work).unwrap_or(isize::MAX).max(1);
        let done = match self.phase {
            Phase::Idle => false,
            Phase::Mark => {
                self.propagate::<true>(&mut budget);
                false
            }
            Phase::Sweep { .. } => self.sweep_some::<true>(&mut budget),
        };
        self.step_base = self.bytes;
        self.retrigger();
        done
    }

    /// Takes gray objects off the work list and marks what they reach, until
    /// the list's empty or `budget` runs out.
    fn propagate<const BOUNDED: bool>(&mut self, budget: &mut isize) {
        let mut marks = std::mem::take(&mut self.marks);
        let epoch = self.epoch;
        while !BOUNDED || *budget > 0 {
            let Some(item) = marks.work.pop() else { break };
            let cost = self.traverse::<BOUNDED>(item, epoch, &mut marks);
            if BOUNDED {
                *budget = budget.saturating_sub(isize::try_from(cost).unwrap_or(isize::MAX));
            }
        }
        self.marks = marks;
    }

    /// Marks what one gray object points at, returns roughly how big it was
    /// (only worked out when it's `BOUNDED`).
    fn traverse<const BOUNDED: bool>(&self, item: Work, epoch: u64, marks: &mut Marks) -> usize {
        match item {
            Work::Table(r) => {
                let t = self.table(r);
                match self.weak_mode(t) {
                    0 => t.for_each_ref(|v| marks.value(v)),
                    weak => {
                        // the weak parts don't keep anything alive. They
                        // get cleared once marking's done
                        marks.weak.push(r);
                        if let Some(m) = t.meta() {
                            marks.value(Value::Table(m));
                        }
                        let (wk, wv) = (weak & WEAK_KEYS != 0, weak & WEAK_VALUES != 0);
                        t.for_each_entry(|k, v| {
                            if !(wk && collectable(k)) {
                                marks.value(k);
                            }
                            if !(wv && collectable(v)) {
                                marks.value(v);
                            }
                        });
                    }
                }
                if BOUNDED { t.bytes() } else { 0 }
            }
            Work::Function(r) => match self.function(r) {
                Function::Lua(c) => {
                    c.mark(epoch, marks);
                    FUNCTION_BYTES + closure_bytes(c)
                }
                Function::Native(n) => {
                    marks.value(n.bound);
                    FUNCTION_BYTES
                }
            },
            Work::Thread(r) => {
                // threads never go black, a running one changes too much to
                // put a barrier on every stack write. they're all gone over
                // again when marking finishes, the way Lua 5.1 does it
                if !flag(&mut marks.again_threads, r.index as usize) {
                    marks.again.push(Work::Thread(r));
                }
                let t = self.thread(r);
                let st = &t.state;
                for &v in &st.stack[..st.stack_top] {
                    marks.value(v);
                }
                for frame in st.frames.iter() {
                    frame.for_each_root(|v| marks.value(v));
                    if self.swapped_out(frame) {
                        frame.cl.mark(epoch, marks);
                    }
                }
                if let Some(inside) = &t.inside {
                    marks.value(Value::Thread(inside.co));
                }
                if let Some(finalizers) = t.finalizers {
                    marks.value(Value::Table(finalizers));
                }
                if let Some(Some(env)) = t.maker {
                    marks.value(Value::Table(env));
                }
                t.bytes
            }
        }
    }

    /// The one stop left in a cycle: marks the roots again (stacks and
    /// globals changed while it ran), goes over everything the barriers sent
    /// back, finishes marking and clears dead weak entries. Then it's sweeping.
    pub fn finish_mark(&mut self, roots: impl IntoIterator<Item = GcRoot>) {
        let marks = &mut self.marks;
        for root in roots {
            marks.push(root, self.epoch);
        }
        marks.work.append(&mut marks.again);
        self.propagate::<false>(&mut 0);

        // entries of weak tables whose key or value nothing else reached
        let weak = std::mem::take(&mut self.marks.weak);
        for &r in &weak {
            let t = self.table(r);
            let mode = self.weak_mode(t);
            let (wk, wv) = (mode & WEAK_KEYS != 0, mode & WEAK_VALUES != 0);
            let mut dead = Vec::new();
            let marks = &self.marks;
            t.for_each_entry(|k, v| {
                if (wk && !marks.reached(k)) || (wv && !marks.reached(v)) {
                    dead.push(k);
                }
            });
            // straight to the slab, no barrier needed now
            let t = self.tables.get_mut(r.index, r.generation, "table");
            for k in dead {
                t.clear_dead(k);
            }
        }
        self.marks.weak = weak;
        let marks = &self.marks;
        self.env_names
            .retain(|&env, _| marks.reached(Value::Table(env)));
        self.random.keep(|env| marks.reached(Value::Table(env)));
        let dead = &mut self.dead_env_data;
        self.env_data.retain(|&env, data| {
            let alive = marks.reached(Value::Table(env));
            if !alive {
                dead.push(data.clone());
            }
            alive
        });
        self.marking = false;
        self.sweeping = true;
        self.phase = Phase::Sweep { kind: 0, pos: 0 };
    }

    /// Sweeps until `budget` runs out, a slab at a time. True once it's
    /// all swept and the cycle's over.
    fn sweep_some<const BOUNDED: bool>(&mut self, budget: &mut isize) -> bool {
        let Phase::Sweep { mut kind, mut pos } = self.phase else {
            return false;
        };
        let mut freed_bytes = 0usize;
        let marks = &self.marks;
        while !BOUNDED || *budget > 0 {
            let next = match kind {
                0 => {
                    let interned = &mut self.interned;
                    self.strings
                        .sweep::<BOUNDED>(&marks.strings, pos, budget, |i, s| {
                            freed_bytes += STRING_BYTES + s.bytes().len();
                            interned.remove(i, s);
                        })
                }
                1 => {
                    let spare = &mut self.spare;
                    self.tables
                        .sweep::<BOUNDED>(&marks.tables, pos, budget, |_, t| {
                            freed_bytes += t.bytes();
                            t.recycle(spare);
                        })
                }
                2 => {
                    let spare = &mut self.spare_closures;
                    self.functions
                        .sweep::<BOUNDED>(&marks.functions, pos, budget, |_, f| {
                            freed_bytes += FUNCTION_BYTES;
                            if let Function::Lua(c) = f {
                                freed_bytes += closure_bytes(c);
                                spare.give(c);
                            }
                        })
                }
                3 => {
                    let objects = &mut self.objects;
                    self.userdata
                        .sweep::<BOUNDED>(&marks.userdata, pos, budget, |_, u| {
                            freed_bytes += USERDATA_BYTES + std::mem::size_of_val(&*u.data);
                            if let Some(key) = u.key {
                                objects.remove(&key);
                            }
                        })
                }
                4 => self
                    .threads
                    .sweep::<BOUNDED>(&marks.threads, pos, budget, |_, t| freed_bytes += t.bytes),
                5 => self
                    .buffers
                    .sweep::<BOUNDED>(&marks.buffers, pos, budget, |_, b| {
                        freed_bytes += BUFFER_BYTES + b.len()
                    }),
                _ => break,
            };
            match next {
                Some(p) => pos = p,
                None => {
                    kind += 1;
                    pos = 0;
                }
            }
        }
        self.bytes = self.bytes.saturating_sub(freed_bytes);
        if kind < 6 {
            self.phase = Phase::Sweep { kind, pos };
            return false;
        }
        self.sweeping = false;
        self.phase = Phase::Idle;
        self.threshold = (self.bytes / 100 * self.pause_percent).max(MIN_THRESHOLD);
        self.collections += 1;
        self.retrigger();
        true
    }

    /// Marks `v` now, the forward barrier for stores into upvalue cells (they
    /// live outside the heap, so there's no object to send back).
    #[cold]
    #[inline(never)]
    pub fn mark_now(&mut self, v: Value) {
        self.marks.value(v);
    }

    // a marked table that gets written to has to be gone over again before
    // marking ends (once per cycle is enough, the last pass sees it as it is)
    #[cold]
    #[inline(never)]
    fn table_barrier(&mut self, r: TableRef) {
        let i = r.index as usize;
        let m = &mut self.marks;
        if m.tables.get(i) == Some(&true) && !flag(&mut m.again_tables, i) {
            m.again.push(Work::Table(r));
        }
    }

    #[cold]
    #[inline(never)]
    fn function_barrier(&mut self, r: FnRef) {
        let i = r.index as usize;
        let m = &mut self.marks;
        if m.functions.get(i) == Some(&true) && !flag(&mut m.again_functions, i) {
            m.again.push(Work::Function(r));
        }
    }
}

/// Makes room for a slot allocated mid-cycle in its mark vector. Marked if the
/// sweep's running (it mustn't free it), white while marking (it gets reached
/// like anything else, or it's garbage already).
#[inline]
fn born(marks: &mut Vec<bool>, index: u32, black: bool) {
    let i = index as usize;
    if marks.len() <= i {
        marks.resize(i + 1, false);
    }
    marks[i] = black;
}

/// Sets flag `i`, growing the vector if it has to. Returns what it was.
fn flag(v: &mut Vec<bool>, i: usize) -> bool {
    if v.len() <= i {
        v.resize(i + 1, false);
    }
    std::mem::replace(&mut v[i], true)
}

/// What a closure adds on top of `FUNCTION_BYTES`. Only its upvalues, the
/// constants are shared by every closure from the same chunk
fn closure_bytes(c: &LuaClosure) -> usize {
    c.upvalues.len() * 16
}

/// Something the collector has to keep alive (and everything it references).
#[derive(Clone, Debug)]
pub enum GcRoot {
    Value(Value),
    /// Code a call is still running after a hot reload took it out of its
    /// function's slot.
    Closure(Rc<LuaClosure>),
}

#[derive(Debug)]
enum Work {
    Table(TableRef),
    Function(FnRef),
    Thread(ThreadRef),
}

#[derive(Default, Debug)]
struct Marks {
    strings: Vec<bool>,
    tables: Vec<bool>,
    functions: Vec<bool>,
    userdata: Vec<bool>,
    threads: Vec<bool>,
    buffers: Vec<bool>,
    work: Vec<Work>,
    /// Weak tables reached this collection, to clear after marking.
    weak: Vec<TableRef>,
    /// Marked objects written to while marking ran (the gray-again list),
    /// gone over once more when it finishes.
    again: Vec<Work>,
    /// What's on `again` already, per kind.
    again_tables: Vec<bool>,
    again_functions: Vec<bool>,
    again_threads: Vec<bool>,
}

/// Values a weak table can lose. Strings, numbers and the rest aren't
/// objects with an identity, so they never get cleared.
fn collectable(v: Value) -> bool {
    matches!(
        v,
        Value::Table(_)
            | Value::Function(_)
            | Value::UserData(_)
            | Value::Thread(_)
            | Value::Buffer(_)
    )
}

impl Marks {
    /// Whether marking got to `v`. Values that aren't collectable always did.
    fn reached(&self, v: Value) -> bool {
        match v {
            Value::Table(t) => self.tables[t.index as usize],
            Value::Function(f) => self.functions[f.index as usize],
            Value::UserData(u) => self.userdata[u.index as usize],
            Value::Thread(t) => self.threads[t.index as usize],
            Value::Buffer(b) => self.buffers[b.index as usize],
            _ => true,
        }
    }

    fn push(&mut self, root: GcRoot, epoch: u64) {
        match root {
            GcRoot::Value(v) => self.value(v),
            GcRoot::Closure(c) => c.mark(epoch, self),
        }
    }

    fn value(&mut self, v: Value) {
        match v {
            Value::String(s) => self.strings[s.index as usize] = true,
            Value::Table(t) => {
                if !std::mem::replace(&mut self.tables[t.index as usize], true) {
                    self.work.push(Work::Table(t));
                }
            }
            Value::Function(f) => {
                if !std::mem::replace(&mut self.functions[f.index as usize], true) {
                    self.work.push(Work::Function(f));
                }
            }
            // userdata holds no script values (a host value inside it that
            // keeps something alive does it through a pin)
            Value::UserData(u) => self.userdata[u.index as usize] = true,
            Value::Thread(t) => {
                if !std::mem::replace(&mut self.threads[t.index as usize], true) {
                    self.work.push(Work::Thread(t));
                }
            }
            // bytes only
            Value::Buffer(b) => self.buffers[b.index as usize] = true,
            Value::Nil | Value::Bool(_) | Value::Number(_) | Value::Vector(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_and_long_strings_are_the_same_thing() {
        let mut heap = Heap::new();
        let long = "é".repeat(40);
        // around the longest that fits in a slot, characters cut in half too
        for n in 0..=long.len() {
            let bytes = &long.as_bytes()[..n];
            let r = heap.intern_bytes(bytes);
            assert_eq!(heap.bytes(r), bytes);
            assert_eq!(heap.text_bytes(r), (n % 2 == 0).then_some(bytes));
            assert_eq!(heap.text(r), std::str::from_utf8(bytes).ok());
            assert_eq!(heap.get(r), String::from_utf8_lossy(bytes));
            assert_eq!(heap.get_rc(r).as_deref(), heap.text(r));
            // every other one goes on as an `Rc`
            if n % 4 == 0 {
                assert_eq!(heap.share(r).as_deref(), heap.text(r));
                assert!(Rc::ptr_eq(
                    &heap.share(r).unwrap(),
                    &heap.get_rc(r).unwrap()
                ));
            }
            if let Ok(text) = std::str::from_utf8(bytes) {
                assert_eq!(heap.intern(text), r);
                assert_eq!(heap.intern_utf8(bytes), r);
            }
        }
        let whole = heap.intern(&long);
        for a in 0..6 {
            for b in a..long.len() {
                let piece = heap.intern_slice(whole, a, b);
                assert_eq!(heap.intern_bytes(&long.as_bytes()[a..b]), piece);
            }
        }
    }

    #[test]
    fn interning_dedupes() {
        let mut h = Heap::new();
        let a = h.intern("hello");
        let b = h.intern_owned(String::from("hello"));
        let c = h.intern("world");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(h.get(c), "world");
        assert_eq!(h.stats().strings, 2);
    }

    #[test]
    fn tables_from_reused_storage_start_empty() {
        let mut h = Heap::new();
        let keys: Vec<StrRef> = (0..8).map(|i| h.intern(&format!("k{i}"))).collect();
        let roots: Vec<_> = keys
            .iter()
            .map(|&k| GcRoot::Value(Value::String(k)))
            .collect();
        for round in 0..3 {
            for n in 0..=8 {
                let plain = h.new_table(0, n);
                let shaped = h.new_from_template(0, n, keys[..n].iter().copied());
                for t in [plain, shaped] {
                    assert!(h.table(t).is_empty(), "round {round}, {n} fields");
                    assert_eq!(h.table(t).next(Value::Nil).unwrap(), None);
                }
                assert_eq!(h.table(plain).bytes(), h.table(shaped).bytes());
                for &k in &keys {
                    for t in [plain, shaped] {
                        h.with_table(t, |t| t.set(Value::String(k), Value::Bool(true)))
                            .unwrap();
                    }
                }
            }
            h.collect(roots.iter().cloned());
            assert_eq!(h.stats().tables, 0);
        }
    }

    #[test]
    fn collect_frees_unreachable_and_keeps_reachable() {
        let mut h = Heap::new();
        let kept = h.intern("kept");
        let _gone = h.intern("gone");
        let t = h.alloc_table(Table::default());
        h.with_table(t, |tbl| {
            tbl.set(Value::Number(1.0), Value::String(kept)).unwrap()
        });
        let _garbage_table = h.alloc_table(Table::default());
        h.collect([GcRoot::Value(Value::Table(t))]);
        let s = h.stats();
        assert_eq!((s.strings, s.tables), (1, 1));
        assert_eq!(h.get(kept), "kept");
        // the freed string can be re-interned (new handle, same text)
        let again = h.intern("gone");
        assert_eq!(h.get(again), "gone");
    }

    #[test]
    fn environment_names_go_with_their_table() {
        let mut h = Heap::new();
        let kept = h.alloc_table(Table::default());
        let gone = h.alloc_table(Table::default());
        h.env_names.insert(kept, Rc::default());
        h.env_names.insert(gone, Rc::default());
        h.collect([GcRoot::Value(Value::Table(kept))]);
        assert_eq!(h.env_names.keys().collect::<Vec<_>>(), [&kept]);
        // one that shows up while marking
        h.start([GcRoot::Value(Value::Table(kept))]);
        let new = h.alloc_table(Table::default());
        h.env_names.insert(new, Rc::default());
        h.finish_mark([GcRoot::Value(Value::Table(new))]);
        assert_eq!(h.env_names.len(), 2);
    }

    #[test]
    fn environment_data_waits_for_the_collector() {
        let mut h = Heap::new();
        let kept = h.alloc_table(Table::default());
        let gone = h.alloc_table(Table::default());
        let data = Rc::new(1);
        h.env_data.insert(kept, Rc::new(2));
        h.env_data.insert(gone, data.clone());
        h.collect([GcRoot::Value(Value::Table(kept))]);
        assert_eq!(h.env_data.keys().collect::<Vec<_>>(), [&kept]);
        // out of the map, dropping it is up to the VM
        assert_eq!(h.dead_env_data.len(), 1);
        assert_eq!(Rc::strong_count(&data), 2);
    }

    #[test]
    #[should_panic(expected = "stale table handle")]
    fn stale_handles_are_caught() {
        let mut h = Heap::new();
        let t = h.alloc_table(Table::default());
        h.collect([]);
        let _reuse = h.alloc_table(Table::default());
        let _ = h.table(t);
    }

    #[test]
    fn cycles_are_collected() {
        let mut h = Heap::new();
        let a = h.alloc_table(Table::default());
        let b = h.alloc_table(Table::default());
        h.with_table(a, |t| t.set(Value::Number(1.0), Value::Table(b)).unwrap());
        h.with_table(b, |t| t.set(Value::Number(1.0), Value::Table(a)).unwrap());
        h.collect([]);
        assert_eq!(h.stats().tables, 0);
    }
}
