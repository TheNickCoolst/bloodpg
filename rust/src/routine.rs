//! Functions and procedures that somebody made: finding the one that a call means, and calling it.

use std::cell::RefCell;
use std::sync::{Arc, LazyLock};

use crate::ast::{BinOp, Call, Case, Expr, SelectItem, SelectStmt, Stmt};
use crate::database::Database;
use crate::error::{PgError, Res, pg_err};
use crate::fail;
use crate::func::Func;
use crate::hash::Map;
use crate::interpret;
use crate::names::{Name, Names, OutCol, Outer, Params, expr_type};
use crate::objects::{Arg, Function, Kind, Language, Mode, Volatility};
use crate::parser::{cast_to, parse_expr, parse_sql_body, parse_type};
use crate::plpgsql::{self, Code};
use crate::scalar::{format_type, quote_name};
use crate::schema::{ColDef, TypeId, array_elem_oid, array_oid, short_name, sql_type};
use crate::select::Cx;
use crate::session::Session;
use crate::value::{Row, Value, coerce_col};

/// What the text of a function says.
#[derive(Debug)]
pub enum Body {
    Sql(Vec<Stmt>),
    Pl(Code),
}

impl Function {
    /// The body, which is read once.
    pub fn read(&self) -> Res<Arc<Body>> {
        if let Some(b) = self.code.get() {
            return Ok(Arc::clone(b));
        }
        let b = match self.language {
            Language::Sql => Body::Sql(parse_sql_body(&self.body)?),
            Language::Plpgsql => Body::Pl(plpgsql::parse(&self.body)?),
        };
        Ok(Arc::clone(self.code.get_or_init(|| Arc::new(b))))
    }
}

/// An argument that a call gives.
#[derive(Debug)]
pub struct Input {
    pub name: String,
    /// What it is stored as.
    pub col: ColDef,
    /// `anyelement` and its relatives: any type will do.
    pub any: bool,
    pub default: Option<Expr>,
}

/// What a function returns.
#[derive(Debug)]
pub enum Shape {
    Nothing,
    Trigger,
    One(Box<ColDef>),
    /// The type of an argument, or with `true` an array of it.
    Any(bool),
    /// Columns: of OUT arguments, RETURNS TABLE, or a table whose rows it returns.
    Row(Arc<Vec<ColDef>>),
    /// `record`: the call has to say what is in it.
    Record,
}

/// A function with its types looked up.
#[derive(Debug)]
pub struct Routine {
    pub id: u32,
    /// Its name inside, without the arguments.
    pub name: String,
    pub def: Arc<Function>,
    pub inputs: Vec<Input>,
    pub variadic: bool,
    pub shape: Shape,
}

/// All functions of a database.
#[derive(Debug, Default)]
pub struct Routines {
    names: Map<String, Vec<Arc<Routine>>>,
    numbers: Map<u32, Arc<Routine>>,
}

/// For a database without any.
pub static NONE: LazyLock<Arc<Routines>> = LazyLock::new(Arc::default);

/// What a type in a declaration can be beside one of a column.
#[derive(Debug)]
pub enum Declared {
    Plain(Box<ColDef>),
    Any(bool),
    /// The rows of a table.
    Row(Arc<Vec<ColDef>>),
    Record,
    Trigger,
    Nothing,
}

