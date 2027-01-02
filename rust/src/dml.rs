//! INSERT, UPDATE and DELETE.
//!
//! A change is planned without holding any lock: the row is read, and the expressions are calculated. Then it is carried
//! out if the row is still as it was, otherwise it is planned again.

use std::sync::Arc;
use std::time::Instant;

use crate::ast::{
    Change, ConflictTarget, Expr, Insert, InsertSource, Join, JoinKind, Locking, OnConflict, SelectItem, SelectStmt,
    TableRef, Wait,
};
use crate::bulk;
use crate::codec::{encode_value, put_u32, put_u64};
use crate::error::{PgError, Res, pg_err};
use crate::eval::{holds, value};
use crate::exec::QueryResult;
use crate::expand;
use crate::fail;
use crate::hash::Set;
use crate::keyset::KeySet;
use crate::names::{Name, Names, OutCol, Outer, Scope, condition, expr_type, label, needs_session, row_expr};
use crate::objects::{Event, Timing};
use crate::parser::{self, parse_expr};
use crate::persist::join_place;
use crate::rules::{self, Effects, Watch};
use crate::scanplan::{ScanPlan, split_and};
use crate::schema::{Identity, IsolationLevel, TableSchema, short_name};
use crate::select::{self, Ask, Cx, eval_live, prepare};
use crate::session::{Session, next_shard};
use crate::shard::{BLOCK_SIZE, DELETED, KeyRef, LOCKED, Sight, View};
use crate::sink::Sink;
use crate::table::{Index, MOST_ROWS, Table, long_row, shard_of_key, short_row};
use crate::table_scan::Scan;
use crate::trigger::{Change as Changed, Firing};
use crate::value::{Row, Value, coerce_col};
use crate::wal::{Op, push_record};

/// Where a row is: its shard and its position there.
pub type Place = (usize, usize);

/// Name of the column with the place of a row, as an integer.
pub const CTID: &str = "ctid";

pub fn not_null(schema: &TableSchema, col: usize, row: &[Value]) -> PgError {
    let (name, table) = (&schema.cols[col].name, short_name(&schema.name));
    let text = format!("null value in column \"{name}\" of relation \"{table}\" violates not-null constraint");
    let detail = format!("Failing row contains ({}).", rules::shown(row));
    pg_err("23502", text).detail(detail).table(&schema.name).column(name)
}

/// A row with the same key is there already. `key` is as in `(a, b)=(1, 2)`.
pub fn duplicate(schema: &TableSchema, name: &str, key: &str) -> PgError {
    let name = short_name(name);
    pg_err("23505", format!("duplicate key value violates unique constraint \"{name}\""))
        .detail(format!("Key {key} already exists."))
        .table(&schema.name)
        .constraint(name)
}

/// What a column gets if no value is given.
pub enum Default {
    Serial,
    Value(Value),
    /// Calculated for every row.
    Live(Expr),
}

/// The defaults of all columns for one statement.
pub fn defaults(cx: &mut Cx, schema: &TableSchema) -> Res<Vec<Default>> {
    let none = Outer::default();
    let scope = Scope { names: Names::default(), lenient: false, outer: &none, params: cx.params };
    let of = |c: &crate::schema::ColDef| {
        if c.is_serial {
            return Ok(Default::Serial);
        }
        let sql = c.live_default();
        if sql.is_empty() {
            return Ok(Default::Value(coerce_col(c.default.clone(), c)?));
        }
        let mut e = parse_expr(sql)?;
        expand::expr(&cx.s.db, &mut e)?;
        let e = scope.bind(&e)?;
        Ok(if needs_session(&e) { Default::Live(e) } else { Default::Value(coerce_col(value(&e, &[])?, c)?) })
    };
    schema.cols.iter().map(of).collect()
}

/// The default of a column for a new row.
pub fn default_value(cx: &mut Cx, t: &Table, schema: &TableSchema, col: usize, d: &Default) -> Res<Value> {
    match d {
        Default::Serial => {
            let n = t.take_serial();
            cx.s.drew(t.id, n);
            Ok(Value::Int(n))
        }
        Default::Value(v) => Ok(v.clone()),
        Default::Live(e) => {
            let none = Outer::default();
            let scope = Scope { names: Names::default(), lenient: false, outer: &none, params: cx.params };
            coerce_col(eval_live(cx, &scope, e, &[])?, &schema.cols[col])
        }
    }
}

// ---- one row

/// What came of an attempt to insert a row.
pub enum Inserted {
    At(Place),
    /// A row with the same key is there already.
    Duplicate(Place, Clash),
}

/// The key that a row has in common with another one: the one that divides the rows, or that of the index with this
/// number. ON CONFLICT does not ask for the error, and making it takes longer than the rest.
#[derive(Clone, Copy, Debug)]
pub enum Clash {
    Primary,
    Index(u32),
}

impl Clash {
    pub fn error(self, t: &Table, schema: &TableSchema, row: &[Value]) -> PgError {
        let list = t.indexes();
        match self {
            Clash::Index(id) if let Some(ix) = list.iter().find(|ix| ix.schema.id == id) => {
                duplicate(schema, &ix.schema.name, &ix.shown_key(schema, row))
            }
            _ => {
                let c = schema.pk_col.unwrap_or(0);
                let key = format!("({})=({})", schema.cols[c].name, row[c].to_str());
                duplicate(schema, &schema.pkey_name(), &key)
            }
        }
    }
}

/// Insert a row in the open transaction. The caller is inside of the write gate.
pub fn insert_row(s: &mut Session, t: &Arc<Table>, schema: &TableSchema, row: &[Value]) -> Res<Inserted> {
    if let Some(c) = schema.cols.iter().zip(row).position(|(c, v)| !c.nullable && v.is_null()) {
        return Err(not_null(schema, c, row));
    }
    let me = s.tx.id;
    let si = next_shard(t, schema, row);
    let key = schema.pk_col.and_then(|c| KeyRef::of(&row[c]));
    let mut since = None;
    let local = loop {
        let mut sh = t.shard_mut(si);
        if let Some(old) = key.and_then(|k| sh.find_key(k))
            && let Some((b, slot)) = sh.locate(old)
        {
            let f = sh.blocks[b].flags(slot);
            if f & LOCKED != 0 && sh.blocks[b].owner(slot) != me {
                drop(sh);
                s.wait_for_row(t, si, old, &mut since)?;
                continue;
            }
            if f & DELETED == 0 {
                return Ok(Inserted::Duplicate((si, old), Clash::Primary));
            }
        }
        if sh.blocks.len() * BLOCK_SIZE > MOST_ROWS {
            fail!("54000", "table \"{}\" has too many rows", schema.name);
        }
        break sh.insert(schema, row, me, 0);
    };
    let (mark, ranges, wal) = (s.tx.touched.len(), s.tx.ranges.len(), s.tx.wal.len());
    s.touch(t, si, local, 0);
    t.count(1);
    if !schema.is_temp {
        push_record(&mut s.tx.wal, me, Op::InsertAt, |o| {
            put_u32(o, t.id);
            put_u64(o, join_place(si, local));
            put_u32(o, row.len() as u32);
            row.iter().for_each(|v| encode_value(v, o));
        });
    }
    if t.has_indexes()
        && let Some(r) = index_row(s, t, (si, local), row, None).transpose()
    {
        let db = Arc::clone(&s.db);
        s.undo_to(mark, ranges, &db);
        s.tx.wal.truncate(wal);
        return r.map(|(at, clash)| Inserted::Duplicate(at, clash));
    }
    Ok(Inserted::At((si, local)))
}

/// Who has the key of a row in a unique index?
pub enum Holder {
    Nobody,
    Row(Place),
    /// That depends on the transaction that is changing this row.
    Open(Place),
}

/// Look for a row other than `own` with the key of `row`.
pub fn holder(t: &Table, ix: &Index, own: Option<Place>, row: &[Value], me: u64) -> Holder {
    let own = own.map(|(si, r)| short_row(si, r));
    let mut other = Row::new();
    for c in ix.candidates(ix.key_of(row)) {
        if Some(c) == own {
            continue;
        }
        let at = long_row(c);
        let sh = t.shard(at.0);
        let Some((b, slot)) = sh.locate(at.1) else { continue };
        let f = sh.blocks[b].flags(slot);
        let foreign = f & LOCKED != 0 && sh.blocks[b].owner(slot) != me;
        if !foreign && f & DELETED != 0 {
            continue;
        }
        sh.read_current(b, slot, &mut other);
        let mut same = ix.same_key(row, &other) && ix.covers(&other);
        if foreign && !same {
            // The committed version can come back if the transaction that changed it fails.
            sh.read_row(b, slot, View { tx: 0, snap: u64::MAX - 1 }, &mut other);
            same = ix.same_key(row, &other) && ix.covers(&other);
        }
        if same {
            return if foreign { Holder::Open(at) } else { Holder::Row(at) };
        }
    }
    Holder::Nobody
}

