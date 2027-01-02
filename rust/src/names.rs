//! What the names in a statement mean, and the types of expressions.

use std::sync::Arc;

use crate::ast::{BinOp, Call, Expr, InSet};
use crate::database::Database;
use crate::error::{Res, pg_err};
use crate::eval::value;
use crate::fail;
use crate::func::{Func, Kind};
use crate::hash::Map;
use crate::json;
use crate::keyset::KeySet;
use crate::objects::EnumType;
use crate::routine::Routines;
use crate::scalar::format_type;
use crate::schema::{Rule, TableSchema, TypeId, UserType, array_elem_oid, array_oid, sql_type};
use crate::table::RowExpr;
use crate::value::{Row, Value, apply_rule, array_elems, array_text, coerce, convert_array};
use crate::zone::in_utc;

/// A column of a result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutCol {
    pub name: String,
    pub oid: u32,
}

/// A column that expressions can refer to.
#[derive(Clone, Debug)]
pub struct Name {
    pub table: String,
    pub name: String,
    pub oid: u32,
}

/// The columns of a row, in their order.
#[derive(Clone, Debug, Default)]
pub struct Names {
    pub cols: Vec<Name>,
    /// Columns that several tables have in common, in the order in which `*` shows them.
    pub shared: Vec<Shared>,
    /// Names of the tables, also of those without a column here.
    pub tables: Vec<String>,
    /// Those that are functions with a single value: their names mean that value.
    pub scalars: Vec<String>,
    /// Variables of a function: the first one with a name is meant, whatever follows.
    pub nested: bool,
    /// The numbers of those that are real tables, or tables of the catalog: what `tableoid` stands for.
    pub origins: Vec<(String, u32)>,
}

/// A column of USING.
#[derive(Clone, Debug)]
pub struct Shared {
    pub name: String,
    /// What the name stands for without a table.
    pub expr: Expr,
    /// The columns of the tables that it is made of.
    pub slots: Vec<usize>,
}

impl Names {
    pub fn of_table(s: &TableSchema, alias: &str) -> Names {
        let alias = crate::schema::short_name(alias);
        let cols = s.cols.iter().map(|c| Name { table: alias.to_owned(), name: c.name.clone(), oid: c.wire_oid() });
        let origins = vec![(alias.to_owned(), crate::catalog::number::TABLE + s.id)];
        Names { cols: cols.collect(), tables: vec![alias.to_owned()], origins, ..Names::default() }
    }

    pub fn of_result(cols: &[OutCol], alias: &str) -> Names {
        let cols = cols.iter().map(|c| Name { table: alias.to_owned(), name: c.name.clone(), oid: c.oid });
        Names { cols: cols.collect(), shared: Vec::new(), tables: vec![alias.to_owned()], ..Names::default() }
    }

    pub fn len(&self) -> usize {
        self.cols.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cols.is_empty()
    }

    /// The position of a column. An exact name wins over one that differs in case.
    pub fn find(&self, table: Option<&str>, name: &str) -> Option<usize> {
        let exact = |c: &Name| c.name == name && table.is_none_or(|t| c.table == t);
        let close =
            |c: &Name| c.name.eq_ignore_ascii_case(name) && table.is_none_or(|t| c.table.eq_ignore_ascii_case(t));
        self.cols.iter().position(exact).or_else(|| self.cols.iter().position(close))
    }

    /// The same, but a name that several tables have is an error.
    fn resolve(&self, table: Option<&str>, name: &str) -> Res<Option<usize>> {
        let Some(at) = self.find(table, name) else { return Ok(None) };
        let first = &self.cols[at];
        let same = |c: &Name| c.name == first.name && table.is_none_or(|t| c.table.eq_ignore_ascii_case(t));
        if table.is_none() && !self.nested && self.cols[at + 1..].iter().any(|c| same(c) && c.table != first.table) {
            fail!("42702", "column reference \"{name}\" is ambiguous");
        }
        Ok(Some(at))
    }

    pub fn append(&mut self, other: &Names) {
        self.cols.extend_from_slice(&other.cols);
        self.tables.extend_from_slice(&other.tables);
        self.scalars.extend_from_slice(&other.scalars);
        self.origins.extend_from_slice(&other.origins);
    }

    /// The number of a table, or of the only one if none is named.
    fn origin(&self, table: Option<&str>) -> Option<u32> {
        match table {
            Some(t) => self.origins.iter().find(|o| o.0.eq_ignore_ascii_case(t)).map(|o| o.1),
            None => self.origins.first().filter(|_| self.origins.len() == 1).map(|o| o.1),
        }
    }

    fn oid(&self, slot: usize) -> u32 {
        self.cols.get(slot).map_or(0, |c| c.oid)
    }
}

/// The values of `$1` and so on, and when the transaction began.
#[derive(Clone, Debug, Default)]
pub struct Params {
    pub values: Vec<Value>,
    /// Microseconds since 1970: the value of `now()`.
    pub now: i64,
    /// Types as far as they are known, while there are no values yet.
    pub types: Vec<u32>,
    /// The types made of labels, by their OIDs.
    pub enums: Arc<Map<u32, Arc<EnumType>>>,
    /// The functions that somebody made, and the schemas in which they are looked for if that is not only `public`.
    pub routines: Arc<Routines>,
    pub path: Option<Vec<String>>,
    /// Variables of the function in which the statement stands.
    pub vars: Option<Arc<Outer>>,
    /// They win over columns with the same name.
    pub vars_first: bool,
    /// A literal beside the value of an enum has to be one of its labels. Definitions that are there already may be older
    /// than this rule.
    pub labels: bool,
}

impl Params {
    /// The fields of a record in a function: name, type and value of each.
    pub fn fields(&self, record: &str) -> Vec<(String, u32, Value)> {
        let Some(v) = &self.vars else { return Vec::new() };
        let all = v.names.cols.iter().zip(&v.row).filter(|(c, _)| c.table == record);
        all.map(|(c, v)| (c.name.clone(), c.oid, v.clone())).collect()
    }

    /// What a statement can use beside values.
    pub fn of(s: &crate::session::Session) -> Params {
        let routines = s.db.routines();
        let plain = routines.is_empty() || s.has_plain_names();
        let path = (!plain).then(|| s.places().map(str::to_owned).collect());
        Params { enums: s.db.enums(), routines, path, labels: true, ..Params::default() }
    }
}

/// The row of the enclosing query, for a subquery that refers to it.
#[derive(Clone, Debug, Default)]
pub struct Outer {
    pub names: Arc<Names>,
    pub row: Row,
}

/// What names mean in one SELECT.
pub struct Scope<'a> {
    pub names: Names,
    /// The catalog of PostgreSQL is only there in part: columns it lacks are NULL.
    pub lenient: bool,
    pub outer: &'a Outer,
    pub params: &'a Params,
}

/// A column of the catalog that is used like a function.
fn session_value(name: &str, now: i64) -> Option<Value> {
    Some(match name {
        "current_timestamp" => Value::TsTz(now),
        "localtimestamp" => coerce(Value::TsTz(now), TypeId::Timestamp).ok()?,
        "current_date" => coerce(Value::TsTz(now), TypeId::Date).ok()?,
        "current_time" => apply_rule(Value::TsTz(now), Rule::TimeTz, true).ok()?,
        "localtime" => apply_rule(Value::TsTz(now), Rule::Time, true).ok()?,
        _ => return None,
    })
}

impl Outer {
    /// The value behind a name, with its type.
    fn given(&self, table: Option<&str>, name: &str) -> Option<Expr> {
        let i = self.names.find(table, name)?;
        let v = self.row.get(i)?;
        let lit = Expr::Lit(v.clone());
        // The value alone does not show every type.
        Some(match self.names.oid(i) {
            1186 => Expr::Declare { expr: Box::new(lit), rule: Rule::Interval },
            oid if matches!(v, Value::Text(_) | Value::Null) && !matches!(oid, 0 | 25) => {
                Expr::AsArray { expr: Box::new(lit), oid }
            }
            _ => lit,
        })
    }
}

