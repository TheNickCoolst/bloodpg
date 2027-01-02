//! Names and numbers of the things in the catalog, and their definitions as SQL.

use std::sync::Arc;

use super::{FIXED, def, fixed_cell, fixed_row, number, schemas};
use crate::database::Database;
use crate::define::sql_name;
use crate::error::Res;
use crate::fail;
use crate::func::Func;
use crate::objects::{self, Function, Kind, Object, Space};
use crate::parser::{self, Naming, parse_type};
use crate::scalar::{format_type, quote_name};
use crate::schema::{
    ColDef, EXPR, Foreign, IndexKind, IndexSchema, TableSchema, TypeId, direction, plain_name, short_name, split_name,
};
use crate::session::Session;
use crate::table::Table;
use crate::value::Value;

/// The parts of a name as SQL writes it: `app."My_Table"` has `app` and `My_Table`.
pub fn name_parts(raw: &str) -> Vec<String> {
    let (mut parts, mut part, mut quoted) = (Vec::new(), String::new(), false);
    let mut chars = raw.trim_ascii().chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                part.push('"');
            }
            '"' => quoted = !quoted,
            '.' if !quoted => parts.push(std::mem::take(&mut part)),
            c if quoted => part.push(c),
            c => part.extend(c.to_lowercase()),
        }
    }
    parts.push(part);
    parts
}

/// A name as SQL as it is kept inside: `"public"."My_Table"` -> `public.My_Table`, `app."T"` -> `app.T`.
pub fn inside_name(raw: &str) -> String {
    let parts = name_parts(raw);
    // The name of the database can stand in front.
    let n = parts.len();
    match parts.as_slice() {
        [name] => name.clone(),
        _ if parts[n - 2] == "pg_catalog" => parts[n - 1].clone(),
        _ => format!("{}.{}", parts[n - 2], parts[n - 1]),
    }
}

/// Is a table, view, index or sequence found by its name alone?
fn is_visible(s: &Session, inside: &str) -> bool {
    s.has_plain_names() && !inside.contains('.')
        || inside.starts_with("pg_temp_")
        || s.sees(inside, |n| s.db.is_taken(n)) && !s.inside(short_name(inside)).starts_with("pg_temp_")
}

/// The same for a function with the types of its arguments.
fn is_visible_function(s: &Session, inside: &str) -> bool {
    s.sees(inside, |n| s.db.object(Space::Function, n).is_some())
}

/// `pg_table_is_visible()` and its relatives; `None` if there is no such thing.
pub fn is_seen(s: &Session, function: &str, oid: i64) -> Option<bool> {
    let own = || objects::id_of(oid).and_then(|id| s.db.object_by_id(id));
    match function {
        "pg_table_is_visible" => {
            let name = relation_name(s, oid)?;
            Some(match name.strip_prefix("information_schema.") {
                Some(_) => s.places().any(|p| p == "information_schema"),
                None => def(&name).is_some() || is_visible(s, &name),
            })
        }
        "pg_type_is_visible" => Some(match own() {
            Some(o) => is_visible_type(s, &o.name),
            None => match number::behind(oid, number::ROW).and_then(|id| s.db.table_by_id(id)) {
                Some(t) => is_visible(s, &t.schema().name),
                None => true,
            },
        }),
        "pg_function_is_visible" => Some(own().is_none_or(|o| is_visible_function(s, &o.name))),
        _ => Some(true),
    }
}

/// A name inside as the session would write it.
fn shown(s: &Session, inside: &str) -> String {
    if is_visible(s, inside) { quote_name(short_name(inside)) } else { in_schema(inside) }
}

/// For whom names and definitions are written: for a session, or with `None` as they are stored, for a file that is read
/// with the usual search path.
pub type For<'a> = Option<&'a Session>;

fn relation(f: For, inside: &str) -> String {
    f.map_or_else(|| sql_name(inside), |s| shown(s, inside))
}

fn expression(f: For, sql: &str) -> String {
    f.map_or_else(|| sql.to_owned(), |s| shown_text(s, sql, false))
}