/// Look up a type of a declaration: of an argument, a result or a variable.
pub fn declared(db: &Database, name: &str, ty: &str) -> Res<Declared> {
    let low = ty.trim_ascii().to_ascii_lowercase();
    let plain = |col: &ColDef| {
        let mut c = ColDef::new(name, col.ty);
        c.set_decl(col.decl());
        c.take_rule(col);
        c.user.clone_from(&col.user);
        Declared::Plain(Box::new(c))
    };
    match low.as_str() {
        "void" => return Ok(Declared::Nothing),
        "trigger" => return Ok(Declared::Trigger),
        "record" => return Ok(Declared::Record),
        "anyelement" | "anynonarray" | "anyenum" | "any" | "\"any\"" | "anycompatible" => {
            return Ok(Declared::Any(false));
        }
        "anyarray" | "anycompatiblearray" => return Ok(Declared::Any(true)),
        "refcursor" | "cstring" | "regconfig" => return Ok(plain(&ColDef::new(name, TypeId::Text))),
        "event_trigger" | "internal" | "language_handler" => {
            fail!("0A000", "the type {low} is not supported by bloodpg")
        }
        _ => {}
    }
    let missing = || pg_err("42704", format!("type \"{ty}\" does not exist"));
    if let Some(what) = low.strip_suffix("%rowtype") {
        let table = crate::catalog::inside_name(&ty[..what.len()]);
        let t = db.table(crate::schema::plain_name(&table));
        let t = t.ok_or_else(|| pg_err("42P01", format!("relation \"{}\" does not exist", short_name(&table))))?;
        return Ok(Declared::Row(Arc::new(t.schema().cols.clone())));
    }
    if let Some(what) = low.strip_suffix("%type") {
        let parts = crate::catalog::name_parts(&ty[..what.len()]);
        let (table, col) = match parts.as_slice() {
            [table, col] => (table.clone(), col),
            [.., schema, table, col] => (format!("{schema}.{table}"), col),
            _ => return Err(missing()),
        };
        let table = crate::schema::plain_name(&table);
        let t = db.table(table).ok_or_else(|| pg_err("42P01", format!("relation \"{table}\" does not exist")))?;
        let schema = t.schema();
        let Some(c) = schema.cols.iter().find(|c| c.name == *col) else {
            fail!("42703", "column \"{col}\" of relation \"{table}\" does not exist");
        };
        return Ok(plain(c));
    }
    let (base, decl, named) = parse_type(ty)?;
    let mut c = ColDef::new(name, base);
    c.set_decl(&decl);
    if named {
        let inside = crate::catalog::inside_name(decl.strip_suffix("[]").unwrap_or(&decl));
        let inside = crate::schema::plain_name(&inside);
        if db.user_type(&decl)?.is_none() {
            return match db.table(inside) {
                Some(t) if !decl.ends_with("[]") => Ok(Declared::Row(Arc::new(t.schema().cols.clone()))),
                _ => Err(missing()),
            };
        }
    }
    db.resolve_type(&mut c, true)?;
    Ok(Declared::Plain(Box::new(c)))
}

impl Routine {
    fn of(db: &Database, id: u32, full: &str, def: &Arc<Function>) -> Res<Routine> {
        let mut inputs = Vec::new();
        for a in def.inputs() {
            let (col, any) = match declared(db, &a.name, &a.ty)? {
                Declared::Plain(c) => (*c, false),
                Declared::Any(_) => (ColDef::new(a.name.as_str(), TypeId::Text), true),
                // Rows are passed as texts.
                _ => (ColDef::new(a.name.as_str(), TypeId::Text), true),
            };
            let default = if a.default.is_empty() { None } else { Some(parse_expr(&a.default)?) };
            inputs.push(Input { name: a.name.clone(), col, any, default });
        }
        let outs: Vec<&Arg> = def.outputs().collect();
        let shape = if outs.len() > 1 || outs.len() == 1 && outs[0].mode == Mode::Table {
            let mut cols = Vec::new();
            for (i, a) in outs.iter().enumerate() {
                let name = if a.name.is_empty() { format!("column{}", i + 1) } else { a.name.clone() };
                cols.push(match declared(db, &name, &a.ty)? {
                    Declared::Plain(c) => *c,
                    _ => ColDef::new(name.as_str(), TypeId::Text),
                });
            }
            Shape::Row(Arc::new(cols))
        } else {
            match declared(db, outs.first().map_or("", |a| a.name.as_str()), &def.returns)? {
                Declared::Plain(c) => Shape::One(c),
                Declared::Any(array) => Shape::Any(array),
                Declared::Row(cols) => Shape::Row(cols),
                Declared::Record => Shape::Record,
                Declared::Trigger => Shape::Trigger,
                Declared::Nothing => Shape::Nothing,
            }
        };
        let name = full.split('(').next().unwrap_or(full).to_owned();
        let variadic = def.args.iter().any(|a| a.mode == Mode::Variadic);
        Ok(Routine { id, name, def: Arc::clone(def), inputs, variadic, shape })
    }

    /// The type of what it returns for arguments of these types.
    fn oid(&self, types: &[u32]) -> u32 {
        match &self.shape {
            Shape::Nothing => 2278,
            Shape::Trigger => 2279,
            Shape::One(c) => c.wire_oid(),
            Shape::Any(array) => {
                let given = self.inputs.iter().zip(types).find(|(i, _)| i.any).map_or(25, |x| *x.1);
                match (array_elem_oid(given), array) {
                    (0, true) => array_oid(given),
                    (e, false) if e != 0 => e,
                    _ => given,
                }
            }
            Shape::Row(_) | Shape::Record => 2249,
        }
    }

    /// The columns that it has in FROM.
    pub fn columns(&self, types: &[u32], alias: &str) -> Vec<OutCol> {
        let of = |c: &ColDef| OutCol { name: c.name.clone(), oid: c.wire_oid() };
        match &self.shape {
            Shape::Row(cols) => cols.iter().map(of).collect(),
            Shape::One(c) if !c.name.is_empty() => vec![of(c)],
            _ => vec![OutCol { name: alias.to_owned(), oid: self.oid(types) }],
        }
    }