impl Scope<'_> {
    /// Replace names by positions in the row, and the time by its value; with `values` also parameters.
    pub fn resolve(&self, e: &Expr, values: bool) -> Res<Expr> {
        let mut e = e.clone();
        e.replace(&mut |x| {
            Ok(match x {
                Expr::Col { table, name } => Some(self.column(table.as_deref(), name)?),
                Expr::Param(i) if values => match self.params.values.get(*i) {
                    Some(v) => Some(Expr::Lit(v.clone())),
                    None => fail!("42P02", "there is no parameter ${}", i + 1),
                },
                Expr::Param(i) => match self.params.types.get(*i) {
                    Some(oid) if *oid != 0 => Some(Expr::AsArray { expr: Box::new(Expr::Param(*i)), oid: *oid }),
                    _ => None,
                },
                Expr::Call(c) if c.func == Func::Now => Some(Expr::Lit(Value::TsTz(self.params.now))),
                Expr::Call(c) if c.func == Func::Field && matches!(c.args[0], Expr::Param(_)) => {
                    Some(field_of(c, self.params)?)
                }
                _ => None,
            })
        })?;
        typed_operators(&mut e, &self.names, self.params, 0)?;
        Ok(e)
    }

    /// A column as a value of its type. Columns keep intervals as text.
    pub fn slot(&self, i: usize) -> Expr {
        match self.names.oid(i) {
            1186 => Expr::Declare { expr: Box::new(Expr::Slot(i)), rule: Rule::Interval },
            _ => Expr::Slot(i),
        }
    }

    /// The row of a table, if `name` is one.
    fn whole_row(&self, name: &str) -> Option<Expr> {
        let of = |names: &Names, value: &dyn Fn(usize) -> Expr| {
            let table = names.tables.iter().find(|t| t.eq_ignore_ascii_case(name))?;
            let own = |c: &Name| c.table == *table && c.name != crate::dml::CTID;
            let all = || names.cols.iter().enumerate().filter(|(_, c)| own(c));
            if names.scalars.contains(table) {
                return all().next().map(|(i, _)| value(i));
            }
            let list = |f: &dyn Fn(&Name) -> String| {
                let each: Vec<String> = all().map(|(_, c)| f(c)).collect();
                Expr::Lit(Value::text(array_text(each.iter().map(|s| Some(s.as_str())))))
            };
            let mut args = vec![list(&|c| c.name.clone()), list(&|c| c.oid.to_string())];
            args.extend(all().map(|(i, _)| value(i)));
            Some(Expr::call(Func::RowText, name, args))
        };
        let given = |o: &Outer| of(&o.names, &|i| Expr::Lit(o.row.get(i).cloned().unwrap_or_default()));
        of(&self.names, &|i| self.slot(i))
            .or_else(|| given(self.outer))
            .or_else(|| self.params.vars.as_ref().and_then(|v| given(v)))
    }

    fn column(&self, table: Option<&str>, name: &str) -> Res<Expr> {
        if table.is_none()
            && let Some(s) = self.names.shared.iter().find(|s| s.name.eq_ignore_ascii_case(name))
        {
            let another = |(i, c): (usize, &Name)| c.name.eq_ignore_ascii_case(name) && !s.slots.contains(&i);
            if self.names.cols.iter().enumerate().any(another) {
                fail!("42702", "column reference \"{name}\" is ambiguous");
            }
            return Ok(s.expr.clone());
        }
        if let (Some(t), "*") = (table, name) {
            // `NEW.*` in an expression is the whole row.
            return match self.whole_row(t) {
                Some(row) => Ok(row),
                None => fail!("42P01", "missing FROM-clause entry for table \"{t}\""),
            };
        }
        if self.params.vars_first
            && let Some(e) = self.params.vars.as_ref().and_then(|v| v.given(table, name))
        {
            return Ok(e);
        }
        if let Some(i) = self.names.resolve(table, name)? {
            return Ok(self.slot(i));
        }
        if name.eq_ignore_ascii_case("tableoid")
            && let Some(oid) = self.names.origin(table).or_else(|| self.outer.names.origin(table))
        {
            return Ok(Expr::AsArray { expr: Box::new(Expr::int(oid.into())), oid: 26 });
        }
        if let Some(e) = self.outer.given(table, name) {
            return Ok(e);
        }
        if let Some(e) = self.params.vars.as_ref().and_then(|v| v.given(table, name)) {
            return Ok(e);
        }
        if let Some(v) = table.is_none().then(|| session_value(&name.to_ascii_lowercase(), self.params.now)).flatten() {
            return Ok(Expr::Lit(v));
        }
        if self.lenient {
            // It can still belong to an enclosing query, unless there is none or the table is one of ours.
            let ours = !self.outer.names.is_empty()
                || table.is_some_and(|t| self.names.cols.iter().any(|c| c.table.eq_ignore_ascii_case(t)));
            let keep = || Expr::Col { table: table.map(str::to_owned), name: name.to_owned() };
            return Ok(if ours { Expr::Lit(Value::Null) } else { keep() });
        }
        if let Some(row) = table.is_none().then(|| self.whole_row(name)).flatten() {
            return Ok(row);
        }
        match table {
            Some(t) if !self.names.tables.iter().chain(&self.outer.names.tables).any(|n| n.eq_ignore_ascii_case(t)) => {
                fail!("42P01", "missing FROM-clause entry for table \"{t}\"")
            }
            Some(t) => fail!("42703", "column {t}.{name} does not exist"),
            // In a function, its arguments are columns that are called so.
            None if name.starts_with('$') => fail!("42P02", "there is no parameter {name}"),
            None => fail!("42703", "column \"{name}\" does not exist"),
        }
    }

    /// Resolve everything, calculate constants, and give literals the type of the column beside them.
    pub fn bind(&self, e: &Expr) -> Res<Expr> {
        let mut e = self.resolve(e, true)?;
        // The expression shows its type, a value only its kind.
        e.replace(&mut |x| {
            Ok(match x {
                Expr::Call(c)
                    if c.func == Func::PgTypeof
                        && matches!(c.args.as_slice(), [Expr::Lit(Value::Text(_) | Value::Null)]) =>
                {
                    Some(Expr::Lit(Value::text("unknown")))
                }
                Expr::Call(c) if c.func == Func::PgTypeof => match c.args.first().map(|a| expr_type(a, &self.names)) {
                    None | Some(0) => None,
                    Some(oid) => Some(Expr::Lit(Value::text(format_type(oid.into(), -1)))),
                },
                _ => None,
            })
        })?;
        // An error such as 1/0 is reported when, and if, the value is needed.
        e.replace(&mut |x| {
            Ok(if matches!(x, Expr::Lit(_)) || !is_constant(x) { None } else { value(x, &[]).ok().map(Expr::Lit) })
        })?;
        e.replace(&mut |x| self.type_literals(x))?;
        Ok(e)
    }

    /// Literals beside a column take the type of the column once, and not again for every row.
    fn type_literals(&self, e: &Expr) -> Res<Option<Expr>> {
        Ok(Some(match e {
            Expr::Bin {
                op: op @ (BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge),
                left,
                right,
            } => match (&**left, &**right) {
                (Expr::Slot(i), Expr::Lit(Value::Text(_))) => Expr::bin(*op, Expr::Slot(*i), self.typed(*i, right)),
                (Expr::Lit(Value::Text(_)), Expr::Slot(i)) => Expr::bin(*op, self.typed(*i, left), Expr::Slot(*i)),
                _ => return Ok(None),
            },
            Expr::Between { parts, negated } => match &**parts {
                [Expr::Slot(i), lo, hi] => {
                    let parts = [Expr::Slot(*i), self.typed(*i, lo), self.typed(*i, hi)];
                    Expr::Between { parts: Box::new(parts), negated: *negated }
                }
                _ => return Ok(None),
            },
            Expr::InList { expr, items, negated } => {
                let mut vals = Vec::with_capacity(items.len());
                for i in items {
                    match if let Expr::Slot(s) = &**expr { self.typed(*s, i) } else { i.clone() } {
                        Expr::Lit(v) => vals.push(v),
                        _ => return Ok(None),
                    }
                }
                let mut inner = (**expr).clone();
                inner.replace(&mut |x| self.type_literals(x))?;
                set_of(inner, vals, *negated)
            }
            // `column = ANY (array)` is a set as well, and can use an index.
            Expr::CmpAny { op: BinOp::Eq, expr, array } => match (&**expr, &**array) {
                (Expr::Slot(i), Expr::Lit(Value::Text(raw))) => {
                    let Some(elems) = array_elems(raw.as_str()) else { return Ok(None) };
                    let mut vals = Vec::with_capacity(elems.len());
                    for x in elems {
                        match x.map(|x| self.typed(*i, &Expr::Lit(Value::Text(x)))) {
                            Some(Expr::Lit(v)) => vals.push(v),
                            _ => vals.push(Value::Null),
                        }
                    }
                    set_of(Expr::Slot(*i), vals, false)
                }
                _ => return Ok(None),
            },
            _ => return Ok(None),
        }))
    }

    /// A text literal as a value of the type of a column, if it can be read as one.
    fn typed(&self, slot: usize, e: &Expr) -> Expr {
        let Expr::Lit(Value::Text(s)) = e else { return e.clone() };
        let ty = match self.names.oid(slot) {
            20 | 21 | 23 => TypeId::Int8,
            700 | 701 => TypeId::Float8,
            1082 => TypeId::Date,
            1114 => TypeId::Timestamp,
            1184 => TypeId::Timestamptz,
            1700 => TypeId::Numeric,
            3802 => return json::canon(s.as_str()).map_or(e.clone(), |c| Expr::Lit(Value::text(c))),
            oid @ (2950 | 1083 | 1266) => {
                let rule = match oid {
                    2950 => Rule::Uuid,
                    1083 => Rule::Time,
                    _ => Rule::TimeTz,
                };
                return apply_rule(Value::Text(s.clone()), rule, false).map_or(e.clone(), Expr::Lit);
            }
            oid => {
                let elem = array_elem_oid(oid);
                if elem == 0 {
                    return e.clone();
                }
                return convert_array(Value::Text(s.clone()), elem).map_or(e.clone(), Expr::Lit);
            }
        };
        coerce(Value::Text(s.clone()), ty).map_or(e.clone(), Expr::Lit)
    }
}