/// The declaration of a type.
fn type_sql(f: For, ty: &str) -> String {
    let Some(s) = f else { return ty.to_owned() };
    let (base, array) = ty.strip_suffix("[]").map_or((ty, ""), |b| (b, "[]"));
    let inside = inside_name(base);
    let own = parse_type(base).is_ok_and(|t| t.2);
    let plain = plain_name(&inside);
    let name = match s.db.object(Space::Type, plain).filter(|_| own) {
        Some(o) if is_visible_type(s, &o.name) => quote_name(short_name(plain)),
        Some(_) => in_schema(plain),
        // The rows of a table
        None if own && s.db.table(plain).is_some() => shown(s, plain),
        None => return ty.to_owned(),
    };
    format!("{name}{array}")
}

/// A function by its name inside without its arguments.
fn function(f: For, bare: &str) -> String {
    let Some(s) = f else { return sql_name(bare) };
    let routines = s.db.routines();
    let seen = s.sees(bare, |n| !routines.named(n).is_empty());
    if seen { quote_name(short_name(bare)) } else { in_schema(bare) }
}

/// A name inside with its schema, as SQL.
pub fn in_schema(inside: &str) -> String {
    let (schema, name) = split_name(inside);
    format!("{}.{}", quote_name(schema), quote_name(name))
}

/// What a text that is stored depends on: functions, types and relations that somebody has made, by class and number.
pub(super) fn mentioned(s: &Session, sql: &str, query: bool) -> Vec<(u32, i64)> {
    use number::{PG_CLASS, PG_PROC, PG_TYPE};
    let routines = s.db.routines();
    let mut out = Vec::new();
    parser::rename(sql, query, |m| {
        let inside = plain_name(&m.name);
        match m.of {
            Naming::Relation | Naming::InLiteral => {
                out.extend(oid_inside(s, inside).map(|oid| (PG_CLASS, oid)));
            }
            Naming::Type => out.extend(s.db.object(Space::Type, inside).map(|o| (PG_TYPE, i64::from(o.oid())))),
            Naming::Function => {
                out.extend(routines.named(inside).iter().map(|r| (PG_PROC, i64::from(objects::oid_of(r.id)))));
            }
        }
        None
    });
    out.sort_unstable();
    out.dedup();
    out
}

/// A text that is stored, as the session would write it: with the schemas of names that are not in its search path.
pub fn shown_text(s: &Session, sql: &str, query: bool) -> String {
    let routines = s.db.routines();
    parser::rename(sql, query, |m| {
        let inside = plain_name(&m.name);
        match m.of {
            Naming::Relation if s.db.is_used(inside) => Some(shown(s, inside)),
            Naming::InLiteral if s.db.is_used(inside) => {
                let name = crate::textfn::quoted(&shown(s, inside));
                Some(if m.bare { format!("{name}::regclass") } else { name })
            }
            Naming::Type => {
                let o = s.db.object(Space::Type, inside)?;
                let seen = is_visible_type(s, &o.name);
                Some(if seen { quote_name(short_name(inside)) } else { in_schema(inside) })
            }
            Naming::Function if !routines.named(inside).is_empty() => {
                // A function of the same name that is built in is found first.
                let hidden = Func::named(short_name(inside)) != Func::Unknown;
                let seen = !hidden && s.sees(inside, |n| !routines.named(n).is_empty());
                Some(if seen { quote_name(short_name(inside)) } else { in_schema(inside) })
            }
            _ => None,
        }
    })
}

// ---- sequences

/// What counts under the name of a sequence.
pub enum Sequence {
    /// The one of a serial column is part of the table.
    Serial(Arc<Table>),
    Own(Arc<Object>),
}

/// The serial column whose sequence has this name.
pub fn serial_column(s: &Session, name: &str) -> Option<(Arc<Table>, String)> {
    let inside = s.inside(name);
    let (t, c) = s.db.serial_table(&inside)?;
    let col = t.schema().cols[c].name.clone();
    Some((t, col))
}

