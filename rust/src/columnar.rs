//! Aggregates column by column. Most statements that group and add up only read plain columns. Taking these out of a
//! block as vectors of integers costs a fraction of building a row for every row of the table.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use crate::agg::{AggPlan, AggSpec, Sieve, estimate, sum_value};
use crate::ast::{Case, Expr};
use crate::calc::{Calc, Kind, Picked, Rows, Source, Vector, squeeze};
use crate::error::Res;
use crate::func::Func;
use crate::groups::{Bits, Collected, Cut, Finder, GroupBy, Key, Packed, Places};
use crate::pool;
use crate::schema::TypeId;
use crate::select::same_expr;
use crate::shard::{BLOCK_SIZE, Shard, View, local_row};
use crate::sort::{SortKey, thread_count};
use crate::table::{SHARDS, Table, long_row, short_row, split_row};
use crate::table_scan::Scan;
use crate::value::{Row, Value};
use crate::with_ints;

/// So much time is worth a thread of its own when groups are combined, in ns.
const SHARE: usize = 50_000;

/// Something that is added up or compared.
#[derive(Clone, Debug)]
struct Val {
    calc: Calc,
    kind: Kind,
    sum: bool,
    best: bool,
}

/// How rows are divided into groups.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Grouping {
    One,
    /// One group for each integer from `lo` on, and one behind them for NULL.
    Dense {
        lo: i64,
        n: usize,
    },
    /// A join finds the group: there are so many.
    Joined(usize),
    Found,
}

/// What the rows of a table say about an integer key. Keys are close to each other, so an array holds them.
#[derive(Debug)]
pub struct Lookup {
    lo: i64,
    /// 0 if there is no row with the key, otherwise depending on `what`.
    slots: Vec<AtomicU32>,
    what: Meaning,
    /// For groups: where the first row of each is.
    firsts: Vec<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Meaning {
    Exists,
    Count,
    /// The number of its group, counted from 1.
    Group,
}

/// An inner join with a table that says something about the integers in a column.
#[derive(Clone)]
pub struct Partner {
    /// Column of the table that is read.
    pub col: usize,
    pub lookup: Arc<Lookup>,
    /// For groups: the scan that `lookup` was made with.
    pub scan: Scan,
}

/// The result of an aggregate.
#[derive(Clone, Copy, Debug)]
enum Out {
    /// The number of rows.
    Rows,
    Val(Func, usize),
    Unique(usize),
}

/// Smallest and largest value that an integer column has or had.
fn bounds(t: &Table, col: usize) -> Option<(i64, i64)> {
    (0..SHARDS)
        .filter_map(|si| t.shard(si).blocks.iter().filter_map(|b| b.cols[col].bounds()).reduce(wider))
        .reduce(wider)
}

fn wider(a: (i64, i64), b: (i64, i64)) -> (i64, i64) {
    (a.0.min(b.0), a.1.max(b.1))
}

impl Lookup {
    /// Read a table by column `key`. `unique`: every key is there at most once. `group`: the rows are grouped by these
    /// slots. `None` if its keys are too far from each other, or for columns this cannot deal with.
    pub fn build(scan: &Scan, key: usize, unique: bool, group: &[Expr]) -> Res<Option<Lookup>> {
        let what = match (group, unique) {
            ([], true) => Meaning::Exists,
            ([], false) => Meaning::Count,
            _ => Meaning::Group,
        };
        let Some(keys) = key_cols(scan, group) else { return Ok(None) };
        let (keys, rows) = (Arc::new(keys), scan.table.estimate());
        let (lo, n) = match bounds(&scan.table, key) {
            None => (0, 0),
            Some((lo, hi)) => match usize::try_from(hi.wrapping_sub(lo) as u64) {
                Ok(n) if n <= (rows * 8 + 4096).min(1 << 24) => (lo, n + 1),
                _ => return Ok(None),
            },
        };
        let slots: Vec<AtomicU32> = (0..n).map(|_| AtomicU32::new(0)).collect();
        let l = Arc::new(Lookup { lo, slots, what, firsts: Vec::new() });
        let (me, to) = (scan.clone(), Arc::clone(&l));
        let ways = if group.is_empty() { thread_count(rows * 4, scan.plan.sink.active) } else { 1 };
        let kinds = Arc::clone(&keys);
        let init = move || (Ok(true), Finder::new(&kinds), Vec::new(), Buffers::default());
        let step = move |(ok, finder, firsts, b): &mut (Res<bool>, Finder, Vec<u32>, Buffers), si| {
            if !matches!(ok, Ok(true)) {
                return;
            }
            let sh = me.table.shard(si);
            *ok = (0..sh.blocks.len()).try_fold(true, |ok, bi| -> Res<bool> {
                me.pick(&sh, bi, &mut b.picked, &mut b.row)?;
                if b.picked.len == 0 || !ok {
                    return Ok(ok);
                }
                let r = Rows { sh: &sh, p: &b.picked, view: me.view };
                let fine = finder.groups(r, &keys, &mut b.vector, &mut b.groups);
                note_firsts(&b.groups, &b.picked, si, firsts);
                Ok(fine && b.vector.gather(r, key, Kind::Int(TypeId::Int8)) && to.enter(&b.vector, &b.groups))
            });
        };
        let parts = pool::fold(SHARDS, ways, init, step, |(ok, _, firsts, _)| (ok, firsts));
        let mut firsts = Vec::new();
        for (ok, f) in parts {
            if !ok? {
                return Ok(None);
            }
            firsts.extend(f);
        }
        Ok(Arc::try_unwrap(l).ok().map(|l| Lookup { firsts, ..l }))
    }

