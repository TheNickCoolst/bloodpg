//! Statements that change definitions: tables, indexes, types, views, sequences and the rest. All of them happen in a
//! copy of the catalog that belongs to the transaction, so that a rollback only has to forget it.

use std::sync::Arc;
use std::time::Instant;

use crate::ast::{
    About, Alter, AlterCol, AlterType, CheckDef, Expr, ForeignDef, IndexPart, KeyDef, NewColumn, NewTable, OnCommit,
    SelectStmt, SequenceOptions, Stmt, Thing,
};
use crate::catalog;
use crate::ddl::{NewIndex, beside};
use crate::dml;
use crate::error::{Res, pg_err};
use crate::eval::value;
use crate::exec::{Notice, QueryResult};
use crate::expand::{self, Part};
use crate::fail;
use crate::from::From;
use crate::func::Func;
use crate::names::{Names, OutCol, Outer, Scope, needs_session, row_expr};
use crate::objects::{Counting, Domain, EnumType, Event, Kind, Object, Sequence, Space, Timing, View, oid_of};
use crate::parser::{self, Naming, expand_stars, parse_expr, parse_query, parse_type};
use crate::scalar::quote_name;
use crate::schema::{ColDef, Generated, IndexKind, TableSchema, array_elem_oid, plain_name, short_name, sql_type};
use crate::select::{self, Ask, Cx, eval_live};
use crate::session::Session;
use crate::shard::is_key_type;
use crate::table::Table;
use crate::trigger::Firing;
use crate::value::{Row, Value, coerce_col};

mod routines;
mod users;

/// Names are cut off behind this many bytes.
const LONGEST: usize = 63;

/// Run a statement that changes definitions, in a transaction of its own if none is open.
pub fn run(cx: &mut Cx, stmt: &Stmt) -> Res<QueryResult> {
    cx.s.may_write()?;
    cx.s.check_halted()?;
    let own = cx.s.begin_implicit()?;
    cx.s.db.refresh();
    cx.s.fork();
    let r = change(cx, stmt);
    cx.s.note_definitions();
    let r = r.and_then(|r| claim_names(cx.s).map(|()| r));
    cx.s.end_implicit(own, r)
}

/// Nobody else may change what has a name, or give this name to something, before the transaction ends.
fn claim(s: &mut Session, space: Space, name: &str) -> Res<()> {
    let (me, start) = (s.tx_id(), Instant::now());
    while let Some(other) = s.db.reserve(space, name, me) {
        let db = Arc::clone(&s.db);
        s.wait_for(other, start, || db.reserve(space, name, me).is_some())?;
    }
    Ok(())
}

/// Something that is about to be changed, as the last change has left it, with its table if it is a materialized view.
/// Nobody else can change it before the transaction ends. `None`: it is gone.
fn kept(s: &mut Session, o: &Arc<Object>) -> Res<Option<Arc<Object>>> {
    let mut o = Arc::clone(o);
    loop {
        claim(s, o.space(), &o.name)?;
        s.db.refresh();
        let Some(now) = s.db.object_by_id(o.id) else { return Ok(None) };
        if now.name == o.name {
            if matches!(&now.kind, Kind::View(v) if v.materialized)
                && let Some(t) = s.db.table(&now.name)
            {
                hold(s, &t)?;
            }
            return Ok(Some(now));
        }
        // It has got another name in the meantime.
        o = now;
    }
}

/// The same for something that has to be there.
fn kept_here(s: &mut Session, o: &Arc<Object>) -> Res<Arc<Object>> {
    if let Some(now) = kept(s, o)? {
        return Ok(now);
    }
    let name = short_name(&o.name);
    match o.space() {
        Space::Type => fail!("42704", "type \"{name}\" does not exist"),
        Space::Function => fail!("42883", "function {name} does not exist"),
        Space::Schema => fail!("3F000", "schema \"{name}\" does not exist"),
        _ => fail!("42P01", "relation \"{name}\" does not exist"),
    }
}

/// The names of this copy belong to the transaction until it ends.
fn claim_names(s: &mut Session) -> Res<()> {
    for (space, name) in s.db.take_new_names() {
        claim(s, space, &name)?;
        if s.db.is_taken_elsewhere(space, &name) {
            fail!("42P07", "\"{}\" already exists", short_name(&name));
        }
    }
    Ok(())
}

/// A text as it is stored. Names in it mean the same with every search path: without a schema they are in `public`.
fn settled_text(s: &Session, sql: &str, query: bool) -> String {
    let routines = s.db.routines();
    parser::rename(sql, query, |m| {
        if m.name.contains('.') {
            return None;
        }
        let found = match m.of {
            Naming::Relation | Naming::InLiteral => Some(s.inside(&m.name).into_owned()).filter(|n| s.db.is_used(n)),
            Naming::Type => s.type_named(&m.name).map(|o| o.name.clone()),
            Naming::Function if Func::named(&m.name) != Func::Unknown => None,
            Naming::Function => s.in_path(&m.name, |n| !routines.named(n).is_empty()),
        };
        // Temporary tables are only there for the session itself.
        let found = found.filter(|n| n.contains('.') && !n.starts_with("pg_temp_")).map(|n| sql_name(&n))?;
        Some(if m.of == Naming::InLiteral { crate::textfn::quoted(&found) } else { found })
    })
}

/// The statement with all texts that it stores as they are stored, if that is not the same.
fn settle_texts(s: &Session, stmt: &Stmt) -> Option<Stmt> {
    if s.has_plain_names() {
        return None;
    }
    let text = |sql: &mut String| {
        if !sql.is_empty() {
            *sql = settled_text(s, sql, false);
        }
    };
    let column = |c: &mut NewColumn| {
        text(&mut c.def.default_expr);
        text(&mut c.generated);
        c.checks.iter_mut().for_each(|c| text(&mut c.sql));
    };
    let mut stmt = stmt.clone();
    match &mut stmt {
        Stmt::CreateTable(t) => {
            t.cols.iter_mut().for_each(column);
            t.checks.iter_mut().for_each(|c| text(&mut c.sql));
        }
        Stmt::Alter { actions, .. } => {
            for a in actions {
                match a {
                    Alter::AddColumn { col, .. } => column(col),
                    Alter::AddCheck(c) => text(&mut c.sql),
                    Alter::Column { action: AlterCol::SetDefaultExpr(e), .. } => text(e),
                    Alter::Column { action: AlterCol::SetType { using, .. }, .. } => text(using),
                    _ => {}
                }
            }
        }
        Stmt::CreateIndex { parts, pred, .. } => {
            parts.iter_mut().for_each(|p| text(&mut p.sql));
            text(pred);
        }
        Stmt::CreateDomain { domain, .. } => {
            text(&mut domain.default);
            domain.checks.iter_mut().for_each(|c| text(&mut c.1));
        }
        Stmt::CreateView { sql, .. } => *sql = settled_text(s, sql, true),
        Stmt::CreateFunction { function, .. } => {
            Arc::make_mut(function).args.iter_mut().for_each(|a| text(&mut a.default));
        }
        Stmt::CreateTrigger { trigger, .. } => text(&mut trigger.when),
        _ => return None,
    }
    Some(stmt)
}

fn change(cx: &mut Cx, stmt: &Stmt) -> Res<QueryResult> {
    let settled = settle_texts(cx.s, stmt);
    let stmt = settled.as_ref().unwrap_or(stmt);
    let mut out = QueryResult::default();
    out.tag = match stmt {
        Stmt::CreateTable(t) => create_table(cx, t, &mut out)?,
        Stmt::DropTable { names, if_exists, cascade } => {
            drop_tables(cx, names, *if_exists, *cascade, &mut out)?;
            "DROP TABLE".into()
        }
        Stmt::Truncate { names, restart, cascade } => {
            truncate(cx, names, *restart, *cascade, &mut out)?;
            "TRUNCATE TABLE".into()
        }
        Stmt::Alter { what, table, if_exists, actions } => {
            alter(cx, table, *if_exists, actions, &mut out)?;
            format!("ALTER {what}")
        }
        Stmt::RenameSchema { name, new } => {
            rename_schema(cx, name, new)?;
            "ALTER SCHEMA".into()
        }
        Stmt::CreateIndex { name, if_not_exists, unique, table, parts, kind, pred } => {
            let new = Index { name, if_not_exists: *if_not_exists, unique: *unique, parts, kind: *kind, pred };
            create_index(cx, table, &new, &mut out)?;
            "CREATE INDEX".into()
        }
        Stmt::DropIndex { names, if_exists, cascade } => {
            for n in names {
                drop_index(cx, n, *if_exists, *cascade, &mut out)?;
            }
            "DROP INDEX".into()
        }
        Stmt::RenameIndex { name, new, if_exists } => {
            let inside = index_name(cx.s, name);
            match cx.s.db.index_table(&inside) {
                Some(t) => {
                    hold(cx.s, &t)?;
                    cx.s.db.rename_index_to(&inside, &beside(&inside, new))?;
                }
                None if let Some(t) = cx.s.db.pkey_table(&inside) => {
                    hold(cx.s, &t)?;
                    cx.s.db.rename_hidden(latest(cx.s, t.id)?, Some(&beside(&inside, new)), None)?;
                }
                None if *if_exists => skipping(&mut out, "relation", name),
                None => fail!("42P01", "relation \"{name}\" does not exist"),
            }
            "ALTER INDEX".into()
        }
        Stmt::CreateType { name, labels } => {
            create_enum(cx, name, labels)?;
            "CREATE TYPE".into()
        }
        Stmt::AlterType { name, what, action } => {
            alter_type(cx, name, action, &mut out)?;
            format!("ALTER {what}")
        }
        Stmt::CreateDomain { name, domain } => {
            create_domain(cx, name, domain)?;
            "CREATE DOMAIN".into()
        }
        Stmt::CreateSchema { name, if_not_exists } => {
            create_schema(cx, name, *if_not_exists, &mut out)?;
            "CREATE SCHEMA".into()
        }
        Stmt::CreateView { .. } => create_view(cx, stmt, &mut out)?,
        Stmt::RefreshView { name, with_data } => {
            refresh_view(cx, name, *with_data)?;
            "REFRESH MATERIALIZED VIEW".into()
        }
        Stmt::CreateSequence { name, if_not_exists, options } => {
            create_sequence(cx, name, *if_not_exists, options, &mut out)?;
            "CREATE SEQUENCE".into()
        }
        Stmt::AlterSequence { name, if_exists, options, rename } => {
            alter_sequence(cx, name, *if_exists, options, rename.as_deref(), &mut out)?;
            "ALTER SEQUENCE".into()
        }
        Stmt::CreateFunction { name, replace, function } => {
            routines::create_function(cx, name, *replace, function)?;
            if function.procedure { "CREATE PROCEDURE" } else { "CREATE FUNCTION" }.into()
        }
        Stmt::AlterFunction { name, args, action } => {
            routines::alter_function(cx, name, args.as_deref(), action)?;
            "ALTER FUNCTION".into()
        }
        Stmt::DropFunction { procedure, names, if_exists, cascade } => {
            for (n, args) in names {
                routines::drop_function(cx, *procedure, (n, args.as_deref()), *if_exists, *cascade, &mut out)?;
            }
            match procedure {
                Some(true) => "DROP PROCEDURE",
                Some(false) => "DROP FUNCTION",
                None => "DROP ROUTINE",
            }
            .into()
        }
        Stmt::CreateTrigger { table, function, replace, trigger } => {
            routines::create_trigger(cx, table, function, *replace, trigger)?;
            "CREATE TRIGGER".into()
        }
        Stmt::DropTrigger { name, table, if_exists } => {
            routines::drop_trigger(cx, name, table, *if_exists, &mut out)?;
            "DROP TRIGGER".into()
        }
        Stmt::RenameTrigger { name, table, new } => {
            routines::rename_trigger(cx, name, table, new)?;
            "ALTER TRIGGER".into()
        }
        Stmt::Drop { thing, names, if_exists, cascade } => {
            for n in names {
                drop_thing(cx, *thing, n, *if_exists, *cascade, &mut out)?;
            }
            format!("DROP {}", thing.sql())
        }
        Stmt::Comment { about, name, part, text } => {
            comment(cx, *about, name, part, text.as_deref())?;
            "COMMENT".into()
        }
        _ => fail!("XX000", "this statement does not change definitions"),
    };
    Ok(out)
}