/// Does a change of these columns matter to the keys of an index? `None`: all columns are new.
fn affects(ix: &Index, changed: Option<&[usize]>) -> bool {
    changed.is_none_or(|ch| ix.key_reads().iter().any(|c| ch.contains(c)))
}

/// Check that a new version of a row is unique, and enter it into the indexes. Returns the row that has its key already.
fn index_row(
    s: &mut Session,
    t: &Arc<Table>,
    at: Place,
    row: &[Value],
    changed: Option<&[usize]>,
) -> Res<Option<(Place, Clash)>> {
    let me = s.tx.id;
    let mut since = None;
    loop {
        let open = {
            let mut list = t.indexes_mut();
            list.iter().filter(|ix| affects(ix, changed)).try_for_each(|ix| ix.check(row))?;
            let held = list.iter().filter(|ix| ix.schema.unique).find_map(|ix| {
                let reads = |ch: &[usize]| ix.pred_cols.iter().any(|c| ch.contains(c));
                if !affects(ix, changed) && !changed.is_some_and(reads) || ix.has_null(row) || !ix.covers(row) {
                    return None;
                }
                match holder(t, ix, Some(at), row, me) {
                    Holder::Nobody => None,
                    Holder::Row(r) => Some(Err((r, Clash::Index(ix.schema.id)))),
                    Holder::Open(r) => Some(Ok(r)),
                }
            });
            match held {
                Some(Err(d)) => return Ok(Some(d)),
                Some(Ok(r)) => r,
                None => {
                    for ix in list.iter_mut().filter(|ix| affects(ix, changed)) {
                        let key = ix.key_of(row);
                        t.index_row(ix, key, at.0, at.1);
                    }
                    return Ok(None);
                }
            }
        };
        s.wait_for_row(t, open.0, open.1, &mut since)?;
    }
}

/// The state of a row when a change of it was planned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Seen {
    time: u64,
    undo: usize,
    flags: u8,
}

/// A planned change of a row.
struct Plan {
    at: Place,
    seen: Seen,
    old: Row,
    new: Row,
}

/// A change that is the same for all rows.
struct Changer<'a> {
    t: &'a Arc<Table>,
    schema: &'a Arc<TableSchema>,
    filter: Option<Expr>,
    /// Columns that get a new value, and how it is calculated. `None` for DELETE.
    sets: Option<Vec<(usize, Expr)>>,
    defaults: Vec<Default>,
    /// Columns that change: those of `sets`, and generated ones that follow from them.
    changed: Vec<usize>,
    /// New rows have conditions to meet, or generated columns.
    rules: bool,
    /// Foreign keys that have to do with the change.
    watch: Option<Watch>,
    /// The rows come out of a join that has tested the condition.
    joined: bool,
    firing: Option<Firing>,
}

