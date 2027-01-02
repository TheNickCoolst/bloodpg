//! Window functions: calculated for every row from the rows around it.

use std::cmp::Ordering;
use std::ops::Range;

use crate::agg::{AggPlan, AggSpec, Groups};
use crate::ast::{BinOp, Exclude, Unit};
use crate::error::{Res, pg_err};
use crate::eval::binary;
use crate::fail;
use crate::func::Func;
use crate::sort::{SortKey, compare_rows};
use crate::value::{Row, Value, compare_for_sort};

/// Where a frame begins or ends; the distance is calculated once for the statement.
#[derive(Clone, Debug)]
pub enum Edge {
    Unbounded,
    Before(Value),
    Current,
    After(Value),
}

/// A frame with everything resolved.
#[derive(Clone, Debug)]
pub struct Frame {
    pub unit: Unit,
    pub from: Edge,
    pub to: Edge,
    pub exclude: Exclude,
}

/// A call of a window function. Everything it needs is in slots of the rows.
#[derive(Debug)]
pub struct Task {
    pub func: Func,
    /// Arguments of a window function.
    pub args: Vec<usize>,
    /// The aggregate, if it is one.
    pub agg: Option<AggSpec>,
    /// FILTER
    pub filter: Option<usize>,
    pub partition: Vec<usize>,
    pub order: Vec<SortKey>,
    pub frame: Frame,
}

/// Add the results of window functions to the rows: one more slot for each task. Afterwards the rows are in the order of
/// the last window, as in PostgreSQL.
pub fn run(rows: &mut Vec<Row>, tasks: &[Task], check: &dyn Fn() -> Res<()>) -> Res<()> {
    let mut done = vec![false; tasks.len()];
    let first = rows.first().map_or(0, Vec::len);
    rows.iter_mut().for_each(|r| r.resize(first + tasks.len(), Value::Null));
    let mut last = Vec::new();
    for i in 0..tasks.len() {
        if done[i] {
            continue;
        }
        // Those with the same window share the sorted rows.
        let same = |t: &Task| t.partition == tasks[i].partition && t.order == tasks[i].order;
        let mut keys: Vec<SortKey> =
            tasks[i].partition.iter().map(|s| SortKey { slot: *s, desc: false, nulls_first: false }).collect();
        keys.extend(tasks[i].order.iter().copied());
        let mut order: Vec<u32> = (0..rows.len() as u32).collect();
        if !keys.is_empty() {
            let r = &*rows;
            order.sort_by(|a, b| compare_rows(&r[*a as usize], &r[*b as usize], &keys));
        }
        check()?;
        for (k, t) in tasks.iter().enumerate().filter(|(_, t)| same(t)) {
            done[k] = true;
            let mut from = 0;
            while from < order.len() {
                let begin = &rows[order[from] as usize];
                let equal = |a: &Row, b: &Row| {
                    t.partition.iter().all(|s| compare_for_sort(&a[*s], &b[*s], false) == Ordering::Equal)
                };
                let n = order[from..].iter().take_while(|i| equal(begin, &rows[**i as usize])).count();
                check()?;
                let results = partition(rows, &order[from..from + n], t, check)?;
                for (i, v) in order[from..from + n].iter().zip(results) {
                    rows[*i as usize][first + k] = v;
                }
                from += n;
            }
        }
        last = order;
    }
    *rows = last.iter().map(|i| std::mem::take(&mut rows[*i as usize])).collect();
    Ok(())
}

/// The rows of a partition in their order, and which of them are equal in it.
struct Part<'a> {
    rows: &'a [Row],
    order: &'a [u32],
    t: &'a Task,
    /// Number of the group of peers of each row, and where each group begins.
    group: Vec<usize>,
    starts: Vec<usize>,
}