    pub fn reads_only(&self) -> bool {
        self.def.volatility != Volatility::Volatile
    }

    /// How PostgreSQL names it in messages: `f(integer,text)`.
    pub fn shown(&self) -> String {
        let types: Vec<&str> = self.def.inputs().map(|a| a.ty.as_str()).collect();
        format!("{}({})", short_name(&self.name), types.join(","))
    }
}

/// How well a value of one type fits an argument of another. `None`: not at all.
fn fits(from: u32, to: u32) -> Option<u32> {
    const NUMBERS: [u32; 6] = [21, 23, 20, 1700, 700, 701];
    const TEXTS: [u32; 5] = [25, 1043, 1042, 19, 18];
    const TIMES: [u32; 3] = [1082, 1114, 1184];
    if from == to {
        return Some(0);
    }
    // A literal can be anything, and so can what is not known.
    if matches!(from, 0 | 705) {
        return Some(1);
    }
    let place = |list: &[u32], t: u32| list.iter().position(|x| *x == t);
    if let (Some(a), Some(b)) = (place(&NUMBERS, from), place(&NUMBERS, to)) {
        return b.checked_sub(a).map(|d| 2 + d as u32);
    }
    if let (Some(a), Some(b)) = (place(&TIMES, from), place(&TIMES, to)) {
        return b.checked_sub(a).map(|d| 2 + d as u32);
    }
    if place(&TEXTS, from).is_some() && place(&TEXTS, to).is_some() {
        return Some(2);
    }
    // Numbers of things in the catalog are integers, and types that somebody made are texts inside.
    let number = |t: u32| matches!(t, 20 | 21 | 23 | 26 | 2205 | 2206 | 24 | 4089);
    (number(from) && number(to)).then_some(4)
}

/// An argument as a call gives it, with its type.
struct Given<'a> {
    name: Option<&'a str>,
    expr: &'a Expr,
    oid: u32,
}

/// How well a function fits a call, and all of its arguments in order, with their types.
struct Fit {
    cost: u32,
    args: Vec<Expr>,
    types: Vec<u32>,
}

thread_local! {
    /// The functions that are known while the thread makes a list of them.
    static MAKING: RefCell<Option<Arc<Routines>>> = const { RefCell::new(None) };
}

/// Puts back what was there before, also after an error.
struct Making(Option<Arc<Routines>>);

impl Drop for Making {
    fn drop(&mut self) {
        MAKING.set(self.0.take());
    }
}

impl Routines {
    /// The functions as they are now. Conditions of domains can call functions, and functions can have arguments of such
    /// types: the first list does without those that need others, and the second one is made with the first.
    pub fn of(db: &Database) -> Routines {
        let make = |known: Arc<Routines>| {
            let _before = Making(MAKING.replace(Some(known)));
            Routines::list(db)
        };
        match make(Arc::clone(&NONE)) {
            (all, true) => all,
            (some, false) => make(Arc::new(some)).0,
        }
    }

    /// What a function that is part of a list in the making can call.
    pub fn in_the_making() -> Option<Arc<Routines>> {
        MAKING.with_borrow(Clone::clone)
    }

    /// The functions that can be called, and whether these are all.
    fn list(db: &Database) -> (Routines, bool) {
        let (mut all, mut whole) = (Routines::default(), true);
        for o in db.objects() {
            let Kind::Function(f) = &o.kind else { continue };
            // One whose types are gone cannot be called.
            match Routine::of(db, o.id, &o.name, f) {
                Ok(r) => {
                    let r = Arc::new(r);
                    all.names.entry(r.name.clone()).or_default().push(Arc::clone(&r));
                    all.numbers.insert(o.id, r);
                }
                Err(_) => whole = false,
            }
        }
        (all, whole)
    }

    pub fn is_empty(&self) -> bool {
        self.numbers.is_empty()
    }

    pub fn by_id(&self, id: u32) -> Option<&Arc<Routine>> {
        self.numbers.get(&id)
    }

    pub fn named(&self, name: &str) -> &[Arc<Routine>] {
        self.names.get(crate::schema::plain_name(name)).map_or(&[], Vec::as_slice)
    }

