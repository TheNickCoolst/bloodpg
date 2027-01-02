//! The rows of `information_schema`.

use std::sync::Arc;

use super::postgres::{constraints, counters, indexes, tables, view_columns, views};
use super::text::{constraint_def, shown_text, type_name, view_text};
use super::{Out, put, schemas};
use crate::objects::{Kind, Space};
use crate::schema::{Action, ColDef, Foreign, Identity, Rule, TableSchema, array_elem_oid, short_name, split_name};
use crate::session::Session;

const OWNER: &str = "postgres";

fn yes(b: bool) -> &'static str {
    if b { "YES" } else { "NO" }
}

fn rule(a: Action) -> &'static str {
    match a {
        Action::Nothing => "NO ACTION",
        other => other.sql(),
    }
}

/// What `columns` says about a type: its name, the schema and name inside, and its sizes.
struct Type {
    shown: String,
    schema: String,
    name: String,
    length: Option<i64>,
    octets: Option<i64>,
    precision: Option<i64>,
    radix: Option<i64>,
    scale: Option<i64>,
    time: Option<i64>,
}

fn type_of(s: &Session, oid: u32, c: Option<&ColDef>) -> Type {
    let mut t = Type {
        shown: type_name(s, oid.into(), -1),
        schema: "pg_catalog".into(),
        name: String::new(),
        length: None,
        octets: None,
        precision: None,
        radix: None,
        scale: None,
        time: None,
    };
    let elem = array_elem_oid(oid);
    if let Some(o) = crate::objects::id_of(oid.into()).and_then(|id| s.db.object_by_id(id)) {
        let (schema, name) = split_name(&o.name);
        (t.shown, t.schema, t.name) = ("USER-DEFINED".into(), schema.to_owned(), name.to_owned());
        return t;
    }
    if elem != 0 {
        let own = crate::objects::id_of(elem.into()).and_then(|id| s.db.object_by_id(id));
        let name = match &own {
            Some(o) => {
                split_name(&o.name).0.clone_into(&mut t.schema);
                short_name(&o.name).to_owned()
            }
            None => crate::schema::sql_type(elem).map_or(String::new(), |e| e.name.to_owned()),
        };
        (t.shown, t.name) = ("ARRAY".into(), format!("_{name}"));
        return t;
    }
    t.name = crate::schema::sql_type(oid).map_or("text".into(), |x| x.name.to_owned());
    if oid == 1042 {
        t.shown = "character".into();
    }
    let rule = c.map_or(Rule::None, ColDef::rule);
    match oid {
        21 => (t.precision, t.radix, t.scale) = (Some(16), Some(2), Some(0)),
        23 => (t.precision, t.radix, t.scale) = (Some(32), Some(2), Some(0)),
        20 => (t.precision, t.radix, t.scale) = (Some(64), Some(2), Some(0)),
        700 => (t.precision, t.radix) = (Some(24), Some(2)),
        701 => (t.precision, t.radix) = (Some(53), Some(2)),
        1700 => {
            t.radix = Some(10);
            if let Rule::Numeric(p, x) = rule {
                (t.precision, t.scale) = (Some(p), Some(x));
            }
        }
        1083 | 1114 | 1184 | 1266 | 1186 => {
            t.time = Some(if let Rule::Precision(n) = rule { n } else { 6 });
        }
        1082 => t.time = Some(0),
        25 | 1042 | 1043 => {
            t.octets = Some(1_073_741_824);
            if let Rule::Varchar(n) | Rule::Bpchar(n) = rule {
                (t.length, t.octets) = (Some(n), Some(n * 4));
            }
        }
        _ => {}
    }
    t
}

/// A type of a declaration: as it is shown, and its schema and name inside.
fn shown_type(s: &Session, ty: &str) -> (String, String, String) {
    use crate::routine::{Declared, declared};
    match declared(&s.db, "", ty) {
        Ok(Declared::Plain(c)) => {
            let t = type_of(s, c.wire_oid(), Some(&c));
            (t.shown, t.schema, t.name)
        }
        Ok(Declared::Row(_)) => {
            let name = super::inside_name(ty);
            let (schema, name) = split_name(&name);
            ("USER-DEFINED".into(), schema.to_owned(), name.to_owned())
        }
        _ => (ty.to_owned(), "pg_catalog".into(), ty.to_owned()),
    }
}