/// `expr IN (vals)`
fn set_of(expr: Expr, vals: Vec<Value>, negated: bool) -> Expr {
    let mut set = KeySet::default();
    let has_null = vals.iter().any(Value::is_null);
    vals.into_iter().filter(|v| !v.is_null()).for_each(|v| set.add(vec![v]));
    Expr::InSet(Box::new(InSet { exprs: vec![expr], set: Arc::new(set), has_null, negated, exact: false }))
}

/// Nothing but literals and operators: the value is the same for every row.
fn is_constant(e: &Expr) -> bool {
    let plain = |x: &Expr| {
        matches!(x, Expr::Lit(_) | Expr::Bin { .. } | Expr::Neg(_) | Expr::Not(_) | Expr::Cast { .. })
            || matches!(x, Expr::IsNull { .. } | Expr::Between { .. } | Expr::Declare { .. } | Expr::User { .. })
            || matches!(x, Expr::AsArray { expr, .. } if !matches!(**expr, Expr::Param(_)))
    };
    !e.any(|x| !plain(x))
}

/// Types whose values are numbers that are shown as names: `regclass` and its relatives.
pub fn is_reg(oid: u32) -> bool {
    matches!(oid, 24 | 2202..=2206 | 4089)
}

/// Functions that make a text of whatever they get.
fn reads_texts(f: Func) -> bool {
    use Func::*;
    matches!(
        f,
        Format | Concat | ConcatWs | QuoteIdent | QuoteLiteral | Replace | Lower | Upper | Length | Left | Right
    ) || matches!(f, Substr | Substring | SplitPart | Btrim | StringAgg | ToJson | RegexpReplace | Strpos | StartsWith)
}

/// Types of time without a kind of value of their own.
fn is_time(oid: u32) -> bool {
    matches!(oid, 1083 | 1266)
}

fn is_json(oid: u32) -> bool {
    matches!(oid, 114 | 3802)
}

fn number(oid: u32) -> Expr {
    Expr::int(i64::from(oid))
}

/// A value as JSON. What is JSON already stays as it is.
fn to_json(e: &Expr, names: &Names) -> Expr {
    if let Expr::Call(c) = e
        && c.func == Func::RowText
    {
        return Expr::AsArray { expr: Box::new(Expr::call(Func::ToJson, "row", c.args.clone())), oid: 114 };
    }
    let oid = expr_type(e, names);
    if is_json(oid) && !matches!(e, Expr::Lit(Value::Null)) {
        return Expr::call(Func::ToJson, "json", vec![e.clone(), number(oid)]);
    }
    Expr::call(Func::ToJson, "to_json", vec![e.clone(), number(oid)])
}

/// The place of a label in its type, which decides about the order.
fn place(e: &Expr, t: &EnumType) -> Expr {
    let labels = array_text(t.labels.iter().map(|l| Some(l.as_str())));
    Expr::call(Func::EnumPlace, "", vec![e.clone(), Expr::Lit(Value::text(labels))])
}

/// What to sort by: for labels their places, and then true.
pub fn in_order(e: Expr, names: &Names, enums: &Map<u32, Arc<EnumType>>) -> (Expr, bool) {
    if enums.is_empty() {
        return (e, false);
    }
    match enums.get(&expr_type(&e, names)) {
        Some(t) => (place(&e, t), true),
        None => (e, false),
    }
}

/// Operators and functions whose meaning depends on the types of their operands.
/// The type of an argument for a message.
fn shown_type(e: &Expr, names: &Names) -> String {
    match expr_type(e, names) {
        _ if matches!(e, Expr::Lit(Value::Text(_))) => "unknown".to_owned(),
        0 => "unknown".to_owned(),
        oid => format_type(oid.into(), -1),
    }
}

/// `(row).name`
fn field_of(c: &Call, params: &Params) -> Res<Expr> {
    let name = &c.name;
    let missing = || pg_err("42703", format!("column \"{name}\" not found in data type record"));
    let of = match &c.args[0] {
        Expr::AsArray { expr, oid: 2249 } => &**expr,
        e => e,
    };
    match of {
        Expr::Param(i) => {
            let found = params.vars.as_ref().and_then(|v| v.given(Some(&format!("${}", i + 1)), name));
            found.ok_or_else(missing)
        }
        Expr::Call(r) if r.func == Func::RowText => {
            let (Some(Expr::Lit(all)), Some(Expr::Lit(types))) = (r.args.first(), r.args.get(1)) else {
                return Err(missing());
            };
            let (all, types) = (crate::scalar::elems(all)?, crate::scalar::elems(types)?);
            let at = all.iter().flatten().position(|n| n.as_str() == name).ok_or_else(missing)?;
            let oid = types.get(at).and_then(|t| t.as_ref()?.as_str().parse().ok()).unwrap_or(0);
            let e = r.args[at + 2].clone();
            Ok(if oid == 0 { e } else { Expr::AsArray { expr: Box::new(e), oid } })
        }
        Expr::Call(r) if r.func == Func::User => {
            let id = if let Some(Expr::Lit(Value::Int(n))) = r.args.first() { *n as u32 } else { 0 };
            let Some(routine) = params.routines.by_id(id) else { return Err(missing()) };
            let crate::routine::Shape::Row(cols) = &routine.shape else { return Err(missing()) };
            let at = cols.iter().position(|c| c.name == *name).ok_or_else(missing)?;
            let args = vec![Expr::Call(r.clone()), Expr::int(at as i64), Expr::int(cols.len() as i64)];
            let (oid, ty) = (cols[at].wire_oid(), cols[at].ty);
            let part = crate::parser::cast_to(Expr::call(Func::Part, name, args), ty, "");
            Ok(Expr::AsArray { expr: Box::new(part), oid })
        }
        _ => Err(pg_err("42809", format!("column notation .{name} applied to a value that is not a composite type"))),
    }
}

/// Something that has to be true or false, such as the condition of WHERE. A literal is read as that, and anything else
/// that cannot be one is an error. Otherwise a comparison that somebody forgot would change every row.
pub fn condition(e: &mut Expr, names: &Names, what: &str) -> Res<()> {
    if is_open(e) {
        return read_as(e, 16);
    }
    match expr_type(e, names) {
        0 | 16 => Ok(()),
        oid => {
            let shown = format_type(oid.into(), -1);
            Err(pg_err("42804", format!("argument of {what} must be type boolean, not type {shown}")))
        }
    }
}

/// Types whose values can be compared with each other have the same number; 0 for those that this does not know.
fn kin(oid: u32) -> u32 {
    match oid {
        20 | 21 | 23 | 24 | 26 | 28 | 700 | 701 | 1700 | 2202..=2206 | 4089 | 4096 => 1,
        18 | 19 | 25 | 1042 | 1043 => 2,
        1082 | 1114 | 1184 => 3,
        1083 | 1266 => 4,
        16 | 17 | 1186 | 2950 => oid,
        _ => 0,
    }
}

