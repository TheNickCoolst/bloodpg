//! Numbers for groups. Every thread numbers the groups of its rows as they turn up, and adds up by these numbers. In the
//! end all threads divide the groups among themselves, by their keys: each puts together what all of them have found.

use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use crate::calc::{Calc, Rows, Vector};
use crate::hash::{Keyed, ends};
use crate::keymap::{ByteMap, KeyMap};
use crate::value::Value;

/// A value of a column that is grouped by.
#[derive(Clone, Copy, Debug)]
pub enum Key {
    Null,
    Int(i64),
    /// Its number in [`Dict::texts`].
    Text(u32),
}

/// Numbers of small keys, in an array: nothing is faster. 0 stands for none.
#[derive(Debug, Default)]
struct Near(Vec<u32>);

impl Near {
    #[inline]
    fn get(&self, key: usize) -> Option<u32> {
        self.0.get(key)?.checked_sub(1)
    }

    /// Keys from here on are not small, if there are `found` of them. The array must not become much larger than they
    /// need.
    fn end(found: usize) -> usize {
        (64 * (found + 16)).min(1 << 16)
    }

    fn set(&mut self, key: usize, code: usize) {
        if key >= self.0.len() {
            self.0.resize((key + 1).next_power_of_two(), 0);
        }
        self.0[key] = code as u32 + 1;
    }
}

/// The different values of a column, numbered as they turn up.
#[derive(Debug, Default)]
pub struct Dict {
    /// Its values are texts, not integers.
    is_text: bool,
    near: Near,
    /// Integers that are not small.
    ints: KeyMap,
    texts: ByteMap,
    null: Option<u32>,
    keys: Vec<Key>,
}

impl Dict {
    #[inline]
    fn int(&mut self, n: i64) -> u32 {
        let (small, new) = (n as u64 as usize, self.keys.len());
        if let Some(code) = self.near.get(small) {
            return code;
        }
        // What was not small can become so when there are more keys.
        let near = small < Near::end(new);
        let old = if near { self.ints.get(n) } else { self.ints.get_or_insert(n, new) };
        if near {
            self.near.set(small, old.unwrap_or(new));
        }
        if let Some(code) = old {
            return code as u32;
        }
        self.keys.push(Key::Int(n));
        new as u32
    }

    #[inline]
    fn text(&mut self, raw: &[u8]) -> u32 {
        match self.texts.get_or_insert(raw, self.keys.len() as u32) {
            (_, Some(code)) => code,
            (n, None) => {
                self.keys.push(Key::Text(n));
                self.keys.len() as u32 - 1
            }
        }
    }

    fn null(&mut self) -> u32 {
        *self.null.get_or_insert_with(|| {
            self.keys.push(Key::Null);
            self.keys.len() as u32 - 1
        })
    }

    /// The number here of a value that another thread has packed.
    fn packed(&mut self, f: &Flat, bytes: &[u8]) -> u32 {
        match f.len {
            NULL => self.null(),
            INT => self.int(f.ends.0 as i64),
            _ => self.text(f.text(bytes)),
        }
    }

    /// Pack key `i`; texts go to the end of `bytes`.
    fn pack(&self, i: usize, bytes: &mut Vec<u8>) -> Flat {
        match self.keys[i] {
            Key::Null => Flat { len: NULL, ..Flat::default() },
            Key::Int(n) => Flat { ends: (n as u64, 0), len: INT, at: 0 },
            Key::Text(n) => {
                let (raw, at) = (self.texts.key(n), bytes.len());
                bytes.extend_from_slice(raw);
                Flat { ends: ends(raw), len: raw.len(), at }
            }
        }
    }

    fn hash(&self, i: usize, keyed: Keyed) -> u64 {
        match self.keys[i] {
            Key::Null => 1,
            Key::Int(n) => keyed.mix(n as u64),
            Key::Text(n) => self.texts.hash(n),
        }
    }