    /// Enter the keys of some rows. False if one is out of range, or a number gets too large.
    fn enter(&self, keys: &Vector, groups: &[u32]) -> bool {
        let mut ok = true;
        for (i, k) in keys.ints.iter().enumerate().filter(|(i, _)| !keys.is_null(*i)) {
            let Some(slot) = self.slots.get(k.wrapping_sub(self.lo) as u64 as usize) else { return false };
            match self.what {
                Meaning::Exists => slot.store(1, Relaxed),
                Meaning::Count => ok &= slot.fetch_add(1, Relaxed) < u32::MAX / 2,
                Meaning::Group => slot.store(groups[i] + 1, Relaxed),
            }
        }
        ok
    }

    /// If every key from one integer to another exists once, that says it all.
    pub fn as_range(&self) -> Option<(i64, i64)> {
        let full = self.what == Meaning::Exists && self.slots.iter().all(|s| s.load(Relaxed) == 1);
        (full && !self.slots.is_empty()).then(|| (self.lo, self.lo + self.slots.len() as i64 - 1))
    }

    /// Drop the rows whose key has no partner. What is known about the others goes into `b`.
    fn apply(&self, b: &mut Buffers) {
        b.found.clear();
        b.places.clear();
        b.places.resize(b.picked.len, 0);
        let mut n = 0;
        for (i, k) in b.vector.ints.iter().enumerate() {
            let at = k.wrapping_sub(self.lo) as u64 as usize;
            let hit = self.slots.get(at).map_or(0, |s| s.load(Relaxed));
            let hit = if b.vector.is_null(i) { 0 } else { hit };
            b.found.push(hit);
            b.places[n] = i as u16;
            n += usize::from(hit != 0);
        }
        b.places.truncate(n);
        if n < b.picked.len {
            b.picked.keep(&b.places);
            squeeze(&mut b.found, &b.places);
            squeeze(&mut b.groups, &b.places);
            squeeze(&mut b.weights, &b.places);
        }
        match self.what {
            Meaning::Exists => {}
            Meaning::Count if b.weights.is_empty() => std::mem::swap(&mut b.weights, &mut b.found),
            Meaning::Count => {
                b.weights.iter_mut().zip(&b.found).for_each(|(w, f)| {
                    let all = u64::from(*w) * u64::from(*f);
                    b.heavy |= all > u64::from(u32::MAX);
                    *w = all as u32;
                });
            }
            Meaning::Group => {
                b.groups.clear();
                b.groups.extend(b.found.iter().map(|f| f.wrapping_sub(1)));
            }
        }
    }
}

/// The group of each row is the distance of its key from `lo`, or `n` for NULL. False if a key is too far away: nobody
/// can see a value that is not within the bounds of its column.
fn dense_groups(sh: &Shard, key: &Calc, lo: i64, n: usize, view: View, b: &mut Buffers) -> bool {
    let p = &b.picked;
    let near = |x: i64| (x.wrapping_sub(lo) as u64) < n as u64;
    b.groups.clear();
    // The bounds of the block say it for all of its values.
    if let Some((col, _)) = key.as_column()
        && let c = &sh.blocks[p.block].cols[col]
        && !p.older
        && c.bounds().is_none_or(|(min, max)| near(min) && near(max))
        && let Some(xs) = c.ints()
    {
        with_ints!(xs, xs => {
            let of = |x: i64| x.wrapping_sub(lo) as u32;
            if p.slots.is_empty() {
                b.groups.extend(xs[..p.len].iter().map(|x| of(i64::from(*x))));
            } else {
                b.groups.extend(p.slots.iter().map(|s| of(i64::from(xs[usize::from(*s)]))));
            }
        });
        if c.nulls().is_some() {
            (0..p.len).filter(|i| c.is_null(p.slot(*i))).for_each(|i| b.groups[i] = n as u32);
        }
        return true;
    }
    if !key.run(Rows { sh, p, view }, &mut b.vector) {
        return false;
    }
    for (i, x) in b.vector.ints.iter().enumerate() {
        let null = b.vector.is_null(i);
        if !null && !near(*x) {
            return false;
        }
        b.groups.push(if null { n as u32 } else { x.wrapping_sub(lo) as u32 });
    }
    true
}

/// Remember where the first row of each new group is.
fn note_firsts(groups: &[u32], p: &Picked, si: usize, firsts: &mut Vec<u32>) {
    for (i, g) in groups.iter().enumerate() {
        if *g as usize == firsts.len() {
            firsts.push(short_row(si, local_row(p.block, p.slot(i))));
        }
    }
}

/// Memory for one block after the other.
#[derive(Default)]
struct Buffers {
    picked: Picked,
    row: Row,
    vector: Vector,
    groups: Vec<u32>,
    /// How many rows of the joins each row stands for. Empty: one.
    weights: Vec<u32>,
    /// A weight did not fit.
    heavy: bool,
    found: Vec<u32>,
    places: Vec<u16>,
}

/// What one thread has found, and what it works with.
#[derive(Default)]
struct Part {
    found: Collected,
    buf: Buffers,
}

/// A statement whose aggregates are calculated here.
struct Job {
    scan: Scan,
    joins: Vec<Partner>,
    keys: Vec<GroupBy>,
    grouping: Grouping,
    vals: Vec<Val>,
    /// What `count(DISTINCT ..)` counts, and where it notes that if bits are enough.
    uniques: Vec<GroupBy>,
    bits: Vec<Option<Bits>>,
    /// Where the result of each aggregate comes from.
    outs: Vec<Out>,
    /// Only the number of rows is wanted.
    counts: bool,
    /// Every column in `vals` holds small integers: a block of them has a sum with 64 bits.
    small: Vec<bool>,
    plan: Arc<AggPlan>,
    /// The scan with the columns of the groups, and which of them the result needs.
    first: Scan,
    keep: Vec<usize>,
    /// The join that finds the groups.
    finder: Option<Arc<Lookup>>,
}

/// How to calculate what rows are grouped by. `None` if one of the expressions is not dealt with.
fn key_cols(scan: &Scan, group: &[Expr]) -> Option<Vec<GroupBy>> {
    let s = source(scan);
    let of = |e: &Expr| {
        if let Some(col) = s.column(e)
            && s.schema.cols[col].ty == TypeId::Text
        {
            return Some(GroupBy::Text(col));
        }
        Calc::for_key(e, s).map(|c| GroupBy::Calc(Arc::new(c)))
    };
    group.iter().map(of).collect()
}

fn source(scan: &Scan) -> Source<'_> {
    Source { schema: &scan.schema, cols: &scan.plan.cols, base: scan.plan.base }
}