/// There is no operator that compares a number with a text and the like. Without an error such a comparison would just
/// never be true.
pub fn comparable(op: &str, left: u32, right: u32) -> Res<()> {
    let (l, r) = (kin(left), kin(right));
    if l == r || l == 0 || r == 0 {
        return Ok(());
    }
    let shown = |oid: u32| format_type(oid.into(), -1);
    Err(pg_err("42883", format!("operator does not exist: {} {op} {}", shown(left), shown(right)))
        .hint("No operator matches the given name and argument types. You might need to add explicit type casts."))
}

/// A literal without a type.
fn is_open(e: &Expr) -> bool {
    matches!(e, Expr::Lit(Value::Text(_)))
}

/// Does a literal look different once it has been read as this type?
fn is_read(oid: u32) -> bool {
    matches!(
        oid,
        16 | 17 | 20 | 21 | 23 | 114 | 700 | 701 | 1700 | 1082 | 1083 | 1114 | 1184 | 1186 | 1266 | 2950 | 3802
    )
}

/// Read a literal without a type as one of this type.
fn read_as(e: &mut Expr, oid: u32) -> Res<()> {
    if let Expr::Lit(v @ Value::Text(_)) = e {
        let v = crate::rows::typed(std::mem::take(v), oid)?;
        let known = value_oid(&v) == oid;
        *e = Expr::Lit(v);
        if !known {
            *e = Expr::AsArray { expr: Box::new(std::mem::replace(e, Expr::Star)), oid };
        }
    }
    Ok(())
}

