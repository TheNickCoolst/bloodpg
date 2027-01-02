//! Changes of definitions. They happen in a copy of the catalog that belongs to the transaction, and everybody gets it
//! when the transaction commits: see `Database::fork`. Recovery repeats them in place.

use std::sync::Arc;
use std::sync::atomic::Ordering::*;

use crate::ast::{AlterCol, CheckDef, Expr, ForeignDef, IndexPart, KeyDef};
use crate::codec::{Reader, encode_col_def, encode_schema, encode_value, put_bytes, put_u32, put_u64};
use crate::database::Database;
use crate::error::{PgError, Res, pg_err};
use crate::eval::value;
use crate::fail;
use crate::hash::Map;
use crate::names::{Names, functions_of, index_condition, row_expr};
use crate::objects::{Kind, Object, Space};
use crate::parser::{parse_type, rename_in};
use crate::pool;
use crate::schema::{
    Action, Check, ColDef, DomainType, Foreign, Generated, Identity, IndexKind, IndexSchema, Rule, TableSchema, TypeId,
    UserType, short_name,
};
use crate::server::log_line;
use crate::shard::{BLOCK_SIZE, KeyRef, is_key_type};
use crate::table::{Index, MOST_ROWS, SHARDS, Table, shard_of_key};
use crate::value::{Row, Value, coerce_col};
use crate::wal::Op;

/// An index to create.
#[derive(Clone, Debug)]
pub struct NewIndex<'a> {
    pub name: &'a str,
    pub table: &'a str,
    pub parts: &'a [IndexPart],
    pub unique: bool,
    pub kind: IndexKind,
    /// The columns must not be NULL, and there is only one such index.
    pub primary: bool,
    pub pred: &'a str,
    /// It is no constraint, even if it is unique.
    pub plain: bool,
}

pub fn encode_index(ix: &IndexSchema, out: &mut Vec<u8>) {
    put_u32(out, ix.id);
    put_u32(out, ix.table_id);
    put_u32(out, ix.cols.len() as u32);
    ix.cols.iter().for_each(|c| put_u32(out, *c as u32));
    out.push(u8::from(ix.unique));
    out.push(u8::from(ix.kind == IndexKind::Hash));
    // Bit 1: the condition of a partial index follows. The bits behind it are new, and nobody has looked at them before:
    // bit 2, the directions of the first two columns, and bit 7 if those of all columns follow.
    let first = ix.order.iter().take(2).enumerate().fold(0, |all, (i, o)| all | (o & 3) << (3 + 2 * i));
    let more = u8::from(has_long_order(ix)) << 7;
    out.push(u8::from(ix.primary) | u8::from(!ix.pred.is_empty()) << 1 | u8::from(ix.plain) << 2 | first | more);
    put_bytes(out, ix.name.as_bytes());
    if !ix.pred.is_empty() {
        put_bytes(out, ix.pred.as_bytes());
    }
    // Only indexes over expressions have this, and they have records of their own.
    for sql in &ix.exprs {
        put_bytes(out, sql.as_bytes());
    }
    if has_long_order(ix) {
        put_bytes(out, &ix.order);
    }
}

/// Does it have directions behind the first two columns?
fn has_long_order(ix: &IndexSchema) -> bool {
    ix.order.iter().skip(2).any(|o| *o != 0)
}

/// Can the definition be read by versions that only know indexes over columns?
pub fn is_simple(ix: &IndexSchema) -> bool {
    ix.exprs.is_empty() && !has_long_order(ix)
}

pub fn encode_extras(s: &TableSchema, out: &mut Vec<u8>) {
    let list = |out: &mut Vec<u8>, all: &[usize]| {
        put_u32(out, all.len() as u32);
        all.iter().for_each(|c| put_u32(out, *c as u32));
    };
    put_u32(out, s.checks.len() as u32);
    for c in &s.checks {
        put_u32(out, c.id);
        put_bytes(out, c.name.as_bytes());
        put_bytes(out, c.sql.as_bytes());
        out.push(u8::from(c.valid));
    }
    put_u32(out, s.foreign.len() as u32);
    for f in &s.foreign {
        put_u32(out, f.id);
        put_bytes(out, f.name.as_bytes());
        list(out, &f.cols);
        put_u32(out, f.parent);
        list(out, &f.to);
        out.extend_from_slice(&[f.on_delete.letter(), f.on_update.letter()]);
        out.push(u8::from(f.full) | u8::from(f.deferrable) << 1 | u8::from(f.deferred) << 2 | u8::from(f.valid) << 3);
    }
    let special: Vec<(usize, &ColDef)> =
        s.cols.iter().enumerate().filter(|(_, c)| c.identity.is_some() || c.generated.is_some()).collect();
    put_u32(out, special.len() as u32);
    for (i, c) in special {
        put_u32(out, i as u32);
        out.push(match c.identity {
            None => 0,
            Some(Identity::ByDefault) => 1,
            Some(Identity::Always) => 2,
        });
        put_bytes(out, c.generated.as_ref().map_or("", |g| &g.sql).as_bytes());
    }
    put_bytes(out, s.pkey.as_bytes());
    put_bytes(out, s.serial.as_bytes());
}

fn missing_column(name: &str, table: &str) -> PgError {
    pg_err("42703", format!("column \"{name}\" of relation \"{}\" does not exist", short_name(table)))
}

/// Is there a NULL in one of these columns?
fn has_null(t: &Table, cols: &[usize]) -> bool {
    (0..SHARDS).any(|si| {
        let sh = t.shard(si);
        sh.blocks.iter().any(|b| {
            cols.iter().any(|c| {
                b.cols[*c].null_count() > 0 && (0..b.rows()).any(|s| !b.is_deleted(s) && b.cols[*c].is_null(s))
            })
        })
    })
}

/// Call `f` with every row as it is now.
pub fn each_row(t: &Arc<Table>, f: impl Fn(&[Value]) -> Res<()> + Send + Sync + 'static) -> Res<()> {
    let ways = (t.estimate() / 4096).clamp(1, pool::width());
    let t = Arc::clone(t);
    let done = pool::map(SHARDS, ways, move |si| {
        let sh = t.shard(si);
        let mut row = Row::new();
        for (bi, b) in sh.blocks.iter().enumerate() {
            for slot in (0..b.rows()).filter(|s| !b.is_deleted(*s)) {
                sh.read_current(bi, slot, &mut row);
                f(&row)?;
            }
        }
        Ok(())
    });
    done.into_iter().collect()
}

/// May the declared type change without touching a stored value? Only texts can get more room.
fn keeps_values(old: &ColDef, new: &ColDef) -> bool {
    let plain = |c: &ColDef| {
        let d = c.decl();
        c.ty == TypeId::Text
            && c.user.is_none()
            && (d.is_empty() || d.starts_with("character varying"))
            && !d.ends_with(']')
    };
    let wider = match (old.rule(), new.rule()) {
        (_, Rule::None) => true,
        (Rule::Varchar(a), Rule::Varchar(b)) => a <= b,
        _ => false,
    };
    old.ty == new.ty && old.type_text() == new.type_text() || plain(old) && plain(new) && wider
}

/// `"My Type"`, `schema.name` -> the name inside.
pub fn type_name(decl: &str) -> String {
    let part = |s: &str| match s.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        Some(s) => s.replace("\"\"", "\""),
        None => s.to_owned(),
    };
    let base = decl.split('(').next().unwrap_or(decl).trim_ascii();
    match base.split_once('.').filter(|(s, _)| !s.starts_with('"') || s.ends_with('"')) {
        Some((schema, name)) if part(schema) != "public" => format!("{}.{}", part(schema), part(name)),
        Some((_, name)) => part(name),
        None => part(base),
    }
}

/// Makes a new value from a row.
type FromRow<'a> = &'a mut dyn FnMut(&[Value]) -> Res<Value>;

impl Database {
    /// The same for a table whose definition is not temporary.
    fn log_table(&self, t: &Table, op: Op, fill: impl FnOnce(&mut Vec<u8>)) -> Res<()> {
        if t.is_temp {
            return Ok(());
        }
        self.log(op, |o| {
            put_u32(o, t.id);
            fill(o);
        })
    }

    /// Write down conditions, foreign keys and the like of a table.
    fn log_extras(&self, t: &Table) -> Res<()> {
        let s = t.schema();
        self.log_table(t, Op::SetExtras, |o| encode_extras(&s, o))
    }

    // ---- types

    /// A type that somebody made, by its name in a definition.
    pub fn user_type(&self, decl: &str) -> Res<Option<(UserType, ColDef)>> {
        let (base, array) = match decl.strip_suffix("[]") {
            Some(b) => (b, true),
            None => (decl, false),
        };
        let Some(o) = self.object(Space::Type, &type_name(base)) else { return Ok(None) };
        let text = ColDef::new("", TypeId::Text);
        match &o.kind {
            Kind::Enum(e) if array => Ok(Some((UserType::Enums(Arc::clone(e)), text))),
            Kind::Enum(e) => Ok(Some((UserType::Enum(Arc::clone(e)), text))),
            Kind::Domain(_) if array => Err(pg_err("0A000", "arrays of domains are not supported by bloodpg")),
            Kind::Domain(d) => {
                let (ty, base, named) = parse_type(&d.base)?;
                let mut c = ColDef::new("value", ty);
                c.set_decl(&base);
                let mut checks = Vec::new();
                let (mut not_null, mut default) = (d.not_null, String::new());
                // A domain over a domain has the conditions of both.
                if named {
                    match self.user_type(&base)? {
                        Some((UserType::Domain(inner), b)) => {
                            checks.extend(inner.checks.iter().cloned());
                            not_null |= inner.not_null;
                            default.clone_from(&inner.default);
                            c = b;
                            c.name = "value".into();
                        }
                        Some((_, _)) | None => fail!("0A000", "a domain over the type {base} is not supported"),
                    }
                }
                let schema = TableSchema::new(0, "", vec![c.clone()], None);
                for (name, sql) in &d.checks {
                    checks.push((name.clone(), Expr::clone(&row_expr(self, sql, &schema)?.0)));
                }
                let default = if d.default.is_empty() { default } else { d.default.clone() };
                let t = DomainType { oid: o.oid(), name: short_name(&o.name).to_owned(), not_null, default, checks };
                Ok(Some((UserType::Domain(Arc::new(t)), c)))
            }
            _ => Ok(None),
        }
    }

