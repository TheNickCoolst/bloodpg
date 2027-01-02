//! What uses a function or a type that is about to be dropped: with CASCADE it goes along, without it is an error.

use super::*;
use crate::database::Database;
use crate::ddl::type_name;
use crate::error::PgError;
use crate::schema::{IndexSchema, TypeId};

/// How to find out what uses something.
pub struct Users<'a> {
    /// `function norm(text)`
    pub what: String,
    /// Does an expression that is stored use it? The names are the columns that it can read.
    pub text: &'a dyn Fn(&str, &dyn Fn() -> Names) -> bool,
    pub view: &'a dyn Fn(&mut Cx, &Object, &View) -> bool,
    /// Does an object use it in another way, as a trigger uses its function?
    pub object: &'a dyn Fn(&Object) -> bool,
}

impl Users<'_> {
    fn refused(&self, by: &str) -> PgError {
        pg_err("2BP01", format!("cannot drop {} because other objects depend on it", self.what))
            .detail(format!("{by} depends on {}.", self.what))
            .hint("Use DROP ... CASCADE to drop the dependent objects too.")
    }
}

/// Drop everything that uses it, or say what does.
pub fn drop_users(cx: &mut Cx, u: &Users, cascade: bool) -> Res<()> {
    let db = Arc::clone(&cx.s.db);
    for x in db.objects() {
        let hit = (u.object)(&x);
        let hit = hit
            || match &x.kind {
                Kind::Domain(d) => {
                    (u.text)(&d.default, &Names::default) || d.checks.iter().any(|c| in_check(&db, u, d, c))
                }
                Kind::Trigger(t) => (u.text)(&t.when, &|| sides(&db, t)),
                Kind::View(v) => (u.view)(cx, &x, v),
                _ => false,
            };
        if !hit {
            continue;
        }
        if !cascade {
            return Err(u.refused(&shown(&db, &x)));
        }
        // It may be gone with something else by now.
        let Some(x) = kept(cx.s, &x)? else { continue };
        let Kind::Domain(d) = &x.kind else {
            drop_object(cx, &x, true)?;
            continue;
        };
        // Its conditions can go alone, but its default is a part of it.
        if (u.object)(&x) || (u.text)(&d.default, &Names::default) {
            drop_object(cx, &x, true)?;
            continue;
        }
        for (t, _) in db.uses_of_type(&x.name) {
            hold(cx.s, &t)?;
        }
        let mut new = d.clone();
        new.checks.retain(|c| !in_check(&db, u, d, c));
        db.put_object(Object { kind: Kind::Domain(new), ..Object::clone(&x) })?;
        db.type_changed(&x.name)?;
    }
    for t in db.tables() {
        // The table of a materialized view may be gone with it.
        if db.table_by_id(t.id).is_some() && Uses::of(u, &t).any() {
            in_table(cx, u, &t, cascade)?;
        }
    }
    Ok(())
}

/// What in the definition of a table uses it.
struct Uses {
    defaults: Vec<String>,
    indexes: Vec<String>,
    checks: Vec<String>,
    generated: Vec<String>,
}

impl Uses {
    fn of(u: &Users, t: &Table) -> Uses {
        let s = t.schema();
        let names = || Names::of_table(&s, short_name(&s.name));
        let cols = |hit: &dyn Fn(&ColDef) -> bool| s.cols.iter().filter(|c| hit(c)).map(|c| c.name.clone()).collect();
        let in_index = |ix: &IndexSchema| ix.exprs.iter().chain([&ix.pred]).any(|sql| (u.text)(sql, &names));
        Uses {
            defaults: cols(&|c| (u.text)(&c.default_expr, &Names::default)),
            generated: cols(&|c| c.generated.as_ref().is_some_and(|g| (u.text)(&g.sql, &names))),
            checks: s.checks.iter().filter(|c| (u.text)(&c.sql, &names)).map(|c| c.name.clone()).collect(),
            indexes: t.indexes().iter().filter(|ix| in_index(&ix.schema)).map(|ix| ix.schema.name.clone()).collect(),
        }
    }

    fn any(&self) -> bool {
        [&self.defaults, &self.indexes, &self.checks, &self.generated].iter().any(|all| !all.is_empty())
    }
}

fn in_table(cx: &mut Cx, u: &Users, t: &Arc<Table>, cascade: bool) -> Res<()> {
    let db = Arc::clone(&cx.s.db);
    if cascade {
        hold(cx.s, t)?;
    }
    // Others may have changed it until now.
    let Some(t) = db.table_by_id(t.id) else { return Ok(()) };
    let (all, schema) = (Uses::of(u, &t), t.schema());
    let table = short_name(&schema.name);
    let allowed = |by: String| if cascade { Ok(()) } else { Err(u.refused(&by)) };
    for c in &all.defaults {
        allowed(format!("default value for column {c} of table {table}"))?;
        db.alter_column(latest(cx.s, t.id)?, c, &AlterCol::DropDefault)?;
    }
    for ix in &all.indexes {
        allowed(format!("index {}", short_name(ix)))?;
        db.drop_index(ix)?;
    }
    for c in &all.checks {
        allowed(format!("constraint {c} on table {table}"))?;
        db.drop_constraint(latest(cx.s, t.id)?, c, false, true)?;
    }
    for c in &all.generated {
        allowed(format!("column {c} of table {table}"))?;
        db.drop_column(latest(cx.s, t.id)?, c, true)?;
    }
    Ok(())
}

