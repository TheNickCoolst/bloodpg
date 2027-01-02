//! Functions whose results are rows: in FROM, and in the list of a SELECT.

use crate::ast::{Call, Expr};
use crate::datetime::Interval;
use crate::error::{Res, pg_err};
use crate::fail;
use crate::func::Func;
use crate::json::{self, Shape};
use crate::names::{OutCol, Scope, expr_type, label, value_oid};
use crate::numeric::Dec;
use crate::scalar::{elems, instant};
use crate::schema::{Rule, TypeId, array_elem_oid};
use crate::select::{Cx, eval_live, prepare};
use crate::text::Str;
use crate::textfn;
use crate::timefn::shifted;
use crate::value::{Row, Value, apply_rule, coerce};

/// Nobody reads more rows than this from a function.
const MOST: usize = 100_000_000;

fn col(name: &str, oid: u32) -> OutCol {
    OutCol { name: name.to_owned(), oid }
}

/// Types of the columns that a function returns, as far as they follow from those of its arguments.
pub fn columns(c: &Call, types: &[u32], typed: &[OutCol]) -> Vec<OutCol> {
    let arg = |i: usize| types.get(i).copied().unwrap_or(0);
    let json = if c.name.starts_with("jsonb") { 3802 } else { 114 };
    match c.func {
        Func::GenerateSeries => vec![col(
            "generate_series",
            match arg(0) {
                1082 => 1184,
                0 | 25 => match arg(1) {
                    0 | 25 => 23,
                    1082 => 1184,
                    t => t,
                },
                23 if arg(1) == 20 || arg(2) == 20 => 20,
                20 | 21 | 23 if arg(1) == 1700 => 1700,
                t => t,
            },
        )],
        Func::GenerateSubscripts => vec![col("generate_subscripts", 23)],
        Func::PgPartitionAncestors => vec![col("relid", 2205)],
        Func::PgOptionsToTable => vec![col("option_name", 25), col("option_value", 25)],
        Func::Unnest => types
            .iter()
            .map(|t| match array_elem_oid(*t) {
                _ if *t == 22 => col("unnest", 21),
                0 => col("unnest", 25),
                e => col("unnest", e),
            })
            .collect(),
        Func::JsonArrayElements => vec![col("value", json)],
        Func::JsonArrayElementsText => vec![col("value", 25)],
        Func::JsonEach => vec![col("key", 25), col("value", json)],
        Func::JsonEachText => vec![col("key", 25), col("value", 25)],
        Func::JsonToRecord | Func::JsonToRecordset => typed.to_vec(),
        Func::RegexpMatches => vec![col("regexp_matches", 1009)],
        Func::PgExpandArray => {
            let elem = if arg(0) == 22 { 21 } else { array_elem_oid(arg(0)).max(21) };
            vec![col("x", elem), col("n", 23)]
        }
        Func::PgGetKeywords => {
            vec![col("word", 25), col("catcode", 18), col("barelabel", 16), col("catdesc", 25), col("baredesc", 25)]
        }
        _ => vec![col(&c.name, 25)],
    }
}

