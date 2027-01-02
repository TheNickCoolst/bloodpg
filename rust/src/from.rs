//! FROM: opening tables and subqueries, and joining them.

use std::sync::Arc;

use crate::access::Wanted;
use crate::agg::{AggPlan, Groups, group_threads, key_hash, merge_all};
use crate::ast::{BinOp, Expr, Functions, InSet, Join, JoinKind, SelectItem, SelectStmt, TableRef};
use crate::catalog;
use crate::columnar::{self, Lookup, Partner};
use crate::dml::CTID;
use crate::error::{Res, pg_err};
use crate::eval::holds;
use crate::fail;
use crate::func::Func;
use crate::join::{HashJoin, JoinSpec, join_rows};
use crate::keyset::{Class, KeySet};
use crate::names::{Name, Names, OutCol, Outer, Scope, Shared, condition, expr_type, needs_session};
use crate::pool;
use crate::scanplan::{ScanPlan, is_int_backed, mark, split_and};
use crate::schema::{PLACE, TableSchema, TypeId, short_name};
use crate::select::{Ask, Cx, NameSet, common_type, eval_live, prepare, select};
use crate::sink::{Collected, Sink};
use crate::sort::{drop_rows, thread_count};
use crate::table::TableUse;
use crate::table_scan::Scan;
use crate::value::{Row, Value, coerce};

/// Something in FROM: a table that is read when it is its turn, or rows that are there already.
pub struct Source {
    table: Option<TableUse>,
    pub schema: Arc<TableSchema>,
    /// Columns of the table that the statement uses. They are in the slots from `base` on.
    pub cols: Vec<usize>,
    pub base: usize,
    len: usize,
    rows: Arc<Vec<Row>>,
    /// About how many rows it has.
    total: usize,
    /// Conditions on its rows alone.
    filter: Vec<Expr>,
}

impl Source {
    fn has(&self, slot: usize) -> bool {
        (self.base..self.base + self.len).contains(&slot)
    }
}

/// How a FROM item is joined to the ones before it.
struct Step {
    kind: JoinKind,
    on: Option<Expr>,
}

/// Everything in FROM.
pub struct From {
    sources: Vec<Source>,
    /// One for each source but the first.
    steps: Vec<Step>,
    /// Number of slots of a row.
    pub width: usize,
}

/// Does this item depend on the rows of those before it? Functions may always do that.
fn is_lateral(r: &TableRef) -> bool {
    match r {
        TableRef::Lateral { .. } => true,
        TableRef::Series { args, .. } => args.iter().any(|a| a.any(|x| matches!(x, Expr::Col { .. }))),
        TableRef::Function(f) => f.calls.iter().flat_map(|c| &c.args).any(reads_columns),
        _ => false,
    }
}

/// Is there the name of a column? `current_date` and its relatives are none.
fn reads_columns(e: &Expr) -> bool {
    e.any(|x| match x {
        Expr::Col { table, name } => table.is_some() || !(name.starts_with("current_") || name.starts_with("local")),
        Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. } => true,
        _ => false,
    })
}

/// Set of sources.
type Bits = u64;

fn no_schema() -> Arc<TableSchema> {
    Arc::new(TableSchema::default())
}

/// Rows that meet all conditions.
pub fn filter_rows(mut rows: Vec<Row>, conditions: &[Expr]) -> Res<Vec<Row>> {
    if conditions.is_empty() {
        return Ok(rows);
    }
    let all = |r: &Row| -> Res<bool> {
        for c in conditions {
            if !holds(c, r)? {
                return Ok(false);
            }
        }
        Ok(true)
    };
    let mut error = None;
    rows.retain(|r| {
        error.is_none()
            && all(r).unwrap_or_else(|e| {
                error = Some(e);
                false
            })
    });
    error.map_or(Ok(rows), Err)
}

/// Group rows that are in memory already.
pub fn group_rows(rows: Vec<Row>, a: &Arc<AggPlan>, active: usize) -> Res<Groups> {
    let cost = 80 + 50 * (a.group.len() + a.specs.len());
    let most = thread_count(rows.len() * cost, active);
    let mut first = Groups::default();
    if most == 1 {
        rows.iter().try_for_each(|r| first.feed(r, a))?;
        return Ok(first);
    }
    let begin = std::time::Instant::now();
    let n = rows.len().min(crate::agg::SAMPLE);
    rows[..n].iter().try_for_each(|r| first.feed(r, a))?;
    let ns = begin.elapsed().as_nanos() as usize;
    let rows = Arc::new(rows);
    const PIECE: usize = 1024;
    let pieces = rows.len().div_ceil(PIECE);
    let piece = |rows: &[Row], i: usize| i * PIECE..rows.len().min((i + 1) * PIECE);
    if !a.group.is_empty() && first.many() {
        // Nearly as many groups as rows: divide the rows by their key, so that nothing has to be combined.
        let (r, p) = (Arc::clone(&rows), Arc::clone(a));
        let split = pool::map(pieces, most, move |i| {
            let (mut parts, mut buf) = (vec![Vec::new(); most], Vec::new());
            for k in piece(&r, i) {
                parts[key_hash(&p, &r[k], &mut buf)? as usize % most].push(k as u32);
            }
            Ok(parts)
        });
        let split = Arc::new(split.into_iter().collect::<Res<Vec<Vec<Vec<u32>>>>>()?);
        let p = Arc::clone(a);
        let parts: Vec<Res<Groups>> = pool::map(most, most, move |k| {
            let mut g = Groups::default();
            for part in split.iter() {
                part[k].iter().try_for_each(|i| g.feed(&rows[*i as usize], &p))?;
            }
            Ok(g)
        });
        let mut out = Groups::default();
        for g in parts {
            out.append(g?);
        }
        return Ok(out);
    }
    let ways = if a.has_groups() { group_threads(&first, n, ns, rows.len(), most) } else { most };
    let (p, all) = (Arc::clone(a), Arc::clone(&rows));
    let parts = pool::fold(
        pieces,
        ways,
        || Ok(Groups::default()),
        move |g: &mut Res<Groups>, i| {
            if let Ok(own) = g
                && let Err(e) = rows[piece(&rows, i)].iter().try_for_each(|r| own.feed(r, &p))
            {
                *g = Err(e);
            }
        },
        |g| g,
    );
    if let Ok(rows) = Arc::try_unwrap(all) {
        drop_rows(rows, ways);
    }
    merge_all(parts.into_iter().collect::<Res<Vec<_>>>()?, a, active)
}

