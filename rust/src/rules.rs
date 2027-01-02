//! What tables demand of their rows: generated columns, CHECK conditions and foreign keys.
//!
//! Foreign keys are checked for a whole statement at once, or at the end of the transaction. Whoever enters a row that
//! refers to another one locks that one together with others ([`crate::locks::Shares`]). Whoever takes a row away locks
//! it first and then looks for such locks, so that one of the two always sees the other.

use std::sync::Arc;
use std::time::Instant;

use crate::ast::{BinOp, Expr, InSet};
use crate::database::Database;
use crate::dml::{self, Place};
use crate::error::{PgError, Res, pg_err};
use crate::eval::value;
use crate::fail;
use crate::keyset::KeySet;
use crate::names::Params;
use crate::schema::{Action, Foreign, TableSchema, short_name};
use crate::select::Cx;
use crate::session::{Session, now_us};
use crate::shard::{DELETED, KeyRef, LOCKED, View};
use crate::table::{Table, long_row, shard_of_key, short_row};
use crate::txn::Deferred;
use crate::value::{Row, Value, coerce_col};
use crate::zone::in_utc;

/// Foreign keys that refer to each other in a circle can go on for a while, but not forever.
const MOST_NESTED: u32 = 64;

/// Everything that is there, whoever has committed it and when.
fn latest(tx: u64) -> View {
    View { tx, snap: u64::MAX - 1 }
}

fn violates(schema: &TableSchema, name: &str) -> PgError {
    let table = short_name(&schema.name);
    pg_err("23514", format!("new row for relation \"{table}\" violates check constraint \"{name}\""))
        .table(&schema.name)
        .constraint(name)
}

/// Fill in generated columns and check the conditions of a row. `changed`: only these columns are new.
pub fn complete(schema: &TableSchema, row: &mut [Value], changed: Option<&[usize]>) -> Res<()> {
    let matters = |cols: &[usize]| changed.is_none_or(|ch| cols.is_empty() || cols.iter().any(|c| ch.contains(c)));
    for (i, c) in schema.cols.iter().enumerate() {
        if let Some(g) = c.generated.as_ref().filter(|g| matters(&g.cols)) {
            let v = in_utc(|| coerce_col(value(&g.expr, row)?, c))?;
            if v.is_null() && !c.nullable {
                return Err(dml::not_null(schema, i, row));
            }
            row[i] = v;
        }
    }
    for c in &schema.checks {
        // A generated column that has changed is among the changed ones of its row.
        let through = || c.cols.iter().any(|x| schema.cols[*x].generated.is_some());
        if (matters(&c.cols) || through()) && in_utc(|| value(&c.expr, row))?.as_bool() == Some(false) {
            return Err(violates(schema, &c.name).detail(format!("Failing row contains ({}).", shown(row))));
        }
    }
    Ok(())
}

/// The values of a row for a message.
pub fn shown(row: &[Value]) -> String {
    let one = |v: &Value| {
        if v.is_null() {
            return "null".to_owned();
        }
        let s = v.to_text();
        if s.chars().count() > 64 { s.chars().take(64).collect::<String>() + "..." } else { s }
    };
    row.iter().map(one).collect::<Vec<_>>().join(", ")
}

/// The generated columns that follow from these columns.
pub fn generated_from(schema: &TableSchema, changed: &[usize]) -> Vec<usize> {
    let follows =
        |c: &crate::schema::ColDef| c.generated.as_ref().is_some_and(|g| g.cols.iter().any(|x| changed.contains(x)));
    (0..schema.cols.len()).filter(|i| follows(&schema.cols[*i])).collect()
}

/// The foreign keys that a statement has to do with.
#[derive(Default)]
pub struct Watch {
    /// Keys of the table itself whose columns change.
    out: Vec<Foreign>,
    /// Keys of other tables (or the same one) that refer to columns that change.
    into: Vec<(Arc<Table>, Foreign)>,
}

/// Rows that a statement has changed, as far as foreign keys need them.
#[derive(Default)]
pub struct Effects {
    pub new: Vec<Row>,
    /// Where a row was, its old values, and its new ones if it is still there.
    pub gone: Vec<(Place, Row, Option<Row>)>,
}

