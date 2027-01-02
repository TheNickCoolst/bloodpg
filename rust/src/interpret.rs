//! Runs bodies in PL/pgSQL.

use std::sync::Arc;

use crate::ast::{BinOp, Call, Expr, Functions, SelectItem, SelectStmt, Stmt, TableRef};
use crate::error::{PgError, Res, known_code, pg_err};
use crate::eval::{binary, value};
use crate::exec::{Notice, QueryResult};
use crate::expand::{self, Part};
use crate::fail;
use crate::func::Func;
use crate::hash::Map;
use crate::names::{Name, Names, OutCol, Outer, Params, Scope, needs_session};
use crate::objects::{Event, Function, Mode, Timing, Trigger};
use crate::plpgsql::*;
use crate::routine::{Declared, Out, Routine, Shape, declared, declared_here, taken_apart};
use crate::schema::{ColDef, TableSchema, TypeId, short_name, split_name};
use crate::select::{Cx, eval_live};
use crate::session::{Cursor, Session};
use crate::value::{Row, Value, array_text, coerce_col};

/// A field of a record.
#[derive(Clone, Debug)]
pub struct Field {
    name: String,
    oid: u32,
    /// How it is stored, for records with the shape of a table.
    col: Option<ColDef>,
}

type Fields = Arc<Vec<Field>>;

pub fn fields_of(schema: &TableSchema) -> Fields {
    Arc::new(schema.cols.iter().map(field_of).collect())
}

fn field_of(c: &ColDef) -> Field {
    Field { name: c.name.clone(), oid: c.wire_oid(), col: Some(c.clone()) }
}

#[derive(Clone, Debug)]
enum Store {
    One {
        col: Arc<ColDef>,
        v: Value,
    },
    Record {
        fields: Fields,
        row: Row,
        assigned: bool,
        fixed: bool,
    },
    /// A cursor with a query of its own; `v` is its name while it is open.
    Cursor {
        args: Arc<Vec<ColDef>>,
        query: Arc<Sql>,
        v: Value,
    },
    Alias(usize),
}

#[derive(Clone, Debug)]
struct Variable {
    /// The block or function to which it belongs.
    label: Arc<str>,
    name: Arc<str>,
    store: Store,
    constant: bool,
    not_null: bool,
}

/// What a name in an expression stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Use {
    Var(usize),
    Field(usize, usize),
    /// A record as a whole.
    Whole(usize),
}

/// Names of variables that an expression or statement uses, and where their values are.
#[derive(Debug)]
struct Uses {
    names: Arc<Names>,
    places: Vec<Use>,
    /// It only holds as long as these records have these fields.
    shapes: Vec<(usize, Fields)>,
}

#[derive(Debug)]
struct Bound {
    expr: Expr,
    uses: Uses,
    /// It needs the session.
    live: bool,
}

/// What a session remembers about a body from one call to the next.
#[derive(Debug, Default)]
pub struct Known {
    def: Option<Arc<Function>>,
    version: u64,
    bound: Vec<Option<Arc<Bound>>>,
    uses: Vec<Option<Arc<Uses>>>,
    /// Expressions with subqueries, as statements.
    queries: Vec<Option<Arc<Stmt>>>,
    /// Types of variables by the address of their declaration.
    types: Map<usize, Arc<Declared>>,
}

/// Where a body goes on after a statement.
enum Flow {
    Next,
    Exit(String),
    Continue(String),
    Return,
}

/// What a body belongs to.
#[derive(Clone, Copy)]
enum Role<'a> {
    Block,
    Function(&'a Arc<Routine>),
    Trigger(&'a Arc<Routine>),
}

/// What a RETURN has said.
enum Given {
    Nothing,
    One(Value),
    Row(Row),
}

struct Run<'a> {
    s: &'a mut Session,
    params: Params,
    /// The definitions that `params` and `known` are about.
    version: u64,
    role: Role<'a>,
    known: Known,
    vars: Vec<Variable>,
    line: u32,
    doing: &'static str,
    /// Rows of the last statement.
    count: i64,
    given: Given,
    list: Vec<Row>,
    /// Errors that are being handled, the innermost last.
    errors: Vec<PgError>,
    /// Every statement sees what others have committed meanwhile.
    volatile: bool,
    /// COMMIT is not possible, because a statement has called the function.
    atomic: bool,
    variables_first: bool,
}

/// The name of the savepoint of a block with handlers.
const MARK: &str = "\u{1}block";

/// Call a function.
pub fn call(s: &mut Session, r: &Arc<Routine>, now: i64, code: &Code, args: Row) -> Res<Out> {
    let atomic = !std::mem::take(&mut s.may_commit);
    let mut run = Run::new(s, Role::Function(r), now, code, atomic);
    run.volatile = !r.reads_only();
    let own: Arc<str> = short_name(&r.name).into();
    let mut args = args.into_iter().zip(&r.inputs);
    for (n, a) in r.def.args.iter().enumerate() {
        let number = format!("${}", n + 1);
        let (col, v) = if a.mode.is_input() {
            let Some((v, i)) = args.next() else { continue };
            // A record comes as a text with a known shape.
            if i.any
                && let Ok(Declared::Row(cols)) = declared(&run.s.db, &a.name, &a.ty)
            {
                let fields: Fields = Arc::new(cols.iter().map(field_of).collect());
                let row = taken_apart(&v, fields.len()).unwrap_or_else(|| vec![Value::Null; fields.len()]);
                let row = row.into_iter().zip(cols.iter()).map(|(v, c)| coerce_col(v, c)).collect::<Res<Row>>()?;
                let store = Store::Record { fields, row, assigned: true, fixed: true };
                run.declare_arg(&own, number, &a.name, store);
                continue;
            }
            let mut col = i.col.clone();
            if i.any {
                // The type is that of the value.
                col = ColDef::new(a.name.as_str(), TypeId::from_oid(crate::names::value_oid(&v)));
            }
            (col, v)
        } else if a.mode == Mode::Table {
            let Shape::Row(cols) = &r.shape else { continue };
            let Some(c) = cols.iter().find(|c| c.name == a.name) else { continue };
            (c.clone(), Value::Null)
        } else {
            match declared(&run.s.db, &a.name, &a.ty)? {
                Declared::Plain(c) => (*c, Value::Null),
                _ => (ColDef::new(a.name.as_str(), TypeId::Text), Value::Null),
            }
        };
        run.declare_arg(&own, number, &a.name, Store::One { col: Arc::new(col), v });
    }
    let done = run.start(code);
    let out = done.and_then(|()| run.result(r)).map_err(|e| run.explain(e));
    run.finish();
    out
}

/// Run the body of DO.
pub fn run_block(s: &mut Session, now: i64, code: &Code, atomic: bool) -> Res<()> {
    let mut run = Run::new(s, Role::Block, now, code, atomic);
    let done = run.start(code).map_err(|e| run.explain(e));
    run.finish();
    done
}

/// What a trigger has to do with a row.
pub struct Fired<'a> {
    pub trigger: &'a Trigger,
    pub event: Event,
    pub schema: &'a TableSchema,
    pub fields: &'a Fields,
    pub old: Option<&'a Row>,
    pub new: Option<&'a Row>,
}