/// Columns and rows of a function in FROM. One that returns a single value has one row.
pub fn of_call(cx: &mut Cx, scope: &Scope, c: &Call, typed: &[OutCol], dry: bool) -> Res<(Vec<OutCol>, Vec<Row>)> {
    if c.func.is_aggregate() || c.is_window() {
        fail!("42803", "aggregate functions are not allowed in functions in FROM");
    }
    if c.func == Func::Unknown {
        return of_routine(cx, scope, c, typed, dry);
    }
    let mut types = Vec::new();
    for a in &c.args {
        types.push(expr_type(&scope.resolve(a, false)?, &scope.names));
    }
    if !c.func.returns_rows() {
        let e = Expr::Call(Box::new(c.clone()));
        // `current_date` and the like stand in an extra call.
        let inner = if let (Func::Coalesce, [only]) = (c.func, c.args.as_slice()) { only } else { &e };
        let oid = expr_type(&scope.resolve(inner, false)?, &scope.names);
        let name = label(inner).to_owned();
        if dry {
            return Ok((vec![col(&name, if oid == 0 { 25 } else { oid })], Vec::new()));
        }
        let bound = prepare(cx, scope, inner, false)?;
        let v = eval_live(cx, scope, &bound, &[])?;
        let oid = if oid == 0 { value_oid(&v) } else { oid };
        return Ok((vec![col(&name, oid)], vec![vec![v]]));
    }
    if matches!(c.func, Func::JsonToRecord | Func::JsonToRecordset) && typed.is_empty() {
        fail!("42601", "a column definition list is required for functions returning \"record\"");
    }
    let cols = columns(c, &types, typed);
    if dry {
        return Ok((cols, Vec::new()));
    }
    let mut args = Row::new();
    for a in &c.args {
        let e = prepare(cx, scope, a, false)?;
        args.push(eval_live(cx, scope, &e, &[])?);
    }
    if c.func == Func::PgListeningChannels {
        let all = cx.s.inbox.as_ref().map_or(Vec::new(), |i| i.channels());
        return Ok((cols, all.into_iter().map(|c| vec![Value::text(c)]).collect()));
    }
    let rows = rows_of(c, &args, &cols)?;
    Ok((cols, rows))
}

/// The same for a function that somebody made.
fn of_routine(cx: &mut Cx, scope: &Scope, c: &Call, typed: &[OutCol], dry: bool) -> Res<(Vec<OutCol>, Vec<Row>)> {
    let e = scope.resolve(&Expr::Call(Box::new(c.clone())), false)?;
    let name = crate::schema::short_name(&c.name);
    let Some((r, args)) = crate::routine::of_expr(cx.s, &e) else {
        // It was replaced by what it calculates.
        let oid = expr_type(&e, &scope.names);
        let cols = vec![col(name, if oid == 0 { 25 } else { oid })];
        if dry {
            return Ok((cols, Vec::new()));
        }
        let bound = prepare(cx, scope, &e, false)?;
        return Ok((cols, vec![vec![eval_live(cx, scope, &bound, &[])?]]));
    };
    let types: Vec<u32> = args.iter().map(|a| expr_type(a, &scope.names)).collect();
    let cols = match r.shape {
        crate::routine::Shape::Record if typed.is_empty() => {
            fail!("42601", "a column definition list is required for functions returning \"record\"")
        }
        crate::routine::Shape::Record => typed.to_vec(),
        _ => r.columns(&types, name),
    };
    if dry {
        return Ok((cols, Vec::new()));
    }
    let mut vals = vec![Value::Int(r.id.into())];
    for a in args {
        let e = prepare(cx, scope, a, false)?;
        vals.push(eval_live(cx, scope, &e, &[])?);
    }
    let mut rows = crate::routine::rows(cx.s, cx.params.now, &vals, cols.len())?;
    if matches!(r.shape, crate::routine::Shape::Record) {
        for row in &mut rows {
            if row.len() != cols.len() {
                fail!("42804", "function return row and query-specified return row do not match");
            }
            for (v, c) in row.iter_mut().zip(&cols) {
                *v = self::typed(std::mem::take(v), c.oid)?;
            }
        }
    }
    Ok((cols, rows))
}

/// The elements of a JSON array, as they are written.
fn json_elements(text: &str) -> Res<Vec<&str>> {
    let mut all = Vec::new();
    match json::parts(text, &mut |_, v| all.push(v))? {
        Shape::Array => Ok(all),
        Shape::Object => fail!("22023", "cannot extract elements from an object"),
        Shape::Scalar => fail!("22023", "cannot extract elements from a scalar"),
    }
}

