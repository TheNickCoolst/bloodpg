//! The rows of `pg_catalog`.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use super::number::*;
use super::text::{
    constraint_def, constraint_place, domain_check, index_text, mentioned, pkey_text, schema_oid, shown_text, view_text,
};
use super::{FIXED, Out, def, lsn_text, put, schemas};
use crate::datetime::Interval;
use crate::locks::LockKey;
use crate::names::OutCol;
use crate::objects::{Kind, Object, Space, oid_of, own_array};
use crate::scalar::format_type;
use crate::schema::{Action, ColDef, Identity, IndexKind, IndexSchema, TableSchema, UserType, short_name};
use crate::select::{Cx, describe};
use crate::session::{SETTINGS, Session};
use crate::sync::lock;
use crate::table::Table;
use crate::tally::Line;
use crate::value::{Value, array_text};

const HEAP: u32 = 2;
const BTREE: u32 = 403;
const HASH: u32 = 405;
const OWNER_NAME: &str = "postgres";
/// The role that owns the schema `public` in PostgreSQL.
const DATABASE_OWNER: u32 = 6171;
/// In place of what somebody else does.
const HIDDEN: &str = "<insufficient privilege>";

type Def = (Arc<Table>, Arc<TableSchema>);

/// All tables with their definitions.
pub(super) fn tables(s: &Session) -> Vec<Def> {
    s.db.tables().into_iter().map(|t| (Arc::clone(&t), t.schema())).collect()
}

/// An index, also the one that is part of its table.
pub(super) struct Index {
    pub oid: u32,
    pub table: Def,
    pub name: String,
    pub meta: Option<IndexSchema>,
    /// Positions of its columns, where it has any.
    pub cols: Vec<Option<usize>>,
    pub unique: bool,
    pub primary: bool,
    /// The number of the constraint that it stands for.
    pub constraint: Option<u32>,
}

pub(super) fn indexes(s: &Session) -> Vec<Index> {
    let mut out = Vec::new();
    for (t, d) in tables(s) {
        if let Some(c) = d.pk_col {
            out.push(Index {
                oid: PKEY_INDEX + t.id,
                name: d.pkey_name(),
                meta: None,
                cols: vec![Some(c)],
                unique: true,
                primary: true,
                constraint: Some(PKEY + t.id),
                table: (Arc::clone(&t), Arc::clone(&d)),
            });
        }
        for ix in t.indexes().iter().map(|ix| ix.schema.clone()) {
            out.push(Index {
                oid: INDEX + ix.id,
                table: (Arc::clone(&t), Arc::clone(&d)),
                name: ix.name.clone(),
                cols: ix.cols.iter().map(|c| (*c < crate::schema::EXPR).then_some(*c)).collect(),
                unique: ix.unique,
                primary: ix.primary,
                constraint: (ix.primary || ix.is_constraint()).then_some(UNIQUE + ix.id),
                meta: Some(ix),
            });
        }
    }
    out
}

/// The columns of a view with their types.
pub(super) fn view_columns(s: &mut Session, o: &Object) -> Vec<OutCol> {
    let Kind::View(v) = &o.kind else { return Vec::new() };
    let text = || v.cols.iter().map(|c| OutCol { name: c.clone(), oid: 25 }).collect();
    let Ok(q) = crate::expand::view_query(s, v) else { return text() };
    let params = crate::names::Params::of(s);
    let memo = std::mem::take(&mut s.memo);
    let found = describe(&mut Cx { s, params: &params }, &q);
    s.memo = memo;
    match found {
        Ok(cols) => cols
            .into_iter()
            .enumerate()
            .map(|(i, c)| OutCol { name: v.cols.get(i).cloned().unwrap_or(c.name), oid: c.oid })
            .collect(),
        Err(_) => text(),
    }
}

/// Views that are not tables at the same time.
pub(super) fn views(s: &Session) -> Vec<Arc<Object>> {
    let plain = |o: &Arc<Object>| matches!(&o.kind, Kind::View(v) if !v.materialized);
    s.db.objects().into_iter().filter(plain).collect()
}

/// A sequence with everything that is known about it.
pub(super) struct Counter {
    pub oid: u32,
    /// Its name inside.
    pub name: String,
    pub counting: crate::objects::Counting,
    pub last: Option<i64>,
    pub ty: u32,
    /// Table, column, and if the column is an identity.
    pub owner: Option<(u32, usize, bool)>,
}

pub(super) fn counters(s: &Session) -> Vec<Counter> {
    let mut out = Vec::new();
    for (t, d) in tables(s) {
        let Some(i) = d.cols.iter().position(|c| c.is_serial) else { continue };
        let c = &d.cols[i];
        let max = crate::parser::largest(c).unwrap_or(i64::MAX);
        let next = t.serial();
        out.push(Counter {
            oid: SERIAL + t.id,
            name: d.serial_name(i),
            counting: crate::objects::Counting { max, ..Default::default() },
            last: (next > 1).then(|| next - 1),
            ty: c.ty.oid(),
            owner: Some((t.id, i, c.identity.is_some())),
        });
    }
    for o in s.db.objects() {
        let Kind::Sequence(q) = &o.kind else { continue };
        let (last, called) = q.at();
        let owner = q.owner.as_ref().and_then(|(id, col)| {
            let d = s.db.table_by_id(*id)?.schema();
            let i = d.cols.iter().position(|c| c.name == *col)?;
            Some((*id, i, d.cols[i].identity.is_some()))
        });
        let ty = match q.counting.max.max(q.counting.min.saturating_neg()) {
            32_767 => 21,
            2_147_483_647 => 23,
            _ => 20,
        };
        out.push(Counter {
            oid: o.oid(),
            name: o.name.clone(),
            counting: q.counting,
            last: called.then_some(last),
            ty,
            owner,
        });
    }
    out
}

/// A constraint.
pub(super) struct Constraint {
    pub oid: i64,
    pub name: String,
    /// `p`, `u`, `c` or `f`
    pub kind: &'static str,
    pub table: Arc<TableSchema>,
    pub cols: Vec<usize>,
    pub index: u32,
    pub foreign: Option<crate::schema::Foreign>,
    pub valid: bool,
    /// The type, for the condition of a domain.
    pub domain: Option<Arc<Object>>,
}

pub(super) fn constraints(s: &Session) -> Vec<Constraint> {
    let mut out = Vec::new();
    let all = indexes(s);
    for ix in &all {
        let (Some(oid), d) = (ix.constraint, &ix.table.1) else { continue };
        out.push(Constraint {
            oid: oid.into(),
            name: short_name(&ix.name).to_owned(),
            kind: if ix.primary { "p" } else { "u" },
            table: Arc::clone(d),
            cols: ix.cols.iter().flatten().copied().collect(),
            index: ix.oid,
            foreign: None,
            valid: true,
            domain: None,
        });
    }
    // The index that a foreign key relies on.
    let index_of = |f: &crate::schema::Foreign| {
        let same = |ix: &&Index| {
            ix.table.0.id == f.parent
                && ix.constraint.is_some()
                && ix.cols.len() == f.to.len()
                && ix.cols.iter().all(|c| c.is_some_and(|c| f.to.contains(&c)))
        };
        all.iter().find(same).map_or(0, |ix| ix.oid)
    };
    for (_, d) in tables(s) {
        for c in &d.checks {
            out.push(Constraint {
                oid: oid_of(c.id).into(),
                name: c.name.clone(),
                kind: "c",
                table: Arc::clone(&d),
                cols: c.cols.clone(),
                index: 0,
                foreign: None,
                valid: c.valid,
                domain: None,
            });
        }
        for f in &d.foreign {
            out.push(Constraint {
                oid: oid_of(f.id).into(),
                name: f.name.clone(),
                kind: "f",
                table: Arc::clone(&d),
                cols: f.cols.clone(),
                index: index_of(f),
                foreign: Some(f.clone()),
                valid: f.valid,
                domain: None,
            });
        }
    }
    for o in s.db.objects() {
        let Kind::Domain(d) = &o.kind else { continue };
        for (i, (name, _)) in d.checks.iter().enumerate() {
            out.push(Constraint {
                oid: domain_check(o.id, i),
                name: name.clone(),
                kind: "c",
                table: Arc::default(),
                cols: Vec::new(),
                index: 0,
                foreign: None,
                valid: true,
                domain: Some(Arc::clone(&o)),
            });
        }
    }
    out
}

