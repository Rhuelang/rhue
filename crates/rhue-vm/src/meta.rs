//! Metatables: event names, metamethod lookup, and the slow paths of the
//! instructions they affect (indexing, assignment, arithmetic, comparison,
//! concatenation, length, calls).
//!
//! The dispatch loop handles the common cases inline and only comes here when a
//! value isn't something the instruction handles directly, or when a table
//! lookup misses on a table with a metatable.
//!
//! A Lua metamethod runs in the same dispatch loop as the instruction that
//! needs it, as a normal call frame right above the caller's registers
//! ([`Vm::meta_call`]). When it returns its result goes straight to the
//! instruction's destination register, or for `__eq`, `__lt` and `__le`,
//! decides the jump after the comparison. So metamethods cost about as much as
//! a call, nest as deep as calls, and can yield. Only `__iter`, `__tostring`
//! (and metamethods reached from natives) still run nested.

use std::cell::Cell;
use std::rc::Rc;

use smallvec::SmallVec;

use crate::coroutine::Pending;
use crate::heap::{Function, StrRef, TableRef};
use crate::stdlib::to_number;
use crate::{Frame, MAX_NATIVE_DEPTH, Rets, Thrown, Value, Vm, arith_values, compare};

/// Where a metamethod's result goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MetaDest {
    /// This absolute stack slot (the instruction's `R(A)`).
    Reg(usize),
    /// The same for `__len`, where it has to be a number.
    Len(usize),
    /// Its truth decides the comparison's jump. `true` is the instruction's
    /// expected result (`A`).
    Cond(bool),
    /// Nowhere (`__newindex`).
    Discard,
}
use rhue_bytecode::{ArithOp, Op};

/// How many `__index` / `__newindex` tables a lookup follows before giving up
/// (a cycle would loop forever otherwise).
const MAX_CHAIN: usize = 100;

/// The metamethods Rhue knows, in the order of [`EVENT_NAMES`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Event {
    Index,
    NewIndex,
    Call,
    Add,
    Sub,
    Mul,
    Div,
    IDiv,
    Mod,
    Pow,
    Unm,
    Concat,
    Len,
    Eq,
    Lt,
    Le,
    ToString,
    Metatable,
    Iter,
    Mode,
}

pub(crate) const EVENT_NAMES: [&str; 20] = [
    "__index",
    "__newindex",
    "__call",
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
    "__metatable",
    "__iter",
    "__mode",
];

impl Event {
    fn of_arith(op: ArithOp) -> Event {
        match op {
            ArithOp::Add => Event::Add,
            ArithOp::Sub => Event::Sub,
            ArithOp::Mul => Event::Mul,
            ArithOp::Div => Event::Div,
            ArithOp::IDiv => Event::IDiv,
            ArithOp::Mod => Event::Mod,
            ArithOp::Pow => Event::Pow,
        }
    }
}

/// The interned event names, rooted for the VM's lifetime.
pub(crate) struct Events([StrRef; EVENT_NAMES.len()]);

impl Events {
    pub(crate) fn intern(heap: &mut crate::Heap) -> Self {
        Events(EVENT_NAMES.map(|name| heap.intern(name)))
    }

    pub(crate) fn get(&self, e: Event) -> StrRef {
        self.0[e as usize]
    }

    pub(crate) fn all(&self) -> impl Iterator<Item = StrRef> + '_ {
        self.0.iter().copied()
    }
}

/// What `t[key]` finds through `meta`, `t`'s metatable, going through any
/// `__index` *tables* (classes and what they inherit from). `None` means take
/// the slow path, something in there isn't a table. `hint` ends up at the
/// key's position in the class that had it, so calling the same method again
/// doesn't search for it.
///
/// It's a free function so it only borrows the heap and the event names. Out
/// of line, inlining it makes every other instruction in the loop slower.
#[inline(never)]
pub(crate) fn class_lookup(
    heap: &crate::Heap,
    events: &Events,
    meta: TableRef,
    key: StrRef,
    hint: &Cell<u32>,
) -> Option<Value> {
    let mut meta = meta;
    for _ in 0..MAX_CHAIN {
        match heap.table(meta).index_field(events.get(Event::Index)) {
            Value::Table(class) => {
                let class = heap.table(class);
                let v = class.get_str_hinted(key, hint);
                if !v.is_nil() {
                    return Some(v);
                }
                match class.meta() {
                    Some(m) => meta = m,
                    None => return Some(Value::Nil),
                }
            }
            Value::Nil => return Some(Value::Nil),
            _ => return None,
        }
    }
    None
}