    /// Find out what the declared type of a column is. `strict`: it has to be known.
    pub fn resolve_type(&self, c: &mut ColDef, strict: bool) -> Res<()> {
        c.user = None;
        if c.is_built_in() {
            return Ok(());
        }
        match self.user_type(c.decl())? {
            Some((u, base)) => {
                if matches!(u, UserType::Domain(_)) {
                    c.ty = base.ty;
                    c.take_rule(&base);
                }
                c.user = Some(u);
                Ok(())
            }
            None if strict => fail!("42704", "type \"{}\" does not exist", c.decl()),
            None => Ok(()),
        }
    }

    /// Types, conditions and generated columns follow from their texts. After recovery, and when a type has changed.
    pub fn bind_schema(&self, s: &mut TableSchema) -> Res<()> {
        self.bind_texts(s, &mut |e, _| Err(e))?;
        s.broken = None;
        Ok(())
    }

    /// The same for what was fine when it was written. Something in it that cannot be understood any more must not keep the
    /// server from starting: the table can be read then, but not changed.
    pub(crate) fn bind_kept(&self, s: &mut TableSchema, indexes: &[IndexSchema]) {
        let mut wrong: Option<String> = None;
        let mut note = |e: PgError, sql: &str| {
            wrong.get_or_insert_with(|| format!("{} in ({sql})", e.message));
            Ok(())
        };
        let _ = self.bind_texts(s, &mut note);
        for sql in indexes.iter().flat_map(|ix| ix.exprs.iter().chain([&ix.pred])).filter(|sql| !sql.is_empty()) {
            let _ = row_expr(self, sql, s).map(drop).or_else(|e| note(e, sql));
        }
        if let Some(why) = &wrong {
            log_line(&format!("table {} can only be read: {why}", crate::catalog::in_schema(&s.name)));
        }
        s.broken = wrong.map(Into::into);
    }

    /// Is everything there that a table uses?
    pub(crate) fn fits(&self, t: &Table) -> Res<()> {
        let mut s = TableSchema::clone(&t.schema());
        if s.broken.is_some() {
            return Ok(());
        }
        s.cols.iter_mut().try_for_each(|c| self.resolve_type(c, true))?;
        self.bind_schema(&mut s)?;
        for ix in t.indexes().iter() {
            for sql in ix.schema.exprs.iter().chain([&ix.schema.pred]).filter(|sql| !sql.is_empty()) {
                row_expr(self, sql, &s)?;
            }
        }
        for c in s.cols.iter().filter(|c| c.default_expr.contains('(') || c.default_expr.contains("::")) {
            match functions_of(self, &c.default_expr, Names::default()) {
                Err(e) if matches!(e.code, "42883" | "42704") => return Err(e),
                _ => {}
            }
        }
        Ok(())
    }

    /// Give the texts of a table their meaning. `wrong` decides what an error means.
    fn bind_texts(&self, s: &mut TableSchema, wrong: &mut dyn FnMut(PgError, &str) -> Res<()>) -> Res<()> {
        for c in &mut s.cols {
            self.resolve_type(c, false).or_else(|e| wrong(e, c.decl()))?;
        }
        let all = s.clone();
        for c in &mut s.checks {
            match row_expr(self, &c.sql, &all) {
                Ok(x) => (c.expr, c.cols) = x,
                Err(e) => wrong(e, &c.sql)?,
            }
        }
        for g in s.cols.iter_mut().filter_map(|c| c.generated.as_mut()) {
            match row_expr(self, &g.sql, &all) {
                Ok(x) => (g.expr, g.cols) = x,
                Err(e) => wrong(e, &g.sql)?,
            }
        }
        Ok(())
    }

    /// Bring all tables up to date that have columns of this type.
    pub fn type_changed(&self, name: &str) -> Res<()> {
        for t in self.tables() {
            let uses = |c: &ColDef| !c.is_built_in() && type_name(c.decl().trim_end_matches("[]")) == name;
            let s = t.schema();
            if !s.cols.iter().any(uses) {
                continue;
            }
            let t = self.to_change(t, false);
            let mut new = TableSchema::clone(&s);
            self.bind_schema(&mut new)?;
            t.alter(|s| *s = new);
        }
        self.changed();
        Ok(())
    }

    /// Tables with a column of this type.
    pub fn uses_of_type(&self, name: &str) -> Vec<(Arc<Table>, String)> {
        let uses = |c: &ColDef| !c.is_built_in() && type_name(c.decl().trim_end_matches("[]")) == name;
        let of = |t: Arc<Table>| {
            let s = t.schema();
            s.cols.iter().filter(|c| uses(c)).map(|c| (Arc::clone(&t), c.name.clone())).collect::<Vec<_>>()
        };
        self.tables().into_iter().flat_map(of).collect()
    }

    /// The type gets another name in the definitions that use it.
    pub fn rename_type(&self, old: &str, decl: &str) -> Res<()> {
        for (t, col) in self.uses_of_type(old) {
            let Some(t) = self.table_by_id(t.id) else { continue };
            let t = self.to_change(t, false);
            let s = t.schema();
            let Some(ci) = s.find_col(&col) else { continue };
            let mut c = s.cols[ci].clone();
            let array = if c.decl().ends_with("[]") { "[]" } else { "" };
            let keep = c.clone();
            c.set_decl(&format!("{decl}{array}"));
            c.take_rule(&keep);
            self.set_column(&t, ci, c)?;
        }
        Ok(())
    }

    /// Domains that are made of this type, and those that are made of them.
    pub fn domains_over(&self, name: &str) -> Vec<Arc<Object>> {
        let (mut out, mut known): (Vec<Arc<Object>>, Vec<String>) = (Vec::new(), vec![name.to_owned()]);
        while let Some(next) = known.pop() {
            for o in self.objects() {
                if matches!(&o.kind, Kind::Domain(d) if type_name(&d.base) == next) {
                    known.push(o.name.clone());
                    out.push(o);
                }
            }
        }
        out
    }

    /// Change texts in all definitions: conditions, defaults, generated columns, indexes, views, domains, triggers, and
    /// defaults of functions. `f` gets a text and whether it is a query, and returns the new one if it is different.
    /// Returns the tables that are different now.
    pub fn rewrite(&self, f: &dyn Fn(&str, bool) -> Option<String>) -> Res<Vec<u32>> {
        let mut tables = Vec::new();
        let new = |sql: &mut String, query: bool| match f(sql, query) {
            Some(x) if !sql.is_empty() => {
                *sql = x;
                true
            }
            _ => false,
        };
        for t in self.tables() {
            let (mut s, mut changed, mut extras) = (TableSchema::clone(&t.schema()), Vec::new(), false);
            for (i, c) in s.cols.iter_mut().enumerate() {
                if new(&mut c.default_expr, false) {
                    changed.push(i);
                }
                extras |= c.generated.as_mut().is_some_and(|g| new(&mut g.sql, false));
            }
            for c in &mut s.checks {
                extras |= new(&mut c.sql, false);
            }
            let indexes: Vec<IndexSchema> = t
                .indexes()
                .iter()
                .filter_map(|ix| {
                    let mut ix = ix.schema.clone();
                    let mut hit = new(&mut ix.pred, false);
                    ix.exprs.iter_mut().for_each(|e| hit |= new(e, false));
                    hit.then_some(ix)
                })
                .collect();
            if changed.is_empty() && !extras && indexes.is_empty() {
                continue;
            }
            tables.push(t.id);
            let t = self.to_change(t, false);
            t.alter(|old| *old = s.clone());
            for ci in &changed {
                self.log_table(&t, Op::SetColumn, |o| {
                    put_u32(o, *ci as u32);
                    encode_col_def(&s.cols[*ci], o);
                })?;
            }
            if s.has_extras() {
                self.log_extras(&t)?;
            }
            for ix in indexes {
                self.log_index(&t, Some(&ix.name), &ix)?;
                if let Some(i) = t.indexes_mut().iter_mut().find(|i| i.schema.id == ix.id) {
                    (i.schema.pred, i.schema.exprs) = (ix.pred.clone(), ix.exprs.clone());
                }
            }
        }
        for o in self.objects() {
            let mut kind = o.kind.clone();
            let hit = match &mut kind {
                Kind::View(v) => {
                    let hit = new(&mut v.sql, true);
                    if hit {
                        v.query = Arc::new(crate::parser::parse_query(&v.sql)?);
                    }
                    hit
                }
                Kind::Domain(d) => {
                    let mut hit = new(&mut d.default, false);
                    d.checks.iter_mut().for_each(|c| hit |= new(&mut c.1, false));
                    hit
                }
                Kind::Trigger(t) if !t.when.is_empty() => new(&mut Arc::make_mut(t).when, false),
                Kind::Function(x) if x.args.iter().any(|a| !a.default.is_empty()) => {
                    let mut hit = false;
                    Arc::make_mut(x).args.iter_mut().for_each(|a| hit |= new(&mut a.default, false));
                    hit
                }
                _ => false,
            };
            if hit {
                self.put_object(Object { kind, ..Object::clone(&o) })?;
            }
        }
        Ok(tables)
    }