/// The members of a JSON object; `name` is the function that wants them.
fn json_members<'a>(text: &'a str, name: &str) -> Res<Vec<(String, &'a str)>> {
    let mut all: Vec<(String, &'a str)> = Vec::new();
    match json::parts(text, &mut |n, v| all.push((n.unwrap_or_default().to_owned(), v)))? {
        Shape::Object => Ok(all),
        Shape::Array => fail!("22023", "cannot call {name} on an array"),
        Shape::Scalar => fail!("22023", "cannot call {name} on a scalar"),
    }
}

/// What `->>` would return.
fn plain(raw: &str) -> Res<Value> {
    Ok(json::as_text(raw)?.map_or(Value::Null, Value::text))
}

/// A member of an object as a value of a column.
fn member(raw: Option<&str>, c: &OutCol) -> Res<Value> {
    let Some(raw) = raw.filter(|r| *r != "null") else { return Ok(Value::Null) };
    if matches!(c.oid, 114 | 3802) {
        return typed(Value::text(raw), c.oid);
    }
    if array_elem_oid(c.oid) != 0 && raw.starts_with('[') {
        // A JSON array becomes one of PostgreSQL.
        let each = json_elements(raw)?.into_iter().map(json::as_text).collect::<Res<Vec<_>>>()?;
        return typed(Value::text(crate::value::array_text(each.iter().map(Option::as_deref))), c.oid);
    }
    typed(plain(raw)?, c.oid)
}

/// A text as a value of a type.
pub fn typed(v: Value, oid: u32) -> Res<Value> {
    let rule = match oid {
        2950 => Rule::Uuid,
        1186 => Rule::Interval,
        1083 => Rule::Time,
        1266 => Rule::TimeTz,
        3802 => Rule::Jsonb,
        114 => Rule::Json,
        oid => return coerce(v, TypeId::from_oid(oid)),
    };
    apply_rule(v, rule, true)
}

/// The rows that a function returns for these arguments.
pub fn rows_of(c: &Call, v: &[Value], cols: &[OutCol]) -> Res<Vec<Row>> {
    let null = v.iter().any(Value::is_null);
    if c.name.starts_with("jsonb") && !null && matches!(c.args.first(), Some(Expr::Lit(_) | Expr::Param(_))) {
        // A literal is not brought into the form of `jsonb` yet.
        let mut all = v.to_vec();
        all[0] = typed(std::mem::take(&mut all[0]), 3802)?;
        return rows_of_known(c, &all, cols);
    }
    rows_of_known(c, v, cols)
}

fn rows_of_known(c: &Call, v: &[Value], cols: &[OutCol]) -> Res<Vec<Row>> {
    let no = || pg_err("42883", format!("function {} does not exist with these arguments", c.name));
    let one = |v: Vec<Value>| v.into_iter().map(|v| vec![v]).collect::<Vec<Row>>();
    let null = v.iter().any(Value::is_null);
    let least = match c.func {
        Func::GenerateSubscripts | Func::RegexpMatches | Func::RegexpSplitToTable | Func::StringToTable => 2,
        Func::PgGetKeywords => 0,
        _ => 1,
    };
    if v.len() < least && c.func.returns_rows() {
        return Err(no());
    }
    Ok(match c.func {
        Func::GenerateSeries => {
            if !(2..=3).contains(&v.len()) {
                return Err(no());
            }
            if null { Vec::new() } else { one(series(v)?) }
        }
        Func::GenerateSubscripts => {
            if null {
                return Ok(Vec::new());
            }
            let n = if v.get(1).and_then(Value::as_i64) == Some(1) { elems(&v[0])?.len() as i64 } else { 0 };
            let mut all: Vec<Value> = (1..=n).map(Value::Int).collect();
            if v.get(2).and_then(Value::as_bool) == Some(true) {
                all.reverse();
            }
            one(all)
        }
        Func::Unnest => {
            let mut lists = Vec::new();
            for (a, c) in v.iter().zip(cols) {
                let all = if a.is_null() { Vec::new() } else { flat(a)? };
                lists.push(all.into_iter().map(|e| element(e, c.oid)).collect::<Res<Vec<_>>>()?);
            }
            let n = lists.iter().map(Vec::len).max().unwrap_or(0);
            let at = |i: usize| lists.iter().map(|l| l.get(i).cloned().unwrap_or_default()).collect();
            (0..n).map(at).collect()
        }
        Func::JsonArrayElements
        | Func::JsonArrayElementsText
        | Func::JsonObjectKeys
        | Func::JsonEach
        | Func::JsonEachText
        | Func::JsonToRecord
        | Func::JsonToRecordset
            if null =>
        {
            Vec::new()
        }
        Func::JsonArrayElements => one(json_elements(v[0].to_str().as_str())?.into_iter().map(Value::text).collect()),
        Func::JsonArrayElementsText => {
            one(json_elements(v[0].to_str().as_str())?.into_iter().map(plain).collect::<Res<_>>()?)
        }
        Func::JsonObjectKeys => {
            one(json_members(v[0].to_str().as_str(), &c.name)?.into_iter().map(|m| Value::text(m.0)).collect())
        }
        Func::JsonEach | Func::JsonEachText => {
            let text = c.func == Func::JsonEachText;
            let of =
                |(k, raw): (String, &str)| Ok(vec![Value::text(k), if text { plain(raw)? } else { Value::text(raw) }]);
            json_members(v[0].to_str().as_str(), &c.name)?.into_iter().map(of).collect::<Res<_>>()?
        }
        Func::JsonToRecord | Func::JsonToRecordset => {
            let doc = v[0].to_str();
            let all = if c.func == Func::JsonToRecord { vec![doc.as_str()] } else { json_elements(doc.as_str())? };
            let mut out = Vec::with_capacity(all.len());
            for raw in all {
                let members = json_members(raw, &c.name)?;
                let find = |c: &OutCol| member(members.iter().rev().find(|m| m.0 == c.name).map(|m| m.1), c);
                out.push(cols.iter().map(find).collect::<Res<Row>>()?);
            }
            out
        }
        Func::RegexpMatches if !null => one(textfn::matches(v)?),
        Func::RegexpSplitToTable if !null => one(textfn::split(v)?.into_iter().map(Value::text).collect()),
        Func::StringToTable => {
            let all = textfn::string_to_array(v)?.unwrap_or_default();
            one(all.into_iter().map(|e| e.map_or(Value::Null, Value::Text)).collect())
        }
        Func::PgExpandArray if !null => {
            let all = elems(&v[0])?.into_iter().enumerate();
            all.map(|(i, e)| Ok(vec![element(e, cols[0].oid)?, Value::Int(i as i64 + 1)])).collect::<Res<Vec<_>>>()?
        }
        // `{fillfactor=70}`
        Func::PgOptionsToTable => {
            let pair = |o: &Str| match o.as_str().split_once('=') {
                Some((k, v)) => vec![Value::text(k), Value::text(v)],
                None => vec![Value::text(o.as_str()), Value::Null],
            };
            let all = if null { Vec::new() } else { elems(&v[0])? };
            all.iter().flatten().map(pair).collect()
        }
        // Nothing is partitioned.
        Func::PgPartitionAncestors => Vec::new(),
        Func::PgGetKeywords => crate::scalar::RESERVED
            .iter()
            .map(|w| {
                vec![
                    Value::text(*w),
                    Value::text("R"),
                    Value::Bool(true),
                    Value::text("reserved"),
                    Value::text("can be bare label"),
                ]
            })
            .collect(),
        _ => Vec::new(),
    })
}

fn element(e: Option<Str>, oid: u32) -> Res<Value> {
    e.map_or(Ok(Value::Null), |e| typed(Value::Text(e), oid))
}

/// Lengths of the dimensions of an array that is nested `depth` deep and has `count` elements.
pub fn dimensions(text: &str, depth: usize, count: usize) -> Vec<usize> {
    let (mut opened, mut level, mut quoted, mut escaped) = (vec![0; depth], 0, false, false);
    for c in text.chars() {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '"' => quoted = !quoted,
            '{' if !quoted => {
                if let Some(n) = opened.get_mut(level) {
                    *n += 1;
                }
                level += 1;
            }
            '}' if !quoted => level = level.saturating_sub(1),
            _ => {}
        }
    }
    let next = opened[1..].iter().copied().chain([count]);
    opened.iter().zip(next).map(|(a, b)| b / (*a).max(1)).collect()
}

