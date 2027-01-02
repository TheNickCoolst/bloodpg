//! CREATE, ALTER and DROP of functions, procedures and triggers.

use super::*;
use crate::ast::AlterFunction;
use crate::names::{Params, functions_of};
use crate::objects::{Arg, Function, Mode, Trigger};
use crate::routine::{Declared, Routine, declared_here};
use crate::schema::IndexSchema;

/// A type as the catalog keeps it: with its schema, and with the type behind `%TYPE`.
fn settled(s: &Session, ty: &str) -> Res<String> {
    let low = ty.to_ascii_lowercase();
    let pseudo = ["void", "trigger", "record", "anyelement", "anyarray", "anynonarray", "anycompatible", "refcursor"];
    if pseudo.contains(&low.as_str()) {
        return Ok(low);
    }
    let (found, name) = declared_here(s, "", ty)?;
    Ok(match found {
        Declared::Plain(c) if c.decl().is_empty() => c.ty.sql_name().to_owned(),
        Declared::Plain(c) if !c.is_built_in() => c.decl().to_owned(),
        // `varchar(10)` is the same as `varchar` here.
        Declared::Plain(c) => match (c.decl().split_once('('), c.decl().split_once(')')) {
            (Some((a, _)), Some((_, b))) => format!("{a}{b}"),
            _ => c.decl().to_owned(),
        },
        _ => name.trim_end_matches("%rowtype").trim_end_matches("%ROWTYPE").to_owned(),
    })
}

fn settle(s: &Session, args: &[Arg]) -> Res<Vec<Arg>> {
    args.iter().map(|a| Ok(Arg { ty: settled(s, &a.ty)?, ..a.clone() })).collect()
}

pub fn create_function(cx: &mut Cx, name: &str, replace: bool, f: &Function) -> Res<()> {
    let inside = cx.s.new_name(name, false)?;
    let mut f = Function { args: settle(cx.s, &f.args)?, returns: settled(cx.s, &f.returns)?, ..f.clone() };
    f.code = std::sync::OnceLock::new();
    if f.returns == "trigger" && !f.args.is_empty() {
        return Err(pg_err("42P13", "trigger functions cannot have declared arguments")
            .hint("The arguments of the trigger can be accessed through TG_NARGS and TG_ARGV instead."));
    }
    let checks = cx.s.setting("check_function_bodies").is_none_or(|v| v != "off" && v != "false");
    if checks {
        f.read()?;
        for a in f.args.iter().filter(|a| !a.default.is_empty()) {
            check_default(cx.s, &a.default)?;
        }
    }
    let full = f.full_name(&inside);
    let db = Arc::clone(&cx.s.db);
    let old = db.object(Space::Function, &full);
    let Some(o) = old else {
        // Tables may use another function with this name, and this one from now on. Or it is one that they miss.
        let known = !db.routines().named(&inside).is_empty();
        let missed = known || db.tables().iter().any(|t| t.schema().broken.is_some());
        let o = db.new_object(&full, Kind::Function(Arc::new(f)));
        let id = o.id;
        db.put_object(o)?;
        if missed {
            follow_functions(cx, id)?;
        }
        return if checks { check_body(cx, id) } else { Ok(()) };
    };
    if !replace {
        fail!("42723", "function \"{}\" already exists with same argument types", short_name(&inside));
    }
    let Kind::Function(was) = &o.kind else { return Ok(()) };
    if was.procedure != f.procedure {
        let what = if was.procedure { "a procedure" } else { "a function" };
        return Err(
            pg_err("42809", "cannot change routine kind").detail(format!("\"{}\" is {what}.", short_name(&inside)))
        );
    }
    let outs = |f: &Function| f.outputs().map(|a| (a.name.clone(), a.ty.clone())).collect::<Vec<_>>();
    if was.returns != f.returns || was.set != f.set || outs(was) != outs(&f) {
        return Err(pg_err("42P13", "cannot change return type of existing function")
            .hint(format!("Use DROP FUNCTION {} first.", short_name(&full))));
    }
    let names = was.inputs().zip(f.inputs()).find(|(a, b)| !a.name.is_empty() && a.name != b.name);
    if let Some((a, _)) = names {
        return Err(pg_err("42P13", format!("cannot change name of input parameter \"{}\"", a.name))
            .hint(format!("Use DROP FUNCTION {} first.", short_name(&full))));
    }
    db.put_object(Object { kind: Kind::Function(Arc::new(f)), ..Object::clone(&o) })?;
    follow_functions(cx, o.id)?;
    if checks { check_body(cx, o.id) } else { Ok(()) }
}