// ---- helpers

/// `IF EXISTS` and nothing is there.
fn skipping(out: &mut QueryResult, what: &str, name: &str) {
    let text = format!("{what} \"{}\" does not exist, skipping", short_name(name));
    out.notices.push(Notice::new("00000", text));
}

/// `IF NOT EXISTS` and it is there.
fn there_already(out: &mut QueryResult, what: &str, name: &str) {
    let text = format!("{what} \"{}\" already exists, skipping", short_name(name));
    out.notices.push(Notice::new("42P07", text));
}

/// Keep others from changing rows of a table, and go on with what they have committed before.
fn hold(s: &mut Session, t: &Arc<Table>) -> Res<()> {
    s.hold_table(t, true)?;
    s.db.refresh();
    Ok(())
}

/// A table that is about to be changed.
fn held(s: &mut Session, name: &str) -> Res<Arc<Table>> {
    loop {
        let t = s.find_table(name)?;
        hold(s, &t)?;
        // The name can mean something else by now.
        if let Some(now) = s.table(name).filter(|now| now.id == t.id) {
            return Ok(now);
        }
    }
}

/// The table as the last change has left it.
fn latest(s: &Session, id: u32) -> Res<Arc<Table>> {
    s.db.table_by_id(id).ok_or_else(|| pg_err("42P01", "the table does not exist any more"))
}

/// Tables with foreign keys to this one change with it.
fn hold_children(s: &mut Session, id: u32) -> Res<()> {
    for (child, _) in s.db.referencing(id) {
        hold(s, &child)?;
    }
    Ok(())
}

/// A name of several parts that is not too long: the longer part is cut first, as PostgreSQL does it.
pub fn joined_name(table: &str, middle: &str, end: &str) -> String {
    let (mut a, mut b) = (table.to_owned(), middle.to_owned());
    let size = |a: &str, b: &str| a.len() + b.len() + end.len() + if b.is_empty() { 1 } else { 2 };
    while size(&a, &b) > LONGEST {
        if a.len() > b.len() {
            a.pop()
        } else {
            b.pop()
        };
    }
    if b.is_empty() { format!("{a}_{end}") } else { format!("{a}_{b}_{end}") }
}

/// A name inside as SQL: `"My Schema"."t"`.
pub fn sql_name(inside: &str) -> String {
    match inside.split_once('.') {
        Some((s, n)) => format!("{}.{}", quote_name(s), quote_name(n)),
        None => quote_name(inside),
    }
}

/// The name inside of an index as a statement names it.
fn index_name(s: &Session, name: &str) -> String {
    s.inside(name).into_owned()
}

/// Names of types are looked for in the search path as well.
fn resolve(s: &Session, c: &mut ColDef) -> Res<()> {
    if !c.is_built_in() && !c.decl().contains('.') {
        let (base, array) = match c.decl().strip_suffix("[]") {
            Some(b) => (b.to_owned(), "[]"),
            None => (c.decl().to_owned(), ""),
        };
        let found = s.type_in_path(&base)?;
        if *found != *base {
            let (keep, found) = (c.clone(), format!("{found}{array}"));
            c.set_decl(&found);
            c.take_rule(&keep);
        }
    }
    s.db.resolve_type(c, true)
}

/// The function with this name. `types`: those of its arguments; without them there may only be one.
pub fn function_named(s: &Session, name: &str, types: Option<&str>) -> Res<Option<Arc<Object>>> {
    match types {
        Some(t) => Ok(routines::for_comment(s, name, &t.replace(',', ", ").replace("  ", " ")).ok()),
        None => routines::only_one(s, name),
    }
}

/// A type by its number in the catalog, as a column has it.
fn column_of(s: &Session, name: &str, oid: u32) -> Res<ColDef> {
    let of = |oid: u32| match sql_type(oid) {
        Some(t) => Some(t.sql.to_owned()),
        None => crate::objects::id_of(oid.into()).and_then(|id| s.db.object_by_id(id)).map(|o| sql_name(&o.name)),
    };
    let decl = match (of(oid), array_elem_oid(oid)) {
        (Some(d), _) => d,
        (None, 0) => "text".to_owned(),
        (None, e) => of(e).map_or("text".to_owned(), |d| format!("{d}[]")),
    };
    let (ty, decl, _) = parse_type(&decl)?;
    let mut c = ColDef::new(name, ty);
    c.set_decl(&decl);
    s.db.resolve_type(&mut c, false)?;
    Ok(c)
}

// ---- CREATE TABLE

/// A column as the catalog keeps it.
fn column(s: &Session, c: &NewColumn) -> Res<ColDef> {
    let mut def = c.def.clone();
    resolve(s, &mut def)?;
    let name = &c.def.name;
    if !c.generated.is_empty() {
        if def.has_default() {
            fail!("42601", "both default and generation expression specified for column \"{name}\"");
        }
        check_immutable(s, &c.generated, "generation expression is not immutable")?;
        let expr = Arc::new(Expr::Lit(Value::Null));
        def.generated = Some(Generated { sql: c.generated.clone(), expr, cols: Vec::new() });
    }
    if !def.default_expr.is_empty() {
        check_default(s, &def.default_expr)?;
    } else if !def.default.is_null() {
        let text = |_| {
            let m = format!("column \"{name}\" cannot have the default \"{}\"", def.default.to_str());
            pg_err("42804", m)
        };
        coerce_col(def.default.clone(), &def).map_err(text)?;
    }
    Ok(def)
}

/// An index or a generated column needs the same value for the same row at any time.
fn check_immutable(s: &Session, sql: &str, wrong: &'static str) -> Res<()> {
    let routines = s.db.routines();
    let varies = |x: &Expr| {
        let Expr::Call(c) = x else { return false };
        let own = || routines.named(&c.name).iter().any(|r| r.def.volatility != crate::objects::Volatility::Immutable);
        match c.func {
            Func::Unknown => own(),
            Func::Now => true,
            f => f.kind() == crate::func::Kind::Live && !f.is_stable(),
        }
    };
    if parse_expr(sql)?.any(varies) { Err(pg_err("42P17", wrong)) } else { Ok(()) }
}

/// DEFAULT as SQL: does it make sense?
fn check_default(s: &Session, sql: &str) -> Res<()> {
    let mut e = parse_expr(sql)?;
    expand::expr(&s.db, &mut e)?;
    if let Some(name) = parser::sequence_in_default(&e) {
        // pg_dump makes the sequences of serial columns first, and bloodpg may have made one of them with its table.
        catalog::sequence(s, &Value::text(crate::catalog::in_schema(plain_name(&name))))?;
    }
    if e.any(|x| matches!(x, Expr::Col { table, name } if table.is_some() || !name.starts_with("current_") && !name.starts_with("local"))) {
        fail!("0A000", "cannot use column reference in DEFAULT expression");
    }
    if e.any(|x| matches!(x, Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. })) {
        fail!("0A000", "cannot use subquery in DEFAULT expression");
    }
    if e.has_aggregate() || e.has_window() || select::spreads(&e) {
        fail!("42803", "aggregate, window and set-returning functions are not allowed in DEFAULT expressions");
    }
    let (none, params) = (Outer::default(), crate::names::Params::of(s));
    Scope { names: Names::default(), lenient: false, outer: &none, params: &params }.bind(&e).map(drop)
}

/// Generated columns cannot be made of each other.
fn check_generated(s: &TableSchema) -> Res<()> {
    for c in &s.cols {
        let Some(g) = &c.generated else { continue };
        if let Some(x) = g.cols.iter().map(|i| &s.cols[*i]).find(|x| x.generated.is_some()) {
            fail!("42P17", "cannot use generated column \"{}\" in column generation expression", x.name);
        }
    }
    Ok(())
}

/// A column that counts. One in each table simply goes on from its largest number; every other one, and one that counts
/// in another way, has a sequence of its own. Returns how that counts.
fn counter(def: &mut ColDef, given: Option<Counting>, taken: &mut bool) -> Option<Counting> {
    if !def.is_serial {
        return None;
    }
    let plain = Counting { max: parser::largest(def).unwrap_or(i64::MAX), ..Counting::default() };
    let c = given.unwrap_or(plain);
    if !*taken && c == plain {
        *taken = true;
        return None;
    }
    def.is_serial = false;
    Some(c)
}

/// Make the sequence of a column, and its default. The table can still be on its way.
fn own_sequence(s: &Session, table: &str, def: &mut ColDef, given: Option<&String>) -> Res<String> {
    let name = match given {
        Some(n) => {
            let n = beside(table, short_name(n));
            if s.db.is_used(&n) {
                fail!("42P07", "relation \"{}\" already exists", short_name(&n));
            }
            n
        }
        None => s.db.free_name(&beside(table, &joined_name(short_name(table), &def.name, "seq"))),
    };
    def.default_expr = format!("nextval('{}'::regclass)", sql_name(&name).replace('\'', "''"));
    Ok(name)
}

fn put_sequence(s: &Session, name: &str, counting: Counting, owner: Option<(u32, String)>) -> Res<()> {
    let o = s.db.new_object(name, Kind::Sequence(Arc::new(Sequence::new(counting, owner))));
    s.db.put_object(o)
}