    /// Do all values of a column meet a condition of a domain? Without a condition: none is NULL.
    pub fn check_domain(&self, t: &Arc<Table>, col: &str, check: Option<&str>) -> Res<()> {
        let schema = t.schema();
        let Some(ci) = schema.find_col(col) else { return Ok(()) };
        let table = short_name(&schema.name).to_owned();
        let Some(sql) = check else {
            if has_null(t, &[ci]) {
                fail!("23502", "column \"{col}\" of table \"{table}\" contains null values");
            }
            return Ok(());
        };
        let mut probe = schema.cols[ci].clone();
        probe.name = "value".into();
        let (expr, _) = row_expr(self, sql, &TableSchema::new(0, "", vec![probe], None))?;
        let col = col.to_owned();
        each_row(t, move |row| {
            if value(&expr, std::slice::from_ref(&row[ci]))?.as_bool() == Some(false) {
                fail!("23514", "column \"{col}\" of table \"{table}\" contains values that violate the new constraint");
            }
            Ok(())
        })
    }

    // ---- objects

    /// Enter or replace a schema, type, view, sequence or comment.
    pub fn put_object(&self, o: Object) -> Res<()> {
        self.log(Op::SetObject, |out| o.encode(out))?;
        self.enter_object(o);
        self.changed();
        Ok(())
    }

    /// Tell the tables of materialized views whether they have been filled.
    pub fn mark_unfilled(&self) {
        for o in self.objects() {
            if let Kind::View(v) = &o.kind
                && v.materialized
                && let Some(t) = self.table(&o.name).filter(|t| t.schema().unfilled == v.filled)
            {
                self.to_change(t, false).alter(|s| s.unfilled = !v.filled);
            }
        }
    }

    pub fn new_object(&self, name: &str, kind: Kind) -> Object {
        let id = self.tm.next_object.fetch_add(1, Relaxed);
        Object { id, name: name.to_owned(), kind }
    }

    pub fn drop_object(&self, id: u32) -> Res<()> {
        self.log(Op::DropObject, |out| put_u32(out, id))?;
        self.remove_object(id);
        // A comment about it is of no use any more.
        self.drop_comments(&format!("o:{id}:"))?;
        self.changed();
        Ok(())
    }

    /// Drop comments whose place begins with this.
    fn drop_comments(&self, place: &str) -> Res<()> {
        for o in self.objects() {
            if matches!(o.kind, Kind::Comment(_)) && o.name.starts_with(place) {
                self.log(Op::DropObject, |out| put_u32(out, o.id))?;
                self.remove_object(o.id);
            }
        }
        Ok(())
    }

    /// A number for a new condition or foreign key.
    fn new_id(&self) -> u32 {
        self.tm.next_object.fetch_add(1, Relaxed)
    }

    // ---- tables

    pub fn create_table(&self, mut schema: TableSchema) -> Res<Arc<Table>> {
        if self.is_used(&schema.name) {
            fail!("42P07", "relation \"{}\" already exists", short_name(&schema.name));
        }
        schema.id = self.tm.next_table.fetch_add(1, Relaxed);
        schema.pk_col = schema.cols.iter().position(|c| c.is_pk);
        if !schema.is_temp {
            self.log(Op::CreateTable, |o| encode_schema(&schema, o))?;
        }
        let extras = schema.has_extras();
        let t = self.enter_table(Table::new(schema));
        if extras {
            self.log_extras(&t)?;
        }
        self.changed();
        Ok(t)
    }

    /// Foreign keys of other tables that refer to this one.
    pub fn referencing(&self, parent: u32) -> Vec<(Arc<Table>, Foreign)> {
        let of = |t: Arc<Table>| {
            let s = t.schema();
            s.foreign.iter().filter(|f| f.parent == parent).map(|f| (Arc::clone(&t), f.clone())).collect::<Vec<_>>()
        };
        self.tables().into_iter().flat_map(of).collect()
    }

    /// Views that read one of these relations, and those that read such views.
    pub fn views_of(&self, names: &[String]) -> Vec<Arc<Object>> {
        let (mut out, mut known): (Vec<Arc<Object>>, Vec<String>) = (Vec::new(), names.to_vec());
        loop {
            let hit = self.objects().into_iter().find(|o| {
                let Kind::View(v) = &o.kind else { return false };
                v.uses.iter().any(|u| known.contains(u))
                    && !out.iter().any(|x| x.id == o.id)
                    && !known.contains(&o.name)
            });
            let Some(o) = hit else { return out };
            known.push(o.name.clone());
            out.push(o);
        }
    }

    /// Drop tables. Foreign keys and views of others go along with `cascade`, without it they are an error.
    pub fn drop_tables(&self, all: &[Arc<Table>], cascade: bool) -> Res<()> {
        let ids: Vec<u32> = all.iter().map(|t| t.id).collect();
        let names: Vec<String> = all.iter().map(|t| t.schema().name.clone()).collect();
        for t in all {
            for (child, f) in self.referencing(t.id) {
                if ids.contains(&child.id) {
                    continue;
                }
                if !cascade {
                    let (t, c) = (t.schema(), child.schema());
                    let (t, c) = (short_name(&t.name), short_name(&c.name));
                    fail!(
                        "2BP01",
                        "cannot drop table {t} because other objects depend on it: constraint {} on table {c} depends \
                         on table {t}",
                        f.name
                    );
                }
                self.drop_extra(&child, &f.name)?;
            }
        }
        for v in self.views_of(&names) {
            if !cascade {
                let (t, v) = (short_name(&names[0]), short_name(&v.name));
                fail!(
                    "2BP01",
                    "cannot drop table {t} because other objects depend on it: view {v} depends on table {t}"
                );
            }
            self.drop_view(&v)?;
        }
        for t in all {
            self.log_table(t, Op::DropTable, |_| {})?;
            for o in self.objects() {
                let owned = match &o.kind {
                    Kind::Sequence(s) => s.owner.as_ref().is_some_and(|w| w.0 == t.id),
                    Kind::Trigger(x) => x.table == t.id,
                    _ => false,
                };
                if owned || matches!(&o.kind, Kind::View(v) if v.materialized) && o.name == t.schema().name {
                    self.drop_object(o.id)?;
                }
            }
            self.drop_comments(&format!("t:{}:", t.id))?;
            self.remove_table(t);
        }
        self.changed();
        Ok(())
    }

    /// Drop a view; the rows of a materialized one go along.
    pub fn drop_view(&self, v: &Object) -> Res<()> {
        self.drop_object(v.id)?;
        if matches!(&v.kind, Kind::View(x) if x.materialized)
            && let Some(t) = self.table(&v.name)
        {
            self.log_table(&t, Op::DropTable, |_| {})?;
            self.remove_table(&t);
        }
        Ok(())
    }

    pub fn truncate(&self, t: Arc<Table>, restart: bool) -> Res<()> {
        self.log_table(&t, Op::Truncate, |_| {})?;
        let t = self.to_empty(t);
        if restart && t.schema().cols.iter().any(|c| c.is_serial) {
            self.set_serial(&t, 1)?;
        }
        self.changed();
        Ok(())
    }

    /// Add a column. `each` calculates its value for one row after the other; without it all rows get `fill`.
    pub fn add_column(&self, t: Arc<Table>, mut col: ColDef, fill: &Value, each: Option<FromRow>) -> Res<Arc<Table>> {
        let schema = t.schema();
        let name = short_name(&schema.name);
        if schema.cols.iter().any(|c| c.name == col.name) {
            fail!("42701", "column \"{}\" of relation \"{name}\" already exists", col.name);
        }
        if schema.cols.len() >= 1600 {
            fail!("54011", "tables can have at most 1600 columns");
        }
        col.is_unique = false;
        let refuse_null =
            || pg_err("23502", format!("column \"{}\" of relation \"{name}\" contains null values", col.name));
        let t = self.to_change(t, true);
        let special = col.identity.is_some() || col.generated.is_some();
        let Some(each) = each else {
            if !col.nullable && !col.is_serial && fill.is_null() && t.live_rows() > 0 {
                return Err(refuse_null());
            }
            self.log_table(&t, Op::AddColumn, |o| {
                encode_col_def(&col, o);
                encode_value(fill, o);
            })?;
            t.add_column(col, fill, None);
            if special {
                self.log_extras(&t)?;
            }
            self.changed();
            return Ok(t);
        };
        // Every row gets a value of its own. The values follow the definition as changes of the same transaction.
        let mut vals = Vec::new();
        let at = schema.cols.len() as u32;
        self.log_table(&t, Op::AddColumn, |o| {
            encode_col_def(&col, o);
            encode_value(&Value::Null, o);
        })?;
        let mut row = Row::new();
        for si in 0..SHARDS {
            let sh = t.shard(si);
            for (bi, b) in sh.blocks.iter().enumerate() {
                for slot in (0..b.rows()).filter(|s| !b.is_deleted(*s)) {
                    sh.read_current(bi, slot, &mut row);
                    let v = each(&row)?;
                    if v.is_null() && !col.nullable {
                        return Err(refuse_null());
                    }
                    self.log_value(&t, si, crate::shard::local_row(bi, slot), at, &v)?;
                    vals.push(v);
                }
            }
        }
        let mut vals = vals.into_iter();
        t.add_column(col, &Value::Null, Some(&mut || vals.next().unwrap_or_default()));
        if special {
            self.log_extras(&t)?;
        }
        self.changed();
        Ok(t)
    }

    /// The new value of one column of a row, as part of a change of definitions.
    fn log_value(&self, t: &Table, si: usize, row: usize, col: u32, v: &Value) -> Res<()> {
        self.log_table(t, Op::Update, |o| {
            put_u64(o, si as u64);
            put_u64(o, row as u64);
            put_u32(o, 1);
            put_u32(o, col);
            encode_value(v, o);
        })
    }