/// Numbers of columns as PostgreSQL counts them: `{1,2}`.
fn numbers(cols: &[usize]) -> String {
    let all: Vec<String> = cols.iter().map(|c| (c + 1).to_string()).collect();
    format!("{{{}}}", all.join(","))
}

/// Length, if it is passed by value, alignment and storage of a type.
fn shape(oid: u32) -> (i64, bool, &'static str, &'static str) {
    let t = crate::schema::sql_type(oid);
    let len = t.map_or(if (1_000_000_000..1_500_000_000).contains(&oid) { 4 } else { -1 }, |t| i64::from(t.len));
    let by_value = t.map_or(len == 4, |t| t.by_value);
    let align = match len {
        8.. if !matches!(oid, 19 | 2950) => "d",
        4 => "i",
        2 => "s",
        -1 if oid == 1700 || t.is_some() || len < 0 => "i",
        _ => "c",
    };
    let storage = match oid {
        1700 => "m",
        _ if len < 0 => "x",
        _ => "p",
    };
    (len, by_value, align, storage)
}

fn collation(oid: u32) -> u32 {
    let base = crate::schema::array_elem_oid(oid);
    crate::schema::sql_type(if base == 0 { oid } else { base }).map_or(0, |t| t.collation)
}

pub(super) fn fill(s: &mut Session, out: &mut Out) {
    match out.def.name {
        "pg_class" => classes(s, out),
        "pg_attribute" => attributes(s, out),
        "pg_attrdef" => {
            for (t, d) in tables(s) {
                for (i, c) in d.cols.iter().enumerate().filter(|(_, c)| c.has_default() || c.generated.is_some()) {
                    if c.identity.is_some() {
                        continue;
                    }
                    let text = c.generated.as_ref().map_or_else(|| d.default_text(i), |g| g.sql.clone());
                    let text = shown_text(s, &text, false);
                    put!(out, "oid" => attrdef(t.id, i), "adrelid" => TABLE + t.id, "adnum" => i + 1, "adbin" => text);
                }
            }
        }
        "pg_index" => index_rows(s, out),
        "pg_constraint" => constraint_rows(s, out),
        "pg_namespace" => {
            for (name, oid) in schemas(&s.db) {
                let owner = if name == "public" { DATABASE_OWNER } else { OWNER };
                put!(out, "oid" => oid, "nspname" => name, "nspowner" => owner);
            }
        }
        "pg_type" => types(s, out),
        "pg_enum" => {
            for o in s.db.objects() {
                let Kind::Enum(e) = &o.kind else { continue };
                for (i, l) in e.labels.iter().enumerate() {
                    let oid = u64::from(o.oid()) * 1000 % 2_000_000_000 + i as u64;
                    put!(out, "oid" => oid, "enumtypid" => o.oid(), "enumsortorder" => i as f64 + 1.0, "enumlabel" => l);
                }
            }
        }
        "pg_sequence" => {
            for c in counters(s) {
                put!(out, "seqrelid" => c.oid, "seqtypid" => c.ty, "seqstart" => c.counting.start,
                    "seqincrement" => c.counting.step, "seqmax" => c.counting.max, "seqmin" => c.counting.min,
                    "seqcache" => 1, "seqcycle" => c.counting.cycle);
            }
        }
        "pg_sequences" => {
            for c in counters(s) {
                let (schema, name) = crate::schema::split_name(&c.name);
                put!(out, "schemaname" => schema, "sequencename" => name, "sequenceowner" => OWNER_NAME,
                    "data_type" => c.ty, "start_value" => c.counting.start, "min_value" => c.counting.min,
                    "max_value" => c.counting.max, "increment_by" => c.counting.step, "cycle" => c.counting.cycle,
                    "cache_size" => 1, "last_value" => c.last);
            }
        }
        "pg_tables" => {
            for (t, d) in tables(s).into_iter().filter(|(_, d)| !is_view_table(s, d)) {
                let triggers = !d.foreign.is_empty() || !s.db.referencing(t.id).is_empty();
                put!(out, "schemaname" => d.split().0, "tablename" => d.split().1, "tableowner" => OWNER_NAME,
                    "hasindexes" => d.pk_col.is_some() || t.has_indexes(), "hasrules" => false,
                    "hastriggers" => triggers, "rowsecurity" => false);
            }
            for d in FIXED.defs.iter().filter(|d| !d.view) {
                let (schema, name) = system_name(d.name);
                put!(out, "schemaname" => schema, "tablename" => name, "tableowner" => OWNER_NAME,
                    "hasindexes" => true, "hasrules" => false, "hastriggers" => false, "rowsecurity" => false);
            }
        }
        "pg_views" => {
            for o in views(s) {
                let (Kind::View(v), (schema, name)) = (&o.kind, crate::schema::split_name(&o.name)) else { continue };
                put!(out, "schemaname" => schema, "viewname" => name, "viewowner" => OWNER_NAME,
                    "definition" => view_text(s, v));
            }
        }
        "pg_matviews" => {
            for o in s.db.objects() {
                let Kind::View(v) = &o.kind else { continue };
                let (schema, name) = crate::schema::split_name(&o.name);
                if v.materialized {
                    let indexed = s.db.table(&o.name).is_some_and(|t| t.has_indexes());
                    put!(out, "schemaname" => schema, "matviewname" => name, "matviewowner" => OWNER_NAME,
                        "hasindexes" => indexed, "ispopulated" => v.filled, "definition" => view_text(s, v));
                }
            }
        }
        "pg_indexes" => {
            for ix in indexes(s) {
                let d = &ix.table.1;
                let text = match (&ix.meta, d.pk_col) {
                    (Some(m), _) => index_text(Some(s), d, m),
                    (None, Some(c)) => pkey_text(d, c),
                    (None, None) => continue,
                };
                put!(out, "schemaname" => d.split().0, "tablename" => d.split().1,
                    "indexname" => short_name(&ix.name), "indexdef" => text);
            }
        }
        "pg_depend" => depends(s, out),
        "pg_rewrite" => {
            for o in s.db.objects().into_iter().filter(|o| matches!(o.kind, Kind::View(_))) {
                put!(out, "oid" => RULE + o.id, "rulename" => "_RETURN", "ev_class" => shown_oid(s, &o), "ev_type" => "1",
                    "ev_enabled" => "O", "is_instead" => true);
            }
        }
        "pg_trigger" => {
            foreign_triggers(s, out);
            triggers(s, out);
        }
        "pg_proc" => functions(s, out),
        "pg_description" => descriptions(s, out),
        "pg_shdescription" => {
            if let Some(c) = s.db.object(crate::objects::Space::Comment, "d::")
                && let Kind::Comment(text) = &c.kind
            {
                put!(out, "objoid" => DATABASE, "classoid" => 1262, "description" => text);
            }
        }
        "pg_stats" | "pg_statistic" => {}
        _ => server(s, out),
    }
}

