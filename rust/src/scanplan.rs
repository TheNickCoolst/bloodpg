//! What a scan of one table has to do.

use std::sync::Arc;

use crate::access::{Probe, probe_of};
use crate::ast::{BinOp, Expr};
use crate::column::Column;
use crate::join::HashJoin;
use crate::numeric::{Dec, pow10, scaled};
use crate::schema::{TableSchema, TypeId};
use crate::shard::Block;
use crate::sink::Sink;
use crate::text::Str;
use crate::value::Value;

/// Take a condition apart where AND joins its parts.
pub fn split_and(e: Expr, out: &mut Vec<Expr>) {
    match e {
        Expr::Bin { op: BinOp::And, left, right } => {
            split_and(*left, out);
            split_and(*right, out);
        }
        e => out.push(e),
    }
}

/// Mark the slots that an expression reads.
pub fn mark(e: &Expr, used: &mut [bool]) {
    e.walk(&mut |x| {
        if let Expr::Slot(i) = x
            && let Some(u) = used.get_mut(*i)
        {
            *u = true;
        }
    });
}

/// A condition that can be tested on the columns, without building a value.
#[derive(Clone, Debug)]
pub enum Test {
    /// An integer, date or time between bounds.
    Ints {
        col: usize,
        lo: i64,
        hi: i64,
    },
    /// An integer, date or time other than this one.
    IntIsNot {
        col: usize,
        n: i64,
    },
    Null {
        col: usize,
        negated: bool,
    },
    TextIs {
        col: usize,
        want: Str,
        negated: bool,
    },
    TextLike {
        col: usize,
        pat: Str,
        no_case: bool,
        negated: bool,
    },
    /// A `numeric` whose value times 10^`scale` lies between bounds.
    Scaled {
        col: usize,
        scale: usize,
        lo: i64,
        hi: i64,
    },
    Any(Vec<Test>),
    All(Vec<Test>),
    /// The expression has to be calculated.
    Other,
}

impl Test {
    /// Can it be tested for a whole column at once?
    pub fn is_columnar(&self) -> bool {
        matches!(self, Test::Ints { .. } | Test::IntIsNot { .. } | Test::Null { .. })
    }

    /// Cheap tests come first.
    fn rank(&self) -> usize {
        match self {
            Test::Ints { .. } => 0,
            Test::IntIsNot { .. } | Test::Null { .. } => 1,
            Test::TextIs { .. } => 2,
            Test::Scaled { .. } => 3,
            Test::Any(_) | Test::All(_) => 4,
            Test::TextLike { .. } => 5,
            Test::Other => 6,
        }
    }

    /// About how many ns it takes.
    fn cost(&self) -> usize {
        match self {
            Test::Ints { .. } | Test::IntIsNot { .. } | Test::Null { .. } => 4,
            Test::TextIs { .. } | Test::Scaled { .. } => 15,
            Test::TextLike { .. } => 50,
            Test::Any(tests) | Test::All(tests) => tests.iter().map(Test::cost).sum(),
            Test::Other => 20,
        }
    }

    /// Test a row as it is stored. `None`: the expression has to be calculated.
    #[inline]
    pub fn check(&self, cols: &[Column], slot: usize) -> Option<bool> {
        Some(match self {
            Test::Ints { col, lo, hi } => cols[*col].int(slot).is_some_and(|x| *lo <= x && x <= *hi),
            Test::IntIsNot { col, n } => cols[*col].int(slot).is_some_and(|x| x != *n),
            Test::Null { col, negated } => cols[*col].is_null(slot) != *negated,
            Test::TextIs { col, want, negated } => {
                let c = &cols[*col];
                !c.is_null(slot) && (c.text(slot) == want.as_bytes()) != *negated
            }
            Test::TextLike { col, pat, no_case, negated } => {
                let c = &cols[*col];
                !c.is_null(slot) && crate::bytes::sql_like(c.text(slot), pat.as_bytes(), *no_case) != *negated
            }
            Test::Scaled { col, scale, lo, hi } => {
                let c = &cols[*col];
                if c.is_null(slot) {
                    return Some(false);
                }
                let n = scaled(c.text(slot), *scale)?;
                *lo <= n && n <= *hi
            }
            Test::Any(tests) => {
                for t in tests {
                    if t.check(cols, slot)? {
                        return Some(true);
                    }
                }
                false
            }
            Test::All(tests) => {
                for t in tests {
                    if !t.check(cols, slot)? {
                        return Some(false);
                    }
                }
                true
            }
            Test::Other => return None,
        })
    }
}