    pub fn drop_column(&self, t: Arc<Table>, col: &str, cascade: bool) -> Res<()> {
        let schema = t.schema();
        let table = short_name(&schema.name);
        let Some(ci) = schema.find_col(col) else { return Err(missing_column(col, table)) };
        if schema.cols.len() == 1 {
            fail!("0A000", "bloodpg cannot drop the only column of a table");
        }
        let depends = |what: String| {
            pg_err(
                "2BP01",
                format!("cannot drop column {col} of table {table} because other objects depend on it: {what}"),
            )
        };
        let others = self.referencing(t.id);
        for (child, f) in &others {
            if f.to.contains(&ci) && child.id != t.id {
                if !cascade {
                    return Err(depends(format!(
                        "constraint {} on table {}",
                        f.name,
                        short_name(&child.schema().name)
                    )));
                }
                self.drop_extra(child, &f.name)?;
            }
        }
        let uses = |sql: &str| rename_in(sql, &schema.cols[ci].name, "\u{1}").contains('\u{1}');
        for v in self.views_of(std::slice::from_ref(&schema.name)) {
            if matches!(&v.kind, Kind::View(x) if uses(&x.sql)) {
                if !cascade {
                    return Err(depends(format!("view {}", short_name(&v.name))));
                }
                // Those that read it go along, whether they have the column or not.
                for other in self.views_of(std::slice::from_ref(&v.name)) {
                    self.drop_view(&other)?;
                }
                if self.object_by_id(v.id).is_some() {
                    self.drop_view(&v)?;
                }
            }
        }
        let reads = |c: &&ColDef| c.generated.as_ref().is_some_and(|g| g.cols.contains(&ci));
        if let Some(g) = schema.cols.iter().find(reads) {
            if !cascade {
                return Err(depends(format!("column {} of table {table}", g.name)));
            }
            let g = g.name.clone();
            self.drop_column(Arc::clone(&t), &g, cascade)?;
            let Some(t) = self.table_by_id(t.id) else { return Ok(()) };
            return self.drop_column(t, col, cascade);
        }
        let doomed: Vec<String> =
            t.indexes().iter().filter(|ix| ix.reads(ci)).map(|ix| ix.schema.name.clone()).collect();
        doomed.iter().try_for_each(|n| self.drop_index(n))?;
        let Some(t) = self.table_by_id(t.id) else { return Ok(()) };
        let t = self.to_change(t, true);
        let extras = schema.has_extras();
        self.log_table(&t, Op::DropColumn, |o| put_bytes(o, col.as_bytes()))?;
        self.apply_drop_column(&t, col);
        if extras {
            self.log_extras(&t)?;
        }
        // Foreign keys of others count the columns of this table.
        for (child, _) in others {
            let Some(child) = self.table_by_id(child.id) else { continue };
            let child = self.to_change(child, false);
            child.alter(|s| {
                let of = s.foreign.iter_mut().filter(|f| f.parent == t.id).flat_map(|f| f.to.iter_mut());
                if child.id != t.id {
                    of.filter(|c| **c > ci).for_each(|c| *c -= 1);
                }
            });
            self.log_extras(&child)?;
        }
        for o in self.objects() {
            let mine = |w: &(u32, String)| w.0 == t.id && w.1 == col;
            if matches!(&o.kind, Kind::Sequence(s) if s.owner.as_ref().is_some_and(mine)) {
                self.drop_object(o.id)?;
            }
        }
        self.changed();
        Ok(())
    }

    /// Take a column out of a table with everything inside of the table that needs it.
    pub(crate) fn apply_drop_column(&self, t: &Arc<Table>, col: &str) {
        let Some(ci) = t.schema().find_col(col) else { return };
        // Indexes over the column go with it, and so do those whose condition reads it. The others keep following
        // their columns.
        let users = |ix: &&Index| ix.reads(ci);
        let doomed: Vec<String> = t.indexes().iter().filter(users).map(|ix| ix.schema.name.clone()).collect();
        doomed.iter().for_each(|n| {
            self.remove_index(n);
        });
        t.drop_column(ci);
        t.alter(|s| {
            s.checks.retain(|c| !c.cols.contains(&ci));
            let own = s.id;
            s.foreign.retain(|f| !f.cols.contains(&ci) && !(f.parent == own && f.to.contains(&ci)));
            let left = |c: &mut usize| *c -= usize::from(*c > ci);
            for f in &mut s.foreign {
                f.cols.iter_mut().for_each(left);
                if f.parent == own {
                    f.to.iter_mut().for_each(left);
                }
            }
        });
        let mut schema = TableSchema::clone(&t.schema());
        // The texts have not changed, but the positions that they stand for.
        if self.bind_schema(&mut schema).is_ok() {
            t.alter(|s| s.clone_from(&schema));
        }
        for ix in t.indexes_mut().iter_mut() {
            ix.schema.cols.iter_mut().filter(|c| **c > ci && **c < crate::schema::EXPR).for_each(|c| *c -= 1);
            self.refresh_index(ix, &schema);
        }
    }

    /// Bring an index up to date with the definition of its table.
    pub(crate) fn refresh_index(&self, ix: &mut Index, schema: &TableSchema) {
        let all = ix.schema.exprs.iter().map(|sql| row_expr(self, sql, schema)).collect::<Res<Vec<_>>>();
        ix.set_exprs(all.unwrap_or_default());
        let covers = self.condition(&ix.schema, schema);
        ix.refresh(schema, covers);
    }

    /// The condition of a partial index as a test for rows.
    pub(crate) fn condition(
        &self,
        ix: &IndexSchema,
        table: &TableSchema,
    ) -> Option<(crate::table::Covers, Vec<usize>)> {
        if ix.pred.is_empty() { None } else { index_condition(self, &ix.pred, table).ok() }
    }

    pub fn rename_column(&self, t: Arc<Table>, old: &str, new: &str) -> Res<()> {
        let schema = t.schema();
        let Some(ci) = schema.find_col(old) else { fail!("42703", "column \"{old}\" does not exist") };
        if schema.cols.iter().any(|c| c.name == new) {
            fail!("42701", "column \"{new}\" of relation \"{}\" already exists", short_name(&schema.name));
        }
        let old = schema.cols[ci].name.as_str();
        for v in self.views_of(std::slice::from_ref(&schema.name)) {
            if matches!(&v.kind, Kind::View(x) if rename_in(&x.sql, old, new) != x.sql) {
                let v = short_name(&v.name);
                fail!(
                    "0A000",
                    "bloodpg cannot rename column \"{old}\", because view \"{v}\" uses it; drop the view first"
                );
            }
        }
        let t = self.to_change(t, false);
        self.log_table(&t, Op::RenameColumn, |o| {
            put_bytes(o, old.as_bytes());
            put_bytes(o, new.as_bytes());
        })?;
        t.alter(|s| {
            s.keeping_names(|s| new.clone_into(&mut s.cols[ci].name));
            s.checks.iter_mut().for_each(|c| c.sql = rename_in(&c.sql, old, new));
            s.cols.iter_mut().filter_map(|c| c.generated.as_mut()).for_each(|g| g.sql = rename_in(&g.sql, old, new));
        });
        if t.schema().has_extras() {
            self.log_extras(&t)?;
        }
        // Conditions and expressions of indexes are texts as well.
        let named: Vec<IndexSchema> =
            t.indexes().iter().filter(|ix| ix.has_text()).map(|ix| ix.schema.clone()).collect();
        for mut ix in named {
            let before = (ix.pred.clone(), ix.exprs.clone());
            ix.pred = rename_in(&ix.pred, old, new);
            ix.exprs.iter_mut().for_each(|e| *e = rename_in(e, old, new));
            if before == (ix.pred.clone(), ix.exprs.clone()) {
                continue;
            }
            self.log_index(&t, Some(&ix.name), &ix)?;
            let schema = t.schema();
            if let Some(i) = t.indexes_mut().iter_mut().find(|i| i.schema.id == ix.id) {
                (i.schema.pred, i.schema.exprs) = (ix.pred.clone(), ix.exprs.clone());
                self.refresh_index(i, &schema);
            }
        }
        for o in self.objects() {
            if let Kind::Sequence(s) = &o.kind
                && s.owner.as_ref().is_some_and(|w| w.0 == t.id && w.1 == old)
            {
                let (last, called) = s.at();
                let moved = crate::objects::Sequence::new(s.counting, Some((t.id, new.to_owned())));
                moved.set(last, called);
                self.put_object(Object { kind: Kind::Sequence(Arc::new(moved)), ..Object::clone(&o) })?;
            }
        }
        self.changed();
        Ok(())
    }

    pub fn rename_table(&self, t: Arc<Table>, new: &str) -> Res<()> {
        let schema = t.schema();
        if self.is_used(new) {
            fail!("42P07", "relation \"{}\" already exists", short_name(new));
        }
        let t = self.to_change(t, false);
        self.log_table(&t, Op::RenameTable, |o| put_bytes(o, new.as_bytes()))?;
        let (key, serial) =
            (schema.pk_col.map(|_| schema.pkey_name()), schema.serial_col().map(|c| schema.serial_name(c)));
        self.rename(&t, new);
        t.alter(|s| s.set_names(key, serial));
        if t.schema().has_extras() || schema.has_extras() {
            self.log_extras(&t)?;
        }
        self.changed();
        Ok(())
    }

    /// A column with another definition but the same values.
    pub(crate) fn set_column(&self, t: &Arc<Table>, ci: usize, c: ColDef) -> Res<()> {
        self.log_table(t, Op::SetColumn, |o| {
            put_u32(o, ci as u32);
            encode_col_def(&c, o);
        })?;
        let special = c.identity != t.schema().cols[ci].identity
            || c.generated.is_some() != t.schema().cols[ci].generated.is_some();
        t.alter(|s| s.cols[ci] = c);
        if special || t.schema().has_extras() {
            self.log_extras(t)?;
        }
        self.changed();
        Ok(())
    }

