//! Where rows go once they are found: into groups, among the best ones, or to the result.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering::Relaxed};

use crate::agg::{AggPlan, Groups, merge_all};
use crate::ast::Expr;
use crate::error::Res;
use crate::eval::value;
use crate::pool;
use crate::sort::{SortKey, compare_rows, sorted};
use crate::value::{Row, Value};

/// What happens to the rows.
#[derive(Clone, Debug)]
pub struct Sink {
    /// Number of slots of a row.
    pub width: usize,
    pub agg: Option<Arc<AggPlan>>,
    /// Columns of the result, calculated where the row is found. Empty: the row itself is the result.
    pub project: Vec<Expr>,
    /// The best `limit` rows in this order, or any `limit` rows without an order.
    pub order: Vec<SortKey>,
    pub limit: usize,
    /// Statements that run at the moment, for choosing the number of threads. 0 if unknown.
    pub active: usize,
}

impl Sink {
    /// Keep all rows as they are.
    pub fn all(width: usize, active: usize) -> Sink {
        Sink { width, agg: None, project: Vec::new(), order: Vec::new(), limit: usize::MAX, active }
    }

    /// Only the best rows count.
    pub fn is_top(&self) -> bool {
        !self.order.is_empty() && self.limit != usize::MAX
    }

    pub fn has_groups(&self) -> bool {
        self.agg.as_ref().is_some_and(|a| a.has_groups())
    }

    /// May it keep the rows that it gets, instead of only looking at them?
    #[inline]
    pub fn takes_rows(&self) -> bool {
        self.agg.is_none() && self.project.is_empty()
    }

    /// Any rows will do, and there are enough.
    pub fn is_full(&self, c: &Collected) -> bool {
        self.order.is_empty() && c.rows.len() >= self.limit
    }
}

/// What one thread has collected.
#[derive(Debug, Default)]
pub struct Collected {
    pub rows: Vec<Row>,
    /// The first `limit` rows are sorted, and the last of them is the one to beat.
    pub(crate) cut: bool,
    /// The first sort key of the row to beat if it is an integer. Another thread may have found that row.
    pub cut_int: Option<i64>,
    pub groups: Groups,
    /// The rows of the groups, if they are ready.
    pub grouped: Option<Vec<Row>>,
    /// Positions of the rows, see [`crate::table::short_row`].
    pub ids: Vec<u32>,
    /// Rows by the part to which their key belongs, see the scan that uses them.
    pub parts: Vec<Vec<u32>>,
    /// Rows of the result in front of `rows` that were left out: LIMIT and OFFSET do not need them.
    pub skipped: usize,
    /// Memory for keys.
    pub key: Vec<u8>,
}

impl Collected {
    /// A row for each group, see [`Groups::finish`].
    pub fn into_groups(self, a: &Arc<AggPlan>, width: usize) -> Res<Vec<Row>> {
        self.grouped.map_or_else(|| self.groups.finish(a, width), Ok)
    }

    /// Is this row too late in the order, whatever else it has?
    #[inline]
    pub fn beaten(&self, row: &[Value], s: &Sink) -> bool {
        self.cut && compare_rows(row, &self.rows[s.limit - 1], &s.order).is_ge()
    }

    /// Take a finished row. If it is kept, `row` is empty afterwards.
    #[inline]
    pub fn accept(&mut self, row: &mut Row, s: &Sink) -> Res<()> {
        if let Some(a) = &s.agg {
            return self.groups.feed(row, a);
        }
        if !s.project.is_empty() {
            self.rows.push(s.project.iter().map(|e| value(e, row)).collect::<Res<Row>>()?);
            return Ok(());
        }
        if self.beaten(row, s) {
            return Ok(());
        }
        self.rows.push(std::mem::take(row));
        if s.is_top() && self.rows.len() >= if self.cut { s.limit * 2 + 16 } else { s.limit } {
            self.trim(s);
        }
        Ok(())
    }

    /// Keep only the best rows, sorted.
    pub fn trim(&mut self, s: &Sink) {
        self.rows = sorted(std::mem::take(&mut self.rows), &s.order, s.limit, 0);
        self.cut = self.rows.len() == s.limit && s.limit > 0;
        if let Some(n) = self.rows.get(s.limit.wrapping_sub(1)).and_then(|r| r[s.order[0].slot].stored_int()) {
            let better = |o: i64| if s.order[0].desc { n.max(o) } else { n.min(o) };
            self.cut_int = Some(self.cut_int.map_or(n, better));
        }
    }
}

/// The best value of [`Collected::cut_int`] that any thread has found.
#[derive(Debug)]
pub struct SharedCut {
    desc: bool,
    best: AtomicI64,
}

impl SharedCut {
    pub fn new(desc: bool, start: Option<i64>) -> SharedCut {
        SharedCut { desc, best: AtomicI64::new(start.unwrap_or(if desc { i64::MIN } else { i64::MAX })) }
    }

    /// Tell the others what this thread has found, and learn what they have.
    pub fn exchange(&self, c: &mut Collected) {
        let all = match c.cut_int {
            Some(n) if self.desc => self.best.fetch_max(n, Relaxed).max(n),
            Some(n) => self.best.fetch_min(n, Relaxed).min(n),
            None => self.best.load(Relaxed),
        };
        if all != if self.desc { i64::MIN } else { i64::MAX } {
            c.cut_int = Some(all);
        }
    }
}

/// Up to `ways` threads take the numbers below `n` and collect; the first error ends all of them. `in_order`: the parts
/// follow the order of the numbers.
pub fn collect(
    n: usize,
    ways: usize,
    cut: Option<i64>,
    in_order: bool,
    step: impl Fn(&mut Collected, usize) -> Res<()> + Send + Sync + 'static,
) -> Res<Vec<Collected>> {
    let failed = AtomicBool::new(false);
    let new = move || Ok(Collected { cut_int: cut, ..Collected::default() });
    let step = move |c: &mut Res<Collected>, i| {
        if let Ok(own) = c
            && !failed.load(Relaxed)
            && let Err(e) = step(own, i)
        {
            failed.store(true, Relaxed);
            *c = Err(e);
        }
    };
    let parts = if in_order && ways > 1 {
        // Whoever is done takes the next piece, so a late thread costs at most one of them.
        let pieces = n.min(ways * 4);
        pool::map(pieces, ways, move |k| {
            let mut c = new();
            (pool::share_start(n, pieces, k)..pool::share_start(n, pieces, k + 1)).for_each(|i| step(&mut c, i));
            c
        })
    } else {
        pool::fold(n, ways, new, step, |c| c)
    };
    // Another thread may have given up without an error of its own.
    parts.into_iter().collect()
}

/// Combine what several threads have collected.
pub fn gather(parts: Vec<Collected>, s: &Sink) -> Res<Collected> {
    if let Some(a) = &s.agg {
        let groups = merge_all(parts.into_iter().map(|p| p.groups).collect(), a, s.active)?;
        return Ok(Collected { groups, ..Collected::default() });
    }
    let mut out = Collected::default();
    let n: usize = parts.iter().map(|p| p.rows.len()).sum();
    for mut p in parts {
        out.ids.append(&mut p.ids);
        if out.rows.is_empty() {
            out.rows = p.rows;
            out.rows.reserve(n - out.rows.len());
        } else {
            out.rows.extend(p.rows);
        }
    }
    if s.is_top() {
        out.rows = sorted(std::mem::take(&mut out.rows), &s.order, s.limit, s.active);
    }
    out.rows.truncate(s.limit);
    Ok(out)
}