impl Vm {
    /// The metatable of `v`, a table's own or the shared one for strings.
    pub(crate) fn metatable_of(&self, v: Value) -> Option<TableRef> {
        match v {
            Value::Table(t) => self.heap.table(t).meta(),
            Value::String(_) => self.string_meta,
            Value::UserData(u) => self.ud_meta(u),
            _ => None,
        }
    }

    /// `v`'s metamethod for `e`, or nil.
    #[inline(always)]
    pub(crate) fn metamethod(&self, v: Value, e: Event) -> Value {
        // nearly always a table, the rest can stay out of line
        if let Value::Table(t) = v {
            return match self.heap.table(t).meta() {
                Some(m) => self.heap.table(m).get_str(self.events.get(e)),
                None => Value::Nil,
            };
        }
        self.metamethod_slow(v, e)
    }

    #[inline(never)]
    fn metamethod_slow(&self, v: Value, e: Event) -> Value {
        match self.metatable_of(v) {
            Some(m) => self.heap.table(m).get_str(self.events.get(e)),
            None => Value::Nil,
        }
    }

    /// Calls a metamethod nested, to the end (for `__iter` and `__tostring`).
    /// The frame gets parked so the collector and tracebacks see it, and the
    /// call nests like a native's (so it can't yield).
    pub(crate) fn call_meta(
        &mut self,
        f: &mut Frame,
        pc: usize,
        func: Value,
        args: &[Value],
    ) -> Result<Rets, Thrown> {
        if self.native_depth >= MAX_NATIVE_DEPTH {
            return Err(self.throw(f, pc, "metamethods nested too deeply".into()));
        }
        self.park(f);
        self.native_depth += 1;
        let result = self.call_top_thrown(func, args);
        self.native_depth -= 1;
        self.unpark(f);
        result
    }

    fn call_meta1(
        &mut self,
        f: &mut Frame,
        pc: usize,
        func: Value,
        args: &[Value],
    ) -> Result<Value, Thrown> {
        Ok(self
            .call_meta(f, pc, func, args)?
            .first()
            .copied()
            .unwrap_or(Value::Nil))
    }

