//! B+tree for indexes: keys of up to four words, each with the row it belongs to. Equal keys are allowed.
//!
//! A leaf stores a word as its distance from the smallest one in 32 bits if it can. An entry of an index over one
//! column then takes 8 bytes. `lean/Efficiency.lean`, section 8, has the calculation.

use std::cmp::Ordering;

/// Words of a key; unused ones are 0. The words are compared one after the other.
pub type Key = [i64; KEY_WORDS];

/// Columns of an index with a word of their own. Further ones share the last word.
pub const KEY_WORDS: usize = 4;
pub const LEAF_CAP: usize = 128;
const NODE_CAP: usize = 128;
const NO_LEAF: u32 = u32::MAX;
const NARROW: u64 = u32::MAX as u64;

/// Entries in the order of their keys, each as the words of the key followed by the row.
#[derive(Clone, Debug)]
pub struct Leaf {
    data: Vec<u32>,
    base: Key,
    /// Bit `j` is set if word `j` takes 64 bits instead of the distance to `base[j]`.
    wide: u8,
    len: u32,
    next: u32,
    prev: u32,
}

#[derive(Clone, Debug)]
struct Node {
    /// The first key below each child except for the first one, `words` numbers each.
    keys: Vec<i64>,
    children: Vec<u32>,
    above_leaves: bool,
}

#[derive(Clone, Debug)]
pub struct BPlusTree {
    leaves: Vec<Leaf>,
    nodes: Vec<Node>,
    words: usize,
    root: u32,
    root_is_leaf: bool,
    len: usize,
}

/// Distance between two words, where a <= b.
#[inline]
fn gap(a: i64, b: i64) -> u64 {
    b.wrapping_sub(a) as u64
}

/// A base with room on both sides, so that later keys rarely need a new one.
#[inline]
fn centered(lo: i64, hi: i64) -> i64 {
    lo.saturating_sub(((NARROW - gap(lo, hi)) / 2) as i64)
}

impl Leaf {
    #[inline]
    fn is_wide(&self, j: usize) -> bool {
        self.wide >> j & 1 != 0
    }

    /// Numbers per entry.
    #[inline]
    fn size(&self, words: usize) -> usize {
        words + 1 + (self.wide & ((1 << words) - 1)).count_ones() as usize
    }

    #[inline]
    fn word(&self, at: usize, j: usize) -> i64 {
        if self.is_wide(j) {
            (u64::from(self.data[at]) | u64::from(self.data[at + 1]) << 32) as i64
        } else {
            self.base[j].wrapping_add(i64::from(self.data[at]))
        }
    }

    fn key(&self, words: usize, i: usize) -> Key {
        let mut k = [0; KEY_WORDS];
        let mut at = i * self.size(words);
        for (j, w) in k.iter_mut().enumerate().take(words) {
            *w = self.word(at, j);
            at += 1 + usize::from(self.is_wide(j));
        }
        k
    }

    #[inline]
    fn row(&self, words: usize, i: usize) -> u32 {
        let size = self.size(words);
        self.data[i * size + size - 1]
    }

    /// How many entries have their first `p` words below `key`, or with `equal` also equal to it.
    fn count(&self, words: usize, key: &Key, p: usize, equal: bool) -> usize {
        let n = self.len as usize;
        if p == 0 {
            return if equal { n } else { 0 };
        }
        let size = self.size(words);
        if p == 1 && !self.is_wide(0) {
            // The common case: compare 32 bits.
            if key[0] < self.base[0] {
                return 0;
            }
            let Ok(want) = u32::try_from(gap(self.base[0], key[0])) else { return n };
            return partition(n, |i| self.data[i * size] < want || equal && self.data[i * size] == want);
        }
        partition(n, |i| {
            let mut at = i * size;
            for (j, want) in key.iter().enumerate().take(p) {
                match self.word(at, j).cmp(want) {
                    Ordering::Equal => at += 1 + usize::from(self.is_wide(j)),
                    c => return c.is_lt(),
                }
            }
            equal
        })
    }