    /// The numbers of the values of a key.
    fn encode(&mut self, r: Rows, k: &GroupBy, v: &mut Vector, out: &mut Vec<u32>) -> bool {
        out.clear();
        let Rows { sh, p, view } = r;
        let col = match k {
            GroupBy::Text(col) => *col,
            GroupBy::Calc(c) => {
                if !c.run(r, v) {
                    return false;
                }
                // The same value often comes several times in a row.
                let mut last: Option<(i64, u32)> = None;
                for (i, n) in v.ints.iter().enumerate() {
                    out.push(match last {
                        _ if v.is_null(i) => self.null(),
                        Some((was, code)) if was == *n => code,
                        _ => {
                            let code = self.int(*n);
                            last = Some((*n, code));
                            code
                        }
                    });
                }
                return true;
            }
        };
        let c = &sh.blocks[p.block].cols[col];
        for i in 0..p.len {
            let slot = p.slot(i);
            out.push(if p.older {
                match sh.read(p.block, slot, col, view) {
                    Value::Text(s) => self.text(s.as_bytes()),
                    _ => self.null(),
                }
            } else if c.is_null(slot) {
                self.null()
            } else {
                self.text(c.text(slot))
            });
        }
        true
    }
}

/// The different pairs of a group by the columns before and a value of one more column.
#[derive(Debug, Default)]
struct Pairs {
    /// Small pairs, by the first number and so many bits of the second one.
    near: Near,
    bits: u32,
    map: KeyMap,
    all: Vec<(u32, u32)>,
}

impl Pairs {
    #[inline]
    fn code(&mut self, a: u32, b: u32) -> u32 {
        if b >> self.bits == 0
            && let Some(code) = self.near.get((a as usize) << self.bits | b as usize)
        {
            return code;
        }
        self.find(a, b)
    }

    fn find(&mut self, a: u32, b: u32) -> u32 {
        if b >> self.bits != 0 && b < 4096 {
            // The second number needs more bits, so every pair gets another place.
            self.bits = b.ilog2() + 1;
            self.near.0.clear();
            for i in 0..self.all.len() {
                let (a, b) = self.all[i];
                self.enter(a, b, i);
            }
        }
        let new = self.all.len();
        if let Some(code) = self.enter(a, b, new) {
            return code as u32;
        }
        self.all.push((a, b));
        new as u32
    }

    /// Enter a pair with a number, unless it has one already.
    fn enter(&mut self, a: u32, b: u32, new: usize) -> Option<usize> {
        let (key, at) = ((u64::from(a) << 32 | u64::from(b)) as i64, (a as usize) << self.bits | b as usize);
        if b >> self.bits != 0 || at >= Near::end(self.all.len()) {
            return self.map.get_or_insert(key, new);
        }
        let old = self.map.get(key);
        self.near.set(at, old.unwrap_or(new));
        old
    }
}

/// What rows are grouped by: a column with texts, or something that is calculated.
#[derive(Clone, Debug)]
pub enum GroupBy {
    Text(usize),
    Calc(Arc<Calc>),
}

/// Numbers groups as they turn up.
#[derive(Debug, Default)]
pub struct Finder {
    dicts: Vec<Dict>,
    pairs: Vec<Pairs>,
    codes: Vec<u32>,
}

impl Finder {
    pub fn new(keys: &[GroupBy]) -> Finder {
        let dict = |k: &GroupBy| Dict { is_text: matches!(k, GroupBy::Text(_)), ..Dict::default() };
        Finder {
            dicts: keys.iter().map(dict).collect(),
            pairs: (1..keys.len()).map(|_| Pairs::default()).collect(),
            codes: Vec::new(),
        }
    }

    /// The number of groups.
    pub fn found(&self) -> usize {
        self.pairs.last().map_or_else(|| self.dicts.first().map_or(0, |d| d.keys.len()), |p| p.all.len())
    }

    /// The group of each row.
    pub fn groups(&mut self, r: Rows, keys: &[GroupBy], v: &mut Vector, out: &mut Vec<u32>) -> bool {
        for (i, (k, d)) in keys.iter().zip(&mut self.dicts).enumerate() {
            if i == 0 {
                if !d.encode(r, k, v, out) {
                    return false;
                }
                continue;
            }
            if !d.encode(r, k, v, &mut self.codes) {
                return false;
            }
            let pairs = &mut self.pairs[i - 1];
            out.iter_mut().zip(&self.codes).for_each(|(a, b)| *a = pairs.code(*a, *b));
        }
        true
    }