/// A sequence by its name or number.
pub fn sequence(s: &Session, v: &Value) -> Res<Sequence> {
    if let Value::Int(oid) = v {
        if let Some(t) = number::behind(*oid, number::SERIAL).and_then(|id| s.db.table_by_id(id)) {
            return Ok(Sequence::Serial(t));
        }
        let o = objects::id_of(*oid).and_then(|id| s.db.object_by_id(id));
        return match o.filter(|o| matches!(o.kind, Kind::Sequence(_))) {
            Some(o) => Ok(Sequence::Own(o)),
            None => fail!("42P01", "could not open relation with OID {oid}"),
        };
    }
    let raw = v.to_str();
    let name = inside_name(raw.as_str());
    if let Some(o) = s.db.object(Space::Relation, &s.inside(&name)) {
        if !matches!(o.kind, Kind::Sequence(_)) {
            fail!("42809", "\"{}\" is not a sequence", short_name(&name));
        }
        return Ok(Sequence::Own(o));
    }
    match serial_column(s, &name) {
        Some((t, _)) => Ok(Sequence::Serial(t)),
        None if s.table(&name).is_some() => fail!("42809", "\"{}\" is not a sequence", short_name(&name)),
        None => fail!("42P01", "relation \"{raw}\" does not exist"),
    }
}

/// `pg_get_serial_sequence()`: the sequence that belongs to a column.
pub fn owner_of_sequence(s: &Session, table: &str, col: &str) -> Res<Option<String>> {
    let t = s.find_table(&inside_name(table))?;
    let schema = t.schema();
    let Some(i) = schema.cols.iter().position(|c| c.name == col) else {
        fail!("42703", "column \"{col}\" of relation \"{}\" does not exist", short_name(&schema.name));
    };
    let full = |inside: &str| match inside.contains('.') {
        true => sql_name(inside),
        false => format!("public.{}", quote_name(inside)),
    };
    let c = &schema.cols[i];
    if c.is_serial {
        return Ok(Some(full(&schema.serial_name(i))));
    }
    let own = |o: &&Arc<Object>| matches!(&o.kind, Kind::Sequence(q) if q.owner.as_ref().is_some_and(|w| w.0 == t.id && w.1 == c.name));
    Ok(s.db.objects().iter().find(own).map(|o| full(&o.name)))
}

// ---- names and numbers

/// The number of a table, index, view or sequence by its name.
pub fn oid_of(s: &Session, raw: &str) -> Option<i64> {
    let name = inside_name(raw);
    let inside = s.inside(&name);
    if s.db.is_taken(&inside) {
        return oid_inside(s, &inside);
    }
    def(&name).map(|d| d.oid.into()).or_else(|| oid_inside(s, &inside))
}

/// The same by the name inside.
fn oid_inside(s: &Session, inside: &str) -> Option<i64> {
    if let Some(t) = s.db.table(inside) {
        return Some(i64::from(number::TABLE + t.id));
    }
    if let Some(o) = s.db.object(Space::Relation, inside) {
        return Some(o.oid().into());
    }
    if let Some(t) = s.db.index_table(inside) {
        let id = t.indexes().iter().find(|ix| ix.schema.name == *inside).map(|ix| ix.schema.id);
        return id.map(|id| i64::from(number::INDEX + id));
    }
    if let Some((t, _)) = s.db.serial_table(inside) {
        return Some(i64::from(number::SERIAL + t.id));
    }
    s.db.pkey_table(inside).map(|t| i64::from(number::PKEY_INDEX + t.id))
}

/// The name of a relation by its number, as the session would write it.
pub fn name_of(s: &Session, oid: i64) -> Option<String> {
    let name = relation_name(s, oid)?;
    Some(if def(&name).is_some() { name } else { shown(s, &name) })
}

/// The name inside of a relation by its number.
fn relation_name(s: &Session, oid: i64) -> Option<String> {
    use number::{INDEX, PKEY_INDEX, SERIAL, behind};
    let db = &s.db;
    if let Some(t) = number::table(oid).and_then(|id| db.table_by_id(id)) {
        return Some(t.schema().name.clone());
    }
    if let Some(o) = objects::id_of(oid).and_then(|id| db.object_by_id(id)) {
        return Some(o.name.clone());
    }
    if let Some(id) = behind(oid, INDEX) {
        return db.indexes().iter().find(|ix| ix.id == id).map(|ix| ix.name.clone());
    }
    if let Some(t) = behind(oid, PKEY_INDEX).and_then(|id| db.table_by_id(id)) {
        return Some(t.schema().pkey_name());
    }
    if let Some(t) = behind(oid, SERIAL).and_then(|id| db.table_by_id(id)) {
        let schema = t.schema();
        return schema.serial_col().map(|c| schema.serial_name(c));
    }
    FIXED.defs.iter().find(|d| i64::from(d.oid) == oid).map(|d| d.name.to_owned())
}

