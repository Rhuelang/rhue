//! Lua tables: an array part for keys `1..=n` and an insertion-ordered hash
//! part for everything else.
//!
//! **Array part.** Holds keys `1..=array.len()`. Setting `n + 1` appends and
//! then pulls any following integer keys (`n + 2`, ...) over from the hash
//! part, so a table filled in order stays entirely in the array. Setting the
//! last element to nil pops it (and any nils before it), so the last element is
//! never nil and `#t` is just `array.len()`. Values that come all at once (a
//! constructor, `table.pack`, `table.move`) go in with the nils between them, so
//! `#{1, nil, 3}` is 3. If they end in nil, the array gets cut where Luau's `#`
//! would land and what's after that goes in the hash part.
//!
//! **Hash part.** A `HashPart`, insertion-ordered and indexable, so `next` can
//! resume from any key in O(1) (small parts are a vector searched linearly,
//! bigger ones an index map). Assigning nil to an existing key leaves a
//! tombstone instead of removing it. That keeps the traversal order stable, so
//! clearing fields while iterating with `next`/`pairs` works like Lua promises.
//! When a number moves to the array part, its tombstone gets a key nothing looks
//! up, so `next` can't mistake it for where the loop is.
//! Tombstones get compacted away when a *new* key is inserted (inserting during
//! traversal is undefined in Lua anyway).

use std::cell::Cell;

use crate::hashpart::{HashPart, Spare};

use crate::Value;
use crate::heap::{BufRef, FnRef, StrRef, TableRef, ThreadRef, UdRef};

/// A table key. Any value except nil and NaN, with numbers normalised so `-0`
/// and `0` are the same key.
// `PartialEq` is written out for speed but compares exactly what the derived
// one would, so it agrees with the derived `Hash`
#[allow(clippy::derived_hash_with_manual_eq)]
#[derive(Clone, Copy, Debug, Eq, Hash)]
pub enum Key {
    Bool(bool),
    Number(u64),
    String(StrRef),
    Table(TableRef),
    Function(FnRef),
    UserData(UdRef),
    Thread(ThreadRef),
    Buffer(BufRef),
    /// A vector, by its components' bits (`-0` as `0`).
    Vector([u32; 3]),
}

impl PartialEq for Key {
    /// String keys (fields) inline, the rest out of line. The derived
    /// comparison, once a variant held an array, slowed down table lookups and
    /// the interpreter around them.
    #[inline]
    fn eq(&self, other: &Key) -> bool {
        if std::mem::discriminant(self) != std::mem::discriminant(other) {
            return false;
        }
        match (self, other) {
            (Key::String(a), Key::String(b)) => a == b,
            _ => self.eq_other(other),
        }
    }
}

impl Key {
    #[inline(never)]
    fn eq_other(&self, other: &Key) -> bool {
        match (self, other) {
            (Key::Number(a), Key::Number(b)) => a == b,
            (Key::Bool(a), Key::Bool(b)) => a == b,
            (Key::Table(a), Key::Table(b)) => a == b,
            (Key::Function(a), Key::Function(b)) => a == b,
            (Key::UserData(a), Key::UserData(b)) => a == b,
            (Key::Thread(a), Key::Thread(b)) => a == b,
            (Key::Buffer(a), Key::Buffer(b)) => a == b,
            (Key::Vector(a), Key::Vector(b)) => a == b,
            _ => false,
        }
    }
}

impl Key {
    /// `Ok(None)` for nil (a lookup that can only miss), `Err` for NaN.
    #[inline]
    pub fn from_value(v: Value) -> Result<Option<Key>, KeyError> {
        Ok(Some(match v {
            Value::Nil => return Ok(None),
            Value::Bool(b) => Key::Bool(b),
            Value::Number(n) if n.is_nan() => return Err(KeyError::NaN),
            Value::Number(n) => Key::Number(if n == 0.0 {
                0f64.to_bits()
            } else {
                n.to_bits()
            }),
            Value::String(s) => Key::String(s),
            Value::Table(t) => Key::Table(t),
            Value::Function(f) => Key::Function(f),
            Value::UserData(u) => Key::UserData(u),
            Value::Thread(t) => Key::Thread(t),
            Value::Buffer(b) => Key::Buffer(b),
            Value::Vector(v) if v.iter().any(|c| c.is_nan()) => return Err(KeyError::NaN),
            Value::Vector(v) => Key::Vector(v.map(|c| if c == 0.0 { 0 } else { c.to_bits() })),
        }))
    }