fn create_table(cx: &mut Cx, n: &NewTable, out: &mut QueryResult) -> Res<String> {
    let name = cx.s.new_name(&n.name, n.is_temp)?;
    if cx.s.db.is_used(&name) {
        if n.if_not_exists {
            there_already(out, "relation", &name);
            return Ok("CREATE TABLE".into());
        }
        fail!("42P07", "relation \"{}\" already exists", short_name(&name));
    }
    let is_temp = name.starts_with("pg_temp_");
    let mut rows = Vec::new();
    let (mut cols, mut later): (Vec<ColDef>, Vec<(String, Counting, String)>) = (Vec::new(), Vec::new());
    let (mut keys, mut checks, mut indexes) = (n.keys.clone(), n.checks.clone(), Vec::new());
    if let Some((query, names, wanted)) = &n.query {
        let query = expand::query(cx.s, query)?;
        let r = if *wanted {
            select::run(cx, &query)?
        } else {
            select::Output { cols: select::describe(cx, &query)?, rows }
        };
        if names.len() > r.cols.len() {
            fail!("42601", "too many column names were specified");
        }
        cols = columns_of(cx.s, &r.cols, names)?;
        rows = r.rows;
    }
    let (mut serial, mut hidden) = (false, None);
    for (i, c) in n.cols.iter().enumerate() {
        like(cx, n, i, &mut cols, &mut keys, &mut checks, &mut indexes)?;
        let mut def = column(cx.s, c)?;
        if let Some(counting) = counter(&mut def, c.counting, &mut serial) {
            later.push((own_sequence(cx.s, &name, &mut def, c.sequence.as_ref())?, counting, def.name.clone()));
        } else if def.is_serial {
            hidden = c.sequence.as_ref().map(|n| beside(&name, short_name(n)));
        }
        if def.is_pk && !is_key_type(def.ty) {
            // Only now it is known what its domain is made of.
            (def.is_pk, def.is_unique) = (false, false);
            keys.push(KeyDef { cols: vec![def.name.clone()], primary: true, ..KeyDef::default() });
        }
        cols.push(def);
    }
    like(cx, n, n.cols.len(), &mut cols, &mut keys, &mut checks, &mut indexes)?;
    for (i, c) in cols.iter().enumerate() {
        if cols[..i].iter().any(|x| x.name == c.name) {
            fail!("42701", "column \"{}\" specified more than once", c.name);
        }
    }
    let count = cols.len();
    if count > 1600 {
        fail!("54011", "tables can have at most 1600 columns");
    }
    let db = Arc::clone(&cx.s.db);
    let mut schema = TableSchema::new(0, &name, cols, None);
    schema.is_temp = is_temp;
    if hidden.is_some() {
        schema.set_names(None, hidden);
    }
    db.bind_schema(&mut schema)?;
    check_generated(&schema)?;
    let t = db.create_table(schema)?;
    for (seq, counting, col) in later {
        put_sequence(cx.s, &seq, counting, Some((t.id, col)))?;
    }
    for k in &keys {
        db.add_key(latest(cx.s, t.id)?, k)?;
    }
    for c in &checks {
        db.add_check(latest(cx.s, t.id)?, c)?;
    }
    for f in &n.foreign {
        add_foreign(cx, t.id, f)?;
    }
    for (parts, kind, pred) in indexes {
        let new = Index { name: "", if_not_exists: false, unique: false, parts: &parts, kind, pred: &pred };
        create_index(cx, &n.name, &new, out)?;
    }
    if is_temp {
        cx.s.has_temps = true;
        if n.on_commit != OnCommit::Keep {
            cx.s.on_commit.push((name.clone(), n.on_commit == OnCommit::Drop));
        }
    }
    if n.query.is_none() {
        return Ok("CREATE TABLE".into());
    }
    let count = fill(cx, t.id, rows)?;
    Ok(if n.query.as_ref().is_some_and(|q| q.2) { format!("SELECT {count}") } else { "CREATE TABLE AS".into() })
}

/// The columns of a query as those of a table.
fn columns_of(s: &Session, cols: &[OutCol], names: &[String]) -> Res<Vec<ColDef>> {
    let of = |(i, c): (usize, &OutCol)| column_of(s, names.get(i).unwrap_or(&c.name), c.oid);
    cols.iter().enumerate().map(of).collect()
}

/// Insert rows that come from a query.
fn fill(cx: &mut Cx, id: u32, rows: Vec<Row>) -> Res<usize> {
    // The WAL has to know the table before its rows.
    cx.s.note_definitions();
    let t = latest(cx.s, id)?;
    let schema = t.schema();
    // Its name inside, whatever the search path is.
    let (place, name) = crate::schema::split_name(&schema.name);
    let used = cx.s.write_table(&format!("{place}.{name}"))?;
    let n = rows.len();
    for mut part in dml::in_batches(rows) {
        cx.s.cell.check()?;
        for (v, c) in part.iter_mut().flat_map(|r| r.iter_mut().zip(&schema.cols)) {
            *v = coerce_col(std::mem::take(v), c)?;
        }
        let g = cx.s.gate();
        let r = crate::bulk::insert_rows(cx.s, &used, &schema, part);
        cx.s.ungate(g);
        r?;
    }
    Ok(n)
}

type OldIndex = (Vec<IndexPart>, IndexKind, String);

/// LIKE in front of column `at`: take over the columns of another table.
#[allow(clippy::too_many_arguments)]
fn like(
    cx: &mut Cx,
    n: &NewTable,
    at: usize,
    cols: &mut Vec<ColDef>,
    keys: &mut Vec<KeyDef>,
    checks: &mut Vec<CheckDef>,
    indexes: &mut Vec<OldIndex>,
) -> Res<()> {
    for (_, from, with) in n.like.iter().filter(|l| l.0 == at) {
        let t = cx.s.find_table(from)?;
        let s = t.schema();
        for (i, c) in s.cols.iter().enumerate() {
            let mut c = c.clone();
            let counts = c.is_serial;
            (c.is_pk, c.is_unique, c.is_serial, c.identity, c.generated) = (false, false, false, None, None);
            if !with.defaults {
                c.default = Value::Null;
                c.default_expr.clear();
            } else if counts {
                c.default_expr = s.default_text(i);
            }
            cols.push(c);
        }
        if with.constraints {
            let of =
                |c: &crate::schema::Check| CheckDef { name: c.name.clone(), sql: c.sql.clone(), ..CheckDef::default() };
            checks.extend(s.checks.iter().map(of));
        }
        if with.indexes {
            if let Some(c) = s.pk_col {
                keys.push(KeyDef { cols: vec![s.cols[c].name.clone()], primary: true, ..KeyDef::default() });
            }
            for ix in t.indexes().iter().map(|ix| &ix.schema) {
                let parts = parts_of(ix, &s);
                let whole = ix.pred.is_empty() && ix.exprs.is_empty();
                if ix.unique && whole {
                    let cols = parts.into_iter().map(|p| p.name).collect();
                    keys.push(KeyDef { cols, primary: ix.primary, ..KeyDef::default() });
                } else {
                    indexes.push((parts, ix.kind, ix.pred.clone()));
                }
            }
        }
    }
    Ok(())
}

fn parts_of(ix: &crate::schema::IndexSchema, s: &TableSchema) -> Vec<IndexPart> {
    let of = |(i, c): (usize, &usize)| {
        let order = ix.order.get(i).copied().unwrap_or(0);
        match c.checked_sub(crate::schema::EXPR) {
            Some(e) => IndexPart { sql: ix.exprs[e].clone(), order, ..IndexPart::default() },
            None => IndexPart { name: s.cols[*c].name.clone(), order, ..IndexPart::default() },
        }
    };
    ix.cols.iter().enumerate().map(of).collect()
}

fn add_foreign(cx: &mut Cx, id: u32, f: &ForeignDef) -> Res<()> {
    // The table can refer to itself.
    let own = latest(cx.s, id)?;
    let parent = match cx.s.table(&f.table) {
        Some(p) if p.id == own.id => p,
        _ if cx.s.db.object(Space::Relation, &cx.s.inside(&f.table)).is_some() && cx.s.table(&f.table).is_none() => {
            fail!("42809", "referenced relation \"{}\" is not a table", f.table)
        }
        // Rows that are referred to must stay until the key is there.
        _ => held(cx.s, &f.table)?,
    };
    let own = latest(cx.s, id)?;
    cx.s.db.add_foreign(own, f, parent)
}

// ---- DROP and TRUNCATE

fn drop_tables(cx: &mut Cx, names: &[String], if_exists: bool, cascade: bool, out: &mut QueryResult) -> Res<()> {
    let mut all = Vec::new();
    for n in names {
        let inside = cx.s.inside(n).into_owned();
        match cx.s.db.object(Space::Relation, &inside).map(|o| o.kind.clone()) {
            Some(Kind::View(v)) => {
                let what = if v.materialized { "MATERIALIZED VIEW" } else { "VIEW" };
                return Err(pg_err("42809", format!("\"{n}\" is not a table"))
                    .hint(format!("Use DROP {what} to remove a {}.", what.to_lowercase())));
            }
            Some(_) => fail!("42809", "\"{n}\" is not a table"),
            None => {}
        }
        if cx.s.table(n).is_none() {
            if !if_exists {
                fail!("42P01", "table \"{}\" does not exist", short_name(n));
            }
            skipping(out, "table", n);
            continue;
        }
        let t = held(cx.s, n)?;
        if !all.iter().any(|x: &Arc<Table>| x.id == t.id) {
            all.push(t);
        }
    }
    for t in &all {
        hold_children(cx.s, t.id)?;
        // Somebody may be making a view of it.
        claim(cx.s, Space::Relation, &t.schema().name)?;
    }
    cx.s.db.refresh();
    keep_views(cx.s, &all, cascade)?;
    let all: Vec<Arc<Table>> = all.iter().filter_map(|t| cx.s.db.table_by_id(t.id)).collect();
    cx.s.db.drop_tables(&all, cascade)
}

/// Views of these tables go along with them: nobody else may be changing one.
fn keep_views(s: &mut Session, all: &[Arc<Table>], cascade: bool) -> Res<()> {
    let names: Vec<String> = all.iter().map(|t| t.schema().name.clone()).collect();
    for v in s.db.views_of(&names).iter().filter(|_| cascade) {
        kept(s, v)?;
    }
    Ok(())
}

fn truncate(cx: &mut Cx, names: &[String], restart: bool, cascade: bool, out: &mut QueryResult) -> Res<()> {
    let mut all: Vec<u32> = Vec::new();
    for n in names {
        if cx.s.db.object(Space::Relation, &cx.s.inside(n)).is_some() {
            fail!("42809", "\"{n}\" is not a table");
        }
        let t = held(cx.s, n)?;
        if !all.contains(&t.id) {
            all.push(t.id);
        }
    }
    // Tables that refer to one of these have to be emptied with it.
    let mut i = 0;
    while i < all.len() {
        for (child, _) in cx.s.db.referencing(all[i]) {
            if all.contains(&child.id) {
                continue;
            }
            let (c, t) = (child.schema(), latest(cx.s, all[i])?.schema());
            let (c, t) = (short_name(&c.name).to_owned(), short_name(&t.name).to_owned());
            if !cascade {
                return Err(pg_err("0A000", "cannot truncate a table referenced in a foreign key constraint")
                    .detail(format!("Table \"{c}\" references \"{t}\"."))
                    .hint(format!("Truncate table \"{c}\" at the same time, or use TRUNCATE ... CASCADE.")));
            }
            hold(cx.s, &child)?;
            out.notices.push(Notice::new("00000", format!("truncate cascades to table \"{c}\"")));
            all.push(child.id);
        }
        i += 1;
    }
    let mut firing = Vec::new();
    for id in &all {
        let schema = latest(cx.s, *id)?.schema();
        if let Some(f) = Firing::of(cx.s, &schema, Event::Truncate, None)? {
            f.statement(cx, Timing::Before, &[])?;
            firing.push(f);
        }
    }
    for id in all {
        let t = latest(cx.s, id)?;
        cx.s.db.truncate(t, restart)?;
        for o in cx.s.db.objects().iter().filter(|_| restart) {
            if let Kind::Sequence(s) = &o.kind
                && s.owner.as_ref().is_some_and(|w| w.0 == id)
            {
                let kind = Kind::Sequence(Arc::new(Sequence::new(s.counting, s.owner.clone())));
                cx.s.db.put_object(Object { kind, ..Object::clone(o) })?;
            }
        }
    }
    firing.iter().try_for_each(|f| f.statement(cx, Timing::After, &[]))
}