/// What a function returns; nothing for a procedure.
fn result_type(s: &Session, f: &crate::objects::Function) -> Option<(String, String, String)> {
    (!f.procedure).then(|| shown_type(s, &f.returns))
}

pub(super) fn fill(s: &mut Session, out: &mut Out) {
    let db = s.db.name.clone();
    let db = db.as_str();
    match out.def.name.trim_start_matches("information_schema.") {
        "information_schema_catalog_name" => put!(out, "catalog_name" => db),
        "schemata" => {
            for (name, _) in schemas(&s.db) {
                put!(out, "catalog_name" => db, "schema_name" => name, "schema_owner" => OWNER);
            }
        }
        "tables" => {
            for (_, d) in tables(s) {
                // A materialized view is no table for the standard.
                if s.db.object(Space::Relation, &d.name).is_some() {
                    continue;
                }
                let kind = if d.is_temp { "LOCAL TEMPORARY" } else { "BASE TABLE" };
                put!(out, "table_catalog" => db, "table_schema" => d.split().0, "table_name" => d.split().1,
                    "table_type" => kind, "is_insertable_into" => "YES", "is_typed" => "NO");
            }
            for o in views(s) {
                let (schema, name) = split_name(&o.name);
                put!(out, "table_catalog" => db, "table_schema" => schema, "table_name" => name,
                    "table_type" => "VIEW", "is_insertable_into" => "NO", "is_typed" => "NO");
            }
            for d in &super::FIXED.defs {
                let (schema, name) = d.name.split_once('.').unwrap_or(("pg_catalog", d.name));
                put!(out, "table_catalog" => db, "table_schema" => schema, "table_name" => name,
                    "table_type" => if d.view { "VIEW" } else { "BASE TABLE" }, "is_insertable_into" => "NO",
                    "is_typed" => "NO");
            }
        }
        "routines" => {
            for o in s.db.objects() {
                let Kind::Function(f) = &o.kind else { continue };
                let (schema, name) = split_name(o.name.split('(').next().unwrap_or(&o.name));
                let sql = f.language == crate::objects::Language::Sql;
                let t = result_type(s, f);
                put!(out, "specific_catalog" => db, "specific_schema" => schema,
                    "specific_name" => format!("{name}_{}", o.oid()), "routine_catalog" => db,
                    "routine_schema" => schema, "routine_name" => name,
                    "routine_type" => if f.procedure { "PROCEDURE" } else { "FUNCTION" },
                    "data_type" => t.as_ref().map(|t| t.0.clone()),
                    "type_udt_catalog" => t.as_ref().map(|_| db.to_owned()),
                    "type_udt_schema" => t.as_ref().map(|t| t.1.clone()),
                    "type_udt_name" => t.as_ref().map(|t| t.2.clone()),
                    "dtd_identifier" => t.as_ref().map(|_| "0"),
                    "routine_body" => if sql { "SQL" } else { "EXTERNAL" }, "routine_definition" => f.body.as_str(),
                    "external_language" => if sql { "SQL" } else { "PLPGSQL" }, "parameter_style" => "GENERAL",
                    "is_deterministic" => yes(f.volatility == crate::objects::Volatility::Immutable),
                    "sql_data_access" => "MODIFIES", "is_null_call" => (!f.procedure).then(|| yes(f.strict)),
                    "schema_level_routine" => "YES", "max_dynamic_result_sets" => 0, "security_type" => "INVOKER",
                    "is_user_defined_cast" => "NO", "is_implicitly_invocable" => "NO");
            }
        }
        "parameters" => {
            for o in s.db.objects() {
                let Kind::Function(f) = &o.kind else { continue };
                let (schema, name) = split_name(o.name.split('(').next().unwrap_or(&o.name));
                for (i, a) in f.args.iter().enumerate() {
                    let t = shown_type(s, &a.ty);
                    let mode = match a.mode {
                        crate::objects::Mode::In | crate::objects::Mode::Variadic => "IN",
                        crate::objects::Mode::InOut => "INOUT",
                        _ => "OUT",
                    };
                    put!(out, "specific_catalog" => db, "specific_schema" => schema,
                        "specific_name" => format!("{name}_{}", o.oid()), "ordinal_position" => i + 1,
                        "parameter_mode" => mode, "is_result" => "NO", "as_locator" => "NO",
                        "parameter_name" => (!a.name.is_empty()).then(|| a.name.clone()), "data_type" => t.0,
                        "udt_catalog" => db, "udt_schema" => t.1, "udt_name" => t.2,
                        "dtd_identifier" => (i + 1).to_string(),
                        "parameter_default" => (!a.default.is_empty()).then(|| shown_text(s, &a.default, false)));
                }
            }
        }
        "triggers" => {
            for o in s.db.objects() {
                let Kind::Trigger(t) = &o.kind else { continue };
                let Some(table) = s.db.table_by_id(t.table) else { continue };
                let d = table.schema();
                let (schema, name) = d.split();
                let full = super::trigger_sql(Some(s), &s.db, t).unwrap_or_default();
                let action = full.find("EXECUTE FUNCTION").map_or("", |i| &full[i..]);
                let same = |o: &crate::objects::Trigger| o.timing == t.timing && o.each_row == t.each_row;
                for e in t.events.iter().filter(|e| **e != crate::objects::Event::Truncate) {
                    let list = s.db.triggers_of(t.table).unwrap_or_default();
                    let order = list.iter().filter(|o| same(o) && o.events.contains(e) && o.name <= t.name).count();
                    let text = |s: &String| (!s.is_empty()).then(|| s.clone());
                    put!(out, "trigger_catalog" => db, "trigger_schema" => schema, "trigger_name" => &t.name,
                        "event_manipulation" => crate::interpret::event_name(*e), "event_object_catalog" => db,
                        "event_object_schema" => schema, "event_object_table" => name, "action_order" => order,
                        "action_condition" => text(&t.when).map(|w| format!("({})", shown_text(s, &w, false))),
                        "action_statement" => action,
                        "action_orientation" => if t.each_row { "ROW" } else { "STATEMENT" },
                        "action_timing" => match t.timing {
                            crate::objects::Timing::Before => "BEFORE",
                            crate::objects::Timing::After => "AFTER",
                            crate::objects::Timing::Instead => "INSTEAD OF",
                        },
                        "action_reference_old_table" => text(&t.old_rows),
                        "action_reference_new_table" => text(&t.new_rows));
                }
            }
        }
        "views" => {
            for o in views(s) {
                let Kind::View(v) = &o.kind else { continue };
                let (schema, name) = split_name(&o.name);
                put!(out, "table_catalog" => db, "table_schema" => schema, "table_name" => name,
                    "view_definition" => view_text(s, v), "check_option" => "NONE", "is_updatable" => "NO",
                    "is_insertable_into" => "NO", "is_trigger_updatable" => "NO", "is_trigger_deletable" => "NO",
                    "is_trigger_insertable_into" => "NO");
            }
        }
        "columns" => columns(s, out),
        "table_constraints" => {
            for c in constraints(s).iter().filter(|c| c.domain.is_none()) {
                let kind = match c.kind {
                    "p" => "PRIMARY KEY",
                    "u" => "UNIQUE",
                    "f" => "FOREIGN KEY",
                    _ => "CHECK",
                };
                let f = c.foreign.as_ref();
                let (schema, table) = c.table.split();
                put!(out, "constraint_catalog" => db, "constraint_schema" => schema, "constraint_name" => &c.name,
                    "table_catalog" => db, "table_schema" => schema, "table_name" => table, "constraint_type" => kind,
                    "is_deferrable" => yes(f.is_some_and(|f| f.deferrable)),
                    "initially_deferred" => yes(f.is_some_and(|f| f.deferred)), "enforced" => "YES",
                    "nulls_distinct" => (c.kind == "u").then_some("YES"));
            }
            // NOT NULL is a CHECK for the standard.
            for (_, d) in tables(s) {
                for (i, _) in d.cols.iter().enumerate().filter(|(_, c)| !c.nullable) {
                    let (schema, table) = d.split();
                    put!(out, "constraint_catalog" => db, "constraint_schema" => schema,
                        "constraint_name" => not_null(&d, i), "table_catalog" => db, "table_schema" => schema,
                        "table_name" => table, "constraint_type" => "CHECK", "is_deferrable" => "NO",
                        "initially_deferred" => "NO", "enforced" => "YES");
                }
            }
        }
        "check_constraints" => {
            for c in constraints(s).iter().filter(|c| c.kind == "c") {
                let text = constraint_def(s, c.oid).unwrap_or_default();
                let clause =
                    text.trim_end_matches(" NOT VALID").strip_prefix("CHECK (").and_then(|t| t.strip_suffix(')'));
                let schema = c.domain.as_ref().map_or(c.table.split().0, |o| split_name(&o.name).0);
                put!(out, "constraint_catalog" => db, "constraint_schema" => schema, "constraint_name" => &c.name,
                    "check_clause" => clause);
            }
            for (_, d) in tables(s) {
                for (i, c) in d.cols.iter().enumerate().filter(|(_, c)| !c.nullable) {
                    put!(out, "constraint_catalog" => db, "constraint_schema" => d.split().0,
                        "constraint_name" => not_null(&d, i), "check_clause" => format!("{} IS NOT NULL", c.name));
                }
            }
        }
        "key_column_usage" => {
            for c in constraints(s).iter().filter(|c| c.kind != "c") {
                let (schema, table) = c.table.split();
                for (i, col) in c.cols.iter().enumerate() {
                    put!(out, "constraint_catalog" => db, "constraint_schema" => schema,
                        "constraint_name" => &c.name, "table_catalog" => db, "table_schema" => schema,
                        "table_name" => table, "column_name" => &c.table.cols[*col].name, "ordinal_position" => i + 1,
                        "position_in_unique_constraint" => c.foreign.as_ref().map(|f| position_in_key(s, f, i)));
                }
            }
        }
        "constraint_column_usage" => {
            for c in constraints(s).iter().filter(|c| c.domain.is_none()) {
                // For a foreign key, these are the columns it refers to.
                let (d, cols) = match &c.foreign {
                    Some(f) => match s.db.table_by_id(f.parent) {
                        Some(p) => (p.schema(), f.to.clone()),
                        None => continue,
                    },
                    None => (Arc::clone(&c.table), c.cols.clone()),
                };
                for col in cols {
                    put!(out, "table_catalog" => db, "table_schema" => d.split().0, "table_name" => d.split().1,
                        "column_name" => &d.cols[col].name, "constraint_catalog" => db,
                        "constraint_schema" => c.table.split().0, "constraint_name" => &c.name);
                }
            }
        }
        "constraint_table_usage" => {
            for c in constraints(s).iter().filter(|c| c.domain.is_none()) {
                let parent = c.foreign.as_ref().and_then(|f| s.db.table_by_id(f.parent)).map(|t| t.schema());
                let d = parent.unwrap_or_else(|| Arc::clone(&c.table));
                put!(out, "table_catalog" => db, "table_schema" => d.split().0, "table_name" => d.split().1,
                    "constraint_catalog" => db, "constraint_schema" => c.table.split().0, "constraint_name" => &c.name);
            }
        }
        "referential_constraints" => {
            let all = indexes(s);
            for c in constraints(s) {
                let Some(f) = &c.foreign else { continue };
                let key = all.iter().find(|ix| ix.oid == c.index);
                put!(out, "constraint_catalog" => db, "constraint_schema" => c.table.split().0,
                    "constraint_name" => &c.name, "unique_constraint_catalog" => db,
                    "unique_constraint_schema" => key.map(|k| k.table.1.split().0),
                    "unique_constraint_name" => key.map(|k| short_name(&k.name)),
                    "match_option" => if f.full { "FULL" } else { "NONE" }, "update_rule" => rule(f.on_update),
                    "delete_rule" => rule(f.on_delete));
            }
        }
        "sequences" => {
            for c in counters(s).into_iter().filter(|c| c.owner.is_none_or(|o| !o.2)) {
                let (schema, name) = split_name(&c.name);
                let bits = match c.ty {
                    21 => 16,
                    23 => 32,
                    _ => 64,
                };
                put!(out, "sequence_catalog" => db, "sequence_schema" => schema, "sequence_name" => name,
                    "data_type" => type_name(s, c.ty.into(), -1), "numeric_precision" => bits,
                    "numeric_precision_radix" => 2, "numeric_scale" => 0,
                    "start_value" => c.counting.start.to_string(), "minimum_value" => c.counting.min.to_string(),
                    "maximum_value" => c.counting.max.to_string(), "increment" => c.counting.step.to_string(),
                    "cycle_option" => yes(c.counting.cycle));
            }
        }
        "domains" => {
            for o in s.db.objects() {
                let Kind::Domain(d) = &o.kind else { continue };
                let Some(oid) = super::type_oid(s, &d.base) else { continue };
                let t = type_of(s, oid as u32, None);
                let (schema, name) = split_name(&o.name);
                put!(out, "domain_catalog" => db, "domain_schema" => schema, "domain_name" => name,
                    "data_type" => t.shown,
                    "domain_default" => (!d.default.is_empty()).then(|| shown_text(s, &d.default, false)),
                    "udt_catalog" => db, "udt_schema" => t.schema, "udt_name" => t.name);
            }
        }
        "domain_constraints" => {
            for c in constraints(s) {
                let Some(o) = &c.domain else { continue };
                let (schema, name) = split_name(&o.name);
                put!(out, "constraint_catalog" => db, "constraint_schema" => schema, "constraint_name" => &c.name,
                    "domain_catalog" => db, "domain_schema" => schema, "domain_name" => name, "is_deferrable" => "NO",
                    "initially_deferred" => "NO");
            }
        }
        "element_types" => {
            for (_, d) in tables(s) {
                for (i, c) in d.cols.iter().enumerate() {
                    let elem = array_elem_oid(c.catalog_oid());
                    if elem == 0 {
                        continue;
                    }
                    let t = type_of(s, elem, None);
                    put!(out, "object_catalog" => db, "object_schema" => d.split().0, "object_name" => d.split().1,
                        "object_type" => "TABLE", "collection_type_identifier" => (i + 1).to_string(),
                        "data_type" => t.shown, "udt_catalog" => db, "udt_schema" => t.schema, "udt_name" => t.name);
                }
            }
        }
        "view_table_usage" => {
            for o in views(s) {
                let Kind::View(v) = &o.kind else { continue };
                let (schema, name) = split_name(&o.name);
                for u in &v.uses {
                    let (ts, tn) = split_name(u);
                    put!(out, "view_catalog" => db, "view_schema" => schema, "view_name" => name,
                        "table_catalog" => db, "table_schema" => ts, "table_name" => tn);
                }
            }
        }
        "table_privileges" | "role_table_grants" => {
            let all = ["INSERT", "SELECT", "UPDATE", "DELETE", "TRUNCATE", "REFERENCES", "TRIGGER"];
            let mut names: Vec<String> = tables(s).iter().map(|(_, d)| d.name.clone()).collect();
            names.extend(views(s).iter().map(|o| o.name.clone()));
            for n in &names {
                let (schema, name) = split_name(n);
                for p in all {
                    put!(out, "grantor" => OWNER, "grantee" => &s.user, "table_catalog" => db,
                        "table_schema" => schema, "table_name" => name, "privilege_type" => p,
                        "is_grantable" => "YES", "with_hierarchy" => yes(p == "SELECT"));
                }
            }
        }
        "enabled_roles" | "applicable_roles" => {
            if out.def.name.ends_with("enabled_roles") {
                put!(out, "role_name" => &s.user);
            }
        }
        "character_sets" => {
            put!(out, "character_set_name" => "UTF8", "character_repertoire" => "UCS", "form_of_use" => "UTF8",
                "default_collate_catalog" => db, "default_collate_schema" => "pg_catalog",
                "default_collate_name" => "default");
        }
        _ => {}
    }
}