impl Watch {
    /// `None`: no foreign key has to do with the change. Without `changed` all columns are new; `removes`: rows are
    /// deleted.
    pub fn of(
        db: &Database,
        t: &Table,
        schema: &TableSchema,
        changed: Option<&[usize]>,
        removes: bool,
    ) -> Option<Watch> {
        if !db.has_foreign() {
            return None;
        }
        let touches = |cols: &[usize]| changed.is_none_or(|ch| cols.iter().any(|c| ch.contains(c)));
        let mut w = Watch::default();
        if !removes {
            w.out = schema.foreign.iter().filter(|f| touches(&f.cols)).cloned().collect();
        }
        if removes || changed.is_some() {
            w.into = db.referencing(t.id).into_iter().filter(|(_, f)| removes || touches(&f.to)).collect();
        }
        (!w.out.is_empty() || !w.into.is_empty()).then_some(w)
    }

    /// Are old values of the rows needed?
    pub fn needs_old(&self) -> bool {
        !self.into.is_empty()
    }
}

/// The values of a key, `None` if it refers to nothing.
fn key_of(row: &[Value], cols: &[usize], full: bool) -> Option<Row> {
    let key: Row = cols.iter().map(|c| row[*c].clone()).collect();
    let nulls = key.iter().filter(|v| v.is_null()).count();
    if nulls == 0 || full && nulls < key.len() { Some(key) } else { None }
}

fn names(schema: &TableSchema, cols: &[usize]) -> String {
    cols.iter().map(|c| schema.cols[*c].name.as_str()).collect::<Vec<_>>().join(", ")
}

fn values(key: &[Value]) -> String {
    key.iter().map(Value::to_text).collect::<Vec<_>>().join(", ")
}

/// How the row with a key looks.
enum Found {
    Nowhere,
    At(Place),
    /// Another transaction is about to take it away.
    Busy(u64, Place),
}

/// Look for the row that a key refers to.
fn find(t: &Table, schema: &TableSchema, f: &Foreign, key: &[Value], me: u64) -> Found {
    if key.iter().any(Value::is_null) {
        return Found::Nowhere;
    }
    // Is this the row, and will it stay?
    let look = |at: Place| -> Found {
        let sh = t.shard(at.0);
        let Some((b, slot)) = sh.locate(at.1) else { return Found::Nowhere };
        let flags = sh.blocks[b].flags(slot);
        let mut row = Row::new();
        let same = |row: &Row| f.to.iter().zip(key).all(|(c, v)| row.get(*c).is_some_and(|x| x.same(v)));
        if flags & LOCKED != 0 && sh.blocks[b].owner(slot) != me {
            // What counts is the committed version, and whether the open change keeps its key.
            if sh.sight(b, slot, View { tx: 0, snap: u64::MAX - 1 }) == crate::shard::Sight::Hidden {
                return Found::Nowhere;
            }
            sh.read_row(b, slot, View { tx: 0, snap: u64::MAX - 1 }, &mut row);
            if !same(&row) {
                return Found::Nowhere;
            }
            sh.read_current(b, slot, &mut row);
            if flags & DELETED != 0 || !same(&row) {
                return Found::Busy(sh.blocks[b].owner(slot), at);
            }
            return Found::At(at);
        }
        if flags & DELETED != 0 {
            return Found::Nowhere;
        }
        sh.read_current(b, slot, &mut row);
        if same(&row) { Found::At(at) } else { Found::Nowhere }
    };
    if let (Some(pk), [only]) = (schema.pk_col, f.to.as_slice())
        && pk == *only
    {
        let whole = match &key[0] {
            v @ (Value::Int(_) | Value::Text(_)) => v.clone(),
            v => match v.as_dec().filter(|d| d.trunc(0).compare(d).is_eq()).and_then(|d| d.to_i64()) {
                Some(n) => Value::Int(n),
                None => return Found::Nowhere,
            },
        };
        let Some(k) = KeyRef::of(&whole) else { return Found::Nowhere };
        let si = shard_of_key(k);
        let found = t.shard(si).find_key(k);
        return found.map_or(Found::Nowhere, |r| look((si, r)));
    }
    let list = t.indexes();
    let covers = |ix: &&crate::table::Index| {
        let s = &ix.schema;
        s.unique && s.pred.is_empty() && s.cols.len() == f.to.len() && s.cols.iter().all(|c| f.to.contains(c))
    };
    let Some(ix) = list.iter().find(covers) else { return Found::Nowhere };
    let mut probe = vec![Value::Null; schema.cols.len()];
    for (c, v) in f.to.iter().zip(key) {
        probe[*c] = match coerce_col(v.clone(), &schema.cols[*c]) {
            Ok(v) => v,
            Err(_) => return Found::Nowhere,
        };
    }
    let candidates = ix.candidates(ix.key_of(&probe));
    drop(list);
    let mut busy = Found::Nowhere;
    for c in candidates {
        match look(long_row(c)) {
            Found::Nowhere => {}
            at @ Found::At(_) => return at,
            b @ Found::Busy(..) => busy = b,
        }
    }
    busy
}