impl From {
    /// Open everything in FROM. `used`: names of columns in the statement; others are not read, unless `all`. Returns
    /// the names, and whether a table of the catalog is among them.
    pub fn open(
        cx: &mut Cx,
        q: &SelectStmt,
        used: &NameSet,
        all: bool,
        outer: &Outer,
        ask: Ask,
    ) -> Res<(From, Names, bool)> {
        let ask = Ask { most: None, ..ask };
        let mut o = Opener { cx, used, all, outer, ask, names: Names::default(), lenient: false };
        let mut from = From { sources: Vec::new(), steps: Vec::new(), width: 0 };
        // Everything up to the last LATERAL item becomes one item with rows that are there already.
        let lateral = q.joins.iter().rposition(|j| is_lateral(&j.right)).map_or(0, |i| i + 1);
        if lateral > 0 {
            if q.joins.iter().any(|j| !j.using.is_empty() || j.natural) {
                fail!("0A000", "USING and NATURAL together with LATERAL are not supported by bloodpg");
            }
            let (names, rows) = o.lateral(q, lateral)?;
            let len = names.len();
            o.names = names;
            from.sources.push(Source::of_rows(0, len, rows));
        } else if let Some(r) = &q.from {
            from.sources.push(o.source(r)?);
        }
        for j in &q.joins[lateral..] {
            let s = o.source(&j.right)?;
            let on = o.using(j, s.base)?.or(j.on.clone());
            from.sources.push(s);
            from.steps.push(Step { kind: j.kind, on });
        }
        if from.sources.len() > 60 {
            fail!("54000", "too many tables in one query");
        }
        let (names, lenient) = (o.names, o.lenient);
        from.width = names.len();
        Ok((from, names, lenient))
    }

    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
    }

    /// The table, if the statement reads exactly one and nothing else.
    pub fn single(&self) -> Option<&Source> {
        match self.sources.as_slice() {
            [s] if s.table.is_some() => Some(s),
            _ => None,
        }
    }

    /// The slots of each table with those of its primary key. Empty: it has none, or the statement does not use all of
    /// it.
    pub fn keys(&self) -> Vec<(std::ops::Range<usize>, Vec<usize>)> {
        let of = |s: &Source| {
            let slot = |c: &usize| s.cols.iter().position(|x| x == c).map(|i| s.base + i);
            let key: Vec<usize> = match (&s.table, s.schema.pk_col) {
                (_, Some(c)) => vec![c],
                (Some(t), None) => {
                    t.indexes().iter().find(|ix| ix.schema.primary).map_or(Vec::new(), |ix| ix.schema.cols.clone())
                }
                _ => Vec::new(),
            };
            (s.base..s.base + s.len, key.iter().map(slot).collect::<Option<Vec<_>>>().unwrap_or_default())
        };
        self.sources.iter().map(of).collect()
    }

    // ---- reading

    fn scan_of(&self, cx: &Cx, at: usize, plan: ScanPlan) -> Res<Scan> {
        let s = &self.sources[at];
        let Some(t) = &s.table else { return Err(pg_err("XX000", "this is not a table")) };
        let (table, schema) = (Arc::clone(t), Arc::clone(&s.schema));
        let view = cx.s.view_of(t.id);
        Ok(Scan { table, schema, plan: Arc::new(plan), view, cell: Arc::clone(&cx.s.cell) })
    }

    /// Read a table with a plan that was made with `conditions`.
    pub fn scan(&self, cx: &Cx, at: usize, plan: ScanPlan, conditions: &[Expr]) -> Res<Collected> {
        self.scan_of(cx, at, plan)?.run(conditions)
    }

    /// Rows of a source that meet its own conditions, in full width.
    fn load(&mut self, cx: &Cx, at: usize, need: &[bool], active: usize) -> Res<Vec<Row>> {
        let s = &mut self.sources[at];
        if s.table.is_some() {
            let filter = std::mem::take(&mut s.filter);
            let plan =
                ScanPlan::new(&s.schema, &s.cols, s.base, &filter, need, Arc::new(Sink::all(self.width, active)));
            let r = self.scan(cx, at, plan, &filter);
            self.sources[at].filter = filter;
            return Ok(r?.rows);
        }
        let rows = std::mem::take(&mut s.rows);
        let rows = if s.len == self.width {
            Arc::try_unwrap(rows).unwrap_or_else(|r| r.to_vec())
        } else {
            let wide = |r: &Row| {
                let mut w = vec![Value::Null; self.width];
                w[s.base..s.base + s.len].clone_from_slice(r);
                w
            };
            rows.iter().map(wide).collect()
        };
        filter_rows(rows, &s.filter)
    }

    /// About how many rows a source will have.
    fn estimate(&self, at: usize) -> usize {
        let s = &self.sources[at];
        let Some(t) = s.table.as_ref().filter(|_| !s.filter.is_empty()) else { return s.total };
        let most = s.total / 16 + 32;
        let w = Wanted::new(&s.schema, &s.cols, s.base, &s.filter, most);
        w.candidates(t, &s.schema, most).map_or(s.total / 3 + 1, |r| r.len())
    }

    /// The sources whose columns an expression uses.
    fn bits(&self, e: &Expr) -> Bits {
        let mut m = 0;
        e.walk(&mut |x| {
            if let Expr::Slot(i) = x {
                m |= self.sources.iter().position(|s| s.has(*i)).map_or(0, |k| 1 << k);
            }
        });
        m
    }

    // ---- joining

    /// Read and join everything. `filter` has the conditions of WHERE; those that are applied here are removed. If none
    /// are left, the rows go to `last` at once: then the second result is true.
    pub fn join(
        &mut self,
        cx: &mut Cx,
        scope: &Scope,
        filter: &mut Vec<Expr>,
        need: &mut [bool],
        last: &Arc<Sink>,
    ) -> Res<(Collected, bool)> {
        let mut ons: Vec<Vec<Expr>> = Vec::new();
        for s in &self.steps {
            let mut c = Vec::new();
            if let Some(e) = &s.on {
                let mut e = prepare(cx, scope, e, true)?;
                condition(&mut e, &scope.names, "JOIN/ON")?;
                split_and(e, &mut c);
            }
            ons.push(c);
        }
        let outer = self.steps.iter().any(|s| !matches!(s.kind, JoinKind::Inner | JoinKind::Cross));
        let left_can_be_null = self.steps.iter().any(|s| matches!(s.kind, JoinKind::Right | JoinKind::Full));
        // Sources whose rows are never replaced by NULL: WHERE may filter them early.
        let mut solid: Bits = 0;
        if !left_can_be_null {
            solid = 1;
            for (i, s) in self.steps.iter().enumerate() {
                if matches!(s.kind, JoinKind::Inner | JoinKind::Cross) {
                    solid |= 1 << (i + 1);
                }
            }
        }
        let mut conditions = std::mem::take(filter);
        if !outer {
            conditions.extend(ons.iter_mut().flat_map(std::mem::take));
        }
        let (mut multi, mut empty) = (Vec::new(), false);
        for c in conditions {
            let m = self.bits(&c);
            if needs_session(&c) || c.any(|x| matches!(x, Expr::Col { .. })) || m & !solid != 0 {
                filter.push(c);
            } else if m == 0 {
                empty |= !holds(&c, &[])?;
            } else if m.is_power_of_two() {
                self.sources[m.trailing_zeros() as usize].filter.push(c);
            } else {
                mark(&c, need);
                multi.push(c);
            }
        }
        filter.iter().chain(ons.iter().flatten()).for_each(|c| mark(c, need));
        let done = filter.is_empty();
        if empty {
            return Ok((Collected::default(), done));
        }
        if let [_] = self.sources.as_slice() {
            // One source with rows that are there already.
            let rows = self.load(cx, 0, need, last.active)?;
            let mut c = Collected::default();
            if done {
                for mut r in rows {
                    c.accept(&mut r, last)?;
                }
                if last.is_top() {
                    c.trim(last);
                }
            } else {
                c.rows = rows;
            }
            return Ok((c, done));
        }
        let mut j = Joiner { ons, outer, solid, multi, need, scope, width: self.width, active: last.active };
        let through = Arc::new(Sink::all(self.width, last.active));
        if done && let Some(c) = self.best_first(cx, &mut j, left_can_be_null, last)? {
            return Ok((c, true));
        }
        if done && let Some(rows) = self.by_columns(cx, &j, last)? {
            return Ok((Collected { grouped: Some(rows), ..Collected::default() }, true));
        }
        let start = if outer {
            0
        } else {
            // Inner joins may run in any order: begin with the smallest source and follow the equalities.
            (0..self.sources.len()).min_by_key(|k| self.estimate(*k)).unwrap_or(0)
        };
        let narrow = !self.sources[start].filter.is_empty();
        let c = self.join_from(cx, &mut j, start, None, narrow, if done { last } else { &through })?;
        Ok((c, done))
    }

    /// Table and column behind a slot if it holds integers.
    fn int_column(&self, e: &Expr) -> Option<(usize, usize, TypeId)> {
        let Expr::Slot(slot) = e else { return None };
        let at = self.sources.iter().position(|s| s.has(*slot) && s.table.is_some())?;
        let col = self.sources[at].cols[slot - self.sources[at].base];
        let ty = self.sources[at].schema.cols.get(col)?.ty;
        is_int_backed(ty).then_some((at, col, ty))
    }

    /// Aggregates over inner joins by integers: one table is read column by column, and the others only say which of its
    /// rows have partners, how many, or to which group they belong. `None` if the statement is of another kind.
    fn by_columns(&self, cx: &Cx, j: &Joiner, last: &Arc<Sink>) -> Res<Option<Vec<Row>>> {
        let n = self.sources.len();
        let Some(a) = last.agg.as_ref().filter(|_| !j.outer && j.multi.len() + 1 == n) else { return Ok(None) };
        let pair = |c: &Expr| {
            let Expr::Bin { op: BinOp::Eq, left, right } = c else { return None };
            let (l, r) = (self.int_column(left)?, self.int_column(right)?);
            (l.2 == r.2 || l.2.is_int() && r.2.is_int()).then_some([(l.0, l.1), (r.0, r.1)])
        };
        let Some(pairs) = j.multi.iter().map(pair).collect::<Option<Vec<_>>>() else { return Ok(None) };
        // With an index, a few rows find their partners faster.
        let few = |k: usize| {
            let (s, most) = (&self.sources[k], self.sources[k].total / 16 + 32);
            !s.filter.is_empty() && s.total > 1000 && self.estimate(k) <= most
        };
        if (0..n).any(few) {
            return Ok(None);
        }
        let unique = |(k, col): (usize, usize)| self.sources[k].schema.pk_col == Some(col);
        let within = |k: usize, e: &Expr| self.bits(e) & !(1 << k) == 0;
        let mut tables: Vec<usize> = (0..n).collect();
        tables.sort_by_key(|k| std::cmp::Reverse(self.sources[*k].total));
        for (all_unique, main) in [true, false].into_iter().flat_map(|u| tables.iter().map(move |k| (u, *k))) {
            // For each other table: the column of the main table, and its own.
            let link = |p: &[(usize, usize); 2]| match p {
                [a, b] if a.0 == main && b.0 != main => Some((a.1, *b)),
                [a, b] if b.0 == main && a.0 != main => Some((b.1, *a)),
                _ => None,
            };
            let Some(links) = pairs.iter().map(link).collect::<Option<Vec<_>>>() else { continue };
            let once = (0..n).all(|k| k == main || links.iter().filter(|l| l.1.0 == k).count() == 1);
            let owner = if a.group.iter().all(|g| within(main, g)) {
                main
            } else {
                match links.iter().find(|l| unique(l.1) && a.group.iter().all(|g| within(l.1.0, g))) {
                    Some(l) => l.1.0,
                    None => continue,
                }
            };
            if !once
                || !a.specs.iter().all(|s| within(main, &s.arg))
                || all_unique && !links.iter().all(|l| unique(l.1))
            {
                continue;
            }
            let plan = |k: usize, sink| {
                let s = &self.sources[k];
                ScanPlan::new(&s.schema, &s.cols, s.base, &s.filter, j.need, sink)
            };
            let (mut read, mut partners) = (plan(main, Arc::clone(last)), Vec::new());
            for (col, (k, key)) in links {
                let scan = self.scan_of(cx, k, plan(k, Arc::new(Sink::all(self.width, last.active))))?;
                let group = if k == owner { a.group.as_slice() } else { &[] };
                let Some(lookup) = Lookup::build(&scan, key, unique((k, key)), group)? else { return Ok(None) };
                match lookup.as_range() {
                    Some((lo, hi)) => read.narrow(&self.sources[main].schema, col, lo, hi),
                    None => partners.push(Partner { col, lookup: Arc::new(lookup), scan }),
                }
            }
            return columnar::run(&self.scan_of(cx, main, read)?, a, partners);
        }
        Ok(None)
    }

    /// ORDER BY columns of one table with LIMIT: its best rows usually find enough partners. `None` if that is not so.
    fn best_first(
        &mut self,
        cx: &mut Cx,
        j: &mut Joiner,
        left_can_be_null: bool,
        last: &Arc<Sink>,
    ) -> Res<Option<Collected>> {
        if !last.is_top() || last.agg.is_some() || last.limit >= 10_000 || left_can_be_null {
            return Ok(None);
        }
        let Some(d) = self.sources.iter().position(|s| s.has(last.order[0].slot)) else { return Ok(None) };
        let s = &self.sources[d];
        let few = last.limit * 4 + 64;
        let other = |k: usize| k != d && !self.sources[k].filter.is_empty() && self.estimate(k) < few;
        if s.table.is_none()
            || d != 0 && j.outer
            || !last.order.iter().all(|o| s.has(o.slot))
            // Another table with only a few rows left is the better start.
            || (0..self.sources.len()).any(other)
        {
            return Ok(None);
        }
        let mut most = last.limit + last.limit / 2 + 8;
        while most <= self.sources[d].total / 16 {
            let s = &self.sources[d];
            let sink = Sink { order: last.order.clone(), limit: most, ..Sink::all(self.width, last.active) };
            let plan = ScanPlan::new(&s.schema, &s.cols, s.base, &s.filter, j.need, Arc::new(sink));
            let first = self.scan(cx, d, plan, &s.filter)?.rows;
            let all = first.len() < most;
            let filters: Vec<usize> = self.sources.iter().map(|s| s.filter.len()).collect();
            let c = self.join_from(cx, j, d, Some(first), true, last)?;
            // What this attempt has added to the conditions is only right for its own rows.
            self.sources.iter_mut().zip(filters).for_each(|(s, n)| s.filter.truncate(n));
            // Partners of rows further back come later in the result.
            let found = c.rows.len();
            if all || found >= last.limit {
                return Ok(Some(c));
            }
            // So many rows more that it is enough if they find as many partners, and half of that again.
            let needed = (most * last.limit).checked_div(found).map_or(most * 8, |n| n + n / 2);
            most = needed.max(most * 2);
        }
        Ok(None)
    }

    /// Join all other sources to the rows of source `start`. The last step passes its rows to `last`.
    fn join_from(
        &mut self,
        cx: &mut Cx,
        j: &mut Joiner,
        start: usize,
        rows: Option<Vec<Row>>,
        mut narrow: bool,
        last: &Arc<Sink>,
    ) -> Res<Collected> {
        let through = Arc::new(Sink::all(self.width, last.active));
        let n = self.sources.len();
        let mut joined: Bits = 1 << start;
        // The rows so far. `None`: those of `start`, which were not read yet.
        let mut rows = rows;
        if j.outer {
            let mut c = Collected::default();
            for k in 1..n {
                let me: Bits = 1 << k;
                let kind = self.steps[k - 1].kind;
                let mut step = Vec::new();
                for x in j.ons[k - 1].clone() {
                    let early = !matches!(kind, JoinKind::Right | JoinKind::Full) && !needs_session(&x);
                    if self.bits(&x) == me && early {
                        self.sources[k].filter.push(x);
                    } else {
                        step.push(x);
                    }
                }
                if j.solid & me != 0 {
                    step.extend(self.now(&j.multi, me, joined));
                }
                let sink = if k + 1 == n { last } else { &through };
                c = self.step(cx, j, k, rows.take(), start, joined, step, kind, narrow, sink)?;
                narrow |= j.solid & me != 0 && !self.sources[k].filter.is_empty();
                joined |= me;
                if k + 1 < n {
                    rows = Some(std::mem::take(&mut c.rows));
                }
            }
            return Ok(c);
        }
        let estimates: Vec<usize> = (0..n).map(|k| self.estimate(k)).collect();
        for done in 1..n {
            // Next comes the smallest source that an equality links to the ones before.
            let linked = |k: usize| {
                let eq = |x: &&Expr| matches!(x, Expr::Bin { op: BinOp::Eq, .. });
                j.multi.iter().filter(eq).any(|x| {
                    let m = self.bits(x);
                    m & 1 << k != 0 && m & !(joined | 1 << k) == 0
                })
            };
            let open = (0..n).filter(|k| joined & 1 << k == 0);
            let Some(k) = open.min_by_key(|k| (!linked(*k), estimates[*k])) else { break };
            let me: Bits = 1 << k;
            let step = self.now(&j.multi, me, joined);
            narrow |= !self.sources[k].filter.is_empty();
            let sink = if done + 1 == n { last } else { &through };
            let mut c = self.step(cx, j, k, rows.take(), start, joined, step, JoinKind::Inner, narrow, sink)?;
            joined |= me;
            if done + 1 == n {
                return Ok(c);
            }
            if c.rows.is_empty() {
                return Ok(Collected::default());
            }
            rows = Some(std::mem::take(&mut c.rows));
        }
        Ok(Collected::default())
    }

    /// Conditions that can be tested now that source `me` joins the others.
    fn now(&self, multi: &[Expr], me: Bits, joined: Bits) -> Vec<Expr> {
        let fits = |x: &&Expr| {
            let m = self.bits(x);
            m & me != 0 && m & !(joined | me) == 0
        };
        multi.iter().filter(fits).cloned().collect()
    }

    /// Join source `at` to the rows so far, and pass the result to `sink`.
    #[allow(clippy::too_many_arguments)]
    fn step(
        &mut self,
        cx: &mut Cx,
        j: &Joiner,
        at: usize,
        rows: Option<Vec<Row>>,
        start: usize,
        joined: Bits,
        conditions: Vec<Expr>,
        kind: JoinKind,
        narrow: bool,
        sink: &Arc<Sink>,
    ) -> Res<Collected> {
        let me: Bits = 1 << at;
        let inner = matches!(kind, JoinKind::Inner | JoinKind::Cross);
        let kind = if inner { JoinKind::Inner } else { kind };
        let (mut pairs, mut rest) = (Vec::new(), Vec::new());
        for c in conditions {
            if let Expr::Bin { op: BinOp::Eq, left, right } = &c {
                let (l, r) = (self.bits(left), self.bits(right));
                if l != 0 && l & me == 0 && r == me {
                    pairs.push(((**left).clone(), (**right).clone()));
                    continue;
                }
                if r != 0 && r & me == 0 && l == me {
                    pairs.push(((**right).clone(), (**left).clone()));
                    continue;
                }
            }
            rest.push(c);
        }
        let slots: Option<Vec<(usize, usize)>> =
            pairs.iter().map(|p| if let (Expr::Slot(l), Expr::Slot(r)) = p { Some((*l, *r)) } else { None }).collect();
        let slots = slots.filter(|s| !s.is_empty());

        // The larger table on the left runs past a hash table of this one, without being stored.
        if rows.is_none()
            && let Some(keys) = &slots
            && kind == JoinKind::Left
            && self.sources[start].table.is_some()
            && self.sources[start].total >= self.sources[at].total
            && !rest.iter().any(needs_session)
            && self.estimate(start) * 16 > self.sources[at].total
        {
            let right = self.load(cx, at, j.need, j.active)?;
            let classes = keys.iter().map(|k| self.class_of(start, k.0)).collect::<Vec<_>>();
            let fill = self.slots_of(me);
            let h = HashJoin::new(Arc::new(right), fill, keys, &classes, rest, true, Arc::clone(&cx.s.cell));
            return self.stream(cx, start, h, j, sink);
        }
        let mut rows = match rows {
            Some(r) => r,
            None => self.load(cx, start, j.need, j.active)?,
        };
        let s = &self.sources[at];
        // Only a few rows on this side: just look for their partners on the other side.
        if (inner || kind == JoinKind::Left)
            && s.table.is_some()
            && (narrow || rows.len() <= 1000)
            && rows.len() < s.total / 16 + 32
            && let Some((l, r)) =
                pairs.iter().find_map(|p| if let (Expr::Slot(l), Expr::Slot(r)) = p { Some((*l, *r)) } else { None })
        {
            let mut set = KeySet::default();
            rows.iter().filter(|x| !x[l].is_null()).for_each(|x| set.add(vec![x[l].clone()]));
            // Values of several kinds compare one by one, and that is what the join is for.
            if set.class() != Class::Mixed {
                let s = InSet {
                    exprs: vec![Expr::Slot(r)],
                    set: Arc::new(set),
                    has_null: false,
                    negated: false,
                    exact: true,
                };
                self.sources[at].filter.push(Expr::InSet(Box::new(s)));
            }
        }
        let s = &self.sources[at];
        if let Some(keys) = &slots
            && inner
            && s.table.is_some()
            && !rest.iter().any(needs_session)
            && rows.len() < s.total
        {
            // The rows so far fit into a hash table, and the larger table runs past it without being stored.
            let keys: Vec<(usize, usize)> = keys.iter().map(|(l, r)| (*r, *l)).collect();
            let classes = keys.iter().map(|k| self.class_of(at, k.0)).collect::<Vec<_>>();
            let cell = Arc::clone(&cx.s.cell);
            let h = HashJoin::new(Arc::new(rows), self.slots_of(joined), &keys, &classes, rest, false, cell);
            return self.stream(cx, at, h, j, sink);
        }
        let mut right = self.load(cx, at, j.need, j.active)?;
        // What has to be calculated travels in extra columns: keys, and everything that only the session can tell.
        let (mut lefts, mut rights): (Vec<Expr>, Vec<Expr>) = (Vec::new(), Vec::new());
        fn place(e: &Expr, list: &mut Vec<Expr>, base: usize) -> usize {
            match e {
                Expr::Slot(s) => *s,
                e => {
                    list.push(e.clone());
                    base + list.len() - 1
                }
            }
        }
        const RIGHT: usize = 1 << 40;
        let mut keys: Vec<(usize, usize)> = Vec::new();
        for (l, r) in &pairs {
            keys.push((place(l, &mut lefts, j.width), place(r, &mut rights, RIGHT)));
        }
        for c in rest.iter_mut().filter(|c| needs_session(c)) {
            c.replace(&mut |x| {
                let sides = self.bits(x);
                Ok(if !needs_session(x) {
                    None
                } else if sides & me == 0 {
                    Some(Expr::Slot(place(x, &mut lefts, j.width)))
                } else if sides & !me == 0 {
                    Some(Expr::Slot(place(x, &mut rights, RIGHT)))
                } else {
                    None
                })
            })?;
        }
        // Now it is known where the columns of the right side begin.
        let (first, full) = (j.width + lefts.len(), j.width + lefts.len() + rights.len());
        let moved = |s: usize| if s >= RIGHT { s - RIGHT + first } else { s };
        keys.iter_mut().for_each(|k| k.1 = moved(k.1));
        for c in &mut rest {
            c.replace(&mut |x| {
                Ok(match x {
                    Expr::Slot(s) if *s >= RIGHT => Some(Expr::Slot(moved(*s))),
                    _ => None,
                })
            })?;
        }
        let extra = full > j.width;
        for (side, all, base) in [(&mut rows, &lefts, j.width), (&mut right, &rights, first)] {
            for row in side.iter_mut().filter(|_| extra) {
                let vals = all.iter().map(|e| eval_live(cx, j.scope, e, row)).collect::<Res<Row>>()?;
                row.resize(full, Value::Null);
                row[base..base + vals.len()].clone_from_slice(&vals);
            }
        }
        let mut fill = self.slots_of(me);
        fill.extend(first..full);
        // Rows with extra columns are not what `sink` expects: cut them first.
        let next = if extra { Arc::new(Sink::all(full, sink.active)) } else { Arc::clone(sink) };
        let cell = Arc::clone(&cx.s.cell);
        let c = if rest.iter().any(needs_session) {
            let rows = nested_loop(cx, j.scope, rows, &right, &JoinSpec { keys, rest, fill, kind })?;
            let mut c = Collected::default();
            for mut r in rows {
                c.accept(&mut r, &next)?;
            }
            if next.is_top() {
                c.trim(&next);
            }
            c
        } else if inner && !keys.is_empty() && right.len() > rows.len() {
            // The hash table belongs on the smaller side.
            let keys = keys.into_iter().map(|(l, r)| (r, l)).collect();
            let mut fill = self.slots_of(joined);
            fill.extend(j.width..first);
            join_rows(right, rows, JoinSpec { keys, rest, fill, kind }, &next, &cell)?
        } else {
            join_rows(rows, right, JoinSpec { keys, rest, fill, kind }, &next, &cell)?
        };
        if !extra {
            return Ok(c);
        }
        let mut out = Collected::default();
        for mut r in c.rows {
            r.truncate(j.width);
            out.accept(&mut r, sink)?;
        }
        if sink.is_top() {
            out.trim(sink);
        }
        Ok(out)
    }

    /// Read a table and pass its rows through a join.
    fn stream(&self, cx: &Cx, at: usize, h: HashJoin, j: &Joiner, sink: &Arc<Sink>) -> Res<Collected> {
        let s = &self.sources[at];
        let mut plan = ScanPlan::new(&s.schema, &s.cols, s.base, &s.filter, j.need, Arc::clone(sink));
        plan.join = Some(Arc::new(h));
        let mut c = self.scan(cx, at, plan, &s.filter)?;
        if sink.is_top() {
            c.trim(sink);
        }
        Ok(c)
    }

    /// All slots of some sources.
    fn slots_of(&self, set: Bits) -> Vec<usize> {
        let of = |(k, s): (usize, &Source)| if set & 1 << k != 0 { s.base..s.base + s.len } else { 0..0 };
        self.sources.iter().enumerate().flat_map(of).collect()
    }

    /// Kind of the values in a column of a table.
    fn class_of(&self, at: usize, slot: usize) -> Class {
        let s = &self.sources[at];
        let Some(c) = s.schema.cols.get(s.cols[slot - s.base]) else { return Class::Int };
        match c.ty {
            TypeId::Bool => Class::Bool,
            TypeId::Int2 | TypeId::Int4 | TypeId::Int8 | TypeId::Numeric => Class::Int,
            TypeId::Float4 | TypeId::Float8 => Class::Float,
            TypeId::Text => Class::Text,
            TypeId::Bytea => Class::Bytes,
            TypeId::Date => Class::Date,
            TypeId::Timestamp => Class::Ts,
            TypeId::Timestamptz => Class::TsTz,
        }
    }
}

