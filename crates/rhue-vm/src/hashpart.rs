//! A table's hash part, insertion-ordered and indexable by position.
//!
//! Most tables with string keys are small (objects with a handful of fields),
//! and for those hashing costs more than it saves. Up to [`SMALL_MAX`] entries
//! live in a plain vector searched linearly, one more and the part turns into
//! an [`FxIndexMap`]. Both keep insertion order and give every entry a stable
//! position, which `next` and the VM's inline caches rely on (a position only
//! changes when the table compacts its tombstones).

use crate::Value;
use crate::hash::FxIndexMap;
use crate::table::Key;

/// The most entries kept in the linear form.
pub const SMALL_MAX: usize = 8;

#[derive(Debug, Clone)]
pub enum HashPart {
    Small(Vec<(Key, Value)>),
    Large(FxIndexMap<Key, Value>),
}

/// How many entries the kept parts of each size have between them, about 2 MB if
/// every size is full.
const SPARE_ENTRIES: usize = 8192;

/// The longest array part that gets kept.
const ARRAY_MAX: usize = 128;

/// How many values the kept arrays have room for between them, 2 MB of them.
const SPARE_VALUES: usize = 131_072;

/// Storage of small tables that got collected, for new ones to use. Scripts
/// that make lots of small objects and arrays would spend a good part of their
/// time in `malloc` and `free` otherwise.
#[derive(Debug)]
pub struct Spare {
    /// By capacity, starting at 1.
    hashes: [Vec<Vec<(Key, Value)>>; SMALL_MAX],
    /// Same.
    arrays: [Vec<Vec<Value>>; ARRAY_MAX],
    /// How many values `arrays` has room for.
    values: usize,
}

impl Default for Spare {
    fn default() -> Self {
        Spare {
            hashes: Default::default(),
            arrays: [const { Vec::new() }; ARRAY_MAX],
            values: 0,
        }
    }
}

impl Spare {
    /// An empty vector with room for `capacity` entries (up to `SMALL_MAX`).
    #[inline]
    fn take(&mut self, capacity: usize) -> Vec<(Key, Value)> {
        capacity
            .checked_sub(1)
            .and_then(|i| self.hashes[i].pop())
            .unwrap_or_else(|| Vec::with_capacity(capacity))
    }

    /// Keeps `part`'s storage if it's a small one and there's room.
    #[inline]
    pub fn give(&mut self, part: &mut HashPart) {
        if let HashPart::Small(v) = part
            && let Some(kept) = v
                .capacity()
                .checked_sub(1)
                .and_then(|i| self.hashes.get_mut(i))
            && kept.len() < SPARE_ENTRIES / v.capacity()
        {
            let mut v = std::mem::take(v);
            v.clear();
            kept.push(v);
        }
    }

    /// An empty array part with room for exactly `capacity` values, if there's
    /// one.
    #[inline]
    pub fn take_array(&mut self, capacity: usize) -> Option<Vec<Value>> {
        let array = self.arrays.get_mut(capacity.checked_sub(1)?)?.pop()?;
        self.values -= capacity;
        Some(array)
    }

    /// Keeps `array`'s storage if it's a small one and there's room.
    #[inline]
    pub fn give_array(&mut self, array: &mut Vec<Value>) {
        if let Some(kept) = array
            .capacity()
            .checked_sub(1)
            .and_then(|i| self.arrays.get_mut(i))
            && self.values + array.capacity() <= SPARE_VALUES
        {
            self.values += array.capacity();
            let mut array = std::mem::take(array);
            array.clear();
            kept.push(array);
        }
    }

    /// How many arrays with room for `capacity` values are kept, and how many
    /// values all of them have room for.
    #[cfg(test)]
    pub fn arrays(&self, capacity: usize) -> (usize, usize) {
        (self.arrays[capacity - 1].len(), self.values)
    }
}

impl Default for HashPart {
    fn default() -> Self {
        HashPart::Small(Vec::new())
    }
}