/// The rows of a materialized view are in a table of the same name.
fn is_view_table(s: &Session, d: &TableSchema) -> bool {
    s.db.object(crate::objects::Space::Relation, &d.name).is_some()
}

fn system_name(name: &'static str) -> (&'static str, &'static str) {
    name.split_once('.').unwrap_or(("pg_catalog", name))
}

pub(super) fn attrdef(table: u32, col: usize) -> i64 {
    i64::from(DEFAULT) + i64::from(table) * 1600 + col as i64
}

fn classes(s: &mut Session, out: &mut Out) {
    let all = schemas(&s.db);
    let space = |inside: &str| {
        let schema = crate::schema::split_name(inside).0;
        all.iter().find(|x| x.0 == schema).map_or(PUBLIC, |x| x.1)
    };
    let referenced: Vec<u32> = tables(s).iter().flat_map(|(_, d)| d.foreign.iter().map(|f| f.parent)).collect();
    for (t, d) in tables(s) {
        let rows = t.estimate();
        let view = is_view_table(s, &d);
        put!(out, "oid" => TABLE + t.id, "relname" => d.split().1, "relnamespace" => space(&d.name),
            "reltype" => ROW + t.id, "relowner" => OWNER, "relam" => HEAP, "relfilenode" => TABLE + t.id,
            "relpages" => rows / 100 + usize::from(rows > 0),
            "reltuples" => if rows == 0 { -1.0 } else { rows as f64 },
            "relhasindex" => d.pk_col.is_some() || t.has_indexes(),
            "relpersistence" => if d.is_temp { "t" } else { "p" }, "relkind" => if view { "m" } else { "r" },
            "relnatts" => d.cols.len(), "relchecks" => d.checks.len(),
            "relhastriggers" =>
                !d.foreign.is_empty() || referenced.contains(&t.id) || s.db.triggers_of(t.id).is_some(),
            "relispopulated" => !d.unfilled,
            "relreplident" => "d");
    }
    for ix in indexes(s) {
        let hash = ix.meta.as_ref().is_some_and(|m| m.kind == IndexKind::Hash);
        let rows = ix.table.0.estimate();
        put!(out, "oid" => ix.oid, "relname" => short_name(&ix.name), "relnamespace" => space(&ix.table.1.name),
            "relowner" => OWNER, "relam" => if hash { HASH } else { BTREE }, "relfilenode" => ix.oid,
            "relpages" => rows / 250 + 1, "reltuples" => rows as f64,
            "relpersistence" => if ix.table.1.is_temp { "t" } else { "p" }, "relkind" => "i",
            "relnatts" => ix.cols.len(), "relispopulated" => true, "relreplident" => "n");
    }
    for o in views(s) {
        let Kind::View(v) = &o.kind else { continue };
        put!(out, "oid" => o.oid(), "relname" => short_name(&o.name), "relnamespace" => space(&o.name),
            "relowner" => OWNER, "relpersistence" => "p", "relkind" => "v", "relnatts" => v.cols.len(),
            "relhasrules" => true, "relispopulated" => true, "relreplident" => "n", "reltuples" => -1.0);
    }
    for c in counters(s) {
        put!(out, "oid" => c.oid, "relname" => short_name(&c.name), "relnamespace" => space(&c.name),
            "relowner" => OWNER, "relpages" => 1, "reltuples" => 1.0, "relpersistence" => "p", "relkind" => "S",
            "relfilenode" => c.oid, "relnatts" => 3, "relispopulated" => true, "relreplident" => "n");
    }
    for d in &FIXED.defs {
        let (schema, name) = system_name(d.name);
        let schema = if schema == "pg_catalog" { PG_CATALOG } else { INFORMATION_SCHEMA };
        put!(out, "oid" => d.oid, "relname" => name, "relnamespace" => schema, "relowner" => OWNER,
            "relam" => if d.view { 0 } else { HEAP }, "relpersistence" => "p",
            "relkind" => if d.view { "v" } else { "r" }, "relnatts" => d.cols.len(), "relhasrules" => d.view,
            "relhasindex" => !d.view, "relispopulated" => true, "relreplident" => "n");
    }
}

fn attributes(s: &mut Session, out: &mut Out) {
    let add = |out: &mut Out, rel: u32, name: &str, oid: u32, i: usize, not_null: bool| {
        let (len, by_value, align, storage) = shape(oid);
        let dims = u32::from(crate::schema::array_elem_oid(oid) != 0);
        put!(out, "attrelid" => rel, "attname" => name, "atttypid" => oid, "attlen" => len, "attnum" => i + 1,
            "attcacheoff" => -1, "atttypmod" => -1, "attndims" => dims, "attbyval" => by_value, "attalign" => align,
            "attstorage" => storage, "attnotnull" => not_null, "attislocal" => true, "attcollation" => collation(oid));
    };
    for (t, d) in tables(s) {
        for (i, c) in d.cols.iter().enumerate() {
            let oid = c.catalog_oid();
            let (len, by_value, align, storage) = shape(oid);
            let identity = match c.identity {
                None => "",
                Some(Identity::Always) => "a",
                Some(Identity::ByDefault) => "d",
            };
            put!(out, "attrelid" => TABLE + t.id, "attname" => &c.name, "atttypid" => oid, "attlen" => len,
                "attnum" => i + 1, "attcacheoff" => -1, "atttypmod" => c.typmod(),
                "attndims" => usize::from(c.decl().ends_with(']')), "attbyval" => by_value, "attalign" => align,
                "attstorage" => storage, "attnotnull" => !c.nullable,
                "atthasdef" => c.identity.is_none() && (c.has_default() || c.generated.is_some()),
                "attidentity" => identity, "attgenerated" => if c.generated.is_some() { "s" } else { "" },
                "attislocal" => true, "attcollation" => collation(oid));
        }
    }
    for ix in indexes(s) {
        let d = &ix.table.1;
        for (i, c) in ix.cols.iter().enumerate() {
            match c {
                Some(c) => add(out, ix.oid, &d.cols[*c].name, d.cols[*c].catalog_oid(), i, false),
                None => add(out, ix.oid, if i == 0 { "expr" } else { "expr1" }, 25, i, false),
            }
        }
    }
    for o in views(s) {
        for (i, c) in view_columns(s, &o).iter().enumerate() {
            add(out, o.oid(), &c.name, c.oid, i, false);
        }
    }
    for c in counters(s) {
        for (i, (name, oid)) in [("last_value", 20), ("log_cnt", 20), ("is_called", 16)].iter().enumerate() {
            add(out, c.oid, name, *oid, i, true);
        }
    }
    for d in &FIXED.defs {
        for (i, c) in d.cols.iter().enumerate() {
            add(out, d.oid, c.name, c.oid, i, c.not_null);
        }
    }
}