    pub fn to_value(self) -> Value {
        match self {
            Key::Bool(b) => Value::Bool(b),
            Key::Number(bits) => Value::Number(f64::from_bits(bits)),
            Key::String(s) => Value::String(s),
            Key::Table(t) => Value::Table(t),
            Key::Function(f) => Value::Function(f),
            Key::UserData(u) => Value::UserData(u),
            Key::Thread(t) => Value::Thread(t),
            Key::Buffer(b) => Value::Buffer(b),
            Key::Vector(bits) => Value::Vector(bits.map(f32::from_bits)),
        }
    }
}

/// `next` got a key that isn't in the table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidKey;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyError {
    Nil,
    NaN,
    /// The table is frozen (`table.freeze`).
    Frozen,
}

impl KeyError {
    pub fn message(self) -> &'static str {
        match self {
            KeyError::Nil => "table index is nil",
            KeyError::NaN => "table index is NaN",
            KeyError::Frozen => "attempt to modify a readonly table",
        }
    }
}

#[cold]
#[inline(never)]
fn frozen() -> Result<(), KeyError> {
    Err(KeyError::Frozen)
}

/// `n` as an array index (1-based) if it's a positive integer.
#[expect(
    clippy::cast_possible_truncation,
    reason = "array indices are checked against the array's length first"
)]
#[inline]
fn array_index(v: Value) -> Option<usize> {
    match v {
        Value::Number(n)
            if n >= 1.0 && n <= (usize::MAX >> 1) as f64 && rhue_bytecode::is_integer(n) =>
        {
            Some(n as usize)
        }
        _ => None,
    }
}

/// Where `n` would be in the array part, if it's a whole number. Zero comes out
/// as a slot no array has.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a number that doesn't fit isn't equal to what it got cut to"
)]
#[inline]
fn slot_of(n: f64) -> Option<usize> {
    let i = n as u32;
    (f64::from(i) == n).then(|| (i as usize).wrapping_sub(1))
}

/// A border in a list that ends in nil, the same one Luau's binary search finds
/// when there's more than one.
fn border(array: &[Value]) -> usize {
    let (mut base, mut rest) = (0, array.len());
    while rest > 1 {
        let half = rest / 2;
        if !array[base + half].is_nil() {
            base += half;
        }
        rest -= half;
    }
    base + usize::from(array.get(base).is_some_and(|v| !v.is_nil()))
}

#[derive(Debug, Default, Clone)]
pub struct Table {
    array: Vec<Value>,
    hash: HashPart,
    tombstones: usize,
    /// The metatable set with `setmetatable`, if any.
    meta: Option<TableRef>,
    /// Set by `table.freeze`, every write fails from then on.
    frozen: bool,
    /// Where `__index` was the last time something looked, for metatables.
    /// Gets checked like an inline cache's hint.
    index_at: Cell<u8>,
}

/// What a metatable's `__mode` makes weak, see [`crate::Heap::weak_mode`].
pub const WEAK_KEYS: u8 = 1;
pub const WEAK_VALUES: u8 = 2;

/// Approximate heap bytes, for GC accounting.
pub const TABLE_BASE_BYTES: usize = 64;
const ARRAY_SLOT_BYTES: usize = 16;
const HASH_SLOT_BYTES: usize = 48;

/// How many empty slots `next` goes past for one instruction's worth of budget.
pub(crate) const SKIPS_PER_INSTRUCTION: usize = 32;

impl Table {
    pub fn with_capacity(array: usize, hash: usize) -> Self {
        Table {
            array: Vec::with_capacity(array),
            hash: HashPart::with_capacity(hash),
            tombstones: 0,
            meta: None,
            frozen: false,
            index_at: Cell::new(0),
        }
    }

    /// Makes room in a new table for `array` and `hash` entries, with storage
    /// from a collected table when there's some.
    #[inline]
    pub(crate) fn reserve(&mut self, array: usize, hash: usize, spare: &mut Spare) {
        if array != 0 {
            self.array = spare
                .take_array(array)
                .unwrap_or_else(|| Vec::with_capacity(array));
        }
        self.hash.reserve_new(hash, spare);
    }

    /// Sets up a new table the way a constructor's template (`DUPTABLE`) says:
    /// room for `array` and `hash` entries, with `keys` already there as
    /// tombstones (nil), in order. The keys have to be distinct.
    #[inline]
    pub(crate) fn shape(
        &mut self,
        array: usize,
        hash: usize,
        keys: impl ExactSizeIterator<Item = StrRef>,
        spare: &mut Spare,
    ) {
        self.reserve(array, hash.max(keys.len()), spare);
        self.tombstones = keys.len();
        self.hash.add_nil_keys(keys.map(Key::String));
    }