    /// Make room for so many groups, if there is only one key. Of several, nobody knows how many each of them has.
    pub fn reserve(&mut self, n: usize) {
        if let [d] = self.dicts.as_mut_slice() {
            let more = n.saturating_sub(d.keys.len());
            if d.is_text {
                d.texts.reserve(more);
            } else {
                d.ints.reserve(more);
            }
            d.keys.reserve(more);
        } else if let Some(p) = self.pairs.last_mut() {
            p.map.reserve(n.saturating_sub(p.map.len()));
        }
    }

    /// Small keys need no room.
    pub fn is_near(&self) -> bool {
        self.pairs
            .last()
            .map_or_else(|| self.dicts.first().is_none_or(|d| !d.is_text && d.ints.is_empty()), |p| p.map.is_empty())
    }

    /// A hash of each group, which is the same wherever it turns up.
    fn hashes(&self) -> Vec<u64> {
        let keyed = Keyed::default();
        let mut each = self.dicts.iter().map(|d| (0..d.keys.len()).map(|i| d.hash(i, keyed)).collect::<Vec<u64>>());
        let mut all = each.next().unwrap_or_default();
        for (next, pairs) in each.zip(&self.pairs) {
            let both = |(a, b): &(u32, u32)| keyed.mix(all[*a as usize] ^ next[*b as usize].rotate_left(23));
            all = pairs.all.iter().map(both).collect();
        }
        all.iter().map(|h| keyed.mix(*h)).collect()
    }

    /// Pack the keys of group `g`, the last one first.
    fn pack(&self, mut g: usize, keys: &mut Vec<Flat>, bytes: &mut Vec<u8>) {
        for (d, pairs) in self.dicts[1..].iter().zip(&self.pairs).rev() {
            let (a, b) = pairs.all[g];
            keys.push(d.pack(b as usize, bytes));
            g = a as usize;
        }
        keys.push(self.dicts[0].pack(g, bytes));
    }
}

/// The different values in each group, for `count(DISTINCT ..)`.
#[derive(Debug, Default)]
pub struct Uniques {
    dict: Dict,
    pairs: Pairs,
    codes: Vec<u32>,
    pub bits: Vec<u64>,
}

impl Uniques {
    pub fn add(&mut self, r: Rows, k: &GroupBy, v: &mut Vector, groups: &[u32]) -> bool {
        if !self.dict.encode(r, k, v, &mut self.codes) {
            return false;
        }
        // One group: the values themselves say how many there are.
        for (g, c) in groups.iter().zip(&self.codes) {
            self.pairs.code(*g, *c);
        }
        true
    }

    /// The number of values, or of groups with a value.
    pub fn found(&self) -> usize {
        self.dict.keys.len().max(self.pairs.all.len())
    }

    /// How many there are if everything is one group. NULL does not count.
    pub fn count(&self) -> u64 {
        self.dict.keys.len() as u64 - u64::from(self.dict.null.is_some())
    }

    /// How many there are in each of `n` groups.
    fn counts(&self, n: usize) -> Vec<u64> {
        let mut out = vec![0; n];
        let counts = |c: &u32| self.dict.null != Some(*c);
        self.pairs.all.iter().filter(|(_, c)| counts(c)).for_each(|(g, _)| out[*g as usize] += 1);
        out
    }
}

/// A bit for each integer from `lo` on: which of them there are.
pub struct Bits {
    lo: i64,
    words: usize,
    /// If there are many, all threads note theirs here. With a few they would be in each other's way, so each of them has
    /// its own in [`Uniques::bits`].
    all: Vec<AtomicU64>,
}