impl<'a> Changer<'a> {
    fn new(
        cx: &mut Cx,
        t: &'a Arc<Table>,
        schema: &'a Arc<TableSchema>,
        filter: Option<Expr>,
        sets: Option<Vec<(usize, Expr)>>,
    ) -> Res<Changer<'a>> {
        let mut changed: Vec<usize> = sets.iter().flatten().map(|s| s.0).collect();
        changed.extend(rules::generated_from(schema, &changed));
        let defaults = if sets.iter().flatten().any(|s| matches!(s.1, Expr::Default)) {
            defaults(cx, schema)?
        } else {
            Vec::new()
        };
        let event = if sets.is_some() { Event::Update } else { Event::Delete };
        let firing = Firing::of(cx.s, schema, event, sets.is_some().then_some(changed.as_slice()))?;
        if firing.as_ref().is_some_and(Firing::before_rows) && sets.is_some() {
            // The function can give any column another value.
            changed = (0..schema.cols.len()).collect();
        }
        let some = sets.is_some().then_some(changed.as_slice());
        let watch = if cx.s.settings.replica { None } else { Watch::of(&cx.s.db, t, schema, some, sets.is_none()) };
        let follows = |c: &usize| schema.cols[*c].generated.is_some();
        let rules = sets.is_some() && (!schema.checks.is_empty() || changed.iter().any(follows));
        Ok(Changer { t, schema, filter, sets, defaults, changed, rules, watch, joined: false, firing })
    }

    /// Does anybody want to know which rows have changed, and how?
    fn is_watched(&self) -> bool {
        self.watch.is_some() || self.firing.as_ref().is_some_and(Firing::after_rows)
    }

    /// The rows are changed: foreign keys are checked, and triggers called.
    fn settle(&self, cx: &mut Cx, effects: Effects) -> Res<()> {
        let changes: Vec<Changed> = match &self.firing {
            Some(f) if f.after_rows() => {
                effects.gone.iter().map(|(_, old, new)| (Some(old.clone()), new.clone())).collect()
            }
            _ => Vec::new(),
        };
        if let Some(w) = &self.watch {
            rules::settle(cx, self.t, self.schema, w, effects)?;
        }
        match &self.firing {
            Some(f) => f.after(cx, &changes),
            None => Ok(()),
        }
    }

    /// Read a row, test the condition, and calculate the new values. `None`: the row is not meant.
    fn plan(&self, cx: &mut Cx, scope: &Scope, at: Place, more: &[Value]) -> Res<Option<Plan>> {
        let repeatable = cx.s.tx.isolation != IsolationLevel::ReadCommitted;
        let me = cx.s.tx.id;
        let mut since = None;
        let (mut old, mut newer) = (Row::new(), false);
        let seen = loop {
            let sh = self.t.shard(at.0);
            let Some((b, slot)) = sh.locate(at.1) else { return Ok(None) };
            let block = &sh.blocks[b];
            let f = block.flags(slot);
            let foreign = f & LOCKED != 0 && block.owner(slot) != me;
            if repeatable {
                // Work on the snapshot. A later change of a row that is meant is a conflict.
                let view = cx.s.view();
                if sh.sight(b, slot, view) == Sight::Hidden {
                    return Ok(None);
                }
                sh.read_row(b, slot, view, &mut old);
                newer = foreign || f & LOCKED == 0 && block.time(slot) > view.snap;
            } else if foreign {
                drop(sh);
                cx.s.wait_for_row(self.t, at.0, at.1, &mut since)?;
                continue;
            } else if f & DELETED != 0 {
                return Ok(None);
            } else {
                sh.read_current(b, slot, &mut old);
            }
            break Seen { time: block.time(slot), undo: block.undo(slot), flags: f };
        };
        cx.s.depend_on(seen.time);
        let keep;
        let row: &[Value] = if more.is_empty() {
            &old
        } else {
            keep = [old.as_slice(), more].concat();
            &keep
        };
        // Rows that came out of a join have met the condition, unless they have changed since.
        let known = self.joined && seen.flags & LOCKED == 0 && seen.time <= cx.s.view().snap;
        if let Some(f) = self.filter.as_ref().filter(|_| !known)
            && eval_live(cx, scope, f, row)?.as_bool() != Some(true)
        {
            return Ok(None);
        }
        if newer {
            fail!("40001", "could not serialize access due to concurrent update");
        }
        let mut new = Row::new();
        if let Some(sets) = &self.sets {
            let mut vals = Row::with_capacity(sets.len());
            for (c, e) in sets {
                // All assignments see the old row.
                let v = match e {
                    Expr::Default => default_value(cx, self.t, self.schema, *c, &self.defaults[*c])?,
                    e => coerce_col(eval_live(cx, scope, e, row)?, &self.schema.cols[*c])?,
                };
                vals.push(v);
            }
            new.clone_from(&old);
            sets.iter().zip(vals).for_each(|((c, _), v)| new[*c] = v);
            for (c, _) in sets.iter().filter(|(c, _)| self.schema.cols[*c].is_serial) {
                if let Value::Int(n) = new[*c] {
                    self.t.skip_serial(n);
                }
            }
            if let Some(f) = self.firing.as_ref().filter(|f| f.before_rows()) {
                match f.before(cx, Some(&old), Some(new))? {
                    Some(row) => new = row,
                    None => return Ok(None),
                }
                if let Some(c) = (0..new.len()).find(|c| new[*c].is_null() && !self.schema.cols[*c].nullable) {
                    return Err(not_null(self.schema, c, &new));
                }
            }
            if let Some((c, _)) = sets.iter().find(|(c, _)| new[*c].is_null() && !self.schema.cols[*c].nullable) {
                return Err(not_null(self.schema, *c, &new));
            }
            if self.rules {
                rules::complete(self.schema, &mut new, Some(&self.changed))?;
            }
        } else if let Some(f) = self.firing.as_ref().filter(|f| f.before_rows())
            && f.before(cx, Some(&old), None)?.is_none()
        {
            return Ok(None);
        }
        Ok(Some(Plan { at, seen, old, new }))
    }

    /// Carry a planned change out. False: the row has changed since, plan it again.
    fn apply(&self, s: &mut Session, p: &Plan) -> Res<bool> {
        let g = s.gate();
        let r = self.apply_gated(s, p);
        s.ungate(g);
        r
    }

    fn apply_gated(&self, s: &mut Session, p: &Plan) -> Res<bool> {
        let (t, schema, me) = (self.t, self.schema, s.tx.id);
        let (si, local) = p.at;
        // A new key moves the row to another shard: that is a deletion and an insertion.
        let moves = self.sets.is_some() && schema.pk_col.is_some_and(|c| !p.old[c].same(&p.new[c]));
        let changed = &self.changed;
        {
            let mut sh = t.shard_mut(si);
            let Some((b, slot)) = sh.locate(local) else { return Ok(false) };
            let block = &sh.blocks[b];
            if (Seen { time: block.time(slot), undo: block.undo(slot), flags: block.flags(slot) }) != p.seen {
                return Ok(false);
            }
            if self.sets.is_none() || moves {
                sh.delete(schema, local, me, 0);
            } else {
                if let Some(c) = changed.iter().find(|c| !sh.can_update(local, **c, &p.new[**c])) {
                    fail!("54000", "no room for another text in column \"{}\"", schema.cols[*c].name);
                }
                changed.iter().for_each(|c| sh.update(local, *c, &p.new[*c], me, 0));
            }
        }
        s.touch(t, si, local, p.seen.undo);
        if self.sets.is_none() || moves {
            log_delete(s, t, p.at);
        } else {
            log_update(s, t, p.at, changed, |i| &p.new[changed[i]]);
        }
        if moves {
            return match insert_row(s, t, schema, &p.new)? {
                Inserted::At(_) => Ok(true),
                Inserted::Duplicate(_, clash) => Err(clash.error(t, schema, &p.new)),
            };
        }
        if self.sets.is_some()
            && t.has_indexes()
            && let Some((_, clash)) = index_row(s, t, p.at, &p.new, Some(changed))?
        {
            return Err(clash.error(t, schema, &p.new));
        }
        Ok(true)
    }

    /// Change a row, however often that takes. Returns its old and new values, or `None` if it is not meant.
    fn change(&self, cx: &mut Cx, scope: &Scope, at: Place, more: &[Value], first: Option<Plan>) -> Res<Option<Plan>> {
        let mut plan = first;
        // A trigger is only called once for a row: so the row has to stay as it is from then on.
        let once = self.firing.as_ref().is_some_and(Firing::before_rows);
        if once && matches!(lock_row(cx.s, self.t, at, Wait::Block)?, Taken::No) {
            return Ok(None);
        }
        loop {
            let p = match plan.take() {
                Some(p) => p,
                None => match self.plan(cx, scope, at, more)? {
                    Some(p) => p,
                    None => return Ok(None),
                },
            };
            if self.apply(cx.s, &p)? {
                return Ok(Some(p));
            }
            if once {
                return Err(pg_err(
                    "27000",
                    "tuple to be updated was already modified by an operation triggered by the current command",
                )
                .hint(
                    "Consider using an AFTER trigger instead of a BEFORE trigger to propagate changes to other rows.",
                ));
            }
            cx.s.cell.check()?;
        }
    }

    /// Can rows be changed many at a time? Not if indexes have to follow or the session is needed.
    fn is_plain(&self) -> bool {
        if self.firing.as_ref().is_some_and(|f| f.before_rows() || f.after_rows()) {
            return false;
        }
        let live = |e: &Expr| matches!(e, Expr::Default) || needs_session(e);
        if self.filter.as_ref().is_some_and(live) || self.sets.iter().flatten().any(|s| live(&s.1)) {
            return false;
        }
        if self.sets.is_none() {
            return true;
        }
        if self.changed.iter().any(|c| self.schema.cols[*c].is_serial) {
            return false;
        }
        let reads = |ix: &Index| self.changed.iter().any(|c| ix.reads(*c));
        !self.schema.pk_col.is_some_and(|c| self.changed.contains(&c)) && !self.t.indexes().iter().any(reads)
    }

    /// Change rows of one shard, up to the first one that another transaction holds. Returns how many were changed, and
    /// with how many that took. Rows are locked in their order, so that two statements never wait for each other.
    fn change_many(&self, s: &mut Session, si: usize, rows: &[u32], effects: &mut Effects) -> Res<(usize, usize)> {
        let (t, schema, me) = (self.t, self.schema, s.tx.id);
        let sets = self.sets.as_deref().unwrap_or_default();
        let (changed, width) = (&self.changed, self.changed.len());
        let (watched, whole) = (self.watch.is_some(), self.rules || self.watch.is_some());
        let mut seen_rows: Vec<(Row, Option<Row>)> = Vec::new();
        let repeatable = s.tx.isolation != IsolationLevel::ReadCommitted;
        let view = s.view();
        let (mut plans, mut vals): (Vec<(usize, Seen)>, Row) = (Vec::with_capacity(rows.len()), Row::new());
        let mut end = rows.len();
        {
            let sh = t.shard(si);
            let mut row = Row::new();
            for (i, id) in rows.iter().enumerate() {
                let local = long_row(*id).1;
                let Some((b, slot)) = sh.locate(local) else { continue };
                let block = &sh.blocks[b];
                let f = block.flags(slot);
                let seen = Seen { time: block.time(slot), undo: block.undo(slot), flags: f };
                let held = f & LOCKED != 0 && block.owner(slot) != me;
                if held || repeatable && f & LOCKED == 0 && seen.time > view.snap {
                    end = i;
                    break;
                }
                if f & DELETED != 0 || repeatable && sh.sight(b, slot, view) == Sight::Hidden {
                    continue;
                }
                // The scan has tested the version of the snapshot; only a newer one has to be tested again.
                let newer = seen.time > view.snap;
                if !sets.is_empty() || newer || watched {
                    sh.read_current(b, slot, &mut row);
                }
                if newer
                    && let Some(c) = &self.filter
                    && !holds(c, &row)?
                {
                    continue;
                }
                let first = vals.len();
                for (c, e) in sets {
                    vals.push(coerce_col(value(e, &row)?, &schema.cols[*c])?);
                }
                let null = sets.iter().zip(&vals[first..]).any(|((c, _), v)| v.is_null() && !schema.cols[*c].nullable);
                if null || whole && !sets.is_empty() {
                    let mut new = row.clone();
                    sets.iter().zip(&vals[first..]).for_each(|((c, _), v)| new[*c] = v.clone());
                    if let Some((c, _)) = sets.iter().find(|(c, _)| new[*c].is_null() && !schema.cols[*c].nullable) {
                        return Err(not_null(schema, *c, &new));
                    }
                    if self.rules {
                        rules::complete(schema, &mut new, Some(changed))?;
                        vals.truncate(first);
                        vals.extend(changed.iter().map(|c| new[*c].clone()));
                    }
                    if watched {
                        seen_rows.push((row.clone(), Some(new)));
                    }
                } else if watched {
                    seen_rows.push((row.clone(), None));
                }
                plans.push((i, seen));
            }
        }
        let g = s.gate();
        let (mut done, mut full) = (0, None);
        {
            let mut sh = t.shard_mut(si);
            for (k, (i, seen)) in plans.iter().enumerate() {
                let local = long_row(rows[*i]).1;
                let now = sh.locate(local).map(|(b, slot)| {
                    let b = &sh.blocks[b];
                    Seen { time: b.time(slot), undo: b.undo(slot), flags: b.flags(slot) }
                });
                if now != Some(*seen) {
                    end = *i;
                    break;
                }
                s.depend_on(seen.time);
                let new = &vals[k * width..(k + 1) * width];
                if self.sets.is_none() {
                    sh.delete(schema, local, me, 0);
                    log_delete(s, t, (si, local));
                } else {
                    if let Some((c, _)) = changed.iter().zip(new).find(|(c, v)| !sh.can_update(local, **c, v)) {
                        full = Some(*c);
                        break;
                    }
                    changed.iter().zip(new).for_each(|(c, v)| sh.update(local, *c, v, me, 0));
                    log_update(s, t, (si, local), changed, |i| &new[i]);
                }
                s.touch(t, si, local, seen.undo);
                if watched {
                    let (old, new) = std::mem::take(&mut seen_rows[k]);
                    effects.gone.push(((si, local), old, new));
                }
                done += 1;
            }
        }
        s.ungate(g);
        if let Some(c) = full {
            fail!("54000", "no room for another text in column \"{}\"", schema.cols[c].name);
        }
        Ok((done, end))
    }
}