    /// Calls metamethod `h` for the instruction at `pc` in this dispatch loop.
    /// A Lua function gets a frame right above `f`'s registers (and becomes
    /// `f`, the caller waits in `frames`), which delivers its first result to
    /// `dest` when it returns. Anything else (a native, a callable table) runs
    /// now and its result gets delivered right away.
    #[expect(clippy::cast_possible_truncation, reason = "registers are a byte")]
    pub(crate) fn meta_call(
        &mut self,
        f: &mut Frame,
        pc: usize,
        h: Value,
        args: &[Value],
        dest: MetaDest,
    ) -> Result<(), Thrown> {
        if self.budget == 0 {
            self.charge_slow(f, pc, 1)?;
        } else {
            self.budget -= 1;
        }
        let slot = f.base() + f.proto().max_stack as usize;
        let n = args.len();
        if !self.ensure_stack(slot + 1 + n) {
            return Err(self.throw(f, pc, "stack overflow".into()));
        }
        // one by one, that's quicker than a `memcpy` this small
        let window = &mut self.stack[slot..slot + 1 + n];
        window[0] = h;
        for (to, v) in window[1..].iter_mut().zip(args) {
            *to = *v;
        }
        // the way `CALL` starts a function, and `RETURN` hands the result
        // over. it goes right where the instruction wants it
        if let Value::Function(callee) = h
            && let Function::Lua(cl) = self.heap.function(callee)
            && !cl.proto.is_vararg
            && let Some(spare) = self.frames.next()
        {
            if !Rc::ptr_eq(&spare.cl, cl) {
                crate::frames::set_closure(spare, cl);
            }
            let want = u32::from(dest != MetaDest::Discard);
            if !self.push_plain_here(f, callee, slot, n, want) {
                return Err(self.throw(f, pc, "stack overflow".into()));
            }
            match dest {
                MetaDest::Reg(r) => f.ret_to = r as u32,
                MetaDest::Len(r) => {
                    f.ret_to = r as u32;
                    f.after = crate::After::Len;
                    f.plain = false;
                }
                MetaDest::Cond(expect) => {
                    f.after = crate::After::Cond(expect);
                    f.plain = false;
                }
                MetaDest::Discard => {}
            }
            return Ok(());
        }
        let frames = self.frames.len();
        let want = if dest == MetaDest::Discard { 0 } else { 1 };
        let mut top = 0;
        if let Err(t) = self.call(f, pc, slot, n, Some(want), &mut top, false) {
            // a `wrap` function whose coroutine paused, it delivers later
            if t.yielding()
                && let Some(Pending::Inside(_)) = self.yield_dest
                && let Some(inside) = &mut self.heap.thread_mut(self.current).inside
            {
                inside.meta = Some(dest);
            }
            return Err(t);
        }
        if self.frames.len() > frames {
            // a native's `call_then` frame, the continuation delivers
            if f.after == crate::After::Then {
                self.then_for_meta(dest);
                return Ok(());
            }
            // `f` is the metamethod's frame now
            match dest {
                MetaDest::Reg(r) => f.ret_to = r as u32,
                MetaDest::Len(r) => {
                    f.ret_to = r as u32;
                    f.after = crate::After::Len;
                }
                MetaDest::Cond(expect) => f.after = crate::After::Cond(expect),
                MetaDest::Discard => {}
            }
            return Ok(());
        }
        let v = self.stack[slot];
        match dest {
            MetaDest::Reg(r) => self.stack[r] = v,
            MetaDest::Len(r) => {
                self.stack[r] = v;
                self.finish_len(f, r)?;
            }
            MetaDest::Cond(expect) => self.finish_cond(f, v.is_truthy(), expect)?,
            MetaDest::Discard => {}
        }
        Ok(())
    }

    /// `obj[key]` with `__index`, for `GETTABLE`, `GETFIELD` and `SELF`. The
    /// value goes to `dest` (now, or when an `__index` function returns).
    /// `missed` is whether the caller looked in `obj` (a table) already and
    /// didn't find anything.
    #[inline(never)]
    pub(crate) fn index_meta(
        &mut self,
        f: &mut Frame,
        pc: usize,
        obj: Value,
        key: Value,
        dest: usize,
        missed: bool,
    ) -> Result<(), Thrown> {
        let found = |vm: &mut Vm, v: Value| {
            vm.stack[dest] = v;
            Ok(())
        };
        let mut obj = obj;
        let mut missed = missed;
        for _ in 0..MAX_CHAIN {
            let handler = match obj {
                Value::Table(t) => {
                    let table = self.heap.table(t);
                    if !std::mem::take(&mut missed) {
                        let v = table.get(key);
                        if !v.is_nil() {
                            return found(self, v);
                        }
                    }
                    match table.meta() {
                        Some(m) => self
                            .heap
                            .table(m)
                            .index_field(self.events.get(Event::Index)),
                        None => return found(self, Value::Nil),
                    }
                }
                Value::UserData(u) => {
                    let v = self.ud_member(f, pc, u, key)?;
                    return found(self, v);
                }
                Value::Vector(c) => match crate::vector_component(c, key, &self.heap) {
                    Some(n) => return found(self, Value::Number(n)),
                    None => {
                        let v = self.vector_member(f, pc, c, key)?;
                        return found(self, v);
                    }
                },
                Value::String(_) => {
                    let v = self.index(obj, key).map_err(|m| self.throw(f, pc, m))?;
                    return found(self, v);
                }
                other => {
                    let m = format!(
                        "attempt to index {} with {}",
                        other.type_name(),
                        self.describe_key(key)
                    );
                    return Err(self.throw(f, pc, m));
                }
            };
            match handler {
                Value::Nil => return found(self, Value::Nil),
                Value::Function(_) => {
                    return self.meta_call(f, pc, handler, &[obj, key], MetaDest::Reg(dest));
                }
                next => obj = next,
            }
        }
        Err(self.throw(f, pc, "'__index' chain too long; possible loop".into()))
    }