fn typed_operators(e: &mut Expr, names: &Names, params: &Params, depth: usize) -> Res<()> {
    let enums = &*params.enums;
    let ty = |e: &Expr| expr_type(e, names);
    let find = |oid: u32| if enums.is_empty() { None } else { enums.get(&oid) };
    let named = |e: &Expr| {
        let t = ty(e);
        if is_reg(t) { Expr::call(Func::RegName, "", vec![e.clone(), number(t)]) } else { e.clone() }
    };
    // What a list of values has in common. A literal among them is read as that.
    let in_common = |all: &[&Expr]| -> Option<u32> {
        if !all.iter().any(|e| is_open(e)) {
            return None;
        }
        Some(common_of(all.iter().map(|a| (*a, ty(a))))).filter(|oid| is_read(*oid))
    };
    let labelled = |all: &[&Expr]| -> Res<()> {
        let Some(t) = all.iter().filter(|_| params.labels).find_map(|e| find(ty(e))) else { return Ok(()) };
        all.iter().filter(|e| is_open(e)).try_for_each(|e| match e {
            Expr::Lit(v) => t.check(v.clone()).map(drop),
            _ => Ok(()),
        })
    };
    e.replace_up(&mut |x| {
        Ok(match x {
            Expr::Bin { op: op @ (BinOp::And | BinOp::Or), left, right } => {
                let what = if *op == BinOp::And { "AND" } else { "OR" };
                let (mut l, mut r) = ((**left).clone(), (**right).clone());
                condition(&mut l, names, what)?;
                condition(&mut r, names, what)?;
                if is_open(left) || is_open(right) { Some(Expr::bin(*op, l, r)) } else { None }
            }
            Expr::Not(inner) => {
                let mut e = (**inner).clone();
                condition(&mut e, names, "NOT")?;
                if is_open(inner) { Some(Expr::Not(Box::new(e))) } else { None }
            }
            Expr::InList { expr, items, negated } => {
                let all: Vec<&Expr> = std::iter::once(&**expr).chain(items).collect();
                labelled(&all)?;
                let Some(oid) = in_common(&all) else { return Ok(None) };
                let (mut expr, mut items) = (expr.clone(), items.clone());
                read_as(&mut expr, oid)?;
                items.iter_mut().try_for_each(|i| read_as(i, oid))?;
                Some(Expr::InList { expr, items, negated: *negated })
            }
            // `'t'::regclass::text` is the name, and not the number.
            Expr::Cast { expr, ty: TypeId::Text } if is_reg(ty(expr)) => Some(named(expr)),
            Expr::Bin { op, left, right } if *op == BinOp::Concat && (is_reg(ty(left)) || is_reg(ty(right))) => {
                Some(Expr::bin(*op, named(left), named(right)))
            }
            Expr::Bin { op: BinOp::Concat, left, right } => {
                let (tl, tr) = (ty(left), ty(right));
                if tl == 3802 || tr == 3802 {
                    return Ok(Some(Expr::call(Func::JsonCat, "?column?", vec![(**left).clone(), (**right).clone()])));
                }
                let (al, ar) = (array_elem_oid(tl) != 0, array_elem_oid(tr) != 0);
                let literal = |e: &Expr| matches!(e, Expr::Lit(_));
                // A literal without a type beside an array is an array, as in PostgreSQL.
                let func = match (al, ar) {
                    (false, false) => return Ok(None),
                    (true, false) if !literal(right) => Func::ArrayAppend,
                    (false, true) if !literal(left) => Func::ArrayPrepend,
                    _ => Func::ArrayCat,
                };
                Some(Expr::call(func, "?column?", vec![(**left).clone(), (**right).clone()]))
            }
            Expr::Bin { op: op @ (BinOp::Add | BinOp::Sub), left, right } => {
                let (tl, tr) = (ty(left), ty(right));
                if *op == BinOp::Sub && is_json(tl) {
                    let many = array_elem_oid(tr) != 0;
                    let args = vec![(**left).clone(), (**right).clone(), Expr::Lit(Value::Bool(many))];
                    return Ok(Some(Expr::call(Func::JsonRemove, "?column?", args)));
                }
                if !is_time(tl) && !is_time(tr) {
                    return Ok(None);
                }
                let sign = Expr::int(if *op == BinOp::Add { 1 } else { -1 });
                let args = vec![(**left).clone(), (**right).clone(), sign, number(tl), number(tr)];
                Some(Expr::call(Func::TimeMath, "?column?", args))
            }
            Expr::Bin { op: op @ (BinOp::Eq | BinOp::Ne), left, right } => {
                labelled(&[left, right])?;
                if !is_open(left) && !is_open(right) {
                    comparable(if *op == BinOp::Eq { "=" } else { "<>" }, ty(left), ty(right))?;
                }
                None
            }
            Expr::Bin { op: op @ (BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge), left, right } => {
                labelled(&[left, right])?;
                if !is_open(left) && !is_open(right) {
                    let op = match op {
                        BinOp::Lt => "<",
                        BinOp::Le => "<=",
                        BinOp::Gt => ">",
                        _ => ">=",
                    };
                    comparable(op, ty(left), ty(right))?;
                }
                let Some(t) = find(ty(left)).or(find(ty(right))) else { return Ok(None) };
                Some(Expr::bin(*op, place(left, t), place(right, t)))
            }
            // A row is NULL if everything in it is, and the opposite if nothing is.
            Expr::IsNull { expr, negated } if matches!(&**expr, Expr::Call(c) if c.func == Func::RowText) => {
                let Expr::Call(c) = &**expr else { return Ok(None) };
                let each = c.args[2..].iter().map(|e| Expr::IsNull { expr: Box::new(e.clone()), negated: *negated });
                Some(crate::parser::balanced(BinOp::And, each.collect()))
            }
            Expr::Between { parts, negated } => {
                labelled(&parts.iter().collect::<Vec<_>>())?;
                let Some(t) = parts.iter().find_map(|p| find(ty(p))) else {
                    let all: Vec<&Expr> = parts.iter().collect();
                    let Some(oid) = in_common(&all) else { return Ok(None) };
                    let mut parts = parts.clone();
                    parts.iter_mut().try_for_each(|p| read_as(p, oid))?;
                    return Ok(Some(Expr::Between { parts, negated: *negated }));
                };
                let parts = Box::new([place(&parts[0], t), place(&parts[1], t), place(&parts[2], t)]);
                Some(Expr::Between { parts, negated: *negated })
            }
            Expr::Row(items) => Some(Expr::call(Func::RowText, "row", {
                let list = |f: &dyn Fn(usize, &Expr) -> String| {
                    let all: Vec<String> = items.iter().enumerate().map(|(i, e)| f(i, e)).collect();
                    Expr::Lit(Value::text(array_text(all.iter().map(|s| Some(s.as_str())))))
                };
                let mut args = vec![list(&|i, _| format!("f{}", i + 1)), list(&|_, e| ty(e).to_string())];
                args.extend(items.iter().cloned());
                args
            })),
            Expr::Case(c) => {
                let mut new = c.clone();
                let mut changed = false;
                if c.operand.is_none() {
                    for w in &mut new.whens {
                        changed |= is_open(&w.0);
                        condition(&mut w.0, names, "CASE/WHEN")?;
                    }
                }
                let results: Vec<&Expr> = c.whens.iter().map(|w| &w.1).chain(&c.other).collect();
                if let Some(oid) = in_common(&results) {
                    changed = true;
                    for a in new.whens.iter_mut().map(|w| &mut w.1).chain(&mut new.other) {
                        read_as(a, oid)?;
                    }
                }
                changed.then_some(Expr::Case(new))
            }
            Expr::Call(c) => {
                let any = |f: &dyn Fn(u32) -> bool| c.args.iter().any(|a| f(ty(a)));
                if let Some(f) = c.more.as_ref().and_then(|m| m.filter.as_ref())
                    && !is_open(f)
                {
                    condition(&mut f.clone(), names, "FILTER")?;
                }
                let with = |func: Func, args: Vec<Expr>| {
                    let mut new = (**c).clone();
                    (new.func, new.args) = (func, args);
                    Some(Expr::Call(Box::new(new)))
                };
                match c.func {
                    Func::Unknown if !params.routines.is_empty() || !c.name.starts_with("pg_") => {
                        let Some(mut new) = params.routines.resolve(c, params, names, depth)? else {
                            let types: Vec<String> = c.args.iter().map(|a| shown_type(a, names)).collect();
                            let text = format!("function {}({}) does not exist", c.name, types.join(", "));
                            return Err(pg_err("42883", text).hint(
                                "No function matches the given name and argument types. You might need to add explicit \
                                 type casts.",
                            ));
                        };
                        // What came in its place can call others.
                        if !matches!(new, Expr::AsArray { .. }) {
                            typed_operators(&mut new, names, params, depth + 1)?;
                        }
                        Some(new)
                    }
                    Func::Field => Some(field_of(c, params)?),
                    Func::Coalesce | Func::Greatest | Func::Least | Func::Nullif | Func::ArrayLit
                        if c.args.iter().any(is_open) =>
                    {
                        let all: Vec<&Expr> = c.args.iter().collect();
                        let Some(oid) = in_common(&all) else { return Ok(None) };
                        let mut args = c.args.clone();
                        args.iter_mut().try_for_each(|a| read_as(a, oid))?;
                        with(c.func, args)
                    }
                    // `name[0]` is the first character of a name.
                    Func::ArrayElem if ty(&c.args[0]) == 19 => {
                        let at = Expr::bin(BinOp::Add, c.args[1].clone(), Expr::int(1));
                        let one = Expr::call(Func::Substr, "substr", vec![c.args[0].clone(), at, Expr::int(1)]);
                        Some(Expr::AsArray { expr: Box::new(one), oid: 18 })
                    }
                    // `array[[1, 2], [3, 4]]`, and the same with columns.
                    Func::ArrayLit if c.name != "arrays" && any(&|t| array_elem_oid(t) != 0) => {
                        Some(Expr::call(Func::ArrayLit, "arrays", c.args.clone()))
                    }
                    Func::EnumRange | Func::EnumFirst | Func::EnumLast => {
                        let Some(t) = c.args.first().and_then(|a| find(ty(a))) else {
                            fail!("42883", "function {} does not exist with these arguments", c.name);
                        };
                        let all = || t.labels.iter().map(|l| Some(l.as_str()));
                        let (v, oid) = match c.func {
                            Func::EnumFirst => (Value::text(t.labels.first().cloned().unwrap_or_default()), t.oid),
                            Func::EnumLast => (Value::text(t.labels.last().cloned().unwrap_or_default()), t.oid),
                            _ => (Value::text(array_text(all())), array_oid(t.oid)),
                        };
                        Some(Expr::AsArray { expr: Box::new(Expr::Lit(v)), oid })
                    }
                    Func::SetElem if is_json(ty(&c.args[0])) => {
                        // `doc['a']['b'] = value`
                        let path = c.args[2..].iter().map(|e| Expr::Cast { expr: Box::new(e.clone()), ty: TypeId::Text });
                        let empty = Expr::Declare { expr: Box::new(Expr::Lit(Value::text("{}"))), rule: Rule::Jsonb };
                        let doc = Expr::call(Func::Coalesce, "coalesce", vec![c.args[0].clone(), empty]);
                        let path = Expr::call(Func::ArrayLit, "array", path.collect());
                        Some(Expr::call(Func::JsonbSet, "jsonb_set", vec![doc, path, c.args[1].clone()]))
                    }
                    f if reads_texts(f) && any(&is_reg) => with(f, c.args.iter().map(named).collect()),
                    Func::Contains if any(&is_json) => with(Func::JsonContains, c.args.clone()),
                    Func::JsonBuildObject | Func::JsonBuildArray | Func::JsonValue | Func::JsonAgg | Func::JsonbAgg => {
                        let done = |a: &Expr| matches!(a, Expr::Call(x) if x.func == Func::ToJson)
                            || matches!(a, Expr::AsArray { expr, .. } if matches!(&**expr, Expr::Call(x) if x.func == Func::ToJson));
                        if c.args.iter().all(done) || c.args.iter().any(|a| matches!(a, Expr::Call(v) if v.func == Func::Variadic)) {
                            return Ok(None);
                        }
                        let keys = c.func == Func::JsonBuildObject;
                        let each = c.args.iter().enumerate().map(|(i, a)| {
                            if done(a) {
                                a.clone()
                            } else if keys && i % 2 == 0 {
                                // Names are texts, whatever type they have.
                                Expr::call(Func::ToJson, "key", vec![a.clone(), number(25)])
                            } else {
                                to_json(a, names)
                            }
                        });
                        with(c.func, each.collect())
                    }
                    Func::JsonObjectAgg | Func::JsonbObjectAgg
                        if c.args.len() == 2
                            && !matches!(&c.args[1], Expr::Call(x) if x.func == Func::ToJson)
                            && !matches!(&c.args[1], Expr::AsArray { .. }) =>
                    {
                        with(c.func, vec![c.args[0].clone(), to_json(&c.args[1], names)])
                    }
                    // `-> 'a'` and `-> 0`: a literal that is a number inside of quotes is a name.
                    Func::Min | Func::Max if c.args.len() == 1 => match find(ty(&c.args[0])) {
                        Some(t) if !matches!(&c.args[0], Expr::Call(x) if x.func == Func::EnumPlace) => {
                            let inner = with(c.func, vec![place(&c.args[0], t)]);
                            let labels = array_text(t.labels.iter().map(|l| Some(l.as_str())));
                            // Places count from 0, and the elements of an array from 1.
                            let at = Expr::bin(BinOp::Add, inner.unwrap_or(Expr::Star), Expr::int(1));
                            let at = vec![Expr::Lit(Value::text(labels)), at];
                            let label = Expr::call(Func::ArrayElem, &c.name, at);
                            Some(Expr::AsArray { expr: Box::new(label), oid: t.oid })
                        }
                        _ => None,
                    },
                    _ => None,
                }
            }
            _ => None,
        })
    })
}

/// The OID that shows the type of a value.
pub fn value_oid(v: &Value) -> u32 {
    match v {
        Value::Bool(_) => 16,
        Value::Int(_) => 20,
        Value::Float(_) => 701,
        Value::Bytes(_) => 17,
        Value::Num(_) => 1700,
        Value::Date(_) => 1082,
        Value::Ts(_) => 1114,
        Value::TsTz(_) => 1184,
        Value::Interval(_) => 1186,
        Value::Null | Value::Text(_) => 25,
    }
}

/// Small integers and floats as the type in which they are calculated.
fn wide(oid: u32) -> u32 {
    match oid {
        21 | 23 => 20,
        700 => 701,
        other => other,
    }
}

