//! Types and values of `$1`, `$2` and so on.

use std::sync::Arc;

use crate::ast::{BinOp, Bound, Expr, InsertSource, Join, OnConflict, SelectItem, SelectStmt, Stmt, TableRef, With};
use crate::bytes::{parse_i64, read_u32_be};
use crate::datetime::{DATE_INF, DATE_NEG_INF, Interval, time_text};
use crate::error::{Res, pg_err};
use crate::fail;
use crate::from::From;
use crate::func::Func;
use crate::names::{Names, Outer, Params, expr_type};
use crate::numeric::Dec;
use crate::rows::typed;
use crate::schema::{TypeId, array_elem_oid, array_oid};
use crate::select::{Ask, Cx, names_itself, select, with_query};
use crate::session::Session;
use crate::text::Str;
use crate::value::{Value, array_text, coerce, convert_array};

/// Types of the parameters as far as their use tells; 0: it does not.
pub fn types(s: &mut Session, stmt: &Stmt) -> Res<Vec<u32>> {
    let full = crate::expand::stmt(s, stmt)?;
    let stmt = full.as_ref().unwrap_or(stmt);
    let params = Params::of(s);
    let pin = s.pin();
    s.memo = Default::default();
    let mut f = Finder { cx: Cx { s, params: &params }, types: Vec::new() };
    let r = f.stmt(stmt);
    let types = f.types;
    s.ctes.clear();
    s.unpin(pin);
    r.map(|()| types)
}

struct Finder<'a> {
    cx: Cx<'a>,
    types: Vec<u32>,
}

