//! Reading the rows of a table that a statement needs: by key, through an index, or with all threads.

use std::ops::Range;
use std::sync::Arc;
use std::time::Instant;

use crate::access::{Ordered, Part, Wanted};
use crate::agg::{AggPlan, Groups, SAMPLE, group_threads, key_hash};
use crate::ast::Expr;
use crate::btree::KEY_WORDS;
use crate::calc::Picked;
use crate::columnar;
use crate::error::Res;
use crate::eval::holds;
use crate::func::Func;
use crate::monitor::Cell;
use crate::pool;
use crate::scanplan::{Pred, ScanPlan, Test, is_int_backed, mark, typed_int};
use crate::schema::{PLACE, TableSchema};
use crate::shard::{BLOCK_SIZE, Block, Shard, Sight, View, local_row};
use crate::sink::{Collected, SharedCut, Sink, collect, gather};
use crate::sort::thread_count;
use crate::table::{SHARDS, Table, long_row, order_mask, short_row, split_row};
use crate::value::{Row, Value};
use crate::with_ints;

/// A scan of one table for one statement.
#[derive(Clone)]
pub struct Scan {
    pub table: Arc<Table>,
    pub schema: Arc<TableSchema>,
    pub plan: Arc<ScanPlan>,
    pub view: View,
    pub cell: Arc<Cell>,
}

/// Keep the slots that meet a condition; without any so far, those of `range`.
#[inline]
fn keep(out: &mut Vec<u16>, range: Option<Range<usize>>, hit: impl Fn(usize) -> bool) {
    let Some(range) = range else { return out.retain(|i| hit(usize::from(*i))) };
    out.resize(range.len(), 0);
    let mut n = 0;
    for i in range {
        out[n] = i as u16;
        n += usize::from(hit(i));
    }
    out.truncate(n);
}

/// Slots from `from` to `to` that meet the first conditions, as far as those can be tested column by column. That is
/// many times as fast as row by row. Returns how many conditions that were.
fn select(preds: &[Pred], b: &Block, from: usize, to: usize, out: &mut Vec<u16>) -> usize {
    out.clear();
    let (mut done, mut all) = (0, Some(from..to));
    for p in preds {
        match p.test {
            Test::Ints { lo, hi, .. } if lo > hi => {
                out.clear();
                return preds.len();
            }
            Test::Ints { col, lo, hi } => {
                let c = &b.cols[col];
                let Some(xs) = c.ints() else { break };
                let known = c.nulls().is_none() && c.bounds().is_some_and(|(min, max)| lo <= min && max <= hi);
                if !known {
                    let width = hi.wrapping_sub(lo) as u64;
                    let hit = |x: i64| (x.wrapping_sub(lo) as u64) <= width;
                    with_ints!(xs, xs => match c.nulls() {
                        None => keep(out, all.take(), |i| hit(i64::from(xs[i]))),
                        Some(_) => keep(out, all.take(), |i| hit(i64::from(xs[i])) && !c.is_null(i)),
                    });
                }
            }
            Test::IntIsNot { col, n } => {
                let c = &b.cols[col];
                let Some(xs) = c.ints() else { break };
                with_ints!(xs, xs => keep(out, all.take(), |i| i64::from(xs[i]) != n && !c.is_null(i)));
            }
            Test::Null { col, negated } => keep(out, all.take(), |i| b.cols[col].is_null(i) != negated),
            _ => break,
        }
        done += 1;
    }
    if let Some(all) = all {
        out.extend(all.map(|i| i as u16));
    }
    done
}

impl Scan {
    fn with_plan(&self, plan: ScanPlan) -> Scan {
        Scan { plan: Arc::new(plan), ..self.clone() }
    }

    #[inline]
    fn load(&self, sh: &Shard, at: (usize, usize), which: &[usize], direct: bool, row: &mut Row) {
        let p = &*self.plan;
        for i in which {
            let col = p.cols[*i];
            if col == PLACE {
                row[p.base + i] = Value::Int(i64::from(short_row(sh.index, local_row(at.0, at.1))));
                continue;
            }
            row[p.base + i] =
                if direct { sh.blocks[at.0].cols[col].get(at.1) } else { sh.read(at.0, at.1, col, self.view) };
        }
    }

