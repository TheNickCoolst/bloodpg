//! Calculating expressions.

use std::cmp::Ordering;

use crate::ast::{BinOp, Call, Expr, InSet, SelectStmt};
use crate::bytes::{parse_i64, sql_like};
use crate::datetime::{DATE_INF, DATE_NEG_INF, Interval, add_interval, add_to_moment, parse_interval};
use crate::error::{Res, pg_err};
use crate::fail;
use crate::func::{Func, Kind};
use crate::numeric::{Dec, SmallOp, canonical_numeric, push_scaled, small_arith, small_decimal};
use crate::regex;
use crate::scalar::{self, MAX_TEXT, shift_date, text_too_long, time_between};
use crate::schema::{TypeId, UserType};
use crate::text::Str;
use crate::value::{Row, Value, apply_rule, coerce, compare, convert_array};

/// What an expression can refer to beside its row.
pub trait Host {
    fn param(&mut self, n: usize) -> Res<Value>;
    /// A column that was not resolved before.
    fn column(&mut self, table: Option<&str>, name: &str) -> Res<Value>;
    /// The rows of a subquery, which may use `row`; at most `most` of them matter.
    fn rows(&mut self, query: &SelectStmt, row: &[Value], most: Option<usize>) -> Res<Vec<Row>>;
    /// A function that needs the session.
    fn call(&mut self, call: &Call, args: &[Value]) -> Res<Value>;
}

/// For expressions in which everything is resolved: they only depend on their row.
pub struct Bound;

impl Host for Bound {
    fn param(&mut self, n: usize) -> Res<Value> {
        fail!("42P02", "there is no parameter ${}", n + 1)
    }

    fn column(&mut self, _: Option<&str>, name: &str) -> Res<Value> {
        fail!("42703", "column \"{name}\" does not exist")
    }

    fn rows(&mut self, _: &SelectStmt, _: &[Value], _: Option<usize>) -> Res<Vec<Row>> {
        Err(pg_err("0A000", "subqueries cannot be used here"))
    }

    fn call(&mut self, call: &Call, _: &[Value]) -> Res<Value> {
        fail!("0A000", "function {} cannot be used here", call.name)
    }
}

/// The value of a column or literal without copying it.
#[inline]
pub fn leaf<'a>(e: &'a Expr, row: &'a [Value]) -> Option<&'a Value> {
    match e {
        Expr::Slot(i) => row.get(*i),
        Expr::Lit(v) => Some(v),
        _ => None,
    }
}

/// Calculate an expression in which everything is resolved.
#[inline]
pub fn value(e: &Expr, row: &[Value]) -> Res<Value> {
    eval(e, row, &mut Bound)
}

/// Is a condition met? NULL is not.
#[inline]
pub fn holds(e: &Expr, row: &[Value]) -> Res<bool> {
    Ok(value(e, row)?.as_bool().unwrap_or(false))
}