/// Type of an expression whose names are resolved; 0 if only its value shows that.
pub fn expr_type(e: &Expr, names: &Names) -> u32 {
    match e {
        Expr::Slot(i) => names.oid(*i),
        Expr::Lit(Value::Null) => 0,
        Expr::Lit(Value::Int(n)) if i32::try_from(*n).is_ok() => 23,
        Expr::Lit(v) => value_oid(v),
        Expr::Cast { ty, .. } => ty.oid(),
        Expr::Declare { expr, rule } => match rule {
            Rule::Json => 114,
            Rule::Jsonb => 3802,
            Rule::Uuid => 2950,
            Rule::Varchar(_) => 1043,
            Rule::Bpchar(_) => 1042,
            Rule::Interval => 1186,
            Rule::Time => 1083,
            Rule::TimeTz => 1266,
            Rule::None | Rule::Numeric(..) | Rule::Precision(_) => expr_type(expr, names),
        },
        Expr::AsArray { oid, .. } => *oid,
        Expr::User { expr, ty } => match &**ty {
            UserType::Enum(t) => t.oid,
            UserType::Enums(t) => array_oid(t.oid),
            UserType::Domain(_) => expr_type(expr, names),
        },
        Expr::Named { .. } => 0,
        Expr::Row(_) => 2249,
        Expr::IsNull { .. } | Expr::InList { .. } | Expr::InSet(_) | Expr::Between { .. } | Expr::Like { .. } => 16,
        Expr::Exists { .. } | Expr::InSubquery { .. } | Expr::CmpAny { .. } | Expr::Not(_) => 16,
        Expr::Neg(x) => expr_type(x, names),
        Expr::Bin { op: BinOp::Concat, left, right } => {
            if expr_type(left, names) == 17 && expr_type(right, names) == 17 { 17 } else { 25 }
        }
        Expr::Bin { op, left, right } if op.is_arithmetic() => {
            arithmetic_type(*op, expr_type(left, names), expr_type(right, names), left, right)
        }
        Expr::Bin { .. } => 16,
        Expr::Case(c) => {
            let results = c.whens.iter().map(|w| &w.1).chain(&c.other);
            common_of(results.map(|x| (x, expr_type(x, names))))
        }
        Expr::Call(c) => call_type(c, names),
        Expr::Param(_) | Expr::Default | Expr::Col { .. } | Expr::Star | Expr::Subquery(_) => 0,
    }
}

/// The type of several alternatives. A literal without a type takes that of the others.
fn common_of<'a>(all: impl Iterator<Item = (&'a Expr, u32)>) -> u32 {
    let (mut known, mut open) = (0, 0);
    for (e, t) in all {
        if matches!(e, Expr::Lit(Value::Text(_))) {
            open = t;
        } else {
            known = crate::select::common_type(known, t);
        }
    }
    if known == 0 { open } else { known }
}

fn arithmetic_type(op: BinOp, l: u32, r: u32, left: &Expr, right: &Expr) -> u32 {
    if (l, r) == (700, 700) {
        return 700;
    }
    let big = l == 20 || r == 20;
    let minus = op == BinOp::Sub;
    // A literal beside an interval or time is an interval.
    let open = |e: &Expr| matches!(e, Expr::Lit(Value::Text(_)));
    let (l, r) = match (wide(l), wide(r)) {
        (25, r) if open(left) => (if matches!(r, 1082 | 1114 | 1184) && !minus { 1186 } else { r }, r),
        (l, 25) if open(right) => (l, if matches!(l, 1082 | 1114 | 1184) { 1186 } else { l }),
        (l, r) => (l, r),
    };
    match (l, r) {
        (701, 20 | 1700 | 701) | (20 | 1700, 701) => 701,
        (1700, 20 | 1700) | (20, 1700) => 1700,
        (20, 20) if big => 20,
        (20, 20) => 23,
        (1082, 20) | (20, 1082) => 1082,
        (1082, 1082) if minus => 23,
        (1114, 1114) | (1184, 1184) | (1114, 1184) | (1184, 1114) | (1082, 1114 | 1184) | (1114 | 1184, 1082)
            if minus =>
        {
            1186
        }
        (1082 | 1114, 1186) | (1186, 1082 | 1114) => 1114,
        (1184, 1186) | (1186, 1184) => 1184,
        (1186, 1186) | (1186, 20 | 1700 | 701) | (20 | 1700 | 701, 1186) => 1186,
        _ => 0,
    }
}