// ---- ALTER TABLE

fn alter(cx: &mut Cx, name: &str, if_exists: bool, actions: &[Alter], out: &mut QueryResult) -> Res<()> {
    let inside = cx.s.inside(name).into_owned();
    if let Some(o) = cx.s.db.object(Space::Relation, &inside) {
        return alter_object(cx, &o, actions);
    }
    // ALTER TABLE for the sequence of a serial column.
    if cx.s.table(name).is_none()
        && let Some((t, _)) = cx.s.db.serial_table(&inside)
    {
        hold(cx.s, &t)?;
        for a in actions {
            match a {
                Alter::Rename(new) => {
                    cx.s.db.rename_hidden(latest(cx.s, t.id)?, None, Some(&beside(&inside, new)))?;
                }
                Alter::Nothing => {}
                _ => fail!("42809", "ALTER action cannot be performed on sequence \"{}\"", short_name(name)),
            }
        }
        return Ok(());
    }
    if if_exists && cx.s.table(name).is_none() {
        skipping(out, "relation", name);
        return Ok(());
    }
    let t = held(cx.s, name)?;
    let (id, was_broken) = (t.id, t.schema().broken.is_some());
    for a in actions {
        cx.s.cell.check()?;
        alter_one(cx, id, a, out)?;
    }
    // Perhaps what could not be understood is gone now.
    if let Some(t) = cx.s.db.table_by_id(id).filter(|_| was_broken) {
        cx.s.db.bind_kept_table(&cx.s.db.to_change(t, false));
    }
    Ok(())
}

/// ALTER TABLE and ALTER VIEW for a view or sequence.
fn alter_object(cx: &mut Cx, o: &Arc<Object>, actions: &[Alter]) -> Res<()> {
    let o = &kept_here(cx.s, o)?;
    for a in actions {
        match a {
            Alter::Rename(new) => rename_object(cx, o, &beside(&o.name, new))?,
            Alter::SetSchema(schema) => {
                let new = in_schema(cx.s, schema, short_name(&o.name))?;
                rename_object(cx, o, &new)?;
            }
            Alter::RenameColumn { old, new } if matches!(o.kind, Kind::View(_)) => rename_shown(cx, o, old, new)?,
            Alter::Nothing => {}
            _ => fail!("42809", "ALTER action cannot be performed on relation \"{}\"", short_name(&o.name)),
        }
    }
    Ok(())
}

/// Give a column of a view another name.
fn rename_shown(cx: &mut Cx, o: &Arc<Object>, old: &str, new: &str) -> Res<()> {
    let db = Arc::clone(&cx.s.db);
    let Kind::View(v) = &o.kind else { return Ok(()) };
    let name = short_name(&o.name);
    let Some(at) = v.cols.iter().position(|c| c == old) else { fail!("42703", "column \"{old}\" does not exist") };
    if v.cols.iter().any(|c| c == new) {
        fail!("42701", "column \"{new}\" of relation \"{name}\" already exists");
    }
    if let Some(v) = db.views_of(std::slice::from_ref(&o.name)).first() {
        let v = short_name(&v.name);
        fail!(
            "0A000",
            "bloodpg cannot rename a column of \"{name}\", because view \"{v}\" uses it; drop that view first"
        );
    }
    if let Some(t) = db.table(&o.name).filter(|_| v.materialized) {
        db.rename_column(t, old, new)?;
    }
    let mut v = v.clone();
    v.cols[at] = new.to_owned();
    db.put_object(Object { kind: Kind::View(v), ..Object::clone(o) })
}

fn rename_object(cx: &mut Cx, o: &Arc<Object>, new: &str) -> Res<()> {
    let db = Arc::clone(&cx.s.db);
    let o = &kept_here(cx.s, o)?;
    if db.is_used(new) {
        fail!("42P07", "relation \"{}\" already exists", short_name(new));
    }
    if matches!(&o.kind, Kind::View(v) if v.materialized)
        && let Some(t) = db.table(&o.name)
    {
        db.rename_table(t, new)?;
    }
    db.put_object(Object { name: new.to_owned(), ..Object::clone(o) })?;
    follow_name(cx, Naming::Relation, &o.name, new)
}

/// Something has another name now. What is written down about it follows, except for the bodies of functions, which look
/// for names when they run. `old` and `new` are names inside.
fn follow_name(cx: &mut Cx, of: Naming, old: &str, new: &str) -> Res<()> {
    let db = Arc::clone(&cx.s.db);
    if of == Naming::Relation {
        claim(cx.s, Space::Relation, old)?;
    }
    let mentions = |sql: &String| sql.contains(short_name(old));
    for t in db.tables() {
        let s = t.schema();
        let in_col = |c: &ColDef| mentions(&c.default_expr) || c.generated.as_ref().is_some_and(|g| mentions(&g.sql));
        let in_index = |ix: &crate::table::Index| mentions(&ix.schema.pred) || ix.schema.exprs.iter().any(mentions);
        let texts = s.cols.iter().any(in_col) || s.checks.iter().any(|c| mentions(&c.sql));
        let hit = texts || t.indexes().iter().any(in_index);
        if hit {
            hold(cx.s, &t)?;
        }
    }
    for o in db.objects() {
        let hit = match &o.kind {
            Kind::View(v) => mentions(&v.sql) || v.uses.iter().any(mentions),
            Kind::Domain(d) => mentions(&d.base) || mentions(&d.default) || d.checks.iter().any(|c| mentions(&c.1)),
            Kind::Trigger(t) => mentions(&t.when),
            Kind::Function(f) => mentions(&f.returns) || f.args.iter().any(|a| mentions(&a.ty) || mentions(&a.default)),
            _ => false,
        };
        if hit {
            claim(cx.s, o.space(), &o.name)?;
        }
    }
    cx.s.db.refresh();
    let name = sql_name(new);
    let to = |m: &parser::Mention| {
        let same = m.of == of || of == Naming::Relation && m.of == Naming::InLiteral;
        if !same || plain_name(&m.name) != old {
            return None;
        }
        Some(match m.of {
            Naming::InLiteral => crate::textfn::quoted(&name),
            // The rest of the query knows it by its old name.
            Naming::Relation if !m.aliased && short_name(new) != short_name(old) => {
                format!("{name} {}", quote_name(short_name(old)))
            }
            _ => name.clone(),
        })
    };
    let changed = db.rewrite(&|sql, query| {
        if !sql.contains(short_name(old)) {
            return None;
        }
        let text = parser::rename(sql, query, to);
        (text != sql).then_some(text)
    });
    let changed = changed?;
    for o in db.objects() {
        match &o.kind {
            Kind::View(v) if of == Naming::Relation && v.uses.iter().any(|u| u == old) => {
                let uses = v.uses.iter().map(|u| if u == old { new.to_owned() } else { u.clone() }).collect();
                db.put_object(Object { kind: Kind::View(View { uses, ..v.clone() }), ..Object::clone(&o) })?;
            }
            Kind::Domain(d) if of == Naming::Type && crate::ddl::type_name(&d.base) == old => {
                let d = Domain { base: name.clone(), ..d.clone() };
                db.put_object(Object { kind: Kind::Domain(d), ..Object::clone(&o) })?;
            }
            Kind::Function(f) if of != Naming::Function => {
                let hit =
                    |ty: &str| ty.contains(short_name(old)) && crate::ddl::type_name(ty.trim_end_matches("[]")) == old;
                if !f.args.iter().any(|a| hit(&a.ty)) && !hit(&f.returns) {
                    continue;
                }
                let follow = |ty: &mut String| {
                    if hit(ty) {
                        *ty = format!("{name}{}", if ty.ends_with("[]") { "[]" } else { "" });
                    }
                };
                let mut f = crate::objects::Function::clone(f);
                f.args.iter_mut().for_each(|a| follow(&mut a.ty));
                follow(&mut f.returns);
                f.code = std::sync::OnceLock::new();
                let full = f.full_name(o.name.split('(').next().unwrap_or(&o.name));
                db.put_object(Object { name: full, kind: Kind::Function(Arc::new(f)), ..Object::clone(&o) })?;
            }
            _ => {}
        }
    }
    db.changed();
    for t in changed.into_iter().filter_map(|id| db.table_by_id(id)) {
        db.bind_table(t)?;
    }
    db.changed();
    Ok(())
}

/// ALTER SCHEMA .. RENAME TO: everything in it gets a new name.
fn rename_schema(cx: &mut Cx, name: &str, new: &str) -> Res<()> {
    let db = Arc::clone(&cx.s.db);
    if name == "public" || matches!(name, "pg_catalog" | "information_schema") {
        fail!("0A000", "bloodpg cannot rename schema \"{name}\"");
    }
    let Some(o) = db.object(Space::Schema, name) else { fail!("3F000", "schema \"{name}\" does not exist") };
    let o = kept_here(cx.s, &o)?;
    if cx.s.has_schema(new) {
        fail!("42P06", "schema \"{new}\" already exists");
    }
    if new.starts_with("pg_") {
        return Err(pg_err("42939", format!("unacceptable schema name \"{new}\""))
            .detail("The prefix \"pg_\" is reserved for system schemas."));
    }
    db.put_object(Object { name: new.to_owned(), ..Object::clone(&o) })?;
    move_all(cx, name, new)
}

/// Everything of one schema goes to another.
fn move_all(cx: &mut Cx, from: &str, to: &str) -> Res<()> {
    let prefix = format!("{from}.");
    let db = Arc::clone(&cx.s.db);
    for o in db.objects() {
        if !o.name.starts_with(&prefix) {
            continue;
        }
        let Some(o) = db.object_by_id(o.id) else { continue };
        let new = format!("{to}.{}", short_name(&o.name));
        match &o.kind {
            Kind::Enum(_) | Kind::Domain(_) => rename_type(cx, &o, &new)?,
            Kind::Function(f) => routines::rename(cx, &o, f, new.split('(').next().unwrap_or(&new))?,
            Kind::View(_) => rename_object(cx, &o, &new)?,
            Kind::Sequence(q) if q.owner.is_none() => rename_object(cx, &o, &new)?,
            _ => {}
        }
    }
    for t in db.tables() {
        if t.schema().name.starts_with(&prefix) {
            hold(cx.s, &t)?;
            move_table(cx, t.id, to)?;
        }
    }
    Ok(())
}

/// Columns whose default asks this sequence.
fn users_of_sequence(s: &Session, name: &str) -> Vec<(Arc<Table>, String)> {
    let mut out = Vec::new();
    for t in s.db.tables() {
        for c in &t.schema().cols {
            let asks = !c.default_expr.is_empty()
                && parse_expr(&c.default_expr)
                    .is_ok_and(|e| parser::sequence_in_default(&e).is_some_and(|n| plain_name(&n) == name));
            if asks {
                out.push((Arc::clone(&t), c.name.clone()));
            }
        }
    }
    out
}

/// A name inside for another schema.
fn in_schema(s: &Session, schema: &str, name: &str) -> Res<String> {
    if !s.has_schema(schema) {
        fail!("3F000", "schema \"{schema}\" does not exist");
    }
    Ok(if schema == "public" { name.to_owned() } else { format!("{schema}.{name}") })
}