pub fn eval<H: Host>(e: &Expr, row: &[Value], h: &mut H) -> Res<Value> {
    // Operands that are there already are not copied.
    macro_rules! operand {
        ($e:expr, $keep:ident) => {
            match leaf($e, row) {
                Some(v) => v,
                None => {
                    $keep = eval($e, row, h)?;
                    &$keep
                }
            }
        };
    }
    let (l, r);
    Ok(match e {
        Expr::Lit(v) => v.clone(),
        Expr::Slot(i) => row.get(*i).cloned().unwrap_or_default(),
        Expr::Bin { op: op @ (BinOp::And | BinOp::Or), left, right } => {
            // One side can decide, whatever the other one is.
            let decides = |v: &Value| matches!(v, Value::Bool(x) if *x == (*op == BinOp::Or));
            let lv = eval(left, row, h)?;
            if decides(&lv) {
                return Ok(lv);
            }
            let rv = eval(right, row, h)?;
            if decides(&rv) {
                return Ok(rv);
            }
            if lv.is_null() || rv.is_null() { Value::Null } else { Value::Bool(*op == BinOp::And) }
        }
        Expr::Bin { op, left, right } => {
            let lv = operand!(left, l);
            let rv = operand!(right, r);
            return binary(*op, lv, rv);
        }
        Expr::IsNull { expr, negated } => Value::Bool(operand!(expr, l).is_null() != *negated),
        Expr::Not(x) => match operand!(x, l) {
            Value::Null => Value::Null,
            v => Value::Bool(!v.as_bool().unwrap_or(false)),
        },
        Expr::Neg(x) => return negate(operand!(x, l)),
        Expr::Like { expr, pat, no_case, negated } => {
            let (v, p) = (operand!(expr, l), operand!(pat, r));
            match (v, p) {
                (Value::Null, _) | (_, Value::Null) => Value::Null,
                (Value::Text(v), Value::Text(p)) => {
                    Value::Bool(sql_like(v.as_bytes(), p.as_bytes(), *no_case) != *negated)
                }
                (v, p) => Value::Bool(sql_like(v.to_str().as_bytes(), p.to_str().as_bytes(), *no_case) != *negated),
            }
        }
        Expr::Cast { expr, ty } => return coerce(eval(expr, row, h)?, *ty),
        Expr::Declare { expr, rule } => return apply_rule(eval(expr, row, h)?, *rule, true),
        Expr::AsArray { expr, oid } => {
            let v = eval(expr, row, h)?;
            return match crate::schema::array_elem_oid(*oid) {
                0 => Ok(v),
                elem => convert_array(v, elem),
            };
        }
        Expr::User { expr, ty } => return of_user_type(eval(expr, row, h)?, ty),
        Expr::Named { decl, .. } => fail!("42704", "type \"{decl}\" does not exist"),
        Expr::Row(items) => {
            let all = items.iter().map(|e| eval(e, row, h)).collect::<Res<Row>>()?;
            return scalar::call(Func::RowText, "row", &[vec![Value::text("{}"), Value::text("{}")], all].concat());
        }
        Expr::Between { parts, negated } => {
            let [v, lo, hi] = &**parts;
            let (v, lo, hi) = (eval(v, row, h)?, eval(lo, row, h)?, eval(hi, row, h)?);
            between(&v, &lo, &hi, *negated)
        }
        Expr::InSet(s) => return in_set(s, row, h),
        Expr::InList { expr, items, negated } => {
            let v = eval(expr, row, h)?;
            if v.is_null() {
                return Ok(Value::Null);
            }
            let mut null = false;
            for i in items {
                let x = eval(i, row, h)?;
                null |= x.is_null();
                if !x.is_null() && v.same(&x) {
                    return Ok(Value::Bool(!negated));
                }
            }
            if null { Value::Null } else { Value::Bool(*negated) }
        }
        Expr::CmpAny { op, expr, array } => {
            let (v, a) = (eval(expr, row, h)?, eval(array, row, h)?);
            return compare_any(*op, &v, &a);
        }
        Expr::Case(c) => {
            let of = c.operand.as_ref().map(|x| eval(x, row, h)).transpose()?;
            for (when, then) in &c.whens {
                let w = eval(when, row, h)?;
                let hit = match &of {
                    Some(v) => !v.is_null() && !w.is_null() && v.same(&w),
                    None => w.as_bool().unwrap_or(false),
                };
                if hit {
                    return eval(then, row, h);
                }
            }
            return c.other.as_ref().map_or(Ok(Value::Null), |x| eval(x, row, h));
        }
        Expr::Call(c) => return call(c, row, h),
        Expr::Param(n) => return h.param(*n),
        Expr::Col { table, name } => return h.column(table.as_deref(), name),
        Expr::Subquery(q) => {
            let rows = h.rows(q, row, Some(2))?;
            if rows.len() > 1 {
                fail!("21000", "more than one row returned by a subquery used as an expression");
            }
            rows.into_iter().next().and_then(|r| r.into_iter().next()).unwrap_or_default()
        }
        Expr::Exists { query, negated } => Value::Bool(h.rows(query, row, Some(1))?.is_empty() == *negated),
        Expr::InSubquery { expr, query, negated } => {
            if let Some(items) = row_items(expr) {
                let vals = items.iter().map(|e| eval(e, row, h)).collect::<Res<Row>>()?;
                return Ok(row_in(&vals, &h.rows(query, row, None)?, *negated));
            }
            let v = eval(expr, row, h)?;
            let rows = h.rows(query, row, None)?;
            if rows.is_empty() {
                return Ok(Value::Bool(*negated));
            }
            let firsts = || rows.iter().map(|r| r.first().unwrap_or(&Value::Null));
            if !v.is_null() && firsts().any(|x| !x.is_null() && v.same(x)) {
                return Ok(Value::Bool(!negated));
            }
            if v.is_null() || firsts().any(Value::is_null) { Value::Null } else { Value::Bool(*negated) }
        }
        Expr::Default => fail!("42601", "DEFAULT is not allowed in this context"),
        Expr::Star => Value::Null,
    })
}