/// A type by its number, as `format_type()` writes it.
pub fn type_name(s: &Session, oid: i64, typmod: i64) -> String {
    let own = |oid: u32| {
        let o = objects::id_of(oid.into()).and_then(|id| s.db.object_by_id(id))?;
        matches!(o.kind, Kind::Enum(_) | Kind::Domain(_)).then(|| {
            // Names of types are not hidden by tables.
            if is_visible_type(s, &o.name) { quote_name(short_name(&o.name)) } else { in_schema(&o.name) }
        })
    };
    let Ok(n) = u32::try_from(oid) else { return "-".into() };
    if let Some(name) = own(n) {
        return name;
    }
    if let Some(name) = objects::own_elem(n).and_then(own) {
        return format!("{name}[]");
    }
    for (base, end) in [(number::ROW, ""), (number::ROWS, "[]")] {
        if let Some(t) = number::behind(oid, base).and_then(|id| s.db.table_by_id(id)) {
            return format!("{}{end}", shown(s, &t.schema().name));
        }
    }
    let known = format_type(oid, typmod);
    if known != "???" {
        return known;
    }
    let name = fixed_row("pg_type", oid).and_then(|r| fixed_cell("pg_type", r, "typname"));
    name.map_or(known, |n| quote_name(n.to_str().as_str()))
}

fn is_visible_type(s: &Session, inside: &str) -> bool {
    s.sees(inside, |n| s.db.object(Space::Type, n).is_some())
}

/// The number of a type by its name; `None` if there is none.
pub fn type_oid(s: &Session, raw: &str) -> Option<i64> {
    if let Ok((ty, decl, named)) = parse_type(raw) {
        let mut c = ColDef::new("", ty);
        c.set_decl(&decl);
        if named {
            let (base, array) = decl.strip_suffix("[]").map_or((decl.as_str(), false), |b| (b, true));
            if let Some(o) = s.type_named(&inside_name(base)) {
                let oid = o.oid();
                return Some(if array { objects::own_array(oid)? } else { oid }.into());
            }
        } else {
            let plain =
                c.decl().is_empty() && ty == TypeId::Text && !matches!(raw.trim_ascii(), "text" | "pg_catalog.text");
            if !plain {
                return Some(c.catalog_oid().into());
            }
        }
    }
    let name = inside_name(raw);
    let row = FIXED
        .rows
        .get("pg_type")?
        .iter()
        .find(|r| fixed_cell("pg_type", r, "typname").is_some_and(|n| n.to_str().as_str() == name));
    row.and_then(|r| r[0].as_i64())
}

// ---- functions and triggers

/// The arguments of a function as SQL; `all`: also those that it returns, and defaults.
pub fn arguments_sql(w: For, f: &Function, all: bool) -> String {
    let one = |a: &objects::Arg| {
        let mode = match a.mode {
            objects::Mode::In if f.procedure => "IN ",
            objects::Mode::In => "",
            objects::Mode::Out => "OUT ",
            objects::Mode::InOut => "INOUT ",
            objects::Mode::Variadic => "VARIADIC ",
            objects::Mode::Table => return None,
        };
        let name = if a.name.is_empty() { String::new() } else { format!("{} ", quote_name(&a.name)) };
        let has_default = all && !a.default.is_empty();
        let default = if has_default { format!(" DEFAULT {}", expression(w, &a.default)) } else { String::new() };
        Some(format!("{mode}{name}{}{default}", type_sql(w, &a.ty)))
    };
    f.args.iter().filter_map(one).collect::<Vec<_>>().join(", ")
}

/// What a function returns as SQL.
pub fn result_sql(w: For, f: &Function) -> Option<String> {
    if f.procedure {
        return None;
    }
    let cols: Vec<String> = f
        .args
        .iter()
        .filter(|a| a.mode == objects::Mode::Table)
        .map(|a| format!("{} {}", quote_name(&a.name), type_sql(w, &a.ty)))
        .collect();
    Some(match (cols.is_empty(), f.set) {
        (false, _) => format!("TABLE({})", cols.join(", ")),
        (true, true) => format!("SETOF {}", type_sql(w, &f.returns)),
        (true, false) => type_sql(w, &f.returns),
    })
}