/// Does a column of this type hold integers?
pub fn is_int_backed(ty: TypeId) -> bool {
    ty.is_int() || matches!(ty, TypeId::Date | TypeId::Timestamp | TypeId::Timestamptz)
}

/// The integer behind a value, if a column of type `ty` stores it like that.
fn int_backed(v: &Value, ty: TypeId) -> Option<i64> {
    match (ty, v) {
        (TypeId::Int2 | TypeId::Int4 | TypeId::Int8, Value::Int(_)) => v.stored_int(),
        (TypeId::Date, Value::Date(_)) | (TypeId::Timestamp, Value::Ts(_)) | (TypeId::Timestamptz, Value::TsTz(_)) => {
            v.stored_int()
        }
        _ => None,
    }
}

/// The first multiple of 10^-`scale` from `v` on, or the last one up to it, as an integer. `strict`: `v` itself does not
/// count.
fn scaled_bound(v: &Value, scale: usize, from: bool, strict: bool) -> Option<i64> {
    let x = match v {
        Value::Int(_) | Value::Num(_) => v.as_dec()?.mul(&Dec::from_i64(pow10(scale))),
        _ => return None,
    };
    let at = if from { x.ceil() } else { x.floor() };
    let n = at.to_i64()?;
    match strict && at.compare(&x).is_eq() {
        false => Some(n),
        true if from => n.checked_add(1),
        true => n.checked_sub(1),
    }
}

/// An integer as a value of a column that stores it.
pub fn typed_int(n: i64, ty: TypeId) -> Value {
    match ty {
        TypeId::Date => Value::Date(n),
        TypeId::Timestamp => Value::Ts(n),
        TypeId::Timestamptz => Value::TsTz(n),
        _ => Value::Int(n),
    }
}

pub fn test_of(e: &Expr, schema: &TableSchema, cols: &[usize], base: usize) -> Test {
    let column = |slot: usize| {
        let c = slot.checked_sub(base).and_then(|i| cols.get(i))?;
        Some((*c, schema.cols.get(*c)?.ty))
    };
    match e {
        Expr::Bin { op: BinOp::Ne, left, right } => {
            if let (Expr::Slot(i), Expr::Lit(v)) = (&**left, &**right)
                && let Some((col, ty)) = column(*i)
            {
                if let (Value::Text(s), TypeId::Text) = (v, ty) {
                    return Test::TextIs { col, want: s.clone(), negated: true };
                }
                if let Some(n) = int_backed(v, ty) {
                    return Test::IntIsNot { col, n };
                }
            }
            return Test::Other;
        }
        Expr::IsNull { expr, negated } => {
            return match **expr {
                Expr::Slot(i) => column(i).map_or(Test::Other, |(col, _)| Test::Null { col, negated: *negated }),
                _ => Test::Other,
            };
        }
        Expr::Like { expr, pat, no_case, negated } => {
            if let (Expr::Slot(i), Expr::Lit(Value::Text(s))) = (&**expr, &**pat)
                && let Some((col, TypeId::Text)) = column(*i)
            {
                return Test::TextLike { col, pat: s.clone(), no_case: *no_case, negated: *negated };
            }
            return Test::Other;
        }
        Expr::Bin { op: op @ (BinOp::Or | BinOp::And), left, right } => {
            let mut tests = Vec::new();
            for e in [left, right] {
                match test_of(e, schema, cols, base) {
                    Test::Other => return Test::Other,
                    Test::Any(t) if *op == BinOp::Or => tests.extend(t),
                    Test::All(t) if *op == BinOp::And => tests.extend(t),
                    t => tests.push(t),
                }
            }
            tests.sort_by_key(Test::rank);
            return if *op == BinOp::Or { Test::Any(tests) } else { Test::All(tests) };
        }
        Expr::InSet(_) => return Test::Other,
        _ => {}
    }
    let Some((slot, probe)) = probe_of(e) else { return Test::Other };
    let Some((col, ty)) = column(slot) else { return Test::Other };
    // Strict comparisons leave the bound itself out.
    let op = match e {
        Expr::Bin { op, left, .. } if matches!(**left, Expr::Slot(_)) => *op,
        Expr::Bin { op, .. } => op.flipped(),
        _ => BinOp::Eq,
    };
    if let (TypeId::Numeric, Some(scale)) = (ty, schema.cols[col].scale()) {
        let lo = |v: &Value| scaled_bound(v, scale, true, op == BinOp::Gt);
        let hi = |v: &Value| scaled_bound(v, scale, false, op == BinOp::Lt);
        let bounds = match &probe {
            Probe::Keys(keys) => {
                if let [v] = keys.as_slice() {
                    (lo(v), hi(v))
                } else {
                    (None, None)
                }
            }
            Probe::Range(l, h) => (l.as_ref().map_or(Some(i64::MIN), lo), h.as_ref().map_or(Some(i64::MAX), hi)),
        };
        return match bounds {
            (Some(lo), Some(hi)) => Test::Scaled { col, scale, lo, hi },
            _ => Test::Other,
        };
    }
    let bound = |v: Option<Value>, none: i64| v.map_or(Some(none), |v| int_backed(&v, ty));
    let (mut lo, mut hi) = match probe {
        Probe::Keys(keys) => match keys.as_slice() {
            [Value::Text(s)] if ty == TypeId::Text => return Test::TextIs { col, want: s.clone(), negated: false },
            [v] => match int_backed(v, ty) {
                Some(n) => (n, n),
                None => return Test::Other,
            },
            _ => return Test::Other,
        },
        Probe::Range(l, h) => match (bound(l, i64::MIN), bound(h, i64::MAX)) {
            (Some(l), Some(h)) => (l, h),
            _ => return Test::Other,
        },
    };
    let next = match op {
        BinOp::Gt => lo.checked_add(1).map(|l| (l, hi)),
        BinOp::Lt => hi.checked_sub(1).map(|h| (lo, h)),
        _ => Some((lo, hi)),
    };
    match next {
        Some(n) => (lo, hi) = n,
        None => return Test::Other,
    }
    Test::Ints { col, lo, hi }
}