/// The values of `(a, b)`, also once it was resolved.
pub fn row_items(e: &Expr) -> Option<&[Expr]> {
    match e {
        Expr::Row(items) => Some(items),
        Expr::Call(c) if c.func == Func::RowText => c.args.get(2..),
        _ => None,
    }
}

/// `(a, b) IN (SELECT ..)`
fn row_in(vals: &[Value], rows: &[Row], negated: bool) -> Value {
    let mut unknown = false;
    for r in rows {
        let (mut all, mut null) = (r.len() == vals.len(), false);
        for (a, b) in vals.iter().zip(r) {
            if a.is_null() || b.is_null() { null = true } else { all &= a.same(b) }
        }
        if all && !null {
            return Value::Bool(!negated);
        }
        unknown |= all;
    }
    if unknown { Value::Null } else { Value::Bool(negated) }
}

fn of_user_type(v: Value, ty: &UserType) -> Res<Value> {
    match ty {
        UserType::Enum(e) => e.check(v),
        UserType::Enums(e) => {
            let v = convert_array(v, 25)?;
            crate::value::check_user(v, &UserType::Enums(std::sync::Arc::clone(e)))
        }
        UserType::Domain(_) => crate::value::check_user(v, ty),
    }
}

fn in_set<H: Host>(s: &InSet, row: &[Value], h: &mut H) -> Res<Value> {
    let keep;
    let vals: &[Value] = match s.exprs.as_slice() {
        [e] if let Some(v) = leaf(e, row) => std::slice::from_ref(v),
        all => {
            keep = all.iter().map(|e| eval(e, row, h)).collect::<Res<Vec<_>>>()?;
            &keep
        }
    };
    if vals.iter().any(Value::is_null) {
        return Ok(if s.exact || s.set.is_empty() && !s.has_null { Value::Bool(s.negated) } else { Value::Null });
    }
    Ok(match s.set.contains(vals) {
        true => Value::Bool(!s.negated),
        false if s.has_null => Value::Null,
        false => Value::Bool(s.negated),
    })
}

fn call<H: Host>(c: &Call, row: &[Value], h: &mut H) -> Res<Value> {
    // Arguments behind the one that decides are not calculated.
    if c.func == Func::Coalesce {
        for a in &c.args {
            let v = eval(a, row, h)?;
            if !v.is_null() {
                return Ok(v);
            }
        }
        return Ok(Value::Null);
    }
    if let (Func::ArraySubquery, [Expr::Subquery(q)]) = (c.func, c.args.as_slice()) {
        let rows = h.rows(q, row, None)?;
        let all: Row = rows.into_iter().map(|r| r.into_iter().next().unwrap_or_default()).collect();
        return scalar::call(Func::ArrayLit, "array", &all);
    }
    // Most functions have at most three arguments, and most of those are there already.
    if let [a] = c.args.as_slice()
        && let Some(v) = leaf(a, row)
        && c.func.kind() == Kind::Pure
    {
        return scalar::call(c.func, &c.name, std::slice::from_ref(v));
    }
    let mut args = Row::with_capacity(c.args.len());
    for a in &c.args {
        match a {
            // The elements of an array as arguments of their own.
            Expr::Call(v) if v.func == Func::Variadic => {
                let Some(array) = v.args.first() else { continue };
                let all = eval(array, row, h)?;
                if !all.is_null() {
                    args.extend(scalar::elems(&all)?.into_iter().map(|e| e.map_or(Value::Null, Value::Text)));
                }
            }
            a => args.push(eval(a, row, h)?),
        }
    }
    match c.func.kind() {
        Kind::Pure => scalar::call(c.func, &c.name, &args),
        Kind::Live => h.call(c, &args),
        Kind::Aggregate => fail!("42803", "aggregate functions are not allowed here: {}", c.name),
        Kind::Window => fail!("42809", "window function {} requires an OVER clause", c.name),
        Kind::Rows => fail!("0A000", "set-returning functions are not allowed here: {}", c.name),
    }
}