impl Finder<'_> {
    fn note(&mut self, e: &Expr, oid: u32) {
        if let Expr::Param(p) = e {
            if self.types.len() <= *p {
                self.types.resize(p + 1, 0);
            }
            if self.types[*p] == 0 {
                self.types[*p] = oid;
            }
        }
    }

    /// An expression whose value goes to something of type `oid`.
    fn target(&mut self, e: &Expr, oid: u32, names: &Names) -> Res<()> {
        self.note(e, oid);
        self.expr(e, names)
    }

    fn stmt(&mut self, stmt: &Stmt) -> Res<()> {
        let none = Names::default();
        let (table, alias) = match stmt {
            Stmt::Select(q) => return self.select(q, &none),
            Stmt::Values(rows) => return rows.iter().flatten().try_for_each(|e| self.expr(e, &none)),
            Stmt::Explain { inner, .. } => return self.stmt(inner),
            Stmt::With { ctes, recursive, stmt } => {
                let mark = self.cx.s.ctes.len();
                let r = self.with(ctes, *recursive, &none).and_then(|()| self.stmt(stmt));
                self.cx.s.ctes.truncate(mark);
                return r;
            }
            Stmt::Declare { query, .. } => return self.stmt(query),
            Stmt::Insert(q) => (&q.table, &q.alias),
            Stmt::Change(q) => (&q.table, &q.alias),
            _ => return Ok(()),
        };
        let schema = self.cx.s.find_table(table)?.schema();
        let mut names = Names::of_table(&schema, alias);
        let oid = |c: Option<usize>| c.and_then(|c| schema.cols.get(c)).map_or(0, |c| c.wire_oid());
        match stmt {
            Stmt::Insert(q) => {
                let col = |i: usize| match &q.cols {
                    Some(cols) => oid(cols.get(i).and_then(|n| schema.find_col(n))),
                    None => oid(Some(i)),
                };
                match &q.source {
                    InsertSource::Values(rows) => {
                        for r in rows {
                            for (i, e) in r.iter().enumerate() {
                                self.target(e, col(i), &none)?;
                            }
                        }
                    }
                    InsertSource::Query(query) => {
                        for (i, it) in query.items.iter().enumerate() {
                            if let SelectItem::Expr { expr, .. } = it {
                                self.note(expr, col(i));
                            }
                        }
                        self.select(query, &none)?;
                    }
                }
                if let OnConflict::Update { sets, filter, .. } = &q.on_conflict {
                    let mut both = names.clone();
                    both.append(&Names::of_table(&schema, "excluded"));
                    sets.iter().try_for_each(|(c, e)| self.target(e, oid(schema.find_col(c)), &both))?;
                    filter.iter().try_for_each(|e| self.expr(e, &both))?;
                }
                self.items(&q.returning, &names)
            }
            Stmt::Change(q) => {
                if let Some(from) = &q.from {
                    let all = SelectStmt { from: Some(from.clone()), joins: q.joins.clone(), ..SelectStmt::default() };
                    let blank = Outer::default();
                    let (_, more, _) = From::open(&mut self.cx, &all, &Default::default(), true, &blank, Ask::DRY)?;
                    names.append(&more);
                    self.tables(from, &q.joins, &none, &names)?;
                }
                let sets = q.sets.iter().flatten();
                sets.into_iter().try_for_each(|(c, e)| self.target(e, oid(schema.find_col(c)), &names))?;
                q.filter.iter().try_for_each(|e| self.expr(e, &names))?;
                self.items(&q.returning, &names)
            }
            _ => Ok(()),
        }
    }

    fn items(&mut self, items: &[SelectItem], names: &Names) -> Res<()> {
        items
            .iter()
            .try_for_each(|i| if let SelectItem::Expr { expr, .. } = i { self.expr(expr, names) } else { Ok(()) })
    }

    fn select(&mut self, q: &SelectStmt, outer: &Names) -> Res<()> {
        let mark = self.cx.s.ctes.len();
        let r = self.select_in_scope(q, outer);
        self.cx.s.ctes.truncate(mark);
        r
    }

    fn select_in_scope(&mut self, q: &SelectStmt, outer: &Names) -> Res<()> {
        self.with(&q.ctes, q.recursive, outer)?;
        let blank = Outer { names: Arc::new(outer.clone()), row: vec![Value::Null; outer.len()] };
        let (_, mut names, _) = From::open(&mut self.cx, q, &Default::default(), true, &blank, Ask::DRY)?;
        names.append(outer);
        if let Some(from) = &q.from {
            self.tables(from, &q.joins, outer, &names)?;
        }
        self.items(&q.items, &names)?;
        for e in [&q.limit, &q.offset].into_iter().flatten() {
            self.target(e, 20, &names)?;
        }
        let all = q.filter.iter().chain(&q.group_by).chain(&q.having).chain(&q.distinct_on);
        all.chain(q.order_by.iter().map(|o| &o.expr)).try_for_each(|e| self.expr(e, &names))?;
        for (_, w) in &q.windows {
            let all = w.partition.iter().chain(w.order.iter().map(|o| &o.expr));
            all.into_iter().try_for_each(|e| self.expr(e, &names))?;
        }
        q.next.iter().try_for_each(|(_, n)| self.select(n, outer))
    }

    /// The queries of WITH, and their names for what follows.
    fn with(&mut self, ctes: &[With], recursive: bool, outer: &Names) -> Res<()> {
        let blank = Outer { names: Arc::new(outer.clone()), row: vec![Value::Null; outer.len()] };
        for w in ctes {
            // A query that refers to itself needs its own name first.
            let itself = recursive && w.write.is_none() && names_itself(&w.query, &w.name);
            if itself {
                with_query(&mut self.cx, w, recursive, &blank, Ask::DRY, None)?;
            }
            match &w.write {
                Some(stmt) => self.stmt(stmt)?,
                None => self.select(&w.query, outer)?,
            }
            if !itself {
                with_query(&mut self.cx, w, recursive, &blank, Ask::DRY, None)?;
            }
        }
        Ok(())
    }

    /// Everything in FROM. `names` are those of all tables in it, `outer` those around it.
    fn tables(&mut self, from: &TableRef, joins: &[Join], outer: &Names, names: &Names) -> Res<()> {
        for r in std::iter::once(from).chain(joins.iter().map(|j| &j.right)) {
            match r {
                TableRef::Subquery { query, .. } => self.select(query, outer)?,
                TableRef::Lateral { query, .. } => self.select(query, names)?,
                TableRef::Series { args, .. } => {
                    args.iter().for_each(|a| self.note(a, 20));
                    args.iter().try_for_each(|a| self.expr(a, names))?;
                }
                TableRef::Function(f) => f.calls.iter().flat_map(|c| &c.args).try_for_each(|a| self.expr(a, names))?,
                TableRef::Values { rows } => rows.iter().flatten().try_for_each(|e| self.expr(e, outer))?,
                TableRef::Joined(j) => self.tables(&j.0, &j.1, outer, names)?,
                TableRef::Name { .. } => {}
            }
        }
        joins.iter().filter_map(|j| j.on.as_ref()).try_for_each(|e| self.expr(e, names))
    }

    fn expr(&mut self, e: &Expr, names: &Names) -> Res<()> {
        let mut e = e.clone();
        e.replace(&mut |x| {
            Ok(match x {
                Expr::Col { table, name } => names.find(table.as_deref(), name).map(Expr::Slot),
                _ => None,
            })
        })?;
        let ty = |e: &Expr| expr_type(e, names);
        let mut subs = Vec::new();
        // Expressions beside a subquery, which take the type of its first column.
        let mut firsts: Vec<(&Expr, &Arc<SelectStmt>)> = Vec::new();
        let mut found: Vec<(&Expr, u32)> = Vec::new();
        e.walk(&mut |x| match x {
            Expr::Param(_) => found.push((x, 0)),
            Expr::Bin { op: BinOp::Concat, left, right } => found.extend([(&**left, 25), (&**right, 25)]),
            Expr::Bin { op: BinOp::And | BinOp::Or, left, right } => found.extend([(&**left, 16), (&**right, 16)]),
            // An interval times a number.
            Expr::Bin { op: BinOp::Mul | BinOp::Div, left, right } if ty(left) == 1186 || ty(right) == 1186 => {
                found.extend([(&**left, 701), (&**right, 701)]);
            }
            Expr::Bin { op, left, right } => match (&**left, &**right) {
                (Expr::Row(a), Expr::Row(b)) => {
                    for (a, b) in a.iter().zip(b) {
                        found.extend([(a, ty(b)), (b, ty(a))]);
                    }
                }
                (Expr::Subquery(q), e) | (e, Expr::Subquery(q)) => firsts.push((e, q)),
                _ if matches!(op, BinOp::Like | BinOp::LikeNoCase | BinOp::NotLike | BinOp::NotLikeNoCase) => {
                    found.extend([(&**left, 25), (&**right, 25)]);
                }
                _ => found.extend([(&**left, ty(right)), (&**right, ty(left))]),
            },
            Expr::Not(x) => found.push((x, 16)),
            Expr::Cast { expr, ty } => found.push((expr, ty.oid())),
            Expr::Declare { expr, .. } => found.push((expr, ty(x))),
            Expr::AsArray { expr, oid } => found.push((expr, *oid)),
            Expr::Between { parts, .. } => {
                let t = parts.iter().map(ty).find(|t| *t != 0).unwrap_or(0);
                found.extend(parts.iter().map(|p| (p, t)));
            }
            Expr::InList { expr, items, .. } => {
                let t = [&**expr].into_iter().chain(items).map(ty).find(|t| *t != 0).unwrap_or(0);
                found.push((expr, t));
                found.extend(items.iter().map(|i| (i, t)));
            }
            Expr::CmpAny { expr, array, .. } => {
                found.push((array, array_oid(ty(expr))));
                found.push((expr, array_elem_oid(ty(array))));
            }
            Expr::Like { expr, pat, .. } => found.extend([(&**expr, 25), (&**pat, 25)]),
            Expr::Case(c) => {
                let t = ty(x);
                found.extend(c.whens.iter().map(|w| &w.1).chain(&c.other).map(|e| (e, t)));
                let of = c.operand.as_ref().map_or(16, ty);
                found.extend(c.whens.iter().map(|w| (&w.0, of)));
            }
            Expr::Call(c) => {
                use Func::*;
                let arg = |i: usize| c.args.get(i).map_or(0, ty);
                let known = |i: usize| match c.func {
                    Coalesce | Nullif | Greatest | Least => c.args.iter().map(ty).find(|t| *t != 0).unwrap_or(0),
                    // Both sides have the same type.
                    Contains | Overlaps | JsonContains | JsonCat | ArrayCat => match arg(1 - i.min(1)) {
                        0 => arg(i.min(1)),
                        t => t,
                    },
                    ArrayAppend | ArrayRemove | ArrayPosition if i == 1 => array_elem_oid(arg(0)),
                    ArrayPrepend if i == 0 => array_elem_oid(arg(1)),
                    JsonHasAny | JsonHasAll | JsonPath | JsonPathText if i == 1 => 1009,
                    Lag | Lead if i == 1 => 23,
                    Ntile | GenerateSeries | MakeDate | Left | Right | Repeat | Chr => 23,
                    Lpad | Rpad | Substr | Substring | SplitPart if i > 0 && c.args.len() > i => match (c.func, i) {
                        (Lpad | Rpad, 1) | (Substr | Substring, _) | (SplitPart, 2) => 23,
                        _ => 25,
                    },
                    PgAdvisoryLock
                    | PgAdvisoryXactLock
                    | PgTryAdvisoryLock
                    | PgTryAdvisoryXactLock
                    | PgAdvisoryUnlock => {
                        if c.args.len() == 1 {
                            20
                        } else {
                            23
                        }
                    }
                    Sum | Avg | Min | Max => 0,
                    PgSleep => 701,
                    _ => 0,
                };
                found.extend(c.args.iter().enumerate().map(|(i, a)| (a, known(i))));
                if let Some(f) = c.more.as_ref().and_then(|m| m.over.as_ref()).and_then(|w| w.frame.as_ref()) {
                    for b in [&f.from, &f.to] {
                        if let Bound::Before(e) | Bound::After(e) = b {
                            found.push((e, 20));
                        }
                    }
                }
            }
            Expr::InSubquery { expr, query, .. } => {
                subs.push(query);
                firsts.push((expr, query));
            }
            Expr::Subquery(q) | Expr::Exists { query: q, .. } => subs.push(q),
            _ => {}
        });
        for (e, q) in firsts {
            let params = match e {
                Expr::Param(_) => vec![e],
                Expr::Row(items) => items.iter().collect(),
                _ => continue,
            };
            let blank = Outer { names: Arc::new(names.clone()), row: vec![Value::Null; names.len()] };
            if let Ok(r) = select(&mut self.cx, q, &blank, Ask::DRY) {
                params.iter().zip(&r.cols).for_each(|(e, c)| self.note(e, c.oid));
            }
        }
        // What is known for certain first: a parameter can be used in several places.
        found.iter().filter(|f| f.1 != 0).for_each(|(e, t)| self.note(e, *t));
        found.iter().for_each(|(e, t)| self.note(e, *t));
        subs.into_iter().try_for_each(|q| self.select(q, names))
    }
}