fn log_delete(s: &mut Session, t: &Table, at: Place) {
    if !t.is_temp {
        push_record(&mut s.tx.wal, s.tx.id, Op::Delete, |o| {
            put_u32(o, t.id);
            put_u64(o, at.0 as u64);
            put_u64(o, at.1 as u64);
        });
    }
}

/// `new` gives the value of the changed column with this number.
pub fn log_update<'a>(s: &mut Session, t: &Table, at: Place, changed: &[usize], new: impl Fn(usize) -> &'a Value) {
    if !t.is_temp && !changed.is_empty() {
        push_record(&mut s.tx.wal, s.tx.id, Op::Update, |o| {
            put_u32(o, t.id);
            put_u64(o, at.0 as u64);
            put_u64(o, at.1 as u64);
            put_u32(o, changed.len() as u32);
            for (i, c) in changed.iter().enumerate() {
                put_u32(o, *c as u32);
                encode_value(new(i), o);
            }
        });
    }
}

// ---- RETURNING

/// A RETURNING list, resolved once for a statement.
struct Returning<'a> {
    exprs: Vec<Expr>,
    cols: Vec<OutCol>,
    scope: Scope<'a>,
}

impl<'a> Returning<'a> {
    fn new(cx: &mut Cx, items: &[SelectItem], scope: Scope<'a>) -> Res<Returning<'a>> {
        let items = expand_items(cx, items)?;
        let items = &items;
        let (mut exprs, mut cols) = (Vec::new(), Vec::new());
        for it in items {
            match it {
                SelectItem::Star | SelectItem::TableStar(_) => {
                    let only = if let SelectItem::TableStar(t) = it { Some(t) } else { None };
                    let hit = |c: &&(usize, &Name)| only.is_none_or(|t| c.1.table.eq_ignore_ascii_case(t));
                    let all: Vec<(usize, &Name)> = scope.names.cols.iter().enumerate().collect();
                    for (i, c) in all.iter().filter(hit) {
                        exprs.push(Expr::Slot(*i));
                        cols.push(OutCol { name: c.name.clone(), oid: c.oid });
                    }
                }
                SelectItem::Expr { expr, alias } => {
                    if expr.has_aggregate() {
                        fail!("42803", "aggregate functions are not allowed in RETURNING");
                    }
                    let e = prepare(cx, &scope, expr, false)?;
                    let name = alias.as_deref().unwrap_or_else(|| label(expr)).to_owned();
                    let oid = match expr_type(&scope.resolve(expr, false)?, &scope.names) {
                        0 => 25,
                        oid => oid,
                    };
                    cols.push(OutCol { name, oid });
                    exprs.push(e);
                }
            }
        }
        Ok(Returning { exprs, cols, scope })
    }

    fn row(&self, cx: &mut Cx, row: &[Value]) -> Res<Row> {
        self.exprs.iter().map(|e| eval_live(cx, &self.scope, e, row)).collect()
    }
}

/// RETURNING is not looked through with the rest of a statement that has no views and types otherwise.
fn expand_items(cx: &Cx, items: &[SelectItem]) -> Res<Vec<SelectItem>> {
    let one = |i: &SelectItem| {
        let mut i = i.clone();
        if let SelectItem::Expr { expr, .. } = &mut i {
            expand::expr(&cx.s.db, expr)?;
        }
        Ok(i)
    };
    items.iter().map(one).collect()
}

/// Columns of a RETURNING list, without running the statement.
pub fn describe_returning(
    cx: &mut Cx,
    items: &[SelectItem],
    table: &str,
    alias: &str,
    from: Option<(&TableRef, &[Join])>,
) -> Res<Vec<OutCol>> {
    let schema = cx.s.find_table(table)?.schema();
    let none = Outer::default();
    let mut names = Names::of_table(&schema, alias);
    if let Some((from, joins)) = from {
        names.append(&names_of_from(cx, from, joins)?);
    }
    let scope = Scope { names, lenient: false, outer: &none, params: cx.params };
    Ok(Returning::new(cx, items, scope)?.cols)
}

/// The columns of the tables beside the one that is changed.
fn names_of_from(cx: &mut Cx, from: &TableRef, joins: &[Join]) -> Res<Names> {
    let q = SelectStmt { from: Some(from.clone()), joins: joins.to_vec(), ..SelectStmt::default() };
    let none = Outer::default();
    let (_, mut names, _) = crate::from::From::open(cx, &q, &select::NameSet::default(), true, &none, Ask::DRY)?;
    names.shared.clear();
    Ok(names)
}

// ---- INSERT

/// Positions of the columns that a statement names, or of all.
pub fn named_columns(schema: &TableSchema, names: Option<&[String]>) -> Res<Vec<usize>> {
    let Some(names) = names else { return Ok((0..schema.cols.len()).collect()) };
    let mut out = Vec::new();
    for n in names {
        let Some(c) = schema.find_col(n) else {
            fail!("42703", "column \"{n}\" of relation \"{}\" does not exist", short_name(&schema.name));
        };
        if out.contains(&c) {
            fail!("42701", "column \"{n}\" specified more than once");
        }
        out.push(c);
    }
    Ok(out)
}

/// The unique index that ON CONFLICT means.
enum Arbiter {
    Any,
    /// The key that divides the rows.
    Key(usize),
    Index(u32),
}

fn arbiter(cx: &Cx, t: &Table, schema: &TableSchema, target: &ConflictTarget) -> Res<Arbiter> {
    let list = t.indexes();
    let mut unique = list.iter().filter(|ix| ix.schema.unique);
    match target {
        ConflictTarget::Any => Ok(Arbiter::Any),
        ConflictTarget::Constraint(name) => {
            let table = short_name(&schema.name);
            if let Some(c) = schema.pk_col.filter(|_| name == short_name(&schema.pkey_name())) {
                return Ok(Arbiter::Key(c));
            }
            match unique.find(|ix| short_name(&ix.schema.name) == name && ix.schema.pred.is_empty()) {
                Some(ix) => Ok(Arbiter::Index(ix.schema.id)),
                None => fail!("42704", "constraint \"{name}\" for table \"{table}\" does not exist"),
            }
        }
        ConflictTarget::Parts { parts, pred } => {
            let (mut cols, mut exprs) = (Vec::new(), Vec::new());
            let outer = Outer::default();
            let scope = Scope { names: Names::of_table(schema, ""), lenient: false, outer: &outer, params: cx.params };
            for p in parts {
                match p {
                    Expr::Col { table: None, name } => {
                        let Some(c) = schema.find_col(name) else {
                            fail!("42703", "column \"{name}\" does not exist");
                        };
                        if !cols.contains(&c) {
                            cols.push(c);
                        }
                    }
                    e => {
                        let mut e = e.clone();
                        expand::expr(&cx.s.db, &mut e)?;
                        exprs.push(scope.bind(&e)?);
                    }
                }
            }
            if let (Some(c), [only], []) = (schema.pk_col, cols.as_slice(), exprs.as_slice())
                && c == *only
            {
                return Ok(Arbiter::Key(c));
            }
            let pred = match pred {
                Some(p) => {
                    let mut p = p.clone();
                    expand::expr(&cx.s.db, &mut p)?;
                    Some(scope.bind(&p)?)
                }
                None => None,
            };
            // The condition of a partial index has to be that of the statement.
            let condition = |ix: &Index| {
                if ix.schema.pred.is_empty() {
                    return true;
                }
                let own = row_expr(&cx.s.db, &ix.schema.pred, schema);
                matches!((own, &pred), (Ok(own), Some(p)) if implies(p, &own.0))
            };
            let same = |ix: &&Index| {
                let plain: Vec<usize> = ix.schema.cols.iter().copied().filter(|c| *c < crate::schema::EXPR).collect();
                let own: Vec<&Expr> = ix.exprs().map(|e| e.1).collect();
                plain.len() == cols.len()
                    && plain.iter().all(|c| cols.contains(c))
                    && own.len() == exprs.len()
                    && own.iter().all(|o| exprs.iter().any(|e| select::same_expr(o, e)))
                    && condition(ix)
            };
            match unique.find(same) {
                Some(ix) => Ok(Arbiter::Index(ix.schema.id)),
                None => Err(pg_err(
                    "42P10",
                    "there is no unique or exclusion constraint matching the ON CONFLICT specification",
                )),
            }
        }
    }
}

/// Is every row that meets `a` also one that meets `b`? Only found out if the parts of `b` stand in `a`.
fn implies(a: &Expr, b: &Expr) -> bool {
    let (mut all, mut need) = (Vec::new(), Vec::new());
    split_and(a.clone(), &mut all);
    split_and(b.clone(), &mut need);
    need.iter().all(|n| all.iter().any(|a| select::same_expr(a, n)))
}

/// The row that has the key of `row` in the index that is meant. `None`: the duplicate is in another one, or gone by now.
fn arbiter_row(s: &mut Session, t: &Table, a: &Arbiter, row: &[Value]) -> Res<Option<Place>> {
    let me = s.tx.id;
    let mut since = None;
    loop {
        let found = match a {
            Arbiter::Any => return Ok(None),
            Arbiter::Key(c) => match KeyRef::of(&row[*c]) {
                None => Holder::Nobody,
                Some(k) => {
                    let si = shard_of_key(k);
                    let sh = t.shard(si);
                    match sh.find_key(k).and_then(|r| sh.locate(r).map(|at| (r, at))) {
                        None => Holder::Nobody,
                        Some((r, (b, slot))) => {
                            let f = sh.blocks[b].flags(slot);
                            if f & LOCKED != 0 && sh.blocks[b].owner(slot) != me {
                                Holder::Open((si, r))
                            } else if f & DELETED == 0 {
                                Holder::Row((si, r))
                            } else {
                                Holder::Nobody
                            }
                        }
                    }
                }
            },
            Arbiter::Index(id) => {
                let list = t.indexes();
                match list.iter().find(|ix| ix.schema.id == *id && !ix.has_null(row) && ix.covers(row)) {
                    Some(ix) => holder(t, ix, None, row, me),
                    None => Holder::Nobody,
                }
            }
        };
        match found {
            Holder::Nobody => return Ok(None),
            Holder::Row(at) => return Ok(Some(at)),
            Holder::Open(at) => s.wait_for_row(t, at.0, at.1, &mut since)?,
        }
    }
}

/// The columns and expressions of SET.
fn sets_of(cx: &mut Cx, scope: &Scope, schema: &TableSchema, sets: &[(String, Expr)]) -> Res<Vec<(usize, Expr)>> {
    let mut out: Vec<(usize, Expr)> = Vec::new();
    for (name, e) in sets {
        let Some(c) = schema.find_col(name) else {
            fail!("42703", "column \"{name}\" of relation \"{}\" does not exist", short_name(&schema.name));
        };
        if out.iter().any(|o| o.0 == c) {
            fail!("42601", "multiple assignments to same column \"{name}\"");
        }
        let given = !matches!(e, Expr::Default);
        if given && schema.cols[c].identity == Some(Identity::Always) {
            return Err(pg_err("428C9", format!("column \"{name}\" can only be updated to DEFAULT"))
                .detail(format!("Column \"{name}\" is an identity column defined as GENERATED ALWAYS.")));
        }
        if given && schema.cols[c].generated.is_some() {
            return Err(pg_err("428C9", format!("column \"{name}\" can only be updated to DEFAULT"))
                .detail(format!("Column \"{name}\" is a generated column.")));
        }
        out.push((c, if matches!(e, Expr::Default) { Expr::Default } else { prepare(cx, scope, e, false)? }));
    }
    Ok(out)
}

/// The values of a row to insert; `None` is DEFAULT.
type Given = Vec<Option<Value>>;

fn values_rows(cx: &mut Cx, rows: &[Vec<Expr>]) -> Res<Vec<Given>> {
    let none = Outer::default();
    let scope = Scope { names: Names::default(), lenient: false, outer: &none, params: cx.params };
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        let mut row = Given::with_capacity(r.len());
        for e in r {
            if let Expr::Col { table: Some(t), name } = e
                && name == "*"
            {
                row.extend(cx.params.fields(t).into_iter().map(|f| Some(f.2)));
                continue;
            }
            row.push(match e {
                Expr::Default => None,
                Expr::Lit(v) => Some(v.clone()),
                e => {
                    let e = prepare(cx, &scope, e, false)?;
                    Some(eval_live(cx, &scope, &e, &[])?)
                }
            });
        }
        if out.first().is_some_and(|first: &Given| first.len() != row.len()) {
            fail!("42601", "VALUES lists must all be the same length");
        }
        out.push(row);
    }
    Ok(out)
}

