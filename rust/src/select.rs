//! SELECT: which columns of which tables it takes, what runs where, and the result.

use std::sync::Arc;
use std::time::Instant;

use crate::agg::{AggPlan, AggSpec, Sieve, extract, spec_of};
use crate::ast::{
    BinOp, Bound, Call, Exclude, Expr, JoinKind, Locking, SelectItem, SelectStmt, SetOp, TableRef, Unit, Window, With,
};
use crate::dml::CTID;
use crate::error::{PgError, Res};
use crate::eval::{eval, leaf, value};
use crate::fail;
use crate::from::{From, filter_rows, group_rows};
use crate::func::{Func, Kind};
use crate::hash::{Map, Set};
use crate::keyset::{KeySet, push_key};
use crate::live::Live;
use crate::names::{
    Names, OutCol, Outer, Params, Scope, comparable, condition, expr_type, in_order, label, needs_session, value_oid,
};
use crate::pool;
use crate::scanplan::{ScanPlan, mark, split_and};
use crate::schema::TypeId;
use crate::session::{Cte, Session};
use crate::sink::Sink;
use crate::sort::{SortKey, compare_rows, pieces, sorted, thread_count};
use crate::stack;
use crate::sync::lock;
use crate::value::{Row, Value};
use crate::window::{self, Edge, Task};

/// What a statement runs with.
pub struct Cx<'a> {
    pub s: &'a mut Session,
    pub params: &'a Params,
}

/// How a query is run.
#[derive(Clone, Copy, Debug, Default)]
pub struct Ask {
    /// Only check it and find out its columns.
    pub dry: bool,
    /// Names that are not known are an error, even beside tables of the catalog, which are only there in part.
    pub strict: bool,
    /// More rows than this do not matter.
    pub most: Option<usize>,
}

impl Ask {
    pub const ALL: Ask = Ask { dry: false, strict: false, most: None };
    pub const DRY: Ask = Ask { dry: true, strict: false, most: None };
    const STRICT: Ask = Ask { dry: true, strict: true, most: None };
}

/// Subqueries inside of each other. Nobody writes so many, and every level takes time and stack.
const MOST_NESTED: u32 = 150;

/// What is known about the subqueries of a statement while it runs, by the address of their text. A subquery inside of
/// one that runs for every row runs only once itself if it does not depend on the row.
#[derive(Debug, Default)]
pub struct Memo {
    depth: u32,
    /// Does it stand on its own?
    alone: Map<usize, bool>,
    values: Map<usize, Value>,
    /// Its values, and if there was a NULL.
    sets: Map<usize, (Arc<KeySet>, bool)>,
    /// Those that run for every row.
    dependent: Map<usize, Dependent>,
    /// Rows of VALUES with the types of their columns. They are calculated once, whoever reads them how often.
    pub lists: Map<usize, (Vec<u32>, Arc<Vec<Row>>)>,
    /// Rows of subqueries that stand on their own but are no set.
    rows: Map<usize, Arc<Vec<Row>>>,
    /// Types of what subqueries return.
    types: Map<usize, u32>,
    /// The statement changes settings itself, so they are not the same for every row.
    sets_settings: bool,
}

impl Memo {
    /// A new one at the same depth: for a query that runs again with other rows behind its names.
    fn anew(&mut self) -> Memo {
        let (depth, sets_settings) = (self.depth, self.sets_settings);
        std::mem::replace(self, Memo { depth, sets_settings, ..Memo::default() })
    }
}

fn address(q: &Arc<SelectStmt>) -> usize {
    Arc::as_ptr(q) as usize
}

/// Columns and rows of a query.
#[derive(Debug, Default)]
pub struct Output {
    pub cols: Vec<OutCol>,
    pub rows: Vec<Row>,
}

/// A column of the result.
#[derive(Debug)]
struct Item {
    expr: Expr,
    name: String,
    oid: u32,
}

impl Item {
    /// In a set operation, a text that stands for itself takes the type of the other queries.
    fn open_type(&mut self) {
        if matches!(self.expr, Expr::Lit(Value::Text(_))) {
            self.oid = 0;
        }
    }
}

struct OrderKey {
    expr: Expr,
    /// The column of the result that it names.
    out: Option<usize>,
    /// The values are labels: their order is not that of their texts.
    labels: bool,
    desc: bool,
    nulls_first: bool,
}

impl OrderKey {
    fn at(&self, slot: usize) -> SortKey {
        SortKey { slot, desc: self.desc, nulls_first: self.nulls_first }
    }
}

/// Run a query that stands on its own.
pub fn run(cx: &mut Cx, q: &SelectStmt) -> Res<Output> {
    let pin = cx.s.pin();
    let r = select(cx, q, &Outer::default(), Ask::ALL);
    cx.s.unpin(pin);
    r
}

/// Names and types of the columns, without running the query.
pub fn describe(cx: &mut Cx, q: &SelectStmt) -> Res<Vec<OutCol>> {
    let pin = cx.s.pin();
    let r = select(cx, q, &Outer::default(), Ask::DRY);
    cx.s.unpin(pin);
    Ok(r?.cols)
}

/// Run a query that can refer to the row of an enclosing one.
pub fn select(cx: &mut Cx, q: &SelectStmt, outer: &Outer, ask: Ask) -> Res<Output> {
    stack::check()?;
    cx.s.cell.check()?;
    if cx.s.memo.depth >= MOST_NESTED {
        fail!("54001", "subqueries are nested too deeply");
    }
    let (ctes, fresh) = (cx.s.ctes.len(), cx.s.fresh);
    cx.s.memo.depth += 1;
    let r = with_locks(cx, q, outer, ask).and_then(|mut r| {
        if q.names.len() > r.cols.len() {
            fail!("42P10", "a query has {} columns but {} names are given", r.cols.len(), q.names.len());
        }
        r.cols.iter_mut().zip(&q.names).for_each(|(c, n)| n.clone_into(&mut c.name));
        Ok(r)
    });
    cx.s.memo.depth -= 1;
    cx.s.fresh = fresh;
    cx.s.ctes.truncate(ctes);
    r
}

fn with_locks(cx: &mut Cx, q: &SelectStmt, outer: &Outer, ask: Ask) -> Res<Output> {
    let Some(l) = q.locking.as_deref().filter(|_| !ask.dry && cx.s.tx.active) else {
        cx.s.fresh = false;
        return in_scope(cx, q, outer, ask);
    };
    cx.s.may_write()?;
    // The rows that are locked are found with the queries of WITH as well.
    for w in &q.ctes {
        with_query(cx, w, q.recursive, outer, ask, None)?;
    }
    let plain = SelectStmt { ctes: Vec::new(), ..q.clone() };
    let l: &Locking = l;
    let only = crate::dml::lock_rows(cx, &plain, l, outer)?;
    cx.s.fresh = false;
    in_scope(cx, &only, outer, ask)
}

// ---- WITH

/// Run a query of WITH, or only find out its columns, and make its rows known by its name. `most`: more rows than this
/// do not matter.
pub fn with_query(cx: &mut Cx, w: &With, recursive: bool, outer: &Outer, ask: Ask, most: Option<usize>) -> Res<()> {
    let ask = Ask { most: None, ..ask };
    let r = match &w.write {
        Some(stmt) => {
            let r = if ask.dry {
                let cols = crate::exec::columns_of_write(cx, stmt)?.unwrap_or_default();
                Output { cols, rows: Vec::new() }
            } else {
                let r = crate::exec::write(cx, stmt)?;
                crate::exec::hide_changes(cx, stmt)?;
                Output { cols: r.cols, rows: r.rows }
            };
            named(r, &w.query.names)?
        }
        None if recursive && names_itself(&w.query, &w.name) => rows_of_recursion(cx, w, outer, ask, most)?,
        None => select(cx, &w.query, outer, ask)?,
    };
    cx.s.ctes.push(Cte { name: w.name.clone(), names: Names::of_result(&r.cols, &w.name), rows: Arc::new(r.rows) });
    Ok(())
}

/// Give the first columns of a result other names.
fn named(mut r: Output, names: &[String]) -> Res<Output> {
    if names.len() > r.cols.len() {
        fail!("42P10", "a query has {} columns but {} names are given", r.cols.len(), names.len());
    }
    r.cols.iter_mut().zip(names).for_each(|(c, n)| n.clone_into(&mut c.name));
    Ok(r)
}

/// Does a query read from something with this name?
pub fn names_itself(q: &SelectStmt, name: &str) -> bool {
    let mut hit = false;
    crate::expand::visit(q, &mut |p| hit |= matches!(p, crate::expand::Part::Table(t) if t == name));
    hit
}

/// `first UNION [ALL] again`: the second query runs as long as it finds rows, each time with those that it found last.
fn rows_of_recursion(cx: &mut Cx, w: &With, outer: &Outer, ask: Ask, most: Option<usize>) -> Res<Output> {
    /// Without the last query of the chain, and what links that one to it.
    fn apart(q: &SelectStmt) -> Option<(SelectStmt, SetOp, Arc<SelectStmt>)> {
        let (op, next) = q.next.as_ref()?;
        match apart(next) {
            None => Some((SelectStmt { next: None, ..q.clone() }, *op, Arc::clone(next))),
            Some((rest, last_op, last)) => {
                Some((SelectStmt { next: Some((*op, Arc::new(rest))), ..q.clone() }, last_op, last))
            }
        }
    }
    let form = || {
        let m = format!(
            "recursive query \"{}\" does not have the form non-recursive-term UNION [ALL] recursive-term",
            w.name
        );
        crate::error::pg_err("42P19", m)
    };
    let (first, op, again) = apart(&w.query).ok_or_else(form)?;
    let all_rows = match op {
        SetOp::UnionAll => true,
        SetOp::Union => false,
        _ => return Err(form()),
    };
    if names_itself(&first, &w.name) {
        fail!("42P19", "recursive reference to query \"{}\" must not appear within its non-recursive term", w.name);
    }
    if !first.order_by.is_empty() || first.limit.is_some() || first.offset.is_some() {
        fail!("0A000", "ORDER BY, LIMIT and OFFSET in a recursive query are not implemented");
    }
    let base = select(cx, &first, outer, ask)?;
    let names = Names::of_result(&base.cols, &w.name);
    let run = |cx: &mut Cx, rows: Arc<Vec<Row>>, ask: Ask| {
        cx.s.ctes.push(Cte { name: w.name.clone(), names: names.clone(), rows });
        let memo = cx.s.memo.anew();
        let r = select(cx, &again, outer, ask);
        cx.s.memo = memo;
        cx.s.ctes.pop();
        let r = r?;
        if r.cols.len() != names.len() {
            fail!("42601", "each UNION query must have the same number of columns");
        }
        Ok(r)
    };
    if ask.dry {
        run(cx, Arc::default(), ask)?;
        return Ok(base);
    }
    let mut seen: Set<Vec<u8>> = Set::default();
    let mut new = |rows: &mut Vec<Row>| {
        if !all_rows {
            rows.retain(|r| seen.insert(crate::keyset::key_of(r)));
        }
    };
    let Output { cols, mut rows } = base;
    new(&mut rows);
    let mut last = Arc::new(rows.clone());
    while !last.is_empty() && most.is_none_or(|m| rows.len() < m) {
        cx.s.cell.check()?;
        let mut found = run(cx, last, Ask::ALL)?.rows;
        typed_rows(&mut found, &cols.iter().map(|c| c.oid).collect::<Vec<_>>())?;
        new(&mut found);
        rows.extend_from_slice(&found);
        last = Arc::new(found);
    }
    Ok(Output { cols, rows })
}