/// What the steps of a join have in common.
struct Joiner<'a> {
    /// Conditions of ON, for outer joins.
    ons: Vec<Vec<Expr>>,
    outer: bool,
    solid: Bits,
    /// Conditions of WHERE and inner joins about several sources.
    multi: Vec<Expr>,
    need: &'a [bool],
    scope: &'a Scope<'a>,
    width: usize,
    active: usize,
}

/// A join whose conditions need the session for every pair of rows.
fn nested_loop(cx: &mut Cx, scope: &Scope, left: Vec<Row>, right: &[Row], s: &JoinSpec) -> Res<Vec<Row>> {
    let mut out = Vec::new();
    let mut found = vec![false; right.len()];
    for l in left {
        cx.s.cell.check()?;
        let mut matched = false;
        for (r, found) in right.iter().zip(&mut found) {
            if !s.keys.iter().all(|(a, b)| !l[*a].is_null() && !r[*b].is_null() && l[*a].same(&r[*b])) {
                continue;
            }
            let mut row = l.clone();
            s.fill.iter().for_each(|i| row[*i] = r[*i].clone());
            let mut ok = true;
            for c in &s.rest {
                ok = ok && eval_live(cx, scope, c, &row)?.as_bool().unwrap_or(false);
            }
            if ok {
                (matched, *found) = (true, true);
                out.push(row);
            }
        }
        if !matched && matches!(s.kind, JoinKind::Left | JoinKind::Full) {
            out.push(l);
        }
    }
    if matches!(s.kind, JoinKind::Right | JoinKind::Full) {
        out.extend(right.iter().zip(found).filter(|x| !x.1).map(|x| x.0.clone()));
    }
    Ok(out)
}