/// The operator class that an index has for a type if nobody says anything.
fn operators(oid: u32, hash: bool) -> i64 {
    // Arrays have one for all, and so do enums.
    let oid = match oid {
        1043 => 25,
        o if crate::schema::array_elem_oid(o) != 0 => 2277,
        o if (1_000_000_000..1_500_000_000).contains(&o) => 3500,
        o => o,
    };
    let Some(d) = def("pg_opclass") else { return 0 };
    let (method, input, default) = (d.at("opcmethod"), d.at("opcintype"), d.at("opcdefault"));
    let wanted = i64::from(if hash { HASH } else { BTREE });
    let fits = |r: &&crate::value::Row| {
        r[method].as_i64() == Some(wanted)
            && r[input].as_i64() == Some(oid.into())
            && r[default].as_bool() == Some(true)
    };
    FIXED.rows.get("pg_opclass").and_then(|all| all.iter().find(fits)).and_then(|r| r[0].as_i64()).unwrap_or(0)
}

fn index_rows(s: &Session, out: &mut Out) {
    let list = |all: Vec<String>| all.join(" ");
    for ix in indexes(s) {
        let d = &ix.table.1;
        let hash = ix.meta.as_ref().is_some_and(|m| m.kind == IndexKind::Hash);
        let oid = |c: &Option<usize>| c.map_or(25, |c| d.cols[c].catalog_oid());
        let n = ix.cols.len();
        let text = |e: &String| shown_text(s, e, false);
        let order = ix.meta.as_ref().map(|m| &m.order);
        let exprs = ix.meta.as_ref().filter(|m| !m.exprs.is_empty());
        let exprs = exprs.map(|m| m.exprs.iter().map(text).collect::<Vec<_>>().join(", "));
        let pred = ix.meta.as_ref().filter(|m| !m.pred.is_empty()).map(|m| format!("({})", text(&m.pred)));
        put!(out, "indexrelid" => ix.oid, "indrelid" => TABLE + ix.table.0.id, "indnatts" => n, "indnkeyatts" => n,
            "indisunique" => ix.unique, "indisprimary" => ix.primary, "indimmediate" => true, "indisvalid" => true,
            "indisready" => true, "indislive" => true,
            "indkey" => list(ix.cols.iter().map(|c| c.map_or(0, |c| c + 1).to_string()).collect()),
            "indcollation" => list(ix.cols.iter().map(|c| collation(oid(c)).to_string()).collect()),
            "indclass" => list(ix.cols.iter().map(|c| operators(oid(c), hash).to_string()).collect()),
            "indoption" => list((0..n).map(|i| order.and_then(|o| o.get(i)).unwrap_or(&0).to_string()).collect()),
            "indexprs" => exprs, "indpred" => pred);
    }
}

fn constraint_rows(s: &Session, out: &mut Out) {
    let all = schemas(&s.db);
    let space = |schema: &str| all.iter().find(|x| x.0 == schema).map_or(PUBLIC, |x| x.1);
    for c in constraints(s) {
        let f = c.foreign.as_ref();
        let letter = |a: fn(&crate::schema::Foreign) -> Action| {
            f.map_or(" ".to_owned(), |f| char::from(a(f).letter()).to_string())
        };
        let schema = c.domain.as_ref().map_or(c.table.split().0, |o| crate::schema::split_name(&o.name).0);
        put!(out, "oid" => c.oid, "conname" => &c.name, "connamespace" => space(schema), "contype" => c.kind,
            "condeferrable" => f.is_some_and(|f| f.deferrable), "condeferred" => f.is_some_and(|f| f.deferred),
            "convalidated" => c.valid, "conrelid" => if c.domain.is_some() { 0 } else { TABLE + c.table.id },
            "contypid" => c.domain.as_ref().map_or(0, |o| o.oid()), "conindid" => c.index,
            "confrelid" => f.map_or(0, |f| TABLE + f.parent), "confupdtype" => letter(|f| f.on_update),
            "confdeltype" => letter(|f| f.on_delete),
            "confmatchtype" => f.map_or(" ", |f| if f.full { "f" } else { "s" }), "conislocal" => true,
            "connoinherit" => c.kind != "c", "conkey" => (!c.cols.is_empty()).then(|| numbers(&c.cols)),
            "confkey" => f.map(|f| numbers(&f.to)),
            "conbin" => if c.kind == "c" { check_text(s, c.oid) } else { None });
    }
}

/// The condition of a CHECK without the word.
fn check_text(s: &Session, oid: i64) -> Option<String> {
    let text = constraint_def(s, oid)?;
    let inner = text.strip_prefix("CHECK (")?;
    inner.strip_suffix(" NOT VALID").unwrap_or(inner).strip_suffix(')').map(str::to_owned)
}

fn types(s: &Session, out: &mut Out) {
    let space = |inside: &str| schema_oid(&s.db, crate::schema::split_name(inside).0);
    for o in s.db.objects() {
        let (oid, name) = (o.oid(), short_name(&o.name));
        let array = own_array(oid).unwrap_or(0);
        match &o.kind {
            Kind::Enum(_) => {
                put!(out, "oid" => oid, "typname" => name, "typnamespace" => space(&o.name), "typowner" => OWNER,
                    "typlen" => 4, "typbyval" => true, "typtype" => "e", "typcategory" => "E", "typisdefined" => true,
                    "typdelim" => ",", "typarray" => array, "typinput" => 3504, "typoutput" => 3505,
                    "typreceive" => 3506, "typsend" => 3507, "typalign" => "i", "typstorage" => "p",
                    "typtypmod" => -1);
            }
            Kind::Domain(d) => {
                let Ok((ty, decl, _)) = crate::parser::parse_type(&d.base) else { continue };
                let mut c = ColDef::new("", ty);
                c.set_decl(&decl);
                let _ = s.db.resolve_type(&mut c, false);
                let base = c.catalog_oid();
                let (len, by_value, align, storage) = shape(base);
                let category = crate::schema::sql_type(base).map_or("U", |t| t.category);
                put!(out, "oid" => oid, "typname" => name, "typnamespace" => space(&o.name), "typowner" => OWNER,
                    "typlen" => len, "typbyval" => by_value, "typtype" => "d", "typcategory" => category,
                    "typisdefined" => true, "typdelim" => ",", "typarray" => array, "typinput" => 2597,
                    "typoutput" => 47, "typreceive" => 2598, "typsend" => 2415, "typalign" => align,
                    "typstorage" => storage, "typnotnull" => d.not_null, "typbasetype" => base,
                    "typtypmod" => c.typmod(), "typcollation" => collation(base),
                    "typdefaultbin" => (!d.default.is_empty()).then(|| shown_text(s, &d.default, false)),
                    "typdefault" => (!d.default.is_empty()).then(|| shown_text(s, &d.default, false)));
            }
            _ => continue,
        }
        put!(out, "oid" => array, "typname" => format!("_{name}"), "typnamespace" => space(&o.name),
            "typowner" => OWNER, "typlen" => -1, "typtype" => "b", "typcategory" => "A", "typisdefined" => true,
            "typdelim" => ",", "typsubscript" => 6179, "typelem" => oid, "typinput" => 750, "typoutput" => 751,
            "typreceive" => 2400, "typsend" => 2401, "typalign" => "i", "typstorage" => "x", "typtypmod" => -1);
    }
    for (t, d) in tables(s) {
        let (schema, name) = (space(&d.name), d.split().1);
        put!(out, "oid" => ROW + t.id, "typname" => name, "typnamespace" => schema, "typowner" => OWNER,
            "typlen" => -1, "typtype" => "c", "typcategory" => "C", "typisdefined" => true, "typdelim" => ",",
            "typrelid" => TABLE + t.id, "typarray" => ROWS + t.id, "typinput" => 2290, "typoutput" => 2291,
            "typreceive" => 2402, "typsend" => 2403, "typalign" => "d", "typstorage" => "x", "typtypmod" => -1);
        put!(out, "oid" => ROWS + t.id, "typname" => format!("_{name}"), "typnamespace" => schema,
            "typowner" => OWNER, "typlen" => -1, "typtype" => "b", "typcategory" => "A", "typisdefined" => true,
            "typdelim" => ",", "typelem" => ROW + t.id, "typinput" => 750, "typoutput" => 751, "typreceive" => 2400,
            "typsend" => 2401, "typalign" => "d", "typstorage" => "x", "typtypmod" => -1);
    }
}