    /// The function that a call means.
    fn find(&self, c: &Call, path: Option<&[String]>, names: &Names) -> Option<(&Arc<Routine>, Fit)> {
        let all: Vec<&Arc<Routine>> = match path {
            Some(path) if !c.name.contains('.') => path
                .iter()
                .flat_map(|p| if p == "public" { self.named(&c.name) } else { self.named(&format!("{p}.{}", c.name)) })
                .collect(),
            _ => self.named(&c.name).iter().collect(),
        };
        let ty = |e: &Expr| match e {
            Expr::Lit(Value::Text(_)) => 0,
            Expr::Call(n) if n.func == Func::NamedArg => n.args.first().map_or(0, |a| match a {
                Expr::Lit(Value::Text(_)) => 0,
                a => expr_type(a, names),
            }),
            e => expr_type(e, names),
        };
        let given: Vec<Given> = c
            .args
            .iter()
            .map(|a| match a {
                Expr::Call(n) if n.func == Func::NamedArg => {
                    Given { name: Some(n.name.as_str()), expr: &n.args[0], oid: ty(a) }
                }
                a => Given { name: None, expr: a, oid: ty(a) },
            })
            .collect();
        let mut best: Option<(&Arc<Routine>, Fit)> = None;
        for r in all {
            if let Some(fit) = r.accepts(&given)
                && best.as_ref().is_none_or(|b| fit.cost < b.1.cost)
            {
                best = Some((r, fit));
            }
        }
        best
    }

    /// Replace a call by one that knows its function, or by what the function calculates.
    pub fn resolve(&self, c: &Call, params: &Params, names: &Names, depth: usize) -> Res<Option<Expr>> {
        if c.more.is_some() || c.star || c.distinct {
            fail!("42809", "{}(...) is not an aggregate or window function", c.name);
        }
        let Some((r, Fit { args, types, .. })) = self.find(c, params.path.as_deref(), names) else { return Ok(None) };
        MEANT.with_borrow_mut(|all| all.iter_mut().for_each(|all| all.push(r.id)));
        if r.def.procedure && depth != usize::MAX {
            return Err(pg_err("42809", format!("{} is a procedure", r.shown())).hint("To call a procedure, use CALL."));
        }
        if matches!(r.shape, Shape::Trigger) {
            fail!("0A000", "trigger functions can only be called as triggers");
        }
        if depth < 3
            && let Some(e) = r.inlined(&args)?
        {
            return Ok(Some(e));
        }
        let func = if r.def.set { Func::UserRows } else { Func::User };
        let all = std::iter::once(Expr::int(r.id.into())).chain(args).collect();
        let call = Expr::call(func, short_name(&c.name), all);
        Ok(Some(Expr::AsArray { expr: Box::new(call), oid: r.oid(&types) }))
    }
}

thread_local! {
    /// The functions that calls turned out to mean, while somebody wants to know that.
    static MEANT: RefCell<Option<Vec<u32>>> = const { RefCell::new(None) };
}

/// Run `f`, and tell which functions the calls in there turned out to mean. Several can have the same name.
pub fn meant_by<T>(f: impl FnOnce() -> T) -> (T, Vec<u32>) {
    let before = MEANT.replace(Some(Vec::new()));
    let r = f();
    (r, MEANT.replace(before).unwrap_or_default())
}

/// The same for a session, whose search path tells where to look for a type or table without a schema. Returns also the
/// name with its schema.
pub fn declared_here(s: &Session, name: &str, ty: &str) -> Res<(Declared, String)> {
    let low = ty.trim_ascii().to_ascii_lowercase();
    let bare = low.strip_suffix("%type").or(low.strip_suffix("%rowtype")).or(low.strip_suffix("[]")).unwrap_or(&low);
    let parts = crate::catalog::name_parts(&ty.trim_ascii()[..bare.len()]).len();
    let fixed = parts > if low.ends_with("%type") { 2 } else { 1 };
    let built_in = || parse_type(ty).is_ok_and(|t| !t.2);
    if fixed || s.has_plain_names() || built_in() {
        return Ok((declared(&s.db, name, ty)?, ty.to_owned()));
    }
    for p in s.places() {
        let full = if p == "public" { ty.to_owned() } else { format!("{}.{ty}", quote_name(p)) };
        match declared(&s.db, name, &full) {
            Err(e) if matches!(e.code, "42704" | "42P01") => {}
            d => return Ok((d?, full)),
        }
    }
    // Types such as `void` are nowhere.
    match declared(&s.db, name, ty)? {
        Declared::Plain(c) if !c.is_built_in() => fail!("42704", "type \"{ty}\" does not exist"),
        Declared::Row(_) => fail!("42704", "type \"{ty}\" does not exist"),
        d => Ok((d, ty.to_owned())),
    }
}