    fn push(&mut self, words: usize, key: &Key, row: u32) {
        for (j, w) in key.iter().enumerate().take(words) {
            if self.is_wide(j) {
                self.data.extend_from_slice(&[*w as u32, (*w as u64 >> 32) as u32]);
            } else {
                self.data.push(gap(self.base[j], *w) as u32);
            }
        }
        self.data.push(row);
        self.len += 1;
    }

    fn fits(&self, words: usize, key: &Key) -> bool {
        (0..words).all(|j| self.is_wide(j) || key[j] >= self.base[j] && gap(self.base[j], key[j]) <= NARROW)
    }

    /// A leaf with some entries in the order of their keys.
    fn pack(words: usize, entries: impl Iterator<Item = (Key, u32)> + Clone) -> Leaf {
        let mut lo = [i64::MAX; KEY_WORDS];
        let mut hi = [i64::MIN; KEY_WORDS];
        let mut n = 0;
        for (k, _) in entries.clone() {
            for j in 0..words {
                lo[j] = lo[j].min(k[j]);
                hi[j] = hi[j].max(k[j]);
            }
            n += 1;
        }
        let mut leaf = Leaf { data: Vec::new(), base: [0; KEY_WORDS], wide: 0, len: 0, next: NO_LEAF, prev: NO_LEAF };
        for j in 0..words {
            if n > 0 && gap(lo[j], hi[j]) > NARROW {
                leaf.wide |= 1 << j;
            } else if n > 0 {
                leaf.base[j] = centered(lo[j], hi[j]);
            }
        }
        leaf.data.reserve_exact(n * leaf.size(words));
        entries.for_each(|(k, row)| leaf.push(words, &k, row));
        leaf
    }

    /// The same for keys of one word, without looking at all of them first.
    pub fn pack_one(entries: &[(i64, u32)]) -> Leaf {
        Leaf::pack_sorted(
            entries.len(),
            entries.first().map_or(0, |e| e.0),
            entries.last().map_or(0, |e| e.0),
            entries.iter().copied(),
        )
    }

    /// The same for keys of several words.
    pub fn pack_keys(words: usize, entries: impl Iterator<Item = (Key, u32)> + Clone) -> Leaf {
        Leaf::pack(words, entries)
    }

    /// A leaf with `n` entries of one word between `lo` and `hi`.
    pub fn pack_sorted(n: usize, lo: i64, hi: i64, entries: impl Iterator<Item = (i64, u32)>) -> Leaf {
        let wide = gap(lo, hi) > NARROW;
        let base = if wide { 0 } else { centered(lo, hi) };
        let mut data = Vec::with_capacity(n * if wide { 3 } else { 2 });
        for (k, row) in entries {
            if wide {
                data.extend_from_slice(&[k as u32, (k as u64 >> 32) as u32, row]);
            } else {
                data.extend_from_slice(&[gap(base, k) as u32, row]);
            }
        }
        Leaf { data, base: [base, 0, 0, 0], wide: u8::from(wide), len: n as u32, next: NO_LEAF, prev: NO_LEAF }
    }
}