/// The number of a view. That of a materialized one is the number of its table.
fn shown_oid(s: &Session, o: &Object) -> u32 {
    let table = || s.db.table(&o.name).map(|t| TABLE + t.id);
    if matches!(&o.kind, Kind::View(v) if v.materialized) { table().unwrap_or(o.oid()) } else { o.oid() }
}

fn depends(s: &Session, out: &mut Out) {
    let add = |out: &mut Out, class: u32, obj: i64, to_class: u32, to: i64, sub: usize, kind: &str| {
        put!(out, "classid" => class, "objid" => obj, "objsubid" => 0, "refclassid" => to_class, "refobjid" => to,
            "refobjsubid" => sub, "deptype" => kind);
    };
    for c in counters(s) {
        if let Some((table, col, identity)) = c.owner {
            let kind = if identity { "i" } else { "a" };
            add(out, PG_CLASS, c.oid.into(), PG_CLASS, (TABLE + table).into(), col + 1, kind);
            if !identity {
                add(out, PG_ATTRDEF, attrdef(table, col), PG_CLASS, c.oid.into(), 0, "n");
            }
        }
    }
    for (t, d) in tables(s) {
        for (i, c) in d.cols.iter().enumerate() {
            if (c.has_default() || c.generated.is_some()) && c.identity.is_none() {
                add(out, PG_ATTRDEF, attrdef(t.id, i), PG_CLASS, (TABLE + t.id).into(), i + 1, "a");
                let text = c.generated.as_ref().map_or(&c.default_expr, |g| &g.sql);
                for (class, oid) in mentioned(s, text, false) {
                    add(out, PG_ATTRDEF, attrdef(t.id, i), class, oid, 0, "n");
                }
            }
            if let Some(UserType::Enum(_) | UserType::Enums(_) | UserType::Domain(_)) = &c.user {
                let oid = i64::from(c.catalog_oid());
                let base = crate::objects::own_elem(oid as u32).map_or(oid, i64::from);
                add(out, PG_CLASS, (TABLE + t.id).into(), PG_TYPE, base, 0, "n");
            }
        }
    }
    for (t, d) in tables(s) {
        for c in &d.checks {
            for (class, oid) in mentioned(s, &c.sql, false) {
                add(out, PG_CONSTRAINT, crate::objects::oid_of(c.id).into(), class, oid, 0, "n");
            }
        }
        for ix in t.indexes().iter() {
            for (class, oid) in ix.schema.exprs.iter().chain([&ix.schema.pred]).flat_map(|e| mentioned(s, e, false)) {
                add(out, PG_CLASS, (INDEX + ix.schema.id).into(), class, oid, 0, "n");
            }
        }
    }
    // Types of columns, arguments and results: those that somebody has made, and the rows of tables.
    let type_of = |ty: &str| {
        let inside = crate::ddl::type_name(ty.trim_end_matches("[]"));
        let own = s.db.object(Space::Type, &inside).map(|o| i64::from(o.oid()));
        own.or_else(|| s.db.table(&inside).map(|t| i64::from(ROW + t.id)))
    };
    for o in s.db.objects() {
        let oid = i64::from(o.oid());
        match &o.kind {
            Kind::Function(f) => {
                let mut types: Vec<i64> =
                    f.args.iter().map(|a| &a.ty).chain([&f.returns]).filter_map(|t| type_of(t)).collect();
                types.sort_unstable();
                types.dedup();
                types.into_iter().for_each(|t| add(out, PG_PROC, oid, PG_TYPE, t, 0, "n"));
                for (class, to) in f.args.iter().flat_map(|a| mentioned(s, &a.default, false)) {
                    add(out, PG_PROC, oid, class, to, 0, "n");
                }
            }
            Kind::Domain(d) => {
                let base = type_of(&d.base).map(|t| (PG_TYPE, t));
                for (class, to) in base.into_iter().chain(mentioned(s, &d.default, false)) {
                    add(out, PG_TYPE, oid, class, to, 0, "n");
                }
                for (i, c) in d.checks.iter().enumerate() {
                    add(out, PG_CONSTRAINT, domain_check(o.id, i), PG_TYPE, oid, 0, "a");
                    for (class, to) in mentioned(s, &c.1, false) {
                        add(out, PG_CONSTRAINT, domain_check(o.id, i), class, to, 0, "n");
                    }
                }
            }
            Kind::Trigger(t) => {
                add(out, PG_TRIGGER, oid, PG_CLASS, (TABLE + t.table).into(), 0, "a");
                add(out, PG_TRIGGER, oid, PG_PROC, crate::objects::oid_of(t.function).into(), 0, "n");
            }
            _ => {}
        }
    }
    for c in constraints(s).into_iter().filter(|c| c.domain.is_none()) {
        for col in &c.cols {
            add(out, PG_CONSTRAINT, c.oid, PG_CLASS, (TABLE + c.table.id).into(), col + 1, "a");
        }
        if matches!(c.kind, "p" | "u") {
            add(out, PG_CLASS, c.index.into(), PG_CONSTRAINT, c.oid, 0, "i");
        }
        if let Some(f) = &c.foreign {
            for col in &f.to {
                add(out, PG_CONSTRAINT, c.oid, PG_CLASS, (TABLE + f.parent).into(), col + 1, "n");
            }
            add(out, PG_CONSTRAINT, c.oid, PG_CLASS, c.index.into(), 0, "n");
        }
    }
    for o in s.db.objects() {
        let Kind::View(v) = &o.kind else { continue };
        add(out, PG_REWRITE, (RULE + o.id).into(), PG_CLASS, shown_oid(s, &o).into(), 0, "i");
        for (class, oid) in mentioned(s, &v.sql, true).into_iter().filter(|m| m.0 != PG_CLASS) {
            add(out, PG_REWRITE, (RULE + o.id).into(), class, oid, 0, "n");
        }
        for u in &v.uses {
            let table = s.db.table(u).map(|t| i64::from(TABLE + t.id));
            let other = || s.db.object(crate::objects::Space::Relation, u).map(|o| i64::from(o.oid()));
            if let Some(oid) = table.or_else(other) {
                add(out, PG_REWRITE, (RULE + o.id).into(), PG_CLASS, oid, 1, "n");
            }
        }
    }
}