impl Bits {
    /// For the integers from `lo` to `lo + n`.
    pub fn new(lo: i64, n: usize) -> Bits {
        let words = n / 64 + 1;
        let shared = if words > 1 << 14 { words } else { 0 };
        Bits { lo, words, all: (0..shared).map(|_| AtomicU64::new(0)).collect() }
    }

    /// False if one is out of range.
    pub fn add(&self, v: &Vector, own: &mut Vec<u64>) -> bool {
        let mut places =
            v.ints.iter().enumerate().filter(|(i, _)| !v.is_null(*i)).map(|(_, n)| n.wrapping_sub(self.lo) as u64);
        if self.all.is_empty() {
            own.resize(self.words, 0);
            return places.all(|at| own.get_mut((at >> 6) as usize).map(|w| *w |= 1 << (at & 63)).is_some());
        }
        places.all(|at| {
            let Some(word) = self.all.get((at >> 6) as usize) else { return false };
            // Most of them are there already, and reading does not disturb the other threads.
            if word.load(Relaxed) >> (at & 63) & 1 == 0 {
                word.fetch_or(1 << (at & 63), Relaxed);
            }
            true
        })
    }

    fn count(&self, own: &[u64]) -> u64 {
        let all = self.all.iter().map(|w| w.load(Relaxed)).chain(own.iter().copied());
        all.map(|w| u64::from(w.count_ones())).sum()
    }
}

/// What a column adds up to in each group.
#[derive(Debug, Default)]
pub struct Cells {
    pub sum: Vec<i64>,
    /// How often `sum` has gone beyond 64 bits. Empty as long as it has not.
    carry: Vec<i32>,
    /// Rows with NULL. Empty as long as there is none.
    pub nulls: Vec<u64>,
    /// Empty if nobody wants them.
    pub min: Vec<i64>,
    pub max: Vec<i64>,
}

/// Groups and weights of the rows that were picked. Both can be empty: everything is one group, every row counts once.
pub struct Places<'a> {
    pub groups: &'a [u32],
    pub weights: &'a [u32],
}

impl Cells {
    /// Room for `n` groups. Are there sums, and the smallest and largest values?
    pub fn grow(&mut self, n: usize, (sum, best): (bool, bool)) {
        if sum {
            self.sum.resize(n, 0);
        }
        if best {
            self.min.resize(n, i64::MAX);
            self.max.resize(n, i64::MIN);
        }
        if !self.nulls.is_empty() {
            self.nulls.resize(n, 0);
        }
        if !self.carry.is_empty() {
            self.carry.resize(n, 0);
        }
    }

    #[cold]
    fn carried(&mut self, g: usize, up: bool) {
        self.carry.resize(self.sum.len(), 0);
        self.carry[g] += if up { 1 } else { -1 };
    }

    #[inline]
    fn put(&mut self, g: usize, x: i64) {
        let (s, over) = self.sum[g].overflowing_add(x);
        self.sum[g] = s;
        if over {
            self.carried(g, x > 0);
        }
    }

    fn put_wide(&mut self, g: usize, x: i128) {
        let all = self.total(g) + x;
        self.sum[g] = all as i64;
        let carry = ((all - i128::from(all as i64)) >> 64) as i32;
        if carry != 0 || !self.carry.is_empty() {
            self.carry.resize(self.sum.len(), 0);
            self.carry[g] = carry;
        }
    }

    pub fn total(&self, g: usize) -> i128 {
        i128::from(self.sum[g]) + (i128::from(self.carry.get(g).copied().unwrap_or(0)) << 64)
    }