/// Look at the statements of a function. It is there already, because it may call itself.
fn check_body(cx: &mut Cx, id: u32) -> Res<()> {
    let Some(r) = cx.s.db.routines().by_id(id).map(Arc::clone) else { return Ok(()) };
    crate::routine::check_sql(cx.s, &r)
}

/// What tables have made of a function follows when that changes, or when there is a new one with the same name: conditions,
/// generated columns, and indexes, in which the rows may have other places now.
fn follow_functions(cx: &mut Cx, id: u32) -> Res<()> {
    let db = Arc::clone(&cx.s.db);
    let Some(o) = db.object_by_id(id) else { return Ok(()) };
    let bare = o.name.split('(').next().unwrap_or(&o.name);
    // Functions in SQL become what they calculate, so they can also be inside of others.
    let uses = |sql: &str, s: &TableSchema| {
        let inside = || functions_of(&db, sql, Names::of_table(s, short_name(&s.name)));
        sql.contains('(') && (calls(sql, bare) || inside().is_ok_and(|all| all.contains(&id)))
    };
    let by_function = |ix: &IndexSchema, s: &TableSchema| ix.exprs.iter().chain([&ix.pred]).any(|e| uses(e, s));
    let in_rows = |s: &TableSchema| {
        let generated = |c: &ColDef| c.generated.as_ref().is_some_and(|g| uses(&g.sql, s));
        s.broken.is_some() || s.checks.iter().any(|c| uses(&c.sql, s)) || s.cols.iter().any(generated)
    };
    for t in db.tables() {
        let s = t.schema();
        if !in_rows(&s) && !t.indexes().iter().any(|ix| by_function(&ix.schema, &s)) {
            continue;
        }
        hold(cx.s, &t)?;
        // Others may have changed it until now.
        let Some(t) = db.table_by_id(t.id) else { continue };
        let schema = t.schema();
        let all: Vec<IndexSchema> =
            t.indexes().iter().map(|ix| ix.schema.clone()).filter(|ix| by_function(ix, &schema)).collect();
        if schema.broken.is_some() {
            db.bind_kept_table(&db.to_change(t, false));
        } else if in_rows(&schema) {
            db.bind_table(t)?;
        }
        for ix in all {
            db.drop_index(&ix.name)?;
            db.create_index(&NewIndex {
                name: &ix.name,
                table: &schema.name,
                parts: &parts_of(&ix, &schema),
                unique: ix.unique,
                kind: ix.kind,
                primary: ix.primary,
                pred: &ix.pred,
                plain: ix.plain,
            })?;
        }
    }
    db.changed();
    Ok(())
}

/// The function that a statement about functions means.
fn find(s: &Session, name: &str, args: Option<&[Arg]>, procedure: Option<bool>) -> Res<Option<Arc<Object>>> {
    let kind = |o: &Arc<Object>| matches!(&o.kind, Kind::Function(f) if procedure.is_none_or(|p| p == f.procedure));
    let names: Vec<String> = match name.contains('.') {
        true => vec![plain_name(name).to_owned()],
        false => s.places().map(|p| plain_name(&format!("{p}.{name}")).to_owned()).collect(),
    };
    for inside in names {
        if let Some(args) = args {
            // OUT arguments may be named, but do not matter.
            let Ok(all) = settle(s, args) else { continue };
            let types: Vec<&str> =
                all.iter().filter(|a| !matches!(a.mode, Mode::Out | Mode::Table)).map(|a| a.ty.as_str()).collect();
            let full = format!("{inside}({})", types.join(", "));
            if let Some(o) = s.db.object(Space::Function, &full).filter(|o| kind(o)) {
                return Ok(Some(o));
            }
            continue;
        }
        let prefix = format!("{inside}(");
        let all: Vec<Arc<Object>> =
            s.db.objects().into_iter().filter(|o| o.name.starts_with(&prefix) && kind(o)).collect();
        match all.as_slice() {
            [] => {}
            [one] => return Ok(Some(Arc::clone(one))),
            _ => {
                return Err(pg_err("42725", format!("function name \"{}\" is not unique", short_name(name)))
                    .hint("Specify the argument list to select the function unambiguously."));
            }
        }
    }
    Ok(None)
}