/// Different keys in the order in which they came.
fn distinct(keys: impl Iterator<Item = Row>) -> Vec<Row> {
    let (mut set, mut out) = (KeySet::default(), Vec::new());
    for k in keys {
        if set.place(k.clone()) == out.len() {
            out.push(k);
        }
    }
    out
}

fn is_deferred(s: &Session, f: &Foreign) -> bool {
    let said = || s.tx.defer.iter().rev().find(|d| d.0 == f.id).map(|d| d.1);
    f.deferrable && said().or(s.tx.defer_all).unwrap_or(f.deferred)
}

/// The rows with these keys have to be there, and to stay until this transaction ends.
fn refer(s: &mut Session, child: &TableSchema, f: &Foreign, keys: Vec<Row>) -> Res<()> {
    let Some(parent) = s.db.table_by_id(f.parent) else { return Ok(()) };
    let schema = parent.schema();
    let me = s.tx_id();
    for key in keys {
        let since = Instant::now();
        loop {
            match find(&parent, &schema, f, &key, me) {
                Found::Nowhere => {
                    let (table, to) = (short_name(&child.name), short_name(&schema.name));
                    let text =
                        format!("insert or update on table \"{table}\" violates foreign key constraint \"{}\"", f.name);
                    let detail = if key.iter().any(Value::is_null) {
                        "MATCH FULL does not allow mixing of null and nonnull key values.".to_owned()
                    } else {
                        format!("Key ({})=({}) is not present in table \"{to}\".", names(child, &f.cols), values(&key))
                    };
                    return Err(pg_err("23503", text).detail(detail).table(&child.name).constraint(&f.name));
                }
                Found::Busy(tx, at) => wait(s, &parent, tx, at, since)?,
                Found::At(at) => {
                    let row = (parent.id, short_row(at.0, at.1));
                    let new = s.db.shares.take(row, me, false);
                    if new {
                        s.tx.shares.push(row);
                    }
                    // Somebody may have locked it just before.
                    if matches!(find(&parent, &schema, f, &key, me), Found::At(x) if x == at) {
                        break;
                    }
                    if new {
                        s.tx.shares.pop();
                        s.db.shares.release(row, me);
                    }
                }
            }
        }
    }
    Ok(())
}

/// Wait until another transaction is done with a row.
fn wait(s: &mut Session, t: &Table, tx: u64, at: Place, since: Instant) -> Res<()> {
    let held = || {
        let sh = t.shard(at.0);
        sh.locate(at.1).is_some_and(|(b, slot)| {
            let b = &sh.blocks[b];
            b.flags(slot) & LOCKED != 0 && b.owner(slot) == tx
        })
    };
    s.wait_for(tx, since, held)
}

/// The condition that the columns of a row are one of these keys.
fn is_one_of(cols: &[usize], keys: &[Row]) -> Expr {
    if let [key] = keys {
        let each = cols.iter().zip(key).map(|(c, v)| Expr::bin(BinOp::Eq, Expr::Slot(*c), Expr::Lit(v.clone())));
        return crate::parser::balanced(BinOp::And, each.collect());
    }
    let mut set = KeySet::default();
    keys.iter().for_each(|k| set.add(k.clone()));
    let exprs = cols.iter().map(|c| Expr::Slot(*c)).collect();
    Expr::InSet(Box::new(InSet { exprs, set: Arc::new(set), has_null: false, negated: false, exact: true }))
}

fn still_referenced(parent: &TableSchema, child: &TableSchema, f: &Foreign, key: &[Value]) -> PgError {
    let (p, c) = (short_name(&parent.name), short_name(&child.name));
    let text =
        format!("update or delete on table \"{p}\" violates foreign key constraint \"{}\" on table \"{c}\"", f.name);
    let detail = format!("Key ({})=({}) is still referenced from table \"{c}\".", names(parent, &f.to), values(key));
    pg_err("23503", text).detail(detail).table(&child.name).constraint(&f.name)
}