fn alter_one(cx: &mut Cx, id: u32, a: &Alter, out: &mut QueryResult) -> Res<()> {
    let t = latest(cx.s, id)?;
    let schema = t.schema();
    let db = Arc::clone(&cx.s.db);
    match a {
        Alter::AddColumn { col, if_not_exists } => {
            if *if_not_exists && schema.cols.iter().any(|c| c.name == col.def.name) {
                let (c, t) = (&col.def.name, short_name(&schema.name));
                let text = format!("column \"{c}\" of relation \"{t}\" already exists, skipping");
                out.notices.push(Notice::new("42701", text));
                return Ok(());
            }
            add_column(cx, t, col)
        }
        Alter::Triggers { name, on } => routines::switch_triggers(cx, id, name.as_deref(), *on),
        Alter::AddKey(k) => db.add_key(t, k),
        Alter::AddCheck(c) => db.add_check(t, c),
        Alter::AddForeign(f) => add_foreign(cx, id, f),
        Alter::DropConstraint { name, if_exists, cascade } => {
            hold_children(cx.s, id)?;
            db.drop_constraint(latest(cx.s, id)?, name, *if_exists, *cascade)
        }
        Alter::Validate(name) => db.validate(t, name),
        Alter::RenameConstraint { old, new } => db.rename_constraint(t, old, new),
        Alter::DropColumn { col, if_exists, cascade } => {
            if *if_exists && schema.find_col(col).is_none() {
                let text =
                    format!("column \"{col}\" of relation \"{}\" does not exist, skipping", short_name(&schema.name));
                out.notices.push(Notice::new("00000", text));
                return Ok(());
            }
            hold_children(cx.s, id)?;
            db.drop_column(latest(cx.s, id)?, col, *cascade)
        }
        Alter::RenameColumn { old, new } => db.rename_column(t, old, new),
        Alter::Rename(new) => {
            let new = beside(&schema.name, new);
            db.rename_table(t, &new)?;
            follow_name(cx, Naming::Relation, &schema.name, &new)
        }
        Alter::SetSchema(to) => move_table(cx, id, to),
        Alter::Column { col, action } => alter_column(cx, t, col, action),
        Alter::Nothing => Ok(()),
    }
}

/// ALTER TABLE .. SET SCHEMA
fn move_table(cx: &mut Cx, id: u32, to: &str) -> Res<()> {
    let t = latest(cx.s, id)?;
    let (db, schema) = (Arc::clone(&cx.s.db), t.schema());
    let new = in_schema(cx.s, to, short_name(&schema.name))?;
    if new == schema.name {
        return Ok(());
    }
    db.rename_table(t, &new)?;
    follow_name(cx, Naming::Relation, &schema.name, &new)?;
    {
        {
            let moved = |n: String| in_schema(cx.s, to, short_name(&n));
            let key = schema.pk_col.map(|_| moved(schema.pkey_name())).transpose()?;
            let serial = schema.serial_col().map(|c| moved(schema.serial_name(c))).transpose()?;
            if key.is_some() || serial.is_some() {
                db.set_hidden(latest(cx.s, id)?, key, serial)?;
            }
            // Its indexes and sequences go along.
            let indexes: Vec<String> = latest(cx.s, id)?.indexes().iter().map(|ix| ix.schema.name.clone()).collect();
            for ix in indexes {
                db.rename_index_to(&ix, &in_schema(cx.s, to, short_name(&ix))?)?;
            }
            for o in db.objects() {
                if matches!(&o.kind, Kind::Sequence(s) if s.owner.as_ref().is_some_and(|w| w.0 == id)) {
                    rename_object(cx, &o, &in_schema(cx.s, to, short_name(&o.name))?)?;
                }
            }
            Ok(())
        }
    }
}

/// Existing rows get the default of a new column. As in PostgreSQL it is calculated once, unless it is different every
/// time, such as a random number.
fn add_column(cx: &mut Cx, t: Arc<Table>, c: &NewColumn) -> Res<()> {
    let db = Arc::clone(&cx.s.db);
    let (id, schema) = (t.id, t.schema());
    let mut def = column(cx.s, c)?;
    let mut taken = schema.cols.iter().any(|c| c.is_serial);
    if let Some(counting) = counter(&mut def, c.counting, &mut taken) {
        let seq = own_sequence(cx.s, &schema.name, &mut def, c.sequence.as_ref())?;
        put_sequence(cx.s, &seq, counting, Some((id, def.name.clone())))?;
    }
    (def.is_pk, def.is_unique) = (false, false);
    if def.generated.is_some() {
        // Its expression is about the other columns.
        let mut probe = TableSchema::clone(&schema);
        probe.cols.push(def);
        db.bind_schema(&mut probe)?;
        check_generated(&probe)?;
        let Some(bound) = probe.cols.pop() else { return Ok(()) };
        let (def, of) = (bound.clone(), bound.generated.as_ref().map(|g| Arc::clone(&g.expr)));
        let mut each = |row: &[Value]| coerce_col(of.as_ref().map_or(Ok(Value::Null), |e| value(e, row))?, &bound);
        db.add_column(t, def, &Value::Null, Some(&mut each))?;
    } else if def.live_default().is_empty() {
        let fill = coerce_col(def.default.clone(), &def)?;
        db.add_column(t, def, &fill, None)?;
    } else {
        let none = Outer::default();
        let scope = Scope { names: Names::default(), lenient: false, outer: &none, params: cx.params };
        let mut e = parse_expr(def.live_default())?;
        expand::expr(&db, &mut e)?;
        let e = scope.bind(&e)?;
        if needs_session(&e) {
            let own = def.clone();
            let mut each = |_: &[Value]| coerce_col(eval_live(cx, &scope, &e, &[])?, &own);
            db.add_column(t, def, &Value::Null, Some(&mut each))?;
        } else {
            let fill = coerce_col(value(&e, &[])?, &def)?;
            db.add_column(t, def, &fill, None)?;
        }
    }
    if c.def.is_pk || c.def.is_unique {
        let cols = vec![c.def.name.clone()];
        let key = KeyDef { name: c.key_name.clone(), cols, primary: c.def.is_pk, ..KeyDef::default() };
        db.add_key(latest(cx.s, id)?, &key)?;
    }
    for check in &c.checks {
        db.add_check(latest(cx.s, id)?, check)?;
    }
    for f in &c.foreign {
        add_foreign(cx, id, f)?;
    }
    Ok(())
}

/// Does PostgreSQL convert the values of a column by itself when its type changes?
fn converts(old: &ColDef, new: &ColDef) -> bool {
    let class = |oid: u32| match oid {
        20 | 21 | 23 | 700 | 701 | 1700 => 1,
        25 | 1042 | 1043 | 19 => 2,
        1082 | 1114 | 1184 => 3,
        114 | 3802 => 4,
        oid => oid,
    };
    let (a, b) = (class(old.wire_oid()), class(new.wire_oid()));
    a == b || b == 2
}

fn alter_column(cx: &mut Cx, t: Arc<Table>, col: &str, action: &AlterCol) -> Res<()> {
    let db = Arc::clone(&cx.s.db);
    let (id, schema) = (t.id, t.schema());
    let table = short_name(&schema.name);
    let Some(ci) = schema.find_col(col) else {
        fail!("42703", "column \"{col}\" of relation \"{table}\" does not exist");
    };
    match action {
        AlterCol::SetType { ty, decl, using } => {
            hold_children(cx.s, id)?;
            let mut new = ColDef::new(col, *ty);
            new.set_decl(decl);
            resolve(cx.s, &mut new)?;
            let old = &schema.cols[ci];
            if using.is_empty() && !converts(old, &new) {
                let (name, ty) = (&old.name, new.type_text());
                return Err(pg_err("42804", format!("column \"{name}\" cannot be cast automatically to type {ty}"))
                    .hint(format!("You might need to specify \"USING {}::{ty}\".", quote_name(name))));
            }
            let e = if using.is_empty() { None } else { Some(row_expr(&db, using, &schema)?.0) };
            let mut convert = |row: &[Value]| match &e {
                Some(e) => value(e, row),
                None => Ok(row[ci].clone()),
            };
            db.retype(latest(cx.s, id)?, col, new, Some(&mut convert))
        }
        AlterCol::AddIdentity { always, options } => {
            let options = SequenceOptions { largest: parser::largest(&schema.cols[ci]), ..options.clone() };
            let counting = options.counting()?;
            let mut def = schema.cols[ci].clone();
            def.is_serial = true;
            let mut taken = schema.cols.iter().any(|c| c.is_serial);
            let counting = counter(&mut def, Some(counting), &mut taken);
            let seq = own_sequence(cx.s, &schema.name, &mut def, options.name.as_ref())?;
            db.alter_column(t, col, &AlterCol::AddIdentity { always: *always, options: options.clone() })?;
            if let Some(counting) = counting {
                put_sequence(cx.s, &seq, counting, Some((id, schema.cols[ci].name.clone())))?;
                return db.count_with(latest(cx.s, id)?, ci, &def.default_expr);
            }
            let t = latest(cx.s, id)?;
            if options.name.is_some() && t.schema().serial_name(ci) != seq {
                db.rename_hidden(t, None, Some(&seq))?;
            }
            Ok(())
        }
        AlterCol::SetIdentity { options, .. } => {
            db.alter_column(t, col, action)?;
            let Some(to) = options.restart else { return Ok(()) };
            let t = latest(cx.s, id)?;
            if t.schema().cols[ci].is_serial {
                return db.set_serial(&t, to.unwrap_or(1));
            }
            match owned_by(cx.s, id, &schema.cols[ci].name) {
                Some(o) => restart(cx.s, &o, to),
                None => Ok(()),
            }
        }
        AlterCol::SetDefaultExpr(sql) => {
            check_default(cx.s, sql)?;
            db.alter_column(t, col, action)
        }
        AlterCol::SetDefault(v) => {
            let c = &schema.cols[ci];
            coerce_col(v.clone(), c).map_err(|e| {
                let m = format!("column \"{col}\" is of type {}: {}", c.type_text(), e.message);
                pg_err("42804", m)
            })?;
            db.alter_column(t, col, action)
        }
        AlterCol::DropIdentity { .. } => {
            let seq = owned_by(cx.s, id, &schema.cols[ci].name);
            db.alter_column(t, col, action)?;
            seq.map_or(Ok(()), |o| db.drop_object(o.id))
        }
        _ => db.alter_column(t, col, action),
    }
}

/// The sequence that belongs to a column.
fn owned_by(s: &Session, table: u32, col: &str) -> Option<Arc<Object>> {
    let mine = |o: &Arc<Object>| matches!(&o.kind, Kind::Sequence(s) if s.owner.as_ref().is_some_and(|w| w.0 == table && w.1 == col));
    s.db.objects().into_iter().find(mine)
}

/// A sequence begins again, at its start or somewhere else.
fn restart(s: &Session, o: &Object, to: Option<i64>) -> Res<()> {
    let Kind::Sequence(old) = &o.kind else { return Ok(()) };
    let new = Sequence::new(old.counting, old.owner.clone());
    if let Some(n) = to {
        check_place(&old.counting, n)?;
        new.set(n, false);
    }
    s.db.put_object(Object { kind: Kind::Sequence(Arc::new(new)), ..o.clone() })
}