    /// Everything about a column but its type and the options of its sequence.
    pub fn alter_column(&self, t: Arc<Table>, col: &str, action: &AlterCol) -> Res<()> {
        let schema = t.schema();
        let table = short_name(&schema.name);
        let Some(ci) = schema.find_col(col) else { return Err(missing_column(col, table)) };
        let mut c = schema.cols[ci].clone();
        let keyed = || c.is_pk || t.indexes().iter().any(|ix| ix.schema.primary && ix.schema.cols.contains(&ci));
        let clear = |c: &mut ColDef| {
            (c.is_serial, c.default) = (false, Value::Null);
            c.default_expr.clear();
        };
        let plain = |c: &ColDef| -> Res<()> {
            if c.identity.is_some() {
                fail!("42601", "column \"{col}\" of relation \"{table}\" is an identity column");
            }
            if c.generated.is_some() {
                fail!("42601", "column \"{col}\" of relation \"{table}\" is a generated column");
            }
            Ok(())
        };
        match action {
            AlterCol::SetNotNull => {
                if c.nullable && has_null(&t, &[ci]) {
                    fail!("23502", "column \"{col}\" of relation \"{table}\" contains null values");
                }
                c.nullable = false;
            }
            AlterCol::DropNotNull => {
                if keyed() {
                    fail!("42P16", "column \"{col}\" is in a primary key");
                }
                if c.identity.is_some() {
                    fail!("42601", "column \"{col}\" of relation \"{table}\" is an identity column");
                }
                c.nullable = true;
            }
            AlterCol::SetSerial => {
                clear(&mut c);
                c.is_serial = true;
            }
            AlterCol::DropDefault => {
                plain(&c)?;
                clear(&mut c);
            }
            AlterCol::SetDefault(v) => {
                plain(&c)?;
                clear(&mut c);
                c.default = v.clone();
            }
            AlterCol::SetDefaultExpr(e) => {
                plain(&c)?;
                clear(&mut c);
                // `nextval` of its own sequence makes it a serial column again.
                let own = TableSchema { serial: String::new(), ..TableSchema::clone(&schema) }.serial_name(ci);
                let calls = crate::parser::parse_expr(e)?;
                if crate::parser::sequence_in_default(&calls).is_some_and(|n| crate::schema::plain_name(&n) == own)
                    && self.object(Space::Relation, &own).is_none()
                {
                    c.is_serial = true;
                } else {
                    c.default_expr.clone_from(e);
                }
            }
            AlterCol::DropIdentity { if_exists } => {
                if c.identity.is_none() {
                    if *if_exists {
                        return Ok(());
                    }
                    fail!("55000", "column \"{col}\" of relation \"{table}\" is not an identity column");
                }
                clear(&mut c);
                c.identity = None;
            }
            AlterCol::DropExpression => c.generated = None,
            AlterCol::SetIdentity { always, .. } => {
                let Some(now) = c.identity else {
                    fail!("55000", "column \"{col}\" of relation \"{table}\" is not an identity column");
                };
                let of = |a| if a { Identity::Always } else { Identity::ByDefault };
                c.identity = Some(always.map_or(now, of));
            }
            AlterCol::AddIdentity { always, .. } => {
                plain(&c)?;
                if c.nullable {
                    fail!(
                        "55000",
                        "column \"{col}\" of relation \"{table}\" must be declared NOT NULL before identity can be added"
                    );
                }
                if c.has_default() {
                    fail!("55000", "column \"{col}\" of relation \"{table}\" already has a default value");
                }
                c.is_serial = true;
                c.identity = Some(if *always { Identity::Always } else { Identity::ByDefault });
            }
            AlterCol::SetType { .. } => fail!("XX000", "a change of type takes another way"),
        }
        let t = self.to_change(t, false);
        self.set_column(&t, ci, c)
    }

    /// A column that counts gets its numbers from a sequence of its own, which this default asks.
    pub fn count_with(&self, t: Arc<Table>, ci: usize, default: &str) -> Res<()> {
        let mut c = t.schema().cols[ci].clone();
        c.is_serial = false;
        default.clone_into(&mut c.default_expr);
        let t = self.to_change(t, false);
        self.set_column(&t, ci, c)
    }

    /// Change the values of a column one by one; `new` has a value only where it differs.
    pub fn relabel(&self, t: Arc<Table>, ci: usize, new: &mut dyn FnMut(&Value) -> Res<Option<Value>>) -> Res<()> {
        let t = self.to_change(t, true);
        let col = t.schema().cols[ci].clone();
        let was_key = t.schema().pk_col == Some(ci);
        if was_key {
            fail!("0A000", "bloodpg cannot rename a value of an enum that is used in the primary key of a table");
        }
        let (mut vals, mut row): (Map<(usize, usize), Value>, Row) = (Map::default(), Row::new());
        for si in 0..SHARDS {
            let sh = t.shard(si);
            for (bi, b) in sh.blocks.iter().enumerate() {
                for slot in (0..b.rows()).filter(|s| !b.is_deleted(*s)) {
                    sh.read_current(bi, slot, &mut row);
                    let at = crate::shard::local_row(bi, slot);
                    let v = match new(&row[ci])? {
                        Some(v) => {
                            self.log_value(&t, si, at, ci as u32, &v)?;
                            v
                        }
                        None => std::mem::take(&mut row[ci]),
                    };
                    vals.insert((si, at), v);
                }
            }
        }
        t.retype_column(ci, col, &vals);
        t.rebuild_indexes();
        self.changed();
        Ok(())
    }

    /// Give a column another type. `convert` makes the new value from a row.
    pub fn retype(&self, t: Arc<Table>, col: &str, mut new: ColDef, convert: Option<FromRow>) -> Res<()> {
        let schema = t.schema();
        let table = short_name(&schema.name);
        let Some(ci) = schema.find_col(col) else { return Err(missing_column(col, table)) };
        let old = &schema.cols[ci];
        if old.generated.is_some() {
            fail!("42601", "column \"{col}\" of relation \"{table}\" is a generated column");
        }
        for v in self.views_of(std::slice::from_ref(&schema.name)) {
            if matches!(&v.kind, Kind::View(x) if rename_in(&x.sql, &old.name, "\u{1}") != x.sql) {
                fail!("0A000", "cannot alter type of a column used by a view or rule");
            }
        }
        new.name.clone_from(&old.name);
        (new.nullable, new.is_pk, new.is_unique) = (old.nullable, old.is_pk, old.is_unique);
        (new.is_serial, new.identity) = (old.is_serial, old.identity);
        (new.default, new.default_expr) = (old.default.clone(), old.default_expr.clone());
        if !new.default.is_null() {
            let v = coerce_col(new.default.clone(), &new).map_err(|_| {
                pg_err("42804", format!("default for column \"{col}\" cannot be cast automatically to its new type"))
            })?;
            new.default = match v {
                v @ (Value::Int(_) | Value::Float(_) | Value::Bool(_)) => v,
                v => Value::Text(v.to_str()),
            };
        }
        let Some(convert) = convert.filter(|_| !keeps_values(old, &new)) else {
            let t = self.to_change(t, false);
            return self.set_column(&t, ci, new);
        };
        if old.is_pk && !is_key_type(new.ty) {
            fail!("0A000", "bloodpg cannot give the primary key \"{col}\" the type {}", new.type_text());
        }
        let was_key = schema.pk_col == Some(ci);
        let t = self.to_change(t, true);
        let mut vals: Map<(usize, usize), Value> = Map::default();
        let mut row = Row::new();
        for si in 0..SHARDS {
            let sh = t.shard(si);
            for (bi, b) in sh.blocks.iter().enumerate() {
                for slot in (0..b.rows()).filter(|s| !b.is_deleted(*s)) {
                    sh.read_current(bi, slot, &mut row);
                    let v = coerce_col(convert(&row)?, &new)?;
                    if v.is_null() && !new.nullable {
                        fail!("23502", "column \"{col}\" of relation \"{table}\" contains null values");
                    }
                    vals.insert((si, crate::shard::local_row(bi, slot)), v);
                }
            }
        }
        if was_key {
            self.log_table(&t, Op::DropPrimaryKey, |_| {})?;
            t.drop_key();
            (new.is_pk, new.is_unique) = (false, false);
        }
        self.log_table(&t, Op::RetypeColumn, |o| {
            put_u32(o, ci as u32);
            encode_col_def(&new, o);
        })?;
        for ((si, row), v) in &vals {
            self.log_value(&t, *si, *row, ci as u32, v)?;
        }
        t.retype_column(ci, new, &vals);
        let mut schema = TableSchema::clone(&t.schema());
        self.bind_schema(&mut schema)?;
        t.alter(|s| s.clone_from(&schema));
        if schema.has_extras() {
            self.log_extras(&t)?;
        }
        for ix in t.indexes_mut().iter_mut() {
            self.refresh_index(ix, &schema);
        }
        t.rebuild_indexes();
        for ix in t.indexes().iter().filter(|ix| ix.schema.unique && ix.schema.cols.contains(&ci)) {
            if ix.has_duplicate(&t) {
                fail!("23505", "could not create unique index \"{}\"", short_name(&ix.schema.name));
            }
        }
        if was_key {
            self.add_primary_key(t, ci, Some(schema.pkey_name()))?;
        }
        self.changed();
        Ok(())
    }

    /// Set the next number of a serial column. The caller is inside of the write gate.
    pub fn set_serial(&self, t: &Table, next: i64) -> Res<()> {
        t.set_serial(next);
        self.log_table(t, Op::SetSerial, |o| put_u64(o, next.max(1) as u64))
    }