impl HashPart {
    pub fn with_capacity(n: usize) -> Self {
        if n <= SMALL_MAX {
            HashPart::Small(Vec::with_capacity(n))
        } else {
            HashPart::Large(FxIndexMap::with_capacity_and_hasher(n, Default::default()))
        }
    }

    pub fn len(&self) -> usize {
        match self {
            HashPart::Small(v) => v.len(),
            HashPart::Large(m) => m.len(),
        }
    }

    pub fn capacity(&self) -> usize {
        match self {
            HashPart::Small(v) => v.capacity(),
            HashPart::Large(m) => m.capacity(),
        }
    }

    #[inline]
    pub fn get_index_of(&self, k: &Key) -> Option<usize> {
        match self {
            HashPart::Small(v) => v.iter().position(|(key, _)| key == k),
            HashPart::Large(m) => m.get_index_of(k),
        }
    }

    #[inline]
    pub fn get(&self, k: &Key) -> Option<&Value> {
        match self {
            HashPart::Small(v) => v.iter().find(|(key, _)| key == k).map(|(_, v)| v),
            HashPart::Large(m) => m.get(k),
        }
    }

    #[inline]
    pub fn get_mut(&mut self, k: &Key) -> Option<&mut Value> {
        match self {
            HashPart::Small(v) => v.iter_mut().find(|(key, _)| key == k).map(|(_, v)| v),
            HashPart::Large(m) => m.get_mut(k),
        }
    }

    /// The entry at position `i`.
    #[inline]
    pub fn get_index(&self, i: usize) -> Option<(&Key, &Value)> {
        match self {
            HashPart::Small(v) => v.get(i).map(|(k, v)| (k, v)),
            HashPart::Large(m) => m.get_index(i),
        }
    }

    #[inline]
    pub fn get_index_mut(&mut self, i: usize) -> Option<(&Key, &mut Value)> {
        match self {
            HashPart::Small(v) => v.get_mut(i).map(|(k, v)| (&*k, v)),
            HashPart::Large(m) => m.get_index_mut(i),
        }
    }

    /// Makes room for `capacity` entries in a new part, with storage from
    /// `spare` when there's some.
    #[inline]
    pub fn reserve_new(&mut self, capacity: usize, spare: &mut Spare) {
        match self {
            HashPart::Small(v) if capacity <= SMALL_MAX => *v = spare.take(capacity),
            _ => *self = HashPart::with_capacity(capacity),
        }
    }

    /// Adds `keys` (all different, and none of them here yet) with nil values,
    /// where there's room for them already.
    #[inline]
    pub fn add_nil_keys(&mut self, keys: impl Iterator<Item = Key>) {
        let entries = keys.map(|k| (k, Value::Nil));
        match self {
            HashPart::Small(v) => v.extend(entries),
            HashPart::Large(m) => m.extend(entries),
        }
    }

    /// Adds a key that isn't there yet, at the end.
    pub fn insert_new(&mut self, k: Key, value: Value) {
        match self {
            HashPart::Small(v) if v.len() < SMALL_MAX => v.push((k, value)),
            HashPart::Small(v) => {
                let mut m = FxIndexMap::with_capacity_and_hasher(v.len() * 2, Default::default());
                m.extend(v.drain(..));
                m.insert(k, value);
                *self = HashPart::Large(m);
            }
            HashPart::Large(m) => {
                m.insert(k, value);
            }
        }
    }