fn check_place(c: &Counting, n: i64) -> Res<()> {
    if n < c.min {
        fail!("22023", "RESTART value ({n}) cannot be less than MINVALUE ({})", c.min);
    }
    if n > c.max {
        fail!("22023", "RESTART value ({n}) cannot be greater than MAXVALUE ({})", c.max);
    }
    Ok(())
}

// ---- indexes

struct Index<'a> {
    /// Empty: the name that PostgreSQL would choose.
    name: &'a str,
    if_not_exists: bool,
    unique: bool,
    parts: &'a [IndexPart],
    kind: IndexKind,
    pred: &'a str,
}

fn create_index(cx: &mut Cx, table: &str, new: &Index, out: &mut QueryResult) -> Res<()> {
    for p in new.parts.iter().filter(|p| !p.sql.is_empty()) {
        check_immutable(cx.s, &p.sql, "functions in index expression must be marked IMMUTABLE")?;
    }
    if !new.pred.is_empty() {
        check_immutable(cx.s, new.pred, "functions in index predicate must be marked IMMUTABLE")?;
    }
    let t = held(cx.s, table)?;
    let (db, schema) = (Arc::clone(&cx.s.db), t.schema());
    let name = if new.name.is_empty() {
        let each = new.parts.iter().map(|p| if p.sql.is_empty() { p.name.clone() } else { name_of_expr(&p.sql) });
        let cols = each.collect::<Vec<_>>().join("_");
        db.free_name(&beside(&schema.name, &joined_name(short_name(&schema.name), &cols, "idx")))
    } else {
        beside(&schema.name, short_name(new.name))
    };
    if new.if_not_exists && db.is_used(&name) {
        there_already(out, "relation", &name);
        return Ok(());
    }
    let new = NewIndex {
        name: &name,
        table: &schema.name,
        parts: new.parts,
        unique: new.unique,
        kind: new.kind,
        primary: false,
        pred: new.pred,
        plain: true,
    };
    db.create_index(&new)
}

/// What an index over an expression is called after.
fn name_of_expr(sql: &str) -> String {
    match parse_expr(sql) {
        Ok(Expr::Call(c)) => c.name.clone(),
        _ => "expr".into(),
    }
}

fn drop_index(cx: &mut Cx, name: &str, if_exists: bool, cascade: bool, out: &mut QueryResult) -> Res<()> {
    let inside = index_name(cx.s, name);
    let Some(t) = cx.s.db.index_table(&inside) else {
        if cx.s.db.pkey_table(&inside).is_some() {
            let n = short_name(&inside);
            fail!("2BP01", "cannot drop index {n} because constraint {n} requires it");
        }
        if cx.s.db.is_taken(&inside) {
            fail!("42809", "\"{}\" is not an index", short_name(&inside));
        }
        if if_exists {
            skipping(out, "index", name);
            return Ok(());
        }
        fail!("42704", "index \"{}\" does not exist", short_name(name));
    };
    hold(cx.s, &t)?;
    let t = latest(cx.s, t.id)?;
    let meta = t.indexes().iter().find(|ix| ix.schema.name == inside).map(|ix| ix.schema.clone());
    let Some(ix) = meta else { return Ok(()) };
    if ix.primary || ix.is_constraint() && !cascade {
        let n = short_name(&inside);
        fail!(
            "2BP01",
            "cannot drop index {n} because constraint {n} on table {} requires it",
            short_name(&ix.table_name)
        );
    }
    if ix.unique {
        // Foreign keys may need it.
        hold_children(cx.s, t.id)?;
        cx.s.db.release_key(&latest(cx.s, t.id)?, &ix.cols, short_name(&inside), cascade)?;
    }
    cx.s.db.drop_index(&inside)
}

// ---- types

fn new_type(s: &Session, name: &str) -> Res<String> {
    let name = s.new_name(name, false)?;
    let builtin = parse_type(&sql_name(&name)).is_ok_and(|t| !t.2);
    if s.db.object(Space::Type, &name).is_some() || builtin && !name.contains('.') {
        fail!("42710", "type \"{}\" already exists", short_name(&name));
    }
    Ok(name)
}

fn create_enum(cx: &mut Cx, name: &str, labels: &[String]) -> Res<()> {
    let name = new_type(cx.s, name)?;
    let mut o = cx.s.db.new_object(&name, Kind::Schema);
    let short = short_name(&name).to_owned();
    o.kind = Kind::Enum(Arc::new(EnumType { oid: oid_of(o.id), name: short, labels: labels.to_vec() }));
    cx.s.db.put_object(o)
}

fn create_domain(cx: &mut Cx, name: &str, d: &Domain) -> Res<()> {
    let name = new_type(cx.s, name)?;
    let (ty, decl, _) = parse_type(&d.base)?;
    let mut base = ColDef::new("value", ty);
    base.set_decl(&decl);
    resolve(cx.s, &mut base)?;
    if !d.default.is_empty() {
        check_default(cx.s, &d.default)?;
    }
    let schema = TableSchema::new(0, "", vec![base.clone()], None);
    for (_, sql) in &d.checks {
        row_expr(&cx.s.db, sql, &schema)?;
    }
    let base = if base.is_built_in() { d.base.clone() } else { base.decl().to_owned() };
    let o = cx.s.db.new_object(&name, Kind::Domain(Domain { base, ..d.clone() }));
    cx.s.db.put_object(o)
}

fn alter_type(cx: &mut Cx, name: &str, action: &AlterType, out: &mut QueryResult) -> Res<()> {
    let Some(o) = cx.s.type_named(name) else { fail!("42704", "type \"{}\" does not exist", short_name(name)) };
    let o = kept_here(cx.s, &o)?;
    let db = Arc::clone(&cx.s.db);
    for (t, _) in db.uses_of_type(&o.name) {
        hold(cx.s, &t)?;
    }
    if let AlterType::Rename(new) = action {
        let new = new_type(cx.s, &beside(&o.name, new))?;
        return rename_type(cx, &o, &new);
    }
    if let AlterType::SetSchema(to) = action {
        let new = new_type(cx.s, &in_schema(cx.s, to, short_name(&o.name))?)?;
        return rename_type(cx, &o, &new);
    }
    if let Kind::Domain(d) = &o.kind {
        return alter_domain(cx, &o, d, action, out);
    }
    let Kind::Enum(e) = &o.kind else { fail!("42809", "\"{}\" is not an enum", short_name(&o.name)) };
    let mut labels = e.labels.clone();
    let place = |label: &str, labels: &[String]| {
        let missing = || pg_err("22023", format!("\"{label}\" is not an existing enum label"));
        labels.iter().position(|l| l == label).ok_or_else(missing)
    };
    let mut renamed = None;
    match action {
        AlterType::Add { label, if_not_exists, beside } => {
            if labels.contains(label) {
                if *if_not_exists {
                    there_already(out, "enum label", label);
                    return Ok(());
                }
                fail!("42710", "enum label \"{label}\" already exists");
            }
            let at = match beside {
                None => labels.len(),
                Some((other, before)) => place(other, &labels)? + usize::from(!before),
            };
            labels.insert(at, label.clone());
        }
        AlterType::RenameValue { old, new } => {
            if labels.contains(new) {
                fail!("42710", "enum label \"{new}\" already exists");
            }
            let at = place(old, &labels)?;
            // There it would be another constant without anybody noticing.
            if let Some(by) = users::names_label(&db, &o.name, old) {
                let text = format!("bloodpg cannot rename \"{old}\", because {by} names it");
                return Err(pg_err("0A000", text).hint("Drop that, rename the value, and make it again."));
            }
            labels[at].clone_from(new);
            renamed = Some((old, new));
        }
        _ => fail!("42809", "\"{}\" is not a domain", short_name(&o.name)),
    }
    let uses = db.uses_of_type(&o.name);
    let new = EnumType { labels, ..EnumType::clone(e) };
    db.put_object(Object { kind: Kind::Enum(Arc::new(new)), ..Object::clone(&o) })?;
    db.type_changed(&o.name)?;
    // Rows have the label itself.
    for (t, col) in renamed.iter().flat_map(|_| &uses) {
        let Some((old, new)) = renamed else { continue };
        let (t, id) = (latest(cx.s, t.id)?, t.id);
        let schema = t.schema();
        let Some(ci) = schema.find_col(col) else { continue };
        db.relabel(t, ci, &mut |v| relabelled(v, old, new))?;
        if let Some(default) = relabelled(&schema.cols[ci].default, old, new)? {
            let mut c = schema.cols[ci].clone();
            c.default = default;
            db.set_column(&latest(cx.s, id)?, ci, c)?;
        }
    }
    Ok(())
}

/// `new` is its name inside.
fn rename_type(cx: &mut Cx, o: &Arc<Object>, new: &str) -> Res<()> {
    let db = Arc::clone(&cx.s.db);
    let o = &kept_here(cx.s, o)?;
    for (t, _) in db.uses_of_type(&o.name) {
        hold(cx.s, &t)?;
    }
    db.rename_type(&o.name, &sql_name(new))?;
    let mut kind = o.kind.clone();
    if let Kind::Enum(e) = &o.kind {
        kind = Kind::Enum(Arc::new(EnumType { name: short_name(new).to_owned(), ..EnumType::clone(e) }));
    }
    db.put_object(Object { name: new.to_owned(), kind, ..Object::clone(o) })?;
    follow_name(cx, Naming::Type, &o.name, new)?;
    db.type_changed(new)
}

fn alter_domain(cx: &mut Cx, o: &Arc<Object>, d: &Domain, action: &AlterType, out: &mut QueryResult) -> Res<()> {
    let (db, name) = (Arc::clone(&cx.s.db), short_name(&o.name));
    let mut new = d.clone();
    // What the values that are there have to meet: a condition, or not to be NULL.
    let mut ask: Option<Option<String>> = None;
    let missing = |c: &str| pg_err("42704", format!("constraint \"{c}\" of domain \"{name}\" does not exist"));
    match action {
        AlterType::SetDefault(sql) => {
            if !sql.is_empty() {
                check_default(cx.s, sql)?;
            }
            new.default.clone_from(sql);
        }
        AlterType::SetNotNull(on) => {
            ask = (*on && !d.not_null).then_some(None);
            new.not_null = *on;
        }
        AlterType::AddCheck(c) => {
            let taken = |n: &str| d.checks.iter().any(|x| x.0 == n);
            let own = if c.name.is_empty() {
                let base = format!("{name}_check");
                let more = (1..).map(|i| format!("{base}{i}"));
                std::iter::once(base.clone()).chain(more).find(|n| !taken(n)).unwrap_or(base)
            } else {
                c.name.clone()
            };
            if taken(&own) {
                fail!("42710", "constraint \"{own}\" for domain \"{name}\" already exists");
            }
            let (ty, decl, _) = parse_type(&d.base)?;
            let mut base = ColDef::new("value", ty);
            base.set_decl(&decl);
            resolve(cx.s, &mut base)?;
            row_expr(&db, &c.sql, &TableSchema::new(0, "", vec![base], None))?;
            ask = (!c.trusted).then(|| Some(c.sql.clone()));
            new.checks.push((own, c.sql.clone()));
        }
        AlterType::DropCheck { name: c, if_exists } => {
            new.checks.retain(|x| x.0 != *c);
            if new.checks.len() == d.checks.len() {
                if !if_exists {
                    return Err(missing(c));
                }
                let text = format!("constraint \"{c}\" of domain \"{name}\" does not exist, skipping");
                out.notices.push(Notice::new("00000", text));
            }
        }
        AlterType::RenameCheck { old, new: to } => {
            if d.checks.iter().any(|x| x.0 == *to) {
                fail!("42710", "constraint \"{to}\" for domain \"{name}\" already exists");
            }
            let c = new.checks.iter_mut().find(|x| x.0 == *old).ok_or_else(|| missing(old))?;
            c.0.clone_from(to);
        }
        AlterType::ValidateCheck(c) => {
            let c = d.checks.iter().find(|x| x.0 == *c).ok_or_else(|| missing(c))?;
            ask = Some(Some(c.1.clone()));
        }
        _ => fail!("42809", "\"{name}\" is not an enum"),
    }
    // Domains can be made of domains.
    let mut all = vec![o.name.clone()];
    all.extend(db.domains_over(&o.name).iter().map(|d| d.name.clone()));
    for (t, col) in all.iter().flat_map(|n| db.uses_of_type(n)) {
        hold(cx.s, &t)?;
        if let Some(check) = &ask {
            db.check_domain(&latest(cx.s, t.id)?, &col, check.as_deref())?;
        }
    }
    db.put_object(Object { kind: Kind::Domain(new), ..Object::clone(o) })?;
    all.iter().try_for_each(|n| db.type_changed(n))
}