impl Source {
    fn of_rows(base: usize, len: usize, rows: Arc<Vec<Row>>) -> Source {
        Source {
            table: None,
            schema: no_schema(),
            cols: Vec::new(),
            base,
            len,
            total: rows.len(),
            rows,
            filter: Vec::new(),
        }
    }
}

/// An item that depends on the ones before it, as a query.
fn lateral_query(r: &TableRef) -> Arc<SelectStmt> {
    match r {
        TableRef::Lateral { query, .. } => Arc::clone(query),
        // What is inside of it is not lateral any more: the names of the other items come from outside.
        r => Arc::new(SelectStmt { items: vec![SelectItem::Star], from: Some(r.clone()), ..SelectStmt::default() }),
    }
}

/// Opens one item of FROM after the other.
struct Opener<'a, 'c> {
    cx: &'a mut Cx<'c>,
    used: &'a NameSet,
    all: bool,
    outer: &'a Outer,
    ask: Ask,
    names: Names,
    lenient: bool,
}

impl Opener<'_, '_> {
    /// Only the columns matter.
    fn names_of(&mut self, r: &TableRef) -> Res<Names> {
        let dry = Ask { dry: true, ..self.ask };
        let (ask, all) = (std::mem::replace(&mut self.ask, dry), std::mem::replace(&mut self.all, true));
        let before = std::mem::take(&mut self.names);
        let s = self.source(r);
        let names = std::mem::replace(&mut self.names, before);
        (self.ask, self.all) = (ask, all);
        s.map(|_| names)
    }