/// The rows of a recursive query that matter to the one that reads it, if that is all it does.
fn enough(cx: &mut Cx, q: &SelectStmt, outer: &Outer) -> Res<Option<usize>> {
    let plain = q.joins.is_empty()
        && q.filter.is_none()
        && q.group_by.is_empty()
        && q.sets.is_empty()
        && q.having.is_none()
        && !q.distinct
        && q.distinct_on.is_empty()
        && q.order_by.is_empty()
        && q.next.is_none()
        && !q.items.iter().any(|i| {
            matches!(i, SelectItem::Expr { expr, .. } if expr.has_aggregate() || expr.has_window() || spreads(expr))
        });
    if !q.recursive || !plain || q.limit.is_none() || q.ctes.len() != 1 {
        return Ok(None);
    }
    let blank = Scope { names: Names::default(), lenient: false, outer, params: cx.params };
    let skip = count_arg(cx, &blank, q.offset.as_ref(), "OFFSET")?.unwrap_or(0);
    Ok(count_arg(cx, &blank, q.limit.as_ref(), "LIMIT")?.map(|l| l.saturating_add(skip)))
}

// ---- expressions

/// Resolve names, calculate constants, and run subqueries that do not depend on the row. `filter`: NULL counts as false.
pub fn prepare(cx: &mut Cx, scope: &Scope, e: &Expr, filter: bool) -> Res<Expr> {
    if !needs_session(e) {
        return scope.bind(e);
    }
    let e = with_types(cx, scope, e)?;
    let e = fold(cx, scope, e, filter)?;
    scope.bind(&e)
}