// ---- values

fn utf8(raw: &[u8]) -> Res<Str> {
    match Str::from_utf8(raw) {
        Some(s) if !raw.contains(&0) => Ok(s),
        _ => Err(pg_err("22021", "invalid byte sequence for encoding \"UTF8\"")),
    }
}

/// A one-dimensional array: `[dimensions][flags][type of the elements]`, `[length][first index]`, then the elements.
fn binary_array(raw: &[u8], elem: u32) -> Res<Value> {
    let bad = || pg_err("22P03", "invalid binary array");
    let word = |at: usize| raw.get(at..at + 4).map(|_| read_u32_be(raw, at)).ok_or_else(bad);
    let dims = word(0)? as usize;
    if dims == 0 {
        return Ok(Value::text("{}"));
    }
    if dims > 6 {
        fail!("54000", "number of array dimensions exceeds the maximum allowed (6)");
    }
    let lengths = (0..dims).map(|i| word(12 + i * 8).map(|n| n as usize)).collect::<Res<Vec<_>>>()?;
    let count =
        lengths.iter().try_fold(1usize, |a, b| a.checked_mul(*b)).filter(|n| *n <= raw.len()).ok_or_else(bad)?;
    let mut at = 12 + dims * 8;
    let mut out: Vec<Option<String>> = Vec::new();
    for _ in 0..count {
        let n = word(at)? as i32;
        at += 4;
        let Ok(n) = usize::try_from(n) else {
            out.push(None);
            continue;
        };
        let part = raw.get(at..at + n).ok_or_else(bad)?;
        out.push(Some(decode(part, true, elem)?.to_text()));
        at += n;
    }
    let mut text = array_text(out.iter().map(Option::as_deref));
    // From the innermost dimension outwards, so many at a time become one element of the next.
    if dims > 1 {
        let mut level: Vec<String> =
            out.chunks(lengths[dims - 1].max(1)).map(|c| array_text(c.iter().map(Option::as_deref))).collect();
        for n in lengths[..dims - 1].iter().rev() {
            level = level.chunks((*n).max(1)).map(|c| format!("{{{}}}", c.join(","))).collect();
        }
        text = level.pop().unwrap_or_default();
    }
    Ok(Value::text(text))
}