impl Part<'_> {
    fn row(&self, i: usize) -> &Row {
        &self.rows[self.order[i] as usize]
    }

    fn len(&self) -> usize {
        self.order.len()
    }

    fn peers(&self, group: usize) -> Range<usize> {
        self.starts[group]..self.starts.get(group + 1).copied().unwrap_or(self.len())
    }

    /// How many rows or groups a distance means.
    fn count(v: &Value, what: &str) -> Res<usize> {
        match v.as_i64() {
            Some(n) if n >= 0 && !v.is_null() => Ok(n as usize),
            _ if v.is_null() => fail!("22004", "frame {what} offset must not be null"),
            _ => fail!("22013", "frame {what} offset must not be negative"),
        }
    }

    /// The first position in the partition whose order value is at least (or beyond, if `behind`) that of row `i` plus or
    /// minus a distance.
    fn in_range(&self, i: usize, distance: &Value, minus: bool, behind: bool) -> Res<usize> {
        let [k] = self.t.order.as_slice() else {
            fail!("42P20", "RANGE with offset PRECEDING/FOLLOWING requires exactly one ORDER BY column");
        };
        let own = &self.row(i)[k.slot];
        if own.is_null() {
            // NULL is only near NULL.
            let p = self.peers(self.group[i]);
            return Ok(if behind { p.end } else { p.start });
        }
        // Backwards, the larger values come first.
        let op = if minus != k.desc { BinOp::Sub } else { BinOp::Add };
        let negative = match distance {
            Value::Interval(iv) => *iv < crate::datetime::Interval::default(),
            v => v.as_f64().is_some_and(|f| f < 0.0),
        };
        if negative {
            fail!("22013", "invalid preceding or following size in window function");
        }
        let limit = binary(op, own, distance)?;
        let before = |v: &Value| {
            let c = compare_for_sort(v, &limit, k.nulls_first);
            let c = if v.is_null() || !k.desc { c } else { c.reverse() };
            if v.is_null() {
                return k.nulls_first;
            }
            c == Ordering::Less || behind && c == Ordering::Equal
        };
        let (mut lo, mut hi) = (0, self.len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            if before(&self.row(mid)[k.slot]) { lo = mid + 1 } else { hi = mid }
        }
        Ok(lo)
    }

    /// The rows of the frame of row `i`, before anything is excluded.
    fn frame(&self, i: usize) -> Res<Range<usize>> {
        let f = &self.t.frame;
        let g = self.group[i];
        let groups = self.starts.len();
        let from = match (&f.from, f.unit) {
            (Edge::Unbounded, _) => 0,
            (Edge::Current, Unit::Rows) => i,
            (Edge::Current, _) => self.peers(g).start,
            (Edge::Before(n), Unit::Rows) => i.saturating_sub(Self::count(n, "starting")?),
            (Edge::After(n), Unit::Rows) => i.saturating_add(Self::count(n, "starting")?).min(self.len()),
            (Edge::Before(n), Unit::Groups) => self.peers(g.saturating_sub(Self::count(n, "starting")?)).start,
            (Edge::After(n), Unit::Groups) => match g.saturating_add(Self::count(n, "starting")?) {
                g if g < groups => self.peers(g).start,
                _ => self.len(),
            },
            (Edge::Before(n), Unit::Range) => self.in_range(i, n, true, false)?,
            (Edge::After(n), Unit::Range) => self.in_range(i, n, false, false)?,
        };
        let to = match (&f.to, f.unit) {
            (Edge::Unbounded, _) => self.len(),
            (Edge::Current, Unit::Rows) => i + 1,
            (Edge::Current, _) => self.peers(g).end,
            (Edge::Before(n), Unit::Rows) => (i + 1).saturating_sub(Self::count(n, "ending")?),
            (Edge::After(n), Unit::Rows) => (i + 1).saturating_add(Self::count(n, "ending")?).min(self.len()),
            (Edge::Before(n), Unit::Groups) => match g.checked_sub(Self::count(n, "ending")?) {
                Some(g) => self.peers(g).end,
                None => 0,
            },
            (Edge::After(n), Unit::Groups) => {
                self.peers(g.saturating_add(Self::count(n, "ending")?).min(groups - 1)).end
            }
            (Edge::Before(n), Unit::Range) => self.in_range(i, n, true, true)?,
            (Edge::After(n), Unit::Range) => self.in_range(i, n, false, true)?,
        };
        Ok(from..to.max(from))
    }

    /// Is position `k` left out of the frame of row `i`?
    fn excluded(&self, i: usize, k: usize) -> bool {
        match self.t.frame.exclude {
            Exclude::Nothing => false,
            Exclude::Current => k == i,
            Exclude::Group => self.group[k] == self.group[i],
            Exclude::Ties => k != i && self.group[k] == self.group[i],
        }
    }

    fn arg(&self, i: usize, k: usize) -> Option<&Value> {
        self.t.args.get(k).map(|s| &self.row(i)[*s])
    }
}