    /// Gives the storage back once the table's been collected.
    #[inline]
    pub(crate) fn recycle(&mut self, spare: &mut Spare) {
        spare.give(&mut self.hash);
        spare.give_array(&mut self.array);
    }

    /// Moves a full array part to a bigger spare one if `key` is about to go at
    /// its end. The sizes are the ones a `Vec` grows through, and with no spare
    /// it does that by itself.
    #[inline]
    pub(crate) fn grow_into(&mut self, key: Value, spare: &mut Spare) {
        let n = self.array.len();
        if n == self.array.capacity()
            && !self.frozen
            && array_index(key) == Some(n + 1)
            && let Some(mut bigger) = spare.take_array((n * 2).max(4))
        {
            bigger.append(&mut self.array);
            spare.give_array(&mut self.array);
            self.array = bigger;
        }
    }

    /// The metatable, if one is set.
    #[inline]
    pub fn meta(&self) -> Option<TableRef> {
        self.meta
    }

    pub fn set_meta(&mut self, meta: Option<TableRef>) {
        self.meta = meta;
    }

    /// Drops an entry whose key or value got collected, frozen or not.
    pub(crate) fn clear_dead(&mut self, key: Value) {
        let frozen = std::mem::replace(&mut self.frozen, false);
        let _ = self.set(key, Value::Nil);
        self.frozen = frozen;
    }

    /// Sets a key on a table even if it's frozen, for the VM adding to its own
    /// library tables.
    pub(crate) fn set_past_freeze(&mut self, key: Value, value: Value) -> Result<(), KeyError> {
        let frozen = std::mem::replace(&mut self.frozen, false);
        let out = self.set(key, value);
        self.frozen = frozen;
        out
    }