/// The arrays directly inside of an array, as they are written.
pub fn inner_arrays(text: &str) -> Vec<&str> {
    let (mut out, mut level, mut from, mut quoted, mut escaped) = (Vec::new(), 0, 0, false, false);
    for (i, c) in text.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '"' => quoted = !quoted,
            '{' if !quoted => {
                level += 1;
                if level == 2 {
                    from = i;
                }
            }
            '}' if !quoted => {
                if level == 2 {
                    out.push(&text[from..=i]);
                }
                level -= 1;
            }
            _ => {}
        }
    }
    out
}

/// Several values as one: `(a,b)`.
pub fn composite(all: &[Value]) -> Res<Value> {
    let names = [Value::text("{}"), Value::text("{}")];
    crate::scalar::call(Func::RowText, "row", &[names.as_slice(), all].concat())
}

/// The elements of an array with any number of dimensions.
pub fn flat(v: &Value) -> Res<Vec<Option<Str>>> {
    let raw = v.to_str();
    if !raw.as_str().starts_with("{{") {
        return elems(v);
    }
    // Without the inner braces outside of quotes, it is an array with one dimension.
    let (mut out, mut quoted, mut escaped) = (String::from("{"), false, false);
    for c in raw.as_str().chars() {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '"' => quoted = !quoted,
            '{' | '}' if !quoted => continue,
            _ => {}
        }
        out.push(c);
    }
    out.push('}');
    elems(&Value::text(out))
}