/// A parameter as the client sends it.
pub fn decode(raw: &[u8], binary: bool, oid: u32) -> Res<Value> {
    if !binary {
        let s = utf8(raw)?;
        return match oid {
            16 | 17 | 20 | 21 | 23 | 700 | 701 | 1082 | 1114 | 1184 | 1700 => {
                coerce(Value::Text(s), TypeId::from_oid(oid))
            }
            // Of unknown type: a number if nothing gets lost by that. '007' may be meant as a text.
            0 => Ok(match parse_i64(raw) {
                Some(n) if n.to_string().as_bytes() == raw => Value::Int(n),
                _ => Value::Text(s),
            }),
            // These have a form of their own, in which they are compared.
            114 | 1083 | 1186 | 1266 | 2950 | 3802 => typed(Value::Text(s), oid),
            24 | 26 | 2205 | 2206 | 4089 => Ok(parse_i64(raw).map_or(Value::Text(s), Value::Int)),
            _ => match array_elem_oid(oid) {
                0 | 25 | 1043 => Ok(Value::Text(s)),
                elem => convert_array(Value::Text(s), elem),
            },
        };
    }
    let bad = || pg_err("22P03", "incorrect binary data format in bind parameter");
    let long = || raw.try_into().map(i64::from_be_bytes).map_err(|_| bad());
    let int = || raw.try_into().map(i32::from_be_bytes).map(i64::from).map_err(|_| bad());
    Ok(match oid {
        16 => Value::Bool(*raw.first().filter(|_| raw.len() == 1).ok_or_else(bad)? != 0),
        17 => Value::Bytes(raw.to_vec()),
        20 => Value::Int(long()?),
        23 => Value::Int(int()?),
        21 => Value::Int(i64::from(raw.try_into().map(i16::from_be_bytes).map_err(|_| bad())?)),
        700 => Value::Float(f64::from(raw.try_into().map(f32::from_be_bytes).map_err(|_| bad())?)),
        701 => Value::Float(raw.try_into().map(f64::from_be_bytes).map_err(|_| bad())?),
        1082 => {
            let d = int()?;
            Value::Date(if d == DATE_INF || d == DATE_NEG_INF { d } else { d + 10_957 })
        }
        1114 | 1184 => {
            let us = long()?;
            let us = if us == i64::MAX || us == i64::MIN { us } else { us.saturating_add(946_684_800_000_000) };
            if oid == 1114 { Value::Ts(us) } else { Value::TsTz(us) }
        }
        1700 => Value::num(&Dec::from_pg_binary(raw).ok_or_else(bad)?),
        // A UUID has 16 bytes, unless it comes as a text.
        2950 if raw.len() == 16 => {
            let mut hex = Vec::with_capacity(32);
            crate::bytes::push_hex(&mut hex, raw);
            let hex = Value::text(String::from_utf8_lossy(&hex).as_ref());
            crate::value::apply_rule(hex, crate::schema::Rule::Uuid, false)?
        }
        3802 if raw.first() == Some(&1) => typed(Value::Text(utf8(&raw[1..])?), 3802)?,
        24 | 26 | 2205 | 2206 | 4089 => {
            Value::Int(raw.try_into().map(u32::from_be_bytes).map(i64::from).map_err(|_| bad())?)
        }
        1186 if raw.len() == 16 => Value::Interval(Interval {
            us: read_u32_be(raw, 0) as i64 * (1 << 32) + i64::from(read_u32_be(raw, 4)),
            days: read_u32_be(raw, 8) as i32,
            months: read_u32_be(raw, 12) as i32,
        }),
        1083 if raw.len() == 8 => Value::text(time_text(long()?, None)),
        1266 if raw.len() == 12 => {
            let us = i64::from(read_u32_be(raw, 0)) * (1 << 32) + i64::from(read_u32_be(raw, 4));
            Value::text(time_text(us, Some(-i64::from(read_u32_be(raw, 8) as i32))))
        }
        _ if array_elem_oid(oid) != 0 => binary_array(raw, array_elem_oid(oid))?,
        _ => Value::Text(utf8(raw)?),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_of_parameters() {
        let bin = |raw: &[u8], oid| decode(raw, true, oid).map(|v| format!("{v:?}"));
        assert_eq!(bin(&7i32.to_be_bytes(), 23).unwrap(), "Int(7)");
        assert_eq!(bin(&(-7i64).to_be_bytes(), 20).unwrap(), "Int(-7)");
        assert_eq!(bin(&[1], 16).unwrap(), "Bool(true)");
        assert_eq!(bin(&0i64.to_be_bytes(), 1114).unwrap(), "Ts(946684800000000)");
        assert_eq!(bin(&[1, 2, 3], 23).unwrap_err().code, "22P03");
        let uuid = bin(&[0x11; 16], 2950).unwrap();
        assert_eq!(uuid, "Text(\"11111111-1111-1111-1111-111111111111\")");
        let mut a = Vec::new();
        for w in [1u32, 1, 23, 3, 1, 4, 5, u32::MAX, 4, 6] {
            a.extend_from_slice(&w.to_be_bytes());
        }
        assert_eq!(bin(&a, 1007).unwrap(), "Text(\"{5,NULL,6}\")");
        assert_eq!(bin(&a[..30], 1007).unwrap_err().code, "22P03");
        let text = |raw: &str, oid| decode(raw.as_bytes(), false, oid).map(|v| format!("{v:?}"));
        // `{{1,2},{3,4}}`
        let mut a = Vec::new();
        for w in [2u32, 0, 23, 2, 1, 2, 1, 4, 1, 4, 2, 4, 3, 4, 4] {
            a.extend_from_slice(&w.to_be_bytes());
        }
        assert_eq!(bin(&a, 1007).unwrap(), "Text(\"{{1,2},{3,4}}\")");
        assert_eq!(text("007", 0).unwrap(), "Text(\"007\")");
        assert_eq!(text("7", 0).unwrap(), "Int(7)");
        assert_eq!(text("7", 25).unwrap(), "Text(\"7\")");
        assert_eq!(text("x", 23).unwrap_err().code, "22P02");
        assert_eq!(text("a\0b", 25).unwrap_err().code, "22021");
    }
}