/// Divide rows so that nobody has to wait long for the indexes of the table.
pub fn in_batches(mut rows: Vec<Row>) -> impl Iterator<Item = Vec<Row>> {
    rows.reverse();
    std::iter::from_fn(move || {
        let at = rows.len().saturating_sub(bulk::BATCH);
        let mut part = rows.split_off(at);
        part.reverse();
        (!part.is_empty()).then_some(part)
    })
}

/// Tables that only the server itself changes.
fn refuse_special(cx: &Cx, name: &str, what: &str) -> Res<()> {
    let inside = cx.s.inside(name);
    if let Some(o) = cx.s.db.object(crate::objects::Space::Relation, &inside) {
        let plain = short_name(name);
        match &o.kind {
            crate::objects::Kind::View(v) if v.materialized => {
                fail!("42809", "cannot change materialized view \"{plain}\"")
            }
            crate::objects::Kind::View(_) => {
                let hint = "bloodpg has no views that can be changed; change the table behind it.";
                return Err(pg_err("55000", format!("cannot {what} view \"{plain}\"")).hint(hint));
            }
            _ => fail!("42809", "cannot change sequence \"{plain}\""),
        }
    }
    if crate::catalog::is_virtual(name) && cx.s.table(name).is_none() {
        fail!("42501", "permission denied: \"{}\" is a system catalog", short_name(name));
    }
    Ok(())
}