fn negate(v: &Value) -> Res<Value> {
    Ok(match v {
        Value::Null => Value::Null,
        Value::Int(n) => Value::Int(n.checked_neg().ok_or_else(int_overflow)?),
        Value::Float(f) => Value::Float(-f),
        Value::Num(s) => Value::num(&Dec::parse(s.as_bytes()).unwrap_or(Dec::ZERO).negate()),
        Value::Interval(iv) => Value::Interval(iv.negate().ok_or_else(|| pg_err("22008", "interval out of range"))?),
        _ => fail!("42883", "cannot negate a non-numeric value"),
    })
}

/// `v >= lo AND v <= hi`: one bound that is not met decides, whatever the other one is.
fn between(v: &Value, lo: &Value, hi: &Value, negated: bool) -> Value {
    if v.is_null() {
        return Value::Null;
    }
    let low = (!lo.is_null()).then(|| compare(v, lo).is_some_and(Ordering::is_ge));
    let high = (!hi.is_null()).then(|| compare(v, hi).is_some_and(Ordering::is_le));
    match (low, high) {
        (Some(false), _) | (_, Some(false)) => Value::Bool(negated),
        (Some(true), Some(true)) => Value::Bool(!negated),
        _ => Value::Null,
    }
}

/// `v op ANY (array)`
fn compare_any(op: BinOp, v: &Value, array: &Value) -> Res<Value> {
    if v.is_null() || array.is_null() {
        return Ok(Value::Null);
    }
    let elems = scalar::elems(array)?;
    let mut null = false;
    for e in elems {
        let Some(e) = e else {
            null = true;
            continue;
        };
        let x = match v {
            Value::Int(_) => parse_i64(e.as_bytes()).map_or(Value::Text(e), Value::Int),
            _ => Value::Text(e),
        };
        if binary(op, v, &x)?.as_bool() == Some(true) {
            return Ok(Value::Bool(true));
        }
    }
    Ok(if null { Value::Null } else { Value::Bool(false) })
}

fn int_overflow() -> crate::error::PgError {
    pg_err("22003", "bigint out of range")
}

/// Calculate `l op r`, except for AND and OR.
#[inline]
pub fn binary(op: BinOp, l: &Value, r: &Value) -> Res<Value> {
    if let (Value::Int(a), Value::Int(b)) = (l, r) {
        let n = match op {
            BinOp::Eq => return Ok(Value::Bool(a == b)),
            BinOp::Ne => return Ok(Value::Bool(a != b)),
            BinOp::Lt => return Ok(Value::Bool(a < b)),
            BinOp::Le => return Ok(Value::Bool(a <= b)),
            BinOp::Gt => return Ok(Value::Bool(a > b)),
            BinOp::Ge => return Ok(Value::Bool(a >= b)),
            BinOp::Add => a.checked_add(*b),
            BinOp::Sub => a.checked_sub(*b),
            BinOp::Mul => a.checked_mul(*b),
            BinOp::Div | BinOp::Mod if *b == 0 => fail!("22012", "division by zero"),
            BinOp::Div => a.checked_div(*b),
            BinOp::Mod => Some(a.wrapping_rem(*b)),
            _ => return binary_other(op, l, r),
        };
        return n.map(Value::Int).ok_or_else(int_overflow);
    }
    if l.is_null() || r.is_null() {
        return Ok(Value::Null);
    }
    binary_other(op, l, r)
}