    fn source(&mut self, r: &TableRef) -> Res<Source> {
        let base = self.names.len();
        let alias = r.alias();
        let known = self.names.cols.iter().any(|c| c.table == alias);
        if known && !alias.is_empty() {
            fail!("42712", "table name \"{alias}\" specified more than once");
        }
        let (names, rows) = match r {
            TableRef::Name { name, .. } => {
                if let Some(c) = self.cx.s.ctes.iter().rev().find(|c| c.name == *name) {
                    let mut names = c.names.clone();
                    names.cols.iter_mut().for_each(|c| alias.clone_into(&mut c.table));
                    names.tables = vec![alias.to_owned()];
                    (names, Arc::clone(&c.rows))
                } else if catalog::is_virtual(name) {
                    catalog::table(self.cx.s, name, alias, self.ask.dry)
                } else if let Some(r) = self.sequence(name, alias) {
                    r
                } else {
                    return self.table(name, alias);
                }
            }
            TableRef::Subquery { query, .. } => {
                let r = select(self.cx, query, self.outer, self.ask)?;
                (Names::of_result(&r.cols, alias), Arc::new(r.rows))
            }
            TableRef::Series { args, col, .. } => self.series(args, alias, col)?,
            TableRef::Function(f) => self.functions(f)?,
            TableRef::Joined(j) => {
                // The tables in it keep their names.
                let q = SelectStmt {
                    items: vec![SelectItem::Star],
                    from: Some(j.0.clone()),
                    joins: j.1.clone(),
                    ..SelectStmt::default()
                };
                let (_, mut names, _) = From::open(self.cx, &q, self.used, true, self.outer, Ask::DRY)?;
                // All columns one by one, also those that `*` shows once.
                let shared = std::mem::take(&mut names.shared);
                let each = names
                    .cols
                    .iter()
                    .map(|c| SelectItem::Expr { expr: Expr::col(Some(c.table.clone()), &c.name), alias: None });
                let all = SelectStmt { items: each.collect(), ..q };
                let rows = if self.ask.dry { Vec::new() } else { select(self.cx, &all, self.outer, Ask::ALL)?.rows };
                let moved = |s: Shared| {
                    let mut expr = s.expr;
                    let _ = expr
                        .replace(&mut |x| Ok(if let Expr::Slot(i) = x { Some(Expr::Slot(i + base)) } else { None }));
                    Shared { expr, slots: s.slots.iter().map(|i| i + base).collect(), ..s }
                };
                self.names.shared.extend(shared.into_iter().map(moved));
                (names, Arc::new(rows))
            }
            TableRef::Values { rows } => self.values(rows, alias)?,
            TableRef::Lateral { .. } => fail!("42601", "LATERAL needs a FROM item before it"),
        };
        self.names.append(&names);
        Ok(Source::of_rows(base, names.len(), rows))
    }