    /// Does a row meet the conditions? The first `tested` of them are known to be met.
    #[inline]
    fn passes(&self, sh: &Shard, at: (usize, usize), sight: Sight, tested: usize, row: &mut Row) -> Res<bool> {
        let p = &*self.plan;
        let direct = sight == Sight::Current;
        row.resize(p.width, Value::Null);
        let mut read = false;
        for t in &p.preds[tested..] {
            match t.test.check(&sh.blocks[at.0].cols, at.1).filter(|_| direct) {
                Some(true) => continue,
                Some(false) => return Ok(false),
                None => {}
            }
            // Columns of a test that could not decide are not among those that are always read.
            let known = direct && matches!(t.test, Test::Other);
            if !read || !known {
                self.load(sh, at, if known { &p.test_cols } else { &p.all_test_cols }, direct, row);
                read = true;
            }
            if !holds(&t.expr, row)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// How many rows of a block count, if that is known without looking for them.
    pub fn tally(&self, b: &Block) -> Option<usize> {
        if !b.all_visible(self.view.snap) {
            return None;
        }
        let Some((first, rest)) = self.plan.preds.split_first() else { return Some(b.rows()) };
        match first.test {
            _ if !rest.is_empty() => None,
            Test::Null { col, negated } => {
                let n = b.cols[col].null_count();
                Some(if negated { b.rows() - n } else { n })
            }
            Test::Ints { col, lo, hi } if lo <= hi && b.cols[col].nulls().is_none() => {
                let (min, max) = b.cols[col].bounds()?;
                if max < lo || min > hi {
                    return Some(0);
                }
                if lo <= min && max <= hi {
                    return Some(b.rows());
                }
                let width = hi.wrapping_sub(lo) as u64;
                // Without branches and checks, so that the compiler can use wide registers.
                Some(with_ints!(b.cols[col].ints()?, xs => {
                    let hit = |x: i64| u32::from((x.wrapping_sub(lo) as u64) <= width);
                    xs.iter().fold(0u32, |n, x| n.wrapping_add(hit(i64::from(*x)))) as usize
                }))
            }
            _ => None,
        }
    }

    /// Find the rows of a block that count.
    pub fn pick(&self, sh: &Shard, block: usize, out: &mut Picked, row: &mut Row) -> Res<()> {
        let (p, b) = (&*self.plan, &sh.blocks[block]);
        (out.block, out.len, out.older) = (block, 0, false);
        out.slots.clear();
        let (from, to) = p.block_range(b);
        if from == to {
            return Ok(());
        }
        self.cell.check()?;
        let mut tested = 0;
        if b.all_visible(self.view.snap) {
            if p.preds.is_empty() {
                out.len = b.rows();
                return Ok(());
            }
            tested = select(&p.preds, b, from, to, &mut out.slots);
        } else {
            for slot in from..to {
                let sight = sh.sight(block, slot, self.view);
                if sight != Sight::Hidden {
                    out.slots.push(slot as u16);
                    out.older |= sight == Sight::Older;
                }
            }
        }
        if tested < p.preds.len() {
            let mut n = 0;
            for i in 0..out.slots.len() {
                let at = (block, usize::from(out.slots[i]));
                let sight = if out.older { sh.sight(block, at.1, self.view) } else { Sight::Current };
                if self.passes(sh, at, sight, tested, row)? {
                    out.slots[n] = at.1 as u16;
                    n += 1;
                }
            }
            out.slots.truncate(n);
        }
        out.len = out.slots.len();
        if out.len == b.rows() {
            out.slots.clear();
        }
        Ok(())
    }

    /// Test a row and collect it. The first `tested` conditions are known to be met.
    #[inline]
    fn visit(
        &self,
        (sh, si): (&Shard, usize),
        at: (usize, usize),
        sight: Sight,
        tested: usize,
        row: &mut Row,
        c: &mut Collected,
    ) -> Res<()> {
        let p = &*self.plan;
        let direct = sight == Sight::Current;
        if !self.passes(sh, at, sight, tested, row)? {
            return Ok(());
        }
        if p.ids {
            c.ids.push(short_row(si, local_row(at.0, at.1)));
            return Ok(());
        }
        self.load(sh, at, &p.order_cols, direct, row);
        // Rows on their way into a join compete behind it.
        if p.join.is_none() && c.beaten(row, &p.sink) {
            return Ok(());
        }
        self.load(sh, at, &p.late_cols, direct, row);
        if p.split > 0 {
            if let Some(a) = &p.sink.agg {
                let part = key_hash(a, row, &mut c.key)? % p.split as u64;
                c.parts.resize_with(p.split, Vec::new);
                c.parts[part as usize].push(short_row(si, local_row(at.0, at.1)));
            }
            return Ok(());
        }
        match &p.join {
            Some(j) => j.feed(row, &p.sink, c, &mut []),
            None => c.accept(row, &p.sink),
        }
    }

    /// All rows of a shard.
    fn shard(&self, si: usize, sh: &Shard, shared: Option<&SharedCut>, c: &mut Collected) -> Res<()> {
        let p = &*self.plan;
        let desc = p.lead.is_some() && p.sink.order[0].desc;
        let mut row = Row::new();
        let mut picked = Vec::new();
        for k in 0..sh.blocks.len() {
            // Newer blocks usually hold the larger keys: begin where the best rows are likely to be.
            let bi = if desc { sh.blocks.len() - 1 - k } else { k };
            let b = &sh.blocks[bi];
            let (from, to) = p.block_range(b);
            if from == to {
                continue;
            }
            self.cell.check()?;
            if let Some(s) = shared {
                s.exchange(c);
            }
            let all = b.all_visible(self.view.snap);
            let lead = p.lead.map(|l| &b.cols[l]).filter(|l| l.null_count() == 0);
            let worse = |x: i64, c: &Collected| c.cut_int.is_some_and(|cut| if desc { x < cut } else { x > cut });
            if let Some((min, max)) = lead.and_then(|l| l.bounds())
                && worse(if desc { max } else { min }, c)
            {
                continue;
            }
            // In a column in order, the first row that is not good enough ends the block.
            let in_order = lead.is_some_and(|l| l.is_sorted());
            if all && p.preds.first().is_some_and(|p| p.test.is_columnar()) {
                let tested = select(&p.preds, b, from, to, &mut picked);
                for i in 0..picked.len() {
                    let slot = usize::from(picked[if in_order && desc { picked.len() - 1 - i } else { i }]);
                    if lead.and_then(|l| l.int(slot)).is_some_and(|x| worse(x, c)) {
                        if in_order {
                            break;
                        }
                        continue;
                    }
                    self.visit((sh, si), (bi, slot), Sight::Current, tested, &mut row, c)?;
                    if p.sink.is_full(c) {
                        return Ok(());
                    }
                }
                continue;
            }
            for i in from..to {
                let slot = if in_order && desc { to - 1 - (i - from) } else { i };
                if (in_order || all) && lead.and_then(|l| l.int(slot)).is_some_and(|x| worse(x, c)) {
                    if in_order {
                        break;
                    }
                    continue;
                }
                let sight = if all { Sight::Current } else { sh.sight(bi, slot, self.view) };
                if sight != Sight::Hidden {
                    self.visit((sh, si), (bi, slot), sight, 0, &mut row, c)?;
                    if p.sink.is_full(c) {
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }

    /// Single rows, sorted by their position.
    pub fn rows(&self, ids: &[u32], c: &mut Collected) -> Res<()> {
        let mut row = Row::new();
        for part in ids.chunk_by(|a, b| long_row(*a).0 == long_row(*b).0) {
            self.cell.check()?;
            let si = long_row(part[0]).0;
            let sh = self.table.shard(si);
            for id in part {
                if self.plan.sink.is_full(c) {
                    return Ok(());
                }
                let at = split_row(long_row(*id).1);
                if sh.blocks.get(at.0).is_none_or(|b| at.1 >= b.rows()) {
                    continue;
                }
                let sight = sh.sight(at.0, at.1, self.view);
                if sight != Sight::Hidden {
                    self.visit((&sh, si), at, sight, 0, &mut row, c)?;
                }
            }
        }
        Ok(())
    }

    /// Rows that a scan has to look at in the shards from `first` to `end`, given what has been found.
    fn rows_ahead(&self, first: usize, end: usize, c: &Collected) -> usize {
        let p = &*self.plan;
        let desc = p.sink.order.first().is_some_and(|k| k.desc);
        let of = |b: &Block| {
            let (mut from, mut to) = p.block_range(b);
            if let (Some(cut), Some(lead)) = (c.cut_int, p.lead.map(|l| &b.cols[l]))
                && let Some((min, max)) = lead.bounds().filter(|_| lead.null_count() == 0)
            {
                if if desc { max < cut } else { min > cut } {
                    return 0;
                }
                if lead.is_sorted() {
                    let (lo, hi) = if desc { (cut, i64::MAX) } else { (i64::MIN, cut) };
                    let (a, z) = lead.sorted_range(lo, hi, b.rows());
                    (from, to) = (from.max(a), to.min(z));
                }
            }
            to.saturating_sub(from)
        };
        (first..end).map(|si| self.table.shard(si).blocks.iter().map(of).sum::<usize>()).sum()
    }

    /// MIN and MAX of whole integer and time columns: only blocks whose bounds beat the best value so far have to be
    /// read. `None` if the statement needs anything else.
    fn extremes(&self, a: &AggPlan) -> Option<Collected> {
        let p = &*self.plan;
        if !a.group.is_empty() || a.specs.is_empty() || !p.preds.is_empty() {
            return None;
        }
        let column = |s: &crate::agg::AggSpec| match s.arg {
            Expr::Slot(i) if s.is_plain() && matches!(s.func, Func::Min | Func::Max) => {
                let col = *p.cols.get(i.checked_sub(p.base)?)?;
                is_int_backed(self.schema.cols[col].ty).then_some((col, s.func == Func::Max))
            }
            _ => None,
        };
        let cols: Vec<(usize, bool)> = a.specs.iter().map(column).collect::<Option<_>>()?;
        let mut best: Vec<Option<i64>> = vec![None; cols.len()];
        for si in 0..SHARDS {
            let sh = self.table.shard(si);
            for ((col, max), best) in cols.iter().zip(&mut best) {
                let better = |x: i64, best: &Option<i64>| best.is_none_or(|o| if *max { x > o } else { x < o });
                let n = sh.blocks.len();
                for bi in (0..n).map(|i| if *max { n - 1 - i } else { i }) {
                    let b = &sh.blocks[bi];
                    let c = &b.cols[*col];
                    if !c.bounds().is_some_and(|(lo, hi)| better(if *max { hi } else { lo }, best)) {
                        continue;
                    }
                    let (all, rows) = (b.all_visible(self.view.snap), b.rows());
                    for slot in (0..rows).map(|i| if *max && c.is_sorted() { rows - 1 - i } else { i }) {
                        let sight = if all { Sight::Current } else { sh.sight(bi, slot, self.view) };
                        if sight == Sight::Hidden {
                            continue;
                        }
                        let Some(x) = sh.read_int(bi, slot, *col, self.view, sight) else { continue };
                        if better(x, best) {
                            *best = Some(x);
                        }
                        if c.is_sorted() {
                            break;
                        }
                    }
                }
            }
        }
        let value = |(n, (col, _)): (Option<i64>, &(usize, bool))| {
            n.map_or(Value::Null, |n| typed_int(n, self.schema.cols[*col].ty))
        };
        let mut row = vec![Value::Null; p.width];
        row.extend(best.into_iter().zip(&cols).map(value));
        Some(Collected { grouped: Some(vec![row]), ..Collected::default() })
    }

    /// An index that has the rows in the order that is wanted, and the part of it to read.
    fn ordered_index(&self, w: &Wanted) -> Option<Ordered> {
        let p = &*self.plan;
        let mut best: Option<(usize, Ordered)> = None;
        for ix in self.table.indexes().iter() {
            let part = Part::of(ix, w).unwrap_or(Part::ALL).before_list();
            let mut used = Vec::new();
            let mut desc = false;
            for k in &p.sink.order {
                let Some(&col) = k.slot.checked_sub(p.base).and_then(|i| p.cols.get(i)) else { break };
                if w.single(col).is_some() {
                    continue;
                }
                let j = part.fixed + used.len();
                // The last word can be a hash of several columns.
                let hashed = ix.schema.cols.len() > KEY_WORDS && j + 1 == KEY_WORDS;
                if j >= ix.tree.words() || hashed || ix.schema.cols[j] != col {
                    break;
                }
                let nulls_fit = k.nulls_first == k.desc || !self.schema.cols[col].nullable;
                if !used.is_empty() && desc != k.desc || !nulls_fit {
                    break;
                }
                desc = k.desc;
                let (ty, rule) = ix.kinds()[j];
                used.push((k.slot, ty, rule));
                if order_mask(ty) != -1 {
                    break;
                }
            }
            let score = part.fixed * 8 + used.len();
            if !used.is_empty() && best.as_ref().is_none_or(|b| score > b.0) {
                best = Some((score, Ordered { index: ix.schema.id, part, desc, used }));
            }
        }
        best.map(|b| b.1)
    }

    /// The best rows, read through an index that has them in this order. `None` without such an index, or if the
    /// conditions reject so many rows that reading the table is cheaper: at most `cap` entries are read
    /// (`lean/Efficiency.lean`, section 9).
    fn ordered(&self, w: &Wanted, cap: usize) -> Res<Option<Collected>> {
        let s = &*self.plan.sink;
        if s.limit == 0 || s.limit.saturating_mul(2) > cap {
            return Ok(None);
        }
        let Some(o) = self.ordered_index(w) else { return Ok(None) };
        let mut most = s.limit + s.limit / 4 + 2;
        while most <= cap {
            let mut ids = Vec::new();
            let end = {
                let indexes = self.table.indexes();
                let Some(ix) = indexes.iter().find(|i| i.schema.id == o.index) else { return Ok(None) };
                ix.tree.scan(&o.part.range, o.desc, most, &mut ids)
            };
            ids.sort_unstable();
            ids.dedup();
            let mut c = Collected::default();
            self.rows(&ids, &mut c)?;
            c.trim(s);
            let Some(end) = end else { return Ok(Some(c)) };
            if c.rows.get(s.limit - 1).is_some_and(|last| o.complete(last, &end)) {
                return Ok(Some(c));
            }
            most = most * 4 + 32;
        }
        Ok(None)
    }

    /// ORDER BY a column whose values were stored in order, such as a serial key: rows are spread evenly over the
    /// shards, so the few best ones of the first shard bound a window that should hold enough rows of the others. `None`
    /// if it does not (`lean/Efficiency.lean`, section 9).
    fn first_window(&self) -> Res<Option<Collected>> {
        let p = &*self.plan;
        let Some(lead) = p.lead else { return Ok(None) };
        let limit = p.sink.limit / 32 + 3;
        let one = self.with_plan(ScanPlan { sink: Arc::new(Sink { limit, ..(*p.sink).clone() }), ..p.clone() });
        let mut own = Collected::default();
        {
            let sh = self.table.shard(0);
            if !sh.blocks.last().is_some_and(|b| b.cols[lead].is_sorted()) {
                return Ok(None);
            }
            one.shard(0, &sh, None, &mut own)?;
        }
        if own.rows.len() < limit {
            return Ok(None);
        }
        own.trim(&one.plan.sink);
        let Some(bound) = own.cut_int else { return Ok(None) };
        let mut c = Collected { cut_int: Some(bound), ..Collected::default() };
        if self.rows_ahead(0, 1, &c) * SHARDS * p.row_cost() > 500_000 {
            return Ok(None);
        }
        (0..SHARDS).try_for_each(|si| self.shard(si, &self.table.shard(si), None, &mut c))?;
        c.trim(&p.sink);
        // All rows up to `bound` were seen, so nothing better is missing.
        let key = p.sink.order[0];
        let last = c.rows.get(p.sink.limit.wrapping_sub(1)).and_then(|r| r[key.slot].stored_int());
        Ok(last.filter(|n| if key.desc { *n >= bound } else { *n <= bound }).map(|_| c))
    }

    /// Find out how long the first rows take and how many groups they make.
    fn sample(&self) -> Res<(Collected, usize, usize)> {
        let (mut c, mut row, mut seen) = (Collected::default(), Row::new(), 0);
        let begin = Instant::now();
        for si in 0..SHARDS {
            let sh = self.table.shard(si);
            let Some(b) = sh.blocks.first() else { continue };
            for slot in 0..b.rows().min(SAMPLE - seen) {
                seen += 1;
                let sight = sh.sight(0, slot, self.view);
                if sight != Sight::Hidden {
                    self.visit((&sh, si), (0, slot), sight, 0, &mut row, &mut c)?;
                }
            }
            if seen >= SAMPLE {
                break;
            }
        }
        Ok((c, seen, begin.elapsed().as_nanos() as usize))
    }

    /// Collect the rows that the statement needs. `conditions` are those the plan was made with.
    pub fn run(&self, conditions: &[Expr]) -> Res<Collected> {
        let (t, p) = (&self.table, &*self.plan);
        let s = &*p.sink;
        let plain = p.join.is_none();
        if plain
            && let Some(a) = &s.agg
            && let Some(c) = self.extremes(a)
        {
            return Ok(c);
        }
        let total = t.estimate();
        let top = s.is_top();
        let cap = total / 16 + 32;
        let mut ids = None;
        let placed = p.cols.contains(&PLACE);
        if self.schema.pk_col.is_some() || t.has_indexes() || placed {
            let w = Wanted::new(&self.schema, &p.cols, p.base, conditions, cap);
            if top && plain {
                if t.has_indexes() && s.limit < total {
                    // A few rows are sorted quickly; otherwise an index in the right order comes first.
                    ids = w.candidates(t, &self.schema, cap.min(s.limit * 16 + 256));
                    if ids.is_none()
                        && let Some(c) = self.ordered(&w, total / 32 + 32)?
                    {
                        return Ok(c);
                    }
                }
                if ids.is_none()
                    && s.limit < total / 32
                    && let Some(c) = self.first_window()?
                {
                    return Ok(c);
                }
            }
            if ids.is_none() {
                ids = w.candidates(t, &self.schema, cap);
            }
        }
        let mut c = Collected::default();
        if let Some(ids) = ids {
            self.rows(&ids, &mut c)?;
            if top {
                c.trim(s);
            }
            return Ok(c);
        }
        if top
            && plain
            && p.skip >= 1000
            && let Some(c) = self.deep_page(conditions)?
        {
            return Ok(c);
        }
        if plain
            && !placed
            && let Some(a) = &s.agg
            && let Some(rows) = columnar::run(self, a, Vec::new())?
        {
            return Ok(Collected { grouped: Some(rows), ..Collected::default() });
        }
        self.everything(c, total)
    }

    /// Read the table.
    fn everything(&self, mut c: Collected, total: usize) -> Res<Collected> {
        let (t, p) = (&self.table, &*self.plan);
        let s = &*p.sink;
        let (top, plain) = (s.is_top(), p.join.is_none());
        let cost = p.row_cost();
        let mut next = 0;
        if top && let Some(lead) = p.lead {
            // One shard shows which rows the others have to beat. Often hardly any block is left then.
            let sh = t.shard(0);
            if sh.blocks.last().is_none_or(|b| b.cols[lead].is_sorted())
                || sh.blocks.len() * BLOCK_SIZE * cost <= 250_000
            {
                self.shard(0, &sh, None, &mut c)?;
                next = 1;
            }
            drop(sh);
            c.trim(s);
        }
        let rows = if c.cut_int.is_some() || p.is_narrowed() { self.rows_ahead(next, SHARDS, &c) } else { total };
        let quick = plain && s.agg.is_none() && p.preds.is_empty() && !top && total <= 16_384;
        let mut ways = if quick { 1 } else { thread_count(rows * cost, s.active) };
        if ways > 1
            && let Some(a) = s.agg.as_ref().filter(|a| a.has_groups())
        {
            let (sample, seen, ns) = self.sample()?;
            if plain && !a.group.is_empty() && sample.groups.many() && total < 1 << 31 {
                return self.split(a, ways);
            }
            ways = group_threads(&sample.groups, seen, ns, total, ways);
        }
        // A LIMIT without an order is often satisfied by the first shards.
        let any = s.order.is_empty() && s.limit != usize::MAX;
        let alone = if ways == 1 {
            SHARDS
        } else if any {
            4
        } else {
            0
        };
        while next < alone {
            self.shard(next, &t.shard(next), None, &mut c)?;
            next += 1;
            if s.is_full(&c) {
                return Ok(c);
            }
        }
        if next < SHARDS {
            let shared = p.lead.map(|_| SharedCut::new(s.order[0].desc, c.cut_int));
            let me = self.clone();
            let step = move |c: &mut Collected, i| me.shard(next + i, &me.table.shard(next + i), shared.as_ref(), c);
            let mut parts = collect(SHARDS - next, ways, c.cut_int, s.agg.is_none(), step)?;
            parts.insert(0, c);
            return gather(parts, s);
        }
        if top {
            c.trim(s);
        }
        Ok(c)
    }

    /// ORDER BY an integer or time column with a large OFFSET: the values of that column alone tell which of them are on
    /// the page, and only rows with these are built.
    fn deep_page(&self, conditions: &[Expr]) -> Res<Option<Collected>> {
        let p = &*self.plan;
        let Some(lead) = p.lead else { return Ok(None) };
        let some_null = |si| self.table.shard(si).blocks.iter().any(|b| b.cols[lead].null_count() > 0);
        if (0..SHARDS).any(some_null) {
            return Ok(None);
        }
        let only =
            self.with_plan(ScanPlan { sink: Arc::new(Sink::all(p.width, p.sink.active)), lead: None, ..p.clone() });
        let ways = thread_count(only.rows_ahead(0, SHARDS, &Collected::default()) * 10, p.sink.active);
        let lists = pool::map(SHARDS, ways, move |si| columnar::sorted_ints(&only, si, lead));
        let lists = lists.into_iter().collect::<Res<Vec<Vec<i64>>>>()?;
        let total: usize = lists.iter().map(Vec::len).sum();
        if p.skip >= total {
            return Ok(Some(Collected::default()));
        }
        let key = p.sink.order[0];
        let end = p.sink.limit.min(total) - 1;
        let (first, last) = if key.desc { (total - 1 - end, total - 1 - p.skip) } else { (p.skip, end) };
        let (a, b) = (value_at(&lists, first), value_at(&lists, last));
        // Rows with a better value than the first one of the page.
        let before = if key.desc {
            total - count_upto(&lists, b)
        } else {
            a.checked_sub(1).map_or(0, |x| count_upto(&lists, x))
        };
        let mut page = ScanPlan { skip: 0, ..p.clone() };
        page.sink = Arc::new(Sink { limit: p.sink.limit - before, ..(*p.sink).clone() });
        page.narrow(&self.schema, lead, a, b);
        let mut c = self.with_plan(page).run(conditions)?;
        c.skipped = before;
        Ok(Some(c))
    }

    /// GROUP BY with nearly as many groups as rows: first divide the rows by their key, then each thread makes the
    /// groups of one part, and nothing has to be combined.
    fn split(&self, a: &Arc<AggPlan>, ways: usize) -> Res<Collected> {
        let p = &*self.plan;
        // The first pass reads the columns of the conditions and of the key, the second all that are needed.
        let mut used = vec![false; p.width];
        a.group.iter().for_each(|g| mark(g, &mut used));
        let late_cols = p.late_cols.iter().copied().filter(|i| used[p.base + i]).collect();
        let keys = self.with_plan(ScanPlan { split: ways, late_cols, ..p.clone() });
        let late_cols = [p.late_cols.as_slice(), &p.test_cols].concat();
        let mut rows = ScanPlan { preds: Vec::new(), late_cols, ..p.clone() };
        rows.test_cols.clear();
        rows.all_test_cols.clear();
        let rows = self.with_plan(rows);
        let found = pool::map(SHARDS, ways, move |si| {
            let mut c = Collected::default();
            keys.shard(si, &keys.table.shard(si), None, &mut c).map(|()| c.parts)
        });
        let found = Arc::new(found.into_iter().collect::<Res<Vec<_>>>()?);
        let parts: Vec<Res<Groups>> = pool::map(ways, ways, move |k| {
            let mut own = Collected::default();
            for i in 0..SHARDS {
                // Threads begin at different shards and stay out of each other's way.
                if let Some(ids) = found[(i + k * SHARDS / ways) % SHARDS].get(k) {
                    rows.rows(ids, &mut own)?;
                }
            }
            Ok(own.groups)
        });
        let mut groups = Groups::default();
        for g in parts {
            groups.append(g?);
        }
        Ok(Collected { groups, ..Collected::default() })
    }
}

/// The value with `rank` others before it in sorted lists.
fn value_at(lists: &[Vec<i64>], rank: usize) -> i64 {
    let mut lo = lists.iter().filter_map(|l| l.first()).min().copied().unwrap_or(0);
    let mut hi = lists.iter().filter_map(|l| l.last()).max().copied().unwrap_or(0);
    while lo < hi {
        let mid = lo.midpoint(hi).clamp(lo, hi - 1);
        if count_upto(lists, mid) > rank {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    lo
}

/// Number of values up to `x` in sorted lists.
fn count_upto(lists: &[Vec<i64>], x: i64) -> usize {
    lists.iter().map(|l| l.partition_point(|v| *v <= x)).sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agg::extract;
    use crate::hash::hash_u64;
    use crate::join::HashJoin;
    use crate::keyset::Class;
    use crate::names::{Names, Outer, Params, Scope};
    use crate::parser::parse_expr;
    use crate::schema::{ColDef, IndexKind, IndexSchema, TypeId};
    use crate::shard::KeyRef;
    use crate::sort::{SortKey, sorted};
    use crate::table::{Index, shard_of_key};

    const COLS: [(&str, TypeId); 5] =
        [("id", TypeId::Int4), ("a", TypeId::Int8), ("t", TypeId::Text), ("n", TypeId::Numeric), ("d", TypeId::Date)];

    fn row(id: i64) -> Row {
        let h = hash_u64(id as u64);
        vec![
            Value::Int(id),
            if h % 11 == 0 { Value::Null } else { Value::Int((h >> 8) as i64 % 1000) },
            Value::text(format!("text {}", (h >> 20) % 300)),
            Value::Num(format!("{}.{:02}", (h >> 30) % 500, h % 100).into()),
            Value::Date(id / 40),
        ]
    }

    /// A table in which everything occurs: older versions, deleted rows, and changes that are not committed.
    fn table(n: i64, indexes: &[&[usize]]) -> (Arc<Table>, Vec<Row>) {
        let mut cols: Vec<ColDef> = COLS.iter().map(|(n, t)| ColDef::new(*n, *t)).collect();
        cols[3].set_decl("numeric(12,2)");
        let schema = TableSchema::new(1, "t", cols, Some(0));
        let t = Arc::new(Table::new(schema.clone()));
        for (i, cols) in indexes.iter().enumerate() {
            let ix = IndexSchema {
                id: i as u32 + 1,
                name: format!("i{i}"),
                table_id: 1,
                table_name: "t".into(),
                cols: cols.to_vec(),
                unique: false,
                kind: IndexKind::BTree,
                primary: false,
                pred: String::new(),
                exprs: Vec::new(),
                plain: false,
                order: Vec::new(),
            };
            let mut list = t.indexes_mut();
            list.push(Index::new(ix, &schema, None, Vec::new()));
            t.counted(&list);
        }
        let mut want = Vec::new();
        for id in 0..n {
            let mut r = row(id);
            let mut sh = t.shard_mut(shard_of_key(KeyRef::Int(id)));
            let at = sh.insert(&schema, &r, 0, 5);
            match hash_u64(id as u64 + 7) % 50 {
                // Changed, seen by us.
                0 => {
                    r[1] = Value::Int(id % 1000);
                    sh.update(at, 1, &r[1], 0, 9);
                    want.push(r);
                }
                // Changed later or by somebody else: we see the old value.
                1 => {
                    sh.update(at, 1, &Value::Int(-5), 0, 20);
                    want.push(r);
                }
                2 => {
                    sh.update(at, 1, &Value::Int(-6), 77, 0);
                    sh.update(at, 2, &Value::text("no"), 77, 0);
                    want.push(r);
                }
                3 => sh.delete(&schema, at, 0, 8),
                4 => {
                    sh.delete(&schema, at, 78, 0);
                    want.push(r);
                }
                5 => {
                    let mut late = row(id);
                    late[0] = Value::Int(id + n);
                    drop(sh);
                    let si = shard_of_key(KeyRef::Int(id + n));
                    t.shard_mut(si).insert(&schema, &late, 0, 30);
                    want.push(r);
                }
                _ => want.push(r),
            }
        }
        t.count_rows();
        t.rebuild_indexes();
        (t, want)
    }

    fn texts<'a>(rows: impl IntoIterator<Item = &'a Row>) -> Vec<String> {
        rows.into_iter().map(|r| format!("{r:?}")).collect()
    }

    const VIEW: View = View { tx: 1, snap: 10 };

    fn scope_names() -> Names {
        let cols = COLS.iter().map(|(n, t)| ColDef::new(*n, *t)).collect();
        Names::of_table(&TableSchema::new(1, "t", cols, Some(0)), "t")
    }

    fn bind(sql: &str) -> Expr {
        let (outer, params) = (Outer::default(), Params::default());
        let scope = Scope { names: scope_names(), lenient: false, outer: &outer, params: &params };
        scope.bind(&parse_expr(sql).unwrap()).unwrap()
    }

    fn conditions(sql: &str) -> Vec<Expr> {
        let mut out = Vec::new();
        if !sql.is_empty() {
            crate::scanplan::split_and(bind(sql), &mut out);
        }
        out
    }

    fn scan(t: &Arc<Table>, cond: &[Expr], sink: Sink, active: usize) -> Scan {
        let schema = t.schema();
        let sink = Arc::new(Sink { active, ..sink });
        let plan = ScanPlan::new(&schema, &[0, 1, 2, 3, 4], 0, cond, &[true; 5], sink);
        Scan { table: Arc::clone(t), schema, plan: Arc::new(plan), view: VIEW, cell: Arc::default() }
    }

    const CONDITIONS: [&str; 19] = [
        "",
        "id = 77",
        "a = 5",
        "a between 100 and 120",
        "a > 990",
        "a <= 3 and t <> 'text 5'",
        "a is null",
        "t = 'text 17'",
        "t like 'text 1%'",
        "id < 50 and a < 500",
        "d = date '2000-01-11'",
        "n > 490 and a > 10 and a < 800",
        "a in (1, 2, 3, 700)",
        "a + id < 600",
        "id > 100000000",
        "n < 3 or a = 7 or t = 'text 9'",
        "n = 17.5 or n between 99.985 and 120 and a <> 5",
        "n > 499.994",
        "n >= 12.345 and n < 13.01",
    ];

    /// One test for each table, so that they run at the same time.
    macro_rules! for_each_table {
        ($($check:ident),*) => {
            $(mod $check {
                use super::*;
                #[test]
                fn small() {
                    super::$check(table(3_000, &[]));
                }
                #[test]
                fn small_with_indexes() {
                    super::$check(table(3_000, &[&[1], &[2, 0], &[4, 1]]));
                }
                #[test]
                fn large() {
                    super::$check(table(70_000, &[]));
                }
                #[test]
                fn large_with_indexes() {
                    super::$check(table(70_000, &[&[1], &[4, 1]]));
                }
            })*
        };
    }
    for_each_table!(finds_what_a_naive_scan_finds, the_best_rows, groups_of_a_table);

    fn finds_what_a_naive_scan_finds((t, all): (Arc<Table>, Vec<Row>)) {
        {
            for sql in CONDITIONS {
                let cond = conditions(sql);
                let want: Vec<&Row> = all.iter().filter(|r| cond.iter().all(|c| holds(c, r).unwrap())).collect();
                for active in [1, 1000] {
                    let mut got = scan(&t, &cond, Sink::all(5, 0), active).run(&cond).unwrap().rows;
                    got.sort_by_key(|r| r[0].as_i64());
                    let same = texts(&got) == texts(want.iter().copied());
                    assert!(same, "{sql}: {} of {}", got.len(), want.len());
                }
                // Any rows, but so many.
                let some = Sink { limit: 40, ..Sink::all(5, 0) };
                let got = scan(&t, &cond, some, 1).run(&cond).unwrap().rows;
                assert_eq!(got.len(), want.len().min(40), "{sql}");
                let want = texts(want);
                assert!(texts(&got).iter().all(|r| want.contains(r)), "{sql}");
            }
        }
    }

    fn the_best_rows((t, all): (Arc<Table>, Vec<Row>)) {
        let orders: [&[(usize, bool, bool)]; 7] = [
            &[(0, false, false)],
            &[(0, true, true)],
            &[(1, false, false), (0, false, false)],
            &[(1, true, true), (0, true, true)],
            &[(1, false, true), (0, false, false)],
            &[(4, true, true), (1, true, true), (0, false, false)],
            &[(2, false, false), (0, true, true)],
        ];
        {
            for sql in CONDITIONS {
                let cond = conditions(sql);
                let rows: Vec<Row> =
                    all.iter().filter(|r| cond.iter().all(|c| holds(c, r).unwrap())).cloned().collect();
                for o in orders {
                    let order: Vec<SortKey> = o
                        .iter()
                        .map(|(slot, desc, nulls_first)| SortKey {
                            slot: *slot,
                            desc: *desc,
                            nulls_first: *nulls_first,
                        })
                        .collect();
                    for (skip, limit) in [(0, 1), (0, 10), (500, 20), (2000, 30)] {
                        let want = sorted(rows.clone(), &order, skip + limit, 1);
                        let sink = Sink { order: order.clone(), limit: skip + limit, ..Sink::all(5, 0) };
                        let mut s = scan(&t, &cond, sink, 1);
                        Arc::make_mut(&mut s.plan).skip = skip;
                        let got = s.run(&cond).unwrap();
                        let same = texts(got.rows.iter().skip(skip - got.skipped)) == texts(want.iter().skip(skip));
                        assert!(same, "{sql} by {o:?} from {skip}");
                    }
                }
            }
        }
    }

    fn groups_of_a_table((t, all): (Arc<Table>, Vec<Row>)) {
        {
            for sql in
                ["", "a between 100 and 600", "t like 'text 1%'", "a <> 7 and a + id < 9000", "a is null", "id < 0"]
            {
                let cond = conditions(sql);
                for (group, aggs) in [
                    ("", vec!["count(*)", "sum(a)", "max(t)"]),
                    ("", vec!["min(a)", "max(a)", "max(d)", "min(id)"]),
                    ("a", vec!["count(*)", "sum(n)"]),
                    ("id", vec!["count(*)", "min(t)"]),
                    ("id + a", vec!["sum(a)", "max(id)"]),
                    ("t", vec!["count(distinct a)", "avg(a)"]),
                    ("", vec!["count(*)", "count(a)", "count(t)", "sum(id)", "avg(a)", "min(d)", "max(n)", "avg(n)"]),
                    ("t", vec!["count(*)", "sum(n)", "avg(a)", "min(a)", "max(d)", "count(a)"]),
                    ("d", vec!["max(a)", "count(t)", "sum(a)"]),
                    ("n", vec!["count(*)", "sum(id)"]),
                    ("t, a", vec!["count(*)", "sum(n)", "min(id)"]),
                    ("a, d, t", vec![]),
                ] {
                    let mut plan = AggPlan::default();
                    plan.group.extend(group.split(", ").filter(|g| !g.is_empty()).map(bind));
                    for a in &aggs {
                        extract(&mut bind(a), 5, &mut plan.specs, &scope_names()).unwrap();
                    }
                    plan.after = (0..5).collect();
                    plan.settle();
                    let plan = Arc::new(plan);
                    let mut want = Groups::default();
                    for r in all.iter().filter(|r| cond.iter().all(|c| holds(c, r).unwrap())) {
                        want.feed(r, &plan).unwrap();
                    }
                    let show = |g: Collected| {
                        let rows = g.into_groups(&plan, 5).unwrap();
                        let key =
                            |r: &Row| plan.group.iter().map(|g| crate::eval::value(g, r).unwrap()).collect::<Row>();
                        let mut out: Vec<String> = rows.iter().map(|r| format!("{:?} {:?}", key(r), &r[5..])).collect();
                        out.sort();
                        out
                    };
                    let sink = Sink { agg: Some(Arc::clone(&plan)), ..Sink::all(5, 0) };
                    let got = scan(&t, &cond, sink, 1).run(&cond).unwrap();
                    let want = Collected { groups: want, ..Collected::default() };
                    assert_eq!(show(got), show(want), "{sql} by {group}: {aggs:?}");
                }
            }
        }
    }

    #[test]
    fn aggregates_over_joins_by_integers() {
        let ((t, all), (u, others)) = (table(9_000, &[]), table(900, &[]));
        let schema = t.schema();
        let plan_of = |base: usize, cond: &[Expr]| {
            let moved: Vec<Expr> = cond
                .iter()
                .map(|c| {
                    let mut c = c.clone();
                    c.replace(&mut |x| Ok(if let Expr::Slot(i) = x { Some(Expr::Slot(*i + base)) } else { None }))
                        .unwrap();
                    c
                })
                .collect();
            ScanPlan::new(&schema, &[0, 1, 2, 3, 4], base, &moved, &[true; 10], Arc::new(Sink::all(10, 1)))
        };
        let scan_of = |t: &Arc<Table>, plan: ScanPlan| {
            let (table, schema) = (Arc::clone(t), Arc::clone(&schema));
            Scan { table, schema, plan: Arc::new(plan), view: VIEW, cell: Arc::default() }
        };
        let mut seen = 0;
        for (mine, theirs) in
            ["", "a > 300", "id < 0"].into_iter().flat_map(|a| ["", "a < 500", "t like '%1%'"].map(|b| (a, b)))
        {
            let (mine, theirs) = (conditions(mine), conditions(theirs));
            let meets = |r: &Row, cond: &[Expr]| cond.iter().all(|c| holds(c, r).unwrap());
            // Column of the other table, whether its values are unique, and what the rows are grouped by.
            for (key, unique, group) in [
                (0, true, None),
                (1, false, None),
                (1, false, Some(1)),
                (0, true, Some(7)),
                (0, true, Some(9)),
                (0, true, Some(2)),
            ] {
                let mut plan = AggPlan { group: group.map(Expr::Slot).into_iter().collect(), ..AggPlan::default() };
                for a in ["count(*)", "sum(a)", "count(a)", "max(n)", "avg(id)", "sum(n)"] {
                    extract(&mut bind(a), 10, &mut plan.specs, &scope_names()).unwrap();
                }
                plan.after.extend(group);
                plan.settle();
                let plan = Arc::new(plan);
                let mut want = Groups::default();
                for r in all.iter().filter(|r| meets(r, &mine) && !r[1].is_null()) {
                    for o in others.iter().filter(|o| meets(o, &theirs) && !o[key].is_null() && o[key].same(&r[1])) {
                        want.feed(&[r.as_slice(), o.as_slice()].concat(), &plan).unwrap();
                    }
                }
                let other = scan_of(&u, plan_of(5, &theirs));
                let by = if group.is_some_and(|g| g >= 5) { plan.group.as_slice() } else { &[] };
                let lookup = Arc::new(columnar::Lookup::build(&other, key, unique, by).unwrap().unwrap());
                let main = scan_of(&t, plan_of(0, &mine));
                let got = columnar::run(&main, &plan, vec![columnar::Partner { col: 1, lookup, scan: other }]).unwrap();
                let show = |rows: Vec<Row>| {
                    let mut out: Vec<_> =
                        rows.iter().map(|r| format!("{:?} {:?}", group.map(|g| &r[g]), &r[10..])).collect();
                    out.sort();
                    out
                };
                let want = show(want.finish(&plan, 10).unwrap());
                seen += want.len();
                assert_eq!(show(got.unwrap()), want, "{key} by {group:?}");
            }
        }
        assert!(seen > 2000);
    }

    #[test]
    fn rows_go_through_a_join() {
        let (t, all) = table(20_000, &[]);
        // Partners: two rows for every third `a`.
        let build: Vec<Row> = (0..2000i64)
            .map(|i| {
                let mut r = vec![Value::Null; 7];
                (r[5], r[6]) = (Value::Int(i / 2 * 3), Value::Int(i));
                r
            })
            .collect();
        let j = Arc::new(HashJoin::new(
            Arc::new(build),
            vec![5, 6],
            &[(1, 5)],
            &[Class::Int],
            Vec::new(),
            false,
            Arc::default(),
        ));
        let order = vec![
            SortKey { slot: 0, desc: true, nulls_first: true },
            SortKey { slot: 6, desc: false, nulls_first: false },
        ];
        for limit in [usize::MAX, 25] {
            let sink = Sink { order: if limit == 25 { order.clone() } else { Vec::new() }, limit, ..Sink::all(7, 1) };
            let schema = t.schema();
            let need = [true, true, false, false, false, false, false];
            let mut plan = ScanPlan::new(&schema, &[0, 1, 2, 3, 4], 0, &[], &need, Arc::new(sink));
            plan.join = Some(Arc::clone(&j));
            let s = Scan { table: Arc::clone(&t), schema, plan: Arc::new(plan), view: VIEW, cell: Arc::default() };
            let got = sorted(s.run(&[]).unwrap().rows, &order, limit, 1);
            let mut want = Vec::new();
            for r in &all {
                if let Value::Int(a) = r[1]
                    && a % 3 == 0
                    && a < 3000
                {
                    for k in 0..2 {
                        want.push(vec![
                            r[0].clone(),
                            r[1].clone(),
                            Value::Null,
                            Value::Null,
                            Value::Null,
                            Value::Int(a),
                            Value::Int(a / 3 * 2 + k),
                        ]);
                    }
                }
            }
            let want = sorted(want, &order, limit, 1);
            assert_eq!(got.len(), want.len());
            assert!(texts(&got) == texts(&want));
        }
    }

    #[test]
    fn errors_and_cancellation_end_a_scan() {
        let (t, _) = table(150_000, &[]);
        let cond = conditions("1 / (id - 140000) > 5");
        let e = scan(&t, &cond, Sink::all(5, 0), 1).run(&cond).unwrap_err();
        assert_eq!(e.code, "22012");
    }

    #[test]
    fn values_by_rank() {
        let lists = [vec![1, 3, 3, 9], vec![], vec![i64::MIN, 2, i64::MAX]];
        let mut all: Vec<i64> = lists.iter().flatten().copied().collect();
        all.sort_unstable();
        for (i, v) in all.iter().enumerate() {
            assert_eq!(value_at(&lists, i), *v);
        }
    }
}