/// Call a function for a trigger. Returns the row that it returns, `None` for NULL.
pub fn fire(s: &mut Session, r: &Arc<Routine>, now: i64, code: &Code, f: &Fired) -> Res<Option<Row>> {
    let mut run = Run::new(s, Role::Trigger(r), now, code, true);
    let text = |s: &str| Value::text(s);
    let (schema, table) = split_name(&f.schema.name);
    let t = f.trigger;
    let when = match t.timing {
        Timing::Before => "BEFORE",
        Timing::After => "AFTER",
        Timing::Instead => "INSTEAD OF",
    };
    let args = format!("[0:{}]={}", t.args.len().max(1) - 1, array_text(t.args.iter().map(|a| Some(a.as_str()))));
    let int = TypeId::Int8;
    for (name, v, ty) in [
        ("tg_name", text(&t.name), TypeId::Text),
        ("tg_when", text(when), TypeId::Text),
        ("tg_level", text(if t.each_row { "ROW" } else { "STATEMENT" }), TypeId::Text),
        ("tg_op", text(event_name(f.event)), TypeId::Text),
        ("tg_relid", Value::Int(i64::from(crate::catalog::number::TABLE + f.schema.id)), int),
        ("tg_relname", text(table), TypeId::Text),
        ("tg_table_name", text(table), TypeId::Text),
        ("tg_table_schema", text(schema), TypeId::Text),
        ("tg_nargs", Value::Int(t.args.len() as i64), int),
        ("tg_argv", text(&args), TypeId::Text),
    ] {
        run.push("", name, Store::One { col: Arc::new(ColDef::new(name, ty)), v }, true);
    }
    for (name, row) in [("old", f.old), ("new", f.new)] {
        let (row, assigned) = (row.cloned().unwrap_or_else(|| vec![Value::Null; f.fields.len()]), row.is_some());
        run.push("", name, Store::Record { fields: Arc::clone(f.fields), row, assigned, fixed: true }, false);
    }
    let done = run.start(code);
    let out = done.and_then(|()| {
        Ok(match std::mem::replace(&mut run.given, Given::Nothing) {
            Given::Row(row) if row.len() == f.fields.len() => {
                let cols = f.fields.iter().filter_map(|f| f.col.as_ref());
                Some(row.into_iter().zip(cols).map(|(v, c)| coerce_col(v, c)).collect::<Res<Row>>()?)
            }
            Given::Row(..) => {
                fail!("42804", "returned row structure does not match the structure of the triggering table")
            }
            _ => None,
        })
    });
    let out = out.map_err(|e| run.explain(e));
    run.finish();
    out
}

pub fn event_name(e: Event) -> &'static str {
    match e {
        Event::Insert => "INSERT",
        Event::Update => "UPDATE",
        Event::Delete => "DELETE",
        Event::Truncate => "TRUNCATE",
    }
}

fn plain_field(c: &OutCol) -> Field {
    Field { name: c.name.clone(), oid: c.oid, col: None }
}

/// The number of rows that a statement says it has changed.
fn count_in(tag: &str) -> i64 {
    tag.rsplit(' ').next().and_then(|n| n.parse().ok()).unwrap_or(0)
}