    /// `obj[key] = value` with `__newindex`.
    #[inline(never)]
    pub(crate) fn newindex_meta(
        &mut self,
        f: &mut Frame,
        pc: usize,
        obj: Value,
        key: Value,
        value: Value,
    ) -> Result<(), Thrown> {
        let mut obj = obj;
        for _ in 0..MAX_CHAIN {
            let handler = match obj {
                Value::Table(t) => {
                    let table = self.heap.table(t);
                    match table.meta() {
                        Some(m) if table.get(key) == Value::Nil => {
                            self.heap.table(m).get_str(self.events.get(Event::NewIndex))
                        }
                        _ => Value::Nil,
                    }
                }
                Value::UserData(u) => return self.ud_assign(f, pc, u, key, value),
                _ => Value::Nil,
            };
            match handler {
                Value::Nil => {
                    return self
                        .set_index(obj, key, value)
                        .map_err(|m| self.throw(f, pc, m));
                }
                Value::Function(_) => {
                    return self.meta_call(f, pc, handler, &[obj, key, value], MetaDest::Discard);
                }
                next => obj = next,
            }
        }
        Err(self.throw(f, pc, "'__newindex' chain too long; possible loop".into()))
    }

    /// The first of `a`'s and `b`'s metamethods for `e`.
    fn binary_metamethod(&self, a: Value, b: Value, e: Event) -> Value {
        match self.metamethod(a, e) {
            Value::Nil => self.metamethod(b, e),
            h => h,
        }
    }

    /// Arithmetic that isn't on two numbers: `__add` and friends, or the error.
    #[inline(never)]
    pub(crate) fn arith_meta(
        &mut self,
        f: &mut Frame,
        pc: usize,
        op: ArithOp,
        (l, r): (Value, Value),
        dest: usize,
    ) -> Result<(), Thrown> {
        match self.binary_metamethod(l, r, Event::of_arith(op)) {
            Value::Nil => match arith_values(op, l, r).or_else(|m| self.arith_text(op, l, r, m)) {
                Ok(v) => {
                    self.stack[dest] = v;
                    Ok(())
                }
                Err(m) => Err(self.throw(f, pc, m)),
            },
            h => self.meta_call(f, pc, h, &[l, r], MetaDest::Reg(dest)),
        }
    }

    /// Arithmetic where a side is a string with a number in it, or `message` if
    /// it still doesn't work out.
    #[cold]
    fn arith_text(
        &self,
        op: ArithOp,
        l: Value,
        r: Value,
        message: String,
    ) -> Result<Value, String> {
        let read = |v| match v {
            Value::String(_) => to_number(&self.heap, v).map(Value::Number),
            v => Some(v),
        };
        match (read(l), read(r)) {
            (Some(a), Some(b)) => arith_values(op, a, b).map_err(|_| message),
            _ => Err(message),
        }
    }

    /// Turns the start, limit and step of a `for` (in registers from `at`) into
    /// numbers, or the error if one isn't.
    #[cold]
    #[inline(never)]
    pub(crate) fn for_text(&mut self, f: &mut Frame, pc: usize, at: usize) -> Result<(), Thrown> {
        for (i, what) in ["initial value", "limit", "step"].into_iter().enumerate() {
            let v = self.stack[at + i];
            let Some(n) = to_number(&self.heap, v) else {
                let m = format!(
                    "invalid 'for' {what} (number expected, got {})",
                    v.type_name()
                );
                return Err(self.throw(f, pc, m));
            };
            self.stack[at + i] = Value::Number(n);
        }
        Ok(())
    }

    #[inline(never)]
    pub(crate) fn unm_meta(
        &mut self,
        f: &mut Frame,
        pc: usize,
        v: Value,
        dest: usize,
    ) -> Result<(), Thrown> {
        if let Value::Vector(c) = v {
            self.stack[dest] = Value::Vector(c.map(|x| -x));
            return Ok(());
        }
        match self.metamethod(v, Event::Unm) {
            Value::Nil => {
                if let Some(n) = to_number(&self.heap, v) {
                    self.stack[dest] = Value::Number(-n);
                    return Ok(());
                }
                let m = format!("attempt to perform arithmetic (unm) on {}", v.type_name());
                Err(self.throw(f, pc, m))
            }
            h => self.meta_call(f, pc, h, &[v, v], MetaDest::Reg(dest)),
        }
    }