/// PostgreSQL checks foreign keys with triggers, and some tools look for them there.
fn foreign_triggers(s: &Session, out: &mut Out) {
    for c in constraints(s) {
        let Some(f) = &c.foreign else { continue };
        for (i, (rel, other, kind)) in
            [(c.table.id, f.parent, "RI_ConstraintTrigger_c"), (f.parent, c.table.id, "RI_ConstraintTrigger_a")]
                .into_iter()
                .enumerate()
        {
            let oid = c.oid + 400_000_000 + i as i64 * 100_000_000;
            put!(out, "oid" => oid, "tgrelid" => TABLE + rel, "tgname" => format!("{kind}_{}", c.oid),
                "tgtype" => if i == 0 { 5 } else { 9 }, "tgenabled" => "O", "tgisinternal" => true,
                "tgconstrrelid" => TABLE + other, "tgconstrindid" => c.index, "tgconstraint" => c.oid,
                "tgdeferrable" => f.deferrable, "tginitdeferred" => f.deferred);
        }
    }
}

/// The number of a type in a declaration of a function.
fn declared_oid(s: &Session, ty: &str) -> u32 {
    use crate::routine::Declared;
    match crate::routine::declared(&s.db, "", ty) {
        Ok(Declared::Plain(c)) => c.catalog_oid(),
        Ok(Declared::Any(array)) => {
            if array {
                2277
            } else {
                2283
            }
        }
        Ok(Declared::Row(_)) => {
            let name = super::inside_name(ty);
            s.db.table(crate::schema::plain_name(&name)).map_or(2249, |t| ROW + t.id)
        }
        Ok(Declared::Record) => 2249,
        Ok(Declared::Trigger) => 2279,
        Ok(Declared::Nothing) => 2278,
        Err(_) => 0,
    }
}

/// The functions that somebody made.
fn functions(s: &Session, out: &mut Out) {
    use crate::objects::{Language, Mode, Volatility};
    let all = schemas(&s.db);
    let list = |v: &[String]| (!v.is_empty()).then(|| format!("{{{}}}", v.join(",")));
    for o in s.db.objects() {
        let Kind::Function(f) = &o.kind else { continue };
        let bare = o.name.split('(').next().unwrap_or(&o.name);
        let (schema, name) = crate::schema::split_name(bare);
        let space = all.iter().find(|x| x.0 == schema).map_or(PUBLIC, |x| x.1);
        let inputs: Vec<String> = f.inputs().map(|a| declared_oid(s, &a.ty).to_string()).collect();
        let every: Vec<String> = f.args.iter().map(|a| declared_oid(s, &a.ty).to_string()).collect();
        let modes: Vec<String> = f
            .args
            .iter()
            .map(|a| match a.mode {
                Mode::In => "i",
                Mode::Out => "o",
                Mode::InOut => "b",
                Mode::Variadic => "v",
                Mode::Table => "t",
            })
            .map(str::to_owned)
            .collect();
        let plain = f.args.iter().all(|a| a.mode == Mode::In);
        let named = f.args.iter().any(|a| !a.name.is_empty());
        let names = crate::value::array_text(f.args.iter().map(|a| Some(a.name.as_str())));
        let variadic = f.args.iter().find(|a| a.mode == Mode::Variadic).map_or(0, |a| declared_oid(s, &a.ty));
        let settings: Vec<String> = f.settings.iter().map(|(n, v)| format!("{n}={v}")).collect();
        put!(out, "oid" => o.oid(), "proname" => name, "pronamespace" => space, "proowner" => OWNER,
            "prolang" => if f.language == Language::Sql { 14 } else { 12_767 }, "procost" => 100.0,
            "prorows" => if f.set { 1000.0 } else { 0.0 },
            "provariadic" => crate::schema::array_elem_oid(variadic), "prosupport" => 0,
            "prokind" => if f.procedure { "p" } else { "f" }, "prosecdef" => f.options.contains("DEFINER"),
            "proleakproof" => false, "proisstrict" => f.strict, "proretset" => f.set,
            "provolatile" => match f.volatility {
                Volatility::Immutable => "i",
                Volatility::Stable => "s",
                Volatility::Volatile => "v",
            },
            "proparallel" => "u", "pronargs" => inputs.len(),
            "pronargdefaults" => f.args.iter().filter(|a| !a.default.is_empty()).count(),
            "prorettype" => declared_oid(s, &f.returns), "proargtypes" => inputs.join(" "),
            "proallargtypes" => if plain { None } else { list(&every) },
            "proargmodes" => if plain { None } else { list(&modes) },
            "proargnames" => named.then_some(names), "prosrc" => f.body.as_str(), "proconfig" => list(&settings));
    }
}

/// The triggers that somebody made.
fn triggers(s: &Session, out: &mut Out) {
    use crate::objects::{Event, Timing};
    for o in s.db.objects() {
        let Kind::Trigger(t) = &o.kind else { continue };
        let Some(table) = s.db.table_by_id(t.table) else { continue };
        let schema = table.schema();
        let event = |e: Event| t.events.contains(&e);
        let bits = i64::from(t.each_row)
            | i64::from(t.timing == Timing::Before) << 1
            | i64::from(event(Event::Insert)) << 2
            | i64::from(event(Event::Delete)) << 3
            | i64::from(event(Event::Update)) << 4
            | i64::from(event(Event::Truncate)) << 5
            | i64::from(t.timing == Timing::Instead) << 6;
        let cols: Vec<String> =
            t.columns.iter().filter_map(|c| schema.find_col(c)).map(|c| (c + 1).to_string()).collect();
        let args: Vec<u8> = t.args.iter().flat_map(|a| a.bytes().chain([0])).collect();
        let text = |s: &String| (!s.is_empty()).then(|| s.clone());
        put!(out, "oid" => o.oid(), "tgrelid" => TABLE + t.table, "tgparentid" => 0, "tgname" => &t.name,
            "tgfoid" => crate::objects::oid_of(t.function), "tgtype" => bits,
            "tgenabled" => if t.enabled { "O" } else { "D" }, "tgisinternal" => false, "tgconstrrelid" => 0,
            "tgconstrindid" => 0, "tgconstraint" => 0, "tgdeferrable" => false, "tginitdeferred" => false,
            "tgnargs" => t.args.len(), "tgattr" => cols.join(" "), "tgargs" => crate::value::Value::Bytes(args),
            "tgqual" => text(&t.when), "tgoldtable" => text(&t.old_rows), "tgnewtable" => text(&t.new_rows));
    }
}

fn descriptions(s: &Session, out: &mut Out) {
    let public = s.db.object(crate::objects::Space::Comment, "s:public:");
    if public.is_none() {
        put!(out, "objoid" => PUBLIC, "classoid" => PG_NAMESPACE, "description" => "standard public schema");
    }
    let named = constraints(s);
    for o in s.db.objects() {
        let Kind::Comment(text) = &o.kind else { continue };
        let mut parts = o.name.splitn(3, ':');
        let (Some(kind), Some(id), Some(part)) = (parts.next(), parts.next(), parts.next()) else { continue };
        let number = || id.parse::<u32>().ok();
        let place: Option<(i64, u32, usize)> = match kind {
            "t" => number().and_then(|id| s.db.table_by_id(id)).and_then(|t| {
                let d = t.schema();
                let sub = if part.is_empty() { 0 } else { d.cols.iter().position(|c| c.name == part)? + 1 };
                Some(((TABLE + t.id).into(), PG_CLASS, sub))
            }),
            "o" => number().and_then(|id| s.db.object_by_id(id)).and_then(|o| {
                let class = match &o.kind {
                    Kind::Schema => PG_NAMESPACE,
                    Kind::Enum(_) | Kind::Domain(_) => PG_TYPE,
                    Kind::Function(_) => PG_PROC,
                    Kind::Trigger(_) => PG_TRIGGER,
                    _ => PG_CLASS,
                };
                let sub = match &o.kind {
                    Kind::View(v) if !part.is_empty() => v.cols.iter().position(|c| c == part)? + 1,
                    _ => 0,
                };
                Some((o.oid().into(), class, sub))
            }),
            "i" => number().map(|id| ((INDEX + id).into(), PG_CLASS, 0)),
            "s" => Some((schema_oid(&s.db, id).into(), PG_NAMESPACE, 0)),
            "c" => {
                let hit = named.iter().find(|c| constraint_place(&s.db, c.oid).as_deref() == Some(o.name.as_str()));
                hit.map(|c| (c.oid, PG_CONSTRAINT, 0))
            }
            _ => None,
        };
        if let Some((oid, class, sub)) = place {
            put!(out, "objoid" => oid, "classoid" => class, "objsubid" => sub, "description" => text);
        }
    }
}