/// The only function with a name.
pub fn only_one(s: &Session, name: &str) -> Res<Option<Arc<Object>>> {
    find(s, name, None, None)
}

fn shown(name: &str, args: Option<&[Arg]>) -> String {
    let types = args.map(|a| a.iter().map(|a| a.ty.as_str()).collect::<Vec<_>>().join(","));
    format!("{}({})", short_name(name), types.unwrap_or_default())
}

/// The object of a function for COMMENT; `types` are those of its arguments, possibly empty.
pub fn for_comment(s: &Session, name: &str, types: &str) -> Res<Arc<Object>> {
    let args: Vec<Arg> = types
        .split(", ")
        .filter(|t| !t.is_empty())
        .map(|t| Arg { mode: Mode::In, name: String::new(), ty: t.to_owned(), default: String::new() })
        .collect();
    let found = match find(s, name, Some(&args), None)? {
        None if args.is_empty() => find(s, name, None, None)?,
        o => o,
    };
    found.ok_or_else(|| pg_err("42883", format!("function {} does not exist", shown(name, Some(&args)))))
}

pub fn alter_function(cx: &mut Cx, name: &str, args: Option<&[Arg]>, action: &AlterFunction) -> Res<()> {
    let Some(o) = find(cx.s, name, args, None)? else {
        fail!("42883", "function {} does not exist", shown(name, args));
    };
    let o = kept_here(cx.s, &o)?;
    let Kind::Function(f) = &o.kind else { return Ok(()) };
    let db = Arc::clone(&cx.s.db);
    let bare = o.name.split('(').next().unwrap_or(&o.name);
    let mut new = Function::clone(f);
    match action {
        AlterFunction::Rename(n) => return rename(cx, &o, f, &beside(bare, n)),
        AlterFunction::Schema(s) => {
            let to = cx.s.new_name(&format!("{s}.{}", short_name(bare)), false)?;
            return rename(cx, &o, f, &to);
        }
        AlterFunction::Options(o) => {
            new.volatility = o.volatility.unwrap_or(f.volatility);
            new.strict = o.strict.unwrap_or(f.strict);
            for (n, v) in &o.settings {
                new.settings.retain(|s| s.0 != *n && n != "all");
                if let Some(v) = v {
                    new.settings.push((n.clone(), v.clone()));
                }
            }
        }
    }
    db.put_object(Object { kind: Kind::Function(Arc::new(new)), ..Object::clone(&o) })?;
    follow_functions(cx, o.id)
}

/// Give a function another name; `new` is the one inside, without arguments.
pub fn rename(cx: &mut Cx, o: &Arc<Object>, f: &Function, new: &str) -> Res<()> {
    let db = Arc::clone(&cx.s.db);
    let bare = o.name.split('(').next().unwrap_or(&o.name);
    if new == bare {
        return Ok(());
    }
    let full = f.full_name(new);
    if db.object(Space::Function, &full).is_some() {
        fail!("42723", "function \"{}\" already exists with same argument types", short_name(new));
    }
    if db.routines().named(bare).len() > 1 {
        // Which of them a definition means is only known where it is used.
        let used = std::cell::Cell::new(false);
        db.rewrite(&|sql, query| {
            parser::rename(sql, query, |m| {
                used.set(used.get() || m.of == Naming::Function && plain_name(&m.name) == bare);
                None
            });
            None
        })?;
        if used.get() {
            let name = short_name(bare);
            fail!(
                "0A000",
                "bloodpg cannot rename \"{name}\", because definitions use one of the functions with this name"
            );
        }
    }
    db.put_object(Object { name: full, ..Object::clone(o) })?;
    follow_name(cx, Naming::Function, bare, new)
}

pub fn drop_function(
    cx: &mut Cx,
    procedure: Option<bool>,
    (name, args): (&str, Option<&[Arg]>),
    if_exists: bool,
    cascade: bool,
    out: &mut QueryResult,
) -> Res<()> {
    match find(cx.s, name, args, procedure)? {
        Some(o) => drop_one(cx, &o, cascade),
        None => {
            let what = if procedure == Some(true) { "procedure" } else { "function" };
            let text = format!("{what} {} does not exist", shown(name, args));
            if if_exists {
                out.notices.push(Notice::new("00000", format!("{text}, skipping")));
                return Ok(());
            }
            Err(pg_err("42883", text))
        }
    }
}