    /// The next number of a serial column for nextval(). The caller is inside of the write gate.
    pub fn next_serial(&self, t: &Table) -> Res<i64> {
        let log = |logged: i64| {
            // The order in the WAL is the order of the numbers: whoever gets a later one commits behind this record.
            if t.is_temp {
                Ok(0)
            } else {
                self.log_later(Op::SetSerial, |o| {
                    put_u32(o, t.id);
                    put_u64(o, logged as u64);
                })
            }
        };
        let (n, logged) = t.take_logged_serial(log);
        if n == i64::MAX {
            fail!("2200H", "nextval: reached maximum value of sequence");
        }
        self.wal.settle(logged.transpose()?.unwrap_or(0), Some(true), None)?;
        Ok(n)
    }

    /// The next number of a sequence.
    pub fn next_value(&self, o: &Object, s: &crate::objects::Sequence) -> Res<i64> {
        let log = |far: i64| self.log_place(o.id, far, true);
        let (n, logged) = s.next(short_name(&o.name), log)?;
        self.wal.settle(logged.transpose()?.unwrap_or(0), Some(true), None)?;
        Ok(n)
    }

    pub fn set_value(&self, o: &Object, s: &crate::objects::Sequence, last: i64, called: bool) -> Res<()> {
        let c = &s.counting;
        if !(c.min..=c.max).contains(&last) {
            let name = short_name(&o.name);
            fail!("22003", "setval: value {last} is out of bounds for sequence \"{name}\" ({}..{})", c.min, c.max);
        }
        s.set(last, called);
        let at = self.log_place(o.id, last, called)?;
        self.wal.settle(at, Some(true), None)?;
        Ok(())
    }

    pub(crate) fn log_place(&self, id: u32, last: i64, called: bool) -> Res<u64> {
        self.log_later(Op::SetSequence, |o| {
            put_u32(o, id);
            put_u64(o, last as u64);
            o.push(u8::from(called));
        })
    }

    // ---- conditions and foreign keys

    fn constraint_taken(&self, t: &Table, name: &str) -> bool {
        let s = t.schema();
        s.checks.iter().any(|c| c.name == name)
            || s.foreign.iter().any(|f| f.name == name)
            || t.indexes().iter().any(|ix| ix.schema.unique && short_name(&ix.schema.name) == name)
            || s.pk_col.is_some() && name == short_name(&s.pkey_name())
    }

    /// `base`, or with a number behind it the first name that is free.
    fn free_constraint(&self, t: &Table, base: &str) -> String {
        let cut = |n: &str, room: usize| n.chars().take(63 - room).collect::<String>();
        let first = cut(base, 0);
        if !self.constraint_taken(t, &first) {
            return first;
        }
        (1..)
            .map(|i| format!("{}{i}", cut(base, i.to_string().len())))
            .find(|n| !self.constraint_taken(t, n))
            .unwrap_or(first)
    }

    pub fn add_check(&self, t: Arc<Table>, c: &CheckDef) -> Res<()> {
        let schema = t.schema();
        let (expr, cols) = row_expr(self, &c.sql, &schema)?;
        let table = short_name(&schema.name);
        let name = if !c.name.is_empty() {
            c.name.clone()
        } else {
            let col = match cols.as_slice() {
                _ if !c.col.is_empty() => c.col.as_str(),
                [one] => schema.cols[*one].name.as_str(),
                _ => "",
            };
            let base = if col.is_empty() { format!("{table}_check") } else { format!("{table}_{col}_check") };
            self.free_constraint(&t, &base)
        };
        if self.constraint_taken(&t, &name) {
            fail!("42710", "constraint \"{name}\" for relation \"{table}\" already exists");
        }
        let check = Check { id: self.new_id(), name, sql: c.sql.clone(), valid: !c.trusted, expr, cols };
        if !c.trusted {
            self.check_rows(&t, &check)?;
        }
        let t = self.to_change(t, false);
        t.alter(|s| s.checks.push(check));
        self.log_extras(&t)?;
        self.changed();
        Ok(())
    }

    fn check_rows(&self, t: &Arc<Table>, c: &Check) -> Res<()> {
        let (expr, name, table) = (Arc::clone(&c.expr), c.name.clone(), short_name(&t.schema().name).to_owned());
        each_row(t, move |row| {
            if value(&expr, row)?.as_bool() == Some(false) {
                fail!("23514", "check constraint \"{name}\" of relation \"{table}\" is violated by some row");
            }
            Ok(())
        })
    }

    /// The unique columns of a table that a foreign key can refer to, in the order of `cols`.
    fn unique_over(&self, t: &Table, cols: &[usize]) -> bool {
        let same = |k: &[usize]| k.len() == cols.len() && k.iter().all(|c| cols.contains(c));
        t.schema().pk_col.is_some_and(|c| cols == [c])
            || t.indexes().iter().any(|ix| ix.schema.unique && ix.schema.pred.is_empty() && same(&ix.schema.cols))
    }

    /// The columns of the primary key.
    pub fn primary_key(&self, t: &Table) -> Vec<usize> {
        let of_index = || t.indexes().iter().find(|ix| ix.schema.primary).map(|ix| ix.schema.cols.clone());
        t.schema().pk_col.map(|c| vec![c]).or_else(of_index).unwrap_or_default()
    }

    pub fn add_foreign(&self, t: Arc<Table>, f: &ForeignDef, parent: Arc<Table>) -> Res<()> {
        let schema = t.schema();
        let table = short_name(&schema.name);
        let other = if parent.id == t.id { Arc::clone(&schema) } else { parent.schema() };
        if other.is_temp != schema.is_temp {
            fail!(
                "42P16",
                "constraints on temporary tables may reference only temporary tables, and the other way round"
            );
        }
        let find = |s: &TableSchema, n: &String| {
            s.find_col(n).ok_or_else(|| {
                pg_err("42703", format!("column \"{n}\" referenced in foreign key constraint does not exist"))
            })
        };
        let cols = f.cols.iter().map(|n| find(&schema, n)).collect::<Res<Vec<_>>>()?;
        let to = if f.to.is_empty() {
            let key = self.primary_key(&parent);
            if key.is_empty() {
                fail!("42704", "there is no primary key for referenced table \"{}\"", short_name(&other.name));
            }
            key
        } else {
            f.to.iter().map(|n| find(&other, n)).collect::<Res<Vec<_>>>()?
        };
        if cols.len() != to.len() {
            fail!("42830", "number of referencing and referenced columns for foreign key disagree");
        }
        if !self.unique_over(&parent, &to) {
            fail!(
                "42830",
                "there is no unique constraint matching given keys for referenced table \"{}\"",
                short_name(&other.name)
            );
        }
        let names = || cols.iter().map(|c| schema.cols[*c].name.as_str()).collect::<Vec<_>>().join("_");
        let name = if f.name.is_empty() {
            self.free_constraint(&t, &format!("{table}_{}_fkey", names()))
        } else {
            f.name.clone()
        };
        for (a, b) in cols.iter().zip(&to) {
            let (a, b) = (&schema.cols[*a], &other.cols[*b]);
            let number = |c: &ColDef| c.ty.is_int() || c.ty.is_float() || c.ty == TypeId::Numeric;
            if a.ty != b.ty && !(number(a) && number(b))
                || (a.wire_oid() != b.wire_oid() && (a.user.is_some() || b.user.is_some()))
            {
                fail!(
                    "42804",
                    "foreign key constraint \"{name}\" cannot be implemented: key columns \"{}\" and \"{}\" are of \
                     incompatible types: {} and {}",
                    a.name,
                    b.name,
                    a.type_text(),
                    b.type_text()
                );
            }
        }
        if self.constraint_taken(&t, &name) {
            fail!("42710", "constraint \"{name}\" for relation \"{table}\" already exists");
        }
        let new = Foreign {
            id: self.new_id(),
            name,
            cols,
            parent: parent.id,
            to,
            on_delete: f.on_delete,
            on_update: f.on_update,
            full: f.full,
            deferrable: f.deferrable,
            deferred: f.deferred,
            valid: !f.trusted,
        };
        if !f.trusted {
            self.check_references(&t, &new, &parent)?;
        }
        let t = self.to_change(t, false);
        t.alter(|s| s.foreign.push(new));
        self.log_extras(&t)?;
        self.changed();
        Ok(())
    }

    /// Does every row refer to one that is there?
    fn check_references(&self, t: &Arc<Table>, f: &Foreign, parent: &Arc<Table>) -> Res<()> {
        if t.live_rows() == 0 {
            return Ok(());
        }
        let (schema, other) = (t.schema(), parent.schema());
        let (names, table, to) = (
            f.cols.iter().map(|c| schema.cols[*c].name.clone()).collect::<Vec<_>>().join(", "),
            short_name(&schema.name).to_owned(),
            short_name(&other.name).to_owned(),
        );
        // By the key that divides the rows, or else with all keys at hand.
        let direct = other.pk_col.is_some_and(|c| f.to == [c]);
        let mut keys = crate::keyset::KeySet::default();
        if !direct {
            let found = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let (sink, cols) = (Arc::clone(&found), f.to.clone());
            each_row(parent, move |row| {
                let key: Row = cols.iter().map(|c| row[*c].clone()).collect();
                if !key.iter().any(Value::is_null) {
                    crate::sync::lock(&sink).push(key);
                }
                Ok(())
            })?;
            std::mem::take(&mut *crate::sync::lock(&found)).into_iter().for_each(|k| keys.add(k));
        }
        let (keys, parent, f, fname) = (Arc::new(keys), Arc::clone(parent), f.clone(), f.name.clone());
        each_row(t, move |row| {
            let key: Row = f.cols.iter().map(|c| row[*c].clone()).collect();
            let nulls = key.iter().filter(|v| v.is_null()).count();
            if nulls == key.len() || nulls > 0 && !f.full {
                return Ok(());
            }
            let there = nulls == 0
                && if direct {
                    let whole = match &key[0] {
                        v @ (Value::Int(_) | Value::Text(_)) => v.clone(),
                        v => v.as_dec().and_then(|d| d.to_i64()).map_or(Value::Null, Value::Int),
                    };
                    KeyRef::of(&whole).is_some_and(|k| {
                        let sh = parent.shard(shard_of_key(k));
                        let at = sh.find_key(k).and_then(|r| sh.locate(r));
                        at.is_some_and(|(b, s)| !sh.blocks[b].is_deleted(s))
                    })
                } else {
                    keys.find(&key).is_some()
                };
            if there {
                return Ok(());
            }
            let shown = key.iter().map(Value::to_text).collect::<Vec<_>>().join(", ");
            Err(pg_err(
                "23503",
                format!("insert or update on table \"{table}\" violates foreign key constraint \"{fname}\""),
            )
            .detail(format!("Key ({names})=({shown}) is not present in table \"{to}\".")))
        })
    }