impl Routine {
    /// Can it be called with these arguments?
    fn accepts(&self, given: &[Given]) -> Option<Fit> {
        let n = self.inputs.len();
        let mut slots: Vec<Option<(Expr, u32)>> = vec![None; n];
        let mut cost = 0;
        let plain = given.iter().take_while(|g| g.name.is_none()).count();
        let fixed = if self.variadic { n - 1 } else { n };
        if plain > n && !self.variadic {
            return None;
        }
        for (i, g) in given[..plain].iter().enumerate().take(fixed) {
            cost += self.cost(i, g.oid)?;
            slots[i] = Some((g.expr.clone(), g.oid));
        }
        if self.variadic && plain > fixed {
            let rest = &given[fixed..plain];
            slots[fixed] = Some(match rest {
                // VARIADIC array: the array itself.
                [Given { expr: Expr::Call(v), .. }] if v.func == Func::Variadic => (v.args[0].clone(), 0),
                rest => {
                    let elem = array_elem_oid(self.inputs[fixed].col.wire_oid());
                    if !self.inputs[fixed].any {
                        for g in rest {
                            cost += fits(g.oid, elem)?;
                        }
                    }
                    let all = rest.iter().map(|g| g.expr.clone()).collect();
                    (Expr::call(Func::ArrayLit, "array", all), array_oid(rest[0].oid))
                }
            });
            cost += 10;
        }
        for g in &given[plain..] {
            let i = self.inputs.iter().position(|a| Some(a.name.as_str()) == g.name)?;
            if slots[i].is_some() {
                return None;
            }
            cost += self.cost(i, g.oid)?;
            slots[i] = Some((g.expr.clone(), g.oid));
        }
        let (mut args, mut types) = (Vec::with_capacity(n), Vec::with_capacity(n));
        for (slot, input) in slots.into_iter().zip(&self.inputs) {
            let (e, t) = match (slot, &input.default) {
                (Some(x), _) => x,
                (None, Some(d)) => (d.clone(), 0),
                (None, None) if self.variadic && args.len() == fixed => (Expr::Lit(Value::text("{}")), 0),
                (None, None) => return None,
            };
            args.push(e);
            types.push(t);
        }
        Some(Fit { cost, args, types })
    }

    fn cost(&self, i: usize, from: u32) -> Option<u32> {
        let input = &self.inputs[i];
        if input.any {
            return Some(6);
        }
        let to = input.col.wire_oid();
        // Types that somebody made have no numbers that say anything about each other.
        if from == 2249 || to >= 1_000_000_000 && from == 25 {
            return Some(3);
        }
        fits(from, to)
    }

    /// A function that only calculates something from its arguments, as that expression.
    fn inlined(&self, args: &[Expr]) -> Res<Option<Expr>> {
        let Shape::One(col) = &self.shape else { return Ok(None) };
        if self.def.language != Language::Sql || self.def.set || col.user.is_some() || !self.def.settings.is_empty() {
            return Ok(None);
        }
        let body = self.def.read()?;
        let Body::Sql(all) = &*body else { return Ok(None) };
        let [Stmt::Select(q)] = all.as_slice() else { return Ok(None) };
        let SelectStmt { items, .. } = &**q;
        let [SelectItem::Expr { expr, .. }] = items.as_slice() else { return Ok(None) };
        if !is_bare(q) || expr.has_aggregate() || expr.has_window() || crate::select::spreads(expr) {
            return Ok(None);
        }
        let mut uses = vec![0; args.len()];
        let mut fine = true;
        let own = short_name(&self.name);
        let place = |table: &Option<String>, name: &str| {
            if let Some(n) = name.strip_prefix('$') {
                return n.parse::<usize>().ok()?.checked_sub(1).filter(|n| *n < args.len());
            }
            let ours = table.as_ref().is_none_or(|t| t == own);
            self.inputs.iter().position(|i| ours && !i.name.is_empty() && i.name == name)
        };
        let mut e = expr.clone();
        e.replace(&mut |x| {
            let Expr::Col { table, name } = x else { return Ok(None) };
            let Some(i) = place(table, name) else {
                fine = false;
                return Ok(None);
            };
            uses[i] += 1;
            let input = &self.inputs[i];
            fine &= !input.any && input.col.user.is_none();
            let plain = input.col.ty == TypeId::Text && input.col.decl().is_empty();
            let arg = args[i].clone();
            // A text without a type is one; everything else is brought into the type that the function wants.
            Ok(Some(if plain {
                Expr::Cast { expr: Box::new(arg), ty: TypeId::Text }
            } else {
                cast_to(arg, input.col.ty, input.col.decl())
            }))
        })?;
        // Calculating an argument twice takes time, and may even give something else.
        let simple = |e: &Expr| matches!(e, Expr::Lit(_) | Expr::Slot(_) | Expr::Col { .. });
        let once =
            uses.iter().zip(args).all(|(n, a)| *n == 1 || simple(a) || *n == 0 && !crate::names::needs_session(a));
        let subquery = e.any(|x| matches!(x, Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. }));
        if !fine || !once || subquery || self.def.strict && !args.iter().all(simple) {
            return Ok(None);
        }
        let e = cast_to(e, col.ty, col.decl());
        if !self.def.strict || args.is_empty() {
            return Ok(Some(e));
        }
        // A strict function is not called for NULL.
        let missing = args.iter().map(|a| Expr::IsNull { expr: Box::new(a.clone()), negated: false });
        let missing = crate::parser::balanced(BinOp::Or, missing.collect());
        let nothing = cast_to(Expr::Lit(Value::Null), col.ty, col.decl());
        Ok(Some(Expr::Case(Box::new(Case { operand: None, whens: vec![(missing, nothing)], other: Some(e) }))))
    }
}