/// A function as `pg_get_functiondef()` shows it.
pub fn function_sql(w: For, o: &objects::Object) -> String {
    let Kind::Function(f) = &o.kind else { return String::new() };
    let bare = o.name.split('(').next().unwrap_or(&o.name);
    let (schema, name) = crate::schema::split_name(bare);
    let what = if f.procedure { "PROCEDURE" } else { "FUNCTION" };
    let mut sql = format!(
        "CREATE OR REPLACE {what} {}.{}({})\n",
        quote_name(schema),
        quote_name(name),
        arguments_sql(w, f, true)
    );
    if let Some(r) = result_sql(w, f) {
        sql += &format!(" RETURNS {r}\n");
    }
    sql += &format!(" LANGUAGE {}\n", if f.language == objects::Language::Sql { "sql" } else { "plpgsql" });
    let mut more: Vec<&str> = match f.volatility {
        objects::Volatility::Immutable => vec!["IMMUTABLE"],
        objects::Volatility::Stable => vec!["STABLE"],
        objects::Volatility::Volatile => Vec::new(),
    };
    if f.strict {
        more.push("STRICT");
    }
    if !f.options.is_empty() {
        more.push(&f.options);
    }
    if !more.is_empty() {
        sql += &format!(" {}\n", more.join(" "));
    }
    for (n, v) in &f.settings {
        sql += &format!(" SET {n} TO '{}'\n", v.replace('\'', "''"));
    }
    // The mark must not stand in the body.
    let mut mark = if f.procedure { "$procedure$".to_owned() } else { "$function$".to_owned() };
    while f.body.contains(&mark) {
        mark.insert(1, 'x');
    }
    sql + &format!("AS {mark}{}{mark}\n", f.body)
}

/// A trigger as `pg_get_triggerdef()` shows it.
pub fn trigger_sql(w: For, db: &Database, t: &objects::Trigger) -> Option<String> {
    let table = db.table_by_id(t.table)?.schema().name.clone();
    let (schema, name) = crate::schema::split_name(&table);
    let function = db.object_by_id(t.function)?;
    let when = match t.timing {
        objects::Timing::Before => "BEFORE",
        objects::Timing::After => "AFTER",
        objects::Timing::Instead => "INSTEAD OF",
    };
    let events: Vec<String> = t
        .events
        .iter()
        .map(|e| match e {
            objects::Event::Update if !t.columns.is_empty() => {
                let cols: Vec<String> = t.columns.iter().map(|c| quote_name(c)).collect();
                format!("UPDATE OF {}", cols.join(", "))
            }
            e => crate::interpret::event_name(*e).to_owned(),
        })
        .collect();
    let mut sql = format!("CREATE TRIGGER {} {when} {}", quote_name(&t.name), events.join(" OR "));
    sql += &format!(" ON {}.{}", quote_name(schema), quote_name(name));
    if !t.old_rows.is_empty() || !t.new_rows.is_empty() {
        sql += " REFERENCING";
        for (word, name) in [("OLD", &t.old_rows), ("NEW", &t.new_rows)].into_iter().filter(|x| !x.1.is_empty()) {
            sql += &format!(" {word} TABLE AS {}", quote_name(name));
        }
    }
    sql += if t.each_row { " FOR EACH ROW" } else { " FOR EACH STATEMENT" };
    if !t.when.is_empty() {
        sql += &format!(" WHEN ({})", expression(w, &t.when));
    }
    let args: Vec<String> = t.args.iter().map(|a| format!("'{}'", a.replace('\'', "''"))).collect();
    let bare = function.name.split('(').next().unwrap_or_default();
    Some(sql + &format!(" EXECUTE FUNCTION {}({})", self::function(w, bare), args.join(", ")))
}

// ---- definitions