/// What is about the server, and not about definitions.
fn server(s: &mut Session, out: &mut Out) {
    let db = Arc::clone(&s.db);
    match out.def.name {
        "pg_database" => {
            put!(out, "oid" => DATABASE, "datname" => &db.name, "datdba" => OWNER, "encoding" => 6,
                "datlocprovider" => "c", "datistemplate" => false, "datallowconn" => true, "datconnlimit" => -1,
                "dattablespace" => 1663, "datcollate" => "C.UTF-8", "datctype" => "C.UTF-8");
        }
        "pg_roles" | "pg_authid" | "pg_user" | "pg_shadow" => roles(s, out),
        "pg_tablespace" => {
            for (oid, name) in [(1663, "pg_default"), (1664, "pg_global")] {
                put!(out, "oid" => oid, "spcname" => name, "spcowner" => OWNER);
            }
        }
        "pg_timezone_names" => {
            for (name, abbrev, offset, summer) in crate::zone::all(crate::session::now_us().div_euclid(1_000_000)) {
                let offset = Value::Interval(Interval { us: offset * 1_000_000, ..Interval::default() });
                put!(out, "name" => name, "abbrev" => abbrev, "utc_offset" => offset, "is_dst" => summer);
            }
        }
        "pg_settings" => {
            // First those of PostgreSQL, then what is set here.
            let at = |n: &str| out.def.at(n);
            let (name, setting, boot, reset) = (at("name"), at("setting"), at("boot_val"), at("reset_val"));
            for r in &mut out.rows {
                if let Some(v) = s.setting(r[name].to_str().as_str()) {
                    r[setting] = Value::text(v);
                }
            }
            for (n, default) in SETTINGS {
                let own = |r: &&mut crate::value::Row| r[name].to_str().as_str().eq_ignore_ascii_case(n);
                if let Some(r) = out.rows.iter_mut().find(own) {
                    (r[boot], r[reset]) = (Value::text(default), Value::text(default));
                    continue;
                }
                let v = s.setting(n).unwrap_or_default();
                put!(out, "name" => n, "setting" => v, "category" => "Preset Options", "short_desc" => "",
                    "context" => "internal", "vartype" => "string", "source" => "default", "boot_val" => default,
                    "reset_val" => default, "pending_restart" => false);
            }
        }
        "pg_stat_user_tables" | "pg_stat_all_tables" => {
            for (t, d) in tables(s) {
                let n = t.estimate();
                put!(out, "relid" => TABLE + t.id, "schemaname" => d.split().0, "relname" => d.split().1,
                    "seq_scan" => 0, "idx_scan" => 0, "n_tup_ins" => n, "n_tup_upd" => 0, "n_tup_del" => 0,
                    "n_live_tup" => n, "n_dead_tup" => 0);
            }
        }
        "pg_stat_user_indexes" | "pg_stat_all_indexes" => {
            for ix in indexes(s) {
                let d = &ix.table.1;
                put!(out, "relid" => TABLE + ix.table.0.id, "indexrelid" => ix.oid, "schemaname" => d.split().0,
                    "relname" => d.split().1, "indexrelname" => short_name(&ix.name), "idx_scan" => 0);
            }
        }
        "pg_stat_archiver" => {
            let a = lock(&db.archive).clone();
            let time = |us: i64| if us == 0 { Value::Null } else { Value::TsTz(us) };
            let at = (a.copies > 0).then(|| lsn_text(db.wal.archived()));
            put!(out, "archived_count" => a.copies, "last_archived_wal" => at, "last_archived_time" => time(a.last_us),
                "failed_count" => a.failures, "last_failed_time" => time(a.failed_us));
        }
        "pg_stat_database" => {
            let [n, _, commits, rollbacks] = db.sessions.counts().map(|n| n as i64);
            put!(out, "datid" => DATABASE, "datname" => &db.name, "numbackends" => db.sessions.count(),
                "xact_commit" => commits, "xact_rollback" => rollbacks, "blks_read" => 0, "blks_hit" => n,
                "deadlocks" => 0, "stats_reset" => Value::TsTz(db.started));
        }
        "pg_stat_replication" => {
            let (names, waits) = (role_names(s), db.wal.feeds.waits() == (true, true));
            for f in db.wal.feeds.all() {
                let lag = Value::Interval(Interval { months: 0, days: 0, us: f.behind.load(Relaxed) });
                let at = |n: &AtomicU64| lsn_text(n.load(Relaxed));
                let base = f.base.load(Relaxed);
                let caught_up = f.sent.load(Relaxed) >= db.wal.written();
                put!(out, "pid" => f.pid, "usesysid" => role_number(&names, &f.user), "usename" => &f.user,
                    "application_name" => &f.name, "backend_start" => Value::TsTz(f.since),
                    "state" => if base { "backup" } else if caught_up { "streaming" } else { "catchup" },
                    "sent_lsn" => at(&f.sent), "write_lsn" => at(&f.stored), "flush_lsn" => at(&f.stored),
                    "replay_lsn" => at(&f.applied), "replay_lag" => lag, "sync_priority" => i32::from(waits),
                    "sync_state" => if waits { "quorum" } else { "async" },
                    "reply_time" => Value::TsTz(f.replied.load(Relaxed)));
            }
        }
        "pg_stat_wal_receiver" => {
            let f = db.follow.state();
            if db.follow.is_active() && f.connected {
                let (host, port) = f.source.rsplit_once(':').unwrap_or((&f.source, ""));
                put!(out, "status" => "streaming", "written_lsn" => lsn_text(f.stored),
                    "flushed_lsn" => lsn_text(f.stored), "last_msg_send_time" => Value::TsTz(f.their_time),
                    "last_msg_receipt_time" => Value::TsTz(f.heard), "latest_end_lsn" => lsn_text(f.their_end),
                    "latest_end_time" => Value::TsTz(f.their_time), "sender_host" => host,
                    "sender_port" => port.parse::<i32>().ok());
            }
        }
        "pg_stat_statements" => {
            let (admin, me) = (s.admin, s.user.clone());
            let names = role_names(s);
            let lines: Vec<Line> = db.sessions.statements(|t| t.lines().cloned().collect());
            for l in lines {
                // Texts can tell more than somebody else should know.
                let shown = admin || *l.user == *me;
                let (c, ms) = (l.cost, |ns: f64| Value::Float(ns / 1e6));
                put!(out, "userid" => role_number(&names, &l.user), "dbid" => DATABASE, "toplevel" => true,
                    "queryid" => shown.then_some(l.id as i64),
                    "query" => if shown { &*l.text } else { HIDDEN }, "plans" => 0, "calls" => c.calls as i64,
                    "total_exec_time" => ms(c.total as f64), "min_exec_time" => ms(c.least as f64),
                    "max_exec_time" => ms(c.most as f64), "mean_exec_time" => ms(c.mean()),
                    "stddev_exec_time" => ms(c.deviation()), "rows" => c.rows as i64,
                    "stats_since" => Value::TsTz(l.since), "minmax_stats_since" => Value::TsTz(l.since));
            }
            out.fill_zeros(&["queryid"]);
        }
        "pg_stat_statements_info" => {
            let (dropped, since) = db.sessions.statements(|t| (t.dropped, t.since));
            put!(out, "dealloc" => dropped as i64,
                "stats_reset" => Value::TsTz(if since == 0 { db.started } else { since }));
        }
        "pg_stat_activity" => {
            let names = role_names(s);
            for a in db.sessions.activity() {
                let time = |us: i64| if us == 0 { Value::Null } else { Value::TsTz(us) };
                let query = if s.admin || a.user == s.user { &*a.query } else { HIDDEN };
                put!(out, "datid" => DATABASE, "datname" => &a.database, "pid" => a.pid,
                    "usesysid" => role_number(&names, &a.user), "usename" => &a.user,
                    "application_name" => &a.app, "backend_start" => time(a.since),
                    "xact_start" => time(a.transaction), "query_start" => time(a.query_start),
                    "state_change" => time(a.changed), "state" => a.state, "query" => query,
                    "backend_type" => "client backend");
            }
        }
        "pg_locks" => locks(s, out),
        "pg_prepared_statements" => {
            for (name, p) in &s.prepared {
                let oids: Vec<String> = p.types.iter().map(|t| format_type(i64::from(*t), -1)).collect();
                let types = array_text(oids.iter().map(|t| Some(t.as_str())));
                put!(out, "name" => name, "parameter_types" => types, "from_sql" => true);
            }
        }
        "pg_cursors" => {
            for (name, c) in &s.cursors {
                put!(out, "name" => name, "is_holdable" => c.hold, "is_binary" => false, "is_scrollable" => true);
            }
        }
        "pg_extension" => {
            let all = [(13_500, "plpgsql", "1.0"), (13_501, "pgcrypto", "1.3"), (13_502, "pg_stat_statements", "1.11")];
            for (oid, name, version) in all {
                put!(out, "oid" => oid, "extname" => name, "extowner" => OWNER, "extnamespace" => PG_CATALOG,
                    "extrelocatable" => false, "extversion" => version);
            }
        }
        "pg_available_extensions" => {
            let all = [("plpgsql", "1.0"), ("pgcrypto", "1.3"), ("uuid-ossp", "1.1"), ("pg_stat_statements", "1.11")];
            for (name, version) in all {
                put!(out, "name" => name, "default_version" => version, "installed_version" => version);
            }
        }
        _ => {}
    }
}