/// Note beside subqueries what type their values have, because nobody can tell that later.
fn with_types(cx: &mut Cx, scope: &Scope, e: &Expr) -> Res<Expr> {
    let mut e = e.clone();
    if !e.any(|x| matches!(x, Expr::Subquery(_) | Expr::InSubquery { .. })) {
        return Ok(e);
    }
    let mut outer = None;
    e.replace(&mut |x| {
        if let Expr::InSubquery { expr, query, .. } = x
            && !matches!(**expr, Expr::Row(_))
        {
            if cx.s.memo.types.contains_key(&address(query)) {
                return Ok(None);
            }
            let outer = outer.get_or_insert_with(|| {
                let names = Arc::new(all_names(scope));
                Outer { row: vec![Value::Null; names.len()], names }
            });
            let cols = select(cx, query, outer, Ask::DRY)?.cols;
            if cols.len() != 1 {
                fail!("42601", "subquery has too many columns");
            }
            cx.s.memo.types.insert(address(query), cols[0].oid);
            let left = scope.resolve(expr, false)?;
            if !matches!(left, Expr::Lit(Value::Text(_))) {
                comparable("=", expr_type(&left, &scope.names), cols[0].oid)?;
            }
            return Ok(None);
        }
        let (q, array) = match x {
            Expr::AsArray { expr, .. } if matches!(**expr, Expr::Subquery(_)) => return Ok(Some(x.clone())),
            Expr::Subquery(q) => (q, false),
            Expr::Call(c) if c.func == Func::ArraySubquery => match c.args.as_slice() {
                [Expr::Subquery(q)] => (q, true),
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        let oid = match cx.s.memo.types.get(&address(q)) {
            Some(oid) => *oid,
            None => {
                let outer = outer.get_or_insert_with(|| {
                    let names = Arc::new(all_names(scope));
                    Outer { row: vec![Value::Null; names.len()], names }
                });
                let cols = select(cx, q, outer, Ask::DRY)?.cols;
                if cols.len() != 1 {
                    fail!("42601", "subquery must return only one column");
                }
                let oid = cols[0].oid;
                cx.s.memo.types.insert(address(q), oid);
                oid
            }
        };
        let oid = if array { crate::schema::array_oid(oid) } else { oid };
        Ok(Some(Expr::AsArray { expr: Box::new(x.clone()), oid }))
    })?;
    Ok(e)
}

/// Check the names in an expression and in the subqueries in it.
fn check(cx: &mut Cx, scope: &Scope, e: &Expr, ask: Ask) -> Res<Expr> {
    let e = if needs_session(e) { with_types(cx, scope, e)? } else { e.clone() };
    let e = scope.resolve(&e, false)?;
    if ask.strict && e.any(|x| matches!(x, Expr::Col { .. })) {
        fail!("42703", "a column does not exist");
    }
    let mut subs = Vec::new();
    e.walk(&mut |x| {
        if let Expr::Subquery(q) | Expr::Exists { query: q, .. } | Expr::InSubquery { query: q, .. } = x {
            subs.push(q);
        }
    });
    if !subs.is_empty() {
        let inner = Outer {
            names: Arc::new(all_names(scope)),
            row: vec![Value::Null; scope.names.len() + scope.outer.row.len()],
        };
        for q in subs {
            select(cx, q, &inner, ask)?;
        }
    }
    Ok(e)
}

/// The names that a subquery can use: first those of this query.
pub fn all_names(scope: &Scope) -> Names {
    let mut names = Names { shared: Vec::new(), ..scope.names.clone() };
    names.append(&scope.outer.names);
    names
}

/// Calculate an expression that may use the session.
pub fn eval_live(cx: &mut Cx, scope: &Scope, e: &Expr, row: &[Value]) -> Res<Value> {
    match leaf(e, row) {
        Some(v) => Ok(v.clone()),
        None => eval(e, row, &mut Live::new(cx, scope)),
    }
}

fn holds_live(cx: &mut Cx, scope: &Scope, e: &Expr, row: &[Value]) -> Res<bool> {
    Ok(eval_live(cx, scope, e, row)?.as_bool().unwrap_or(false))
}

/// Was a name not found? Then the query refers to an enclosing one, or it is wrong.
fn is_unknown_name(e: &PgError) -> bool {
    e.code == "42703" || e.code == "42P01" && e.message.starts_with("missing FROM-clause entry")
}

/// Does a subquery stand on its own, without the row of the enclosing query?
fn is_independent(cx: &mut Cx, scope: &Scope, q: &Arc<SelectStmt>) -> Res<bool> {
    if let Some(known) = cx.s.memo.alone.get(&address(q)) {
        return Ok(*known);
    }
    let alone = match select(cx, q, &Outer::default(), Ask::STRICT) {
        Ok(_) => true,
        Err(e) if is_unknown_name(&e) => {
            // With the names of the enclosing query it has to be right.
            let names = Arc::new(all_names(scope));
            let row = vec![Value::Null; names.len()];
            select(cx, q, &Outer { names, row }, Ask::DRY)?;
            false
        }
        Err(e) => return Err(e),
    };
    cx.s.memo.alone.insert(address(q), alone);
    Ok(alone)
}

/// The value of a subquery that stands on its own. `of` makes it from the rows.
fn once(cx: &mut Cx, q: &Arc<SelectStmt>, most: usize, of: impl Fn(Vec<Row>) -> Res<Value>) -> Res<Expr> {
    if let Some(v) = cx.s.memo.values.get(&address(q)) {
        return Ok(Expr::Lit(v.clone()));
    }
    let v = of(select(cx, q, &Outer::default(), Ask { most: Some(most), ..Ask::ALL })?.rows)?;
    cx.s.memo.values.insert(address(q), v.clone());
    Ok(Expr::Lit(v))
}

/// Replace subqueries that do not depend on the row by their results, and turn others into sets if possible.
fn fold(cx: &mut Cx, scope: &Scope, e: Expr, filter: bool) -> Res<Expr> {
    if !needs_session(&e) {
        return Ok(e);
    }
    Ok(match e {
        Expr::Subquery(q) => {
            if !is_independent(cx, scope, &q)? {
                return Ok(Expr::Subquery(q));
            }
            once(cx, &q, 2, |rows| {
                if rows.len() > 1 {
                    fail!("21000", "more than one row returned by a subquery used as an expression");
                }
                Ok(rows.into_iter().next().and_then(|r| r.into_iter().next()).unwrap_or_default())
            })?
        }
        Expr::Exists { query, negated } => {
            if is_independent(cx, scope, &query)? {
                return once(cx, &query, 1, |rows| Ok(Value::Bool(rows.is_empty() == negated)));
            }
            decorrelate(cx, scope, &query, None, negated)?.unwrap_or(Expr::Exists { query, negated })
        }
        Expr::InSubquery { expr, query, negated } => {
            let expr = fold(cx, scope, *expr, false)?;
            if is_independent(cx, scope, &query)? {
                let exprs = if let Expr::Row(items) = &expr { items.clone() } else { vec![expr.clone()] };
                let (set, has_null) = match cx.s.memo.sets.get(&address(&query)).cloned() {
                    Some(s) => s,
                    None => {
                        let r = select(cx, &query, &Outer::default(), Ask::ALL)?;
                        if r.cols.len() != exprs.len() {
                            fail!(
                                "42601",
                                "subquery has too {} columns",
                                if r.cols.len() > exprs.len() { "many" } else { "few" }
                            );
                        }
                        let (mut set, mut has_null) = (KeySet::default(), false);
                        if exprs.len() > 1 && r.rows.iter().flatten().any(Value::is_null) {
                            // `(1, NULL)` can differ from a row or not, which a set does not know.
                            cx.s.memo.rows.insert(address(&query), Arc::new(r.rows));
                            return Ok(Expr::InSubquery { expr: Box::new(expr), query, negated });
                        }
                        for row in r.rows {
                            if row[0].is_null() { has_null = true } else { set.add(row) }
                        }
                        let s = (Arc::new(set), has_null);
                        cx.s.memo.sets.insert(address(&query), s.clone());
                        s
                    }
                };
                let s = crate::ast::InSet { exprs, set, has_null, negated, exact: false };
                return Ok(Expr::InSet(Box::new(s)));
            }
            if filter
                && !negated
                && let Some(d) = decorrelate(cx, scope, &query, Some(&expr), false)?
            {
                return Ok(d);
            }
            Expr::InSubquery { expr: Box::new(expr), query, negated }
        }
        Expr::Call(c) if c.func == Func::ArraySubquery => {
            let [Expr::Subquery(q)] = c.args.as_slice() else { return Ok(Expr::Call(c)) };
            if !is_independent(cx, scope, q)? {
                return Ok(Expr::Call(c));
            }
            once(cx, q, usize::MAX, |rows| {
                let all: Row = rows.into_iter().map(|r| r.into_iter().next().unwrap_or_default()).collect();
                crate::scalar::call(Func::ArrayLit, "array", &all)
            })?
        }
        Expr::Bin { op, left, right } => {
            let deeper = filter && matches!(op, BinOp::And | BinOp::Or);
            let (l, r) = (fold(cx, scope, *left, deeper)?, fold(cx, scope, *right, deeper)?);
            Expr::bin(op, l, r)
        }
        mut e => {
            e.each_child_mut(&mut |x| {
                let old = std::mem::replace(x, Expr::Star);
                *x = fold(cx, scope, old, false)?;
                Ok(())
            })?;
            let fixed = |a: &Expr| match a {
                Expr::Lit(_) => true,
                Expr::AsArray { expr, .. } | Expr::Cast { expr, .. } => matches!(**expr, Expr::Lit(_)),
                _ => false,
            };
            if let Expr::Call(c) = &e
                && c.func.is_stable()
                && !(c.func == Func::CurrentSetting && cx.s.memo.sets_settings)
                && c.args.iter().all(fixed)
            {
                // The same for every row, such as `'t'::regclass`. Its type is not that of its value.
                let oid = expr_type(&e, &Names::default());
                let v = eval_live(cx, scope, &e, &[])?;
                return Ok(Expr::AsArray { expr: Box::new(Expr::Lit(v)), oid });
            }
            e
        }
    })
}

/// How a subquery depends on the row of the enclosing query.
struct Link {
    /// Values of the enclosing query, and those of the subquery that have to be equal to them.
    ours: Vec<Expr>,
    theirs: Vec<Expr>,
    /// Conditions about the rows of the subquery alone, and about the row of the enclosing query alone.
    keep: Vec<Expr>,
    gates: Vec<Expr>,
    /// The names in the subquery.
    inner: Names,
}

impl Link {
    /// Is an expression only about the subquery?
    fn is_inner(&self, e: &Expr, outer: &Names) -> bool {
        !needs_session(e) && side_of(e, &self.inner, outer).is_some_and(|s| s.within(Side::INNER))
    }

    fn filter(&self) -> Option<Expr> {
        self.keep.iter().cloned().reduce(|a, b| Expr::bin(BinOp::And, a, b))
    }
}

/// Take the conditions of a subquery apart. `None` if more than equalities links it to the enclosing query, whose names
/// are `outer`.
fn link(cx: &mut Cx, q: &SelectStmt, outer: &Names) -> Res<Option<Link>> {
    let Some(filter) = &q.filter else { return Ok(None) };
    let grouped = !q.group_by.is_empty() || q.having.is_some() || !q.distinct_on.is_empty();
    let simple =
        |j: &crate::ast::Join| matches!(j.kind, JoinKind::Inner | JoinKind::Cross) && j.using.is_empty() && !j.natural;
    if !q.ctes.is_empty() || grouped || q.offset.is_some() || q.next.is_some() || q.locking.is_some() || q.ties {
        return Ok(None);
    }
    let windows = |i: &SelectItem| matches!(i, SelectItem::Expr { expr, .. } if expr.has_window() || spreads(expr));
    if !q.joins.iter().all(|j| simple(j) && !matches!(j.right, TableRef::Lateral { .. })) || q.items.iter().any(windows)
    {
        return Ok(None);
    }
    // Something in FROM that depends on the row itself is not found here.
    let Ok((_, inner, false)) = From::open(cx, q, &NameSet::default(), true, &Outer::default(), Ask::DRY) else {
        return Ok(None);
    };
    let none = Vec::new;
    let mut l = Link { ours: none(), theirs: none(), keep: none(), gates: none(), inner };
    if !q.joins.iter().filter_map(|j| j.on.as_ref()).all(|e| l.is_inner(e, outer)) {
        return Ok(None);
    }
    let mut all = Vec::new();
    split_and(filter.clone(), &mut all);
    for c in all {
        if needs_session(&c) {
            return Ok(None);
        }
        let side = |e: &Expr| side_of(e, &l.inner, outer);
        match side(&c) {
            None => return Ok(None),
            Some(s) if s.within(Side::INNER) => {
                l.keep.push(c);
                continue;
            }
            Some(Side::OUTER) => {
                l.gates.push(c);
                continue;
            }
            Some(_) => {}
        }
        let Expr::Bin { op: BinOp::Eq, left, right } = c else { return Ok(None) };
        let (ours, theirs) = match (side(&left), side(&right)) {
            (Some(Side::INNER), Some(Side::OUTER)) => (*right, *left),
            (Some(Side::OUTER), Some(Side::INNER)) => (*left, *right),
            _ => return Ok(None),
        };
        l.ours.push(ours);
        l.theirs.push(theirs);
    }
    Ok(Some(l).filter(|l| !l.ours.is_empty()))
}

fn item(expr: Expr) -> SelectItem {
    SelectItem::Expr { expr, alias: None }
}

/// `EXISTS (SELECT .. FROM t WHERE t.a = outer.b AND ..)` asks if b is among the a of the other conditions. Collect those
/// once instead of running the subquery for every row. `lhs IN (SELECT x ..)` adds the pair (lhs, x). `None` if the
/// subquery has any other shape.
fn decorrelate(
    cx: &mut Cx,
    scope: &Scope,
    q: &Arc<SelectStmt>,
    lhs: Option<&Expr>,
    negated: bool,
) -> Res<Option<Expr>> {
    if q.limit.is_some() || q.items.iter().any(|i| matches!(i, SelectItem::Expr { expr, .. } if expr.has_aggregate())) {
        return Ok(None);
    }
    let Some(mut l) = link(cx, q, &scope.names)? else { return Ok(None) };
    // `NOT (gate AND ..)` would have to deal with NULL.
    if negated && !l.gates.is_empty() {
        return Ok(None);
    }
    if let Some(lhs) = lhs {
        let lhs = if let Expr::Row(items) = lhs { items.as_slice() } else { std::slice::from_ref(lhs) };
        if lhs.len() != q.items.len() {
            return Ok(None);
        }
        for (ours, i) in lhs.iter().zip(&q.items) {
            let SelectItem::Expr { expr, .. } = i else { return Ok(None) };
            if !l.is_inner(expr, &scope.names) {
                return Ok(None);
            }
            l.ours.push(ours.clone());
            l.theirs.push(expr.clone());
        }
    }
    let known = cx.s.memo.sets.get(&address(q)).map(|s| Arc::clone(&s.0));
    let set = match known {
        Some(s) => s,
        None => {
            let sub = SelectStmt {
                distinct: true,
                items: l.theirs.iter().cloned().map(item).collect(),
                from: q.from.clone(),
                joins: q.joins.clone(),
                filter: l.filter(),
                ..SelectStmt::default()
            };
            let mut set = KeySet::default();
            for row in select(cx, &sub, &Outer::default(), Ask::ALL)?.rows {
                if !row.iter().any(Value::is_null) {
                    set.add(row);
                }
            }
            let set = Arc::new(set);
            cx.s.memo.sets.insert(address(q), (Arc::clone(&set), false));
            set
        }
    };
    let s = crate::ast::InSet { exprs: l.ours, set, has_null: false, negated, exact: true };
    Ok(Some(l.gates.into_iter().fold(Expr::InSet(Box::new(s)), |e, g| Expr::bin(BinOp::And, g, e))))
}

/// A subquery that runs for every row.
#[derive(Debug)]
enum Dependent {
    /// It has taken so long already, and with this it pays off to read everything once. In ns.
    Runs {
        spent: u64,
        enough: u64,
    },
    /// That is not possible.
    Stays,
    Table(Arc<ByKey>),
}

/// Everything that a subquery can return, by the values that it compares with those of the enclosing query.
#[derive(Debug)]
struct ByKey {
    ours: Vec<Expr>,
    gates: Vec<Expr>,
    keys: KeySet,
    /// The rows of each key.
    rows: Vec<Vec<Row>>,
    /// The result without any row: aggregates have one all the same.
    empty: Vec<Row>,
}

impl ByKey {
    /// `None` if the subquery has another shape. `names` are those of the enclosing query.
    fn build(cx: &mut Cx, q: &SelectStmt, names: &Names) -> Res<Option<ByKey>> {
        let Some(l) = link(cx, q, names)? else { return Ok(None) };
        let exprs =
            q.items.iter().filter_map(|i| if let SelectItem::Expr { expr, .. } = i { Some(expr) } else { None });
        let order = q.order_by.iter().map(|o| &o.expr);
        // A number in ORDER BY means a column of the result.
        let fine = |e: &Expr| l.is_inner(e, names);
        if q.distinct || !exprs.clone().all(fine) || !order.clone().all(|e| fine(e) && !matches!(e, Expr::Lit(_))) {
            return Ok(None);
        }
        let most = match &q.limit {
            None => usize::MAX,
            Some(Expr::Lit(Value::Int(n))) => usize::try_from(*n).unwrap_or(0),
            Some(_) => return Ok(None),
        };
        let agg = exprs.chain(order).any(Expr::has_aggregate);
        if agg && q.limit.is_some() {
            return Ok(None);
        }
        let all = SelectStmt {
            items: l.theirs.iter().cloned().map(item).chain(q.items.iter().cloned()).collect(),
            from: q.from.clone(),
            joins: q.joins.clone(),
            filter: l.filter(),
            order_by: q.order_by.clone(),
            group_by: if agg { l.theirs.clone() } else { Vec::new() },
            ..SelectStmt::default()
        };
        let (mut keys, mut rows) = (KeySet::default(), Vec::<Vec<Row>>::new());
        for mut key in select(cx, &all, &Outer::default(), Ask::ALL)?.rows {
            let row = key.split_off(l.theirs.len());
            if key.iter().any(Value::is_null) {
                continue;
            }
            let at = keys.place(key);
            if at == rows.len() {
                rows.push(Vec::new());
            }
            if rows[at].len() < most {
                rows[at].push(row);
            }
        }
        let mut empty = Vec::new();
        if agg {
            let never = Some(Expr::Lit(Value::Bool(false)));
            let none = SelectStmt { items: q.items.clone(), filter: never, group_by: Vec::new(), ..all };
            empty = select(cx, &none, &Outer::default(), Ask::ALL)?.rows;
        }
        let blank = Outer::default();
        let scope = Scope { names: names.clone(), lenient: false, outer: &blank, params: cx.params };
        let bind = |all: &[Expr]| all.iter().map(|e| scope.bind(e)).collect::<Res<Vec<_>>>();
        Ok(Some(ByKey { ours: bind(&l.ours)?, gates: bind(&l.gates)?, keys, rows, empty }))
    }

    /// What the subquery returns for a row of the enclosing query.
    fn rows(&self, row: &[Value], most: Option<usize>) -> Res<Vec<Row>> {
        for g in &self.gates {
            if !crate::eval::holds(g, row)? {
                return Ok(self.empty.clone());
            }
        }
        let key = self.ours.iter().map(|e| value(e, row)).collect::<Res<Row>>()?;
        let at = if key.iter().any(Value::is_null) { None } else { self.keys.find(&key) };
        let rows = at.map_or(&self.empty, |at| &self.rows[at]);
        Ok(rows.iter().take(most.unwrap_or(usize::MAX)).cloned().collect())
    }
}

/// Run a subquery for a row of the enclosing query, whose names are in `outer`. Once that has taken as long as reading
/// everything it could ever return, that is done instead, and every further row only looks its part up.
pub fn for_row(cx: &mut Cx, q: &SelectStmt, outer: &Outer, most: Option<usize>) -> Res<Vec<Row>> {
    let id = std::ptr::from_ref(q).addr();
    if let Some(Dependent::Table(t)) = cx.s.memo.dependent.get(&id) {
        return Arc::clone(t).rows(&outer.row, most);
    }
    if cx.s.memo.alone.get(&id) == Some(&true) {
        // The same for every row.
        if let Some(rows) = cx.s.memo.rows.get(&id) {
            return Ok(rows.iter().take(most.unwrap_or(usize::MAX)).cloned().collect());
        }
        let rows = select(cx, q, &Outer::default(), Ask::ALL)?.rows;
        cx.s.memo.rows.insert(id, Arc::new(rows.clone()));
        return Ok(rows);
    }
    let begin = Instant::now();
    let rows = select(cx, q, outer, Ask { most, ..Ask::ALL })?.rows;
    let ns = begin.elapsed().as_nanos() as u64;
    if !cx.s.memo.dependent.contains_key(&id) {
        let of = |r: &TableRef| match r {
            TableRef::Name { name, .. } => cx.s.db.table(name).map_or(0, |t| t.estimate()),
            TableRef::Values { rows } => rows.len(),
            _ => 0,
        };
        let size: usize = q.from.iter().chain(q.joins.iter().map(|j| &j.right)).map(of).sum();
        cx.s.memo.dependent.insert(id, Dependent::Runs { spent: 0, enough: size as u64 * 200 + 300_000 });
    }
    let due = match cx.s.memo.dependent.get_mut(&id) {
        Some(Dependent::Runs { spent, enough }) => {
            *spent += ns;
            spent >= enough
        }
        _ => false,
    };
    if due {
        let new = match ByKey::build(cx, q, &outer.names) {
            Ok(Some(t)) => Dependent::Table(Arc::new(t)),
            // Somebody wants the statement to end.
            Err(e) if e.code.starts_with("57") || e.code.starts_with("53") => return Err(e),
            // An error in a row that nobody asks for does not matter.
            Ok(None) | Err(_) => Dependent::Stays,
        };
        cx.s.memo.dependent.insert(id, new);
    }
    Ok(rows)
}

/// To which queries the columns of an expression belong.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Side(u8);

impl Side {
    pub const INNER: Side = Side(1);
    pub const OUTER: Side = Side(2);

    fn within(self, other: Side) -> bool {
        self.0 & !other.0 == 0
    }
}

/// `None` if there is a name that neither of them has.
fn side_of(e: &Expr, inner: &Names, outer: &Names) -> Option<Side> {
    let mut s = Some(0);
    e.walk(&mut |x| {
        if let Expr::Col { table, name } = x {
            let bit = if inner.find(table.as_deref(), name).is_some() {
                1
            } else if outer.find(table.as_deref(), name).is_some() {
                2
            } else if table.is_none() && name.to_ascii_lowercase().starts_with("current_") {
                0
            } else {
                s = None;
                return;
            };
            s = s.map(|s| s | bit);
        }
    });
    s.map(Side)
}

// ---- one query

/// All column names in a query and in the subqueries in it, in lower case.
pub fn used_names(q: &SelectStmt, out: &mut NameSet) {
    crate::expand::visit(q, &mut |p| {
        if let crate::expand::Part::Expr(Expr::Col { name, .. }) = p {
            out.insert(name);
        }
    });
    fn shared(r: &TableRef, joins: &[crate::ast::Join], out: &mut NameSet) {
        joins.iter().flat_map(|j| &j.using).for_each(|u| out.insert(u));
        for r in std::iter::once(r).chain(joins.iter().map(|j| &j.right)) {
            if let TableRef::Joined(j) = r {
                shared(&j.0, &j.1, out);
            }
        }
    }
    q.from.iter().for_each(|r| shared(r, &q.joins, out));
}

/// Names of columns, whatever case they are in. Mostly there are few, for which a list is faster than a table.
#[derive(Debug, Default)]
pub struct NameSet {
    few: Vec<String>,
    many: Set<String>,
}

/// So many names are in the list at most.
const FEW: usize = 16;

impl NameSet {
    pub fn insert(&mut self, name: &str) {
        if self.contains(name) {
        } else if self.few.len() < FEW {
            self.few.push(name.to_ascii_lowercase());
        } else {
            self.many.insert(name.to_ascii_lowercase());
        }
    }

    pub fn contains(&self, name: &str) -> bool {
        self.few.iter().any(|n| n.eq_ignore_ascii_case(name))
            || !self.many.is_empty() && self.many.contains(&name.to_ascii_lowercase())
    }
}

/// Is a table used like a value, such as in `row_to_json(t)`?
fn names_table(q: &SelectStmt, used: &NameSet) -> bool {
    fn has(r: &TableRef, used: &NameSet) -> bool {
        match r {
            TableRef::Joined(j) => has(&j.0, used) || j.1.iter().any(|j| has(&j.right, used)),
            r => used.contains(r.alias()),
        }
    }
    q.from.iter().chain(q.joins.iter().map(|j| &j.right)).any(|r| has(r, used)) || q.joins.iter().any(|j| j.natural)
}

/// The column of the result that an entry of ORDER BY or GROUP BY names, by its number or name.
fn output_position(e: &Expr, items: &[Item]) -> Res<Option<usize>> {
    match e {
        Expr::Lit(Value::Int(p)) => match usize::try_from(*p).ok().filter(|p| (1..=items.len()).contains(p)) {
            Some(p) => Ok(Some(p - 1)),
            None => fail!("42P10", "position {p} is not in the select list"),
        },
        Expr::Col { table: None, name } => Ok(items.iter().position(|i| i.name.eq_ignore_ascii_case(name))),
        _ => Ok(None),
    }
}

/// The first row for each combination of the values from `from` to `to`.
fn distinct_rows(rows: Vec<Row>, from: usize, to: usize) -> Vec<Row> {
    let mut seen: Set<Box<[u8]>> = Set::default();
    let mut key = Vec::new();
    let mut out = rows;
    out.retain(|r| {
        key.clear();
        r[from..to].iter().for_each(|v| push_key(&mut key, v));
        seen.insert(key.as_slice().into())
    });
    out
}

/// UNION and the like, on rows with the same number of columns.
fn combine(mut left: Vec<Row>, right: Vec<Row>, op: SetOp) -> Vec<Row> {
    let n = left.first().or(right.first()).map_or(0, Vec::len);
    match op {
        SetOp::UnionAll => left.extend(right),
        SetOp::Union => {
            left.extend(right);
            left = distinct_rows(left, 0, n);
        }
        SetOp::Intersect | SetOp::Except => {
            let key = |r: &Row| crate::keyset::key_of(r);
            let other: Set<Vec<u8>> = right.iter().map(key).collect();
            left.retain(|r| other.contains(&key(r)) == (op == SetOp::Intersect));
            left = distinct_rows(left, 0, n);
        }
        SetOp::IntersectAll | SetOp::ExceptAll => {
            // Each row on the right counts for one on the left.
            let mut other: Map<Vec<u8>, usize> = Map::default();
            right.iter().for_each(|r| *other.entry(crate::keyset::key_of(r)).or_insert(0) += 1);
            left.retain(|r| {
                let hit = other.get_mut(&crate::keyset::key_of(r)).filter(|n| **n > 0).map(|n| *n -= 1).is_some();
                hit == (op == SetOp::IntersectAll)
            });
        }
    }
    left
}

/// The type of a column of several queries, as PostgreSQL chooses it, as far as it follows from two types.
pub fn common_type(a: u32, b: u32) -> u32 {
    let rank = |t| [21, 23, 20, 1700, 700, 701].iter().position(|x| *x == t);
    let time = |t| [1082, 1114, 1184].iter().position(|x| *x == t);
    let text = |t| [1042, 1043, 19, 25].iter().position(|x| *x == t);
    match (a, b) {
        (a, b) if a == b || b == 0 => a,
        (0, b) => b,
        (a, b) => {
            let later = |f: &dyn Fn(u32) -> Option<usize>| match (f(a), f(b)) {
                (Some(x), Some(y)) => Some(if y > x { b } else { a }),
                _ => None,
            };
            later(&rank).or(later(&time)).or(later(&text).map(|_| 25)).unwrap_or(a)
        }
    }
}

/// The number that LIMIT or OFFSET gives; `None` without one.
pub fn count_arg(cx: &mut Cx, scope: &Scope, e: Option<&Expr>, what: &str) -> Res<Option<usize>> {
    let Some(e) = e else { return Ok(None) };
    let e = prepare(cx, scope, e, false)?;
    let v = eval_live(cx, scope, &e, &[])?;
    if v.is_null() {
        return Ok(None);
    }
    let n = match &v {
        Value::Num(_) | Value::Float(_) => v.as_dec().and_then(|d| d.round(0).to_i64()),
        _ => v.as_i64(),
    };
    match n {
        None => fail!("42804", "argument of {what} must be a number"),
        Some(n) if n < 0 => fail!("2201W", "{what} must not be negative"),
        Some(n) => Ok(Some(n as usize)),
    }
}

/// Does an expression call a function that returns rows?
pub fn spreads(e: &Expr) -> bool {
    e.any(|x| matches!(x, Expr::Call(c) if c.func.returns_rows()))
}

/// Everything that is calculated from the rows of FROM.
struct Parts {
    items: Vec<Item>,
    /// Conditions of WHERE that all have to be met.
    filter: Vec<Expr>,
    having: Option<Expr>,
    order: Vec<OrderKey>,
    distinct_on: Vec<Expr>,
    agg: AggPlan,
    is_agg: bool,
    /// Window functions, and functions that return rows, among the columns of the result or in ORDER BY.
    windows: bool,
    spreads: bool,
}

/// Slots from here on stand for something that gets its place later.
const LATER: usize = 1 << 40;

impl Parts {
    /// All expressions that see a row with its columns, before anything is grouped.
    fn each(&self, f: &mut dyn FnMut(&Expr)) {
        self.items.iter().for_each(|i| f(&i.expr));
        self.order.iter().for_each(|o| f(&o.expr));
        self.distinct_on.iter().chain(&self.agg.group).chain(&self.having).for_each(&mut *f);
        self.agg.specs.iter().for_each(|s| s.each(&mut |e| f(e)));
    }

    /// Those that are left once the rows are grouped.
    fn each_mut(&mut self, f: &mut dyn FnMut(&mut Expr) -> Res<()>) -> Res<()> {
        self.items.iter_mut().try_for_each(|i| f(&mut i.expr))?;
        self.order.iter_mut().try_for_each(|o| f(&mut o.expr))?;
        self.distinct_on.iter_mut().chain(&mut self.having).try_for_each(f)
    }

    /// Replace calls for which `is` is true by slots from [`LATER`] on, and return the calls.
    fn take_calls(&mut self, is: impl Fn(&Call) -> bool) -> Res<Vec<Call>> {
        let mut calls: Vec<Expr> = Vec::new();
        self.each_mut(&mut |e| {
            e.replace(&mut |x| {
                if !matches!(x, Expr::Call(c) if is(c)) {
                    return Ok(None);
                }
                let at = calls.iter().position(|c| same_expr(c, x)).unwrap_or_else(|| {
                    calls.push(x.clone());
                    calls.len() - 1
                });
                Ok(Some(Expr::Slot(LATER + at)))
            })
        })?;
        Ok(calls.into_iter().filter_map(|c| if let Expr::Call(c) = c { Some(*c) } else { None }).collect())
    }

    /// Now the place is known: the slots from `base` on.
    fn settle(&mut self, base: usize) -> Res<()> {
        self.each_mut(&mut |e| {
            e.replace(&mut |x| {
                Ok(match x {
                    Expr::Slot(i) if *i >= LATER => Some(Expr::Slot(base + i - LATER)),
                    _ => None,
                })
            })
        })
    }
}

/// The columns that `*` stands for. Those of USING come first, and once.
fn star(scope: &Scope) -> Vec<Item> {
    let names = &scope.names;
    let shared = names.shared.iter();
    let mut out: Vec<Item> =
        shared.map(|s| Item { expr: s.expr.clone(), name: s.name.clone(), oid: expr_type(&s.expr, names) }).collect();
    let hidden = |i: &usize| names.cols[*i].name == CTID || names.shared.iter().any(|s| s.slots.contains(i));
    out.extend((0..names.len()).filter(|i| !hidden(i)).map(|i| column(scope, i)));
    out
}

/// The columns behind `*`, or behind `t.*`, as SQL.
pub fn star_names(names: &Names, table: Option<&str>) -> Vec<String> {
    use crate::scalar::quote_name;
    let full = |i: usize| {
        let c = &names.cols[i];
        if c.table.is_empty() {
            quote_name(&c.name)
        } else {
            format!("{}.{}", quote_name(&c.table), quote_name(&c.name))
        }
    };
    let own = |i: &usize| names.cols[*i].name != CTID;
    if let Some(t) = table {
        return (0..names.len()).filter(|i| own(i) && names.cols[*i].table == t).map(full).collect();
    }
    let hidden = |i: &usize| names.shared.iter().any(|s| s.slots.contains(i));
    let shared = names.shared.iter().map(|s| quote_name(&s.name));
    shared.chain((0..names.len()).filter(|i| own(i) && !hidden(i)).map(full)).collect()
}

fn column(scope: &Scope, i: usize) -> Item {
    let c = &scope.names.cols[i];
    Item { expr: scope.slot(i), name: c.name.clone(), oid: c.oid }
}

/// The windows that the calls in an expression name, in place of their names.
fn with_windows(e: &Expr, all: &[(String, Window)]) -> Res<Expr> {
    fn full(w: &Window, all: &[(String, Window)], depth: usize) -> Res<Window> {
        let Some(name) = &w.base else { return Ok(w.clone()) };
        let Some((_, base)) = all.iter().find(|x| x.0 == *name).filter(|_| depth < 100) else {
            fail!("42704", "window \"{name}\" does not exist");
        };
        let base = full(base, all, depth + 1)?;
        if !w.partition.is_empty() {
            fail!("42P20", "cannot override PARTITION BY clause of window \"{name}\"");
        }
        if !w.order.is_empty() && !base.order.is_empty() {
            fail!("42P20", "cannot override ORDER BY clause of window \"{name}\"");
        }
        Ok(Window {
            base: None,
            partition: base.partition,
            order: if w.order.is_empty() { base.order } else { w.order.clone() },
            frame: w.frame.clone().or(base.frame),
        })
    }
    let mut e = e.clone();
    e.replace_up(&mut |x| {
        let Expr::Call(c) = x else { return Ok(None) };
        let Some(w) = c.more.as_ref().and_then(|m| m.over.as_ref()).filter(|w| w.base.is_some()) else {
            return Ok(None);
        };
        let w = full(w, all, 0)?;
        let mut c = c.clone();
        if let Some(m) = &mut c.more {
            m.over = Some(w);
        }
        Ok(Some(Expr::Call(c)))
    })?;
    Ok(e)
}

/// What a clause may not contain.
fn forbid(e: &Expr, clause: &str, aggregates: bool) -> Res<()> {
    if aggregates && e.has_aggregate() {
        fail!("42803", "aggregate functions are not allowed in {clause}");
    }
    if e.has_window() {
        fail!("42P20", "window functions are not allowed in {clause}");
    }
    if spreads(e) {
        fail!("0A000", "set-returning functions are not allowed in {clause}");
    }
    Ok(())
}

/// Resolve everything in the query.
fn parts_of(cx: &mut Cx, q: &SelectStmt, scope: &Scope, ask: Ask) -> Res<Parts> {
    let names = &scope.names;
    let go =
        |cx: &mut Cx, e: &Expr, filter| if ask.dry { check(cx, scope, e, ask) } else { prepare(cx, scope, e, filter) };
    let sets = |e: &Expr| e.any(|x| matches!(x, Expr::Call(c) if c.func == Func::SetConfig));
    if q.items.iter().any(|i| matches!(i, SelectItem::Expr { expr, .. } if sets(expr))) {
        cx.s.memo.sets_settings = true;
    }
    let mut items: Vec<Item> = Vec::new();
    for it in &q.items {
        match it {
            SelectItem::Star => {
                if q.from.is_none() {
                    fail!("42601", "SELECT * with no tables specified is not valid");
                }
                items.extend(star(scope));
            }
            SelectItem::TableStar(t) => {
                let before = items.len();
                let of_table = |i: &usize| names.cols[*i].table.eq_ignore_ascii_case(t) && names.cols[*i].name != CTID;
                items.extend((0..names.len()).filter(of_table).map(|i| column(scope, i)));
                if items.len() == before {
                    items.extend(cx.params.fields(t).into_iter().map(|(name, oid, v)| Item {
                        expr: Expr::AsArray { expr: Box::new(Expr::Lit(v)), oid },
                        name,
                        oid,
                    }));
                }
                if items.len() == before {
                    fail!("42P01", "missing FROM-clause entry for table \"{t}\"");
                }
            }
            SelectItem::Expr { expr, alias } => {
                let mut oid = 0;
                let full;
                let expr = if q.windows.is_empty() || !expr.has_window() {
                    expr
                } else {
                    full = with_windows(expr, &q.windows)?;
                    &full
                };
                let e = go(cx, expr, false)?;
                // A constant that was calculated has lost its type: the expression it came from has it.
                if matches!(e, Expr::Lit(_)) && !matches!(expr, Expr::Lit(_)) {
                    oid = match expr {
                        Expr::Subquery(q) => cx.s.memo.types.get(&address(q)).copied().unwrap_or(0),
                        expr => expr_type(&scope.resolve(&with_types(cx, scope, expr)?, false)?, names),
                    };
                }
                if oid == 0 {
                    oid = expr_type(&e, names);
                }
                let name = alias.as_deref().unwrap_or_else(|| label(expr)).to_owned();
                items.push(Item { expr: e, name, oid });
            }
        }
    }
    let mut filter = Vec::new();
    if let Some(e) = &q.filter {
        forbid(e, "WHERE", true)?;
        let mut e = go(cx, e, true)?;
        condition(&mut e, names, "WHERE")?;
        split_and(e, &mut filter);
    }
    if let Some(e) = &q.having {
        forbid(e, "HAVING", false)?;
    }
    let mut having = q.having.as_ref().map(|e| go(cx, e, false)).transpose()?;
    if let Some(e) = &mut having {
        condition(e, names, "HAVING")?;
    }
    let by_output = |cx: &mut Cx, e: &Expr| -> Res<(Option<usize>, Expr)> {
        let out = output_position(e, &items)?;
        Ok((out, if let Some(k) = out { items[k].expr.clone() } else { go(cx, e, false)? }))
    };
    let mut order = Vec::new();
    for o in &q.order_by {
        let full;
        let e = if q.windows.is_empty() || !o.expr.has_window() {
            &o.expr
        } else {
            full = with_windows(&o.expr, &q.windows)?;
            &full
        };
        let (out, expr) = by_output(cx, e)?;
        let (expr, labels) = in_order(expr, names, &cx.params.enums);
        order.push(OrderKey { expr, out, labels, desc: o.desc, nulls_first: o.nulls_first.unwrap_or(o.desc) });
    }
    let distinct_on = q.distinct_on.iter().map(|e| Ok(by_output(cx, e)?.1)).collect::<Res<Vec<_>>>()?;
    let shown = |o: &OrderKey| o.out.is_some() || items.iter().any(|i| same_expr(&i.expr, &o.expr));
    if q.distinct && distinct_on.is_empty() && !order.iter().all(shown) {
        fail!("42P10", "for SELECT DISTINCT, ORDER BY expressions must appear in select list");
    }
    let mut group = Vec::new();
    for e in &q.group_by {
        group.push(match e {
            Expr::Lit(Value::Int(_)) => by_output(cx, e)?.1,
            // A column of the tables comes before one of the result with the same name.
            Expr::Col { table: None, name } if names.find(None, name).is_none() => by_output(cx, e)?.1,
            _ => go(cx, e, false)?,
        });
    }
    group.iter().try_for_each(|e| forbid(e, "GROUP BY", true))?;
    let all = || items.iter().map(|i| &i.expr).chain(order.iter().map(|o| &o.expr));
    let is_agg = !group.is_empty() || !q.sets.is_empty() || having.is_some() || all().any(Expr::has_aggregate);
    let (windows, spread) = (all().any(Expr::has_window), all().any(spreads));
    let agg = AggPlan { group, ..AggPlan::default() };
    let mut p = Parts { items, filter, having, order, distinct_on, agg, is_agg, windows, spreads: spread };
    if q.sets.is_empty() {
        // Every row is grouped by everything.
        let group = p.agg.group.clone();
        let known = |a: &Expr| group.iter().any(|g| same_expr(g, a));
        let whole = |x: &Expr| matches!(x, Expr::Call(c) if c.func == Func::Grouping && c.args.iter().all(known));
        p.each_mut(&mut |e| e.replace(&mut |x| Ok(whole(x).then(|| Expr::int(0)))))?;
    }
    Ok(p)
}

/// Outside of aggregates, a query with groups can only use what it is grouped by.
fn check_grouped(p: &Parts, names: &Names, keys: &[(std::ops::Range<usize>, Vec<usize>)]) -> Res<()> {
    fn bad(e: &Expr, group: &[Expr], free: &dyn Fn(usize) -> bool) -> Option<usize> {
        if group.iter().any(|g| same_expr(g, e)) {
            return None;
        }
        match e {
            Expr::Slot(i) if !free(*i) => Some(*i),
            Expr::Call(c) if c.is_aggregate() || c.func == Func::Grouping => None,
            _ => {
                let mut hit = None;
                e.each_child(&mut |x| hit = hit.or_else(|| bad(x, group, free)));
                hit
            }
        }
    }
    // All columns of a table depend on its primary key.
    let grouped = |slot: &usize| p.agg.group.iter().any(|g| matches!(g, Expr::Slot(i) if i == slot));
    let whole: Vec<_> = keys.iter().filter(|k| !k.1.is_empty() && k.1.iter().all(grouped)).map(|k| &k.0).collect();
    let free = |i: usize| whole.iter().any(|r| r.contains(&i));
    let items = p.items.iter().map(|i| &i.expr).chain(p.order.iter().map(|o| &o.expr)).chain(&p.having);
    for e in items {
        if let Some(c) = bad(e, &p.agg.group, &free).and_then(|i| names.cols.get(i)) {
            fail!(
                "42803",
                "column \"{}.{}\" must appear in the GROUP BY clause or be used in an aggregate function",
                c.table,
                c.name
            );
        }
    }
    Ok(())
}

/// Are two expressions written the same way?
pub fn same_expr(a: &Expr, b: &Expr) -> bool {
    match (a, b) {
        (Expr::Slot(x), Expr::Slot(y)) => x == y,
        (Expr::Lit(x), Expr::Lit(y)) => x.is_null() && y.is_null() || x.same(y),
        _ => std::mem::discriminant(a) == std::mem::discriminant(b) && format!("{a:?}") == format!("{b:?}"),
    }
}

fn in_scope(cx: &mut Cx, q: &SelectStmt, outer: &Outer, ask: Ask) -> Res<Output> {
    if !q.ctes.is_empty() {
        let most = if ask.dry { None } else { enough(cx, q, outer)? };
        for w in &q.ctes {
            with_query(cx, w, q.recursive, outer, ask, most)?;
        }
    }
    let params = cx.params;

    // FROM: which columns does the statement use, and where are they in a row?
    let mut used = NameSet::default();
    used_names(q, &mut used);
    let all = q.items.iter().any(|i| !matches!(i, SelectItem::Expr { .. })) || names_table(q, &used);
    let (mut from, names, lenient) = From::open(cx, q, &used, all, outer, ask)?;
    let scope = Scope { names, lenient, outer, params };
    let mut p = parts_of(cx, q, &scope, ask)?;
    if p.is_agg {
        // A set without the primary key does not say which row is meant.
        let keys = if q.sets.is_empty() { from.keys() } else { Vec::new() };
        check_grouped(&p, &scope.names, &keys)?;
    }
    if ask.dry {
        for j in &q.joins {
            if let Some(e) = &j.on {
                check(cx, &scope, e, ask)?;
            }
        }
        let mut specs = Vec::new();
        p.each_mut(&mut |e| extract(e, 0, &mut specs, &scope.names))?;
        for c in p.take_calls(Call::is_window)? {
            task_of(&c, &scope)?;
        }
        for e in [&q.limit, &q.offset].into_iter().flatten() {
            check(cx, &scope, e, ask)?;
        }
        if q.next.is_some() {
            p.items.iter_mut().for_each(Item::open_type);
        }
        let mut cols: Vec<OutCol> = p.items.into_iter().map(|i| OutCol { name: i.name, oid: i.oid }).collect();
        if let Some((_, next)) = &q.next {
            for (c, o) in cols.iter_mut().zip(set_cols(cx, next, outer, ask)?) {
                c.oid = common_type(c.oid, o);
            }
        }
        cols.iter_mut().filter(|c| c.oid == 0).for_each(|c| c.oid = 25);
        return Ok(Output { cols, rows: Vec::new() });
    }

    // DISTINCT is a grouping by all columns of the result, which runs in parallel.
    let mut plain = !q.distinct && q.distinct_on.is_empty() && q.next.is_none();
    if q.distinct
        && q.distinct_on.is_empty()
        && q.next.is_none()
        && !p.is_agg
        && !p.windows
        && !p.spreads
        && !p.items.iter().any(|i| needs_session(&i.expr))
        && p.order.iter().all(|o| o.out.is_some() && !o.labels)
    {
        p.agg.group = p.items.iter().map(|i| i.expr.clone()).collect();
        (p.is_agg, plain) = (true, true);
    }

    let skip = count_arg(cx, &scope, q.offset.as_ref(), "OFFSET")?.unwrap_or(0);
    let limit = count_arg(cx, &scope, q.limit.as_ref(), "LIMIT")?.unwrap_or(usize::MAX);
    let limit = if q.next.is_none() { limit.min(ask.most.unwrap_or(usize::MAX)) } else { limit };
    let want = skip.saturating_add(limit);
    if q.ties && q.order_by.is_empty() {
        fail!("42601", "WITH TIES cannot be specified without ORDER BY clause");
    }

    // Whoever looks at all rows first can only leave some out afterwards.
    let early = plain && !p.windows && !p.spreads && !q.ties;
    let rows = Rows { want, skip, plain: early, width: from.width };
    let (mut rows, state) = rows_of(cx, q, &scope, &mut from, &mut p, rows)?;
    if p.windows {
        run_windows(cx, &scope, &mut p, &mut rows)?;
    }
    if p.spreads {
        spread_rows(cx, &scope, &mut p, &mut rows)?;
    }
    let out = finish(cx, q, &scope, &mut p, rows, state, Cut { skip, want, plain })?;
    Ok(Output { cols: out_cols(&p.items, &out)?, rows: out })
}

// ---- window functions

/// How a call of a window function is calculated, with expressions instead of slots: what to divide and sort by, and
/// the call itself.
struct Plan {
    func: Func,
    args: Vec<Expr>,
    agg: Option<AggSpec>,
    filter: Option<Expr>,
    window: Window,
}

fn task_of(c: &Call, scope: &Scope) -> Res<Plan> {
    let mut more = c.more.clone().unwrap_or_default();
    let window = more.over.take().unwrap_or_default();
    if let Some(name) = &window.base {
        fail!("42704", "window \"{name}\" does not exist");
    }
    let mut call = c.clone();
    call.more = Some(more.clone());
    let filter = more.filter.take();
    let mut plan = Plan { func: c.func, args: Vec::new(), agg: None, filter, window };
    match c.func.kind() {
        Kind::Aggregate => {
            if c.distinct {
                fail!("0A000", "DISTINCT is not implemented for window functions");
            }
            if let Some(m) = &mut call.more {
                m.filter = None;
            }
            plan.agg = Some(spec_of(&call, &scope.names)?);
        }
        Kind::Window => {
            let (least, most) = match c.func {
                Func::Lag | Func::Lead => (1, 3),
                Func::NthValue => (2, 2),
                Func::Ntile | Func::FirstValue | Func::LastValue => (1, 1),
                _ => (0, 0),
            };
            if !(least..=most).contains(&c.args.len()) {
                fail!("42883", "function {} does not exist with {} arguments", c.name, c.args.len());
            }
            if plan.filter.is_some() {
                fail!("0A000", "FILTER is not implemented for non-aggregate window functions");
            }
            plan.args.clone_from(&c.args);
        }
        _ => fail!("42809", "OVER specified, but {} is not a window function nor an aggregate function", c.name),
    }
    Ok(plan)
}

/// Where a frame begins or ends. Its distance cannot depend on the row.
fn edge(cx: &mut Cx, scope: &Scope, b: &Bound) -> Res<Edge> {
    Ok(match b {
        Bound::Unbounded => Edge::Unbounded,
        Bound::Current => Edge::Current,
        Bound::Before(e) | Bound::After(e) => {
            if e.any(|x| matches!(x, Expr::Col { .. })) {
                fail!("42P10", "argument of a window frame must not contain variables");
            }
            let bound = prepare(cx, scope, e, false)?;
            let v = eval_live(cx, scope, &bound, &[])?;
            if matches!(b, Bound::Before(_)) { Edge::Before(v) } else { Edge::After(v) }
        }
    })
}

/// Calculate the window functions, and put slots with their results in their places.
fn run_windows(cx: &mut Cx, scope: &Scope, p: &mut Parts, rows: &mut Vec<Row>) -> Res<()> {
    let calls = p.take_calls(Call::is_window)?;
    let base = rows.iter().map(Vec::len).max().unwrap_or(0);
    // What they read becomes slots as well, each expression once.
    let mut extra: Vec<Expr> = Vec::new();
    let mut slot = |e: &Expr| match e {
        Expr::Slot(i) => *i,
        e => {
            base + extra.iter().position(|x| same_expr(x, e)).unwrap_or_else(|| {
                extra.push(e.clone());
                extra.len() - 1
            })
        }
    };
    let mut tasks = Vec::new();
    for c in &calls {
        let mut t = task_of(c, scope)?;
        if let Some(a) = &mut t.agg {
            a.each_mut(&mut |e| {
                if !matches!(e, Expr::Lit(_)) {
                    *e = Expr::Slot(slot(e));
                }
            });
        }
        let order = t.window.order.iter().map(|o| {
            let (e, _) = in_order(o.expr.clone(), &scope.names, &cx.params.enums);
            SortKey { slot: slot(&e), desc: o.desc, nulls_first: o.nulls_first.unwrap_or(o.desc) }
        });
        let order = order.collect();
        let frame = match &t.window.frame {
            None => {
                window::Frame { unit: Unit::Range, from: Edge::Unbounded, to: Edge::Current, exclude: Exclude::Nothing }
            }
            Some(f) => {
                if f.unit == Unit::Groups && t.window.order.is_empty() {
                    fail!("42P20", "GROUPS mode requires an ORDER BY clause");
                }
                window::Frame {
                    unit: f.unit,
                    from: edge(cx, scope, &f.from)?,
                    to: edge(cx, scope, &f.to)?,
                    exclude: f.exclude,
                }
            }
        };
        tasks.push(Task {
            func: t.func,
            args: t.args.iter().map(&mut slot).collect(),
            filter: t.filter.as_ref().map(&mut slot),
            partition: t.window.partition.iter().map(&mut slot).collect(),
            agg: t.agg,
            order,
            frame,
        });
    }
    for r in rows.iter_mut() {
        r.resize(base, Value::Null);
        for e in &extra {
            let v = eval_live(cx, scope, e, r)?;
            r.push(v);
        }
    }
    let cell = Arc::clone(&cx.s.cell);
    window::run(rows, &tasks, &|| cell.check())?;
    p.settle(base + extra.len())
}

// ---- functions that return rows, among the columns

/// Every row becomes as many as the longest list that its functions return.
fn spread_rows(cx: &mut Cx, scope: &Scope, p: &mut Parts, rows: &mut Vec<Row>) -> Res<()> {
    let calls = p.take_calls(|c| c.func.returns_rows())?;
    let base = rows.iter().map(Vec::len).max().unwrap_or(0);
    let types = |c: &Call| c.args.iter().map(|a| expr_type(a, &scope.names)).collect::<Vec<_>>();
    let own = |c: &Call| {
        let id = if let Some(Expr::Lit(Value::Int(id))) = c.args.first() { *id as u32 } else { 0 };
        cx.params.routines.by_id(id).map_or(Vec::new(), |r| r.columns(&types(c)[1..], &c.name))
    };
    let of = |c: &Call| if c.func == Func::UserRows { own(c) } else { crate::rows::columns(c, &types(c), &[]) };
    let cols: Vec<Vec<OutCol>> = calls.iter().map(of).collect();
    let mut out = Vec::new();
    for mut r in std::mem::take(rows) {
        cx.s.cell.check()?;
        r.resize(base, Value::Null);
        let mut lists = Vec::with_capacity(calls.len());
        for (c, cols) in calls.iter().zip(&cols) {
            let mut args = Row::with_capacity(c.args.len());
            for a in &c.args {
                args.push(eval_live(cx, scope, a, &r)?);
            }
            lists.push(match c.func {
                Func::UserRows => crate::routine::rows(cx.s, cx.params.now, &args, cols.len())?,
                _ => crate::rows::rows_of(c, &args, cols)?,
            });
        }
        let n = lists.iter().map(Vec::len).max().unwrap_or(0);
        for i in 0..n {
            let mut new = r.clone();
            for (l, cols) in lists.iter_mut().zip(&cols) {
                new.push(match l.get_mut(i) {
                    None => Value::Null,
                    Some(x) if cols.len() == 1 => x.pop().unwrap_or_default(),
                    Some(x) => crate::rows::composite(x)?,
                });
            }
            out.push(new);
        }
    }
    *rows = out;
    p.settle(base)
}

// ---- GROUPING SETS

/// Group the same rows by one set after the other. What a set does not group by is NULL in its rows.
/// `written`: what the statement groups by, as it stands there.
fn group_by_sets(
    cx: &Cx,
    q: &SelectStmt,
    p: &mut Parts,
    written: &[Expr],
    mut rows: Vec<Row>,
    width: usize,
) -> Res<Vec<Row>> {
    let (specs, group) = (p.agg.specs.len(), std::mem::take(&mut p.agg.group));
    // Behind the aggregates follow the values of everything that is grouped by, and the results of GROUPING.
    let first = width + specs;
    let at = |e: &Expr| written.iter().position(|g| same_expr(g, e));
    let mut masks: Vec<Vec<usize>> = Vec::new();
    p.each_mut(&mut |e| {
        e.replace(&mut |x| {
            if let Some(i) = at(x) {
                return Ok(Some(Expr::Slot(first + i)));
            }
            let Expr::Call(c) = x else { return Ok(None) };
            if c.func != Func::Grouping {
                return Ok(None);
            }
            let Some(all) = c.args.iter().map(at).collect::<Option<Vec<_>>>().filter(|a| a.len() < 32) else {
                fail!("42803", "arguments to GROUPING must be grouping expressions of the associated query level");
            };
            let k = masks.iter().position(|m| *m == all).unwrap_or_else(|| {
                masks.push(all);
                masks.len() - 1
            });
            Ok(Some(Expr::Slot(first + group.len() + k)))
        })
    })?;
    let mut out = Vec::new();
    // The same thing can be there twice.
    let first_of = |i: &usize| at(&written[*i]).unwrap_or(*i);
    let sets: Vec<Vec<usize>> = q.sets.iter().map(|s| s.iter().map(first_of).collect()).collect();
    for (k, set) in sets.iter().enumerate() {
        cx.s.cell.check()?;
        let plan = AggPlan { group: set.iter().map(|i| group[*i].clone()).collect(), ..p.agg.clone() };
        let plan = Arc::new(plan);
        let all = if k + 1 < sets.len() { rows.clone() } else { std::mem::take(&mut rows) };
        for mut r in group_rows(all, &plan, cx.s.db.tm.active())?.finish(&plan, width)? {
            for (i, g) in group.iter().enumerate() {
                let v = if set.contains(&i) { value(g, &r)? } else { Value::Null };
                r.push(v);
            }
            for m in &masks {
                let bits = m.iter().fold(0, |b, i| b << 1 | i64::from(!set.contains(i)));
                r.push(Value::Int(bits));
            }
            out.push(r);
        }
    }
    Ok(out)
}

/// Types of the columns of the queries behind a UNION and the like.
fn set_cols(cx: &mut Cx, q: &SelectStmt, outer: &Outer, ask: Ask) -> Res<Vec<u32>> {
    Ok(select(cx, q, outer, ask)?.cols.into_iter().map(|c| c.oid).collect())
}

/// What is known before the rows are read.
struct Rows {
    want: usize,
    skip: usize,
    plain: bool,
    width: usize,
}

/// What has been done with the rows already.
#[derive(Clone, Copy, Default)]
struct State {
    /// They are in order, and only those up to LIMIT are there.
    sorted: bool,
    /// They are the columns of the result.
    projected: bool,
    /// So many rows in front of them were left out.
    skipped: usize,
}

/// Read, join, filter and group.
fn rows_of(
    cx: &mut Cx,
    q: &SelectStmt,
    scope: &Scope,
    from: &mut From,
    p: &mut Parts,
    r: Rows,
) -> Res<(Vec<Row>, State)> {
    let width = r.width;
    let mut live = false;
    p.each(&mut |e| live |= needs_session(e));
    let live_filter = p.filter.iter().any(needs_session);

    // Aggregates move into the plan, and the statement goes on with a row for each group. If an argument needs the
    // session, its value becomes an extra column of the row first.
    let mut extra: Vec<Expr> = Vec::new();
    let written = if q.sets.is_empty() { Vec::new() } else { p.agg.group.clone() };
    if p.is_agg {
        let mut specs = Vec::new();
        p.each_mut(&mut |e| extract(e, LATER, &mut specs, &scope.names))?;
        let mut own = |e: &mut Expr| {
            if needs_session(e) {
                let slot = Expr::Slot(width + extra.len());
                extra.push(std::mem::replace(e, slot));
            }
        };
        specs.iter_mut().for_each(|s| s.each_mut(&mut own));
        // `ORDER BY a` of a grouped query means the group, and DISTINCT made groups of the items.
        p.agg.group.iter_mut().for_each(&mut own);
        p.agg.specs = specs;
        p.settle(width + extra.len())?;
    }
    let mut need = vec![live || live_filter || !extra.is_empty(); width];
    p.each(&mut |e| mark(e, &mut need));
    let mut after = vec![live; width];
    let items = p.items.iter().map(|i| &i.expr).chain(p.order.iter().map(|o| &o.expr));
    items.chain(&p.distinct_on).chain(&p.having).for_each(|e| mark(e, &mut after));
    p.agg.after = (0..width).filter(|i| after[*i]).collect();
    p.agg.settle();
    if p.is_agg && r.plain && !live && q.sets.is_empty() && !p.order.is_empty() && r.want != usize::MAX {
        // Only the first groups are wanted: the others need not become rows.
        let order = p.order.iter().enumerate().map(|(i, o)| o.at(i)).collect();
        let keys = p.order.iter().map(|o| o.expr.clone()).collect();
        p.agg.sieve = Some(Sieve { having: p.having.clone(), keys, order, want: r.want.max(1) });
    }
    let agg = (p.is_agg && q.sets.is_empty()).then(|| Arc::new(p.agg.clone()));

    // Without sorting, the threads that find the rows also calculate the columns of the result.
    let same =
        p.items.len() == width && p.items.iter().enumerate().all(|(i, x)| matches!(x.expr, Expr::Slot(s) if s == i));
    let project = if !p.is_agg && r.plain && !live && !live_filter && p.order.is_empty() && !same {
        p.items.iter().map(|i| i.expr.clone()).collect()
    } else {
        Vec::new()
    };
    let projects = !project.is_empty();
    let mut sink = Sink { project, ..Sink::all(width, cx.s.db.tm.active()) };
    if extra.is_empty() && !live_filter {
        sink.agg.clone_from(&agg);
    }
    if !p.is_agg && r.plain && !live && !live_filter && r.want != usize::MAX {
        let keys: Option<Vec<SortKey>> =
            p.order.iter().map(|o| if let Expr::Slot(s) = o.expr { Some(o.at(s)) } else { None }).collect();
        if let Some(order) = keys {
            (sink.order, sink.limit) = (order, r.want);
        }
    }
    if r.want == 0 && !p.is_agg && r.plain {
        return Ok((Vec::new(), State { sorted: true, projected: projects, skipped: 0 }));
    }
    let top = sink.is_top();
    let sink = Arc::new(sink);

    let mut rows;
    let mut done = State::default();
    let mut rest = std::mem::take(&mut p.filter);
    let mut grouped = false;
    if let (Some(s), false) = (from.single(), live_filter) {
        // One table: the scan itself makes the groups, or keeps only the rows that LIMIT asks for.
        let mut plan = ScanPlan::new(&s.schema, &s.cols, s.base, &rest, &need, Arc::clone(&sink));
        plan.skip = r.skip;
        let c = from.scan(cx, 0, plan, &rest)?;
        rest.clear();
        done = State { sorted: top, projected: projects, skipped: c.skipped };
        rows = match &sink.agg {
            Some(a) => {
                grouped = true;
                c.into_groups(a, width)?
            }
            None => c.rows,
        };
    } else if from.is_empty() {
        rows = vec![Row::new()];
    } else {
        let (c, whole) = from.join(cx, scope, &mut rest, &mut need, &sink)?;
        match (&agg, &sink.agg) {
            (Some(a), Some(_)) if whole => {
                grouped = true;
                rows = c.into_groups(a, width)?;
            }
            _ => {
                rows = c.rows;
                done = State { sorted: whole && top, projected: whole && projects, skipped: 0 };
            }
        }
    }
    if live_filter {
        let mut kept = Vec::new();
        for row in rows {
            let mut ok = true;
            for e in &rest {
                ok = ok && holds_live(cx, scope, e, &row)?;
            }
            if ok {
                kept.push(row);
            }
        }
        rows = kept;
    } else if !rest.is_empty() && !grouped && !done.projected {
        rows = filter_rows(rows, &rest)?;
    }
    if p.is_agg && !grouped {
        let full = width + extra.len();
        for row in &mut rows {
            row.resize(width, Value::Null);
            for e in &extra {
                let v = eval_live(cx, scope, e, row)?;
                row.push(v);
            }
        }
        rows = match &agg {
            Some(a) => group_rows(rows, a, cx.s.db.tm.active())?.finish(a, full)?,
            None => group_by_sets(cx, q, p, &written, rows, full)?,
        };
    }
    if let Some(h) = &p.having {
        let mut kept = Vec::new();
        for row in rows {
            if holds_live(cx, scope, h, &row)? {
                kept.push(row);
            }
        }
        rows = kept;
    }
    Ok((rows, done))
}

/// Which rows of the result are wanted.
struct Cut {
    skip: usize,
    want: usize,
    /// Neither DISTINCT nor UNION and the like.
    plain: bool,
}

/// Sort, cut, and calculate the columns of the result.
fn finish(
    cx: &mut Cx,
    q: &SelectStmt,
    scope: &Scope,
    p: &mut Parts,
    mut rows: Vec<Row>,
    done: State,
    cut: Cut,
) -> Res<Vec<Row>> {
    let active = cx.s.db.tm.active();
    let n = p.items.len();
    let cut_off = |mut rows: Vec<Row>, keys: &[SortKey]| {
        let mut end = cut.want - done.skipped;
        // Those that are equal to the last one in the order belong to it.
        while q.ties && end > 0 && end < rows.len() && compare_rows(&rows[end - 1], &rows[end], keys).is_eq() {
            end += 1;
        }
        rows.truncate(end);
        rows.drain(..(cut.skip - done.skipped).min(rows.len()));
        rows
    };
    if done.projected {
        return Ok(cut_off(rows, &[]));
    }
    let most = if q.ties { usize::MAX } else { cut.want };
    let live = p.items.iter().any(|i| needs_session(&i.expr)) || p.order.iter().any(|o| needs_session(&o.expr));
    if cut.plain && !live {
        // Sorting first means that only the rows that are returned have to be calculated.
        let mut keys = Vec::new();
        if !p.order.is_empty() && !done.sorted {
            for o in &p.order {
                keys.push(o.at(match o.expr {
                    Expr::Slot(s) => s,
                    _ => {
                        let at = rows.first().map_or(0, Vec::len);
                        for r in &mut rows {
                            let v = value(&o.expr, r)?;
                            r.push(v);
                        }
                        at
                    }
                }));
            }
            rows = sorted(rows, &keys, most, active);
        }
        let rows = cut_off(rows, &keys);
        // `SELECT a, b` in the order of the table hands the rows over as they are.
        let same = rows.first().is_some_and(|r| r.len() == n)
            && p.items.iter().enumerate().all(|(i, x)| matches!(x.expr, Expr::Slot(s) if s == i));
        if same {
            return Ok(rows);
        }
        return project(rows, p.items.iter().map(|i| i.expr.clone()).collect(), active);
    }
    // First the columns of the result, then sort keys that are not among them, then those of DISTINCT ON.
    let mut extra: Vec<Expr> = Vec::new();
    let mut labels: Vec<Expr> = Vec::new();
    let mut keys = Vec::new();
    for o in &p.order {
        keys.push(o.at(match o.out {
            Some(k) if !o.labels => k,
            Some(k) if q.next.is_some() => {
                // The places of labels are found once all queries have run.
                let mut e = o.expr.clone();
                if let Expr::Call(c) = &mut e
                    && let Some(first) = c.args.first_mut()
                {
                    *first = Expr::Slot(k);
                }
                labels.push(e);
                n + labels.len() - 1
            }
            None if q.next.is_some() => {
                fail!("0A000", "ORDER BY of a UNION, INTERSECT or EXCEPT must name a result column")
            }
            _ => {
                extra.push(o.expr.clone());
                n + extra.len() - 1
            }
        }));
    }
    let on = n + extra.len();
    extra.extend(p.distinct_on.iter().cloned());
    let mut out = Vec::with_capacity(rows.len());
    for r in &rows {
        let mut x = Row::with_capacity(n + extra.len());
        for e in p.items.iter().map(|i| &i.expr).chain(&extra) {
            x.push(eval_live(cx, scope, e, r)?);
        }
        out.push(x);
    }
    if q.distinct && p.distinct_on.is_empty() {
        out = distinct_rows(out, 0, n);
    }
    if q.next.is_some() {
        out = set_ops(cx, q, scope.outer, out, &mut p.items)?;
        for r in out.iter_mut().filter(|_| !labels.is_empty()) {
            for e in &labels {
                let v = value(e, r)?;
                r.push(v);
            }
        }
    }
    if !p.distinct_on.is_empty() {
        out.sort_by(|a, b| compare_rows(a, b, &keys));
        out = distinct_rows(out, on, on + p.distinct_on.len());
    } else if !keys.is_empty() {
        out = sorted(out, &keys, most, active);
    }
    let mut out = cut_off(out, &keys);
    if !extra.is_empty() || !labels.is_empty() {
        out.iter_mut().for_each(|r| r.truncate(n));
    }
    Ok(out)
}

/// The columns of the result, by several threads if there are many rows.
fn project(rows: Vec<Row>, items: Vec<Expr>, active: usize) -> Res<Vec<Row>> {
    let of = move |mut rows: Vec<Row>| -> Res<Vec<Row>> {
        for r in &mut rows {
            *r = items.iter().map(|e| value(e, r)).collect::<Res<Row>>()?;
        }
        Ok(rows)
    };
    let ways = thread_count(rows.len() * 100, active);
    if ways == 1 {
        return of(rows);
    }
    let parts = Arc::new(pieces(rows, ways * 2));
    let done = pool::map(parts.len(), ways, move |k| of(std::mem::take(&mut *lock(&parts[k]))));
    Ok(done.into_iter().collect::<Res<Vec<_>>>()?.into_iter().flatten().collect())
}

/// UNION and the like, from left to right; INTERSECT binds more tightly.
fn set_ops(cx: &mut Cx, q: &SelectStmt, outer: &Outer, first: Vec<Row>, items: &mut [Item]) -> Res<Vec<Row>> {
    let mut sets = vec![(SetOp::UnionAll, first)];
    items.iter_mut().for_each(Item::open_type);
    let mut next = &q.next;
    while let Some((op, query)) = next {
        let alone = SelectStmt { next: None, ..(**query).clone() };
        let r = select(cx, &alone, outer, Ask::ALL)?;
        if r.cols.len() != items.len() {
            fail!("42601", "each UNION, INTERSECT or EXCEPT query must have the same number of columns");
        }
        items.iter_mut().zip(&r.cols).for_each(|(i, c)| i.oid = common_type(i.oid, c.oid));
        match sets.last_mut() {
            Some((_, last)) if matches!(op, SetOp::Intersect | SetOp::IntersectAll) => {
                *last = combine(std::mem::take(last), r.rows, *op);
            }
            _ => sets.push((*op, r.rows)),
        }
        next = &query.next;
    }
    // All parts get the types of the result before rows are compared.
    let oids: Vec<u32> = items.iter().map(|i| i.oid).collect();
    for (_, rows) in &mut sets {
        typed_rows(rows, &oids)?;
    }
    let mut all = sets.into_iter();
    let first = all.next().map(|s| s.1).unwrap_or_default();
    Ok(all.fold(first, |left, (op, right)| combine(left, right, op)))
}

/// Give the values in the rows of a query the types that the whole result has.
fn typed_rows(rows: &mut [Row], oids: &[u32]) -> Res<()> {
    for (i, t) in oids.iter().copied().enumerate() {
        let ty = match t {
            701 | 700 => TypeId::Float8,
            1700 => TypeId::Numeric,
            0 => continue,
            t => TypeId::from_oid(t),
        };
        let number = matches!(ty, TypeId::Float8 | TypeId::Numeric);
        let time = matches!(ty, TypeId::Timestamp | TypeId::Timestamptz);
        for r in rows.iter_mut() {
            let other = match &r[i] {
                Value::Int(_) => number,
                Value::Num(_) => number && t != 1700,
                Value::Text(_) => ty != TypeId::Text,
                Value::Date(_) => time,
                Value::Ts(_) => ty == TypeId::Timestamptz,
                _ => false,
            };
            if other {
                r[i] = crate::value::coerce(std::mem::take(&mut r[i]), ty)?;
            }
        }
    }
    Ok(())
}

/// Names and types of the columns.
fn out_cols(items: &[Item], rows: &[Row]) -> Res<Vec<OutCol>> {
    let of = |(k, i): (usize, &Item)| {
        let mut oid = i.oid;
        if matches!(oid, 21 | 23) && !matches!(i.expr, Expr::Slot(_)) {
            let fits = |n: i64| if oid == 21 { i16::try_from(n).is_ok() } else { i32::try_from(n).is_ok() };
            if rows.iter().any(|r| matches!(r[k], Value::Int(n) if !fits(n))) {
                fail!("22003", "{} out of range", if oid == 21 { "smallint" } else { "integer" });
            }
        }
        // A type that the expression does not show follows from the first value.
        if oid == 0 {
            oid = rows.iter().map(|r| &r[k]).find(|v| !v.is_null()).map_or(25, value_oid);
        }
        Ok(OutCol { name: i.name.clone(), oid })
    };
    items.iter().enumerate().map(of).collect()
}