/// A column or expression of an index.
fn part(w: For, s: &TableSchema, ix: &IndexSchema, c: usize) -> String {
    match c.checked_sub(EXPR) {
        None => quote_name(&s.cols[c].name),
        Some(e) => {
            let sql = expression(w, &ix.exprs[e]);
            // Function calls stand alone, everything else in parentheses.
            match parser::parse_expr(&sql) {
                Ok(crate::ast::Expr::Call(c)) if !c.name.is_empty() => sql,
                // PostgreSQL puts operators in parentheses of their own.
                Ok(crate::ast::Expr::Bin { .. }) => format!("(({sql}))"),
                _ => format!("({sql})"),
            }
        }
    }
}

fn parts(w: For, s: &TableSchema, ix: &IndexSchema) -> String {
    ix.cols.iter().map(|c| part(w, s, ix, *c)).collect::<Vec<_>>().join(", ")
}

pub(super) fn index_text(w: For, s: &TableSchema, ix: &IndexSchema) -> String {
    let unique = if ix.unique { "UNIQUE " } else { "" };
    let kind = if ix.kind == IndexKind::BTree { "btree" } else { "hash" };
    let pred = if ix.pred.is_empty() { String::new() } else { format!(" WHERE ({})", expression(w, &ix.pred)) };
    let (name, table) = (quote_name(short_name(&ix.name)), in_schema(&s.name));
    let order = |i: usize| direction(ix.order.get(i).copied().unwrap_or(0));
    let parts = ix.cols.iter().enumerate().map(|(i, c)| part(w, s, ix, *c) + order(i)).collect::<Vec<_>>().join(", ");
    format!("CREATE {unique}INDEX {name} ON {table} USING {kind} ({parts}){pred}")
}

pub(super) fn pkey_text(s: &TableSchema, c: usize) -> String {
    let (name, table) = (quote_name(short_name(&s.pkey_name())), in_schema(&s.name));
    format!("CREATE UNIQUE INDEX {name} ON {table} USING btree ({})", quote_name(&s.cols[c].name))
}

/// `pg_get_indexdef()`; with `col` only that column, counted from 1.
pub fn index_def(for_whom: &Session, oid: i64, col: i64) -> Option<String> {
    let (db, w) = (&for_whom.db, Some(for_whom));
    let at = usize::try_from(col).ok().and_then(|c| c.checked_sub(1));
    if let Some(s) = number::behind(oid, number::PKEY_INDEX).and_then(|id| db.table_by_id(id)).map(|t| t.schema()) {
        return s.pk_col.map(|c| match at {
            None => pkey_text(&s, c),
            Some(0) => quote_name(&s.cols[c].name),
            Some(_) => String::new(),
        });
    }
    let id = number::behind(oid, number::INDEX)?;
    let ix = db.indexes().into_iter().find(|ix| ix.id == id)?;
    let s = db.table_by_id(ix.table_id)?.schema();
    Some(match at {
        None => index_text(w, &s, &ix),
        Some(i) => ix.cols.get(i).map_or(String::new(), |c| part(w, &s, &ix, *c)),
    })
}

fn names(s: &TableSchema, cols: &[usize]) -> String {
    cols.iter().map(|c| quote_name(&s.cols[*c].name)).collect::<Vec<_>>().join(", ")
}

pub fn foreign_text(w: For, db: &Database, s: &TableSchema, f: &Foreign) -> String {
    let parent = if f.parent == s.id { None } else { db.table_by_id(f.parent).map(|t| t.schema()) };
    let to = parent.as_deref().unwrap_or(s);
    let mut out =
        format!("FOREIGN KEY ({}) REFERENCES {}({})", names(s, &f.cols), relation(w, &to.name), names(to, &f.to));
    if f.full {
        out.push_str(" MATCH FULL");
    }
    for (when, action) in [("UPDATE", f.on_update), ("DELETE", f.on_delete)] {
        if action != crate::schema::Action::Nothing {
            out.push_str(&format!(" ON {when} {}", action.sql()));
        }
    }
    if f.deferrable {
        out.push_str(" DEFERRABLE");
    }
    if f.deferred {
        out.push_str(" INITIALLY DEFERRED");
    }
    if !f.valid {
        out.push_str(" NOT VALID");
    }
    out
}