/// The name that PostgreSQL gives NOT NULL here: `<schema>_<table>_<column>_not_null`, all of them numbers.
fn not_null(d: &TableSchema, i: usize) -> String {
    format!("2200_{}_{}_not_null", super::number::TABLE + d.id, i + 1)
}

/// The place of a referenced column in the key that it belongs to.
fn position_in_key(s: &Session, f: &Foreign, i: usize) -> usize {
    let key = constraints(s).into_iter().find(|c| {
        c.table.id == f.parent && matches!(c.kind, "p" | "u") && c.cols.len() == f.to.len() && c.cols.contains(&f.to[i])
    });
    key.and_then(|k| k.cols.iter().position(|c| *c == f.to[i])).unwrap_or(i) + 1
}

fn columns(s: &mut Session, out: &mut Out) {
    let db = s.db.name.clone();
    for (t, d) in tables(s) {
        if s.db.object(Space::Relation, &d.name).is_some() {
            continue;
        }
        let (schema, table) = d.split();
        for (i, c) in d.cols.iter().enumerate() {
            let domain = match &c.user {
                Some(crate::schema::UserType::Domain(x)) => {
                    crate::objects::id_of(x.oid.into()).and_then(|id| s.db.object_by_id(id))
                }
                _ => None,
            };
            let ty = type_of(s, c.wire_oid(), Some(c));
            let serial = counters_of(s, t.id, i).filter(|_| c.identity.is_some());
            put!(out, "table_catalog" => &db, "table_schema" => schema, "table_name" => table,
                "column_name" => &c.name, "ordinal_position" => i + 1,
                "column_default" => (c.has_default() && c.identity.is_none())
                    .then(|| shown_text(s, &d.default_text(i), false)),
                "is_nullable" => yes(c.nullable), "data_type" => ty.shown, "character_maximum_length" => ty.length,
                "character_octet_length" => ty.octets, "numeric_precision" => ty.precision,
                "numeric_precision_radix" => ty.radix, "numeric_scale" => ty.scale, "datetime_precision" => ty.time,
                "domain_catalog" => domain.as_ref().map(|_| db.as_str()),
                "domain_schema" => domain.as_ref().map(|o| split_name(&o.name).0),
                "domain_name" => domain.as_ref().map(|o| split_name(&o.name).1), "udt_catalog" => &db,
                "udt_schema" => ty.schema, "udt_name" => ty.name, "dtd_identifier" => (i + 1).to_string(),
                "is_self_referencing" => "NO", "is_identity" => yes(c.identity.is_some()),
                "identity_generation" => c.identity.map(|x| match x {
                    Identity::Always => "ALWAYS",
                    Identity::ByDefault => "BY DEFAULT",
                }),
                "identity_start" => serial.as_ref().map(|q| q.start.to_string()),
                "identity_increment" => serial.as_ref().map(|q| q.step.to_string()),
                "identity_maximum" => serial.as_ref().map(|q| q.max.to_string()),
                "identity_minimum" => serial.as_ref().map(|q| q.min.to_string()),
                "identity_cycle" => yes(serial.as_ref().is_some_and(|q| q.cycle)),
                "is_generated" => if c.generated.is_some() { "ALWAYS" } else { "NEVER" },
                "generation_expression" => c.generated.as_ref().map(|g| format!("({})", shown_text(s, &g.sql, false))),
                "is_updatable" => "YES");
        }
    }
    for o in views(s) {
        let (schema, name) = split_name(&o.name);
        for (i, c) in view_columns(s, &o).iter().enumerate() {
            let ty = type_of(s, c.oid, None);
            put!(out, "table_catalog" => &db, "table_schema" => schema, "table_name" => name,
                "column_name" => &c.name, "ordinal_position" => i + 1, "is_nullable" => "YES",
                "data_type" => ty.shown, "character_octet_length" => ty.octets, "numeric_precision" => ty.precision,
                "numeric_precision_radix" => ty.radix, "numeric_scale" => ty.scale, "datetime_precision" => ty.time,
                "udt_catalog" => &db, "udt_schema" => ty.schema, "udt_name" => ty.name,
                "dtd_identifier" => (i + 1).to_string(), "is_self_referencing" => "NO", "is_identity" => "NO",
                "identity_cycle" => "NO", "is_generated" => "NEVER", "is_updatable" => "NO");
        }
    }
    for d in &super::FIXED.defs {
        let (schema, name) = d.name.split_once('.').unwrap_or(("pg_catalog", d.name));
        for (i, c) in d.cols.iter().enumerate() {
            let ty = type_of(s, c.oid, None);
            put!(out, "table_catalog" => &db, "table_schema" => schema, "table_name" => name, "column_name" => c.name,
                "ordinal_position" => i + 1, "is_nullable" => yes(!c.not_null), "data_type" => ty.shown,
                "udt_catalog" => &db, "udt_schema" => ty.schema, "udt_name" => ty.name,
                "dtd_identifier" => (i + 1).to_string(), "is_self_referencing" => "NO", "is_identity" => "NO",
                "identity_cycle" => "NO", "is_generated" => "NEVER", "is_updatable" => "NO");
        }
    }
}

/// How the sequence of a column counts.
fn counters_of(s: &Session, table: u32, col: usize) -> Option<crate::objects::Counting> {
    let d = s.db.table_by_id(table)?.schema();
    // Somebody can have changed the table since it was looked at first.
    let c = d.cols.get(col)?;
    if c.is_serial {
        let max = crate::parser::largest(c).unwrap_or(i64::MAX);
        return Some(crate::objects::Counting { max, ..Default::default() });
    }
    let all = s.db.objects();
    all.iter().find_map(|o| match &o.kind {
        Kind::Sequence(q) if q.owner.as_ref().is_some_and(|w| w.0 == table && w.1 == c.name) => Some(q.counting),
        _ => None,
    })
}