    /// Check what was entered as NOT VALID.
    pub fn validate(&self, t: Arc<Table>, name: &str) -> Res<()> {
        let schema = t.schema();
        if let Some(c) = schema.checks.iter().find(|c| c.name == name) {
            self.check_rows(&t, c)?;
        } else if let Some(f) = schema.foreign.iter().find(|f| f.name == name) {
            let Some(parent) = self.table_by_id(f.parent) else { return Ok(()) };
            self.check_references(&t, f, &parent)?;
        } else {
            fail!("42704", "constraint \"{name}\" of relation \"{}\" does not exist", short_name(&schema.name));
        }
        let t = self.to_change(t, false);
        t.alter(|s| {
            s.checks.iter_mut().filter(|c| c.name == name).for_each(|c| c.valid = true);
            s.foreign.iter_mut().filter(|f| f.name == name).for_each(|f| f.valid = true);
        });
        self.log_extras(&t)?;
        self.changed();
        Ok(())
    }

    /// Remove a condition or foreign key. False: there is none with this name.
    pub fn drop_extra(&self, t: &Arc<Table>, name: &str) -> Res<bool> {
        let s = t.schema();
        if !s.checks.iter().any(|c| c.name == name) && !s.foreign.iter().any(|f| f.name == name) {
            return Ok(false);
        }
        let Some(t) = self.table_by_id(t.id) else { return Ok(false) };
        let t = self.to_change(t, false);
        t.alter(|s| {
            s.checks.retain(|c| c.name != name);
            s.foreign.retain(|f| f.name != name);
        });
        self.log_extras(&t)?;
        self.changed();
        Ok(true)
    }

    // ---- keys and indexes

    /// PRIMARY KEY or UNIQUE. A single integer or text as the primary key divides the rows; everything else is a unique
    /// index.
    pub fn add_key(&self, t: Arc<Table>, k: &KeyDef) -> Res<()> {
        if !k.index.is_empty() {
            return self.adopt_index(t, &k.index, &k.name, k.primary);
        }
        let schema = t.schema();
        let table = schema.name.as_str();
        if let (true, [col]) = (k.primary, k.cols.as_slice()) {
            let Some(ci) = schema.find_col(col) else {
                fail!("42703", "column \"{col}\" named in key does not exist");
            };
            if is_key_type(schema.cols[ci].ty) {
                let name = if k.name.is_empty() { None } else { Some(beside(table, &k.name)) };
                if let Some(n) = name.as_ref().filter(|n| self.is_used(n)) {
                    fail!("42P07", "relation \"{}\" already exists", short_name(n));
                }
                return self.add_primary_key(t, ci, name);
            }
        }
        for c in &k.cols {
            if schema.find_col(c).is_none() {
                fail!("42703", "column \"{c}\" named in key does not exist");
            }
        }
        let name = match (k.name.as_str(), k.primary) {
            ("", true) => format!("{table}_pkey"),
            ("", false) => self.free_name(&format!("{table}_{}_key", k.cols.join("_"))),
            (name, _) => beside(table, name),
        };
        let parts: Vec<IndexPart> =
            k.cols.iter().map(|c| IndexPart { name: c.clone(), ..IndexPart::default() }).collect();
        let kind = IndexKind::BTree;
        let new = NewIndex {
            name: &name,
            table,
            parts: &parts,
            unique: true,
            kind,
            primary: k.primary,
            pred: "",
            plain: false,
        };
        self.create_index(&new)
    }

    /// The name, or with a number behind it the first one that is free.
    pub fn free_name(&self, base: &str) -> String {
        if !self.is_used(base) {
            return base.to_owned();
        }
        (1..).map(|i| format!("{base}{i}")).find(|n| !self.is_used(n)).unwrap_or_default()
    }

    fn has_primary_key(&self, t: &Table) -> bool {
        t.schema().pk_col.is_some() || t.indexes().iter().any(|ix| ix.schema.primary)
    }

    /// `name`: what the key is called if not as usual.
    fn add_primary_key(&self, t: Arc<Table>, ci: usize, name: Option<String>) -> Res<()> {
        let schema = t.schema();
        let (table, col) = (short_name(&schema.name), &schema.cols[ci].name);
        if self.has_primary_key(&t) {
            fail!("42P16", "multiple primary keys for table \"{table}\" are not allowed");
        }
        if has_null(&t, &[ci]) {
            fail!("23502", "column \"{col}\" of relation \"{table}\" contains null values");
        }
        let Some((schema, shards)) = t.divide_by(ci) else {
            fail!("23505", "could not create unique index \"{table}_pkey\"");
        };
        let t = self.to_change(t, true);
        self.log_table(&t, Op::AddPrimaryKey, |o| put_u32(o, ci as u32))?;
        t.set_key(schema, shards);
        if let Some(name) = name {
            let serial = t.schema().serial_col().map(|c| t.schema().serial_name(c));
            t.alter(|s| s.set_names(Some(name), serial));
            if t.schema().has_extras() {
                self.log_extras(&t)?;
            }
        }
        self.changed();
        Ok(())
    }

    /// Is this key needed by foreign keys of others? With `cascade` they go along.
    pub fn release_key(&self, t: &Arc<Table>, cols: &[usize], name: &str, cascade: bool) -> Res<()> {
        for (child, f) in self.referencing(t.id) {
            if f.to.len() == cols.len() && f.to.iter().all(|c| cols.contains(c)) {
                if !cascade {
                    let (t, c) = (t.schema(), child.schema());
                    fail!(
                        "2BP01",
                        "cannot drop constraint {name} on table {} because other objects depend on it: constraint {} on \
                         table {} depends on it",
                        short_name(&t.name),
                        f.name,
                        short_name(&c.name)
                    );
                }
                self.drop_extra(&child, &f.name)?;
            }
        }
        Ok(())
    }

    pub fn drop_constraint(&self, t: Arc<Table>, name: &str, if_exists: bool, cascade: bool) -> Res<()> {
        let schema = t.schema();
        let table = short_name(&schema.name);
        if let Some(c) = schema.pk_col.filter(|_| name == short_name(&schema.pkey_name())) {
            self.release_key(&t, &[c], name, cascade)?;
            let Some(t) = self.table_by_id(t.id) else { return Ok(()) };
            let t = self.to_change(t, true);
            self.log_table(&t, Op::DropPrimaryKey, |_| {})?;
            t.drop_key();
            if !schema.pkey.is_empty() {
                t.alter(|s| s.pkey.clear());
                self.log_extras(&t)?;
            }
            self.changed();
            return Ok(());
        }
        if self.drop_extra(&t, name)? {
            return Ok(());
        }
        let own = t
            .indexes()
            .iter()
            .find(|ix| (ix.schema.primary || ix.schema.is_constraint()) && short_name(&ix.schema.name) == name)
            .map(|ix| ix.schema.clone());
        match own {
            Some(ix) => {
                self.release_key(&t, &ix.cols, name, cascade)?;
                self.drop_index(&ix.name)
            }
            None if if_exists => Ok(()),
            None => fail!("42704", "constraint \"{name}\" of relation \"{table}\" does not exist"),
        }
    }

    pub fn rename_constraint(&self, t: Arc<Table>, old: &str, new: &str) -> Res<()> {
        let schema = t.schema();
        let table = short_name(&schema.name);
        if self.constraint_taken(&t, new) {
            fail!("42710", "constraint \"{new}\" for relation \"{table}\" already exists");
        }
        if schema.checks.iter().any(|c| c.name == old) || schema.foreign.iter().any(|f| f.name == old) {
            let t = self.to_change(t, false);
            t.alter(|s| {
                s.checks.iter_mut().filter(|c| c.name == old).for_each(|c| new.clone_into(&mut c.name));
                s.foreign.iter_mut().filter(|f| f.name == old).for_each(|f| new.clone_into(&mut f.name));
            });
            self.log_extras(&t)?;
            self.changed();
            return Ok(());
        }
        if schema.pk_col.is_some() && old == short_name(&schema.pkey_name()) {
            return self.rename_hidden(t, Some(&beside(&schema.name, new)), None);
        }
        let found = t
            .indexes()
            .iter()
            .find(|ix| ix.schema.unique && short_name(&ix.schema.name) == old)
            .map(|ix| ix.schema.name.clone());
        match found {
            Some(ix) => self.rename_index_to(&ix, &beside(&schema.name, new)),
            None => fail!("42704", "constraint \"{old}\" for table \"{table}\" does not exist"),
        }
    }

    /// Another name for the key that divides the rows, or for the sequence of the serial column.
    pub fn rename_hidden(&self, t: Arc<Table>, key: Option<&str>, serial: Option<&str>) -> Res<()> {
        if let Some(n) = key.or(serial).filter(|n| self.is_used(n)) {
            fail!("42P07", "relation \"{}\" already exists", short_name(n));
        }
        let schema = t.schema();
        let t = self.to_change(t, false);
        let old = (schema.pk_col.map(|_| schema.pkey_name()), schema.serial_col().map(|c| schema.serial_name(c)));
        t.alter(|s| s.set_names(key.map(str::to_owned).or(old.0), serial.map(str::to_owned).or(old.1)));
        self.log_extras(&t)?;
        if let Some(n) = key.or(serial) {
            self.name(Space::Relation, n);
        }
        self.changed();
        Ok(())
    }