/// `pg_get_constraintdef()`
pub fn constraint_def(for_whom: &Session, oid: i64) -> Option<String> {
    use number::{PKEY, UNIQUE, behind};
    let (db, w) = (&for_whom.db, Some(for_whom));
    if let Some(s) = behind(oid, PKEY).and_then(|id| db.table_by_id(id)).map(|t| t.schema()) {
        return s.pk_col.map(|c| format!("PRIMARY KEY ({})", quote_name(&s.cols[c].name)));
    }
    if let Some(ix) = behind(oid, UNIQUE).and_then(|id| db.indexes().into_iter().find(|ix| ix.id == id)) {
        let s = db.table_by_id(ix.table_id)?.schema();
        return Some(format!("{} ({})", if ix.primary { "PRIMARY KEY" } else { "UNIQUE" }, parts(w, &s, &ix)));
    }
    let id = objects::id_of(oid);
    for t in id.map_or(Vec::new(), |_| db.tables()) {
        let s = t.schema();
        if let Some(c) = s.checks.iter().find(|c| Some(c.id) == id) {
            let valid = if c.valid { "" } else { " NOT VALID" };
            return Some(format!("CHECK (({})){valid}", expression(w, &c.sql)));
        }
        if let Some(f) = s.foreign.iter().find(|f| Some(f.id) == id) {
            return Some(foreign_text(w, db, &s, f));
        }
    }
    let o = db
        .objects()
        .into_iter()
        .find(|o| matches!(&o.kind, Kind::Domain(d) if (0..d.checks.len()).any(|i| domain_check(o.id, i) == oid)))?;
    let Kind::Domain(d) = &o.kind else { return None };
    let hit = d.checks.iter().enumerate().find(|(i, _)| domain_check(o.id, *i) == oid);
    hit.map(|(_, c)| format!("CHECK (({}))", expression(w, &c.1)))
}

/// The number of a condition of a domain.
pub(super) fn domain_check(id: u32, i: usize) -> i64 {
    i64::from(number::UNIQUE) + 50_000_000 + i64::from(id) * 16 + i as i64
}

/// `pg_get_viewdef()`
pub fn view_def(s: &Session, v: &Value) -> Option<String> {
    let o = match v {
        // A materialized view has the number of its table.
        Value::Int(oid) => match number::table(*oid).and_then(|id| s.db.table_by_id(id)) {
            Some(t) => s.db.object(Space::Relation, &t.schema().name),
            None => objects::id_of(*oid).and_then(|id| s.db.object_by_id(id)),
        },
        v => s.db.object(Space::Relation, &s.inside(&inside_name(v.to_str().as_str()))),
    };
    match &o?.kind {
        Kind::View(v) => Some(view_text(s, v)),
        _ => None,
    }
}

/// The query of a view as the catalog shows it.
pub(super) fn view_text(s: &Session, v: &objects::View) -> String {
    format!(" {};", shown_text(s, &v.sql, true))
}

// ---- comments

fn comment(db: &Database, place: &str) -> Option<String> {
    match &db.object(Space::Comment, place)?.kind {
        Kind::Comment(c) => Some(c.clone()),
        _ => None,
    }
}

/// `obj_description()`: what somebody has written about a table, view, type and so on.
pub fn comment_on(db: &Database, oid: i64, class: u32) -> Option<String> {
    use number::*;
    match class {
        PG_CLASS | 0 if table(oid).is_some_and(|id| db.table_by_id(id).is_some()) => {
            comment(db, &format!("t:{}:", oid.wrapping_sub(TABLE.into())))
        }
        PG_CLASS if behind(oid, INDEX).is_some() => comment(db, &format!("i:{}:", oid.wrapping_sub(INDEX.into()))),
        PG_NAMESPACE if oid == i64::from(PUBLIC) => {
            comment(db, "s:public:").or_else(|| Some("standard public schema".into()))
        }
        PG_CONSTRAINT => constraint_place(db, oid).and_then(|p| comment(db, &p)),
        _ => objects::id_of(oid).and_then(|id| comment(db, &format!("o:{id}:"))),
    }
}