    #[inline(never)]
    pub(crate) fn concat_meta(
        &mut self,
        f: &mut Frame,
        pc: usize,
        (l, r): (Value, Value),
        dest: usize,
    ) -> Result<(), Thrown> {
        match self.binary_metamethod(l, r, Event::Concat) {
            Value::Nil => {
                let m = format!(
                    "attempt to concatenate {} with {}",
                    l.type_name(),
                    r.type_name()
                );
                Err(self.throw(f, pc, m))
            }
            h => self.meta_call(f, pc, h, &[l, r], MetaDest::Reg(dest)),
        }
    }

    #[inline(never)]
    pub(crate) fn len_meta(
        &mut self,
        f: &mut Frame,
        pc: usize,
        v: Value,
        dest: usize,
    ) -> Result<(), Thrown> {
        match (self.metamethod(v, Event::Len), v) {
            (Value::Nil, Value::Table(t)) => {
                self.stack[dest] = Value::Number(self.heap.table(t).len() as f64);
                Ok(())
            }
            (Value::Nil, _) => {
                let m = format!("attempt to get length of a {} value", v.type_name());
                Err(self.throw(f, pc, m))
            }
            (h, _) => self.meta_call(f, pc, h, &[v], MetaDest::Len(dest)),
        }
    }

    /// Checks what a `__len` put in `slot`, `f` is past the instruction.
    pub(crate) fn finish_len(&mut self, f: &mut Frame, slot: usize) -> Result<(), Thrown> {
        if let Value::Number(_) = self.stack[slot] {
            return Ok(());
        }
        let pc = f.pc().saturating_sub(1);
        Err(self.throw(f, pc, "'__len' must return a number".into()))
    }

    /// `l == r` for two values that aren't raw-equal (`expect` is the
    /// instruction's `A`). `__eq` only applies when both are tables, or both
    /// host objects. Two tables have to agree on it, like in Luau. Host classes
    /// don't, one can have an `==` for another.
    #[inline(never)]
    pub(crate) fn eq_meta(
        &mut self,
        f: &mut Frame,
        pc: usize,
        (l, r): (Value, Value),
        expect: bool,
    ) -> Result<(), Thrown> {
        let h = match (l, r) {
            (Value::Table(_), Value::Table(_)) => {
                let h = self.metamethod(l, Event::Eq);
                if h == self.metamethod(r, Event::Eq) {
                    h
                } else {
                    Value::Nil
                }
            }
            (Value::UserData(_), Value::UserData(_)) => self.binary_metamethod(l, r, Event::Eq),
            _ => Value::Nil,
        };
        match h {
            Value::Nil => self.finish_cond(f, false, expect),
            h => self.meta_call(f, pc, h, &[l, r], MetaDest::Cond(expect)),
        }
    }

    /// `l < r` or `l <= r` beyond numbers and strings: `__lt` / `__le`.
    #[inline(never)]
    pub(crate) fn compare_meta(
        &mut self,
        f: &mut Frame,
        pc: usize,
        op: Op,
        (l, r): (Value, Value),
        expect: bool,
    ) -> Result<(), Thrown> {
        let event = if op == Op::Lt { Event::Lt } else { Event::Le };
        match self.binary_metamethod(l, r, event) {
            Value::Nil => match self.shared_lt(l, r) {
                // `l <= r` is `not (r < l)`
                Some(lt) if op == Op::Le => {
                    self.meta_call(f, pc, lt, &[r, l], MetaDest::Cond(!expect))
                }
                _ => match compare(op, l, r, &self.heap) {
                    Ok(b) => self.finish_cond(f, b, expect),
                    Err(m) => Err(self.throw(f, pc, m)),
                },
            },
            h => self.meta_call(f, pc, h, &[l, r], MetaDest::Cond(expect)),
        }
    }

    /// The `__lt` both of them have, if it's the same one. Luau only sorts and
    /// does `<=` with it then.
    pub(crate) fn shared_lt(&self, a: Value, b: Value) -> Option<Value> {
        let lt = self.metamethod(a, Event::Lt);
        (lt != Value::Nil && lt == self.metamethod(b, Event::Lt)).then_some(lt)
    }