fn call_type(c: &Call, names: &Names) -> u32 {
    use Func::*;
    let arg = |i: usize| c.args.get(i).map_or(0, |a| expr_type(a, names));
    if c.func.returns_rows() {
        let types: Vec<u32> = (0..c.args.len()).map(arg).collect();
        return match crate::rows::columns(c, &types, &[]).as_slice() {
            [one] => one.oid,
            _ => 2249,
        };
    }
    match c.func {
        Count | Nextval | Currval | Setval | Lastval | HashtextExtended | PgTableSize | PgDatabaseSize | NowMs
        | RowNumber | Rank | DenseRank => 20,
        // The sum of a bigint is a numeric.
        Sum => match arg(0) {
            20 => 1700,
            700 => 700,
            t => wide(t),
        },
        Avg => match wide(arg(0)) {
            0 => 0,
            701 => 701,
            1186 => 1186,
            _ => 1700,
        },
        StddevSamp | StddevPop | VarSamp | VarPop => {
            if wide(arg(0)) == 701 {
                701
            } else {
                1700
            }
        }
        PercentRank | CumeDist | Corr | CovarPop | CovarSamp => 701,
        PercentileCont
            if array_elem_oid(arg(0)) != 0
                || matches!(c.args.first(), Some(Expr::Lit(Value::Text(t))) if t.as_str().starts_with('{')) =>
        {
            1022
        }
        PercentileCont => {
            match c.more.as_ref().and_then(|m| m.order.first()).map_or(0, |o| expr_type(&o.expr, names)) {
                1186 => 1186,
                _ => 701,
            }
        }
        PercentileDisc | Mode => c.more.as_ref().and_then(|m| m.order.first()).map_or(0, |o| expr_type(&o.expr, names)),
        Ntile => 23,
        SetElem => arg(0),
        SubstringSimilar => 25,
        Periods
        | BoolAnd
        | BoolOr
        | Contains
        | PgTryAdvisoryXactLock
        | StartsWith
        | EndsWith
        | PgIsVisible
        | HasPrivilege => 16,
        PgIsInRecovery | PgCancelBackend | PgTerminateBackend | PgPromote | PgReloadConf | PgTryAdvisoryLock => 16,
        PgAdvisoryUnlock | Overlaps | JsonHasKey | JsonHasAny | JsonHasAll | JsonContains | SimilarTo | RegexpLike => {
            16
        }
        IsNormalized | IsFinite | PgRelationIsPublishable => 16,
        ArrayAgg => match arg(0) {
            0 => 1009,
            t => array_oid(t),
        },
        // All elements have one type; a literal takes that of the others.
        ArrayLit => match common_of(c.args.iter().map(|a| (a, expr_type(a, names)))) {
            0 => 1009,
            t if array_elem_oid(t) != 0 => t,
            t => array_oid(t),
        },
        ArrayCat | ArrayAppend | ArrayRemove | ArrayReplace | TrimArray | ArraySlice => {
            if array_elem_oid(arg(0)) != 0 {
                arg(0)
            } else {
                arg(1)
            }
        }
        ArrayPrepend => arg(1),
        ArrayFill => array_oid(arg(0)),
        ArrayElem => match arg(0) {
            // `int2vector`
            22 => 21,
            30 => 26,
            a => match array_elem_oid(a) {
                0 => 25,
                t => t,
            },
        },
        StringToArray | RegexpSplitToArray | RegexpMatch => 1009,
        ArrayPositions | PgBlockingPids => 1007,
        InetServerPort | PgCharToEncoding => 23,
        PgMyTempSchema => 26,
        PgNothing | PgTablespaceLocation | Getdatabaseencoding => 25,
        TxidCurrent => 20,
        Hashtext | Cardinality | ArrayLower | ArrayUpper | ArrayLength | ArrayNdims | ArrayPosition | PgBackendPid
        | Length | OctetLength | BitLength | Strpos | Ascii | JsonArrayLength | RegexpCount | RegexpInstr | Scale
        | MinScale | WidthBucket | PgColumnSize | Grouping => 23,
        PgAdvisoryXactLock | PgAdvisoryLock | PgAdvisoryUnlockAll | PgNotify | PgSleep => 2278,
        Power | Sqrt | Cbrt | Exp | Ln | Log | Log10 => {
            // PostgreSQL has these for numeric as well; bloodpg calculates in float8.
            701
        }
        Sin | Cos | Tan | Asin | Acos | Atan | Atan2 | Pi | DatePart | Random | Cot | Sinh | Cosh | Tanh | Degrees
        | Radians => 701,
        Extract | Div | Factorial | TrimScale | ToNumber | PgWalLsnDiff => 1700,
        Round | Trunc | Floor | Ceil | Sign => match wide(arg(0)) {
            701 => 701,
            0 => 0,
            _ => 1700,
        },
        DateTrunc | DateBin => match arg(1) {
            1114 => 1114,
            1186 => 1186,
            _ => 1184,
        },
        Timezone => match arg(1) {
            1184 | 1082 => 1114,
            1266 | 1083 => 1266,
            _ => 1184,
        },
        Now
        | ClockTimestamp
        | StatementTimestamp
        | ToTimestamp
        | MakeTimestamptz
        | PgPostmasterStartTime
        | PgStatStatementsReset
        | PgLastXactReplayTimestamp => 1184,
        MakeTimestamp => 1114,
        MakeDate | ToDate => 1082,
        MakeTime => 1083,
        Age | MakeInterval | JustifyDays | JustifyHours | JustifyInterval => 1186,
        TimeMath => {
            let number = |i: usize| match c.args.get(i) {
                Some(Expr::Lit(Value::Int(n))) => *n as u32,
                _ => 0,
            };
            match (number(3), number(4)) {
                (1083 | 1266, 1083 | 1266) => 1186,
                (1082, _) | (_, 1082) => 1114,
                (a @ (1083 | 1266), _) | (_, a) => a,
            }
        }
        Coalesce | Greatest | Least => common_of(c.args.iter().map(|a| (a, expr_type(a, names)))),
        Mod => arithmetic_type(BinOp::Mod, arg(0), arg(1), c.args.first().unwrap_or(&Expr::Star), &Expr::Star),
        Min | Max | Nullif | Abs | Gcd | Lcm | BitAnd | BitOr | BitXor | BitNot | ShiftLeft | ShiftRight
        | BitAndAgg | BitOrAgg | BitXorAgg | AnyValue | Lag | Lead | FirstValue | LastValue | NthValue => arg(0),
        JsonGet | JsonPath => match arg(0) {
            114 => 114,
            _ => 3802,
        },
        JsonCat | JsonRemove | JsonRemovePath | JsonbAgg | JsonbObjectAgg | JsonbSet | JsonbInsert => 3802,
        JsonAgg | JsonObjectAgg | ToJson => 114,
        JsonBuildObject | JsonBuildArray | JsonValue | JsonStripNulls | JsonObject => {
            if c.name.starts_with("jsonb") || c.name == "to_jsonb" { 3802 } else { 114 }
        }
        StringAgg => {
            if arg(0) == 17 {
                17
            } else {
                25
            }
        }
        Regclass | ToRegclass => 2205,
        Regtype | ToRegtype => 2206,
        Regproc => {
            if c.name == "regprocedure" {
                2202
            } else {
                24
            }
        }
        Regoper => {
            if c.name == "regoper" {
                2203
            } else {
                2204
            }
        }
        PgTriggerDepth => 23,
        PgGetFunctiondef
        | PgGetFunctionArguments
        | PgGetFunctionIdentityArguments
        | PgGetFunctionResult
        | PgGetTriggerdef => 25,
        Regnamespace | ToRegnamespace => 4089,
        RegName => 25,
        Decode | Sha224 | Sha256 | Sha384 | Sha512 | Digest | ConvertTo | GenRandomBytes => 17,
        JsonText | JsonPathText | JsonTypeof | Chr | ToHex | QuoteIdent | QuoteLiteral | QuoteNullable | Lower
        | Upper | Btrim | Ltrim | Rtrim | Substr | Substring | Replace | Left | Right | Lpad | Rpad | Concat
        | ConcatWs | Md5 | Initcap | Reverse | Repeat | SplitPart | Version | ArrayToString | FormatType | PgTypeof
        | CurrentSetting | Translate | Format | Overlay | RegexpReplace | RegexpSubstr | Encode | ConvertFrom
        | ToChar | LikeEscape | ArrayDims | JsonbPretty | PgGetSerialSequence | PgGetViewdef | ObjDescription
        | ColDescription | PgGetIndexdef | PgGetConstraintdef | PgGetExpr | PgSizePretty | SetConfig
        | PgCurrentWalLsn | PgLastWalReceiveLsn | PgEncodingToChar => 25,
        CurrentDatabase | CurrentUser | CurrentSchema | PgGetUserbyid => 19,
        CurrentSchemas => 1003,
        GenRandomUuid => 2950,
        RowText => 2249,
        EnumPlace => 23,
        _ => 0,
    }
}

/// The name that PostgreSQL gives a result column without an alias.
pub fn label(e: &Expr) -> &str {
    let named =
        |inner: &'_ Expr, ty: &'static str| -> Option<&'static str> { (label(inner) == "?column?").then_some(ty) };
    match e {
        Expr::Col { name, .. } => name,
        Expr::Cast { expr, ty } => named(expr, ty.name()).unwrap_or_else(|| label(expr)),
        Expr::Declare { expr, rule } => {
            let bare = if let Expr::Cast { expr, .. } = &**expr { expr } else { expr };
            let ty = match rule {
                Rule::Json => "json",
                Rule::Jsonb => "jsonb",
                Rule::Uuid => "uuid",
                Rule::Varchar(_) => "varchar",
                Rule::Bpchar(_) => "bpchar",
                Rule::Interval => "interval",
                Rule::Time => "time",
                Rule::TimeTz => "timetz",
                Rule::None | Rule::Numeric(..) | Rule::Precision(_) => return label(expr),
            };
            named(bare, ty).unwrap_or_else(|| label(bare))
        }
        Expr::AsArray { expr, oid } => {
            let bare = if let Expr::Cast { expr, .. } = &**expr { expr } else { expr };
            let array = sql_type(array_elem_oid(*oid));
            let ty = array.or(sql_type(*oid)).map_or("text", |t| t.name);
            named(bare, ty).unwrap_or_else(|| label(bare))
        }
        Expr::Named { expr, decl } if label(expr) == "?column?" => {
            let name = decl.rsplit('.').next().unwrap_or(decl).trim_matches('"');
            name.strip_suffix("[]").unwrap_or(name)
        }
        Expr::Named { expr, .. } | Expr::User { expr, .. } => label(expr),
        Expr::Call(c) if c.name.is_empty() => "?column?",
        Expr::Call(c) if c.func == Func::ArrayElem => c.args.first().map_or("?column?", label),
        Expr::Call(c) if c.func == Func::ArraySlice => c.args.first().map_or("?column?", label),
        Expr::Call(c) => &c.name,
        Expr::Row(_) => "row",
        Expr::Exists { .. } => "exists",
        Expr::Case(c) => match c.other.as_ref().map(label) {
            Some(name) if name != "?column?" && matches!(c.other, Some(Expr::Col { .. } | Expr::Call(_))) => name,
            _ => "case",
        },
        Expr::Subquery(q) => match (q.names.first(), q.items.first()) {
            (Some(n), _) => n,
            (_, Some(crate::ast::SelectItem::Expr { alias: Some(a), .. })) => a,
            (_, Some(crate::ast::SelectItem::Expr { expr, .. })) => label(expr),
            _ => "?column?",
        },
        _ => "?column?",
    }
}

/// Is this a value that only the session can give? Such expressions are not calculated by other threads.
pub fn needs_session(e: &Expr) -> bool {
    e.any(|x| match x {
        Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. } => true,
        Expr::Call(c) => c.func.kind() == Kind::Live,
        _ => false,
    })
}