/// The argument of an aggregate. FILTER is the same as a CASE around it.
fn argument(s: &AggSpec) -> Expr {
    match &s.filter {
        None => s.arg.clone(),
        Some(f) => {
            let whens = vec![(f.clone(), s.arg.clone())];
            Expr::Case(Box::new(Case { operand: None, whens, other: None }))
        }
    }
}

impl Job {
    /// `None` if the statement needs more than columns.
    fn new(scan: &Scan, a: &Arc<AggPlan>, joins: Vec<Partner>) -> Option<Job> {
        let (mut vals, mut uniques, mut outs): (Vec<Val>, Vec<GroupBy>, Vec<Out>) =
            (Vec::new(), Vec::new(), Vec::new());
        let from = source(scan);
        for s in &a.specs {
            if !s.order.is_empty() || !matches!(s.func, Func::Count | Func::Sum | Func::Avg | Func::Min | Func::Max) {
                return None;
            }
            let one = matches!(&s.arg, Expr::Lit(v) if !v.is_null());
            if s.func == Func::Count && one && s.filter.is_none() && !s.distinct {
                outs.push(Out::Rows);
                continue;
            }
            let arg = argument(s);
            if s.distinct && matches!(s.func, Func::Count) {
                uniques.push(key_cols(scan, std::slice::from_ref(&arg))?.pop()?);
                outs.push(Out::Unique(uniques.len() - 1));
                continue;
            }
            // The smallest of some values is that of the different ones, too.
            if s.distinct && !matches!(s.func, Func::Min | Func::Max) {
                return None;
            }
            let (calc, kind) = match from.column(&arg) {
                Some(col) if s.func == Func::Count => {
                    let kind = Kind::of(&scan.schema.cols[col]).unwrap_or(Kind::Presence);
                    (Calc::Column(col, kind), kind)
                }
                _ => Calc::of(&arg, from)?,
            };
            let sum = matches!(s.func, Func::Sum | Func::Avg);
            if sum && !matches!(kind, Kind::Int(ty) if ty.is_int()) && kind.scale().is_none() {
                return None;
            }
            let same = |v: &Val| calc.as_column().is_some() && v.calc.as_column() == calc.as_column();
            let at = vals.iter().position(same).unwrap_or_else(|| {
                vals.push(Val { calc, kind, sum: false, best: false });
                vals.len() - 1
            });
            vals[at].sum |= sum;
            vals[at].best |= matches!(s.func, Func::Min | Func::Max);
            outs.push(Out::Val(s.func, at));
        }
        if a.group.is_empty() && !a.after.is_empty() {
            return None;
        }
        let joined = joins.iter().find(|j| j.lookup.what == Meaning::Group);
        let finder = joined.map(|j| Arc::clone(&j.lookup));
        let first = joined.map_or(scan, |j| &j.scan).clone();
        let keys = if joined.is_some() { Vec::new() } else { key_cols(scan, &a.group)? };
        let mut grouping = match joined {
            Some(j) => Grouping::Joined(j.lookup.firsts.len()),
            None if keys.is_empty() => Grouping::One,
            None => Grouping::Found,
        };
        if let [GroupBy::Calc(key)] = keys.as_slice() {
            let rows = scan.table.estimate();
            let most = (rows * 4 + 1024).min((rows / 4).max(65_536));
            let whole = key.as_column().is_none_or(|(_, k)| matches!(k, Kind::Int(_)));
            let range = key.range(&|col| Some(bounds(&scan.table, col).unwrap_or((0, 0))));
            if let Some((lo, hi)) = range.filter(|_| whole)
                && let Some(n) = usize::try_from(hi.wrapping_sub(lo) as u64).ok().filter(|n| *n <= most)
            {
                grouping = Grouping::Dense { lo, n: n + 1 };
            }
        }
        // What the result takes from the first row of a group. An array of integers has its key in the place itself.
        let mut keep: Vec<usize> =
            a.group.iter().filter_map(|g| if let Expr::Slot(i) = g { Some(*i) } else { None }).collect();
        let itself = keep.len() == a.group.len();
        let alone = itself && matches!(grouping, Grouping::Dense { .. }) && a.after.iter().all(|s| keep.contains(s));
        keep.extend(&a.after);
        keep.sort_unstable();
        keep.dedup();
        let keep = if alone { Some(Vec::new()) } else { keep.iter().map(|s| own(&first, *s)).collect() }?;
        let bits = |k: &GroupBy| if grouping == Grouping::One { bits_for(scan, k) } else { None };
        let bits = uniques.iter().map(bits).collect();
        let narrow = |k: Kind| matches!(k, Kind::Int(TypeId::Int2 | TypeId::Int4 | TypeId::Date));
        let small = vals.iter().map(|v| v.calc.as_column().is_some_and(|c| narrow(c.1))).collect();
        let (scan, plan) = (scan.clone(), Arc::clone(a));
        let counts = grouping == Grouping::One && vals.is_empty() && uniques.is_empty() && joins.is_empty();
        Some(Job { scan, joins, keys, grouping, vals, uniques, bits, outs, counts, small, plan, first, keep, finder })
    }