    /// Add the values of some rows. `n` is the number of groups.
    pub fn add(&mut self, v: &Vector, at: &Places, n: usize, all_small: bool) {
        let group = |i: usize| at.groups.get(i).map_or(0, |g| *g as usize);
        if !v.nulls.is_empty() {
            self.nulls.resize(n, 0);
            for (i, _) in v.nulls.iter().enumerate().filter(|(_, null)| **null) {
                self.nulls[group(i)] += u64::from(at.weights.get(i).copied().unwrap_or(1));
            }
        }
        if !self.sum.is_empty() {
            if !at.weights.is_empty() {
                for (i, (x, w)) in v.ints.iter().zip(at.weights).enumerate() {
                    self.put_wide(group(i), i128::from(*x) * i128::from(*w));
                }
            } else if at.groups.is_empty() {
                // A block has less than 2^16 rows, so none of these sums can overflow.
                let sum = if all_small {
                    i128::from(v.ints.iter().fold(0i64, |s, x| s.wrapping_add(*x)))
                } else {
                    let high = v.ints.iter().fold(0i64, |s, x| s.wrapping_add(x >> 32));
                    let low = v.ints.iter().fold(0u64, |s, x| s.wrapping_add(*x as u64 & 0xFFFF_FFFF));
                    (i128::from(high) << 32) + i128::from(low)
                };
                self.put_wide(0, sum);
            } else {
                for (g, x) in at.groups.iter().zip(&v.ints) {
                    self.put(*g as usize, *x);
                }
            }
        }
        if self.min.is_empty() {
            return;
        }
        if at.groups.is_empty() && v.nulls.is_empty() {
            self.min[0] = v.ints.iter().copied().fold(self.min[0], i64::min);
            self.max[0] = v.ints.iter().copied().fold(self.max[0], i64::max);
            return;
        }
        for (i, x) in v.ints.iter().enumerate().filter(|(i, _)| !v.is_null(*i)) {
            let g = group(i);
            self.min[g] = self.min[g].min(*x);
            self.max[g] = self.max[g].max(*x);
        }
    }

    /// Take in the groups `range` of another thread, which are all groups here.
    fn merge_range(&mut self, o: &Cells, range: Range<usize>) {
        if !o.nulls.is_empty() {
            self.nulls.resize(range.len(), 0);
            self.nulls.iter_mut().zip(&o.nulls[range.clone()]).for_each(|(a, b)| *a += b);
        }
        if !self.sum.is_empty() && o.carry.is_empty() && self.carry.is_empty() {
            let mut over = Vec::new();
            for (g, (a, b)) in self.sum.iter_mut().zip(&o.sum[range.clone()]).enumerate() {
                let (sum, carried) = a.overflowing_add(*b);
                *a = sum;
                if carried {
                    over.push((g, *b > 0));
                }
            }
            over.into_iter().for_each(|(g, up)| self.carried(g, up));
        } else if !self.sum.is_empty() {
            range.clone().enumerate().for_each(|(g, from)| self.put_wide(g, o.total(from)));
        }
        if !self.min.is_empty() {
            self.min.iter_mut().zip(&o.min[range.clone()]).for_each(|(a, b)| *a = (*a).min(*b));
            self.max.iter_mut().zip(&o.max[range]).for_each(|(a, b)| *a = (*a).max(*b));
        }
    }

    /// Take in group `from` of another thread.
    #[inline]
    fn merge(&mut self, g: usize, o: &Cells, from: usize) {
        if let Some(n) = o.nulls.get(from) {
            self.nulls[g] += n;
        }
        if !self.sum.is_empty() {
            if o.carry.is_empty() { self.put(g, o.sum[from]) } else { self.put_wide(g, o.total(from)) }
        }
        if !self.min.is_empty() {
            self.min[g] = self.min[g].min(o.min[from]);
            self.max[g] = self.max[g].max(o.max[from]);
        }
    }

    /// Some of the groups, in another order.
    fn pick(&self, groups: &[u32]) -> Cells {
        fn some<T: Copy>(all: &[T], groups: &[u32]) -> Vec<T> {
            if all.is_empty() { Vec::new() } else { groups.iter().map(|g| all[*g as usize]).collect() }
        }
        Cells {
            sum: some(&self.sum, groups),
            carry: some(&self.carry, groups),
            nulls: some(&self.nulls, groups),
            min: some(&self.min, groups),
            max: some(&self.max, groups),
        }
    }
}