    /// Like [`Table::for_each_ref`], but gives each entry as a pair, the array
    /// part's keys as numbers.
    #[expect(
        clippy::cast_precision_loss,
        reason = "array indices are far below 2^53"
    )]
    pub(crate) fn for_each_entry(&self, mut f: impl FnMut(Value, Value)) {
        for (i, v) in self.array.iter().enumerate() {
            if *v != Value::Nil {
                f(Value::Number((i + 1) as f64), *v);
            }
        }
        for (k, v) in self.hash.iter() {
            if *v != Value::Nil {
                f(k.to_value(), *v);
            }
        }
    }

    /// Makes the table read-only for good (`table.freeze`).
    pub fn freeze(&mut self) {
        self.frozen = true;
    }

    pub fn is_frozen(&self) -> bool {
        self.frozen
    }

    /// A copy starts writable (`table.clone`).
    pub(crate) fn unfreeze_copy(&mut self) {
        self.frozen = false;
    }

    /// Removes every entry, keeping the metatable (`table.clear`).
    pub fn clear(&mut self) {
        let meta = self.meta;
        *self = Table::default();
        self.meta = meta;
    }

    pub fn bytes(&self) -> usize {
        TABLE_BASE_BYTES
            + self.array.capacity() * ARRAY_SLOT_BYTES
            + self.hash.capacity() * HASH_SLOT_BYTES
    }

    pub fn get(&self, key: Value) -> Value {
        if let Some(i) = array_index(key)
            && i <= self.array.len()
        {
            return self.array[i - 1];
        }
        match Key::from_value(key) {
            Ok(Some(k)) => self.hash.get(&k).copied().unwrap_or(Value::Nil),
            _ => Value::Nil,
        }
    }

    pub fn get_str(&self, key: StrRef) -> Value {
        self.hash
            .get(&Key::String(key))
            .copied()
            .unwrap_or(Value::Nil)
    }

    /// `t[key]` for a string key, trying the hash slot in `hint` first and
    /// updating it after a miss (see `rhue_bytecode::InlineCache`).
    #[inline]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "array indices are checked against the array's length first"
    )]
    pub fn get_str_hinted(&self, key: StrRef, hint: &Cell<u32>) -> Value {
        let k = Key::String(key);
        if let Some((found, v)) = self.hash.get_index(hint.get() as usize)
            && *found == k
        {
            return *v;
        }
        match self.hash.get_index_of(&k) {
            Some(i) => {
                hint.set(i as u32);
                *self.hash.get_index(i).expect("index just found").1
            }
            None => Value::Nil,
        }
    }

    /// The `__index` field (`name` is that string), remembering where it is.
    #[inline]
    pub(crate) fn index_field(&self, name: StrRef) -> Value {
        let k = Key::String(name);
        if let Some((found, v)) = self.hash.get_index(self.index_at.get().into())
            && *found == k
        {
            return *v;
        }
        let Some(i) = self.hash.get_index_of(&k) else {
            return Value::Nil;
        };
        if let Ok(at) = u8::try_from(i) {
            self.index_at.set(at);
        }
        *self.hash.get_index(i).expect("index just found").1
    }

    /// The value at `hint`, if that's where string key `key` is and it isn't
    /// nil. Only the cache hit in a small hash part, short enough to go right
    /// in the dispatch loop.
    #[inline]
    pub(crate) fn cached(&self, key: StrRef, hint: u32) -> Option<&Value> {
        if let HashPart::Small(v) = &self.hash
            && let Some((Key::String(found), v)) = v.get(hint as usize)
            && *found == key
            && !v.is_nil()
        {
            return Some(v);
        }
        None
    }

    /// Writes a value that isn't nil to the slot [`cached`](Self::cached) reads.
    /// `false` changes nothing and means use
    /// [`set_existing_str`](Self::set_existing_str).
    ///
    /// The slot can be nil if there's no metatable, that's a constructor
    /// filling in a new object.
    #[inline]
    pub(crate) fn set_cached(&mut self, key: StrRef, hint: u32, value: &Value) -> bool {
        if !self.frozen
            && let HashPart::Small(v) = &mut self.hash
            && let Some((Key::String(found), slot)) = v.get_mut(hint as usize)
            && *found == key
        {
            if slot.is_nil() {
                if self.meta.is_some() {
                    return false;
                }
                self.tombstones -= 1;
            }
            *slot = *value;
            return true;
        }
        false
    }

    /// What's at `n` in the array part, if there is something. Takes the number
    /// and hands out a reference so the loop doesn't copy a `Value` just to look
    /// at it.
    #[inline]
    pub(crate) fn element(&self, n: f64) -> Option<&Value> {
        self.array.get(slot_of(n)?).filter(|v| !v.is_nil())
    }

    /// The array slot a loop at `key` goes to next and what's in it, if there is
    /// something. `None` means use [`step`](Self::step).
    #[inline]
    pub(crate) fn element_after(&self, key: &Value) -> Option<(f64, &Value)> {
        let n = match *key {
            Value::Nil => 1.0,
            // 0 could be a key of its own
            Value::Number(n) if n >= 1.0 => n + 1.0,
            _ => return None,
        };
        Some((n, self.element(n)?))
    }

    /// Same for the hash part, when `key` is a string and still where `hint`
    /// says, or for the first step through a table that's all hash.
    #[inline]
    pub(crate) fn entry_after(&self, key: &Value, hint: &Cell<u32>) -> Option<(Value, &Value)> {
        let i = match *key {
            Value::Nil if self.array.is_empty() => 0,
            Value::String(s) => match self.hash.get_index(hint.get() as usize) {
                Some((Key::String(k), _)) if *k == s => hint.get() + 1,
                _ => return None,
            },
            _ => return None,
        };
        let (k, v) = self.hash.get_index(i as usize)?;
        if v.is_nil() {
            return None;
        }
        hint.set(i);
        Some((k.to_value(), v))
    }

    /// Writes `n` in the array part of a table with no metatable, or adds it at
    /// the end if there's room already, so the table counts as many bytes as
    /// before. `false` changes nothing and means use [`set`](Self::set).
    #[inline]
    pub(crate) fn set_element(&mut self, n: f64, value: &Value) -> bool {
        if self.frozen || self.meta.is_some() || value.is_nil() {
            return false;
        }
        let Some(i) = slot_of(n) else {
            return false;
        };
        if let Some(slot) = self.array.get_mut(i) {
            *slot = *value;
            return true;
        }
        if i == self.array.len() && i < self.array.capacity() && self.hash.len() == 0 {
            self.array.push(*value);
            return true;
        }
        false
    }

    /// `t[key] = value` for a string key that's already in the hash part (a
    /// tombstone counts), using and updating `hint`. Returns `false` and
    /// changes nothing when the key isn't there, then the caller does a full
    /// [`set`](Self::set), which might grow the table.
    ///
    /// With a metatable, a key whose value is nil counts as missing too
    /// (assigning it might have to go to `__newindex`).
    #[inline]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "array indices are checked against the array's length first"
    )]
    pub fn set_existing_str(&mut self, key: StrRef, value: Value, hint: &Cell<u32>) -> bool {
        if self.frozen {
            // `set` reports it
            return false;
        }
        let k = Key::String(key);
        let at = match self.hash.get_index(hint.get() as usize) {
            Some((found, _)) if *found == k => hint.get() as usize,
            _ => match self.hash.get_index_of(&k) {
                Some(i) => {
                    hint.set(i as u32);
                    i
                }
                None => return false,
            },
        };
        let has_meta = self.meta.is_some();
        let (_, slot) = self.hash.get_index_mut(at).expect("index just found");
        if has_meta && slot.is_nil() {
            return false;
        }
        match (slot.is_nil(), value.is_nil()) {
            (false, true) => self.tombstones += 1,
            (true, false) => self.tombstones -= 1,
            _ => {}
        }
        *slot = value;
        true
    }

    pub fn get_int(&self, i: usize) -> Value {
        if i >= 1 && i <= self.array.len() {
            self.array[i - 1]
        } else {
            self.get(Value::Number(i as f64))
        }
    }

    /// `t[key] = value`. Nil and NaN keys are errors (assigning nil to them is
    /// too, like Lua).
    #[inline]
    pub fn set(&mut self, key: Value, value: Value) -> Result<(), KeyError> {
        if self.frozen {
            return frozen();
        }
        if let Some(i) = array_index(key) {
            let n = self.array.len();
            if i <= n {
                self.array[i - 1] = value;
                if i == n && value.is_nil() {
                    while self.array.last() == Some(&Value::Nil) {
                        self.array.pop();
                    }
                }
                return Ok(());
            }
            if i == n + 1 && !value.is_nil() {
                // appending to a plain list, nothing in the hash to clean up
                if self.hash.len() == 0 {
                    self.array.push(value);
                    return Ok(());
                }
                // it might also be in the hash part (set before the array
                // reached it), drop that copy
                if let Some(k) = Key::from_value(key)?
                    && let Some(at) = self.hash.get_index_of(&k)
                    && !self.hash.retire(at).is_nil()
                {
                    self.tombstones += 1;
                }
                self.array.push(value);
                self.migrate_from_hash();
                return Ok(());
            }
        }
        let Some(k) = Key::from_value(key)? else {
            return Err(KeyError::Nil);
        };
        self.set_hash(k, value);
        Ok(())
    }

    fn set_hash(&mut self, k: Key, value: Value) {
        match self.hash.get_mut(&k) {
            Some(slot) => {
                match (slot.is_nil(), value.is_nil()) {
                    (false, true) => self.tombstones += 1,
                    (true, false) => self.tombstones -= 1,
                    _ => {}
                }
                *slot = value;
            }
            None if value.is_nil() => {}
            None => {
                if self.tombstones > 8 && self.tombstones * 2 > self.hash.len() {
                    self.hash.retain(|_, v| *v != Value::Nil);
                    self.tombstones = 0;
                }
                self.hash.insert_new(k, value);
            }
        }
    }

    /// `values` at `1..=n`, nils kept in place.
    pub fn from_list(values: Vec<Value>) -> Self {
        let mut t = Table {
            array: values,
            ..Table::default()
        };
        t.settle();
        t
    }

    /// `n` copies of `value` at `1..=n` (`table.create`).
    pub fn filled(n: usize, value: Value) -> Self {
        Self::filled_from(n, value, &mut Spare::default())
    }

    /// Same, with storage from a collected table when there's some.
    pub(crate) fn filled_from(n: usize, value: Value, spare: &mut Spare) -> Self {
        let mut t = Table::default();
        t.reserve(n, 0, spare);
        if !value.is_nil() {
            t.array.resize(n, value);
        }
        t
    }

    /// `t[at + i] = values[i]` for each value, raw and in order, like
    /// `table.move` does. The part that lands in the array is one copy, and
    /// values that carry on from its end stay in it, nils too.
    ///
    /// `more` means another run comes right after this one, so nils at the end
    /// have to stay until then.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "array indices are checked against the array's length first"
    )]
    pub fn set_run(&mut self, at: i64, values: &[Value], more: bool) -> Result<(), KeyError> {
        if self.frozen {
            return frozen();
        }
        let n = self.array.len();
        let inside = if at >= 1 && at as usize <= n {
            (n - at as usize + 1).min(values.len())
        } else {
            0
        };
        if inside > 0 {
            let start = at as usize - 1;
            self.array[start..start + inside].copy_from_slice(&values[..inside]);
        }
        // the copy reached the end, or the run starts right after it
        if at >= 1 && (at as usize).checked_add(inside) == Some(n + 1) {
            self.append(&values[inside..]);
            if !more {
                self.settle();
            }
            return Ok(());
        }
        for (i, &v) in values[inside..].iter().enumerate() {
            self.set(Value::Number((at + (inside + i) as i64) as f64), v)?;
        }
        Ok(())
    }

    /// Adds `values` at the end of the array part, nils too. Needs a
    /// [`settle`](Self::settle) after.
    fn append(&mut self, values: &[Value]) {
        if self.hash.len() != 0 {
            // some of the keys might be in the hash part already
            for i in 1..=values.len() {
                let key = Value::Number((self.array.len() + i) as f64);
                if let Ok(Some(k)) = Key::from_value(key)
                    && let Some(at) = self.hash.get_index_of(&k)
                    && !self.hash.retire(at).is_nil()
                {
                    self.tombstones += 1;
                }
            }
        }
        self.array.extend_from_slice(values);
    }

    /// Makes the array part end in something that isn't nil again. It gets cut
    /// at the border Luau's `#` would find in it.
    #[inline]
    fn settle(&mut self) {
        if self.array.last() == Some(&Value::Nil) {
            self.cut_at_border();
        }
        if self.hash.len() != 0 {
            self.migrate_from_hash();
        }
    }

    #[cold]
    #[inline(never)]
    fn cut_at_border(&mut self) {
        let end = border(&self.array);
        let rest: Vec<(usize, Value)> = (end..self.array.len())
            .map(|i| (i + 1, self.array[i]))
            .filter(|(_, v)| !v.is_nil())
            .collect();
        self.array.truncate(end);
        for (i, v) in rest {
            if let Ok(Some(k)) = Key::from_value(Value::Number(i as f64)) {
                self.set_hash(k, v);
            }
        }
    }

    /// `t[from..from + len]` (raw), from the array part when it's there.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "array indices are checked against the array's length first"
    )]
    pub fn get_run(&self, from: i64, len: usize) -> Vec<Value> {
        if from >= 1 && from as usize - 1 + len <= self.array.len() {
            return self.array[from as usize - 1..][..len].to_vec();
        }
        (0..len)
            .map(|i| self.get(Value::Number((from + i as i64) as f64)))
            .collect()
    }

    /// After the array grew, pull `n + 1`, `n + 2`, ... out of the hash.
    fn migrate_from_hash(&mut self) {
        loop {
            let next = Value::Number((self.array.len() + 1) as f64);
            let Ok(Some(k)) = Key::from_value(next) else {
                return;
            };
            let Some(at) = self.hash.get_index_of(&k) else {
                return;
            };
            if self.hash.get_index(at).is_none_or(|(_, v)| v.is_nil()) {
                return;
            }
            let moved = self.hash.retire(at);
            self.tombstones += 1;
            self.array.push(moved);
        }
    }

    /// `#t`: a border (`t[n] ~= nil` and `t[n + 1] == nil`, or 0).
    pub fn len(&self) -> usize {
        let n = self.array.len();
        if n == 0 {
            // keys can only sit in the hash part if `1` itself is missing
            return 0;
        }
        if self.array[n - 1] != Value::Nil {
            return n;
        }
        border(&self.array)
    }

    pub fn is_empty(&self) -> bool {
        self.array.iter().all(|v| *v == Value::Nil) && self.hash.values().all(|v| *v == Value::Nil)
    }

    /// Nothing in it, not even keys that got set to nil. When a loop finds it
    /// like that `table.clear` ran in the middle, so the loop's over.
    #[inline]
    pub(crate) fn is_cleared(&self) -> bool {
        self.array.is_empty() && self.hash.len() == 0
    }

    /// Lua's `next`: the entry after `key` (nil means the first), or `None` at
    /// the end. `Err` if `key` isn't in the table.
    pub fn next(&self, key: Value) -> Result<Option<(Value, Value)>, InvalidKey> {
        self.step(key, &Cell::new(0)).map(|(entry, _)| entry)
    }

    /// [`next`](Self::next), and how many empty slots it went past to get
    /// there. A table that got emptied can have a lot of them.
    #[inline]
    #[allow(clippy::type_complexity)]
    ///
    /// `hint` is where in the hash part the last step ended up, so a loop doesn't
    /// look its key up again every time. Any number is fine, it gets checked.
    pub(crate) fn step(
        &self,
        key: Value,
        hint: &Cell<u32>,
    ) -> Result<(Option<(Value, Value)>, usize), InvalidKey> {
        let mut skipped = 0;
        let mut start_hash = 0;
        let array_from = match key {
            Value::Nil => Some(0),
            k => match array_index(k) {
                Some(i) if i <= self.array.len() => Some(i),
                // setting the last element to nil shortens the array, so a loop
                // that clears as it goes can be past the end of it. keys from the
                // hash part stay there when they're cleared
                Some(i)
                    if i <= self.array.capacity()
                        && matches!(Key::from_value(k), Ok(Some(k)) if self.hash.get_index_of(&k).is_none()) =>
                {
                    Some(self.array.len())
                }
                _ => {
                    let Ok(Some(hk)) = Key::from_value(k) else {
                        return Err(InvalidKey);
                    };
                    let last = hint.get() as usize;
                    start_hash = match self.hash.get_index(last) {
                        Some((k, _)) if *k == hk => last + 1,
                        _ => self.hash.get_index_of(&hk).ok_or(InvalidKey)? + 1,
                    };
                    None
                }
            },
        };
        if let Some(from) = array_from {
            for (i, v) in self.array.iter().enumerate().skip(from) {
                if *v != Value::Nil {
                    return Ok((Some((Value::Number((i + 1) as f64), *v)), skipped));
                }
                skipped += 1;
            }
        }
        for i in start_hash..self.hash.len() {
            let (k, v) = self.hash.get_index(i).expect("index in range");
            if *v != Value::Nil {
                hint.set(u32::try_from(i).unwrap_or(u32::MAX));
                return Ok((Some((k.to_value(), *v)), skipped));
            }
            skipped += 1;
        }
        Ok((None, skipped))
    }

    /// Every value the table holds (keys and values), for the GC.
    pub fn for_each_ref(&self, mut f: impl FnMut(Value)) {
        if let Some(m) = self.meta {
            f(Value::Table(m));
        }
        for v in &self.array {
            f(*v);
        }
        for (k, v) in self.hash.iter() {
            if *v != Value::Nil {
                f(k.to_value());
                f(*v);
            }
        }
    }

    /// Appends at `#t + 1` (`table.insert(t, v)`).
    pub fn push(&mut self, value: Value) -> Result<(), KeyError> {
        let n = self.len();
        self.set(Value::Number((n + 1) as f64), value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::collections::HashMap;

    fn n(x: f64) -> Value {
        Value::Number(x)
    }

    #[test]
    fn sequential_inserts_stay_in_the_array() {
        let mut t = Table::default();
        for i in 1..=100 {
            t.set(n(i as f64), n(i as f64 * 10.0)).unwrap();
        }
        assert_eq!(t.array.len(), 100);
        assert_eq!(t.hash.len(), 0);
        assert_eq!(t.len(), 100);
        assert_eq!(t.get(n(42.0)), n(420.0));
    }

    #[test]
    fn out_of_order_inserts_migrate_into_the_array() {
        let mut t = Table::default();
        t.set(n(3.0), n(30.0)).unwrap();
        t.set(n(2.0), n(20.0)).unwrap();
        assert_eq!(t.len(), 0, "1 is missing");
        t.set(n(1.0), n(10.0)).unwrap();
        assert_eq!(t.array.len(), 3);
        assert_eq!(t.len(), 3);
    }

    #[test]
    fn runs_keep_their_nils() {
        let run = |vals: &[Option<f64>]| {
            let vals: Vec<Value> = vals.iter().map(|v| v.map_or(Value::Nil, n)).collect();
            let mut t = Table::default();
            t.set_run(1, &vals, false).unwrap();
            for (i, v) in vals.iter().enumerate() {
                assert_eq!(t.get(n(i as f64 + 1.0)), *v);
            }
            assert_ne!(t.array.last(), Some(&Value::Nil));
            t.len()
        };
        let (x, o) = (Some(1.0), None);
        assert_eq!(run(&[x, o, x]), 3);
        assert_eq!(run(&[o, o, x]), 3);
        assert_eq!(run(&[x, o, x, o]), 3);
        assert_eq!(run(&[x, o, x, o, o, o]), 1);
        assert_eq!(run(&[o, o]), 0);
    }

    #[test]
    fn a_run_takes_over_keys_from_the_hash() {
        let mut t = Table::default();
        for k in [2.0, 3.0, 5.0] {
            t.set(n(k), n(-k)).unwrap();
        }
        t.set_run(1, &[n(1.0), Value::Nil, n(3.0), n(4.0)], false)
            .unwrap();
        assert_eq!(t.get(n(2.0)), Value::Nil);
        assert_eq!(t.get(n(3.0)), n(3.0));
        assert_eq!(t.len(), 5, "5 was in the hash already");
    }

    #[test]
    fn negative_zero_and_zero_are_the_same_key() {
        let mut t = Table::default();
        t.set(n(0.0), n(1.0)).unwrap();
        assert_eq!(t.get(n(-0.0)), n(1.0));
    }

    #[test]
    fn nil_and_nan_keys() {
        let mut t = Table::default();
        assert_eq!(t.set(Value::Nil, n(1.0)), Err(KeyError::Nil));
        assert_eq!(t.set(n(f64::NAN), n(1.0)), Err(KeyError::NaN));
        assert_eq!(t.get(Value::Nil), Value::Nil);
    }

    #[test]
    fn clearing_during_traversal_is_safe() {
        let mut t = Table::default();
        for i in 0..20 {
            t.set(n(i as f64 + 0.5), n(1.0)).unwrap();
        }
        let mut key = Value::Nil;
        let mut seen = 0;
        while let Some((k, _)) = t.next(key).unwrap() {
            t.set(k, Value::Nil).unwrap();
            seen += 1;
            key = k;
        }
        assert_eq!(seen, 20);
        assert!(t.is_empty());
    }

    #[derive(Clone, Debug)]
    enum Op {
        Set(i8, Option<i8>),
        SetFloat(i8, Option<i8>),
        Run(i8, Vec<Option<i8>>),
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            (-3i8..40, prop::option::weighted(0.8, any::<i8>())).prop_map(|(k, v)| Op::Set(k, v)),
            (-3i8..40, prop::option::weighted(0.8, any::<i8>()))
                .prop_map(|(k, v)| Op::SetFloat(k, v)),
            (
                -3i8..40,
                prop::collection::vec(prop::option::weighted(0.6, any::<i8>()), 0..12)
            )
                .prop_map(|(k, v)| Op::Run(k, v)),
        ]
    }

    proptest! {
        /// The table acts like a plain map from keys to non-nil values: get
        /// agrees, `next` visits exactly the live entries once, and `#` is a
        /// valid border.
        #[test]
        fn behaves_like_a_map(ops in prop::collection::vec(op(), 0..200)) {
            let mut t = Table::default();
            let mut model: HashMap<u64, f64> = HashMap::new();
            for o in &ops {
                let (k, v) = match *o {
                    Op::Set(k, v) => (k as f64, v),
                    Op::SetFloat(k, v) => (k as f64 + 0.5, v),
                    Op::Run(at, ref vals) => {
                        let run: Vec<Value> =
                            vals.iter().map(|v| v.map_or(Value::Nil, |v| n(v as f64))).collect();
                        t.set_run(at.into(), &run, false).unwrap();
                        for (i, v) in vals.iter().enumerate() {
                            // `+ 0.0` so it's never -0
                            let bits = (at as f64 + i as f64 + 0.0).to_bits();
                            match v {
                                Some(v) => { model.insert(bits, *v as f64); }
                                None => { model.remove(&bits); }
                            }
                        }
                        continue;
                    }
                };
                let val = v.map_or(Value::Nil, |v| n(v as f64));
                t.set(n(k), val).unwrap();
                match v {
                    Some(v) => { model.insert(k.to_bits(), v as f64); }
                    None => { model.remove(&k.to_bits()); }
                }
            }
            for (&bits, &v) in &model {
                prop_assert_eq!(t.get(n(f64::from_bits(bits))), n(v));
            }
            let mut seen = HashMap::new();
            let mut key = Value::Nil;
            while let Some((k, v)) = t.next(key).unwrap() {
                let Value::Number(kn) = k else { panic!() };
                prop_assert!(seen.insert(kn.to_bits(), v).is_none(), "key visited twice");
                key = k;
            }
            prop_assert_eq!(seen.len(), model.len());
            // clearing on the way, `next` still gets to all the others
            for clears in [1, 2, 3] {
                let (mut t, mut key, mut steps) = (t.clone(), Value::Nil, 0);
                while let Some((k, _)) = t.next(key).unwrap() {
                    if steps % clears == 0 {
                        t.set(k, Value::Nil).unwrap();
                    }
                    steps += 1;
                    prop_assert!(steps <= model.len(), "went around again");
                    key = k;
                }
                prop_assert_eq!(steps, model.len());
            }
            let border = t.len();
            prop_assert!(border == 0 || model.contains_key(&(border as f64).to_bits()));
            prop_assert!(!model.contains_key(&((border + 1) as f64).to_bits()));
        }
    }
}