/// Find out what a view means, without running it.
fn look_at(cx: &mut Cx, view: &str) -> Res<()> {
    let all = parse_query(&format!("select * from {}", crate::catalog::in_schema(view)))?;
    let full = expand::query(cx.s, &all)?;
    select::describe(cx, &full).map(drop)
}

/// Does an expression call a function with this name?
fn calls(sql: &str, name: &str) -> bool {
    sql.contains(name)
        && parse_expr(sql).is_ok_and(|e| {
            e.any(|x| matches!(x, Expr::Call(c) if c.func == crate::func::Func::Unknown && plain_name(&c.name) == name))
        })
}

/// Drop a function, and with `cascade` everything that calls it.
pub fn drop_one(cx: &mut Cx, o: &Arc<Object>, cascade: bool) -> Res<()> {
    let db = Arc::clone(&cx.s.db);
    let o = &kept_here(cx.s, o)?;
    let bare = o.name.split('(').next().unwrap_or(&o.name);
    // Several functions can have this name. Then only the types of the arguments tell which of them a call means.
    let alone = db.routines().named(bare).len() <= 1;
    let users = users::Users {
        what: format!("function {}", short_name(&o.name)),
        text: &|sql, names| {
            calls(sql, bare) && (alone || functions_of(&db, sql, names()).map_or(true, |all| all.contains(&o.id)))
        },
        view: &|cx, x, v| {
            let mut hit = false;
            expand::visit(&v.query, &mut |p| {
                hit |= match p {
                    Part::Expr(Expr::Call(c)) => plain_name(&c.name) == bare,
                    Part::Call(c) => plain_name(&c.name) == bare,
                    _ => false,
                };
            });
            if hit && !alone {
                let (r, all) = crate::routine::meant_by(|| look_at(cx, &x.name));
                hit = r.is_err() || all.contains(&o.id);
            }
            hit
        },
        object: &|x| matches!(&x.kind, Kind::Trigger(t) if t.function == o.id),
    };
    users::drop_users(cx, &users, cascade)?;
    db.drop_object(o.id)
}

// ---- triggers

/// The name of a trigger in the catalog.
fn key(table: u32, name: &str) -> String {
    format!("{table}.{name}")
}

pub fn create_trigger(cx: &mut Cx, table: &str, function: &str, replace: bool, t: &Trigger) -> Res<()> {
    if matches!(cx.s.db.object(Space::Relation, &cx.s.inside(table)).map(|o| o.kind.clone()), Some(Kind::View(_))) {
        fail!("0A000", "triggers on views are not supported by bloodpg");
    }
    let on = held(cx.s, table)?;
    let schema = on.schema();
    let short = short_name(&schema.name);
    if t.timing == Timing::Instead {
        return Err(
            pg_err("42809", format!("\"{short}\" is a table")).detail("Tables cannot have INSTEAD OF triggers.")
        );
    }
    if t.each_row && t.events.contains(&Event::Truncate) {
        fail!("0A000", "TRUNCATE FOR EACH ROW triggers are not supported");
    }
    if (!t.old_rows.is_empty() || !t.new_rows.is_empty()) && t.timing != Timing::After {
        fail!("42P17", "transition table name can only be specified for an AFTER trigger");
    }
    for c in &t.columns {
        if !schema.cols.iter().any(|x| x.name == *c) {
            fail!("42703", "column \"{c}\" of relation \"{short}\" does not exist");
        }
    }
    let Some(o) = find(cx.s, function, Some(&[]), Some(false))? else {
        fail!("42883", "function {function}() does not exist");
    };
    let routine: Arc<Routine> = match cx.s.db.routines().by_id(o.id) {
        Some(r) => Arc::clone(r),
        None => fail!("42883", "function {function}() does not exist"),
    };
    crate::trigger::check(&routine)?;
    if !t.when.is_empty() {
        check_when(cx, t, &schema)?;
    }
    let db = Arc::clone(&cx.s.db);
    let new = Trigger { table: on.id, function: o.id, ..t.clone() };
    let name = key(on.id, &t.name);
    match db.object(Space::Trigger, &name) {
        Some(_) if !replace => fail!("42710", "trigger \"{}\" for relation \"{short}\" already exists", t.name),
        Some(old) => db.put_object(Object { kind: Kind::Trigger(Arc::new(new)), ..Object::clone(&old) }),
        None => db.put_object(db.new_object(&name, Kind::Trigger(Arc::new(new)))),
    }
}