/// Groups and what their rows add up to.
#[derive(Debug, Default)]
pub struct Collected {
    pub finder: Finder,
    /// If this is a share of what several threads have found: the values of the keys instead, as many for each group as
    /// there are columns, the last one first.
    keys: Vec<Flat>,
    /// The first group here, if this is only a part of an array.
    pub from: usize,
    /// Number of rows, for each group like everything here.
    pub rows: Vec<u64>,
    /// Where the first row of each group is.
    pub firsts: Vec<u32>,
    pub cells: Vec<Cells>,
    pub uniques: Vec<Uniques>,
    /// Once all rows were seen: the results of `uniques`.
    pub counts: Vec<Vec<u64>>,
}

impl Collected {
    /// Room for `cells` sums and `uniques` counts of different values.
    pub fn new(keys: &[GroupBy], from: usize, cells: usize, uniques: usize) -> Collected {
        Collected {
            finder: Finder::new(keys),
            from,
            cells: (0..cells).map(|_| Cells::default()).collect(),
            uniques: (0..uniques).map(|_| Uniques::default()).collect(),
            ..Collected::default()
        }
    }

    /// The number of rows that came in.
    pub fn fed(&self) -> usize {
        self.rows.iter().sum::<u64>() as usize
    }

    /// The key of a group, if it is a single column.
    pub fn key(&self, g: usize) -> Key {
        match self.keys.get(g) {
            None => self.finder.dicts[0].keys[g],
            Some(f) if f.len == NULL => Key::Null,
            Some(f) if f.len == INT => Key::Int(f.ends.0 as i64),
            Some(_) => Key::Text(0),
        }
    }

    /// Count the different values. `bits`: where those are that only need a bit. `one`: everything is one group.
    pub fn count(&mut self, bits: &[Option<Bits>], one: bool) {
        let n = self.rows.len();
        let count = |(u, bits): (&Uniques, &Option<Bits>)| match bits {
            Some(bits) => vec![bits.count(&u.bits)],
            None if one => vec![u.count()],
            None => u.counts(n),
        };
        self.counts = self.uniques.iter().zip(bits).map(count).collect();
    }
}

/// How groups are divided into shares.
#[derive(Clone, Copy, Debug)]
pub enum Cut {
    /// By their keys, into so many.
    Keys(usize),
    /// An array of groups, into so many parts with so many groups each.
    Array(usize, usize),
    /// There is only one group: its different values are divided into so many shares.
    Values(usize),
}

impl Cut {
    pub fn shares(self) -> usize {
        let (Cut::Keys(n) | Cut::Array(n, _) | Cut::Values(n)) = self;
        n
    }
}

/// A value on its way from one thread to another.
#[derive(Clone, Copy, Debug, Default)]
struct Flat {
    /// The [`ends`] of a text, or an integer.
    ends: (u64, u64),
    /// Length of a text, or what else it is.
    len: usize,
    /// Where the text is.
    at: usize,
}

const NULL: usize = usize::MAX;
const INT: usize = usize::MAX - 1;

impl Flat {
    fn text<'a>(&self, bytes: &'a [u8]) -> &'a [u8] {
        &bytes[self.at..self.at + self.len]
    }

    /// The ends of a short text are all of it.
    fn is_short(&self) -> bool {
        self.len <= 16 || self.len >= INT
    }

    fn same(&self, bytes: &[u8], o: &Flat, others: &[u8]) -> bool {
        self.ends == o.ends && self.len == o.len && (self.is_short() || self.text(bytes) == o.text(others))
    }
}

/// What one thread has found, made ready for the others: everything that belongs to a share stands together. Whoever
/// takes it in reads one piece of memory after the other, and not here and there in what is in the cache of another
/// processor.
#[derive(Debug, Default)]
pub struct Packed {
    /// Where the groups of each share begin, and the end.
    starts: Vec<usize>,
    hashes: Vec<u64>,
    keys: Vec<Flat>,
    bytes: Vec<u8>,
    rows: Vec<u64>,
    firsts: Vec<u32>,
    cells: Vec<Cells>,
    values: Vec<Values>,
}

/// The different values that `count(DISTINCT ..)` has found.
#[derive(Debug, Default)]
struct Values {
    starts: Vec<usize>,
    /// The number of its group, and the value.
    all: Vec<(u32, Flat)>,
    bits: Vec<u64>,
}