/// An expression about the columns of a table and nothing else: a CHECK, the condition of an index, or a generated
/// column.
pub fn row_expr(db: &Database, text: &str, table: &TableSchema) -> Res<RowExpr> {
    let mut e = crate::parser::parse_expr(text)?;
    crate::expand::expr(db, &mut e)?;
    let wrong = |x: &Expr| match x {
        Expr::Call(c) => {
            let kind = c.func.kind();
            c.func == Func::Now
                || matches!(kind, Kind::Aggregate | Kind::Window | Kind::Rows)
                || kind == Kind::Live && c.func != Func::Unknown
        }
        Expr::Param(_) | Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. } => true,
        _ => false,
    };
    let refused = || pg_err("0A000", "subqueries, aggregates and functions that are not immutable cannot be used here");
    if e.any(wrong) {
        return Err(refused());
    }
    let outer = Outer::default();
    let params = Params { enums: db.enums(), routines: db.routines(), ..Params::default() };
    // `VALUE` is what a domain checks.
    let scope = Scope { names: Names::of_table(table, &table.name), lenient: false, outer: &outer, params: &params };
    let e = scope.bind(&e)?;
    if e.any(wrong) {
        // Functions in SQL that only calculate something have become what they calculate.
        let hint = "bloodpg needs a function in SQL here whose body is a single expression: SELECT ...";
        return Err(if e.any(|x| matches!(x, Expr::Call(c) if c.func == Func::User)) {
            pg_err("0A000", "this function cannot be used in a constraint, index or generated column").hint(hint)
        } else {
            refused()
        });
    }
    let mut cols = Vec::new();
    e.walk(&mut |x| {
        if let Expr::Slot(c) = x
            && !cols.contains(c)
        {
            cols.push(*c);
        }
    });
    Ok((Arc::new(e), cols))
}

/// The functions that somebody has made and that a stored text means, by their numbers. It can use columns in `names`.
pub fn functions_of(db: &Database, text: &str, names: Names) -> Res<Vec<u32>> {
    let mut e = crate::parser::parse_expr(text)?;
    crate::expand::expr(db, &mut e)?;
    let outer = Outer::default();
    let params = Params { enums: db.enums(), routines: db.routines(), ..Params::default() };
    let scope = Scope { names, lenient: false, outer: &outer, params: &params };
    let (bound, all) = crate::routine::meant_by(|| scope.bind(&e));
    bound.map(|_| all)
}

/// The condition of a partial index as a test for rows, and the columns it reads.
pub fn index_condition(db: &Database, text: &str, table: &TableSchema) -> Res<(crate::table::Covers, Vec<usize>)> {
    let (e, cols) = row_expr(db, text, table)?;
    // Whoever cannot calculate the condition has to assume that it is met.
    let met = move |row: &[Value]| in_utc(|| value(&e, row)).map_or(true, |v| v.as_bool().unwrap_or(false));
    Ok((Arc::new(met), cols))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse_expr;
    use crate::schema::ColDef;

    fn names() -> Names {
        let mut j = ColDef::new("doc", TypeId::Text);
        j.set_decl("jsonb");
        let mut a = ColDef::new("tags", TypeId::Text);
        a.set_decl("text[]");
        let cols = vec![
            ColDef::new("id", TypeId::Int4),
            ColDef::new("at", TypeId::Date),
            ColDef::new("name", TypeId::Text),
            j,
            a,
            ColDef::new("big", TypeId::Int8),
        ];
        let t = TableSchema::new(1, "t", cols, None);
        let mut n = Names::of_table(&t, "t");
        n.append(&Names::of_result(
            &[OutCol { name: "id".into(), oid: 20 }, OutCol { name: "x".into(), oid: 701 }],
            "u",
        ));
        n
    }

    fn bind(sql: &str) -> Res<Expr> {
        let outer = Outer {
            names: Arc::new(Names::of_result(&[OutCol { name: "o".into(), oid: 23 }], "out")),
            row: vec![Value::Int(7)],
        };
        let params = Params { values: vec![Value::Int(42)], now: 1_000_000, ..Params::default() };
        Scope { names: names(), lenient: false, outer: &outer, params: &params }.bind(&parse_expr(sql)?)
    }

    #[test]
    fn names_become_positions() {
        let show = |sql: &str| format!("{:?}", bind(sql).unwrap());
        assert_eq!(show("u.id"), "Slot(6)");
        assert_eq!(show("NAME"), "Slot(2)");
        assert_eq!(show("out.o + $1"), "Lit(Int(49))");
        assert_eq!(show("now()"), "Lit(TsTz(1000000))");
        assert!(show("at = '2024-01-01'").contains("Date(19723)"));
        assert!(show("at in ('2024-01-01', null)").contains("has_null: true"));
        assert!(show("t.id = any('{1,2}')").starts_with("InSet"));
        assert!(show("doc = '{\"b\":1,  \"a\":2}'").contains("{\\\"a\\\": 2, \\\"b\\\": 1}"));
        assert!(show("1/0").starts_with("Bin"));
        for (sql, code) in [("id", "42702"), ("nope", "42703"), ("t.nope", "42703"), ("v.id", "42P01"), ("$2", "42P02")]
        {
            assert_eq!(bind(sql).unwrap_err().code, code, "{sql}");
        }
    }

    #[test]
    fn types() {
        for (sql, oid) in [
            ("t.id + 1", 23),
            ("t.id + big", 20),
            ("sum(t.id)", 20),
            ("sum(big)", 1700),
            ("avg(t.id)", 1700),
            ("sum(x)", 701),
            ("t.id * 1.5", 1700),
            ("x / 2", 701),
            ("name || 'x'", 25),
            ("tags || name", 1009),
            ("tags || 'x'", 1009),
            ("tags[1]", 25),
            ("doc", 3802),
            ("doc -> 'a'", 3802),
            ("doc ->> 'a'", 25),
            ("case when true then null else at end", 1082),
            ("coalesce(null, t.id)", 23),
            ("t.id is null", 16),
            ("null", 0),
            ("'1'::numeric(5,2)", 1700),
            ("date_trunc('day', at)", 1184),
        ] {
            assert_eq!(expr_type(&bind(sql).unwrap(), &names()), oid, "{sql}");
        }
        assert!(format!("{:?}", bind("doc || doc").unwrap()).contains("JsonCat"));
    }

    /// PostgreSQL has these with a boolean result. Whoever used one as a condition would get an error for another type.
    #[test]
    fn functions_that_can_be_conditions() {
        let all = "bool_and bool_or every has_any_column_privilege has_column_privilege has_database_privilege \
                   has_function_privilege has_schema_privilege has_sequence_privilege has_table_privilege \
                   has_type_privilege is_normalized isfinite jsonb_contains jsonb_exists jsonb_exists_all \
                   jsonb_exists_any pg_advisory_unlock pg_cancel_backend pg_collation_is_visible \
                   pg_function_is_visible pg_has_role pg_is_in_recovery pg_promote pg_relation_is_publishable \
                   pg_reload_conf pg_table_is_visible pg_terminate_backend pg_try_advisory_lock \
                   pg_try_advisory_xact_lock pg_type_is_visible regexp_like starts_with";
        for name in all.split_whitespace() {
            let args = vec![Expr::Lit(Value::text("a")), Expr::int(1)];
            let mut e = Expr::call(Func::named(name), name, args);
            condition(&mut e, &Names::default(), "WHERE").unwrap_or_else(|e| panic!("{name}: {}", e.message));
        }
        for sql in [
            "name ~ 'x'",
            "name like 'x'",
            "doc ? 'a'",
            "doc @> '{}'",
            "tags && tags",
            "t.id is distinct from 1",
            "'t'",
        ] {
            let (mut e, names) = (bind(sql).unwrap(), names());
            condition(&mut e, &names, "WHERE").unwrap_or_else(|e| panic!("{sql}: {}", e.message));
        }
        for (sql, code) in [("t.id", "42804"), ("name", "42804"), ("'x'", "22P02"), ("t.id + 1", "42804"), ("null", "")]
        {
            let (mut e, names) = (bind(sql).unwrap(), names());
            let r = condition(&mut e, &names, "WHERE");
            assert_eq!(r.err().map_or("", |e| e.code), code, "{sql}");
        }
        for sql in ["t.id or true", "not name", "case when t.id then 1 end", "t.id in (1, 'x')", "array[1, 'x']"] {
            assert!(bind(sql).is_err(), "{sql}");
        }
    }

    #[test]
    fn labels() {
        for (sql, want) in [
            ("t.a", "a"),
            ("a::int", "a"),
            ("count(*)", "count"),
            ("1 + 1", "?column?"),
            ("case when a then b end", "case"),
            ("array[1]", "array"),
            ("'1'::numeric(3,1)", "numeric"),
        ] {
            assert_eq!(label(&parse_expr(sql).unwrap()), want, "{sql}");
        }
    }
}