/// A query without anything but its list.
fn is_bare(q: &SelectStmt) -> bool {
    q.from.is_none()
        && q.joins.is_empty()
        && q.ctes.is_empty()
        && q.filter.is_none()
        && q.group_by.is_empty()
        && q.sets.is_empty()
        && q.having.is_none()
        && q.order_by.is_empty()
        && q.limit.is_none()
        && q.offset.is_none()
        && q.next.is_none()
        && !q.distinct
        && q.distinct_on.is_empty()
        && q.locking.is_none()
}

/// What a function has returned.
#[derive(Debug)]
pub enum Out {
    Nothing,
    One(Value),
    Row(Row),
    Rows(Vec<Row>),
}

/// More calls inside of each other than this are a mistake.
const MOST_NESTED: u32 = 500;

/// Run a function with the values of its arguments.
pub fn run(s: &mut Session, r: &Arc<Routine>, now: i64, args: &[Value]) -> Res<Out> {
    let mut vals = Row::with_capacity(args.len());
    for (v, i) in args.iter().zip(&r.inputs) {
        vals.push(if i.any { v.clone() } else { coerce_col(v.clone(), &i.col)? });
    }
    if r.def.strict && vals.iter().any(Value::is_null) {
        return Ok(if r.def.set { Out::Rows(Vec::new()) } else { Out::One(Value::Null) });
    }
    with_settings(s, r, |s| match &*r.def.read()? {
        Body::Sql(all) => run_sql(s, r, now, all, vals),
        Body::Pl(code) => interpret::call(s, r, now, code, vals),
    })
}

/// Settings of the function hold while it runs.
pub fn with_settings<T>(s: &mut Session, r: &Routine, f: impl FnOnce(&mut Session) -> Res<T>) -> Res<T> {
    if s.depth >= MOST_NESTED {
        return Err(pg_err("54001", "stack depth limit exceeded: functions call each other too deeply"));
    }
    let before = if r.def.settings.is_empty() { None } else { Some(s.settings.clone()) };
    for (name, value) in &r.def.settings {
        s.change_setting(name, Some(value), false)?;
    }
    s.depth += 1;
    let done = f(s);
    s.depth -= 1;
    if let Some(old) = before {
        s.restore_settings(old);
    }
    done
}

/// Statements in SQL: what the last one returns is the result.
/// The arguments of a function, as its statements see them: by name and by number.
fn variables(r: &Routine, args: Row) -> Outer {
    let own = short_name(&r.name);
    let mut vars = Outer::default();
    let mut names = Names { nested: true, tables: vec![own.to_owned()], ..Names::default() };
    for (i, (v, input)) in args.into_iter().zip(&r.inputs).enumerate() {
        let oid = input.col.wire_oid();
        for name in [format!("${}", i + 1), input.name.clone()].into_iter().filter(|n| !n.is_empty()) {
            names.cols.push(Name { table: own.to_owned(), name, oid });
            vars.row.push(v.clone());
        }
    }
    vars.names = Arc::new(names);
    vars
}

/// Would an assignment bring a value of one type into another?
fn assignable(from: u32, to: u32) -> bool {
    let (a, b) = (array_elem_oid(from), array_elem_oid(to));
    if a != 0 && b != 0 {
        return assignable(a, b);
    }
    let category = |oid: u32| if array_elem_oid(oid) == 0 { sql_type(oid).map(|t| t.category) } else { Some("A") };
    let (Some(x), Some(y)) = (category(from), category(to)) else { return true };
    let time = |c: &str| matches!(c, "D" | "T");
    let json = |oid: u32| matches!(oid, 114 | 3802);
    match (x, y) {
        (_, "S") => true,
        ("U", "U") => from == to || json(from) && json(to),
        (x, y) => x == y || time(x) && time(y),
    }
}