/// The numbers below `len`, those of each share together, and where each of the `n` shares begins.
fn divide(len: usize, n: usize, share: impl Fn(usize) -> usize) -> (Vec<usize>, Vec<u32>) {
    let mut starts = vec![0; n + 1];
    (0..len).for_each(|i| starts[share(i) + 1] += 1);
    (0..n).for_each(|k| starts[k + 1] += starts[k]);
    let (mut next, mut all) = (starts.clone(), vec![0; len]);
    for i in 0..len {
        let at = &mut next[share(i)];
        all[*at] = i as u32;
        *at += 1;
    }
    (starts, all)
}

impl Packed {
    pub fn new(c: Collected, cut: Cut) -> Packed {
        let n = cut.shares();
        let by_hash = |h: u64| ((u128::from(h) * n as u128) >> 64) as usize;
        let mut p = Packed::default();
        let hashes = if matches!(cut, Cut::Keys(_)) { c.finder.hashes() } else { Vec::new() };
        // Where each group is when they are packed.
        let mut places: Vec<u32> = Vec::new();
        if matches!(cut, Cut::Keys(_)) {
            let (starts, order) = divide(hashes.len(), n, |g| by_hash(hashes[g]));
            p.keys.reserve(order.len() * c.finder.dicts.len());
            order.iter().for_each(|g| c.finder.pack(*g as usize, &mut p.keys, &mut p.bytes));
            p.hashes = order.iter().map(|g| hashes[*g as usize]).collect();
            p.rows = order.iter().map(|g| c.rows[*g as usize]).collect();
            p.firsts = order.iter().map(|g| c.firsts[*g as usize]).collect();
            p.cells = c.cells.iter().map(|c| c.pick(&order)).collect();
            p.starts = starts;
            if !c.uniques.is_empty() {
                places.resize(order.len(), 0);
                order.iter().enumerate().for_each(|(i, g)| places[*g as usize] = i as u32);
            }
        } else {
            (p.rows, p.firsts, p.cells) = (c.rows, c.firsts, c.cells);
        }
        for u in c.uniques {
            let pairs = &u.pairs.all;
            let (starts, order) = match cut {
                Cut::Keys(_) => divide(pairs.len(), n, |i| by_hash(hashes[pairs[i].0 as usize])),
                Cut::Array(_, each) => divide(pairs.len(), n, |i| pairs[i].0 as usize / each),
                Cut::Values(_) => divide(u.dict.keys.len(), n, |i| by_hash(u.dict.hash(i, Keyed::default()))),
            };
            let bytes = &mut p.bytes;
            let value = |i: &u32| {
                let (g, value) = pairs.get(*i as usize).copied().unwrap_or((0, *i));
                (places.get(g as usize).copied().unwrap_or(g), u.dict.pack(value as usize, bytes))
            };
            p.values.push(Values { starts, all: order.iter().map(value).collect(), bits: u.bits });
        }
        p
    }
}

/// Groups of several threads by their keys.
#[derive(Debug, Default)]
struct Gathered {
    /// A part of the hash, and which group it is.
    slots: Vec<(u32, u32)>,
    hashes: Vec<u64>,
    keys: Vec<Flat>,
    /// Texts that are longer than their ends.
    bytes: Vec<u8>,
}

/// Instead of a group: nothing is here.
const EMPTY: u32 = u32::MAX;

impl Gathered {
    fn rebuild(&mut self, room: usize) {
        let cap = (room * 4 / 3 + 1).next_power_of_two().max(16);
        self.slots = vec![(0, EMPTY); cap];
        for (g, hash) in self.hashes.iter().enumerate() {
            let mut at = *hash as usize & (cap - 1);
            while self.slots[at].1 != EMPTY {
                at = (at + 1) & (cap - 1);
            }
            self.slots[at] = ((hash >> 32) as u32, g as u32);
        }
    }