/// A condition and the fast way to test it.
#[derive(Clone, Debug)]
pub struct Pred {
    pub test: Test,
    pub expr: Expr,
}

/// What to do with the rows of a table, and which columns that takes.
#[derive(Clone)]
pub struct ScanPlan {
    /// Columns of the table behind the slots from `base` on.
    pub cols: Vec<usize>,
    pub base: usize,
    /// Slots of a row.
    pub width: usize,
    pub preds: Vec<Pred>,
    /// Positions in `cols` that are read for the conditions that have to be calculated, then for the order, and at
    /// last.
    pub test_cols: Vec<usize>,
    pub order_cols: Vec<usize>,
    pub late_cols: Vec<usize>,
    /// Those that any condition reads: needed if a row comes from the undo log.
    pub all_test_cols: Vec<usize>,
    /// Time for reading the columns of a row, in ns.
    pub(crate) col_cost: usize,
    /// Column of the first sort key if it holds integers: whole blocks can be out of the running.
    pub lead: Option<usize>,
    /// Rows go through this join first, and `sink` gets its results.
    pub join: Option<Arc<HashJoin>>,
    pub sink: Arc<Sink>,
    /// Rows of the result in front of this one are not looked at (OFFSET).
    pub skip: usize,
    /// Only collect where the rows are.
    pub ids: bool,
    /// Only divide the rows by their key into so many parts.
    pub split: usize,
}