pub fn insert(cx: &mut Cx, q: &Insert) -> Res<QueryResult> {
    refuse_special(cx, &q.table, "insert into")?;
    let (source, ready) = match &q.source {
        InsertSource::Values(rows) => (values_rows(cx, rows)?, Vec::new()),
        InsertSource::Query(query) => (Vec::new(), select::run(cx, query)?.rows),
    };
    let t = cx.s.write_table(&q.table)?;
    let schema = t.schema();
    let none = Outer::default();
    let own = |names| Scope { names, lenient: false, outer: &none, params: cx.params };
    let returning = Returning::new(cx, &q.returning, own(Names::of_table(&schema, &q.alias)))?;
    let cols = named_columns(&schema, q.cols.as_deref())?;
    let defaults = defaults(cx, &schema)?;
    let mut slots = vec![None; schema.cols.len()];
    cols.iter().enumerate().for_each(|(i, c)| slots[*c] = Some(i));
    // Columns that only take DEFAULT.
    let strict: Vec<(usize, bool)> = (0..schema.cols.len())
        .filter_map(|c| match &schema.cols[c] {
            x if x.generated.is_some() => Some((c, true)),
            x if x.identity == Some(Identity::Always) && !q.overriding => Some((c, false)),
            _ => None,
        })
        .collect();
    let target = match &q.on_conflict {
        OnConflict::Fail => Arbiter::Any,
        OnConflict::Nothing(target) | OnConflict::Update { target, .. } => arbiter(cx, &t, &schema, target)?,
    };
    let mut names = Names::of_table(&schema, &q.alias);
    names.append(&Names::of_table(&schema, "excluded"));
    let both = own(names);
    let change = match &q.on_conflict {
        OnConflict::Update { sets, filter, .. } => {
            let filter = filter.as_ref().map(|f| prepare(cx, &both, f, true)).transpose()?;
            let sets = Some(sets_of(cx, &both, &schema, sets)?);
            Some(Changer::new(cx, &t, &schema, filter, sets)?)
        }
        _ => None,
    };
    let watch = if cx.s.settings.replica { None } else { Watch::of(&cx.s.db, &t, &schema, None, false) };
    let firing = Firing::of(cx.s, &schema, Event::Insert, None)?;
    let before = firing.as_ref().filter(|f| f.before_rows());
    let keeps = watch.is_some() || firing.as_ref().is_some_and(Firing::after_rows);
    if let Some(f) = &firing {
        f.statement(cx, Timing::Before, &[])?;
    }
    if let Some(f) = change.as_ref().and_then(|c| c.firing.as_ref()) {
        f.statement(cx, Timing::Before, &[])?;
    }
    let mut effects = Effects::default();
    let many = source.len() + ready.len() > 1;
    let rules = schema.has_rules();
    // Without anybody who looks at every row, many of them go in together.
    let bulk = matches!(q.on_conflict, OnConflict::Fail) && before.is_none() && source.len() + ready.len() >= bulk::FEW;
    let mut waiting: Vec<Row> = Vec::new();
    // The rows of a query may be those of the table already, as far as their columns go.
    let whole = strict.is_empty() && cols.iter().copied().eq(0..schema.cols.len());
    let serial = schema.serial_col();
    // Rows that DO UPDATE has written: meeting one of them again would make the result depend on the order.
    let mut written: Set<Place> = Set::default();
    let (mut count, mut out) = (0, Vec::new());
    let all = source.into_iter().map(Ok).chain(ready.into_iter().map(Err));
    for given in all {
        cx.s.cell.check()?;
        let given: Given = match given {
            Ok(g) => g,
            Err(mut row) if bulk && whole && row.len() == cols.len() => {
                for (v, c) in row.iter_mut().zip(&schema.cols) {
                    *v = coerce_col(std::mem::take(v), c)?;
                }
                if let Some(Value::Int(n)) = serial.map(|c| &row[c]) {
                    t.skip_serial(*n);
                }
                if rules {
                    rules::complete(&schema, &mut row, None)?;
                }
                waiting.push(row);
                continue;
            }
            Err(row) => row.into_iter().map(Some).collect(),
        };
        if given.len() > cols.len() {
            fail!("42601", "INSERT has more expressions than target columns");
        }
        if !given.is_empty() && given.len() < cols.len() && q.cols.is_some() {
            fail!("42601", "INSERT has more target columns than expressions");
        }
        let mut given = given;
        for (c, generated) in &strict {
            if slots[*c].and_then(|i| given.get(i)).is_some_and(Option::is_some) {
                let name = &schema.cols[*c].name;
                let e = pg_err("428C9", format!("cannot insert a non-DEFAULT value into column \"{name}\""));
                return Err(if *generated {
                    e.detail(format!("Column \"{name}\" is a generated column."))
                } else {
                    e.detail(format!("Column \"{name}\" is an identity column defined as GENERATED ALWAYS."))
                        .hint("Use OVERRIDING SYSTEM VALUE to override.")
                });
            }
        }
        let mut row = Row::with_capacity(schema.cols.len());
        for (c, col) in schema.cols.iter().enumerate() {
            let v = match slots[c].and_then(|i| given.get_mut(i)).and_then(Option::take) {
                Some(v) => coerce_col(v, col)?,
                None => default_value(cx, &t, &schema, c, &defaults[c])?,
            };
            if let (true, Value::Int(n)) = (col.is_serial, &v) {
                t.skip_serial(*n);
            }
            row.push(v);
        }
        if let Some(f) = before {
            match f.before(cx, None, Some(row))? {
                Some(new) => row = new,
                None => continue,
            }
        }
        if rules {
            rules::complete(&schema, &mut row, None)?;
        }
        if bulk {
            waiting.push(row);
            continue;
        }
        let mut tries = 0;
        loop {
            let g = cx.s.gate();
            let r = insert_row(cx.s, &t, &schema, &row);
            cx.s.ungate(g);
            let (mut at, clash) = match r? {
                Inserted::At(at) => {
                    count += 1;
                    if change.is_some() && many {
                        written.insert(at);
                    }
                    if !returning.exprs.is_empty() {
                        out.push(returning.row(cx, &row)?);
                    }
                    if keeps {
                        effects.new.push(row);
                    }
                    break;
                }
                Inserted::Duplicate(at, e) => (at, e),
            };
            let error = || clash.error(&t, &schema, &row);
            if matches!(q.on_conflict, OnConflict::Fail) {
                return Err(error());
            }
            if !matches!(target, Arbiter::Any) {
                // The insertion reports the first duplicate that it meets, and only one in the target counts.
                match arbiter_row(cx.s, &t, &target, &row)? {
                    Some(held) => at = held,
                    None => {
                        tries += 1;
                        if tries > 3 {
                            return Err(error());
                        }
                        continue;
                    }
                }
            }
            let Some(change) = &change else { break };
            if written.contains(&at) {
                fail!("21000", "ON CONFLICT DO UPDATE command cannot affect row a second time");
            }
            if let Some(p) = change.change(cx, &both, at, &row, None)? {
                count += 1;
                if many {
                    written.insert(at);
                }
                if !returning.exprs.is_empty() {
                    out.push(returning.row(cx, &p.new)?);
                }
                if change.is_watched() {
                    effects.gone.push((at, p.old, Some(p.new)));
                }
                break;
            }
            let gone = {
                let sh = t.shard(at.0);
                sh.locate(at.1).is_none_or(|(b, slot)| sh.blocks[b].is_deleted(slot))
            };
            if !gone {
                // The condition of DO UPDATE is not met.
                break;
            }
            tries += 1;
            if tries > 100 {
                return Err(error());
            }
        }
    }
    for part in in_batches(waiting) {
        cx.s.cell.check()?;
        let g = cx.s.gate();
        let r = bulk::insert_rows(cx.s, &t, &schema, part);
        cx.s.ungate(g);
        let rows = r?;
        count += rows.len();
        if !returning.exprs.is_empty() {
            for row in &rows {
                out.push(returning.row(cx, row)?);
            }
        }
        if keeps {
            effects.new.extend(rows);
        }
    }
    if let Some(c) = &change {
        let gone = Effects { gone: std::mem::take(&mut effects.gone), ..Effects::default() };
        c.settle(cx, gone)?;
    }
    let changes: Vec<Changed> = match &firing {
        Some(f) if f.after_rows() => effects.new.iter().map(|r| (None, Some(r.clone()))).collect(),
        _ => Vec::new(),
    };
    if let Some(w) = &watch {
        rules::settle(cx, &t, &schema, w, effects)?;
    }
    if let Some(f) = &firing {
        f.after(cx, &changes)?;
    }
    Ok(QueryResult { cols: returning.cols, rows: out, ..QueryResult::tag(format!("INSERT 0 {count}")) })
}

// ---- UPDATE and DELETE

/// Rows whose version in the view meets a condition.
pub fn candidates(
    cx: &Cx,
    t: &Arc<Table>,
    schema: &Arc<TableSchema>,
    filter: Option<&Expr>,
    view: View,
) -> Res<Vec<u32>> {
    let mut all = Vec::new();
    if let Some(f) = filter {
        split_and(f.clone(), &mut all);
        all.retain(|c| !needs_session(c));
    }
    let n = schema.cols.len();
    let cols: Vec<usize> = (0..n).collect();
    let sink = Arc::new(Sink::all(n, cx.s.db.tm.active()));
    let mut plan = ScanPlan::new(schema, &cols, 0, &all, &vec![false; n], sink);
    plan.ids = true;
    let (table, schema) = (Arc::clone(t), Arc::clone(schema));
    let c = Scan { table, schema, plan: Arc::new(plan), view, cell: Arc::clone(&cx.s.cell) }.run(&all)?;
    Ok(c.ids)
}