    /// The number here of group `i` of another thread, whose keys are in `cols` columns.
    fn place(&mut self, o: &Packed, i: usize, cols: usize) -> u32 {
        if (self.hashes.len() + 1) * 4 > self.slots.len() * 3 {
            self.rebuild(self.hashes.len() * 2);
        }
        let (hash, keys) = (o.hashes[i], &o.keys[i * cols..(i + 1) * cols]);
        let (tag, mask) = ((hash >> 32) as u32, self.slots.len() - 1);
        let mut at = hash as usize & mask;
        loop {
            let (t, g) = self.slots[at];
            if g == EMPTY {
                break;
            }
            let own = g as usize * cols;
            if t == tag && self.keys[own..own + cols].iter().zip(keys).all(|(a, b)| a.same(&self.bytes, b, &o.bytes)) {
                return g;
            }
            at = (at + 1) & mask;
        }
        let g = self.hashes.len() as u32;
        self.slots[at] = (tag, g);
        self.hashes.push(hash);
        for k in keys {
            let at = self.bytes.len();
            if !k.is_short() {
                self.bytes.extend_from_slice(k.text(&o.bytes));
            }
            self.keys.push(Flat { at, ..*k });
        }
        g
    }
}

impl Collected {
    /// Put together share `mine` of what all threads have found. This has room for the groups of an array already; for
    /// others, `grow` makes it. About `expected` groups turn up, by keys in `cols` columns.
    pub fn gather(
        &mut self,
        all: &[Packed],
        cut: Cut,
        mine: usize,
        (cols, expected): (usize, usize),
        grow: impl Fn(&mut Collected, usize),
    ) {
        let mut found = Gathered::default();
        if matches!(cut, Cut::Keys(_)) {
            let most = all.iter().map(|p| p.starts[mine + 1] - p.starts[mine]).sum();
            found.rebuild(expected.min(most));
        }
        let mut places: Vec<u32> = Vec::new();
        for p in all {
            // What the numbers of its groups begin with.
            let mut from = self.from;
            if matches!(cut, Cut::Keys(_)) {
                let range = p.starts[mine]..p.starts[mine + 1];
                from = range.start;
                places.clear();
                places.extend(range.clone().map(|i| found.place(p, i, cols)));
                let before = self.rows.len();
                grow(self, found.hashes.len());
                for (c, _) in self.cells.iter_mut().zip(&p.cells).filter(|(_, other)| !other.nulls.is_empty()) {
                    c.nulls.resize(self.rows.len(), 0);
                }
                for (i, here) in range.zip(&places) {
                    let here = *here as usize;
                    self.rows[here] += p.rows[i];
                    if here >= before {
                        self.firsts[here] = p.firsts[i];
                    }
                    self.cells.iter_mut().zip(&p.cells).for_each(|(c, other)| c.merge(here, other, i));
                }
            } else {
                self.take_array(p);
            }
            for (u, v) in self.uniques.iter_mut().zip(&p.values) {
                if mine == 0 {
                    u.bits.resize(u.bits.len().max(v.bits.len()), 0);
                    u.bits.iter_mut().zip(&v.bits).for_each(|(a, b)| *a |= b);
                }
                for (g, value) in &v.all[v.starts[mine]..v.starts[mine + 1]] {
                    let code = u.dict.packed(value, &p.bytes);
                    if !matches!(cut, Cut::Values(_)) {
                        let g = *g as usize - from;
                        u.pairs.code(places.get(g).copied().unwrap_or(g as u32), code);
                    }
                }
            }
        }
        self.keys = found.keys;
    }

    /// Take in the groups of an array that belong here.
    fn take_array(&mut self, p: &Packed) {
        let range = self.from..self.from + self.rows.len();
        self.cells.iter_mut().zip(&p.cells).for_each(|(c, other)| c.merge_range(other, range.clone()));
        self.rows.iter_mut().zip(&p.rows[range.clone()]).for_each(|(a, b)| *a += b);
        if !self.firsts.is_empty() {
            let firsts = p.firsts[range.clone()].iter().zip(&p.rows[range]).enumerate();
            firsts.filter(|(_, (_, n))| **n > 0).for_each(|(g, (first, _))| self.firsts[g] = *first);
        }
    }
}