    /// Takes the value at position `i` and leaves a tombstone no key finds.
    /// Every other entry stays where it is.
    pub fn retire(&mut self, i: usize) -> Value {
        // NaN can't be a key, and with the position in it no two are the same
        let gone = Key::Number(f64::NAN.to_bits() | i as u64);
        match self {
            HashPart::Small(v) => std::mem::replace(&mut v[i], (gone, Value::Nil)).1,
            HashPart::Large(m) => {
                let v = std::mem::replace(&mut m[i], Value::Nil);
                let replaced = m.replace_index(i, gone);
                debug_assert!(replaced.is_ok(), "positions are unique");
                v
            }
        }
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&Key, &Value) -> bool) {
        match self {
            HashPart::Small(v) => v.retain(|(k, v)| keep(k, v)),
            HashPart::Large(m) => m.retain(|k, v| keep(k, v)),
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (&Key, &Value)> {
        (0..self.len()).map(|i| self.get_index(i).expect("index in range"))
    }

    pub fn values(&self) -> impl Iterator<Item = &Value> {
        self.iter().map(|(_, v)| v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(n: u64) -> Key {
        Key::Number((n as f64).to_bits())
    }

    #[test]
    #[expect(clippy::cast_possible_truncation, reason = "test indices are small")]
    fn growing_past_the_small_limit_keeps_order_and_positions() {
        let mut h = HashPart::default();
        for i in 0..20u64 {
            assert!(h.get(&k(i)).is_none());
            h.insert_new(k(i), Value::Number(i as f64));
            assert_eq!(matches!(h, HashPart::Small(_)), i < SMALL_MAX as u64);
        }
        for i in 0..20u64 {
            assert_eq!(h.get_index_of(&k(i)), Some(i as usize));
            assert_eq!(h.get_index(i as usize).map(|(key, _)| *key), Some(k(i)));
            assert_eq!(h.get(&k(i)), Some(&Value::Number(i as f64)));
        }
        h.retain(|_, v| *v != Value::Number(3.0));
        assert_eq!(h.len(), 19);
        assert_eq!(h.get_index_of(&k(4)), Some(3));
    }

    #[test]
    fn retired_entries_keep_the_rest_in_place() {
        for len in [4, 20] {
            let mut h = HashPart::default();
            for i in 0..len {
                h.insert_new(k(i), Value::Number(i as f64));
            }
            assert_eq!(h.retire(1), Value::Number(1.0));
            assert_eq!(h.retire(2), Value::Number(2.0));
            assert_eq!((h.get(&k(1)), h.get(&k(2))), (None, None));
            assert_eq!(h.get_index_of(&k(3)), Some(3));
            // the same key again goes at the end, and can move again
            h.insert_new(k(1), Value::Number(5.0));
            let at = h.get_index_of(&k(1)).unwrap();
            assert_eq!(at as u64, len);
            assert_eq!(h.retire(at), Value::Number(5.0));
            assert_eq!(h.len() as u64, len + 1);
            h.retain(|_, v| !v.is_nil());
            assert_eq!(h.len() as u64, len - 2);
            assert_eq!(h.get_index_of(&k(3)), Some(1));
        }
    }

    #[test]
    fn small_arrays_get_kept_up_to_a_limit() {
        let mut spare = Spare::default();
        // nothing to keep, and too long to keep
        spare.give_array(&mut Vec::new());
        spare.give_array(&mut Vec::with_capacity(ARRAY_MAX + 1));
        assert_eq!(spare.arrays(ARRAY_MAX), (0, 0));
        assert!(spare.take_array(0).is_none());
        assert!(spare.take_array(ARRAY_MAX + 1).is_none());

        let mut used = Vec::with_capacity(4);
        used.push(Value::Number(1.0));
        spare.give_array(&mut used);
        assert_eq!((used.capacity(), spare.arrays(4)), (0, (1, 4)));
        // only that exact size, and empty
        assert!(spare.take_array(3).is_none());
        let back = spare.take_array(4).unwrap();
        assert_eq!((back.len(), back.capacity()), (0, 4));
        assert_eq!(spare.arrays(4), (0, 0));

        let most = SPARE_VALUES / ARRAY_MAX;
        for _ in 0..most + 10 {
            spare.give_array(&mut Vec::with_capacity(ARRAY_MAX));
        }
        assert_eq!(spare.arrays(ARRAY_MAX), (most, SPARE_VALUES));
        spare.give_array(&mut Vec::with_capacity(1));
        assert_eq!(spare.arrays(1), (0, SPARE_VALUES));
    }
}