    /// `SELECT last_value FROM sequence`
    fn sequence(&self, name: &str, alias: &str) -> Option<(Names, Arc<Vec<Row>>)> {
        let s = &*self.cx.s;
        if s.table(name).is_some() {
            return None;
        }
        let (last, called) = match catalog::sequence(s, &Value::text(crate::define::sql_name(name))).ok()? {
            catalog::Sequence::Serial(t) => match t.serial() {
                1 => (1, false),
                n => (n - 1, true),
            },
            catalog::Sequence::Own(o) => match &o.kind {
                crate::objects::Kind::Sequence(q) => q.at(),
                _ => return None,
            },
        };
        let cols = [("last_value", 20), ("log_cnt", 20), ("is_called", 16)];
        let cols: Vec<OutCol> = cols.iter().map(|(n, oid)| OutCol { name: (*n).to_owned(), oid: *oid }).collect();
        let row = vec![Value::Int(last), Value::Int(0), Value::Bool(called)];
        Some((Names::of_result(&cols, alias), Arc::new(vec![row])))
    }

    fn table(&mut self, name: &str, alias: &str) -> Res<Source> {
        let t = self.cx.s.use_table(name)?;
        let schema = t.schema();
        if schema.unfilled && !self.ask.dry {
            let text = format!("materialized view \"{}\" has not been populated", short_name(&schema.name));
            return Err(pg_err("55000", text).hint("Use the REFRESH MATERIALIZED VIEW command."));
        }
        let base = self.names.len();
        let wanted = |c: &usize| self.all || self.used.contains(&schema.cols[*c].name);
        let mut cols: Vec<usize> = (0..schema.cols.len()).filter(wanted).collect();
        let names = Names::of_table(&schema, alias);
        self.names.cols.extend(cols.iter().map(|c| names.cols[*c].clone()));
        self.names.origins.extend(names.origins);
        // The place of each row, if the statement asks for it.
        if self.used.contains(CTID) {
            cols.push(PLACE);
            self.names.cols.push(Name { table: alias.to_owned(), name: CTID.to_owned(), oid: 20 });
        }
        self.names.tables.push(alias.to_owned());
        let total = t.estimate();
        let (len, rows, filter) = (cols.len(), Arc::default(), Vec::new());
        Ok(Source { table: Some(t), schema, cols, base, len, rows, total, filter })
    }