/// How many of `n` things meet a condition that the first ones meet and the others do not.
#[inline]
fn partition(n: usize, mut below: impl FnMut(usize) -> bool) -> usize {
    let (mut lo, mut hi) = (0, n);
    while lo < hi {
        let mid = (lo + hi) / 2;
        if below(mid) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

impl Node {
    fn count(&self, words: usize, key: &Key, p: usize, equal: bool) -> usize {
        let n = self.children.len() - 1;
        if p == 0 {
            return if equal { n } else { 0 };
        }
        partition(n, |i| match self.keys[i * words..i * words + p].cmp(&key[..p]) {
            Ordering::Equal => equal,
            c => c.is_lt(),
        })
    }
}

/// A part of an index: keys from the first `nlo` words of `lo` to the first `nhi` words of `hi`, both included.
#[derive(Clone, Copy, Debug)]
pub struct Range {
    pub lo: Key,
    pub nlo: usize,
    pub hi: Key,
    pub nhi: usize,
}

impl Range {
    /// All keys that begin with this word.
    pub fn word(w: i64) -> Range {
        Range { lo: [w, 0, 0, 0], nlo: 1, hi: [w, 0, 0, 0], nhi: 1 }
    }
}

impl BPlusTree {
    /// An empty tree for keys of `words` words.
    pub fn new(words: usize) -> BPlusTree {
        let leaf = Leaf::pack(words, std::iter::empty());
        BPlusTree { leaves: vec![leaf], nodes: Vec::new(), words, root: 0, root_is_leaf: true, len: 0 }
    }

    pub fn words(&self) -> usize {
        self.words
    }

    /// Number of entries.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// A tree with entries in the order of their keys.
    pub fn build(words: usize, entries: &[(Key, u32)]) -> BPlusTree {
        let leaves = entries.chunks(LEAF_CAP).map(|c| Leaf::pack(words, c.iter().copied())).collect();
        BPlusTree::from_leaves(words, leaves)
    }

    /// A tree with entries of one word in their order.
    pub fn build_one(entries: &[(i64, u32)]) -> BPlusTree {
        BPlusTree::from_leaves(1, entries.chunks(LEAF_CAP).map(Leaf::pack_one).collect())
    }

    /// Put leaves, in their order, into a tree.
    pub fn from_leaves(words: usize, mut leaves: Vec<Leaf>) -> BPlusTree {
        if leaves.is_empty() {
            return BPlusTree::new(words);
        }
        let last = leaves.len() - 1;
        for (k, l) in leaves.iter_mut().enumerate() {
            l.prev = if k > 0 { k as u32 - 1 } else { NO_LEAF };
            l.next = if k < last { k as u32 + 1 } else { NO_LEAF };
        }
        // The first key below each part of the level that was built last.
        let mut firsts: Vec<Key> = leaves.iter().map(|l| l.key(words, 0)).collect();
        let len = leaves.iter().map(|l| l.len as usize).sum();
        let mut bt = BPlusTree { leaves, nodes: Vec::new(), words, root: 0, root_is_leaf: true, len };
        let mut base = 0;
        while firsts.len() > 1 {
            let made = bt.nodes.len();
            for (i, group) in firsts.chunks(NODE_CAP).enumerate() {
                let first = base + i * NODE_CAP;
                bt.nodes.push(Node {
                    keys: group[1..].iter().flat_map(|k| k[..words].iter().copied()).collect(),
                    children: (first..first + group.len()).map(|c| c as u32).collect(),
                    above_leaves: bt.root_is_leaf,
                });
            }
            firsts = firsts.into_iter().step_by(NODE_CAP).collect();
            base = made;
            bt.root_is_leaf = false;
        }
        bt.root = bt.nodes.len().saturating_sub(1) as u32;
        bt
    }

    /// The rows of all keys that occur more than once, except for keys with the word `null` for one of the first
    /// `exact` columns. The tree has to be as it was built: then the leaves follow each other.
    pub fn equal_runs(&self, exact: usize, null: i64) -> Vec<Vec<u32>> {
        let w = self.words;
        let mut out: Vec<Vec<u32>> = Vec::new();
        let (mut before, mut first, mut open) = ([0; KEY_WORDS], None, false);
        for l in &self.leaves {
            for i in 0..l.len as usize {
                let (k, row) = (l.key(w, i), l.row(w, i));
                match (first, out.last_mut()) {
                    (Some(_), Some(run)) if k == before && open => run.push(row),
                    (Some(f), _) if k == before => {
                        open = !k[..exact.min(w)].contains(&null);
                        if open {
                            out.push(vec![f, row]);
                        }
                    }
                    _ => (before, first, open) = (k, Some(row), false),
                }
            }
        }
        out
    }

    /// The leaf where keys with the first `p` words of `key` begin, or with `last` end.
    fn leaf_of(&self, key: &Key, p: usize, last: bool) -> usize {
        let (mut at, mut is_leaf) = (self.root as usize, self.root_is_leaf);
        while !is_leaf {
            let node = &self.nodes[at];
            is_leaf = node.above_leaves;
            at = node.children[node.count(self.words, key, p, last)] as usize;
        }
        at
    }

    pub fn insert(&mut self, key: Key, row: u32) {
        let w = self.words;
        let mut path = Vec::new();
        let (mut at, mut is_leaf) = (self.root as usize, self.root_is_leaf);
        while !is_leaf {
            let pos = self.nodes[at].count(w, &key, w, true);
            path.push((at, pos));
            is_leaf = self.nodes[at].above_leaves;
            at = self.nodes[at].children[pos] as usize;
        }
        self.len += 1;
        let leaf = &mut self.leaves[at];
        let n = leaf.len as usize;
        let pos = leaf.count(w, &key, w, true);
        if n > 0 && n < LEAF_CAP && leaf.fits(w, &key) {
            leaf.push(w, &key, row);
            let size = leaf.size(w);
            leaf.data[pos * size..].rotate_right(size);
            return;
        }
        let mut all: Vec<(Key, u32)> = (0..n).map(|i| (leaf.key(w, i), leaf.row(w, i))).collect();
        all.insert(pos, (key, row));
        let (prev, next) = (leaf.prev, leaf.next);
        if n < LEAF_CAP {
            *leaf = Leaf { prev, next, ..Leaf::pack(w, all.iter().copied()) };
            return;
        }
        // A new largest key only takes itself along: ascending keys leave full leaves behind.
        let ascending = next == NO_LEAF && pos == n;
        let (left, right) = all.split_at(if ascending { n } else { n.div_ceil(2) });
        let child = self.leaves.len() as u32;
        self.leaves[at] = Leaf { prev, next: child, ..Leaf::pack(w, left.iter().copied()) };
        self.leaves.push(Leaf { prev: at as u32, next, ..Leaf::pack(w, right.iter().copied()) });
        if next != NO_LEAF {
            self.leaves[next as usize].prev = child;
        }
        self.add_child(path, right[0].0, child, ascending);
    }

    /// Insert entries in the order of their keys. Those for one leaf go in together.
    pub fn insert_sorted(&mut self, entries: &[(Key, u32)]) {
        let w = self.words;
        if self.is_empty() && !entries.is_empty() {
            *self = BPlusTree::build(w, entries);
            return;
        }
        let mut from = 0;
        while let Some((key, _)) = entries.get(from) {
            let (path, at, end) = self.path_to(key);
            // Behind the last leaf that fits into this one.
            let to = match end {
                Some(end) => from + entries[from..].partition_point(|e| e.0[..w] < end[..w]),
                None => entries.len(),
            };
            // A very long run is divided, so that leaves are not copied together first.
            let to = to.min(from + 64 * LEAF_CAP).max(from + 1);
            if to - from < 3 {
                entries[from..to].iter().for_each(|(k, row)| self.insert(*k, *row));
                from = to;
                continue;
            }
            let (leaf, new) = (&self.leaves[at], &entries[from..to]);
            let n = leaf.len as usize;
            let (prev, next) = (leaf.prev, leaf.next);
            let mut all: Vec<(Key, u32)> = Vec::with_capacity(n + new.len());
            let mut i = 0;
            for e in new {
                while i < n && leaf.key(w, i)[..w] <= e.0[..w] {
                    all.push((leaf.key(w, i), leaf.row(w, i)));
                    i += 1;
                }
                all.push(*e);
            }
            all.extend((i..n).map(|i| (leaf.key(w, i), leaf.row(w, i))));
            self.len += new.len();
            from = to;
            // At the end, where later keys go behind these, leaves are filled; elsewhere they keep some room.
            let size = if next == NO_LEAF || all.len() <= LEAF_CAP { LEAF_CAP } else { LEAF_CAP * 3 / 4 };
            let mut parts = all.chunks(size);
            let first = parts.next().unwrap_or_default();
            self.leaves[at] = Leaf { prev, next, ..Leaf::pack(w, first.iter().copied()) };
            let (mut left, mut path) = (at, path);
            for part in parts {
                let child = self.leaves.len() as u32;
                self.leaves[left].next = child;
                self.leaves.push(Leaf { prev: left as u32, next, ..Leaf::pack(w, part.iter().copied()) });
                if next != NO_LEAF {
                    self.leaves[next as usize].prev = child;
                }
                self.add_child(path, part[0].0, child, next == NO_LEAF);
                // The nodes above may have been divided: look for the place behind this leaf again.
                left = child as usize;
                path = self.path_to(&part[0].0).0;
            }
        }
    }

    /// The way to the leaf where a key belongs: the nodes with the places of their children, the leaf, and the first key
    /// behind it, if there is one.
    fn path_to(&self, key: &Key) -> (Vec<(usize, usize)>, usize, Option<Key>) {
        let w = self.words;
        let (mut path, mut end) = (Vec::new(), None);
        let (mut at, mut is_leaf) = (self.root as usize, self.root_is_leaf);
        while !is_leaf {
            let node = &self.nodes[at];
            let pos = node.count(w, key, w, true);
            path.push((at, pos));
            if pos + 1 < node.children.len() {
                let mut k = [0; KEY_WORDS];
                k[..w].copy_from_slice(&node.keys[pos * w..(pos + 1) * w]);
                end = Some(k);
            }
            is_leaf = node.above_leaves;
            at = node.children[pos] as usize;
        }
        (path, at, end)
    }

    /// Enter a new node to the right of the one at the end of `path`, and split the nodes above as needed.
    fn add_child(&mut self, mut path: Vec<(usize, usize)>, mut sep: Key, mut child: u32, ascending: bool) {
        let w = self.words;
        let mut above_leaves = true;
        while let Some((parent, at)) = path.pop() {
            let made = self.nodes.len() as u32;
            let node = &mut self.nodes[parent];
            node.keys.splice(at * w..at * w, sep[..w].iter().copied());
            node.children.insert(at + 1, child);
            let total = node.children.len();
            if total <= NODE_CAP {
                return;
            }
            let cut = if ascending { total - 1 } else { total / 2 };
            let children = node.children.split_off(cut);
            let keys = node.keys.split_off(cut * w);
            sep[..w].copy_from_slice(&node.keys[(cut - 1) * w..]);
            node.keys.truncate((cut - 1) * w);
            let right = Node { keys, children, above_leaves: node.above_leaves };
            self.nodes.push(right);
            child = made;
            above_leaves = false;
        }
        self.nodes.push(Node { keys: sep[..w].to_vec(), children: vec![self.root, child], above_leaves });
        self.root = self.nodes.len() as u32 - 1;
        self.root_is_leaf = false;
    }

    /// Number of entries in a range, or something larger than `max`. Looks at leaves, not at entries.
    pub fn count(&self, r: &Range, max: usize) -> usize {
        let mut leaf = &self.leaves[self.leaf_of(&r.lo, r.nlo, false)];
        let mut n = 0;
        loop {
            let from = leaf.count(self.words, &r.lo, r.nlo, false);
            let to = leaf.count(self.words, &r.hi, r.nhi, true);
            n += to.saturating_sub(from);
            if to < leaf.len as usize || n > max || leaf.next == NO_LEAF {
                return n;
            }
            leaf = &self.leaves[leaf.next as usize];
        }
    }

    /// Append the rows in a range to `out` in the order of their keys, or backwards. Stops as soon as `out` holds
    /// `max` rows and then returns the last key.
    pub fn scan(&self, r: &Range, desc: bool, max: usize, out: &mut Vec<u32>) -> Option<Key> {
        let w = self.words;
        let first = if desc { self.leaf_of(&r.hi, r.nhi, true) } else { self.leaf_of(&r.lo, r.nlo, false) };
        let mut leaf = &self.leaves[first];
        loop {
            let from = leaf.count(w, &r.lo, r.nlo, false);
            let to = leaf.count(w, &r.hi, r.nhi, true);
            let take = to.saturating_sub(from).min(max.saturating_sub(out.len()));
            out.extend((0..take).map(|i| leaf.row(w, if desc { to - 1 - i } else { from + i })));
            if out.len() >= max {
                return Some(leaf.key(w, if desc { to - take } else { from + take - 1 }));
            }
            let next = if desc { leaf.prev } else { leaf.next };
            if next == NO_LEAF || if desc { from > 0 } else { to < leaf.len as usize } {
                return None;
            }
            leaf = &self.leaves[next as usize];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::hash_u64;

    #[test]
    fn duplicates_and_ranges_match_a_list() {
        let mut bt = BPlusTree::new(1);
        let mut model = Vec::new();
        let mut seed = 7;
        for step in 0..6000u32 {
            seed = hash_u64(seed + u64::from(step));
            let key = (seed % 40) as i64 - 20;
            bt.insert([key, 0, 0, 0], step);
            model.push((key, step));
        }
        for lo in -21..21 {
            for width in [0, 1, 7] {
                let r = Range { lo: [lo, 0, 0, 0], nlo: 1, hi: [lo + width, 0, 0, 0], nhi: 1 };
                let mut want: Vec<u32> =
                    model.iter().filter(|e| (lo..=lo + width).contains(&e.0)).map(|e| e.1).collect();
                want.sort_unstable();
                assert_eq!(bt.count(&r, usize::MAX), want.len());
                for desc in [false, true] {
                    let mut out = Vec::new();
                    assert!(bt.scan(&r, desc, usize::MAX, &mut out).is_none());
                    out.sort_unstable();
                    assert_eq!(out, want);
                }
            }
        }
    }

    #[test]
    fn sorted_batches_are_the_same_as_single_keys() {
        for (words, spread) in [(1, 50u64), (1, 1 << 40), (2, 900), (3, 5)] {
            let (mut one, mut many) = (BPlusTree::new(words), BPlusTree::new(words));
            let mut seed = 7u64;
            for (round, size) in [300usize, 5, 2000, 128, 1, 40_000, 700, 129].into_iter().enumerate() {
                let mut batch: Vec<(Key, u32)> = (0..size)
                    .map(|i| {
                        seed = crate::hash::hash_u64(seed + 1);
                        let mut k = [0; KEY_WORDS];
                        for (j, x) in k.iter_mut().enumerate().take(words) {
                            *x = (seed.rotate_left(j as u32 * 21) % spread) as i64 - spread as i64 / 2;
                            // Some batches go behind everything else.
                            *x += if round % 3 == 2 { spread as i64 * round as i64 } else { 0 };
                        }
                        (k, (round * 100_000 + i) as u32)
                    })
                    .collect();
                batch.sort_unstable();
                batch.iter().for_each(|(k, r)| one.insert(*k, *r));
                many.insert_sorted(&batch);
                assert_eq!(one.len(), many.len());
                let whole = Range { lo: [0; KEY_WORDS], nlo: 0, hi: [0; KEY_WORDS], nhi: 0 };
                let rows = |t: &BPlusTree, desc| {
                    let mut out = Vec::new();
                    t.scan(&whole, desc, usize::MAX, &mut out);
                    out
                };
                let (mut a, mut b) = (rows(&one, false), rows(&many, false));
                let mut back = rows(&many, true);
                back.reverse();
                assert_eq!(back, b, "backwards");
                // Every key is found from the top as well.
                for (k, r) in batch.iter().step_by(37) {
                    let mut out = Vec::new();
                    many.scan(&Range { lo: *k, nlo: words, hi: *k, nhi: words }, false, usize::MAX, &mut out);
                    assert!(out.contains(r));
                    assert_eq!(out.len(), one.count(&Range { lo: *k, nlo: words, hi: *k, nhi: words }, usize::MAX));
                }
                a.sort_unstable();
                b.sort_unstable();
                assert_eq!(a, b);
            }
        }
    }

    fn test_key(i: u64) -> (Key, u32) {
        let h = hash_u64(i);
        let a = match h % 5 {
            0 => i64::MAX,
            1 => i64::MIN,
            2 => (h >> 8) as i64,
            _ => (h % 9) as i64,
        };
        ([a, (h >> 20) as i64 % 3 - 1, (h >> 11) as i64, 0], i as u32)
    }

    #[test]
    fn keys_of_several_words_with_extreme_values() {
        let mut all: Vec<_> = (0..5000).map(test_key).collect();
        let mut grown = BPlusTree::new(3);
        all.iter().for_each(|(k, r)| grown.insert(*k, *r));
        all.sort_by_key(|e| e.0);
        let mut built = BPlusTree::build(3, &all);
        // Later entries have to find their place in a built tree as well.
        for (k, r) in (5000..7000).map(test_key) {
            grown.insert(k, r);
            built.insert(k, r);
            all.push((k, r));
        }
        all.sort_by_key(|e| e.0);
        let everything = Range { lo: [0; 4], nlo: 0, hi: [0; 4], nhi: 0 };
        for bt in [&grown, &built] {
            assert_eq!(bt.len(), all.len());
            for desc in [false, true] {
                let mut out = Vec::new();
                assert!(bt.scan(&everything, desc, usize::MAX, &mut out).is_none());
                let mut want: Vec<u32> = all.iter().map(|e| e.1).collect();
                if desc {
                    want.reverse();
                }
                assert_eq!(out, want);
                // Bounds on one and two words, and a stop in between.
                for x in [i64::MIN, 0, 4, i64::MAX] {
                    let r = Range { lo: [x, 0, 0, 0], nlo: 2, hi: [x, 0, 0, 0], nhi: 1 };
                    let mut want: Vec<u32> = all.iter().filter(|e| e.0[0] == x && e.0[1] >= 0).map(|e| e.1).collect();
                    if desc {
                        want.reverse();
                    }
                    let mut some = Vec::new();
                    assert!(bt.scan(&r, desc, usize::MAX, &mut some).is_none());
                    assert_eq!(some, want);
                    some.clear();
                    let last = bt.scan(&r, desc, 10, &mut some).unwrap();
                    assert_eq!(some, want[..10]);
                    assert_eq!(last, all.iter().find(|e| e.1 == want[9]).unwrap().0);
                }
            }
        }
    }

    #[test]
    fn ascending_keys_fill_their_leaves() {
        let mut bt = BPlusTree::new(1);
        (0..100_000).for_each(|i| bt.insert([i * 3, 0, 0, 0], i as u32));
        assert!(bt.leaves.len() <= 100_000 / LEAF_CAP + 2);
        let one: Vec<(i64, u32)> = (0..100_000).map(|i| (i * 3, i as u32)).collect();
        let built = BPlusTree::build_one(&one);
        for k in [0, 3, 4, 299_997, 299_998, -1] {
            let n = usize::from((0..300_000).contains(&k) && k % 3 == 0);
            assert_eq!((bt.count(&Range::word(k), 9), built.count(&Range::word(k), 9)), (n, n), "{k}");
        }
    }
}