fn series(v: &[Value]) -> Res<Vec<Value>> {
    let zero = || pg_err("22023", "step size cannot equal zero");
    let full = || pg_err("54000", "generate_series has too many rows");
    let mut out = Vec::new();
    // It can go on for a long time.
    let goes_on = |n: usize| {
        if n > MOST {
            return Err(full());
        }
        if n.is_multiple_of(4096) { crate::monitor::check_here() } else { Ok(()) }
    };
    match (&v[0], &v[1]) {
        (Value::Int(from), Value::Int(to)) if matches!(v.get(2), None | Some(Value::Int(_))) => {
            let step = v.get(2).and_then(Value::as_i64).unwrap_or(1);
            if step == 0 {
                return Err(zero());
            }
            let mut n = Some(*from);
            while let Some(x) = n.filter(|x| if step > 0 { x <= to } else { x >= to }) {
                out.push(Value::Int(x));
                goes_on(out.len())?;
                n = x.checked_add(step);
            }
        }
        (Value::Int(_) | Value::Num(_), Value::Int(_) | Value::Num(_)) => {
            let dec = |v: &Value| v.as_dec().filter(Dec::is_finite);
            let bad = || pg_err("22023", "start, stop and step value must not be NaN or infinity");
            let (mut x, to) = (dec(&v[0]).ok_or_else(bad)?, dec(&v[1]).ok_or_else(bad)?);
            let step = v.get(2).map_or(Some(Dec::from_i64(1)), dec).ok_or_else(bad)?;
            if step.is_zero() {
                return Err(zero());
            }
            while if step.neg { x.compare(&to).is_ge() } else { x.compare(&to).is_le() } {
                out.push(Value::num(&x));
                goes_on(out.len())?;
                x = x.add(&step);
            }
        }
        (a, b) => {
            let Some(step) = v.get(2) else {
                fail!("42883", "generate_series of timestamps needs a step");
            };
            let Value::Interval(iv) = apply_rule(step.clone(), Rule::Interval, true)? else {
                fail!("42883", "the step of generate_series for timestamps has to be an interval");
            };
            let sign = iv.cmp(&Interval::default());
            if sign.is_eq() {
                return Err(zero());
            }
            let plain = matches!(a, Value::Ts(_)) || matches!((a, b), (Value::Text(_), Value::Ts(_)));
            let ty = if plain { TypeId::Timestamp } else { TypeId::Timestamptz };
            let (mut x, to) = (instant(&coerce(a.clone(), ty)?)?, instant(&coerce(b.clone(), ty)?)?);
            while if sign.is_gt() { x <= to } else { x >= to } {
                out.push(if plain { Value::Ts(x) } else { Value::TsTz(x) });
                goes_on(out.len())?;
                x = shifted(x, iv, !plain)?;
            }
        }
    }
    Ok(out)
}