/// Where a comment about a constraint is kept.
pub(super) fn constraint_place(db: &Database, oid: i64) -> Option<String> {
    use number::{PKEY, UNIQUE, behind};
    if let Some(t) = behind(oid, PKEY).and_then(|id| db.table_by_id(id)) {
        return Some(format!("c:{}:{}", t.id, short_name(&t.schema().pkey_name())));
    }
    if let Some(id) = behind(oid, UNIQUE) {
        return db
            .indexes()
            .iter()
            .find(|ix| ix.id == id)
            .map(|ix| format!("c:{}:{}", ix.table_id, short_name(&ix.name)));
    }
    let id = objects::id_of(oid)?;
    db.tables().iter().find_map(|t| {
        let s = t.schema();
        let check = s.checks.iter().find(|c| c.id == id).map(|c| c.name.clone());
        let name = check.or_else(|| s.foreign.iter().find(|f| f.id == id).map(|f| f.name.clone()))?;
        Some(format!("c:{}:{name}", t.id))
    })
}

/// `col_description()`
pub fn column_comment(db: &Database, oid: i64, col: i64) -> Option<String> {
    let at = usize::try_from(col).ok()?.checked_sub(1)?;
    if let Some(t) = number::table(oid).and_then(|id| db.table_by_id(id)) {
        let s = t.schema();
        return comment(db, &format!("t:{}:{}", t.id, s.cols.get(at)?.name));
    }
    let o = db.object_by_id(objects::id_of(oid)?)?;
    let Kind::View(v) = &o.kind else { return None };
    comment(db, &format!("o:{}:{}", o.id, v.cols.get(at)?))
}

/// A number as `regclass`, `regtype`, `regproc` or `regnamespace` shows it, by the number of that type.
pub fn shown_name(s: &Session, oid: i64, kind: i64) -> String {
    let name = match kind {
        2205 => name_of(s, oid),
        2206 => Some(type_name(s, oid, -1)).filter(|n| n != "???"),
        24 | 2202 => match objects::id_of(oid).and_then(|id| s.db.object_by_id(id)) {
            // `f`, or as a `regprocedure` `f(integer)`.
            Some(o) => {
                let (bare, types) = o.name.split_once('(').unwrap_or((&o.name, ""));
                let alone = || {
                    let routines = s.db.routines();
                    s.places().map(|p| routines.named(&format!("{p}.{}", short_name(bare))).len()).sum::<usize>() == 1
                };
                let seen = is_visible_function(s, &o.name) && (kind != 24 || alone());
                let name = if seen { quote_name(short_name(bare)) } else { in_schema(bare) };
                Some(if kind == 24 { name } else { format!("{name}({}", types.replace(", ", ",")) })
            }
            None => fixed_row("pg_proc", oid).and_then(|r| fixed_cell("pg_proc", r, "proname")).map(|n| n.to_text()),
        },
        4089 => schemas(&s.db).into_iter().find(|x| i64::from(x.1) == oid).map(|x| quote_name(&x.0)),
        _ => None,
    };
    name.unwrap_or_else(|| if oid == 0 { "-".into() } else { oid.to_string() })
}

/// The number of a function by its name, which can have the types of its arguments behind it.
pub fn function_oid(s: &Session, raw: &str) -> Res<Option<i64>> {
    let (bare, types) = raw.split_once('(').map_or((raw, None), |(n, t)| (n, Some(t.trim_end_matches(')'))));
    let name = inside_name(bare);
    if let Some(o) = crate::define::function_named(s, &name, types)? {
        return Ok(Some(o.oid().into()));
    }
    let hit = |r: &&crate::value::Row| fixed_cell("pg_proc", r, "proname").is_some_and(|n| n.to_str().as_str() == name);
    Ok(FIXED.rows.get("pg_proc").and_then(|all| all.iter().find(hit)).and_then(|r| r[0].as_i64()))
}

/// The number of a schema; 0 if there is none.
pub fn schema_oid(db: &Database, name: &str) -> u32 {
    schemas(db).into_iter().find(|s| s.0 == name).map_or(0, |s| s.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_as_sql_writes_them() {
        for (raw, want) in [
            ("users", "users"),
            ("Users", "users"),
            ("\"Users\"", "Users"),
            ("public.\"My \"\"T\"\"\"", "public.My \"T\""),
            ("app.t", "app.t"),
            ("db.public.t", "public.t"),
            ("\"a.b\"", "a.b"),
            (" pg_catalog.pg_class ", "pg_class"),
        ] {
            assert_eq!(inside_name(raw), want, "{raw}");
        }
    }
}