/// Is a WHEN about columns that are there?
fn check_when(cx: &mut Cx, t: &Trigger, schema: &TableSchema) -> Res<()> {
    let mut e = parse_expr(&t.when)?;
    let uses = |side: &str| e.any(|x| matches!(x, Expr::Col { table: Some(t), .. } if t == side));
    let (old, new) = (uses("old"), uses("new"));
    if (old || new) && !t.each_row {
        fail!("42P17", "statement trigger's WHEN condition cannot reference column values");
    }
    if old && t.events.contains(&Event::Insert) {
        fail!("42P17", "INSERT trigger's WHEN condition cannot reference OLD values");
    }
    if new && t.events.contains(&Event::Delete) {
        fail!("42P17", "DELETE trigger's WHEN condition cannot reference NEW values");
    }
    if e.any(|x| matches!(x, Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. })) {
        fail!("0A000", "cannot use subquery in trigger WHEN condition");
    }
    expand::expr(&cx.s.db, &mut e)?;
    let mut names = Names::of_table(schema, "old");
    names.append(&Names::of_table(schema, "new"));
    let (none, params) = (Outer::default(), Params::of(cx.s));
    Scope { names, lenient: false, outer: &none, params: &params }.resolve(&e, false)?;
    Ok(())
}

fn trigger_of(s: &Session, name: &str, table: &str) -> Res<Option<Arc<Object>>> {
    let t = s.find_table(table)?;
    Ok(s.db.object(Space::Trigger, &key(t.id, name)))
}

pub fn drop_trigger(cx: &mut Cx, name: &str, table: &str, if_exists: bool, out: &mut QueryResult) -> Res<()> {
    if if_exists && cx.s.table(table).is_none() {
        skipping(out, "relation", table);
        return Ok(());
    }
    held(cx.s, table)?;
    match trigger_of(cx.s, name, table)? {
        Some(o) => cx.s.db.drop_object(o.id),
        None if if_exists => {
            let text = format!("trigger \"{name}\" for relation \"{}\" does not exist, skipping", short_name(table));
            out.notices.push(Notice::new("00000", text));
            Ok(())
        }
        None => fail!("42704", "trigger \"{name}\" for table \"{}\" does not exist", short_name(table)),
    }
}

pub fn rename_trigger(cx: &mut Cx, name: &str, table: &str, new: &str) -> Res<()> {
    let on = held(cx.s, table)?;
    let Some(o) = trigger_of(cx.s, name, table)? else {
        fail!("42704", "trigger \"{name}\" for table \"{}\" does not exist", short_name(table));
    };
    let Kind::Trigger(t) = &o.kind else { return Ok(()) };
    let db = Arc::clone(&cx.s.db);
    if db.object(Space::Trigger, &key(on.id, new)).is_some() {
        fail!("42710", "trigger \"{new}\" for relation \"{}\" already exists", short_name(table));
    }
    let t = Trigger { name: new.to_owned(), ..Trigger::clone(t) };
    db.put_object(Object { name: key(on.id, new), kind: Kind::Trigger(Arc::new(t)), ..Object::clone(&o) })
}

/// ENABLE and DISABLE TRIGGER; without a name all of a table.
pub fn switch_triggers(cx: &mut Cx, table: u32, name: Option<&str>, on: bool) -> Res<()> {
    let db = Arc::clone(&cx.s.db);
    let all = db.triggers_of(table).unwrap_or_default();
    let mut any = false;
    for t in all.iter().filter(|t| name.is_none_or(|n| n == t.name)) {
        any = true;
        if let Some(o) = db.object(Space::Trigger, &key(table, &t.name))
            && t.enabled != on
        {
            let t = Trigger { enabled: on, ..Trigger::clone(t) };
            db.put_object(Object { kind: Kind::Trigger(Arc::new(t)), ..Object::clone(&o) })?;
        }
    }
    match name {
        Some(n) if !any => fail!("42704", "trigger \"{n}\" for this table does not exist"),
        _ => Ok(()),
    }
}