/// A value of an enum, or an array of them, with another name for a label.
fn relabelled(v: &Value, old: &str, new: &str) -> Res<Option<Value>> {
    let Value::Text(s) = v else { return Ok(None) };
    if s.as_str() == old {
        return Ok(Some(Value::text(new)));
    }
    if !s.as_str().starts_with('{') || !s.as_str().contains(old) {
        return Ok(None);
    }
    let all = crate::scalar::elems(v)?;
    let each = all.iter().map(|e| e.as_ref().map(|e| if e.as_str() == old { new } else { e.as_str() }));
    Ok(Some(Value::text(crate::value::array_text(each))))
}

// ---- schemas

fn create_schema(cx: &mut Cx, name: &str, if_not_exists: bool, out: &mut QueryResult) -> Res<()> {
    // After DROP SCHEMA public CASCADE, nothing is in it any more: then it can be made again.
    let bare = name == "public" && !cx.s.db.tables().iter().any(|t| !t.schema().name.contains('.'));
    if cx.s.has_schema(name) && !bare {
        if if_not_exists {
            out.notices.push(Notice::new("42P06", format!("schema \"{name}\" already exists, skipping")));
            return Ok(());
        }
        fail!("42P06", "schema \"{name}\" already exists");
    }
    if name == "public" {
        return Ok(());
    }
    if name.starts_with("pg_") {
        return Err(pg_err("42939", format!("unacceptable schema name \"{name}\""))
            .detail("The prefix \"pg_\" is reserved for system schemas."));
    }
    if name.contains('.') {
        fail!("0A000", "bloodpg does not support schemas with a dot in their name");
    }
    let o = cx.s.db.new_object(name, Kind::Schema);
    cx.s.db.put_object(o)
}

fn drop_schema(cx: &mut Cx, name: &str, if_exists: bool, cascade: bool, out: &mut QueryResult) -> Res<()> {
    if !cx.s.has_schema(name) {
        if if_exists {
            skipping(out, "schema", name);
            return Ok(());
        }
        fail!("3F000", "schema \"{name}\" does not exist");
    }
    if matches!(name, "pg_catalog" | "information_schema") {
        fail!("2BP01", "cannot drop schema {name} because it is required by the database system");
    }
    let prefix = format!("{name}.");
    let mine = |n: &str| if name == "public" { !n.contains('.') } else { n.starts_with(&prefix) };
    let db = Arc::clone(&cx.s.db);
    let all: Vec<Arc<Table>> = db.tables().into_iter().filter(|t| mine(&t.schema().name)).collect();
    let things = |o: &Arc<Object>| !matches!(o.kind, Kind::Schema | Kind::Comment(_)) && mine(&o.name);
    if !cascade && (!all.is_empty() || db.objects().iter().any(things)) {
        return Err(pg_err("2BP01", format!("cannot drop schema {name} because other objects depend on it"))
            .hint("Use DROP ... CASCADE to drop the dependent objects too."));
    }
    let schema = db.object(Space::Schema, name);
    if let Some(o) = &schema {
        kept_here(cx.s, o)?;
    }
    // While this waits for the tables of others, they can put more into the schema. What comes after the last round is
    // found before the commit.
    for _ in 0..10 {
        let all: Vec<Arc<Table>> = db.tables().into_iter().filter(|t| mine(&t.schema().name)).collect();
        for t in &all {
            hold(cx.s, t)?;
            hold_children(cx.s, t.id)?;
        }
        keep_views(cx.s, &all, true)?;
        let all: Vec<Arc<Table>> = all.iter().filter_map(|t| db.table_by_id(t.id)).collect();
        if !all.is_empty() {
            db.drop_tables(&all, true)?;
        }
        for o in db.objects().iter().filter(|o| things(o)) {
            let Some(o) = kept(cx.s, o)? else { continue };
            // The sequence of a column goes with its table.
            if matches!(&o.kind, Kind::Sequence(s) if s.owner.as_ref().is_some_and(|w| db.table_by_id(w.0).is_some())) {
                continue;
            }
            drop_object(cx, &o, true)?;
        }
        if !db.tables().iter().any(|t| mine(&t.schema().name)) && !db.objects().iter().any(things) {
            break;
        }
    }
    schema.map_or(Ok(()), |o| db.drop_object(o.id))
}

// ---- DROP

fn drop_thing(cx: &mut Cx, thing: Thing, name: &str, if_exists: bool, cascade: bool, out: &mut QueryResult) -> Res<()> {
    let what = thing.sql().to_lowercase();
    let found = match thing {
        Thing::Schema => return drop_schema(cx, name, if_exists, cascade, out),
        Thing::Type | Thing::Domain => cx.s.type_named(name),
        _ => cx.s.db.object(Space::Relation, &cx.s.inside(name)),
    };
    let Some(o) = found else {
        if matches!(thing, Thing::View | Thing::MaterializedView | Thing::Sequence) && cx.s.table(name).is_some() {
            fail!("42809", "\"{}\" is not a {what}", short_name(name));
        }
        if thing == Thing::Sequence
            && let Some((t, col)) = catalog::serial_column(cx.s, name)
        {
            let (n, t) = (short_name(name), short_name(&t.schema().name).to_owned());
            fail!("2BP01", "cannot drop sequence {n} because column {col} of table {t} requires it");
        }
        if if_exists {
            skipping(out, &what, name);
            return Ok(());
        }
        let code = if matches!(thing, Thing::Type | Thing::Domain) { "42704" } else { "42P01" };
        fail!(code, "{what} \"{}\" does not exist", short_name(name));
    };
    let fits = match (&o.kind, thing) {
        (Kind::View(v), Thing::View) => !v.materialized,
        (Kind::View(v), Thing::MaterializedView) => v.materialized,
        (Kind::Sequence(_), Thing::Sequence) | (Kind::Domain(_), Thing::Domain) => true,
        (Kind::Enum(_) | Kind::Domain(_), Thing::Type) => true,
        _ => false,
    };
    if !fits {
        fail!("42809", "\"{}\" is not a {what}", short_name(name));
    }
    drop_object(cx, &o, cascade)
}

/// Drop a view, type or sequence. What depends on it goes along with `cascade`, without it that is an error.
fn drop_object(cx: &mut Cx, o: &Arc<Object>, cascade: bool) -> Res<()> {
    let db = Arc::clone(&cx.s.db);
    let o = &kept_here(cx.s, o)?;
    let name = short_name(&o.name);
    let depends = |what: &str, by: String| {
        pg_err("2BP01", format!("cannot drop {what} {name} because other objects depend on it"))
            .detail(format!("{by} depends on {what} {name}."))
            .hint("Use DROP ... CASCADE to drop the dependent objects too.")
    };
    match &o.kind {
        Kind::View(v) => {
            let what = if v.materialized { "materialized view" } else { "view" };
            for other in db.views_of(std::slice::from_ref(&o.name)) {
                if !cascade {
                    return Err(depends(what, format!("view {}", short_name(&other.name))));
                }
                if let Some(other) = kept(cx.s, &other)? {
                    db.drop_view(&other)?;
                }
            }
            db.drop_view(o)
        }
        Kind::Enum(_) | Kind::Domain(_) => {
            for (t, col) in db.uses_of_type(&o.name) {
                // The columns of a materialized view are not there without its query.
                if let Some(view) = db.object(Space::Relation, &t.schema().name).filter(|_| cascade) {
                    if let Some(view) = kept(cx.s, &view)? {
                        drop_object(cx, &view, true)?;
                    }
                    continue;
                }
                if db.table_by_id(t.id).is_none() {
                    continue;
                }
                if !cascade {
                    let t = t.schema();
                    return Err(depends("type", format!("column {col} of table {}", short_name(&t.name))));
                }
                hold(cx.s, &t)?;
                hold_children(cx.s, t.id)?;
                // Others may have changed it until now.
                if let Some(t) = db.table_by_id(t.id).filter(|t| t.schema().find_col(&col).is_some()) {
                    db.drop_column(t, &col, true)?;
                }
            }
            users::drop_users_of_type(cx, &o.name, cascade)?;
            db.drop_object(o.id)
        }
        Kind::Sequence(_) => {
            for (t, col) in users_of_sequence(cx.s, &o.name) {
                if !cascade {
                    let t = t.schema();
                    let by = format!("default value for column {col} of table {}", short_name(&t.name));
                    return Err(depends("sequence", by));
                }
                hold(cx.s, &t)?;
                db.alter_column(latest(cx.s, t.id)?, &col, &AlterCol::DropDefault)?;
            }
            db.drop_object(o.id)
        }
        Kind::Function(_) => routines::drop_one(cx, o, cascade),
        Kind::Schema | Kind::Comment(_) | Kind::Trigger(_) => db.drop_object(o.id),
    }
}

// ---- views

/// What `*` stands for in each query of a set operation, and in `t.*`.
fn stars(cx: &mut Cx, q: &SelectStmt) -> Res<Vec<Names>> {
    let mark = cx.s.ctes.len();
    let none = Outer::default();
    let mut out = Vec::new();
    let mut each = |cx: &mut Cx| -> Res<()> {
        for w in &q.ctes {
            select::with_query(cx, w, q.recursive, &none, Ask::DRY, None)?;
        }
        let mut next = Some(q);
        while let Some(q) = next {
            out.push(From::open(cx, q, &select::NameSet::default(), true, &none, Ask::DRY)?.1);
            next = q.next.as_ref().map(|n| &*n.1);
        }
        Ok(())
    };
    let r = each(cx);
    cx.s.ctes.truncate(mark);
    r.map(|()| out)
}