/// What a function in SQL does has to make sense when it is made: everything that it names is there, and it returns what it
/// promises. If arguments can have any type, only a call can tell.
pub fn check_sql(s: &mut Session, r: &Routine) -> Res<()> {
    let body = r.def.read()?;
    let Body::Sql(all) = &*body else { return Ok(()) };
    if r.inputs.iter().any(|i| i.any) || matches!(r.shape, Shape::Any(_) | Shape::Trigger) {
        return Ok(());
    }
    let vars = Arc::new(variables(r, vec![Value::Null; r.inputs.len()]));
    let mut last = None;
    for stmt in all {
        last = s.describe_inside(stmt, Arc::clone(&vars))?;
    }
    let declared = match &r.shape {
        Shape::One(c) => vec![c.wire_oid()],
        Shape::Row(cols) => cols.iter().map(ColDef::wire_oid).collect(),
        _ => return Ok(()),
    };
    let wrong = |detail: String| {
        let what = if let [one] = declared.as_slice() { format_type(i64::from(*one), -1) } else { "record".into() };
        Err(pg_err("42P13", format!("return type mismatch in function declared to return {what}")).detail(detail))
    };
    let Some(cols) = last else {
        return wrong("Function's final statement must be SELECT or INSERT/UPDATE/DELETE/MERGE RETURNING.".into());
    };
    match (cols.len(), declared.len()) {
        // One value can be the whole row.
        (1, n) if n > 1 && cols[0].oid == 2249 => Ok(()),
        (n, 1) if n != 1 => wrong("Final statement must return exactly one column.".into()),
        (n, m) if n > m => wrong("Final statement returns too many columns.".into()),
        (n, m) if n < m => wrong("Final statement returns too few columns.".into()),
        (_, m) => match cols.iter().zip(&declared).position(|(c, to)| !assignable(c.oid, *to)) {
            None => Ok(()),
            Some(_) if m == 1 => wrong(format!("Actual return type is {}.", format_type(cols[0].oid.into(), -1))),
            Some(i) => wrong(format!(
                "Final statement returns {} instead of {} at column {}.",
                format_type(cols[i].oid.into(), -1),
                format_type(declared[i].into(), -1),
                i + 1
            )),
        },
    }
}

fn run_sql(s: &mut Session, r: &Routine, now: i64, all: &[Stmt], args: Row) -> Res<Out> {
    let vars = Some(Arc::new(variables(r, args)));
    let mut last = None;
    for stmt in all {
        let params = Params { now, vars: vars.clone(), ..Params::of(s) };
        last = Some(s.exec_inside(stmt, &params, !r.reads_only())?);
    }
    let Some(q) = last.filter(|q| !q.cols.is_empty()) else {
        return match r.shape {
            Shape::Nothing => Ok(Out::Nothing),
            _ if r.def.set => Ok(Out::Rows(Vec::new())),
            _ => Ok(Out::One(Value::Null)),
        };
    };
    let fit = |mut row: Row| -> Res<Row> {
        match &r.shape {
            Shape::One(c) => Ok(vec![coerce_col(row.drain(..).next().unwrap_or_default(), c)?]),
            Shape::Row(cols) => {
                if row.len() == 1 && cols.len() > 1 {
                    row = taken_apart(&row[0], cols.len()).unwrap_or(row);
                }
                if row.len() != cols.len() {
                    return Err(pg_err("42P13", format!("return type mismatch in function {}", r.shown())));
                }
                row.into_iter().zip(cols.iter()).map(|(v, c)| coerce_col(v, c)).collect()
            }
            _ => Ok(row),
        }
    };
    if r.def.set {
        return Ok(Out::Rows(q.rows.into_iter().map(fit).collect::<Res<_>>()?));
    }
    if matches!(r.shape, Shape::Nothing) {
        return Ok(Out::Nothing);
    }
    let Some(first) = q.rows.into_iter().next() else { return Ok(Out::One(Value::Null)) };
    let row = fit(first)?;
    Ok(match r.shape {
        Shape::Row(_) | Shape::Record => Out::Row(row),
        _ => Out::One(row.into_iter().next().unwrap_or_default()),
    })
}

