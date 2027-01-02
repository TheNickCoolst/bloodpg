//! The primary key of a shard: integer key -> position of the row.

use crate::hash::{Keyed, ends};

/// Instead of a position: nothing was ever here, or something was removed.
const EMPTY: u32 = u32::MAX;
const REMOVED: u32 = u32::MAX - 1;

/// Hash table with open addressing. Key and position stand side by side, so that a lookup usually touches a single
/// cache line. 8 bytes per slot, or 16 once a key needs 64 bits.
#[derive(Clone, Debug)]
pub struct KeyMap {
    slots: Slots,
    len: usize,
    removed: usize,
    hash: Keyed,
}

#[derive(Clone, Debug)]
enum Slots {
    Small(Vec<(i32, u32)>),
    Large(Vec<(i64, u32)>),
}

/// The first slot to try.
#[inline]
fn start(hash: Keyed, key: i64, cap: usize) -> usize {
    (((hash.mix(key as u64) >> 32) * cap as u64) >> 32) as usize
}

/// Slots for `n` keys: at most four fifths are in use.
fn slots_for(n: usize) -> usize {
    (n + n / 4 + 1).max(8)
}

/// The slot with `key`, or the one where it belongs.
#[inline]
fn probe<K: Copy + PartialEq>(slots: &[(K, u32)], key: K, from: usize) -> Result<usize, usize> {
    let mut reuse = None;
    let (before, behind) = slots.split_at(from);
    for (i, (k, row)) in behind.iter().enumerate().map(|(i, s)| (from + i, s)).chain(before.iter().enumerate()) {
        if *row == EMPTY {
            return Err(reuse.unwrap_or(i));
        }
        if *row == REMOVED {
            reuse = reuse.or(Some(i));
        } else if *k == key {
            return Ok(i);
        }
    }
    Err(reuse.unwrap_or(0))
}

impl Default for KeyMap {
    fn default() -> Self {
        KeyMap { slots: Slots::Small(Vec::new()), len: 0, removed: 0, hash: Keyed::default() }
    }
}

impl KeyMap {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// So many keys fit without growing.
    pub fn room(&self) -> usize {
        self.cap() * 4 / 5
    }

    fn cap(&self) -> usize {
        match &self.slots {
            Slots::Small(s) => s.len(),
            Slots::Large(s) => s.len(),
        }
    }

    fn find(&self, key: i64) -> Result<usize, usize> {
        let cap = self.cap();
        if cap == 0 {
            return Err(0);
        }
        match &self.slots {
            Slots::Small(s) => probe(s, i32::try_from(key).map_err(|_| 0usize)?, start(self.hash, key, cap)),
            Slots::Large(s) => probe(s, key, start(self.hash, key, cap)),
        }
    }

    fn row_at(&self, at: usize) -> u32 {
        match &self.slots {
            Slots::Small(s) => s[at].1,
            Slots::Large(s) => s[at].1,
        }
    }

    /// The row with this key.
    #[inline]
    pub fn get(&self, key: i64) -> Option<usize> {
        self.find(key).ok().map(|at| self.row_at(at) as usize)
    }

    /// The row of a key. One that is not there yet gets `row`.
    #[inline]
    pub fn get_or_insert(&mut self, key: i64, row: usize) -> Option<usize> {
        match self.find(key) {
            Ok(at) => return Some(self.row_at(at) as usize),
            // Nothing was removed and there is room: this is where it goes.
            Err(at) if self.removed == 0 && row < REMOVED as usize && !self.is_full() && self.fits(key) => {
                self.put(at, key, row as u32);
                self.len += 1;
            }
            Err(_) => {
                self.insert(key, row);
            }
        }
        None
    }

    /// At most four fifths of the slots are in use.
    #[inline]
    fn is_full(&self) -> bool {
        (self.len + self.removed + 1) * 5 > self.cap() * 4
    }

    #[inline]
    fn fits(&self, key: i64) -> bool {
        matches!(self.slots, Slots::Large(_)) || i32::try_from(key).is_ok()
    }