fn partition(rows: &[Row], order: &[u32], t: &Task, check: &dyn Fn() -> Res<()>) -> Res<Vec<Value>> {
    let n = order.len();
    let (mut group, mut starts) = (Vec::with_capacity(n), Vec::new());
    for i in 0..n {
        let new =
            i == 0 || compare_rows(&rows[order[i - 1] as usize], &rows[order[i] as usize], &t.order) != Ordering::Equal;
        if new {
            starts.push(i);
        }
        group.push(starts.len() - 1);
    }
    let p = Part { rows, order, t, group, starts };
    if let Some(a) = &t.agg {
        return aggregate(&p, a, check);
    }
    let int = |n: usize| Value::Int(n as i64);
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        if i % 4096 == 0 {
            check()?;
        }
        let peers = p.peers(p.group[i]);
        out.push(match t.func {
            Func::RowNumber => int(i + 1),
            Func::Rank => int(peers.start + 1),
            Func::DenseRank => int(p.group[i] + 1),
            Func::PercentRank if n == 1 => Value::Float(0.0),
            Func::PercentRank => Value::Float(peers.start as f64 / (n - 1) as f64),
            Func::CumeDist => Value::Float(peers.end as f64 / n as f64),
            Func::Ntile => match p.arg(i, 0).filter(|v| !v.is_null()).and_then(Value::as_i64) {
                None => Value::Null,
                Some(b) if b <= 0 => fail!("22014", "argument of ntile must be greater than zero"),
                Some(b) => {
                    // The first ones get one row more if it does not divide evenly.
                    let b = (b as usize).min(n.max(1));
                    let (size, more) = (n / b, n % b);
                    let big = more * (size + 1);
                    int(if i < big { i / (size + 1) } else { more + (i - big) / size.max(1) } + 1)
                }
            },
            Func::Lag | Func::Lead => {
                let by = match p.arg(i, 1) {
                    None => Some(1),
                    Some(v) => v.as_i64().filter(|_| !v.is_null()),
                };
                match by {
                    None => Value::Null,
                    Some(by) => {
                        let by = if t.func == Func::Lag { by.saturating_neg() } else { by };
                        match usize::try_from((i as i64).saturating_add(by)).ok().filter(|k| *k < n) {
                            Some(k) => p.arg(k, 0).cloned().unwrap_or_default(),
                            None => p.arg(i, 2).cloned().unwrap_or_default(),
                        }
                    }
                }
            }
            Func::FirstValue | Func::LastValue | Func::NthValue => {
                let f = p.frame(i)?;
                let mut inside = f.filter(|k| !p.excluded(i, *k));
                let at = match t.func {
                    Func::FirstValue => inside.next(),
                    Func::LastValue => inside.next_back(),
                    _ => match p.arg(i, 1).and_then(Value::as_i64) {
                        Some(k) if k > 0 => inside.nth(k as usize - 1),
                        Some(_) => fail!("22016", "argument of nth_value must be greater than zero"),
                        None => None,
                    },
                };
                at.and_then(|k| p.arg(k, 0)).cloned().unwrap_or_default()
            }
            _ => return Err(pg_err("42809", "OVER specified, but this is not a window function")),
        });
    }
    Ok(out)
}

/// An aggregate over the frame of each row.
fn aggregate(p: &Part, a: &AggSpec, check: &dyn Fn() -> Res<()>) -> Res<Vec<Value>> {
    let mut plan = AggPlan { specs: vec![a.clone()], ..AggPlan::default() };
    plan.settle();
    let counts = |k: usize| p.t.filter.is_none_or(|f| p.row(k)[f].as_bool() == Some(true));
    let feed = |g: &mut Groups, k: usize| if counts(k) { g.feed(p.row(k), &plan) } else { Ok(()) };
    let n = p.len();
    let mut out = Vec::with_capacity(n);
    // Frames that only grow can go on with what they have.
    let grows = matches!(p.t.frame.from, Edge::Unbounded) && p.t.frame.exclude == Exclude::Nothing;
    let mut running = Groups::default();
    let mut end = 0;
    let mut last: Option<(Range<usize>, Value)> = None;
    for i in 0..n {
        if i % 1024 == 0 {
            check()?;
        }
        let f = p.frame(i)?;
        if let Some((same, v)) = &last
            && *same == f
            && p.t.frame.exclude == Exclude::Nothing
        {
            out.push(v.clone());
            continue;
        }
        let v = if grows && f.end >= end {
            for k in end..f.end {
                feed(&mut running, k)?;
            }
            end = f.end;
            running.only(&plan)?
        } else {
            let mut g = Groups::default();
            for k in f.clone().filter(|k| !p.excluded(i, *k)) {
                feed(&mut g, k)?;
            }
            g.only(&plan)?
        };
        last = Some((f, v.clone()));
        out.push(v);
    }
    Ok(out)
}