/// The values in `(a,"b c",)`.
pub fn taken_apart(v: &Value, width: usize) -> Option<Row> {
    let Value::Text(s) = v else { return None };
    let inner = s.as_str().strip_prefix('(')?.strip_suffix(')')?;
    let (mut out, mut part, mut quoted, mut seen) = (Row::new(), String::new(), false, false);
    let mut chars = inner.chars().peekable();
    let mut end = |part: &mut String, seen: &mut bool| {
        let v = if part.is_empty() && !*seen { Value::Null } else { Value::text(std::mem::take(part)) };
        *seen = false;
        out.push(v);
    };
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                part.push('"');
            }
            '"' => (quoted, seen) = (!quoted, true),
            '\\' => part.extend(chars.next()),
            ',' if !quoted => end(&mut part, &mut seen),
            c => part.push(c),
        }
    }
    end(&mut part, &mut seen);
    (out.len() == width).then_some(out)
}

fn found(s: &Session, args: &[Value]) -> Res<Arc<Routine>> {
    let id = args.first().and_then(Value::as_i64).and_then(|n| u32::try_from(n).ok());
    let all = s.db.routines();
    match id.and_then(|id| all.by_id(id)) {
        Some(r) => Ok(Arc::clone(r)),
        None => Err(gone()),
    }
}

fn gone() -> PgError {
    pg_err("42883", "the function does not exist any more")
}

/// Call a function in an expression. The first argument is its number.
pub fn call(cx: &mut Cx, args: &[Value]) -> Res<Value> {
    let r = found(cx.s, args)?;
    let out = run(cx.s, &r, cx.params.now, &args[1..])?;
    Ok(match out {
        // PL/pgSQL returns something that is shown as an empty text, SQL returns nothing.
        Out::Nothing if r.def.language == Language::Plpgsql => Value::text(""),
        Out::Nothing => Value::Null,
        Out::One(v) => v,
        Out::Row(row) => crate::rows::composite(&row)?,
        Out::Rows(_) => fail!("0A000", "set-valued function called in context that cannot accept a set"),
    })
}

/// Call a function that returns rows. Each row has `width` columns.
pub fn rows(s: &mut Session, now: i64, args: &[Value], width: usize) -> Res<Vec<Row>> {
    let r = found(s, args)?;
    let out = run(s, &r, now, &args[1..])?;
    Ok(match out {
        Out::Nothing => vec![vec![Value::Null; width.max(1)]],
        Out::One(v) if width > 1 => vec![taken_apart(&v, width).unwrap_or_else(|| vec![Value::Null; width])],
        Out::One(v) => vec![vec![v]],
        Out::Row(row) => vec![row],
        Out::Rows(rows) => rows,
    })
}

/// The function that `c` has become, if it is one that somebody made.
pub fn of_expr<'a>(s: &Session, e: &'a Expr) -> Option<(Arc<Routine>, &'a [Expr])> {
    let Expr::AsArray { expr, .. } = e else { return None };
    let Expr::Call(c) = &**expr else { return None };
    let [Expr::Lit(Value::Int(id)), args @ ..] = c.args.as_slice() else { return None };
    if !matches!(c.func, Func::User | Func::UserRows) {
        return None;
    }
    let all = s.db.routines();
    Some((Arc::clone(all.by_id(u32::try_from(*id).ok()?)?), args))
}

/// Does a statement call functions that may change something?
pub fn may_change(routines: &Routines, stmt: &Stmt) -> bool {
    if routines.is_empty() {
        return false;
    }
    let mut hit = false;
    let mut look = |c: &Call| {
        let all = routines.named(&c.name);
        // Names that are not found here may be in the search path.
        hit |= c.func == Func::Unknown && (all.is_empty() || all.iter().any(|r| !r.reads_only()));
    };
    crate::expand::visit_stmt(stmt, &mut |x| match x {
        crate::expand::Part::Expr(Expr::Call(c)) => look(c),
        crate::expand::Part::Call(c) => look(c),
        _ => {}
    });
    hit
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_as_texts() {
        let t = |s: &str, n| taken_apart(&Value::text(s), n).map(|r| r.iter().map(Value::to_text).collect::<Vec<_>>());
        assert_eq!(t("(1,a)", 2), Some(vec!["1".into(), "a".into()]));
        assert_eq!(t(r#"("a b","x""y",)"#, 3), Some(vec!["a b".into(), "x\"y".into(), String::new()]));
        assert!(taken_apart(&Value::text(r#"("",)"#), 2).is_some_and(|r| !r[0].is_null() && r[1].is_null()));
        assert_eq!(t("(1,2)", 3), None);
        assert_eq!(t("1,2", 2), None);
    }

    #[test]
    fn types_that_fit() {
        assert_eq!((fits(23, 23), fits(23, 20), fits(20, 23)), (Some(0), Some(3), None), "integer and bigint");
        assert!(fits(0, 1184).is_some() && fits(1082, 1184).is_some() && fits(25, 23).is_none());
        assert!(fits(1043, 25).is_some() && fits(16, 23).is_none());
    }
}