    /// The names of the key and the sequence that are part of a table, after it has gone to another schema.
    pub fn set_hidden(&self, t: Arc<Table>, key: Option<String>, serial: Option<String>) -> Res<()> {
        let t = self.to_change(t, false);
        t.alter(|s| s.set_names(key, serial));
        self.log_extras(&t)?;
        self.changed();
        Ok(())
    }

    /// Write down an index; with `old` instead of the one that had this name.
    fn log_index(&self, t: &Table, old: Option<&str>, ix: &IndexSchema) -> Res<()> {
        if t.is_temp {
            return Ok(());
        }
        if let Some(old) = old {
            self.log(Op::DropIndex, |o| put_bytes(o, old.as_bytes()))?;
        }
        let op = if is_simple(ix) { Op::CreateIndex2 } else { Op::CreateIndex3 };
        self.log(op, |o| encode_index(ix, o))
    }

    pub fn create_index(&self, new: &NewIndex) -> Res<()> {
        let t = self.find_table(new.table)?;
        let schema = t.schema();
        let (mut cols, mut exprs) = (Vec::new(), Vec::new());
        for p in new.parts {
            if p.sql.is_empty() {
                let c = schema.find_col(&p.name);
                cols.push(c.ok_or_else(|| pg_err("42703", format!("column \"{}\" does not exist", p.name)))?);
            } else {
                cols.push(crate::schema::EXPR + exprs.len());
                exprs.push(p.sql.clone());
            }
        }
        if self.is_used(new.name) {
            fail!("42P07", "relation \"{}\" already exists", short_name(new.name));
        }
        if new.primary && self.has_primary_key(&t) {
            fail!("42P16", "multiple primary keys for table \"{}\" are not allowed", short_name(new.table));
        }
        if new.primary && has_null(&t, &cols) {
            fail!("23502", "column of relation \"{}\" contains null values", short_name(new.table));
        }
        if (0..SHARDS).any(|si| t.shard(si).blocks.len() * BLOCK_SIZE > MOST_ROWS) {
            fail!("54000", "too many rows for an index");
        }
        let covers = if new.pred.is_empty() { None } else { Some(index_condition(self, new.pred, &schema)?) };
        let meta = IndexSchema {
            id: self.tm.next_index.fetch_add(1, Relaxed),
            name: new.name.to_owned(),
            table_id: t.id,
            table_name: schema.name.clone(),
            cols,
            unique: new.unique,
            kind: new.kind,
            primary: new.primary,
            pred: new.pred.to_owned(),
            exprs,
            plain: new.plain,
            order: if new.parts.iter().all(|p| p.order == 0) {
                Vec::new()
            } else {
                new.parts.iter().map(|p| p.order).collect()
            },
        };
        let parts = meta.exprs.iter().map(|sql| row_expr(self, sql, &schema)).collect::<Res<Vec<_>>>()?;
        let mut ix = Index::new(meta, &schema, covers, parts);
        // Older versions that somebody can still see have to be found as well.
        let history = (0..SHARDS).any(|si| t.shard(si).undo_len() > 0);
        check_exprs(&t, &ix)?;
        t.fill(&mut ix, history);
        if new.unique && ix.has_duplicate(&t) {
            fail!("23505", "could not create unique index \"{}\"", short_name(new.name));
        }
        let t = self.to_change(t, false);
        self.log_index(&t, None, &ix.schema)?;
        if new.primary {
            t.alter(|s| ix.schema.cols.iter().for_each(|c| s.cols[*c].nullable = false));
        }
        self.enter_index(&t, ix);
        self.changed();
        Ok(())
    }

    pub fn drop_index(&self, name: &str) -> Res<()> {
        let Some(t) = self.index_table(name) else {
            fail!("42704", "index \"{}\" does not exist", short_name(name));
        };
        let t = self.to_change(t, false);
        if !t.is_temp {
            self.log(Op::DropIndex, |o| put_bytes(o, name.as_bytes()))?;
        }
        self.remove_index(name);
        if t.schema().broken.is_some() {
            // Perhaps it was this index that could not be understood any more.
            self.bind_kept_table(&t);
        }
        self.changed();
        Ok(())
    }

    pub fn rename_index_to(&self, old: &str, new: &str) -> Res<()> {
        let Some(t) = self.index_table(old) else { fail!("42704", "index \"{}\" does not exist", short_name(old)) };
        if self.is_used(new) {
            fail!("42P07", "relation \"{}\" already exists", short_name(new));
        }
        let t = self.to_change(t, false);
        let found = t.indexes().iter().find(|ix| ix.schema.name == old).map(|ix| ix.schema.clone());
        let Some(ix) = found else { return Ok(()) };
        self.log_index(&t, Some(old), &IndexSchema { name: new.to_owned(), ..ix.clone() })?;
        self.rename_index(&t, old, new, ix.primary);
        self.changed();
        Ok(())
    }

    /// ADD CONSTRAINT .. USING INDEX: the index takes the name of the constraint.
    fn adopt_index(&self, t: Arc<Table>, index: &str, constraint: &str, primary: bool) -> Res<()> {
        let schema = t.schema();
        let table = short_name(&schema.name);
        let index = beside(&schema.name, index);
        let name = if constraint.is_empty() { index.clone() } else { beside(&schema.name, constraint) };
        let found = t.indexes().iter().find(|ix| ix.schema.name == index).map(|ix| ix.schema.clone());
        let Some(mut ix) = found else { fail!("42704", "index \"{}\" does not exist", short_name(&index)) };
        if !ix.unique || !ix.pred.is_empty() || !ix.exprs.is_empty() {
            fail!("42809", "\"{}\" is not a unique index over all rows", short_name(&index));
        }
        if name != index && self.is_used(&name) {
            fail!("42P07", "relation \"{}\" already exists", short_name(&name));
        }
        if primary && self.has_primary_key(&t) {
            fail!("42P16", "multiple primary keys for table \"{table}\" are not allowed");
        }
        if primary && has_null(&t, &ix.cols) {
            fail!("23502", "column of relation \"{table}\" contains null values");
        }
        (ix.name, ix.primary, ix.plain) = (name.clone(), primary, false);
        let t = self.to_change(t, false);
        self.log_index(&t, Some(&index), &ix)?;
        self.rename_index(&t, &index, &name, primary);
        t.indexes_mut().iter_mut().filter(|i| i.schema.id == ix.id).for_each(|i| i.schema.plain = false);
        if primary {
            t.alter(|s| ix.cols.iter().for_each(|c| s.cols[*c].nullable = false));
        }
        self.changed();
        Ok(())
    }

    // ---- recovery

    /// Read what [`encode_extras`] has written into the definition of a table.
    pub(crate) fn apply_extras(&self, t: &Arc<Table>, r: &mut Reader) -> Res<()> {
        let list = |r: &mut Reader| (0..r.u32()?).map(|_| Ok(r.u32()? as usize)).collect::<Res<Vec<_>>>();
        let mut s = TableSchema::clone(&t.schema());
        let nothing = || Arc::new(Expr::Lit(Value::Null));
        s.checks = (0..r.u32()?)
            .map(|_| {
                let (id, name, sql) = (r.u32()?, r.str()?.to_owned(), r.str()?.to_owned());
                Ok(Check { id, name, sql, valid: r.u8()? != 0, expr: nothing(), cols: Vec::new() })
            })
            .collect::<Res<_>>()?;
        s.foreign = (0..r.u32()?)
            .map(|_| {
                let (id, name) = (r.u32()?, r.str()?.to_owned());
                let (cols, parent, to) = (list(r)?, r.u32()?, list(r)?);
                let action = |c| Action::of_letter(c).unwrap_or_default();
                let (on_delete, on_update, flags) = (action(r.u8()?), action(r.u8()?), r.u8()?);
                let flag = |bit: u8| flags >> bit & 1 == 1;
                let (full, deferrable, deferred, valid) = (flag(0), flag(1), flag(2), flag(3));
                Ok(Foreign { id, name, cols, parent, to, on_delete, on_update, full, deferrable, deferred, valid })
            })
            .collect::<Res<_>>()?;
        for c in &mut s.cols {
            (c.identity, c.generated) = (None, None);
        }
        for _ in 0..r.u32()? {
            let (ci, kind, sql) = (r.u32()? as usize, r.u8()?, r.str()?.to_owned());
            if let Some(c) = s.cols.get_mut(ci) {
                c.identity = match kind {
                    1 => Some(Identity::ByDefault),
                    2 => Some(Identity::Always),
                    _ => None,
                };
                c.generated = (!sql.is_empty()).then(|| Generated { sql, expr: nothing(), cols: Vec::new() });
            }
        }
        (s.pkey, s.serial) = (r.str()?.to_owned(), r.str()?.to_owned());
        let most = s.checks.iter().map(|c| c.id).chain(s.foreign.iter().map(|f| f.id)).max().unwrap_or(0);
        self.tm.next_object.fetch_max(most + 1, SeqCst);
        t.alter(|old| *old = s);
        Ok(())
    }
}

/// A name in the same schema as the table.
pub fn beside(table: &str, name: &str) -> String {
    match table.split_once('.') {
        Some((schema, _)) if !name.contains('.') => format!("{schema}.{name}"),
        _ => name.to_owned(),
    }
}

/// Can the expressions of an index be calculated for every row?
fn check_exprs(t: &Arc<Table>, ix: &Index) -> Res<()> {
    if ix.schema.exprs.is_empty() {
        return Ok(());
    }
    let ix = ix.clone();
    each_row(t, move |row| ix.check(row))
}