/// Change or delete all rows that meet a condition, whoever has committed them and when: what a foreign key demands.
pub fn change_rows(cx: &mut Cx, t: &Arc<Table>, filter: Expr, sets: Option<Vec<(usize, Expr)>>) -> Res<()> {
    let name = t.schema().name.clone();
    let t = cx.s.write_table(&name)?;
    let schema = t.schema();
    let none = Outer::default();
    let scope = Scope { names: Names::of_table(&schema, ""), lenient: false, outer: &none, params: cx.params };
    let changer = Changer::new(cx, &t, &schema, Some(filter), sets)?;
    let view = View { tx: cx.s.tx_id(), snap: u64::MAX - 1 };
    let found = candidates(cx, &t, &schema, changer.filter.as_ref(), view)?;
    let mut effects = Effects::default();
    if let Some(f) = &changer.firing {
        f.statement(cx, Timing::Before, &[])?;
    }
    for id in found {
        cx.s.cell.check()?;
        let at = long_row(id);
        if let Some(p) = changer.change(cx, &scope, at, &[], None)?
            && changer.is_watched()
        {
            effects.gone.push((at, p.old, changer.sets.is_some().then_some(p.new)));
        }
    }
    changer.settle(cx, effects)
}

/// A column with its table.
fn column(c: &Name) -> SelectItem {
    SelectItem::Expr { expr: Expr::col(Some(c.table.clone()), &c.name), alias: None }
}

fn place_of(alias: &str) -> SelectItem {
    SelectItem::Expr { expr: Expr::col(Some(alias.to_owned()), CTID), alias: None }
}

/// UPDATE .. FROM and DELETE .. USING: the rows to change, and for each what it is joined to. Of several partners, the
/// first one counts.
fn joined(cx: &mut Cx, q: &Change, from: &TableRef, others: &Names) -> Res<Vec<(u32, Row)>> {
    let mut joins =
        vec![Join { kind: JoinKind::Cross, right: from.clone(), on: None, using: Vec::new(), natural: false }];
    joins.extend(q.joins.iter().cloned());
    // Joins among the other tables are as they are written; the table to change only meets the result.
    if q.joins.iter().any(|j| j.kind != JoinKind::Cross) {
        joins = vec![Join {
            kind: JoinKind::Cross,
            right: TableRef::Joined(Arc::new((from.clone(), q.joins.clone()))),
            on: None,
            using: Vec::new(),
            natural: false,
        }];
    }
    let items = [place_of(&q.alias)].into_iter().chain(others.cols.iter().map(column)).collect();
    let all = SelectStmt {
        items,
        from: Some(TableRef::Name { name: q.table.clone(), alias: Some(q.alias.clone()) }),
        joins,
        filter: q.filter.clone(),
        ..SelectStmt::default()
    };
    let rows = select::select(cx, &all, &Outer::default(), Ask::ALL)?.rows;
    let mut seen: Set<u32> = Set::default();
    let mut out = Vec::with_capacity(rows.len());
    for mut r in rows {
        let more = r.split_off(1);
        if let Some(Value::Int(at)) = r.first()
            && seen.insert(*at as u32)
        {
            out.push((*at as u32, more));
        }
    }
    // Rows are locked in their order, so that two statements never wait for each other.
    out.sort_unstable_by_key(|r| r.0);
    Ok(out)
}

/// The names that a statement uses of tables beside its own.
fn used_of(q: &Change, names: Names) -> Names {
    let star = |i: &SelectItem| matches!(i, SelectItem::Star | SelectItem::TableStar(_));
    if q.returning.iter().any(star) {
        return names;
    }
    let probe = SelectStmt {
        items: q.returning.clone(),
        filter: q.filter.clone(),
        group_by: q.sets.iter().flatten().map(|s| s.1.clone()).collect(),
        ..SelectStmt::default()
    };
    let mut used = select::NameSet::default();
    select::used_names(&probe, &mut used);
    let whole = |c: &Name| used.contains(&c.table);
    let cols = names.cols.into_iter().filter(|c| used.contains(&c.name) || whole(c)).collect();
    Names { cols, ..names }
}

pub fn change(cx: &mut Cx, q: &Change) -> Res<QueryResult> {
    refuse_special(cx, &q.table, if q.sets.is_some() { "update" } else { "delete from" })?;
    let t = cx.s.write_table(&q.table)?;
    let schema = t.schema();
    let none = Outer::default();
    let mut names = Names::of_table(&schema, &q.alias);
    let others = match &q.from {
        Some(from) => {
            let others = names_of_from(cx, from, &q.joins)?;
            let others = used_of(q, others);
            names.append(&others);
            Some(others)
        }
        None => None,
    };
    let own = || Scope { names: names.clone(), lenient: false, outer: &none, params: cx.params };
    let (scope, returning) = (own(), own());
    let returning = Returning::new(cx, &q.returning, returning)?;
    if q.filter.as_ref().is_some_and(Expr::has_aggregate) {
        fail!("42803", "aggregate functions are not allowed in WHERE");
    }
    // Subqueries that do not depend on the row run once, before any row changes.
    let mut filter = q.filter.as_ref().map(|f| prepare(cx, &scope, f, true)).transpose()?;
    if let Some(f) = &mut filter {
        condition(f, &scope.names, "WHERE")?;
    }
    let sets = q.sets.as_ref().map(|s| sets_of(cx, &scope, &schema, s)).transpose()?;
    let mut changer = Changer::new(cx, &t, &schema, filter, sets)?;
    changer.joined = q.from.is_some();
    cx.s.cell.check()?;
    // From here on the statement depends on its snapshot.
    cx.s.fresh = false;
    let mut partners = Vec::new();
    let found = match (&q.from, &others) {
        (Some(from), Some(others)) => {
            let (ids, more) = joined(cx, q, from, others)?.into_iter().unzip();
            partners = more;
            ids
        }
        _ => candidates(cx, &t, &schema, changer.filter.as_ref(), cx.s.view_of(t.id))?,
    };
    let (mut count, mut out, mut effects) = (0, Vec::new(), Effects::default());
    let watched = changer.is_watched();
    if let Some(f) = &changer.firing {
        f.statement(cx, Timing::Before, &[])?;
    }
    let deletes = q.sets.is_none();
    let mut rest = found;
    if q.returning.is_empty() && rest.len() > 1 && partners.is_empty() && changer.is_plain() {
        for mut part in rest.chunk_by(|a, b| long_row(*a).0 == long_row(*b).0).flat_map(|p| p.chunks(256)) {
            while let Some(first) = part.first() {
                cx.s.cell.check()?;
                let (n, end) = changer.change_many(cx.s, long_row(*first).0, part, &mut effects)?;
                count += n;
                // One that another transaction holds: wait for it, and then go on.
                if let Some(held) = part.get(end) {
                    let at = long_row(*held);
                    if let Some(p) = changer.change(cx, &scope, at, &[], None)? {
                        count += 1;
                        if watched {
                            effects.gone.push((at, p.old, (!deletes).then_some(p.new)));
                        }
                    }
                }
                part = part.get(end + 1..).unwrap_or_default();
            }
        }
        rest = Vec::new();
    }
    // Subqueries that depend on the row have to see the table as it was before this statement.
    let live = |e: &Expr| needs_session(e);
    let mut plans: Vec<Option<Plan>> = Vec::new();
    let correlated = changer.filter.as_ref().is_some_and(live) || changer.sets.iter().flatten().any(|s| live(&s.1));
    let more = |i: usize| partners.get(i).map_or(&[][..], Vec::as_slice);
    if correlated {
        for (i, id) in rest.iter().enumerate() {
            cx.s.cell.check()?;
            plans.push(changer.plan(cx, &scope, long_row(*id), more(i))?);
        }
    }
    let mut first = plans.into_iter();
    for (i, id) in rest.into_iter().enumerate() {
        cx.s.cell.check()?;
        let plan = match first.next() {
            // Planned, and not meant.
            Some(None) => continue,
            Some(p) => p,
            None => None,
        };
        let at = long_row(id);
        if let Some(p) = changer.change(cx, &scope, at, more(i), plan)? {
            count += 1;
            if !returning.exprs.is_empty() {
                let mut row = if deletes { p.old.clone() } else { p.new.clone() };
                row.extend_from_slice(more(i));
                out.push(returning.row(cx, &row)?);
            }
            if watched {
                effects.gone.push((at, p.old, (!deletes).then_some(p.new)));
            }
        }
    }
    changer.settle(cx, effects)?;
    let what = if deletes { "DELETE" } else { "UPDATE" };
    Ok(QueryResult { cols: returning.cols, rows: out, ..QueryResult::tag(format!("{what} {count}")) })
}

// ---- FOR UPDATE

/// What came of an attempt to lock a row.
enum Taken {
    /// It is ours, and as the statement has seen it.
    Yes,
    /// It is ours, but somebody has changed it since.
    Newer,
    /// Another one has it, or it is gone.
    No,
}