    /// Makes the value at `slot` callable. If it isn't a function its `__call`
    /// takes its place and it becomes the first argument. Returns the new
    /// argument count. The `__call` has to be a function itself, like Luau's.
    pub(crate) fn resolve_call(&mut self, slot: usize, nargs: usize) -> Result<usize, String> {
        let callee = self.stack[slot];
        if let Value::Function(_) = callee {
            return Ok(nargs);
        }
        let handler = self.metamethod(callee, Event::Call);
        if !matches!(handler, Value::Function(_)) {
            return Err(format!("attempt to call a {} value", callee.type_name()));
        }
        if !self.ensure_stack(slot + nargs + 2) {
            return Err("stack overflow".into());
        }
        self.stack.copy_within(slot..slot + 1 + nargs, slot + 1);
        self.stack[slot] = handler;
        Ok(nargs + 1)
    }

    /// For `for k, v in obj`: if `obj` has `__iter`, its results (iterator,
    /// state, control) replace the three loop slots at `a`.
    pub(crate) fn iter_meta(&mut self, f: &mut Frame, pc: usize, a: usize) -> Result<bool, Thrown> {
        let obj = self.stack[a];
        let handler = self.metamethod(obj, Event::Iter);
        if handler == Value::Nil {
            return Ok(false);
        }
        let results = self.call_meta(f, pc, handler, &[obj])?;
        for i in 0..3 {
            self.stack[a + i] = results.get(i).copied().unwrap_or(Value::Nil);
        }
        if !matches!(self.stack[a], Value::Function(_)) {
            let m = format!(
                "'__iter' must return a function, got {}",
                self.stack[a].type_name()
            );
            return Err(self.throw(f, pc, m));
        }
        Ok(true)
    }

    /// `INTERP` when a piece might have `__tostring`, or isn't UTF-8.
    pub(crate) fn interp_meta(
        &mut self,
        f: &mut Frame,
        pc: usize,
        from: usize,
        count: usize,
    ) -> Result<Value, Thrown> {
        let mut out = Vec::new();
        for i in 0..count {
            let v = self.stack[from + i];
            if let Value::String(s) = v {
                out.extend_from_slice(self.heap.bytes(s));
                continue;
            }
            let handler = match v {
                Value::Table(_) | Value::UserData(_) => self.metamethod(v, Event::ToString),
                _ => Value::Nil,
            };
            if handler == Value::Nil {
                out.extend_from_slice(self.display(v).as_bytes());
                continue;
            }
            match self.call_meta1(f, pc, handler, &[v])? {
                Value::String(s) => {
                    // each piece can be big, so check as it grows
                    let bytes = self.heap.bytes(s);
                    if self.heap.would_exceed(out.len() + bytes.len()) {
                        return Err(self.out_of_memory(f, pc));
                    }
                    out.extend_from_slice(bytes);
                }
                Value::Number(n) => {
                    out.extend_from_slice(rhue_bytecode::format_number(n).as_bytes());
                }
                _ => {
                    return Err(self.throw(f, pc, "'__tostring' must return a string".into()));
                }
            }
        }
        self.spend_bytes(out.len());
        Ok(Value::String(self.heap.intern_bytes(&out)))
    }

    /// `tostring(v)` with `__tostring`, for natives (`tostring`, `print`).
    pub(crate) fn tostring_meta(&mut self, v: Value) -> Result<Option<Value>, crate::NativeError> {
        let handler = match v {
            Value::Table(_) | Value::UserData(_) => self.metamethod(v, Event::ToString),
            _ => Value::Nil,
        };
        if handler == Value::Nil {
            return Ok(None);
        }
        let results: SmallVec<[Value; 3]> = self
            .call_top_thrown(handler, &[v])
            .map_err(|t| crate::NativeError::Rethrow(Box::new(crate::Rethrown(t))))?;
        match results.first() {
            Some(s @ Value::String(_)) => Ok(Some(*s)),
            Some(&Value::Number(n)) => Ok(Some(Value::String(
                self.heap.intern(&rhue_bytecode::format_number(n)),
            ))),
            _ => Err(crate::NativeError::Message(
                "'__tostring' must return a string".into(),
            )),
        }
    }
}