fn binary_other(op: BinOp, l: &Value, r: &Value) -> Res<Value> {
    let order = || {
        compare(l, r).ok_or_else(|| {
            pg_err("42883", format!("cannot compare \"{}\" with \"{}\": incompatible types", l.to_str(), r.to_str()))
        })
    };
    let matches = |no_case| regex::is_match(l.to_str().as_str(), r.to_str().as_str(), no_case);
    Ok(match op {
        BinOp::Eq => Value::Bool(order()?.is_eq()),
        BinOp::Ne => Value::Bool(order()?.is_ne()),
        BinOp::Lt => Value::Bool(order()?.is_lt()),
        BinOp::Le => Value::Bool(order()?.is_le()),
        BinOp::Gt => Value::Bool(order()?.is_gt()),
        BinOp::Ge => Value::Bool(order()?.is_ge()),
        BinOp::Match => Value::Bool(matches(false)?),
        BinOp::MatchNoCase => Value::Bool(matches(true)?),
        BinOp::NoMatch => Value::Bool(!matches(false)?),
        BinOp::NoMatchNoCase => Value::Bool(!matches(true)?),
        BinOp::Like | BinOp::LikeNoCase | BinOp::NotLike | BinOp::NotLikeNoCase => {
            let no_case = matches!(op, BinOp::LikeNoCase | BinOp::NotLikeNoCase);
            let hit = sql_like(l.to_str().as_bytes(), r.to_str().as_bytes(), no_case);
            Value::Bool(hit != matches!(op, BinOp::NotLike | BinOp::NotLikeNoCase))
        }
        BinOp::Concat => {
            if let (Value::Bytes(a), Value::Bytes(b)) = (l, r) {
                return Ok(Value::Bytes([a.as_slice(), b].concat()));
            }
            let mut out = Vec::with_capacity(32);
            for v in [l, r] {
                match v {
                    Value::Bool(b) => out.extend_from_slice(if *b { b"true" } else { b"false" }),
                    v => v.push_text(&mut out),
                }
            }
            if out.len() > MAX_TEXT {
                return Err(text_too_long());
            }
            // Both sides are valid, so their texts one behind the other are, too.
            Value::Text(Str::from_stored(&out))
        }
        _ => return arithmetic(op, l, r),
    })
}

/// A whole or short number as m / 10^s.
fn small(v: &Value) -> Option<(i64, usize)> {
    match v {
        Value::Int(n) => Some((*n, 0)),
        Value::Num(s) => small_decimal(s.as_bytes()),
        _ => None,
    }
}

/// `+ - * / %` with the types of PostgreSQL: integers, exact numbers, or floats if one side is one.
fn arithmetic(op: BinOp, l: &Value, r: &Value) -> Res<Value> {
    let small_op = match op {
        BinOp::Add => Some(SmallOp::Add),
        BinOp::Sub => Some(SmallOp::Sub),
        BinOp::Mul => Some(SmallOp::Mul),
        _ => None,
    };
    if let (Some(op), Some(a), Some(b)) = (small_op, small(l), small(r))
        && let Some((m, s)) = small_arith(op, a, b)
    {
        let mut out = Vec::with_capacity(24);
        push_scaled(&mut out, m, s);
        return Ok(Value::Num(Str::from_stored(&out)));
    }
    if let Some(v) = date_arithmetic(op, l, r)? {
        return Ok(v);
    }
    // A literal without a type takes that of the other side.
    let typed = |v: &Value, other: &Value| match v {
        Value::Text(s) if !matches!(other, Value::Text(_)) => {
            let n = canonical_numeric(s.as_bytes())?;
            Some(parse_i64(n.as_bytes()).map_or_else(|| Value::Num(n.into()), Value::Int))
        }
        _ => None,
    };
    match (typed(l, r), typed(r, l)) {
        (Some(x), _) => return arithmetic_numbers(op, &x, r),
        (_, Some(y)) => return arithmetic_numbers(op, l, &y),
        _ => {}
    }
    arithmetic_numbers(op, l, r)
}

fn arithmetic_numbers(op: BinOp, l: &Value, r: &Value) -> Res<Value> {
    let zero = || pg_err("22012", "division by zero");
    match (l, r) {
        (Value::Int(_), Value::Int(_)) => return binary(op, l, r),
        (Value::Float(_), Value::Int(_) | Value::Num(_) | Value::Float(_))
        | (Value::Int(_) | Value::Num(_), Value::Float(_)) => {
            let (a, b) = (l.as_f64().unwrap_or(0.0), r.as_f64().unwrap_or(0.0));
            let x = match op {
                BinOp::Add => a + b,
                BinOp::Sub => a - b,
                BinOp::Mul => a * b,
                _ if b == 0.0 && !a.is_nan() => return Err(zero()),
                BinOp::Div => a / b,
                _ => a % b,
            };
            if x.is_infinite() && a.is_finite() && b.is_finite() {
                fail!("22003", "value out of range: overflow");
            }
            return Ok(Value::Float(x));
        }
        (Value::Int(_) | Value::Num(_), Value::Int(_) | Value::Num(_)) => {}
        _ => {
            let sign = match op {
                BinOp::Add => "+",
                BinOp::Sub => "-",
                BinOp::Mul => "*",
                BinOp::Div => "/",
                _ => "%",
            };
            fail!("42883", "invalid operand types for {sign}");
        }
    }
    let (a, b) = (l.as_dec().unwrap_or(Dec::ZERO), r.as_dec().unwrap_or(Dec::ZERO));
    Ok(Value::num(&match op {
        BinOp::Add => a.add(&b),
        BinOp::Sub => a.sub(&b),
        BinOp::Mul => a.mul(&b),
        BinOp::Div => a.div(&b).ok_or_else(zero)?,
        _ => a.rem(&b).ok_or_else(zero)?,
    }))
}