    /// `VALUES (..), (..)`: every column has the type that fits all of its values.
    fn values(&mut self, rows: &Arc<Vec<Vec<Expr>>>, alias: &str) -> Res<(Names, Arc<Vec<Row>>)> {
        let id = Arc::as_ptr(rows).addr();
        let (oids, out) = match self.cx.s.memo.lists.get(&id) {
            Some(known) => known.clone(),
            None => {
                let new = self.list(rows)?;
                // Names belong to an enclosing query, whose rows differ.
                let fixed = !rows.iter().flatten().any(|e| e.any(|x| matches!(x, Expr::Col { .. })));
                if fixed && !self.ask.dry {
                    self.cx.s.memo.lists.insert(id, new.clone());
                }
                new
            }
        };
        let col = |(i, oid): (usize, &u32)| OutCol {
            name: format!("column{}", i + 1),
            oid: if *oid == 0 { 25 } else { *oid },
        };
        let cols: Vec<OutCol> = oids.iter().enumerate().map(col).collect();
        Ok((Names::of_result(&cols, alias), out))
    }

    fn list(&mut self, rows: &[Vec<Expr>]) -> Res<(Vec<u32>, Arc<Vec<Row>>)> {
        let empty = Names::default();
        let scope = Scope { names: empty, lenient: false, outer: self.outer, params: self.cx.params };
        let mut oids = vec![0; rows.first().map_or(0, Vec::len)];
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            if r.len() != oids.len() {
                fail!("42601", "VALUES lists must all be the same length");
            }
            let mut row = Row::with_capacity(r.len());
            for (oid, e) in oids.iter_mut().zip(r) {
                if let Expr::Lit(v) = e {
                    // A text that stands for itself takes the type of the others.
                    if !matches!(v, Value::Text(_)) {
                        *oid = common_type(*oid, expr_type(e, &scope.names));
                    }
                    row.push(v.clone());
                    continue;
                }
                let known = scope.resolve(e, false)?;
                if !matches!(known, Expr::Lit(Value::Text(_))) {
                    *oid = common_type(*oid, expr_type(&known, &scope.names));
                }
                if !self.ask.dry {
                    let e = prepare(self.cx, &scope, e, false)?;
                    row.push(eval_live(self.cx, &scope, &e, &[])?);
                }
            }
            if !self.ask.dry {
                out.push(row);
            }
        }
        let typed = |(_, oid): &(usize, &u32)| !matches!(**oid, 0 | 25);
        for (i, oid) in oids.iter().enumerate().filter(typed) {
            let ty = TypeId::from_oid(*oid);
            for r in &mut out {
                if !r[i].is_null() && (ty != TypeId::Text || !matches!(r[i], Value::Text(_))) {
                    r[i] = coerce(std::mem::take(&mut r[i]), ty)?;
                }
            }
        }
        Ok((oids, Arc::new(out)))
    }

    /// `generate_series(from, to [, step])` for integers.
    fn series(&mut self, args: &[Expr], alias: &str, col: &str) -> Res<(Names, Arc<Vec<Row>>)> {
        let names = |oid| Names::of_result(&[OutCol { name: col.to_owned(), oid }], alias);
        let empty = Names::default();
        let scope = Scope { names: empty, lenient: false, outer: self.outer, params: self.cx.params };
        let mut bounds = Vec::new();
        for a in args {
            if self.ask.dry {
                scope.resolve(a, false)?;
                continue;
            }
            let e = prepare(self.cx, &scope, a, false)?;
            match eval_live(self.cx, &scope, &e, &[])? {
                Value::Null => return Ok((names(23), Arc::default())),
                Value::Int(n) => bounds.push(n),
                _ => fail!("0A000", "generate_series is supported for integers only"),
            }
        }
        if !(2..=3).contains(&args.len()) {
            fail!("42883", "generate_series needs two or three arguments");
        }
        if self.ask.dry {
            return Ok((names(23), Arc::default()));
        }
        let (from, to, step) = (bounds[0], bounds[1], bounds.get(2).copied().unwrap_or(1));
        if step == 0 {
            fail!("22023", "step size cannot equal zero");
        }
        let oid = if bounds.iter().all(|b| i32::try_from(*b).is_ok()) { 23 } else { 20 };
        let mut rows = Vec::new();
        let mut n = Some(from);
        // The end of the 64-bit range ends the series.
        while let Some(x) = n.filter(|x| if step > 0 { *x <= to } else { *x >= to }) {
            rows.push(vec![Value::Int(x)]);
            if rows.len() % 65_536 == 0 {
                self.cx.s.cell.check()?;
            }
            n = x.checked_add(step);
        }
        Ok((names(oid), Arc::new(rows)))
    }

    /// Functions in FROM: each has rows, and several of them stand side by side.
    fn functions(&mut self, f: &Functions) -> Res<(Names, Arc<Vec<Row>>)> {
        let empty = Names::default();
        let scope = Scope { names: empty, lenient: false, outer: self.outer, params: self.cx.params };
        let (mut cols, mut all): (Vec<OutCol>, Vec<(usize, Vec<Row>)>) = (Vec::new(), Vec::new());
        for c in &f.calls {
            let typed: Vec<OutCol> =
                f.cols.iter().filter_map(|(name, oid)| oid.map(|oid| OutCol { name: name.clone(), oid })).collect();
            let (mut own, rows) = crate::rows::of_call(self.cx, &scope, c, &typed, self.ask.dry)?;
            if let ([_], [only], true) = (f.calls.as_slice(), own.as_mut_slice(), c.func == Func::Unknown)
                && only.name == crate::schema::short_name(&c.name)
            {
                // A column without a name of its own has that of the alias.
                only.name.clone_from(&f.alias);
            }
            all.push((own.len(), rows));
            cols.extend(own);
        }
        let n = all.iter().map(|a| a.1.len()).max().unwrap_or(0);
        let mut out: Vec<Row> = Vec::with_capacity(n);
        if let [(_, only)] = all.as_mut_slice() {
            out = std::mem::take(only);
        } else {
            // Those that end early are filled up with NULL.
            for i in 0..n {
                let part = |(width, rows): &mut (usize, Vec<Row>)| match rows.get_mut(i) {
                    Some(r) => std::mem::take(r),
                    None => vec![Value::Null; *width],
                };
                out.push(all.iter_mut().flat_map(part).collect());
            }
        }
        if f.ordinality {
            cols.push(OutCol { name: "ordinality".to_owned(), oid: 20 });
            out.iter_mut().enumerate().for_each(|(i, r)| r.push(Value::Int(i as i64 + 1)));
        }
        if f.cols.len() > cols.len() {
            fail!(
                "42P10",
                "table \"{}\" has {} columns available but {} columns specified",
                f.alias,
                cols.len(),
                f.cols.len()
            );
        }
        cols.iter_mut().zip(&f.cols).for_each(|(c, (name, _))| name.clone_into(&mut c.name));
        let mut names = Names::of_result(&cols, &f.alias);
        if cols.len() == 1 {
            names.scalars.push(f.alias.clone());
        }
        Ok((names, Arc::new(out)))
    }

    /// Note the columns of USING of a join whose right side begins at `base`, and return its condition.
    fn using(&mut self, j: &Join, base: usize) -> Res<Option<Expr>> {
        let (mut on, mut shared) = (None, Vec::new());
        let mut names = j.using.clone();
        if j.natural {
            // Every name that both sides have.
            for c in &self.names.cols[base..] {
                let left = self.names.cols[..base].iter().any(|l| l.name == c.name) && c.name != CTID;
                if left && !names.contains(&c.name) {
                    names.push(c.name.clone());
                }
            }
            if names.is_empty() {
                return Ok(Some(Expr::Lit(Value::Bool(true))));
            }
        }
        for u in &names {
            let find = |cols: std::ops::Range<usize>| {
                cols.filter(|i| self.names.cols[*i].name.eq_ignore_ascii_case(u)).collect::<Vec<_>>()
            };
            let missing = |side| {
                pg_err("42703", format!("column \"{u}\" specified in USING clause does not exist in {side} table"))
            };
            let old = self.names.shared.iter().find(|s| s.name.eq_ignore_ascii_case(u));
            let (left, mut slots) = match old {
                Some(s) => (s.expr.clone(), s.slots.clone()),
                None => match find(0..base).as_slice() {
                    [] => return Err(missing("left")),
                    [i] => (Expr::Slot(*i), vec![*i]),
                    _ => fail!("42702", "common column name \"{u}\" appears more than once in left table"),
                },
            };
            let Some(r) = find(base..self.names.len()).first().copied() else { return Err(missing("right")) };
            slots.push(r);
            let right = Expr::Slot(r);
            let eq = Expr::bin(BinOp::Eq, left.clone(), right.clone());
            on = Some(match on {
                Some(e) => Expr::bin(BinOp::And, e, eq),
                None => eq,
            });
            let expr = match j.kind {
                JoinKind::Right => right,
                JoinKind::Full => Expr::call(Func::Coalesce, "coalesce", vec![left, right]),
                _ => left,
            };
            shared.push(Shared { name: u.clone(), expr, slots });
        }
        let old = std::mem::take(&mut self.names.shared);
        shared.extend(old.into_iter().filter(|s| !names.iter().any(|u| s.name.eq_ignore_ascii_case(u))));
        self.names.shared = shared;
        Ok(on)
    }

    /// Rows of everything up to join number `upto`, which is the last one with LATERAL. Such subqueries run once for every
    /// row found before them.
    fn lateral(&mut self, q: &SelectStmt, upto: usize) -> Res<(Names, Arc<Vec<Row>>)> {
        let first = q.joins.iter().position(|j| is_lateral(&j.right)).unwrap_or(upto);
        let mut names = Names::default();
        for r in q.from.iter().chain(q.joins[..first].iter().map(|j| &j.right)) {
            names.append(&self.names_of(r)?);
        }
        let all = || vec![SelectItem::Star];
        let mut plain = SelectStmt {
            items: all(),
            from: q.from.clone(),
            joins: q.joins[..first].to_vec(),
            ..SelectStmt::default()
        };
        // Conditions on these items alone spare the subquery most of its runs. They are tested again later.
        if let (Some(f), true) =
            (&q.filter, !q.joins.iter().any(|j| matches!(j.kind, JoinKind::Right | JoinKind::Full)))
        {
            let mut conditions = Vec::new();
            split_and(f.clone(), &mut conditions);
            let own = |e: &Expr| {
                !e.any(|x| matches!(x, Expr::Col { table, name } if names.find(table.as_deref(), name).is_none()))
            };
            conditions.retain(|c| !needs_session(c) && own(c));
            plain.filter = conditions.into_iter().reduce(|a, b| Expr::bin(BinOp::And, a, b));
        }
        let mut rows = if self.ask.dry { Vec::new() } else { select(self.cx, &plain, self.outer, Ask::ALL)?.rows };
        for j in &q.joins[first..upto] {
            let keep = match j.kind {
                JoinKind::Left => true,
                JoinKind::Inner | JoinKind::Cross => false,
                _ => fail!("0A000", "RIGHT and FULL JOIN with LATERAL are not supported by bloodpg"),
            };
            let mut seen = names.clone();
            seen.append(&self.outer.names);
            let seen = Arc::new(seen);
            let mut fixed = Vec::new();
            let depends = is_lateral(&j.right);
            let mine = match &j.right {
                r if depends => {
                    let blank = Outer { names: Arc::clone(&seen), row: vec![Value::Null; seen.len()] };
                    let query = lateral_query(r);
                    Names::of_result(&select(self.cx, &query, &blank, Ask::DRY)?.cols, r.alias())
                }
                r => {
                    if !self.ask.dry {
                        let one = SelectStmt { items: all(), from: Some(r.clone()), ..SelectStmt::default() };
                        fixed = select(self.cx, &one, self.outer, Ask::ALL)?.rows;
                    }
                    self.names_of(r)?
                }
            };
            names.append(&mine);
            let scope = Scope { names: names.clone(), lenient: false, outer: self.outer, params: self.cx.params };
            let on = match &j.on {
                Some(e) if self.ask.dry => Some(scope.resolve(e, false)?),
                Some(e) => Some(prepare(self.cx, &scope, e, true)?),
                None => None,
            };
            let mut out = Vec::new();
            let query = depends.then(|| lateral_query(&j.right));
            for l in rows {
                let ours = if let Some(query) = &query {
                    let row: Row = l.iter().chain(&self.outer.row).cloned().collect();
                    &select(self.cx, query, &Outer { names: Arc::clone(&seen), row }, Ask::ALL)?.rows
                } else {
                    &fixed
                };
                let mut matched = false;
                for r in ours {
                    let row: Row = l.iter().chain(r).cloned().collect();
                    if let Some(on) = &on
                        && !eval_live(self.cx, &scope, on, &row)?.as_bool().unwrap_or(false)
                    {
                        continue;
                    }
                    matched = true;
                    out.push(row);
                }
                if keep && !matched {
                    let mut row = l;
                    row.resize(names.len(), Value::Null);
                    out.push(row);
                }
            }
            rows = out;
        }
        Ok((names, Arc::new(rows)))
    }
}