    /// Set the row of a key; returns the one it had.
    pub fn insert(&mut self, key: i64, row: usize) -> Option<usize> {
        assert!(row < REMOVED as usize, "a shard holds less than 2^32 rows");
        let row = row as u32;
        if self.is_full() {
            let cap = self.cap();
            // Many removed keys: clean up. Otherwise double small tables, and add a quarter to large ones.
            let more = if self.removed * 4 >= cap {
                cap
            } else if cap < 4096 {
                cap * 2
            } else {
                cap + cap / 4
            };
            self.rebuild(more.max(8));
        }
        if !self.fits(key) {
            self.widen();
        }
        match self.find(key) {
            Ok(at) => {
                let old = self.row_at(at);
                self.put(at, key, row);
                Some(old as usize)
            }
            Err(at) => {
                self.removed -= usize::from(self.row_at(at) == REMOVED);
                self.put(at, key, row);
                self.len += 1;
                None
            }
        }
    }

    fn put(&mut self, at: usize, key: i64, row: u32) {
        match &mut self.slots {
            Slots::Small(s) => s[at] = (key as i32, row),
            Slots::Large(s) => s[at] = (key, row),
        }
    }

    pub fn remove(&mut self, key: i64) -> Option<usize> {
        let at = self.find(key).ok()?;
        let old = self.row_at(at);
        self.put(at, key, REMOVED);
        self.len -= 1;
        self.removed += 1;
        Some(old as usize)
    }

    /// Make room for `more` keys at once.
    pub fn reserve(&mut self, more: usize) {
        if more > 0 && (self.len + self.removed + more) * 5 > self.cap() * 4 {
            self.rebuild(slots_for(self.len + more));
        }
    }

    fn rebuild(&mut self, cap: usize) {
        fn move_all<K: Copy + Default + PartialEq + Into<i64>>(old: &mut Vec<(K, u32)>, hash: Keyed, cap: usize) {
            let mut new = vec![(K::default(), EMPTY); cap];
            for (k, row) in old.iter().filter(|s| s.1 < REMOVED) {
                if let Err(at) = probe(&new, *k, start(hash, (*k).into(), cap)) {
                    new[at] = (*k, *row);
                }
            }
            *old = new;
        }
        match &mut self.slots {
            Slots::Small(s) => move_all(s, self.hash, cap),
            Slots::Large(s) => move_all(s, self.hash, cap),
        }
        self.removed = 0;
    }

    fn widen(&mut self) {
        if let Slots::Small(s) = &self.slots {
            self.slots = Slots::Large(s.iter().map(|(k, row)| (i64::from(*k), *row)).collect());
        }
    }
}

/// A number for each key of bytes. The keys stand one behind the other, so that a new one needs no memory of its own.
#[derive(Clone, Debug, Default)]
pub struct ByteMap {
    /// A part of the hash, and which key it is.
    slots: Vec<(u32, u32)>,
    keys: Vec<Entry>,
    bytes: Vec<u8>,
    hash: Keyed,
}

/// A key of bytes: how it begins and ends, where it is, and its number.
#[derive(Clone, Copy, Debug)]
struct Entry {
    ends: (u64, u64),
    from: usize,
    len: usize,
    number: u32,
}

impl ByteMap {
    /// The bytes of the key that was entered as number `n`.
    pub fn key(&self, n: u32) -> &[u8] {
        let e = &self.keys[n as usize];
        &self.bytes[e.from..e.from + e.len]
    }

    pub fn hash(&self, n: u32) -> u64 {
        self.hash.bytes(self.key(n))
    }