/// One of these keys that a row of the table still refers to.
fn referenced(cx: &mut Cx, child: &Arc<Table>, f: &Foreign, keys: &[Row]) -> Res<Option<Row>> {
    let schema = child.schema();
    let me = cx.s.tx_id();
    let found = dml::candidates(cx, child, &schema, Some(&is_one_of(&f.cols, keys)), latest(me))?;
    let Some(first) = found.first() else { return Ok(None) };
    let (si, local) = long_row(*first);
    let sh = child.shard(si);
    let mut row = Row::new();
    if let Some((b, slot)) = sh.locate(local) {
        sh.read_row(b, slot, latest(me), &mut row);
    }
    Ok(Some(f.cols.iter().map(|c| row.get(*c).cloned().unwrap_or_default()).collect()))
}

/// Keys that no row of the referenced table has any more.
fn without_row(s: &Session, f: &Foreign, keys: Vec<Row>) -> Vec<Row> {
    let Some(parent) = s.db.table_by_id(f.parent) else { return keys };
    let schema = parent.schema();
    keys.into_iter().filter(|k| !matches!(find(&parent, &schema, f, k, s.tx_id()), Found::At(_))).collect()
}

/// The statement is done with the rows of a table: check what the foreign keys say about them, and do what they demand.
pub fn settle(cx: &mut Cx, t: &Arc<Table>, schema: &TableSchema, w: &Watch, e: Effects) -> Res<()> {
    for f in &w.out {
        let new = e.new.iter().chain(e.gone.iter().filter_map(|g| g.2.as_ref()));
        let keys = distinct(new.filter_map(|r| key_of(r, &f.cols, f.full)));
        if keys.is_empty() {
            continue;
        }
        if is_deferred(cx.s, f) {
            cx.s.tx.deferred.push(Deferred { table: t.id, key: f.id, rows: keys, gone: false });
        } else {
            refer(cx.s, schema, f, keys)?;
        }
    }
    if w.into.is_empty() || e.gone.is_empty() {
        return Ok(());
    }
    // Somebody else may just have entered rows that refer to one of these.
    let me = cx.s.tx_id();
    for (at, ..) in &e.gone {
        let row = (t.id, short_row(at.0, at.1));
        let since = Instant::now();
        while let Some(other) = cx.s.db.shares.other(row, me, true) {
            let db = Arc::clone(&cx.s.db);
            cx.s.wait_for(other, since, || db.shares.other(row, me, true) == Some(other))?;
        }
    }
    cx.s.nested += 1;
    let done = if cx.s.nested > MOST_NESTED {
        Err(pg_err("54001", "foreign keys refer to each other too deeply"))
    } else {
        w.into.iter().try_for_each(|(child, f)| follow(cx, schema, child, f, &e))
    };
    cx.s.nested -= 1;
    done
}

/// What happens to the rows that refer to changed ones.
fn follow(cx: &mut Cx, parent: &TableSchema, child: &Arc<Table>, f: &Foreign, e: &Effects) -> Res<()> {
    let child = cx.s.db.table_by_id(child.id).unwrap_or_else(|| Arc::clone(child));
    let schema = child.schema();
    // First those of deleted rows, then those of rows that got another key.
    for deleted in [true, false] {
        let changed = e.gone.iter().filter(|g| g.2.is_none() == deleted).filter_map(|(_, old, new)| {
            let key = key_of(old, &f.to, false)?;
            let same = |new: &Row| f.to.iter().zip(&key).all(|(c, v)| new[*c].same(v));
            if new.as_ref().is_some_and(same) { None } else { Some((key, new.as_ref())) }
        });
        let changed: Vec<(Row, Option<&Row>)> = changed.collect();
        if changed.is_empty() {
            continue;
        }
        let action = if deleted { f.on_delete } else { f.on_update };
        let keys = || distinct(changed.iter().map(|c| c.0.clone()));
        match action {
            Action::Nothing if is_deferred(cx.s, f) => {
                cx.s.tx.deferred.push(Deferred { table: child.id, key: f.id, rows: keys(), gone: true });
            }
            Action::Nothing | Action::Restrict => {
                // With NO ACTION, another row may have taken over the key.
                let left = if action == Action::Nothing { without_row(cx.s, f, keys()) } else { keys() };
                if !left.is_empty()
                    && let Some(key) = referenced(cx, &child, f, &left)?
                {
                    return Err(still_referenced(parent, &schema, f, &key));
                }
            }
            Action::Cascade if deleted => {
                dml::change_rows(cx, &child, is_one_of(&f.cols, &keys()), None)?;
            }
            Action::Cascade => {
                for (key, new) in &changed {
                    let Some(new) = new else { continue };
                    let sets = f.cols.iter().zip(&f.to).map(|(c, to)| (*c, Expr::Lit(new[*to].clone()))).collect();
                    dml::change_rows(cx, &child, is_one_of(&f.cols, std::slice::from_ref(key)), Some(sets))?;
                }
            }
            Action::SetNull => {
                let sets = f.cols.iter().map(|c| (*c, Expr::Lit(Value::Null))).collect();
                dml::change_rows(cx, &child, is_one_of(&f.cols, &keys()), Some(sets))?;
            }
            Action::SetDefault => {
                let sets = f.cols.iter().map(|c| (*c, Expr::Default)).collect();
                dml::change_rows(cx, &child, is_one_of(&f.cols, &keys()), Some(sets))?;
            }
        }
    }
    Ok(())
}