impl<'a> Run<'a> {
    fn new(s: &'a mut Session, role: Role<'a>, now: i64, code: &Code, atomic: bool) -> Run<'a> {
        let version = s.db.version();
        let params = Params { now, vars_first: code.variables_first, ..Params::of(s) };
        let mut known = Known::default();
        if let Role::Function(r) | Role::Trigger(r) = role
            && let Some(k) = s.bodies.remove(&r.id)
            && k.version == version
            && k.def.as_ref().is_some_and(|d| Arc::ptr_eq(d, &r.def))
        {
            known = k;
        }
        if known.bound.len() != code.size {
            known = Known::default();
            known.bound.resize_with(code.size, || None);
            known.uses.resize_with(code.size, || None);
            known.queries.resize_with(code.size, || None);
        }
        known.version = version;
        let mut run = Run {
            s,
            params,
            version,
            role,
            known,
            vars: Vec::with_capacity(16),
            line: 0,
            doing: "",
            count: 0,
            given: Given::Nothing,
            list: Vec::new(),
            errors: Vec::new(),
            volatile: true,
            atomic,
            variables_first: code.variables_first,
        };
        let found = ColDef::new("found", TypeId::Bool);
        run.push("", "found", Store::One { col: Arc::new(found), v: Value::Bool(false) }, false);
        run
    }

    /// Keep what was learned for the next call.
    fn finish(mut self) {
        let (Role::Function(r) | Role::Trigger(r)) = self.role else { return };
        if self.s.db.version() == self.known.version {
            self.known.def = Some(Arc::clone(&r.def));
            self.s.bodies.insert(r.id, self.known);
        }
    }

    fn push(&mut self, label: &str, name: &str, store: Store, constant: bool) {
        self.vars.push(Variable { label: label.into(), name: name.into(), store, constant, not_null: false });
    }

    /// An argument has its number as a name, and mostly another one.
    fn declare_arg(&mut self, own: &Arc<str>, number: String, name: &str, store: Store) {
        self.vars.push(Variable {
            label: Arc::clone(own),
            name: number.into(),
            store,
            constant: false,
            not_null: false,
        });
        if !name.is_empty() {
            let at = self.vars.len() - 1;
            self.push(own, name, Store::Alias(at), false);
        }
    }

    /// Say where an error has happened.
    fn explain(&self, e: PgError) -> PgError {
        let name = match self.role {
            Role::Block => "inline_code_block".to_owned(),
            Role::Function(r) | Role::Trigger(r) => r.shown(),
        };
        let at = if self.doing.is_empty() { String::new() } else { format!(" at {}", self.doing) };
        e.context(&format!("PL/pgSQL function {name} line {}{at}", self.line))
    }

    fn start(&mut self, code: &Code) -> Res<()> {
        match self.block(&code.block)? {
            Flow::Exit(l) => {
                fail!("42601", "there is no label \"{l}\" attached to any block or loop enclosing this statement")
            }
            Flow::Continue(_) => fail!("42601", "CONTINUE cannot be used outside a loop"),
            Flow::Return | Flow::Next => Ok(()),
        }
    }

    /// What the function returns in the end.
    fn result(&mut self, r: &Routine) -> Res<Out> {
        if r.def.set {
            return Ok(Out::Rows(std::mem::take(&mut self.list)));
        }
        Ok(match (std::mem::replace(&mut self.given, Given::Nothing), &r.shape) {
            (Given::One(v), _) => Out::One(v),
            (Given::Row(row), Shape::One(_)) => Out::One(crate::rows::composite(&row)?),
            (Given::Row(row), _) => Out::Row(row),
            (Given::Nothing, Shape::Nothing) if r.def.outputs().next().is_none() => Out::Nothing,
            (Given::Nothing, _) => match self.outs(r) {
                Some(row) if row.len() == 1 => Out::One(row.into_iter().next().unwrap_or_default()),
                Some(row) => Out::Row(row),
                None => return Err(pg_err("2F005", "control reached end of function without RETURN")),
            },
        })
    }

    /// The values of the OUT arguments, if there are any.
    fn outs(&self, r: &Routine) -> Option<Row> {
        let own = short_name(&r.name);
        let out = |(i, a): (usize, &crate::objects::Arg)| -> Option<Value> {
            let number = format!("${}", i + 1);
            let name = if matches!(a.mode, Mode::In | Mode::Variadic) { return None } else { number };
            let v = self.vars.iter().find(|v| *v.name == *name && *v.label == *own)?;
            match &v.store {
                Store::One { v, .. } => Some(v.clone()),
                Store::Record { row, .. } => crate::rows::composite(row).ok(),
                _ => Some(Value::Null),
            }
        };
        let all: Row = r.def.args.iter().enumerate().filter_map(out).collect();
        (!all.is_empty()).then_some(all)
    }

    // ---- variables

    fn alias(&self, i: usize) -> usize {
        match self.vars[i].store {
            Store::Alias(to) => self.alias(to),
            _ => i,
        }
    }

    /// The innermost variable with this name.
    fn named(&self, name: &str) -> Option<usize> {
        self.vars.iter().rposition(|v| &*v.name == name).map(|i| self.alias(i))
    }

    fn find(&self, table: Option<&str>, name: &str) -> Res<Option<Use>> {
        let whole = |i: usize| match &self.vars[i].store {
            Store::Record { .. } => Use::Whole(i),
            _ => Use::Var(i),
        };
        let Some(t) = table else { return Ok(self.named(name).map(whole)) };
        if let Some(i) = self.named(t)
            && let Store::Record { fields, assigned, .. } = &self.vars[i].store
        {
            if name == "*" {
                return Ok(Some(Use::Whole(i)));
            }
            if fields.is_empty() && !assigned {
                return Err(pg_err("55000", format!("record \"{t}\" is not assigned yet"))
                    .detail("The tuple structure of a not-yet-assigned record is indeterminate."));
            }
            return match fields.iter().position(|f| f.name == name) {
                Some(k) => Ok(Some(Use::Field(i, k))),
                None => fail!("42703", "record \"{t}\" has no field \"{name}\""),
            };
        }
        let own = |v: &Variable| &*v.label == t && &*v.name == name;
        Ok(self.vars.iter().rposition(own).map(|i| whole(self.alias(i))))
    }

    fn value(&self, u: Use) -> Value {
        match u {
            Use::Var(i) => match &self.vars[i].store {
                Store::One { v, .. } | Store::Cursor { v, .. } => v.clone(),
                _ => Value::Null,
            },
            Use::Field(i, k) => match &self.vars[i].store {
                Store::Record { row, .. } => row.get(k).cloned().unwrap_or_default(),
                _ => Value::Null,
            },
            Use::Whole(_) => Value::Null,
        }
    }

    fn oid(&self, u: Use) -> u32 {
        match u {
            Use::Var(i) => match &self.vars[i].store {
                Store::One { col, .. } => col.wire_oid(),
                _ => 25,
            },
            Use::Field(i, k) => match &self.vars[i].store {
                Store::Record { fields, .. } => fields[k].oid,
                _ => 25,
            },
            Use::Whole(_) => 2249,
        }
    }

    /// Find what the names in something stand for. `visit` calls its argument with every table and name.
    fn uses(&self, visit: impl FnOnce(&mut dyn FnMut(Option<&str>, &str))) -> Res<Uses> {
        // Names without a table come first: they are looked for in this order.
        type List = Vec<(Name, Use)>;
        let (mut plain, mut others): (List, List) = (Vec::new(), Vec::new());
        let (mut shapes, mut tables): (Vec<(usize, Fields)>, Vec<String>) = (Vec::new(), Vec::new());
        let mut failed = Ok(());
        visit(&mut |table, name| {
            let found = match self.find(table, name) {
                Ok(f) => f,
                Err(e) => {
                    failed = Err(e);
                    return;
                }
            };
            let Some(u) = found else { return };
            let add = |list: &mut List, table: &str, name: &str, u: Use| {
                if !list.iter().any(|(n, _)| n.table == table && n.name == name) {
                    list.push((Name { table: table.to_owned(), name: name.to_owned(), oid: self.oid(u) }, u));
                }
            };
            match u {
                Use::Var(i) => match table {
                    None => add(&mut plain, &self.vars[i].label, name, u),
                    Some(t) => add(&mut others, t, name, u),
                },
                Use::Field(i, _) => {
                    add(&mut others, table.unwrap_or_default(), name, u);
                    if let Store::Record { fields, .. } = &self.vars[i].store {
                        shapes.push((i, Arc::clone(fields)));
                    }
                }
                Use::Whole(i) => {
                    let Store::Record { fields, assigned, .. } = &self.vars[i].store else { return };
                    let own = if name == "*" { table.unwrap_or_default() } else { name };
                    if fields.is_empty() && !assigned {
                        failed = Err(pg_err("55000", format!("record \"{own}\" is not assigned yet")));
                        return;
                    }
                    for (k, f) in fields.iter().enumerate() {
                        add(&mut others, own, &f.name, Use::Field(i, k));
                    }
                    if !tables.iter().any(|t| t == own) {
                        tables.push(own.to_owned());
                    }
                    shapes.push((i, Arc::clone(fields)));
                }
            }
        });
        failed?;
        plain.append(&mut others);
        let (cols, places) = plain.into_iter().unzip();
        Ok(Uses { names: Arc::new(Names { cols, tables, nested: true, ..Names::default() }), places, shapes })
    }

    fn holds(&self, u: &Uses) -> bool {
        u.shapes.iter().all(|(i, was)| {
            matches!(self.vars.get(*i).map(|v| &v.store), Some(Store::Record { fields, .. }) if Arc::ptr_eq(fields, was))
        })
    }

    /// Definitions may have changed since the last statement.
    fn refresh(&mut self) {
        let version = self.s.db.version();
        if version != self.version {
            self.version = version;
            self.params = Params { now: self.params.now, vars_first: self.variables_first, ..Params::of(self.s) };
            self.known.bound.iter_mut().for_each(|b| *b = None);
            self.known.types.clear();
        }
    }

    // ---- expressions

    fn bind(&mut self, e: &Expr) -> Res<Bound> {
        let mut e = e.clone();
        expand::expr(&self.s.db, &mut e)?;
        let uses = self.uses(|f| {
            e.walk(&mut |x| {
                if let Expr::Col { table, name } = x {
                    f(table.as_deref(), name);
                }
            });
        })?;
        let none = Outer::default();
        let scope = Scope { names: Names::clone(&uses.names), lenient: false, outer: &none, params: &self.params };
        let expr = scope.bind(&e)?;
        Ok(Bound { live: needs_session(&expr), expr, uses })
    }

    fn eval(&mut self, f: &Formula) -> Res<Value> {
        let e = match &f.what {
            What::Query(stmt) => return self.first(f.id, stmt),
            What::Expr(e) => e,
        };
        if let Expr::Lit(v) = e {
            return Ok(v.clone());
        }
        if let Some(b) = &self.known.bound[f.id]
            && self.holds(&b.uses)
        {
            let b = Arc::clone(b);
            return self.calculate(&b);
        }
        let subquery = |x: &Expr| matches!(x, Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. });
        if e.any(subquery) {
            let stmt = match &self.known.queries[f.id] {
                Some(q) => Arc::clone(q),
                None => {
                    let items = vec![SelectItem::Expr { expr: e.clone(), alias: None }];
                    let q = Arc::new(Stmt::Select(Box::new(SelectStmt { items, ..SelectStmt::default() })));
                    self.known.queries[f.id] = Some(Arc::clone(&q));
                    q
                }
            };
            return self.first(f.id, &stmt);
        }
        self.refresh();
        let b = Arc::new(self.bind(e)?);
        // What depends on the time is calculated while names are looked up.
        let timely = |x: &Expr| match x {
            Expr::Call(c) => c.func == Func::Now,
            Expr::Col { table: None, name } => name.starts_with("current_") || name.starts_with("local"),
            _ => false,
        };
        if !e.any(timely) {
            self.known.bound[f.id] = Some(Arc::clone(&b));
        }
        self.calculate(&b)
    }

    fn calculate(&mut self, b: &Bound) -> Res<Value> {
        let row: Row = b.uses.places.iter().map(|u| self.value(*u)).collect();
        if !b.live {
            return value(&b.expr, &row);
        }
        let none = Outer::default();
        let params = std::mem::take(&mut self.params);
        let scope = Scope { names: Names::clone(&b.uses.names), lenient: false, outer: &none, params: &params };
        let v = eval_live(&mut Cx { s: self.s, params: &params }, &scope, &b.expr, &row);
        self.params = params;
        v
    }

    fn truth(&mut self, f: &Formula) -> Res<bool> {
        let v = self.eval(f)?;
        match v.as_bool() {
            _ if v.is_null() => Ok(false),
            Some(b) => Ok(b),
            None => fail!("22P02", "invalid input syntax for type boolean: \"{}\"", v.to_str()),
        }
    }

    fn whole_number(&mut self, f: &Formula, what: &str) -> Res<i64> {
        let v = self.eval(f)?;
        if v.is_null() {
            fail!("22004", "{what} of FOR loop cannot be null");
        }
        match coerce_col(v, &ColDef::new("", TypeId::Int4))? {
            Value::Int(n) => Ok(n),
            _ => fail!("22P02", "{what} of FOR loop is no integer"),
        }
    }

    /// The first value of a query.
    fn first(&mut self, id: usize, stmt: &Stmt) -> Res<Value> {
        let r = self.query(id, stmt)?;
        if r.rows.len() > 1 {
            fail!("21000", "query \"SELECT ...\" returned more than one row");
        }
        Ok(r.rows.into_iter().next().and_then(|r| r.into_iter().next()).unwrap_or_default())
    }

    // ---- statements of SQL

    fn query(&mut self, id: usize, stmt: &Stmt) -> Res<QueryResult> {
        let known = self.known.uses[id].as_ref().filter(|u| self.holds(u)).map(Arc::clone);
        let uses = match known {
            Some(u) => u,
            None => {
                let u = Arc::new(self.uses(|f| {
                    expand::visit_stmt(stmt, &mut |p| match p {
                        Part::Expr(Expr::Col { table, name }) => f(table.as_deref(), name),
                        Part::Star(t) => f(Some(t), "*"),
                        _ => {}
                    });
                })?);
                self.known.uses[id] = Some(Arc::clone(&u));
                u
            }
        };
        let row = uses.places.iter().map(|u| self.value(*u)).collect();
        self.run_with(stmt, Some(Outer { names: Arc::clone(&uses.names), row }))
    }

    fn run_with(&mut self, stmt: &Stmt, vars: Option<Outer>) -> Res<QueryResult> {
        self.refresh();
        self.params.vars = vars.map(Arc::new);
        let r = self.s.exec_inside(stmt, &self.params, self.volatile);
        self.params.vars = None;
        let mut r = r?;
        r.notices.drain(..).for_each(|n| self.s.tell(n));
        if r.stream.is_some() {
            fail!("0A000", "cannot COPY to/from client in PL/pgSQL");
        }
        Ok(r)
    }

    /// EXECUTE: a text with values for `$1` and so on.
    fn dynamic(&mut self, text: &Formula, using: &[Formula]) -> Res<QueryResult> {
        let sql = self.eval(text)?;
        if sql.is_null() {
            fail!("22004", "query string argument of EXECUTE is null");
        }
        let (mut values, mut cols, mut row, mut tables) = (Vec::new(), Vec::new(), Row::new(), Vec::new());
        for (i, f) in using.iter().enumerate() {
            // The fields of a record can be reached with `($1).name`.
            if let Some((fields, own)) = self.record_in(f) {
                let table = format!("${}", i + 1);
                let names = fields.iter().map(|f| Name { table: table.clone(), name: f.name.clone(), oid: f.oid });
                cols.extend(names);
                row.extend(own.iter().cloned());
                tables.push(table);
                values.push(crate::rows::composite(&own)?);
                continue;
            }
            values.push(self.eval(f)?);
        }
        let all = crate::parser::parse(sql.to_str().as_str().as_bytes())?;
        let mut last = QueryResult::default();
        for stmt in &all {
            if matches!(stmt, Stmt::Begin { .. } | Stmt::Commit | Stmt::Rollback | Stmt::Savepoint(_)) {
                fail!("0A000", "EXECUTE of transaction commands is not implemented");
            }
            self.params.values.clone_from(&values);
            let names = Arc::new(Names { cols: cols.clone(), tables: tables.clone(), ..Names::default() });
            let vars = (!cols.is_empty()).then(|| Outer { names, row: row.clone() });
            let r = self.run_with(stmt, vars);
            self.params.values.clear();
            last = r?;
        }
        Ok(last)
    }

    /// The record that an expression consists of.
    fn record_in(&self, f: &Formula) -> Option<(Fields, Row)> {
        let What::Expr(Expr::Col { table, name }) = &f.what else { return None };
        let Ok(Some(Use::Whole(i))) = self.find(table.as_deref(), name) else { return None };
        match &self.vars[i].store {
            Store::Record { fields, row, .. } => Some((Arc::clone(fields), row.clone())),
            _ => None,
        }
    }

    /// An expression as a row. `None`: it is NULL.
    fn row_of(&mut self, f: &Formula, wanted: &Fields) -> Res<Option<(Fields, Row)>> {
        if let Some(r) = self.record_in(f) {
            return Ok(Some(r));
        }
        let stmt = match &f.what {
            What::Expr(Expr::Lit(Value::Null)) => return Ok(None),
            What::Query(stmt) => Some(Stmt::clone(stmt)),
            What::Expr(Expr::Row(items)) => {
                let items = items.iter().map(|e| SelectItem::Expr { expr: e.clone(), alias: None }).collect();
                Some(Stmt::Select(Box::new(SelectStmt { items, ..SelectStmt::default() })))
            }
            What::Expr(Expr::Call(c)) if c.func == Func::Unknown => {
                let f =
                    Functions { calls: vec![Call::clone(c)], alias: "f".into(), cols: Vec::new(), ordinality: false };
                let from = Some(TableRef::Function(Arc::new(f)));
                Some(Stmt::Select(Box::new(SelectStmt {
                    items: vec![SelectItem::Star],
                    from,
                    ..SelectStmt::default()
                })))
            }
            What::Expr(_) => None,
        };
        if let Some(stmt) = stmt {
            self.known.uses[f.id] = None;
            let r = self.query(f.id, &stmt)?;
            self.known.uses[f.id] = None;
            let Some(row) = r.rows.into_iter().next() else { return Ok(None) };
            if row.len() > 1 || wanted.len() == 1 {
                return Ok(Some((Arc::new(r.cols.iter().map(plain_field).collect()), row)));
            }
            return Ok(taken_apart(&row[0], wanted.len()).map(|r| (Arc::clone(wanted), r)));
        }
        let v = self.eval(f)?;
        if v.is_null() {
            return Ok(None);
        }
        match taken_apart(&v, wanted.len()) {
            Some(row) => Ok(Some((Arc::clone(wanted), row))),
            None => fail!("42804", "cannot assign non-composite value to a record variable"),
        }
    }

    // ---- assignments

    fn set_found(&mut self, yes: bool) {
        if let Store::One { v, .. } = &mut self.vars[0].store {
            *v = Value::Bool(yes);
        }
    }

    fn set_record(&mut self, i: usize, new: Option<(Fields, Row)>) -> Res<()> {
        let Store::Record { fields, row, assigned, fixed } = &mut self.vars[i].store else { return Ok(()) };
        if *fixed {
            let Some((_, mut vals)) = new else {
                row.iter_mut().for_each(|v| *v = Value::Null);
                return Ok(());
            };
            // Columns that are missing are NULL, and those beyond the end do not matter.
            vals.resize(fields.len(), Value::Null);
            for (k, v) in vals.into_iter().enumerate() {
                row[k] = match &fields[k].col {
                    Some(c) => coerce_col(v, c)?,
                    None => v,
                };
            }
            *assigned = true;
        } else if let Some((f, r)) = new {
            let plain = |f: &Field| Field { col: None, ..f.clone() };
            // The fields of a table do not limit what a record can take.
            *fields = if f.iter().any(|f| f.col.is_some()) { Arc::new(f.iter().map(plain).collect()) } else { f };
            (*row, *assigned) = (r, true);
        } else {
            row.iter_mut().for_each(|v| *v = Value::Null);
            *assigned = true;
        }
        Ok(())
    }

    /// The record that a target is, if it is one as a whole.
    fn record_target(&self, t: &Target) -> Option<(usize, Fields)> {
        let found = match t.path.as_slice() {
            [name] => self.find(None, name),
            [label, name] => self.find(Some(label), name),
            _ => return None,
        };
        let Ok(Some(Use::Whole(i))) = found else { return None };
        match &self.vars[i].store {
            Store::Record { fields, .. } if t.index.is_empty() => Some((i, Arc::clone(fields))),
            _ => None,
        }
    }

    fn assign(&mut self, t: &Target, f: &Formula) -> Res<()> {
        if let Some((i, fields)) = self.record_target(t) {
            let row = self.row_of(f, &fields)?;
            return self.set_record(i, row);
        }
        let v = self.eval(f)?;
        self.put(t, v)
    }

    fn put(&mut self, t: &Target, mut v: Value) -> Res<()> {
        let found = match t.path.as_slice() {
            [name] => self.find(None, name)?,
            [a, name] => self.find(Some(a), name)?,
            [label, a, name] => match self.find(Some(label), a)? {
                Some(Use::Whole(_)) => self.find(Some(a), name)?,
                _ => None,
            },
            _ => None,
        };
        let Some(u) = found else { fail!("42601", "\"{}\" is not a known variable", t.path.join(".")) };
        if !t.index.is_empty() {
            let mut args = vec![self.value(u), v];
            for f in &t.index {
                args.push(self.eval(f)?);
            }
            v = crate::scalar::call(Func::SetElem, "", &args)?;
        }
        match u {
            Use::Var(i) => {
                let var = &mut self.vars[i];
                if var.constant {
                    fail!("42601", "variable \"{}\" is declared CONSTANT", var.name);
                }
                match &mut var.store {
                    Store::One { col, v: to } => {
                        let v = coerce_col(v, col)?;
                        if var.not_null && v.is_null() {
                            let name = &var.name;
                            fail!("22004", "null value cannot be assigned to variable \"{name}\" declared NOT NULL");
                        }
                        *to = v;
                    }
                    Store::Cursor { v: to, .. } => *to = v,
                    _ => {}
                }
            }
            Use::Field(i, k) => {
                if let Store::Record { fields, row, .. } = &mut self.vars[i].store {
                    row[k] = match &fields[k].col {
                        Some(c) => coerce_col(v, c)?,
                        None => crate::rows::typed(v, fields[k].oid)?,
                    };
                }
            }
            Use::Whole(_) => fail!("42804", "cannot assign non-composite value to a record variable"),
        }
        Ok(())
    }

    fn put_row(&mut self, targets: &[Target], cols: &[OutCol], row: Option<Row>) -> Res<()> {
        if let [t] = targets
            && let Some((i, _)) = self.record_target(t)
        {
            let fields: Fields = Arc::new(cols.iter().map(plain_field).collect());
            let row = row.unwrap_or_else(|| vec![Value::Null; cols.len()]);
            return self.set_record(i, Some((fields, row)));
        }
        let mut row = row.unwrap_or_default().into_iter();
        targets.iter().try_for_each(|t| self.put(t, row.next().unwrap_or_default()))
    }

    /// INTO
    fn into(&mut self, into: &Into, r: QueryResult) -> Res<()> {
        if into.strict && r.rows.is_empty() {
            fail!("P0002", "query returned no rows");
        }
        if into.strict && r.rows.len() > 1 {
            return Err(pg_err("P0003", "query returned more than one row")
                .hint("Make sure the query returns a single row, or use LIMIT 1."));
        }
        let row = r.rows.into_iter().next();
        self.put_row(&into.targets, &r.cols, row)
    }

    // ---- control

    fn declare(&mut self, b: &Block) -> Res<()> {
        for v in &b.vars {
            let address = std::ptr::from_ref(v) as usize;
            let mut kind = None;
            let store = match &v.kind {
                VarKind::Alias(name) => match self.named(name) {
                    Some(i) => Store::Alias(i),
                    None => fail!("42704", "variable \"{name}\" does not exist"),
                },
                VarKind::Cursor(args, query) => {
                    let mut cols = Vec::new();
                    for (name, ty) in args {
                        match declared(&self.s.db, name, ty)? {
                            Declared::Plain(c) => cols.push(*c),
                            _ => cols.push(ColDef::new(name.as_str(), TypeId::Text)),
                        }
                    }
                    Store::Cursor { args: Arc::new(cols), query: Arc::clone(query), v: Value::Null }
                }
                VarKind::Type(ty) => {
                    let d = match self.known.types.get(&address) {
                        Some(d) => Arc::clone(d),
                        None => {
                            let d = Arc::new(self.declared(&v.name, ty)?);
                            self.known.types.insert(address, Arc::clone(&d));
                            d
                        }
                    };
                    let store = match &*d {
                        Declared::Plain(c) => Store::One { col: Arc::new(ColDef::clone(c)), v: Value::Null },
                        Declared::Row(cols) => {
                            let fields: Fields = Arc::new(cols.iter().map(field_of).collect());
                            let row = vec![Value::Null; fields.len()];
                            Store::Record { fields, row, assigned: true, fixed: true }
                        }
                        Declared::Record => {
                            Store::Record { fields: Arc::default(), row: Row::new(), assigned: false, fixed: false }
                        }
                        _ => fail!("0A000", "variable \"{}\" has pseudo-type {ty}", v.name),
                    };
                    kind = Some(d);
                    store
                }
            };
            // The expression does not see the variable itself.
            let first = match (&v.default, &store) {
                (Some(f), Store::Record { fields, .. }) => Some(Err(self.row_of(f, &Arc::clone(fields))?)),
                (Some(f), _) => Some(Ok(self.eval(f)?)),
                _ => None,
            };
            drop(kind);
            self.push(&b.label, &v.name, store, false);
            let at = self.vars.len() - 1;
            match first {
                Some(Ok(x)) => {
                    if v.not_null && x.is_null() {
                        let name = &v.name;
                        fail!("22004", "null value cannot be assigned to variable \"{name}\" declared NOT NULL");
                    }
                    if let Store::One { col, v: to } = &mut self.vars[at].store {
                        *to = coerce_col(x, col)?;
                    }
                }
                Some(Err(row)) => self.set_record(at, row)?,
                None => {}
            }
            (self.vars[at].constant, self.vars[at].not_null) = (v.constant, v.not_null);
        }
        Ok(())
    }

    /// A type, which can also be that of a variable.
    fn declared(&self, name: &str, ty: &str) -> Res<Declared> {
        let low = ty.to_ascii_lowercase();
        if let Some(other) = low.strip_suffix("%type").or(low.strip_suffix("%rowtype")) {
            let path: Vec<&str> = other.split('.').collect();
            let found = match path.as_slice() {
                [x] => self.find(None, x)?,
                [r, x] if self.named(r).is_some() => self.find(Some(r), x)?,
                _ => None,
            };
            match found {
                Some(Use::Var(i)) => {
                    if let Store::One { col, .. } = &self.vars[i].store {
                        return Ok(Declared::Plain(Box::new(ColDef::clone(col))));
                    }
                }
                Some(Use::Field(i, k)) => {
                    if let Store::Record { fields, .. } = &self.vars[i].store
                        && let Some(c) = &fields[k].col
                    {
                        return Ok(Declared::Plain(Box::new(c.clone())));
                    }
                }
                _ => {}
            }
        }
        declared_here(self.s, name, ty).map(|d| d.0)
    }

    fn block(&mut self, b: &Block) -> Res<Flow> {
        crate::stack::check()?;
        let mark = self.vars.len();
        let done =
            self.declare(b).and_then(|()| if b.handlers.is_empty() { self.lines(&b.body) } else { self.guarded(b) });
        self.vars.truncate(mark);
        Ok(match done? {
            Flow::Exit(l) if !l.is_empty() && l == b.label => Flow::Next,
            other => other,
        })
    }

    /// A block whose errors are handled: what it did is taken back then.
    fn guarded(&mut self, b: &Block) -> Res<Flow> {
        self.s.savepoint(MARK);
        let vars = self.vars.len();
        let e = match self.lines(&b.body) {
            Ok(flow) => {
                self.s.release_savepoint(MARK)?;
                return Ok(flow);
            }
            Err(e) => e,
        };
        self.vars.truncate(vars);
        let Some(h) = b.handlers.iter().find(|h| h.codes.iter().any(|c| catches(c, e.code))) else {
            return Err(e);
        };
        self.s.rollback_to(MARK)?;
        self.s.release_savepoint(MARK)?;
        let text = ColDef::new("", TypeId::Text);
        for (name, v) in [("sqlstate", e.code.to_owned()), ("sqlerrm", e.message.to_string())] {
            self.push("", name, Store::One { col: Arc::new(text.clone()), v: Value::text(v) }, true);
        }
        let e = self.explain(e);
        self.errors.push(e);
        let done = self.lines(&h.body);
        self.errors.pop();
        self.vars.truncate(vars);
        done
    }

    fn lines(&mut self, all: &[Line]) -> Res<Flow> {
        for l in all {
            self.line = l.number;
            self.doing = doing(&l.act);
            match self.act(&l.act)? {
                Flow::Next => {}
                other => return Ok(other),
            }
        }
        Ok(Flow::Next)
    }

    /// The body of a loop, once. `Some`: the loop ends like this.
    fn round(&mut self, label: &str, body: &[Line]) -> Res<Option<Flow>> {
        self.s.cell.check()?;
        Ok(match self.lines(body)? {
            Flow::Next => None,
            Flow::Exit(l) if l.is_empty() || l == label => Some(Flow::Next),
            Flow::Continue(l) if l.is_empty() || l == label => None,
            other => Some(other),
        })
    }

    fn source(&mut self, s: &Source) -> Res<QueryResult> {
        match s {
            Source::Query(q) => self.query(q.id, &q.stmt),
            Source::Dynamic(text, using) => self.dynamic(text, using),
            Source::Cursor(name, args) => {
                let Some(i) = self.named(name) else { fail!("42601", "\"{name}\" is not a known variable") };
                let Store::Cursor { args: cols, query, .. } = &self.vars[i].store else {
                    fail!("42601", "cursor FOR loop must use a bound cursor variable");
                };
                let (cols, query) = (Arc::clone(cols), Arc::clone(query));
                if cols.len() != args.len() {
                    fail!("42601", "wrong number of arguments for cursor \"{name}\"");
                }
                let mark = self.vars.len();
                let mut vals = Vec::new();
                for (f, c) in args.iter().zip(cols.iter()) {
                    vals.push(coerce_col(self.eval(f)?, c)?);
                }
                for (v, c) in vals.into_iter().zip(cols.iter()) {
                    self.push(name, &c.name, Store::One { col: Arc::new(c.clone()), v }, false);
                }
                // The places of the arguments depend on where the cursor is used.
                self.known.uses[query.id] = None;
                let r = self.query(query.id, &query.stmt);
                self.known.uses[query.id] = None;
                self.vars.truncate(mark);
                r
            }
        }
    }

    fn act(&mut self, a: &Act) -> Res<Flow> {
        match a {
            Act::Assign(t, f) => self.assign(t, f)?,
            Act::If(arms, other) => {
                for (f, body) in arms {
                    if self.truth(f)? {
                        return self.lines(body);
                    }
                }
                return self.lines(other);
            }
            Act::Case(of, arms, other) => {
                let of = of.as_ref().map(|f| self.eval(f)).transpose()?;
                for (all, body) in arms {
                    for f in all {
                        let hit = match &of {
                            None => self.truth(f)?,
                            Some(v) => binary(BinOp::Eq, v, &self.eval(f)?)?.as_bool() == Some(true),
                        };
                        if hit {
                            return self.lines(body);
                        }
                    }
                }
                return match other {
                    Some(body) => self.lines(body),
                    None => Err(pg_err("20000", "case not found").hint("CASE statement is missing ELSE part.")),
                };
            }
            Act::Loop(label, body) => loop {
                if let Some(end) = self.round(label, body)? {
                    return Ok(end);
                }
            },
            Act::While(label, f, body) => {
                while self.truth(f)? {
                    if let Some(end) = self.round(label, body)? {
                        return Ok(end);
                    }
                }
            }
            Act::Count { label, var, reverse, from, to, step, body } => {
                let (from, to) = (self.whole_number(from, "lower bound")?, self.whole_number(to, "upper bound")?);
                let step = step.as_ref().map_or(Ok(1), |f| self.whole_number(f, "BY value"))?;
                if step <= 0 {
                    fail!("22023", "BY value of FOR loop must be greater than zero");
                }
                let at = self.vars.len();
                let col = Arc::new(ColDef::new(var.as_str(), TypeId::Int4));
                self.push(label, var, Store::One { col, v: Value::Null }, false);
                let (mut n, mut any, mut end) = (from, false, Flow::Next);
                while if *reverse { n >= to } else { n <= to } {
                    any = true;
                    if let Store::One { v, .. } = &mut self.vars[at].store {
                        *v = Value::Int(n);
                    }
                    match self.round(label, body) {
                        Ok(None) => {}
                        Ok(Some(flow)) => {
                            end = flow;
                            break;
                        }
                        Err(e) => {
                            self.vars.truncate(at);
                            return Err(e);
                        }
                    }
                    n = if *reverse { n - step } else { n + step };
                }
                self.vars.truncate(at);
                self.set_found(any);
                return Ok(end);
            }
            Act::Rows { label, targets, source: source @ Source::Cursor(..), body } if !targets.is_empty() => {
                // The loop has a record of its own.
                let r = self.source(source)?;
                let (any, at) = (!r.rows.is_empty(), self.vars.len());
                let fields: Fields = Arc::new(r.cols.iter().map(plain_field).collect());
                let store =
                    Store::Record { fields: Arc::clone(&fields), row: Row::new(), assigned: true, fixed: false };
                self.push(label, &targets[0].path.join("."), store, false);
                for row in r.rows {
                    self.set_record(at, Some((Arc::clone(&fields), row)))?;
                    match self.round(label, body) {
                        Ok(None) => {}
                        Ok(Some(end)) => {
                            self.vars.truncate(at);
                            self.set_found(true);
                            return Ok(end);
                        }
                        Err(e) => {
                            self.vars.truncate(at);
                            return Err(e);
                        }
                    }
                }
                self.vars.truncate(at);
                self.set_found(any);
            }
            Act::Rows { label, targets, source, body } => {
                let r = self.source(source)?;
                let any = !r.rows.is_empty();
                let record = if let [t] = targets.as_slice() { self.record_target(t) } else { None };
                let fields: Fields = Arc::new(r.cols.iter().map(plain_field).collect());
                for row in r.rows {
                    match record {
                        Some((i, _)) => self.set_record(i, Some((Arc::clone(&fields), row)))?,
                        None => self.put_row(targets, &r.cols, Some(row))?,
                    }
                    if let Some(end) = self.round(label, body)? {
                        self.set_found(true);
                        return Ok(end);
                    }
                }
                self.set_found(any);
            }
            Act::Each { label, target, slice, array, body } => {
                let v = self.eval(array)?;
                if v.is_null() {
                    fail!("22004", "FOREACH expression must not be null");
                }
                let all: Vec<Value> = if *slice {
                    let raw = v.to_str();
                    let parts = crate::rows::inner_arrays(raw.as_str());
                    if parts.is_empty() { vec![v.clone()] } else { parts.into_iter().map(Value::text).collect() }
                } else {
                    crate::rows::flat(&v)?.into_iter().map(|x| x.map_or(Value::Null, Value::Text)).collect()
                };
                let any = !all.is_empty();
                for x in all {
                    self.put(target, x)?;
                    if let Some(end) = self.round(label, body)? {
                        self.set_found(true);
                        return Ok(end);
                    }
                }
                self.set_found(any);
            }
            Act::Leave(label, when, again) => {
                if when.as_ref().map_or(Ok(true), |f| self.truth(f))? {
                    return Ok(if *again { Flow::Continue(label.clone()) } else { Flow::Exit(label.clone()) });
                }
            }
            Act::Return(f) => {
                self.give(f.as_ref())?;
                return Ok(Flow::Return);
            }
            Act::ReturnNext(f) => self.give_next(f.as_ref())?,
            Act::ReturnQuery(source) => {
                let r = self.source(source)?;
                self.count = r.rows.len() as i64;
                self.set_found(!r.rows.is_empty());
                let routine = self.set_returning()?;
                self.list.reserve(r.rows.len());
                for row in r.rows {
                    let row = fitted(&routine, row)?;
                    self.list.push(row);
                }
            }
            Act::Raise(r) => self.raise(r)?,
            Act::RaiseAgain => {
                return Err(match self.errors.last() {
                    Some(e) => e.clone(),
                    None => pg_err("0Z002", "RAISE without parameters cannot be used outside an exception handler"),
                });
            }
            Act::Assert(f, text) => {
                let v = self.eval(f)?;
                if v.as_bool() != Some(true) {
                    let text = text.as_ref().map(|t| self.eval(t)).transpose()?.filter(|t| !t.is_null());
                    return Err(pg_err("P0004", text.map_or("assertion failed".to_owned(), |t| t.to_text())));
                }
            }
            Act::Sql(q, into) => {
                let r = self.query(q.id, &q.stmt)?;
                self.after(r, into.as_ref(), true)?;
            }
            Act::Perform(q) => {
                let r = self.query(q.id, &q.stmt)?;
                self.count = r.rows.len() as i64;
                self.set_found(!r.rows.is_empty());
            }
            Act::Execute { text, into, using } => {
                let r = self.dynamic(text, using)?;
                self.after(r, into.as_ref(), false)?;
            }
            Act::Diagnose(items) => {
                for (t, item) in items {
                    let v = self.diagnosis(item);
                    self.put(t, v)?;
                }
            }
            Act::Block(b) => return self.block(b),
            Act::Open { cursor, source } => self.open(cursor, source)?,
            Act::Fetch { cursor, way, into } => {
                let name = self.cursor_name(cursor)?;
                let Some(c) = self.s.cursors.get_mut(&name) else {
                    fail!("34000", "cursor \"{name}\" does not exist");
                };
                let (rows, cols) = (c.go(*way), c.cols.clone());
                self.count = rows.len() as i64;
                self.set_found(!rows.is_empty());
                if let Some(into) = into {
                    self.put_row(&into.targets, &cols, rows.into_iter().next())?;
                }
            }
            Act::Close(cursor) => {
                let name = self.cursor_name(cursor)?;
                if self.s.cursors.remove(&name).is_none() {
                    fail!("34000", "cursor \"{name}\" does not exist");
                }
            }
            Act::Call(c, back, id) => {
                let stmt = Stmt::Call(c.clone());
                let r = self.query(*id, &stmt)?;
                // Values of INOUT arguments go back to the variables that were given for them.
                let Some(row) = r.rows.into_iter().next() else { return Ok(Flow::Next) };
                let routine = crate::exec::procedure(self.s, c)?;
                let outs =
                    routine.def.args.iter().enumerate().filter(|(_, a)| !matches!(a.mode, Mode::In | Mode::Variadic));
                for ((i, _), v) in outs.zip(row) {
                    match back.get(i) {
                        Some(Some(t)) => self.put(t, v)?,
                        _ => fail!(
                            "42601",
                            "procedure parameter is an output parameter but corresponding argument is not writable"
                        ),
                    }
                }
            }
            Act::Commit | Act::Rollback => {
                if self.atomic {
                    fail!("2D000", "invalid transaction termination");
                }
                if !self.s.tx.savepoints.is_empty() {
                    fail!("2D000", "cannot commit while a subtransaction is active");
                }
                self.s.end_inside(matches!(a, Act::Commit))?;
            }
            Act::Nothing => {}
        }
        Ok(Flow::Next)
    }

    /// What follows from a statement of SQL. `says`: FOUND tells about it.
    fn after(&mut self, r: QueryResult, into: Option<&Into>, says: bool) -> Res<()> {
        let changes = ["INSERT", "UPDATE", "DELETE", "COPY", "MERGE"].iter().any(|w| r.tag.starts_with(w));
        self.count = if changes { count_in(&r.tag) } else { r.rows.len() as i64 };
        if says && (changes || into.is_some()) {
            self.set_found(self.count > 0);
        }
        match into {
            Some(into) => self.into(into, r),
            None if says && !r.cols.is_empty() => Err(pg_err("42601", "query has no destination for result data")
                .hint("If you want to discard the results of a SELECT, use PERFORM instead.")),
            None => Ok(()),
        }
    }

    /// RETURN
    fn give(&mut self, f: Option<&Formula>) -> Res<()> {
        let routine = match self.role {
            Role::Block if f.is_some() => fail!("42804", "RETURN cannot have a parameter in function returning void"),
            Role::Block => return Ok(()),
            Role::Trigger(_) => {
                let Some(f) = f else { fail!("42601", "missing expression at or near \";\"") };
                let wanted = match self.named("new").map(|i| &self.vars[i].store) {
                    Some(Store::Record { fields, .. }) => Arc::clone(fields),
                    _ => Arc::default(),
                };
                self.given = self.row_of(f, &wanted)?.map_or(Given::Nothing, |r| Given::Row(r.1));
                return Ok(());
            }
            Role::Function(r) => Arc::clone(r),
        };
        let Some(f) = f else {
            self.given = Given::Nothing;
            return Ok(());
        };
        if routine.def.set {
            return Err(pg_err("42804", "RETURN cannot have a parameter in function returning set")
                .hint("Use RETURN NEXT or RETURN QUERY."));
        }
        self.given = match &routine.shape {
            Shape::Nothing => match &f.what {
                What::Expr(Expr::Lit(Value::Null)) => Given::Nothing,
                _ => fail!("42804", "RETURN cannot have a parameter in function returning void"),
            },
            Shape::One(c) => Given::One(coerce_col(self.eval(f)?, c)?),
            Shape::Any(_) | Shape::Trigger => Given::One(self.eval(f)?),
            Shape::Row(cols) => {
                let wanted: Fields = Arc::new(cols.iter().map(field_of).collect());
                match self.row_of(f, &wanted)? {
                    Some((_, row)) => Given::Row(fitted(&routine, row)?),
                    None => Given::One(Value::Null),
                }
            }
            Shape::Record => match self.row_of(f, &Arc::default())? {
                Some((_, row)) => Given::Row(row),
                None => Given::One(Value::Null),
            },
        };
        Ok(())
    }

    fn set_returning(&self) -> Res<Arc<Routine>> {
        match self.role {
            Role::Function(r) if r.def.set => Ok(Arc::clone(r)),
            _ => fail!("42804", "cannot use RETURN NEXT or RETURN QUERY in a non-SETOF function"),
        }
    }

    fn give_next(&mut self, f: Option<&Formula>) -> Res<()> {
        let routine = self.set_returning()?;
        let row = match (f, &routine.shape) {
            (None, _) => match self.outs(&routine) {
                Some(row) => row,
                None => fail!("42601", "RETURN NEXT must have a parameter"),
            },
            (Some(f), Shape::Row(cols)) => {
                let wanted: Fields = Arc::new(cols.iter().map(field_of).collect());
                self.row_of(f, &wanted)?.map_or_else(|| vec![Value::Null; cols.len()], |r| r.1)
            }
            (Some(f), Shape::Record) => self.row_of(f, &Arc::default())?.map_or_else(Row::new, |r| r.1),
            (Some(f), _) => vec![self.eval(f)?],
        };
        let row = fitted(&routine, row)?;
        self.list.push(row);
        Ok(())
    }

    fn raise(&mut self, r: &Raise) -> Res<()> {
        let mut text = String::new();
        if let Some(format) = &r.format {
            let mut args = r.args.iter();
            let mut rest = format.chars().peekable();
            while let Some(c) = rest.next() {
                if c != '%' {
                    text.push(c);
                } else if rest.peek() == Some(&'%') {
                    rest.next();
                    text.push('%');
                } else if let Some(f) = args.next() {
                    let v = self.eval(f)?;
                    text += if v.is_null() { "<NULL>" } else { "" };
                    text += v.to_str().as_str();
                }
            }
        }
        let mut e = pg_err("P0001", "");
        if let Some(c) = &r.code {
            e.code = known_code(c);
        }
        for (option, f) in &r.using {
            let v = self.eval(f)?;
            if v.is_null() {
                fail!("22004", "RAISE statement option cannot be null");
            }
            let v = v.to_text();
            match option.as_str() {
                "message" => text = v,
                "detail" => e = e.detail(v),
                "hint" => e = e.hint(v),
                "errcode" => match code_of(&v.to_lowercase()) {
                    Some(c) => e.code = c,
                    None if v.len() == 5 => e.code = known_code(&v),
                    None => fail!("42704", "unrecognized exception condition \"{v}\""),
                },
                "constraint" => e = e.constraint(&v),
                "column" => e = e.column(&v),
                "table" => e = e.named_table(&v),
                "schema" => e = e.named_schema(&v),
                _ => {}
            }
        }
        if text.is_empty() && r.format.is_none() {
            text = name_of(e.code).unwrap_or(e.code).to_owned();
        }
        e.message = text.into();
        let severity = match r.level {
            Level::Error => return Err(e),
            Level::Quiet => return Ok(()),
            Level::Info => "INFO",
            Level::Notice => "NOTICE",
            Level::Warning => "WARNING",
        };
        if e.code == "P0001" {
            e.code = if r.level == Level::Warning { "01000" } else { "00000" };
        }
        self.s.tell(Notice::raised(severity, e));
        Ok(())
    }

    /// GET DIAGNOSTICS
    fn diagnosis(&self, item: &str) -> Value {
        let e = self.errors.last();
        let more = |f: &dyn Fn(&crate::error::More) -> &String| {
            Value::text(e.and_then(|e| e.more.as_ref()).map_or(String::new(), |m| f(m).clone()))
        };
        match item {
            "row_count" => Value::Int(self.count),
            "pg_routine_oid" => match self.role {
                Role::Function(r) | Role::Trigger(r) => Value::Int(crate::objects::oid_of(r.id).into()),
                Role::Block => Value::Int(0),
            },
            "pg_context" => {
                let e = self.explain(pg_err("00000", ""));
                Value::text(e.more.map_or(String::new(), |m| m.context))
            }
            "returned_sqlstate" => Value::text(e.map_or("", |e| e.code)),
            "message_text" => Value::text(e.map_or(String::new(), |e| e.message.to_string())),
            "pg_exception_detail" => more(&|m| &m.detail),
            "pg_exception_hint" => more(&|m| &m.hint),
            "pg_exception_context" => more(&|m| &m.context),
            "column_name" => more(&|m| &m.column),
            "constraint_name" => more(&|m| &m.constraint),
            "table_name" => more(&|m| &m.table),
            "schema_name" => more(&|m| &m.schema),
            _ => Value::text(""),
        }
    }

    // ---- cursors

    /// The name of the cursor in a variable, or of one that stands outside of the function.
    fn cursor_name(&self, name: &str) -> Res<String> {
        let Some(i) = self.named(name) else { return Ok(name.to_owned()) };
        match self.value(Use::Var(i)) {
            Value::Null => fail!("22004", "cursor variable \"{name}\" is null"),
            v => Ok(v.to_text()),
        }
    }

    fn open(&mut self, cursor: &str, source: &Source) -> Res<()> {
        let Some(i) = self.named(cursor) else { fail!("42601", "\"{cursor}\" is not a known variable") };
        let name = match self.value(Use::Var(i)) {
            Value::Null => {
                self.s.portals += 1;
                format!("<unnamed portal {}>", self.s.portals)
            }
            v => v.to_text(),
        };
        if self.s.cursors.contains_key(&name) {
            fail!("42P03", "cursor \"{name}\" already in use");
        }
        let r = self.source(source)?;
        let depth = self.s.tx.savepoints.len();
        self.s.cursors.insert(name.clone(), Cursor { cols: r.cols, rows: r.rows, at: 0, hold: false, depth });
        if let Store::One { v, .. } | Store::Cursor { v, .. } = &mut self.vars[i].store {
            *v = Value::text(name);
        }
        Ok(())
    }
}