    /// Which key this is, and its number. One that is not there yet gets `new`.
    #[inline]
    pub fn get_or_insert(&mut self, key: &[u8], new: u32) -> (u32, Option<u32>) {
        if (self.keys.len() + 1) * 4 > self.slots.len() * 3 {
            self.rebuild((self.slots.len() * 2).max(16));
        }
        let ends = ends(key);
        let hash = self.hash.with_ends(key, ends);
        let (tag, mask) = ((hash >> 32) as u32, self.slots.len() - 1);
        let mut at = hash as usize & mask;
        loop {
            let (t, n) = self.slots[at];
            if n == EMPTY {
                break;
            }
            if t == tag {
                let e = &self.keys[n as usize];
                if e.ends == ends && e.len == key.len() && (key.len() <= 16 || self.key(n) == key) {
                    return (n, Some(e.number));
                }
            }
            at = (at + 1) & mask;
        }
        let n = self.keys.len() as u32;
        self.slots[at] = (tag, n);
        self.keys.push(Entry { ends, from: self.bytes.len(), len: key.len(), number: new });
        self.bytes.extend_from_slice(key);
        (n, None)
    }

    /// Make room for `more` keys at once.
    pub fn reserve(&mut self, more: usize) {
        let cap = ((self.keys.len() + more) * 4 / 3 + 1).next_power_of_two();
        if more > 0 && cap > self.slots.len() {
            self.keys.reserve(more);
            self.rebuild(cap.max(16));
        }
    }

    fn rebuild(&mut self, cap: usize) {
        let mut slots = vec![(0, EMPTY); cap];
        for n in 0..self.keys.len() as u32 {
            let hash = self.hash(n);
            let mut at = hash as usize & (cap - 1);
            while slots[at].1 != EMPTY {
                at = (at + 1) & (cap - 1);
            }
            slots[at] = ((hash >> 32) as u32, n);
        }
        self.slots = slots;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::hash_u64;
    use std::collections::BTreeMap;

    #[test]
    fn numbers_for_bytes() {
        let (mut m, mut want) = (ByteMap::default(), BTreeMap::new());
        for i in 0..5000u64 {
            let key = format!("{}", hash_u64(i) % 2000).into_bytes();
            let (n, old) = m.get_or_insert(&key, i as u32);
            assert_eq!(old, want.get(&key).copied());
            assert_eq!(m.key(n), key);
            want.entry(key).or_insert(i as u32);
        }
        assert_eq!(m.get_or_insert(b"", 7), (want.len() as u32, None));
        assert_eq!(m.get_or_insert(b"", 8).1, Some(7));
        m.reserve(10_000);
        let room = m.slots.len();
        (0..10_000).for_each(|i| assert_eq!(m.get_or_insert(format!("new {i}").as_bytes(), i).1, None));
        assert_eq!(m.slots.len(), room);
        assert!(want.iter().all(|(key, i)| m.get_or_insert(key, 0).1 == Some(*i)));
    }

    #[test]
    fn behaves_like_a_map() {
        let mut map = KeyMap::default();
        let mut model = BTreeMap::new();
        let mut seed = 1;
        for step in 0..200_000usize {
            seed = hash_u64(seed);
            // Large keys come late, so that the table has to widen.
            let key = (seed >> 20) as i64 % 5000 - 2500 + if step > 150_000 && seed % 3 == 0 { 1 << 40 } else { 0 };
            if seed.is_multiple_of(3) {
                assert_eq!(map.remove(key), model.remove(&key));
            } else {
                assert_eq!(map.insert(key, step), model.insert(key, step));
            }
            assert_eq!(map.len(), model.len());
        }
        for key in -3000..3000 {
            assert_eq!(map.get(key), model.get(&key).copied());
            assert_eq!(map.get(key + (1 << 40)), model.get(&(key + (1 << 40))).copied());
        }
    }

    #[test]
    fn reserving_avoids_growth() {
        let mut map = KeyMap::default();
        assert_eq!(map.get(1), None);
        map.reserve(1000);
        let cap = map.cap();
        (0..1000).for_each(|k| assert_eq!(map.insert(k, k as usize), None));
        assert_eq!(map.cap(), cap);
        assert!((0..1000).all(|k| map.get(k) == Some(k as usize)));
        assert_eq!(map.get(i64::MAX), None);
    }
}