fn interval_arithmetic(op: BinOp, l: &Value, r: &Value) -> Res<Option<Value>> {
    let far = || pg_err("22008", "interval out of range");
    let open = |v: &Value| match v {
        Value::Interval(iv) => Some(*iv),
        Value::Text(s) => parse_interval(s.as_str()),
        _ => None,
    };
    let number = |v: &Value| if matches!(v, Value::Text(_)) { None } else { v.as_f64() };
    let made: Option<Option<Interval>> = match (op, l, r) {
        (BinOp::Add | BinOp::Sub, Value::Interval(_), _) | (BinOp::Add | BinOp::Sub, _, Value::Interval(_)) => {
            let (Some(a), Some(b)) = (open(l), open(r)) else { return Ok(None) };
            Some(if op == BinOp::Sub { b.negate().and_then(|b| a.plus(b)) } else { a.plus(b) })
        }
        (BinOp::Mul, Value::Interval(iv), x) | (BinOp::Mul, x, Value::Interval(iv)) => {
            number(x).filter(|x| x.is_finite()).map(|x| iv.times(x))
        }
        (BinOp::Div, Value::Interval(iv), x) => match number(x) {
            Some(0.0) => fail!("22012", "division by zero"),
            x => x.filter(|x| x.is_finite()).map(|x| iv.over(x)),
        },
        _ => None,
    };
    made.map(|iv| iv.map(Value::Interval).ok_or_else(far)).transpose()
}