fn create_view(cx: &mut Cx, stmt: &Stmt, out: &mut QueryResult) -> Res<String> {
    let Stmt::CreateView { name, replace, if_not_exists, materialized, with_data, cols, query, sql } = stmt else {
        fail!("XX000", "this is not a view");
    };
    let name = cx.s.new_name(name, false)?;
    let short = short_name(&name);
    let db = Arc::clone(&cx.s.db);
    let tag = if *materialized { "CREATE MATERIALIZED VIEW" } else { "CREATE VIEW" };
    let old = db.object(Space::Relation, &name);
    let old = old.filter(|o| *replace && matches!(&o.kind, Kind::View(v) if !v.materialized));
    if old.is_none() && db.is_used(&name) {
        if *if_not_exists {
            there_already(out, "relation", &name);
            return Ok(tag.into());
        }
        if *replace {
            fail!("42809", "\"{short}\" is not a view");
        }
        fail!("42P07", "relation \"{short}\" already exists");
    }
    if name.starts_with("pg_temp_") {
        cx.s.has_temps = true;
    }
    let full = expand::query(cx.s, query)?;
    let mut shown = select::describe(cx, &full)?;
    if cols.len() > shown.len() {
        fail!("42601", "CREATE VIEW specifies more column names than columns");
    }
    shown.iter_mut().zip(cols).for_each(|(c, n)| n.clone_into(&mut c.name));
    for (i, c) in shown.iter().enumerate() {
        if shown[..i].iter().any(|x| x.name == c.name) {
            fail!("42701", "column \"{}\" specified more than once", c.name);
        }
    }
    let names = stars(cx, &full)?;
    let sql = expand_stars(sql, |i, table| {
        let Some(names) = names.get(i) else { return vec!["*".into()] };
        select::star_names(names, table)
    });
    let sql = sql.trim_ascii().trim_end_matches(';').to_owned();
    let mut uses: Vec<String> = Vec::new();
    expand::visit(query, &mut |p| {
        if let Part::Table(t) = p {
            let inside = cx.s.inside(t).into_owned();
            if db.is_taken(&inside) && !uses.contains(&inside) {
                uses.push(inside);
            }
        }
    });
    if uses.iter().any(|u| u.starts_with("pg_temp_")) && !name.starts_with("pg_temp_") {
        fail!("42P16", "views must not use temporary tables in bloodpg, unless they are temporary themselves");
    }
    // Nobody may give them another name or drop them until the view is there for everybody.
    for u in &uses {
        claim(cx.s, Space::Relation, u)?;
    }
    db.refresh();
    if let Some(gone) = uses.iter().find(|u| !db.is_taken(u)) {
        fail!("42P01", "relation \"{}\" does not exist", short_name(gone));
    }
    let names: Vec<String> = shown.iter().map(|c| c.name.clone()).collect();
    let query = Arc::new(parse_query(&sql)?);
    let view = View { sql, query, cols: names.clone(), uses, materialized: *materialized, filled: *with_data };
    if let Some(o) = old {
        let Kind::View(v) = &o.kind else { return Ok(tag.into()) };
        for (i, c) in v.cols.iter().enumerate() {
            match names.get(i) {
                None => fail!("42P16", "cannot drop columns from view"),
                Some(n) if n != c => fail!("42P16", "cannot change name of view column \"{c}\" to \"{n}\""),
                Some(_) => {}
            }
        }
        db.put_object(Object { kind: Kind::View(view), ..Object::clone(&o) })?;
        return Ok(tag.into());
    }
    if !materialized {
        db.put_object(db.new_object(&name, Kind::View(view)))?;
        return Ok(tag.into());
    }
    let rows = if *with_data { select::run(cx, &full)? } else { select::Output { cols: shown, rows: Vec::new() } };
    let cols = columns_of(cx.s, &rows.cols, &names)?;
    let mut schema = TableSchema::new(0, &name, cols, None);
    db.bind_schema(&mut schema)?;
    let t = db.create_table(schema)?;
    db.put_object(db.new_object(&name, Kind::View(view)))?;
    if !with_data {
        db.mark_unfilled();
        return Ok(tag.into());
    }
    let n = fill(cx, t.id, rows.rows)?;
    Ok(format!("SELECT {n}"))
}

fn refresh_view(cx: &mut Cx, name: &str, with_data: bool) -> Res<()> {
    let db = Arc::clone(&cx.s.db);
    let Some(o) = db.object(Space::Relation, &cx.s.inside(name)) else {
        if cx.s.table(name).is_some() {
            fail!("0A000", "\"{}\" is not a materialized view", short_name(name));
        }
        fail!("42P01", "relation \"{name}\" does not exist");
    };
    let o = kept_here(cx.s, &o)?;
    let Kind::View(v) = &o.kind else { fail!("0A000", "\"{}\" is not a materialized view", short_name(name)) };
    if !v.materialized {
        fail!("42809", "\"{}\" is not a materialized view", short_name(name));
    }
    let t = held(cx.s, name)?;
    let query = expand::view_query(cx.s, v)?;
    cx.s.renew_snapshot();
    let rows = if with_data { select::run(cx, &query)?.rows } else { Vec::new() };
    db.truncate(t, false)?;
    if v.filled != with_data {
        let now = View { filled: with_data, ..v.clone() };
        db.put_object(Object { kind: Kind::View(now), ..Object::clone(&o) })?;
        db.mark_unfilled();
    }
    let id = held(cx.s, name)?.id;
    fill(cx, id, rows).map(drop)
}

// ---- sequences

fn owner_of(s: &Session, o: &SequenceOptions) -> Res<Option<Option<(u32, String)>>> {
    Ok(match &o.owner {
        None => None,
        Some(None) => Some(None),
        Some(Some((table, col))) => {
            let t = s.find_table(table)?;
            let schema = t.schema();
            let Some(c) = schema.find_col(col) else {
                fail!("42703", "column \"{col}\" of relation \"{}\" does not exist", short_name(table));
            };
            Some(Some((t.id, schema.cols[c].name.clone())))
        }
    })
}

fn create_sequence(
    cx: &mut Cx,
    name: &str,
    if_not_exists: bool,
    options: &SequenceOptions,
    out: &mut QueryResult,
) -> Res<()> {
    let name = cx.s.new_name(name, false)?;
    if cx.s.db.is_used(&name) {
        if if_not_exists {
            there_already(out, "relation", &name);
            return Ok(());
        }
        fail!("42P07", "relation \"{}\" already exists", short_name(&name));
    }
    let owner = owner_of(cx.s, options)?.flatten();
    put_sequence(cx.s, &name, options.counting()?, owner)
}

fn alter_sequence(
    cx: &mut Cx,
    name: &str,
    if_exists: bool,
    options: &SequenceOptions,
    rename: Option<&str>,
    out: &mut QueryResult,
) -> Res<()> {
    let db = Arc::clone(&cx.s.db);
    let Some(o) = db.object(Space::Relation, &cx.s.inside(name)) else {
        if let Some((t, _)) = catalog::serial_column(cx.s, name) {
            // The sequence of a serial column is part of its table.
            if let Some(new) = rename {
                hold(cx.s, &t)?;
                let inside = cx.s.inside(name).into_owned();
                return db.rename_hidden(latest(cx.s, t.id)?, None, Some(&beside(&inside, new)));
            }
            if options.step.is_some_and(|s| s != 1) || options.cycle == Some(true) {
                fail!("0A000", "bloodpg cannot change how the sequence of a serial column counts");
            }
            hold(cx.s, &t)?;
            return match options.restart {
                Some(to) => db.set_serial(&*latest(cx.s, t.id)?, to.unwrap_or(1)),
                None => Ok(()),
            };
        }
        if if_exists {
            skipping(out, "relation", name);
            return Ok(());
        }
        fail!("42P01", "relation \"{name}\" does not exist");
    };
    let o = kept_here(cx.s, &o)?;
    let Kind::Sequence(s) = &o.kind else { fail!("42809", "\"{}\" is not a sequence", short_name(name)) };
    if let Some(new) = rename {
        return rename_object(cx, &o, &beside(&o.name, new));
    }
    let counting = options.change(s.counting, false)?;
    let owner = owner_of(cx.s, options)?.unwrap_or_else(|| s.owner.clone());
    let new = Sequence::new(counting, owner);
    let (last, called) = s.at();
    match options.restart {
        Some(to) => {
            let to = to.unwrap_or(counting.start);
            check_place(&counting, to)?;
            new.set(to, false);
        }
        None => new.set(if called { last } else { last.clamp(counting.min, counting.max) }, called),
    }
    db.put_object(Object { kind: Kind::Sequence(Arc::new(new)), ..Object::clone(&o) })
}

// ---- COMMENT

fn comment(cx: &mut Cx, about: About, name: &str, part: &str, text: Option<&str>) -> Res<()> {
    let s = &*cx.s;
    let missing = |what: &str| pg_err("42P01", format!("{what} \"{name}\" does not exist"));
    let object = |space: Space, name: &str| s.db.object(space, name).map(|o| format!("o:{}:", o.id));
    let place = match about {
        About::Table | About::Column => match s.table(name) {
            Some(t) if about == About::Column => {
                let schema = t.schema();
                let Some(c) = schema.find_col(part) else {
                    fail!("42703", "column \"{part}\" of relation \"{name}\" does not exist");
                };
                format!("t:{}:{}", t.id, schema.cols[c].name)
            }
            Some(t) => format!("t:{}:", t.id),
            None if about == About::Column => {
                let o = object(Space::Relation, &s.inside(name)).ok_or_else(|| missing("relation"))?;
                format!("{o}{part}")
            }
            None => return Err(missing("relation")),
        },
        About::Index => {
            let inside = s.inside(name);
            let t = s.db.index_table(&inside).ok_or_else(|| missing("relation"))?;
            let id = t.indexes().iter().find(|ix| ix.schema.name == *inside).map_or(0, |ix| ix.schema.id);
            format!("i:{id}:")
        }
        About::View | About::Sequence => object(Space::Relation, &s.inside(name)).ok_or_else(|| missing("relation"))?,
        About::Type => {
            let o = s.type_named(name).ok_or_else(|| pg_err("42704", format!("type \"{name}\" does not exist")))?;
            format!("o:{}:", o.id)
        }
        About::Schema => match object(Space::Schema, name) {
            Some(o) => o,
            None if s.has_schema(name) => format!("s:{name}:"),
            None => fail!("3F000", "schema \"{name}\" does not exist"),
        },
        About::Constraint => format!("c:{}:{name}", s.find_table(part)?.id),
        About::Database => "d::".to_owned(),
        About::Function => format!("o:{}:", routines::for_comment(s, name, part)?.id),
        About::Trigger => {
            let t = s.find_table(part)?;
            let missing = || pg_err("42704", format!("trigger \"{name}\" for table \"{part}\" does not exist"));
            object(Space::Trigger, &format!("{}.{name}", t.id)).ok_or_else(missing)?
        }
        About::Other => return Ok(()),
    };
    let db = Arc::clone(&cx.s.db);
    let old = db.object(Space::Comment, &place);
    match (text.filter(|t| !t.is_empty()), old) {
        (Some(t), Some(o)) => db.put_object(Object { kind: Kind::Comment(t.to_owned()), ..Object::clone(&o) }),
        (Some(t), None) => db.put_object(db.new_object(&place, Kind::Comment(t.to_owned()))),
        (None, Some(o)) => db.drop_object(o.id),
        (None, None) => Ok(()),
    }
}