    /// The number of groups, as far as it is known before they turn up.
    fn size(&self) -> usize {
        match self.grouping {
            Grouping::One => 1,
            Grouping::Dense { n, .. } => n + 1,
            Grouping::Joined(n) => n,
            Grouping::Found => 0,
        }
    }

    /// Room for `n` groups, beginning with number `from`.
    fn empty(&self, from: usize, n: usize) -> Collected {
        let mut c = Collected::new(&self.keys, from, self.vals.len(), self.uniques.len());
        self.grow(&mut c, n);
        c
    }

    fn part(&self) -> Part {
        Part { found: self.empty(0, self.size()), buf: Buffers::default() }
    }

    fn grow(&self, c: &mut Collected, n: usize) {
        c.rows.resize(n, 0);
        c.cells.iter_mut().zip(&self.vals).for_each(|(c, v)| c.grow(n, (v.sum, v.best)));
        // An integer in an array is its own key, and a join knows where the rows are.
        if self.grouping == Grouping::Found || !self.keep.is_empty() && matches!(self.grouping, Grouping::Dense { .. })
        {
            c.firsts.resize(n, 0);
        }
    }

    /// Take in some blocks, to see how long the others will take and how many groups there are. `None`: there was a value
    /// this cannot deal with.
    fn look(&self, part: &mut Part) -> Res<Option<Look>> {
        let total = self.scan.table.estimate();
        let (begin, mut rows, mut before) = (Instant::now(), 0, (0, 0));
        for si in 0..SHARDS {
            let sh = self.scan.table.shard(si);
            for (bi, b) in sh.blocks.iter().enumerate() {
                if !self.block(&sh, si, bi, part)? {
                    return Ok(None);
                }
                rows += b.rows();
                if rows - before.1 < BLOCK_SIZE {
                    continue;
                }
                let ns = begin.elapsed().as_nanos() as usize;
                let last = (ns - before.0, rows - before.1);
                before = (ns, rows);
                if ns < enough() {
                    continue;
                }
                // New groups take longer than those that are known. If there were many, only the last rows tell how long
                // it will take.
                let found = self.grouping == Grouping::Found;
                let new = found && part.found.rows.len() * 4 > part.found.fed();
                if new && last.1 == rows {
                    continue;
                }
                let (ns, of) = if new { last } else { (ns, rows) };
                let left = total.saturating_sub(rows);
                let ns = (ns as u128 * left as u128 / of as u128) as usize;
                return Ok(Some(Look { shard: si, block: bi + 1, ns }));
            }
        }
        Ok(Some(Look { shard: SHARDS, block: 0, ns: 0 }))
    }