/// Is it in a condition of a domain?
fn in_check(db: &Database, u: &Users, d: &Domain, check: &(String, String)) -> bool {
    (u.text)(&check.1, &|| {
        let (ty, decl, _) = parse_type(&d.base).unwrap_or((TypeId::Text, String::new(), false));
        let mut c = ColDef::new("value", ty);
        c.set_decl(&decl);
        // Without the type behind it, the text of a value is all there is.
        let _ = db.resolve_type(&mut c, false);
        Names::of_table(&TableSchema::new(0, "", vec![c], None), "")
    })
}

/// The columns that the condition of a trigger can read.
fn sides(db: &Database, t: &crate::objects::Trigger) -> Names {
    let schema = db.table_by_id(t.table).map(|t| t.schema()).unwrap_or_default();
    let mut names = Names::of_table(&schema, "old");
    names.append(&Names::of_table(&schema, "new"));
    names
}

/// An object as messages name it.
fn shown(db: &Database, o: &Object) -> String {
    let name = short_name(&o.name);
    match &o.kind {
        Kind::Trigger(t) => {
            let table = db.table_by_id(t.table).map(|t| t.schema().name.clone()).unwrap_or_default();
            format!("trigger {} on table {}", t.name, short_name(&table))
        }
        Kind::View(v) if v.materialized => format!("materialized view {name}"),
        Kind::View(_) => format!("view {name}"),
        Kind::Function(f) => format!("{} {name}", if f.procedure { "procedure" } else { "function" }),
        _ => format!("type {name}"),
    }
}

/// Drop what uses a type, beside the columns that have it.
pub fn drop_users_of_type(cx: &mut Cx, name: &str, cascade: bool) -> Res<()> {
    let is_it = |decl: &str| decl.contains(short_name(name)) && type_name(decl.trim_end_matches("[]")) == name;
    let mentions = |sql: &str, query: bool| {
        let hit = std::cell::Cell::new(false);
        if sql.contains(short_name(name)) {
            parser::rename(sql, query, |m| {
                hit.set(hit.get() || m.of == Naming::Type && plain_name(&m.name) == name);
                None
            });
        }
        hit.get()
    };
    let users = Users {
        what: format!("type {}", short_name(name)),
        text: &|sql, _| mentions(sql, false),
        view: &|_, _, v| mentions(&v.sql, true),
        object: &|o| match &o.kind {
            Kind::Domain(d) => is_it(&d.base),
            Kind::Function(f) => {
                is_it(&f.returns) || f.args.iter().any(|a| is_it(&a.ty) || mentions(&a.default, false))
            }
            _ => false,
        },
    };
    drop_users(cx, &users, cascade)
}

/// What names a label of an enum, as messages say it. It has the label as a constant.
pub fn names_label(db: &Database, name: &str, label: &str) -> Option<String> {
    let tables = db.uses_of_type(name);
    let has = |id: u32| tables.iter().any(|(t, _)| t.id == id);
    let is_it = |text: &str| {
        let list = || {
            text.starts_with('{')
                && crate::scalar::elems(&Value::text(text))
                    .is_ok_and(|all| all.iter().flatten().any(|e| e.as_str() == label))
        };
        text == label || list()
    };
    // Without a column of this type, only a cast can make a label of a literal.
    let hit = |sql: &str, near: bool| (near || sql.contains(short_name(name))) && parser::has_literal(sql, is_it);
    for t in db.tables() {
        let (s, near) = (t.schema(), has(t.id));
        let table = short_name(&s.name);
        let of_table = |what: String| Some(format!("{what} of table {table}"));
        if let Some(c) = s.checks.iter().find(|c| hit(&c.sql, near)) {
            return of_table(format!("constraint {}", c.name));
        }
        let in_col =
            |c: &&ColDef| hit(&c.default_expr, near) || c.generated.as_ref().is_some_and(|g| hit(&g.sql, near));
        if let Some(c) = s.cols.iter().find(in_col) {
            return of_table(format!("column {}", c.name));
        }
        let in_index =
            |ix: &&crate::table::Index| ix.schema.exprs.iter().chain([&ix.schema.pred]).any(|e| hit(e, near));
        if let Some(ix) = t.indexes().iter().find(in_index) {
            return of_table(format!("index {}", short_name(&ix.schema.name)));
        }
    }
    let near: Vec<String> = tables.iter().map(|(t, _)| t.schema().name.clone()).collect();
    let views = db.views_of(&near);
    let found = db.objects().into_iter().find(|o| match &o.kind {
        Kind::View(v) => hit(&v.sql, views.iter().any(|x| x.id == o.id)),
        Kind::Domain(d) => hit(&d.default, false) || d.checks.iter().any(|c| hit(&c.1, false)),
        Kind::Trigger(t) => hit(&t.when, has(t.table)),
        _ => false,
    });
    found.map(|o| shown(db, &o))
}