/// Calculating with dates, timestamps and intervals.
fn date_arithmetic(op: BinOp, l: &Value, r: &Value) -> Res<Option<Value>> {
    let date = |v: &Value| matches!(v, Value::Date(_) | Value::Ts(_) | Value::TsTz(_));
    if !date(l) && !date(r) {
        return interval_arithmetic(op, l, r);
    }
    let minus = op == BinOp::Sub;
    if op != BinOp::Add && !minus {
        return Ok(None);
    }
    Ok(Some(match (l, r) {
        (Value::Text(_) | Value::Interval(_), Value::Date(_) | Value::Ts(_) | Value::TsTz(_)) if !minus => {
            return date_arithmetic(op, r, l);
        }
        (Value::Date(_) | Value::Ts(_) | Value::TsTz(_), Value::Text(_) | Value::Interval(_)) => {
            let iv = match r {
                Value::Interval(iv) => *iv,
                // A literal beside a date or time is an interval, or the same kind of time.
                Value::Text(s) => match parse_interval(s.as_str()) {
                    Some(iv) => iv,
                    None => return Ok(None),
                },
                _ => return Ok(None),
            };
            let base = if let Value::Date(_) = l { coerce(l.clone(), TypeId::Timestamp)? } else { l.clone() };
            let far = || pg_err("22008", "timestamp out of range");
            match base {
                Value::TsTz(us) => Value::TsTz(add_to_moment(us, iv, minus).ok_or_else(far)?),
                Value::Ts(us) => Value::Ts(add_interval(us, iv, minus).ok_or_else(far)?),
                _ => return Ok(None),
            }
        }
        (Value::TsTz(a), Value::TsTz(b)) | (Value::Ts(a), Value::Ts(b)) if minus => time_between(*a, *b)?,
        (Value::TsTz(_), Value::Ts(_) | Value::Date(_)) | (Value::Ts(_) | Value::Date(_), Value::TsTz(_)) if minus => {
            time_between(scalar::moment(l)?, scalar::moment(r)?)?
        }
        (Value::Ts(_), Value::Date(_)) | (Value::Date(_), Value::Ts(_)) if minus => {
            time_between(scalar::instant(l)?, scalar::instant(r)?)?
        }
        (Value::Date(d), Value::Int(n)) if minus => {
            shift_date(*d, n.checked_neg().ok_or_else(|| pg_err("22008", "date out of range"))?)?
        }
        (Value::Date(d), Value::Int(n)) | (Value::Int(n), Value::Date(d)) if !minus => shift_date(*d, *n)?,
        (Value::Date(d), Value::Date(e)) if minus => {
            if [d, e].iter().any(|x| **x >= DATE_INF || **x <= DATE_NEG_INF) {
                fail!("22008", "cannot subtract infinite dates");
            }
            Value::Int(d - e)
        }
        _ => return Ok(None),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse_expr;

    fn v(sql: &str) -> Result<String, &'static str> {
        let e = parse_expr(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        value(&e, &[]).map(|v| if v.is_null() { "NULL".into() } else { v.to_text() }).map_err(|e| e.code)
    }

    #[test]
    fn values_of_postgres() {
        for (sql, want) in [
            ("1 + 2 * 3 - 4 / 3", "6"),
            ("-7 / 2", "-3"),
            ("-7 % 2", "-1"),
            ("1.5 + 2", "3.5"),
            ("1.10 * 3", "3.30"),
            ("10 / 4.0", "2.5000000000000000"),
            ("7.5 % 2", "1.5"),
            ("1e0::float8 / 3", "0.3333333333333333"),
            ("'5' + 1", "6"),
            ("0.1 + 0.2 = 0.3", "t"),
            ("null and false", "f"),
            ("null or true", "t"),
            ("null and true", "NULL"),
            ("not null", "NULL"),
            ("1 = null", "NULL"),
            ("null is null", "t"),
            ("1 in (1, null)", "t"),
            ("2 in (1, null)", "NULL"),
            ("2 not in (1, 3)", "t"),
            ("2 between 1 and null", "NULL"),
            ("2 between 3 and null", "f"),
            ("2 not between 1 and 3", "f"),
            ("'abc' like 'a%'", "t"),
            ("'abc' not ilike 'A_C'", "f"),
            ("'a' || 1 || null", "NULL"),
            ("'a' || 1.50", "a1.50"),
            ("case when null then 1 when 1 < 2 then 2 else 3 end", "2"),
            ("case 3 when 1 then 'x' end", "NULL"),
            ("coalesce(null, 2, 1/0)", "2"),
            ("3 = any('{1,2,3}')", "t"),
            ("3 <> all('{1,2}')", "t"),
            ("3 = any('{1,NULL}')", "NULL"),
            ("date '2024-01-31' + 1", "2024-02-01"),
            ("date '2024-03-01' - date '2024-02-01'", "29"),
            ("timestamp '2024-01-31 10:00' + interval '1 month'", "2024-02-29 10:00:00"),
            ("date '2024-01-31' - interval '1 day'", "2024-01-30 00:00:00"),
            ("timestamp '2024-01-02' - timestamp '2024-01-01 12:00'", "12:00:00"),
            ("'1.005'::numeric(4,2)", "1.01"),
            ("'abcdef'::varchar(3)", "abc"),
            ("cast('12' as int) + 1", "13"),
            ("1 is distinct from null", "t"),
            ("null is distinct from null", "f"),
            ("(1 = 1) is not true", "f"),
            ("array[1, null, 3][3]", "3"),
            ("-9223372036854775807 - 1", "-9223372036854775808"),
            ("-9223372036854775808 % -1", "0"),
            ("'2024-01-01' < date '2024-01-02'", "t"),
            ("1 = 1.0", "t"),
        ] {
            assert_eq!(v(sql).as_deref(), Ok(want), "{sql}");
        }
        for (sql, code) in [
            ("1 / 0", "22012"),
            ("1 % 0", "22012"),
            ("1.0 / 0", "22012"),
            ("9223372036854775807 + 1", "22003"),
            ("-9223372036854775808 / -1", "22003"),
            ("1e308::float8 * 10", "22003"),
            ("'a' + 1", "42883"),
            ("1 = true", "42883"),
            ("'x'::int", "22P02"),
            ("nextval('a')", "0A000"),
            ("sum(1)", "42803"),
            ("$1", "42P02"),
            ("a", "42703"),
            ("1 = any('x')", "22P02"),
        ] {
            assert_eq!(v(sql), Err(code), "{sql}");
        }
    }
}