    /// Take in the blocks of a shard from number `from` on. False: there was a value this cannot deal with.
    fn shard(&self, si: usize, from: usize, part: &mut Part) -> Res<bool> {
        let sh = self.scan.table.shard(si);
        for bi in from..sh.blocks.len() {
            if !self.block(&sh, si, bi, part)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn block(&self, sh: &Shard, si: usize, bi: usize, part: &mut Part) -> Res<bool> {
        if self.counts
            && let Some(n) = self.scan.tally(&sh.blocks[bi])
        {
            part.found.rows[0] += n as u64;
            return Ok(true);
        }
        self.scan.pick(sh, bi, &mut part.buf.picked, &mut part.buf.row)?;
        Ok(part.buf.picked.len == 0 || self.picked(sh, si, part))
    }

    /// Take in the rows of a block that were picked.
    fn picked(&self, sh: &Shard, si: usize, part: &mut Part) -> bool {
        let view = self.scan.view;
        let Part { found: part, buf: b } = part;
        b.groups.clear();
        b.weights.clear();
        for j in &self.joins {
            if !b.vector.gather(Rows { sh, p: &b.picked, view }, j.col, Kind::Int(TypeId::Int8)) {
                return false;
            }
            j.lookup.apply(b);
            if b.picked.len == 0 {
                return true;
            }
        }
        if b.heavy {
            return false;
        }
        match self.grouping {
            Grouping::One | Grouping::Joined(_) => {}
            Grouping::Dense { lo, n } => {
                let GroupBy::Calc(key) = &self.keys[0] else { return false };
                if !dense_groups(sh, key, lo, n, view, b) {
                    return false;
                }
                if !part.firsts.is_empty() {
                    for (i, g) in b.groups.iter().enumerate() {
                        part.firsts[*g as usize] = short_row(si, local_row(b.picked.block, b.picked.slot(i)));
                    }
                }
            }
            Grouping::Found => {
                let r = Rows { sh, p: &b.picked, view };
                if !part.finder.groups(r, &self.keys, &mut b.vector, &mut b.groups) {
                    return false;
                }
                let n = part.finder.found();
                if n > part.rows.len() {
                    note_firsts(&b.groups, &b.picked, si, &mut part.firsts);
                    part.rows.resize(n, 0);
                    part.cells.iter_mut().zip(&self.vals).for_each(|(c, v)| c.grow(n, (v.sum, v.best)));
                }
            }
        }
        match (b.groups.is_empty(), b.weights.is_empty()) {
            (true, true) => part.rows[0] += b.picked.len as u64,
            (true, false) => part.rows[0] += b.weights.iter().map(|w| u64::from(*w)).sum::<u64>(),
            (false, true) => b.groups.iter().for_each(|g| part.rows[*g as usize] += 1),
            (false, false) => {
                b.groups.iter().zip(&b.weights).for_each(|(g, w)| part.rows[*g as usize] += u64::from(*w));
            }
        }
        for ((v, c), small) in self.vals.iter().zip(&mut part.cells).zip(&self.small) {
            if !v.calc.run(Rows { sh, p: &b.picked, view }, &mut b.vector) {
                return false;
            }
            c.add(&b.vector, &Places { groups: &b.groups, weights: &b.weights }, part.rows.len(), *small);
        }
        for ((k, u), bits) in self.uniques.iter().zip(&mut part.uniques).zip(&self.bits) {
            let r = Rows { sh, p: &b.picked, view };
            let fine = match (k, bits) {
                (GroupBy::Calc(c), Some(bits)) => c.run(r, &mut b.vector) && bits.add(&b.vector, &mut u.bits),
                _ => u.add(r, k, &mut b.vector, &b.groups),
            };
            if !fine {
                return false;
            }
        }
        true
    }

    /// The row of a group: the columns that were asked for, then the results of the aggregates.
    fn row(&self, p: &Collected, g: usize) -> Row {
        let plan = &*self.first.plan;
        let mut row = Row::with_capacity(plan.width + self.outs.len());
        row.resize(plan.width, Value::Null);
        match (self.grouping, self.keep.as_slice()) {
            (Grouping::One, _) => {}
            (Grouping::Dense { lo, n }, []) => {
                if let ([GroupBy::Calc(key)], [Expr::Slot(slot)]) = (self.keys.as_slice(), self.plan.group.as_slice())
                    && let Some((_, kind)) = key.as_column()
                    && p.from + g < n
                {
                    row[*slot] = kind.value(lo.wrapping_add((p.from + g) as i64));
                }
            }
            (_, keep) => {
                let (si, local) = long_row(self.finder.as_ref().map_or_else(|| p.firsts[g], |l| l.firsts[p.from + g]));
                let (bi, slot) = split_row(local);
                let sh = self.first.table.shard(si);
                for i in keep {
                    row[plan.base + i] = sh.read(bi, slot, plan.cols[*i], self.first.view);
                }
            }
        }
        for (out, spec) in self.outs.iter().zip(&self.plan.specs) {
            let (func, v, c) = match out {
                Out::Rows => {
                    row.push(Value::Int(p.rows[g] as i64));
                    continue;
                }
                Out::Unique(i) => {
                    row.push(Value::Int(p.counts[*i][g] as i64));
                    continue;
                }
                Out::Val(func, i) => (func, &self.vals[*i], &p.cells[*i]),
            };
            let count = p.rows[g] - c.nulls.get(g).copied().unwrap_or(0);
            row.push(match func {
                Func::Count => Value::Int(count as i64),
                _ if count == 0 => Value::Null,
                Func::Min => v.kind.value(c.min[g]),
                Func::Max => v.kind.value(c.max[g]),
                f => sum_value(count, c.total(g), v.kind.scale(), *f == Func::Avg, spec.wide),
            });
        }
        row
    }

    /// A number for group `g` that is the larger the earlier it comes in the order of a sort key. `None` if numbers do
    /// not tell.
    fn rank(&self, p: &Collected, key: &Expr, order: &SortKey, g: usize) -> Option<i128> {
        let none = if order.nulls_first { i128::MAX } else { i128::MIN };
        let out = if let Expr::Slot(s) = key { s.checked_sub(self.first.plan.width) } else { None };
        let n = match out.and_then(|i| self.outs.get(i)) {
            Some(Out::Rows) => i128::from(p.rows[g]),
            Some(Out::Unique(i)) => i128::from(p.counts[*i][g]),
            Some(Out::Val(func, i)) => {
                let c = &p.cells[*i];
                let count = p.rows[g] - c.nulls.get(g).copied().unwrap_or(0);
                match func {
                    Func::Count => i128::from(count),
                    Func::Avg => return None,
                    _ if count == 0 => return Some(none),
                    Func::Min => i128::from(c.min[g]),
                    Func::Max => i128::from(c.max[g]),
                    _ => c.total(g),
                }
            }
            // What the rows are grouped by, if that is a single number.
            None => {
                let ([GroupBy::Calc(_)], [own]) = (self.keys.as_slice(), self.plan.group.as_slice()) else {
                    return None;
                };
                if !same_expr(own, key) {
                    return None;
                }
                match self.grouping {
                    Grouping::Dense { n, .. } if p.from + g == n => return Some(none),
                    Grouping::Dense { lo, .. } => i128::from(lo) + (p.from + g) as i128,
                    Grouping::Found => match p.key(g) {
                        Key::Int(n) => i128::from(n),
                        Key::Null => return Some(none),
                        Key::Text(_) => return None,
                    },
                    _ => return None,
                }
            }
        };
        Some(if order.desc { n } else { -n })
    }

    /// Ranks by the first sort keys, as far as numbers tell them.
    fn ranks(&self, p: &Collected, s: &Sieve, all: &[u32]) -> Option<Vec<(i128, i128)>> {
        let (first, second) = (*all.first()? as usize, 1);
        self.rank(p, &s.keys[0], &s.order[0], first)?;
        let two = s.keys.len() > 1 && self.rank(p, &s.keys[second], &s.order[second], first).is_some();
        let of = |g: &u32| {
            let g = *g as usize;
            let next = if two { self.rank(p, &s.keys[second], &s.order[second], g)? } else { 0 };
            Some((self.rank(p, &s.keys[0], &s.order[0], g)?, next))
        };
        all.iter().map(of).collect()
    }

    /// The groups that the statement may need.
    fn wanted(&self, p: &Collected) -> Vec<u32> {
        let there = |g: &usize| p.rows[*g] > 0 || self.grouping == Grouping::One;
        let mut all: Vec<u32> = (0..p.rows.len()).filter(there).map(|g| g as u32).collect();
        let sieve = self.plan.sieve.as_ref().filter(|s| s.having.is_none() && s.want < all.len() / 2);
        if let Some(s) = sieve
            && let Some(ranks) = self.ranks(p, s, &all)
        {
            let mut best = ranks.clone();
            // Those that are equal to the last one that is wanted may be needed as well.
            let (_, last, _) = best.select_nth_unstable_by(s.want - 1, |a, b| b.cmp(a));
            let last = *last;
            let mut ranks = ranks.into_iter();
            all.retain(|_| ranks.next().is_some_and(|r| r >= last));
        }
        all
    }
}

/// Position of a slot among the columns that a scan reads.
fn own(scan: &Scan, slot: usize) -> Option<usize> {
    slot.checked_sub(scan.plan.base).filter(|i| *i < scan.plan.cols.len())
}

/// The integers of a column in the rows of a shard that count, sorted.
pub fn sorted_ints(scan: &Scan, si: usize, col: usize) -> Res<Vec<i64>> {
    let sh = scan.table.shard(si);
    let (mut b, mut all) = (Buffers::default(), Vec::new());
    for bi in 0..sh.blocks.len() {
        scan.pick(&sh, bi, &mut b.picked, &mut b.row)?;
        b.vector.gather(Rows { sh: &sh, p: &b.picked, view: scan.view }, col, Kind::Int(TypeId::Int8));
        all.extend_from_slice(&b.vector.ints);
    }
    if !all.is_sorted() {
        all.sort_unstable();
    }
    Ok(all)
}

/// The time for `work` that so many threads share. Every second processor usually is a part of another one and adds
/// about a quarter to it.
fn divided(work: usize, ways: usize) -> usize {
    let cores = pool::width().div_ceil(2);
    work * 4 / (ways.min(cores) * 4 + ways.saturating_sub(cores))
}

/// Number of threads that gets through `work` the fastest. `merge` is the time for taking in what one of so many threads
/// has found. Finding it for the first time took each of them about as long. Fewer threads may take an eighth longer.
fn threads_for(work: usize, merge: impl Fn(usize) -> usize, most: usize) -> usize {
    let time = |w: usize| divided(work + 2 * w * merge(w), w) + if w == 1 { 0 } else { 30_000 + 3000 * w };
    let least = (1..=most).map(time).min().unwrap_or(0);
    (1..=most).find(|w| time(*w) <= least + least / 8).unwrap_or(1)
}

/// Bits for the values of a column. `None` if they are too far from each other, or no integers.
fn bits_for(scan: &Scan, k: &GroupBy) -> Option<Bits> {
    let GroupBy::Calc(key) = k else { return None };
    let (lo, hi) = key.range(&|col| Some(bounds(&scan.table, col).unwrap_or((0, 0))))?;
    let n = usize::try_from(hi.wrapping_sub(lo) as u64).ok()?;
    (n < (scan.table.estimate() * 16 + 65_536).min(1 << 28)).then(|| Bits::new(lo, n))
}

/// What the first blocks have shown.
struct Look {
    /// Where the others begin.
    shard: usize,
    block: usize,
    /// The time they take one thread.
    ns: usize,
}

/// So long a first look takes, in ns. Nothing that is finished by then needs more threads.
fn enough() -> usize {
    #[cfg(test)]
    if tests::SHARED.load(Relaxed) {
        return 0;
    }
    250_000
}

/// Combine what several threads have found: each of them puts a share of it together, and makes the rows of its groups.
/// About so many groups are `expected`.
fn combined(job: &Arc<Job>, all: Vec<Packed>, cut: Cut, ways: usize, expected: usize) -> Vec<Row> {
    let (of, shares) = (Arc::clone(job), cut.shares());
    let gather = move |mine: usize| {
        let (from, n) = match cut {
            Cut::Keys(_) => (0, 0),
            Cut::Array(_, each) => (of.size().min(each * mine), each.min(of.size().saturating_sub(each * mine))),
            Cut::Values(_) => (0, usize::from(mine == 0)),
        };
        let mut c = of.empty(from, n);
        c.gather(&all, cut, mine, (of.keys.len(), expected / shares), |c, n| of.grow(c, n));
        c
    };
    if let Cut::Values(_) = cut {
        // Each share has some of the different values.
        let mut parts = pool::map(shares, ways, gather);
        let values: Vec<u64> =
            (0..job.uniques.len()).map(|i| parts.iter().map(|p| p.uniques[i].count()).sum()).collect();
        let mut one = parts.swap_remove(0);
        one.count(&job.bits, true);
        for ((to, n), _) in one.counts.iter_mut().zip(values).zip(&job.bits).filter(|(_, bits)| bits.is_none()) {
            to[0] = n;
        }
        return vec![job.row(&one, 0)];
    }
    let of = Arc::clone(job);
    let rows = pool::map(shares, ways, move |mine| {
        let mut c = gather(mine);
        c.count(&of.bits, false);
        of.wanted(&c).into_iter().map(|g| of.row(&c, g as usize)).collect::<Vec<Row>>()
    });
    rows.into_iter().flatten().collect()
}

/// The rows of the groups of a statement, whose aggregates run past some inner joins. `None` if that takes more than
/// plain columns with integers, decimals or texts.
pub fn run(scan: &Scan, a: &Arc<AggPlan>, joins: Vec<Partner>) -> Res<Option<Vec<Row>>> {
    let Some(job) = Job::new(scan, a, joins) else { return Ok(None) };
    let active = scan.plan.sink.active;
    let mut part = job.part();
    let Some(Look { shard: first, block, ns }) = job.look(&mut part)? else { return Ok(None) };
    let most = thread_count(ns, active);
    // How many groups there may be, and the time for taking one in from another thread.
    let found = job.grouping == Grouping::Found;
    let (total, fed, mut groups) = (scan.table.estimate(), part.found.fed(), part.found.rows.len());
    let mut each = 4 + 4 * job.vals.len();
    if found {
        let key = |k: &GroupBy| if matches!(k, GroupBy::Text(_)) { 90 } else { 50 };
        groups = estimate(total, fed, groups);
        each = 20 + 10 * job.vals.len() + job.keys.iter().map(key).sum::<usize>();
        if most > 1 && groups > total / 4 && groups > 1_000_000 && job.joins.is_empty() {
            // Nearly every row is a group of its own: that is better divided before it is grouped.
            return Ok(None);
        }
    }
    let values: usize = part.found.uniques.iter().map(|u| estimate(total, fed, u.found())).sum();
    // Nobody finds more groups than it sees rows, but an array has them all.
    let own = |w: usize| if found { groups.min(total / w) } else { groups };
    let merge = |w: usize| own(w) * each + 100 * values.min(total / w * job.uniques.len());
    let ways = threads_for(ns, merge, most);
    let shares = (ways * merge(ways) / SHARE).clamp(1, ways);
    #[cfg(test)]
    let (ways, shares) = if tests::SHARED.load(Relaxed) { (5, 7) } else { (ways, shares) };
    // Tables that grow step by step are copied again and again.
    let expected = if found && !part.found.finder.is_near() { own(ways) } else { 0 };
    part.found.finder.reserve(expected);
    if ways == 1 {
        for si in first..SHARDS {
            if !job.shard(si, if si == first { block } else { 0 }, &mut part)? {
                return Ok(None);
            }
        }
        let mut all = part.found;
        all.count(&job.bits, job.grouping == Grouping::One);
        let wanted = job.wanted(&all);
        let n = wanted.len();
        let ways = thread_count(n * (80 + 30 * job.outs.len()), active);
        let pieces = if ways == 1 { 1 } else { ways * 2 };
        let rows = pool::map(pieces, ways, move |k| {
            let some = &wanted[pool::share_start(n, pieces, k)..pool::share_start(n, pieces, k + 1)];
            some.iter().map(|g| job.row(&all, *g as usize)).collect::<Vec<Row>>()
        });
        return Ok(Some(rows.into_iter().flatten().collect()));
    }
    let cut = match job.grouping {
        Grouping::Found => Cut::Keys(shares),
        Grouping::One => Cut::Values(shares),
        _ => Cut::Array(shares, job.size().div_ceil(shares).max(1)),
    };
    let job = Arc::new(job);
    let (init, step) = (Arc::clone(&job), Arc::clone(&job));
    // The thread that comes first goes on with what there is.
    let begun = Mutex::new(Some(part));
    let stop = AtomicBool::new(false);
    let parts = pool::fold(
        SHARDS - first,
        ways,
        move || {
            let begun = begun.lock().unwrap_or_else(PoisonError::into_inner).take();
            let part = begun.unwrap_or_else(|| {
                let mut part = init.part();
                part.found.finder.reserve(expected);
                part
            });
            (part, Ok(true))
        },
        move |(part, ok), i| {
            if matches!(ok, Ok(true)) && !stop.load(Relaxed) {
                *ok = step.shard(first + i, if i == 0 { block } else { 0 }, part);
                if !matches!(ok, Ok(true)) {
                    stop.store(true, Relaxed);
                }
            }
        },
        move |(part, ok)| ok.map(|ok| ok.then(|| Packed::new(part.found, cut))),
    );
    let Some(all) = parts.into_iter().collect::<Res<Option<Vec<Packed>>>>()? else { return Ok(None) };
    Ok(Some(combined(&job, all, cut, ways, groups)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::{Database, Options};
    use crate::session::{Session, Settings};

    /// Several threads combine their groups together, however few these are.
    pub static SHARED: AtomicBool = AtomicBool::new(false);

    #[test]
    fn many_threads_find_the_same_groups_as_one() {
        let db = Arc::new(Database::memory("t", Options::default()));
        let mut s = Session::new(db, Arc::default(), 1, Settings::new(false));
        let mut ask = |sql: &str| -> Vec<Vec<String>> {
            let r = s.exec_sql(sql.as_bytes()).unwrap_or_else(|e| panic!("{sql}: {e}")).pop().unwrap();
            let mut rows: Vec<Vec<String>> = r.rows.iter().map(|r| r.iter().map(Value::to_text).collect()).collect();
            rows.sort();
            rows
        };
        ask("create table g(id int primary key, a int, b text, c bigint, n numeric(12, 2), d date, e text)");
        ask("insert into g select i, nullif(i * 7919 % 211, 5), case when i % 13 > 0 then 'x' || i % 17 end, \
             i % 3 * 10000000000, i % 1000 / 7.0, date '2024-01-01' + i % 5, \
             case when i % 7 > 0 then 'more than sixteen ' || i % 300 || ' bytes' end from generate_series(1, 20000) i");
        ask("delete from g where id % 31 = 0");
        let all = [
            "select a, count(*), sum(c), min(id), max(d), sum(n) from g group by a",
            "select b, count(*), count(a), avg(a), sum(n) from g group by b",
            "select a, b, count(*), sum(id) from g group by a, b",
            "select b, a, d, count(*), max(c), count(n) from g group by b, a, d",
            "select a, d, count(distinct b), count(distinct id % 7), count(*) from g group by a, d",
            "select b, count(*) from g group by b order by count(*) desc limit 4",
            "select id % 5000, b, count(*), sum(a) from g group by 1, 2",
            "select sum(k), count(*) from (select a, b, count(*) k from g where c > 0 group by a, b) q",
            "select a, count(distinct b), count(distinct c), count(n) from g where id % 3 > 0 group by a",
            "select id, a from g group by id having count(*) > 0 order by id limit 7",
            "select x.a, count(*), sum(y.c), min(y.b) from g x join g y on y.id = x.id group by x.a",
            "select x.b, count(*), sum(y.id) from g x join g y on y.a = x.id group by x.id",
            "select e, count(*), sum(c), min(a), max(a), count(distinct a) from g group by e",
            "select e, a, count(distinct b), count(distinct e), sum(n) from g group by e, a",
            "select count(distinct e), count(*), sum(a), count(distinct a), count(distinct c), avg(n) from g",
            "select count(distinct b), count(distinct c * 7), max(c) from g where a > 1000",
            "select id, count(*), max(c * 450000000), sum(c * 450000000) from g group by id % 3, id order by 4 limit 1",
            "select id % 3, sum(c * 450000000) from g group by id % 3",
        ];
        let mut before: Vec<_> = all.iter().map(|q| ask(q)).collect();
        SHARED.store(true, Relaxed);
        let after: Vec<_> = all.iter().map(|q| ask(q)).collect();
        SHARED.store(false, Relaxed);
        for ((q, a), b) in all.iter().zip(&before).zip(&after) {
            assert_eq!(a.len(), b.len(), "{q}");
            // With LIMIT, others that are equal can be chosen.
            assert!(q.contains("limit") || a == b, "{q}");
        }
        assert!(before.swap_remove(3).len() > 10_000);
        for (of, shared) in
            ["a", "c", "id % 977", "n", "d", "a + id", "b", "e"].iter().flat_map(|c| [(c, false), (c, true)])
        {
            let plain = ask(&format!("select count(*) from (select {of} x from g group by 1) q where x is not null"));
            SHARED.store(shared, Relaxed);
            assert_eq!(ask(&format!("select count(distinct {of}) from g")), plain, "{of}");
            SHARED.store(false, Relaxed);
        }
    }
}