/// A row with the types that a function returns.
fn fitted(r: &Routine, row: Row) -> Res<Row> {
    let wrong = || {
        pg_err("42804", "structure of query does not match function result type")
            .detail("Number of returned columns does not match expected column count.")
    };
    match &r.shape {
        Shape::Row(cols) if cols.len() != row.len() => Err(wrong()),
        Shape::Row(cols) => row.into_iter().zip(cols.iter()).map(|(v, c)| coerce_col(v, c)).collect(),
        Shape::One(_) | Shape::Any(_) if row.len() != 1 => Err(wrong()),
        Shape::One(c) => row.into_iter().map(|v| coerce_col(v, c)).collect(),
        _ => Ok(row),
    }
}

/// What PostgreSQL calls a statement when it says where an error was.
fn doing(a: &Act) -> &'static str {
    match a {
        Act::Assign(..) => "assignment",
        Act::If(..) => "IF",
        Act::Case(..) => "CASE",
        Act::Loop(..) => "LOOP",
        Act::While(..) => "WHILE",
        Act::Count { .. } => "FOR with integer loop variable",
        Act::Rows { .. } => "FOR over SELECT rows",
        Act::Each { .. } => "FOREACH over array",
        Act::Leave(..) => "EXIT",
        Act::Return(_) => "RETURN",
        Act::ReturnNext(_) => "RETURN NEXT",
        Act::ReturnQuery(_) => "RETURN QUERY",
        Act::Raise(_) | Act::RaiseAgain => "RAISE",
        Act::Assert(..) => "ASSERT",
        Act::Sql(..) => "SQL statement",
        Act::Perform(_) => "PERFORM",
        Act::Execute { .. } => "EXECUTE",
        Act::Diagnose(_) => "GET DIAGNOSTICS",
        Act::Block(_) => "statement block",
        Act::Open { .. } => "OPEN",
        Act::Fetch { .. } => "FETCH",
        Act::Close(_) => "CLOSE",
        Act::Call(..) => "CALL",
        Act::Commit => "COMMIT",
        Act::Rollback => "ROLLBACK",
        Act::Nothing => "NULL",
    }
}