/// Check what was put off. `only`: the keys with these numbers.
pub fn check_deferred(s: &mut Session, only: Option<&[u32]>) -> Res<()> {
    let all = std::mem::take(&mut s.tx.deferred);
    let (now, later): (Vec<Deferred>, Vec<Deferred>) =
        all.into_iter().partition(|d| only.is_none_or(|o| o.contains(&d.key)));
    s.tx.deferred = later;
    let params = Params { now: if s.tx.active { s.tx.start_us } else { now_us() }, ..Params::of(s) };
    let pin = s.pin();
    let r = now.into_iter().try_for_each(|d| check_one(&mut Cx { s, params: &params }, d));
    s.unpin(pin);
    r
}

fn check_one(cx: &mut Cx, d: Deferred) -> Res<()> {
    let Some(child) = cx.s.db.table_by_id(d.table) else { return Ok(()) };
    let schema = child.schema();
    let Some(f) = schema.foreign.iter().find(|f| f.id == d.key).cloned() else { return Ok(()) };
    let left = without_row(cx.s, &f, d.rows.clone());
    if d.gone {
        if left.is_empty() {
            return Ok(());
        }
        let Some(key) = referenced(cx, &child, &f, &left)? else { return Ok(()) };
        let parent = cx.s.db.table_by_id(f.parent).map(|p| p.schema()).unwrap_or_default();
        return Err(still_referenced(&parent, &schema, &f, &key));
    }
    // Rows that are not there any more, or refer to something else by now, do not matter.
    let mut keys: Vec<Row> = d.rows;
    if !left.is_empty() {
        let mut missing = Vec::new();
        for k in left {
            if !k.iter().any(Value::is_null) && referenced(cx, &child, &f, std::slice::from_ref(&k))?.is_none() {
                missing.push(k);
            }
        }
        keys.retain(|k| !missing.iter().any(|m| m.iter().zip(k).all(|(a, b)| a.same(b))));
    }
    refer(cx.s, &schema, &f, keys)
}

/// Everything that has to happen before a transaction can commit.
pub fn before_commit(s: &mut Session) -> Res<()> {
    check_deferred(s, None)?;
    for (name, drops) in s.on_commit.clone() {
        let Some(t) = s.db.table(&name) else { continue };
        if drops {
            s.fork();
            s.db.drop_tables(&[t], true)?;
            s.on_commit.retain(|c| c.0 != name);
        } else if t.estimate() > 0 || t.live_rows() > 0 {
            s.fork();
            s.db.truncate(t, false)?;
        }
        s.note_definitions();
    }
    Ok(())
}

/// SET CONSTRAINTS
pub fn set_constraints(s: &mut Session, names: &[String], deferred: bool) -> Res<()> {
    let mut ids = Vec::new();
    for n in names {
        let plain = short_name(n);
        let before = ids.len();
        for t in s.db.tables() {
            for f in t.schema().foreign.iter().filter(|f| f.name == plain) {
                if !f.deferrable {
                    fail!("42809", "constraint \"{plain}\" is not deferrable");
                }
                ids.push(f.id);
            }
        }
        if ids.len() == before {
            fail!("42704", "constraint \"{plain}\" does not exist");
        }
    }
    if names.is_empty() {
        s.tx.defer_all = Some(deferred);
        s.tx.defer.clear();
    } else {
        s.tx.defer.extend(ids.iter().map(|id| (*id, deferred)));
    }
    if deferred { Ok(()) } else { check_deferred(s, (!names.is_empty()).then_some(&ids)) }
}