/// The users that are known. Their place in the list makes their number.
fn role_names(s: &Session) -> Vec<String> {
    let mut names = vec![OWNER_NAME.to_owned()];
    if let Some(users) = lock(&s.db.users).as_ref() {
        names.extend(users.names().into_iter().filter(|n| n != OWNER_NAME));
    }
    for n in [&s.user].into_iter().chain(&s.db.options.admins).chain(&s.db.options.readers) {
        if !names.contains(n) {
            names.push(n.clone());
        }
    }
    names
}

/// The user with this number.
pub fn role_name(s: &Session, oid: i64) -> Option<String> {
    if oid == i64::from(DATABASE_OWNER) {
        return Some("pg_database_owner".to_owned());
    }
    usize::try_from(oid.checked_sub(OWNER.into())?).ok().and_then(|i| role_names(s).into_iter().nth(i))
}

fn role_number(names: &[String], name: &str) -> u32 {
    OWNER + names.iter().position(|n| n == name).unwrap_or(0) as u32
}

fn roles(s: &Session, out: &mut Out) {
    let names = role_names(s);
    let admins = &s.db.options.admins;
    if matches!(out.def.name, "pg_roles" | "pg_authid") {
        put!(out, "oid" => DATABASE_OWNER, "rolname" => "pg_database_owner", "rolsuper" => false, "rolinherit" => true,
            "rolcreaterole" => false, "rolcreatedb" => false, "rolcanlogin" => false, "rolreplication" => false,
            "rolbypassrls" => false, "rolconnlimit" => -1);
    }
    for (i, n) in names.iter().enumerate() {
        let (oid, high) = (OWNER + i as u32, admins.is_empty() || admins.contains(n));
        match out.def.name {
            "pg_user" | "pg_shadow" => {
                put!(out, "usename" => n, "usesysid" => oid, "usecreatedb" => high, "usesuper" => high,
                    "userepl" => high, "usebypassrls" => high);
            }
            "pg_authid" => {
                put!(out, "oid" => oid, "rolname" => n, "rolsuper" => high, "rolinherit" => true,
                    "rolcreaterole" => high, "rolcreatedb" => high, "rolcanlogin" => true, "rolreplication" => high,
                    "rolbypassrls" => high, "rolconnlimit" => -1);
            }
            _ => {
                put!(out, "rolname" => n, "rolsuper" => high, "rolinherit" => true, "rolcreaterole" => high,
                    "rolcreatedb" => high, "rolcanlogin" => true, "rolreplication" => high, "rolconnlimit" => -1,
                    "rolpassword" => "********", "rolbypassrls" => high, "oid" => oid);
            }
        }
    }
}

fn locks(s: &Session, out: &mut Out) {
    let pids = s.db.sessions.transactions();
    let pid_of = |holder: i64| match holder {
        h if h < 0 => i32::try_from(-h).ok(),
        h => pids.iter().find(|p| i64::try_from(p.1) == Ok(h)).map(|p| p.0),
    };
    for (key, holder, share) in s.db.locks.all() {
        let (class, obj, sub) = match key {
            LockKey::One(k) => (k >> 32 & 0xffff_ffff, k & 0xffff_ffff, 1),
            LockKey::Two(k) => (k >> 32 & 0xffff_ffff, k & 0xffff_ffff, 2),
            LockKey::Serial => continue,
        };
        put!(out, "locktype" => "advisory", "database" => DATABASE, "classid" => class, "objid" => obj,
            "objsubid" => sub, "pid" => pid_of(holder), "mode" => if share { "ShareLock" } else { "ExclusiveLock" },
            "granted" => true, "fastpath" => false);
    }
    for (pid, tx) in &pids {
        put!(out, "locktype" => "transactionid", "transactionid" => *tx, "pid" => *pid, "mode" => "ExclusiveLock",
            "granted" => true, "fastpath" => false);
    }
    for (waits, on) in s.db.locks.waiting() {
        put!(out, "locktype" => "transactionid", "transactionid" => on, "pid" => pid_of(waits as i64),
            "mode" => "ShareLock", "granted" => false, "fastpath" => false);
    }
    for (t, d) in tables(s) {
        if t.holder() != 0 {
            let _ = d;
            put!(out, "locktype" => "relation", "database" => DATABASE, "relation" => TABLE + t.id,
                "pid" => pid_of(t.holder() as i64), "mode" => "AccessExclusiveLock", "granted" => true,
                "fastpath" => false);
        }
    }
}