impl ScanPlan {
    /// `conditions` and `need` refer to slots; `need` marks those that are used after the scan.
    pub fn new(
        schema: &TableSchema,
        cols: &[usize],
        base: usize,
        conditions: &[Expr],
        need: &[bool],
        sink: Arc<Sink>,
    ) -> ScanPlan {
        let width = sink.width;
        let (mut any, mut slow, mut sorts) = (vec![false; width], vec![false; width], vec![false; width]);
        let mut preds: Vec<Pred> =
            conditions.iter().map(|e| Pred { test: test_of(e, schema, cols, base), expr: e.clone() }).collect();
        // The cheap ones first.
        preds.sort_by_key(|p| p.test.rank());
        for p in &preds {
            mark(&p.expr, &mut any);
            if matches!(p.test, Test::Other) {
                mark(&p.expr, &mut slow);
            }
        }
        if sink.is_top() {
            sink.order.iter().filter(|k| k.slot < width).for_each(|k| sorts[k.slot] = true);
        }
        let mut p = ScanPlan {
            cols: cols.to_vec(),
            base,
            width,
            preds,
            test_cols: Vec::new(),
            order_cols: Vec::new(),
            late_cols: Vec::new(),
            all_test_cols: Vec::new(),
            col_cost: 0,
            lead: None,
            join: None,
            sink,
            skip: 0,
            ids: false,
            split: 0,
        };
        for (i, c) in cols.iter().enumerate() {
            let s = base + i;
            if any[s] {
                p.all_test_cols.push(i);
            }
            if slow[s] || sorts[s] || need[s] {
                p.col_cost += match schema.cols.get(*c).map(|c| c.ty) {
                    Some(TypeId::Text | TypeId::Numeric | TypeId::Bytea) => 50,
                    _ => 10,
                };
            }
            if slow[s] {
                p.test_cols.push(i);
            } else if sorts[s] {
                p.order_cols.push(i);
            } else if need[s] {
                p.late_cols.push(i);
            }
        }
        if p.sink.is_top() {
            let col = p.sink.order[0].slot.checked_sub(base).and_then(|i| cols.get(i));
            p.lead = col.copied().filter(|c| schema.cols.get(*c).is_some_and(|c| is_int_backed(c.ty)));
        }
        p
    }

    /// About how long one thread takes for a row, in ns. Errors matter little: the number of threads grows more slowly
    /// than the work.
    pub fn row_cost(&self) -> usize {
        fn expr_cost(e: &Expr) -> usize {
            let mut ns = 0;
            e.walk(&mut |x| ns += if matches!(x, Expr::Slot(_) | Expr::Lit(_)) { 0 } else { 40 });
            ns
        }
        let spec_cost = |s: &crate::agg::AggSpec| {
            let mut ns = if s.order.is_empty() { 20 } else { 200 };
            s.each(&mut |e| ns += expr_cost(e));
            ns
        };
        let test = |p: &Pred| p.test.cost() + if matches!(p.test, Test::Other) { expr_cost(&p.expr) } else { 0 };
        let mut rest = self.col_cost + if self.join.is_some() { 120 } else { 0 };
        rest += match &self.sink.agg {
            Some(a) => {
                let group: usize = a.group.iter().map(|g| 50 + expr_cost(g)).sum();
                30 + group + a.specs.iter().map(spec_cost).sum::<usize>()
            }
            None if self.sink.is_top() => 30,
            None => 80 + self.sink.project.iter().map(expr_cost).sum::<usize>(),
        };
        // Without knowing better: half of the rows meet the conditions.
        8 + self.preds.iter().map(test).sum::<usize>() + if self.preds.is_empty() { rest } else { rest / 2 }
    }

    /// Slots of a block that can meet the conditions, going by its bounds and by columns in which the values never
    /// decrease. That holds for older versions, too: neither forgets a value.
    pub fn block_range(&self, b: &Block) -> (usize, usize) {
        let (mut from, mut to) = (0, b.rows());
        for p in &self.preds {
            if let Test::Ints { col, lo, hi } = p.test {
                let c = &b.cols[col];
                let Some((min, max)) = c.bounds().filter(|(min, max)| *max >= lo && *min <= hi) else { return (0, 0) };
                if c.is_sorted() && (min < lo || max > hi) {
                    let (a, z) = c.sorted_range(lo, hi, b.rows());
                    (from, to) = (from.max(a), to.min(z));
                }
            }
        }
        if from < to { (from, to) } else { (0, 0) }
    }

    /// Add the condition that an integer column lies between bounds.
    pub fn narrow(&mut self, schema: &TableSchema, col: usize, lo: i64, hi: i64) {
        let Some(i) = self.cols.iter().position(|c| *c == col) else { return };
        let ty = schema.cols[col].ty;
        let parts = [Expr::Slot(self.base + i), Expr::Lit(typed_int(lo, ty)), Expr::Lit(typed_int(hi, ty))];
        let expr = Expr::Between { parts: Box::new(parts), negated: false };
        self.preds.insert(0, Pred { test: Test::Ints { col, lo, hi }, expr });
        // Older versions are tested with the expression.
        if !self.all_test_cols.contains(&i) {
            self.all_test_cols.push(i);
        }
    }

    /// Has a condition on integers?
    pub fn is_narrowed(&self) -> bool {
        self.preds.iter().any(|p| matches!(p.test, Test::Ints { .. }))
    }
}