fn lock_row(s: &mut Session, t: &Arc<Table>, at: Place, wait: Wait) -> Res<Taken> {
    let me = s.tx.id;
    let snap = s.view().snap;
    let mut since: Option<Instant> = None;
    loop {
        let g = s.gate();
        let state = {
            let mut sh = t.shard_mut(at.0);
            match sh.locate(at.1).map(|(b, slot)| (sh.blocks[b].flags(slot), sh.blocks[b].owner(slot), b, slot)) {
                None => None,
                Some((f, owner, ..)) if f & LOCKED != 0 && owner != me => Some(Err(owner)),
                Some((f, ..)) if f & DELETED != 0 => None,
                Some((f, _, b, slot)) => {
                    let (time, undo) = (sh.blocks[b].time(slot), sh.blocks[b].undo(slot));
                    if f & LOCKED == 0 {
                        sh.lock(at.1, me);
                        drop(sh);
                        s.touch(t, at.0, at.1, undo);
                    }
                    Some(Ok(f & LOCKED == 0 && time > snap))
                }
            }
        };
        s.ungate(g);
        match state {
            None => return Ok(Taken::No),
            Some(Ok(true)) if s.tx.isolation != IsolationLevel::ReadCommitted => {
                fail!("40001", "could not serialize access due to concurrent update");
            }
            Some(Ok(newer)) => return Ok(if newer { Taken::Newer } else { Taken::Yes }),
            Some(Err(_)) => match wait {
                Wait::Skip => return Ok(Taken::No),
                Wait::Nowait => {
                    let table = short_name(&t.schema().name).to_owned();
                    fail!("55P03", "could not obtain lock on row in relation \"{table}\"");
                }
                Wait::Block => s.wait_for_row(t, at.0, at.1, &mut since)?,
            },
        }
    }
}

/// SELECT .. FOR UPDATE: lock the rows of the result in their order, as many as LIMIT asks for. Returns the statement
/// that reads exactly these, in the version in which they were locked.
pub fn lock_rows(cx: &mut Cx, q: &SelectStmt, l: &Locking, outer: &Outer) -> Res<SelectStmt> {
    let word = if l.share { "FOR SHARE" } else { "FOR UPDATE" };
    let what = match q {
        _ if q.next.is_some() => "UNION/INTERSECT/EXCEPT",
        _ if q.distinct || !q.distinct_on.is_empty() => "DISTINCT clause",
        _ if !q.group_by.is_empty() || !q.sets.is_empty() => "GROUP BY clause",
        _ if q.having.is_some() => "HAVING clause",
        _ if q.items.iter().any(|i| matches!(i, SelectItem::Expr { expr, .. } if expr.has_aggregate())) => {
            "aggregate functions"
        }
        _ if q.items.iter().any(|i| matches!(i, SelectItem::Expr { expr, .. } if expr.has_window())) => {
            "window functions"
        }
        _ => "",
    };
    if !what.is_empty() {
        fail!("0A000", "{word} is not allowed with {what}");
    }
    // The tables whose rows are meant. Queries in FROM have none of their own here.
    let mut tables: Vec<(String, Arc<Table>)> = Vec::new();
    let mut known: Vec<String> = Vec::new();
    fn each<'a>(r: &'a TableRef, out: &mut Vec<&'a TableRef>) {
        match r {
            TableRef::Joined(j) => {
                each(&j.0, out);
                j.1.iter().for_each(|j| each(&j.right, out));
            }
            r => out.push(r),
        }
    }
    let mut refs = Vec::new();
    q.from.iter().chain(q.joins.iter().map(|j| &j.right)).for_each(|r| each(r, &mut refs));
    for r in refs {
        known.push(r.alias().to_owned());
        let named = l.of.iter().any(|o| o.eq_ignore_ascii_case(r.alias()));
        let TableRef::Name { name, .. } = r else {
            if named {
                fail!("0A000", "{word} cannot be applied to a subquery or function in FROM by bloodpg");
            }
            continue;
        };
        let cte = cx.s.ctes.iter().any(|c| c.name == *name) || q.ctes.iter().any(|c| c.name == *name);
        if cte || crate::catalog::is_virtual(name) && cx.s.table(name).is_none() {
            continue;
        }
        if l.of.is_empty() || named {
            let t = cx.s.write_table(name)?;
            tables.push((r.alias().to_owned(), Arc::clone(&t)));
        }
    }
    if let Some(o) = l.of.iter().find(|o| !known.iter().any(|k| k.eq_ignore_ascii_case(o))) {
        fail!("42P01", "relation \"{o}\" in {word} clause not found in FROM clause");
    }
    let plain = SelectStmt { locking: None, ..q.clone() };
    if tables.is_empty() {
        return Ok(plain);
    }
    let want = {
        let blank = Scope { names: Names::default(), lenient: false, outer, params: cx.params };
        let n = |cx: &mut Cx, e: Option<&Expr>, what| select::count_arg(cx, &blank, e, what);
        let skip = n(cx, q.offset.as_ref(), "OFFSET")?.unwrap_or(0);
        n(cx, q.limit.as_ref(), "LIMIT")?.map_or(usize::MAX, |l| l.saturating_add(skip))
    };
    let places: Vec<SelectItem> = tables.iter().map(|t| place_of(&t.0)).collect();
    let (mut locked, mut tried) = (KeySet::default(), KeySet::default());
    let mut count = 0;
    // With a limit, a few more rows than it asks for are usually enough, even if others hold some.
    let mut step = if want == usize::MAX { want } else { want.saturating_mul(2).saturating_add(16) };
    'rows: while count < want {
        let limit = (step != usize::MAX).then(|| Expr::int(step as i64));
        let items = q.items.iter().chain(&places).cloned().collect();
        let all = SelectStmt { items, limit, offset: None, ties: false, ..plain.clone() };
        let rows = select::select(cx, &all, outer, Ask::ALL)?.rows;
        let n = rows.len();
        for mut r in rows {
            let key = r.split_off(r.len() - tables.len());
            if tried.find(&key).is_some() {
                continue;
            }
            tried.add(key.clone());
            let (mut all, mut newer) = (true, false);
            for (at, (_, t)) in key.iter().zip(&tables) {
                // The other side of an outer join has no row here.
                let Value::Int(at) = at else { continue };
                match lock_row(cx.s, t, long_row(*at as u32), l.wait)? {
                    Taken::Yes => {}
                    Taken::Newer => newer = true,
                    Taken::No => all = false,
                }
            }
            if !all {
                continue;
            }
            if newer {
                // Is the newest version still meant?
                let mut one = KeySet::default();
                one.add(key.clone());
                let again = with_places(&plain, &tables, one);
                let again = SelectStmt { limit: None, offset: None, order_by: Vec::new(), ..again };
                if select::select(cx, &again, outer, Ask { most: Some(1), ..Ask::ALL })?.rows.is_empty() {
                    continue;
                }
            }
            locked.add(key);
            count += 1;
            if count >= want {
                break 'rows;
            }
        }
        if n < step {
            break;
        }
        step = step.saturating_mul(8);
    }
    Ok(with_places(&plain, &tables, locked))
}

/// The query with the additional condition that its rows are made of these.
fn with_places(q: &SelectStmt, tables: &[(String, Arc<Table>)], rows: KeySet) -> SelectStmt {
    let mut exprs: Vec<Expr> = tables.iter().map(|t| Expr::col(Some(t.0.clone()), CTID)).collect();
    let mut set = rows;
    if set.items.iter().flatten().any(Value::is_null) {
        // An outer join has no row on one side: there, -1 stands for it.
        let or_none = |e: Expr| Expr::call(crate::func::Func::Coalesce, "coalesce", vec![e, Expr::int(-1)]);
        exprs = exprs.into_iter().map(or_none).collect();
        let mut new = KeySet::default();
        for r in &set.items {
            new.add(r.iter().map(|v| if v.is_null() { Value::Int(-1) } else { v.clone() }).collect());
        }
        set = new;
    }
    let only = crate::ast::InSet { exprs, set: Arc::new(set), has_null: false, negated: false, exact: true };
    let only = Expr::InSet(Box::new(only));
    let filter = match &q.filter {
        Some(f) => parser::balanced(crate::ast::BinOp::And, vec![only, f.clone()]),
        None => only,
    };
    SelectStmt { filter: Some(filter), ..q.clone() }
}
