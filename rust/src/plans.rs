//! Shortcuts for the statements that applications send most: read, change or insert one row by its primary key.
//!
//! Such a statement is planned once, for its text without the numbers and strings in it or when it is prepared. Running
//! it takes one lookup under the lock of one shard, and the result goes straight into the message for the client.

use std::sync::Arc;

use crate::ast::{BinOp, Change, Expr, Insert, InsertSource, OnConflict, SelectItem, SelectStmt, Stmt, TableRef};
use crate::database::Database;
use crate::dml::{Inserted, insert_row, log_update};
use crate::encode::{command_complete, data_row, is_binary, push_stored, push_value, row_description};
use crate::error::{Res, pg_err};
use crate::fail;
use crate::func::Func;
use crate::hash::Map;
use crate::lexer::{template, template_id};
use crate::names::OutCol;
use crate::objects::Space;
use crate::schema::{ColDef, Identity, IsolationLevel, Rule, TableSchema, TypeId};
use crate::session::Session;
use crate::shard::{COMMITTED, DELETED, KeyRef, LOCKED, Sight};
use crate::sync::lock;
use crate::table::{Table, shard_of_key};
use crate::value::{Row, Value, apply_rule, coerce_col};
use crate::wal::{Op, push_record};

/// Where a value comes from.
#[derive(Clone, Debug)]
enum From {
    Param(usize),
    Const(Value),
    /// The time at which the transaction began.
    Now,
    Serial,
}

enum Kind {
    Select {
        key: From,
        /// The key is a text, not an integer.
        text: bool,
        /// A text that is written in several ways has to be brought into its form first.
        uuid: bool,
        cols: Vec<usize>,
        out: Vec<OutCol>,
        /// The message that describes the columns to a client that gets texts.
        head: Vec<u8>,
    },
    Update {
        key: From,
        col: usize,
        value: From,
        /// The value is added to the old one, or with `minus` taken from it.
        add: bool,
        minus: bool,
    },
    Insert(Vec<From>),
}

/// A plan, valid as long as the schema stays as it was.
pub struct Plan {
    version: u64,
    /// The search path for which it is, see [`Session::path_key`].
    path: Box<[u8]>,
    table: Arc<Table>,
    layout: u64,
    schema: Arc<TableSchema>,
    kind: Kind,
}

/// `None`: there is no plan for such a statement.
type Known = Option<Arc<Plan>>;

/// Plans by the text of their statement without its constants.
#[derive(Default)]
pub struct PlanCache {
    plans: std::sync::Mutex<Map<Box<[u8]>, Known>>,
}

/// Statements that a session remembers itself, and how many all together.
const OWN: usize = 32;
const SHARED: usize = 16_384;

/// What a session remembers.
#[derive(Default)]
pub struct OwnPlans {
    /// The last entry was used last. The number is that of the statement in the statistics.
    plans: Vec<(Box<[u8]>, Known, u64)>,
    /// The statement without its constants, and behind `end` the search path.
    text: Vec<u8>,
    end: usize,
    params: Vec<Value>,
    /// Its number in the statistics, and that of all of `text`.
    id: u64,
    key: u64,
    /// The numbers of texts for which there is no plan with this version of the definitions.
    none: (u64, Vec<u64>),
}

/// Turns literals and parameters of a statement into sources of values.
struct Maker {
    /// The text was taken apart into constants, which are numbered in their order.
    template: bool,
    next: usize,
}

impl Maker {
    fn from(&mut self, e: &Expr) -> Option<From> {
        match e {
            Expr::Lit(Value::Int(_) | Value::Text(_)) if self.template => {
                self.next += 1;
                Some(From::Param(self.next - 1))
            }
            Expr::Lit(v) => Some(From::Const(v.clone())),
            Expr::Param(i) if !self.template => Some(From::Param(*i)),
            Expr::Call(c) if c.func == Func::Now && c.args.is_empty() => Some(From::Now),
            Expr::Col { table: None, name } if name.eq_ignore_ascii_case("current_timestamp") => Some(From::Now),
            _ => None,
        }
    }

    /// The other side of `column = value`.
    fn compared(&mut self, e: &Expr, column: &str) -> Option<From> {
        let Expr::Bin { op: BinOp::Eq, left, right } = e else { return None };
        let is_col = |e: &Expr| matches!(e, Expr::Col { name, .. } if name.eq_ignore_ascii_case(column));
        match (is_col(left), is_col(right)) {
            (true, false) => self.from(right),
            (false, true) => self.from(left),
            _ => None,
        }
    }

    fn select(&mut self, q: &SelectStmt, s: &TableSchema) -> Option<Kind> {
        let pk = s.pk_col?;
        let (mut cols, mut out) = (Vec::new(), Vec::new());
        let mut add = |i: usize, name: Option<&String>| {
            cols.push(i);
            out.push(OutCol { name: name.unwrap_or(&s.cols[i].name).clone(), oid: s.cols[i].wire_oid() });
        };
        for it in &q.items {
            match it {
                SelectItem::Star => (0..s.cols.len()).for_each(|i| add(i, None)),
                SelectItem::Expr { expr: Expr::Col { name, .. }, alias } => add(s.find_col(name)?, alias.as_ref()),
                _ => return None,
            }
        }
        let key = self.compared(q.filter.as_ref()?, &s.cols[pk].name)?;
        let k = &s.cols[pk];
        if k.user.is_some() || !matches!(k.rule(), Rule::None | Rule::Varchar(_) | Rule::Uuid) {
            return None;
        }
        let mut head = Vec::new();
        row_description(&mut head, &out, &[]);
        Some(Kind::Select { key, text: k.ty == TypeId::Text, uuid: k.rule() == Rule::Uuid, cols, out, head })
    }

    fn update(&mut self, q: &Change, s: &TableSchema) -> Option<Kind> {
        let pk = s.pk_col.filter(|c| s.cols[*c].ty.is_int())?;
        let [(name, e)] = q.sets.as_deref()? else { return None };
        let col = s.find_col(name).filter(|c| *c != pk && s.cols[*c].ty.is_int() && s.cols[*c].user.is_none())?;
        // Conditions, generated columns and foreign keys are for the general way.
        if s.has_rules() || s.foreign.iter().any(|f| f.cols.contains(&col)) {
            return None;
        }
        let own = |e: &Expr| matches!(e, Expr::Col { name: n, .. } if n.eq_ignore_ascii_case(name));
        let (value, add, minus) = match e {
            Expr::Bin { op: BinOp::Add, left, right } if own(left) => (self.from(right)?, true, false),
            Expr::Bin { op: BinOp::Add, left, right } if own(right) => (self.from(left)?, true, false),
            Expr::Bin { op: BinOp::Sub, left, right } if own(left) => (self.from(right)?, true, true),
            e => (self.from(e)?, false, false),
        };
        let key = self.compared(q.filter.as_ref()?, &s.cols[pk].name)?;
        Some(Kind::Update { key, col, value, add, minus })
    }

    fn insert(&mut self, q: &Insert, s: &TableSchema) -> Option<Kind> {
        let InsertSource::Values(rows) = &q.source else { return None };
        let [row] = rows.as_slice() else { return None };
        let cols: Vec<usize> = match &q.cols {
            Some(names) => names.iter().map(|n| s.find_col(n)).collect::<Option<_>>()?,
            None => (0..s.cols.len()).collect(),
        };
        let given = |c: &usize| s.cols[*c].identity == Some(Identity::Always);
        if row.len() != cols.len() || s.has_rules() || !s.foreign.is_empty() || cols.iter().any(given) {
            return None;
        }
        let default = |c: &ColDef| {
            if c.is_serial {
                return Some(From::Serial);
            }
            c.live_default().is_empty().then(|| From::Const(c.default.clone()))
        };
        let mut slots: Vec<Option<From>> = vec![None; s.cols.len()];
        for (c, e) in cols.iter().zip(row) {
            if slots[*c].is_some() {
                return None;
            }
            slots[*c] = Some(if matches!(e, Expr::Default) { default(&s.cols[*c])? } else { self.from(e)? });
        }
        let all = slots.into_iter().zip(&s.cols).map(|(f, c)| f.or_else(|| default(c))).collect::<Option<_>>()?;
        Some(Kind::Insert(all))
    }
}

/// Plan a statement if it is one of those. `constants`: how many were taken out of its text, if that was done.
pub fn compile(s: &Session, stmt: &Stmt, constants: Option<usize>) -> Option<Plan> {
    let (db, mut path) = (&s.db, Vec::new());
    if !s.path_key(&mut path) {
        return None;
    }
    let version = db.version();
    // Names of views, and of tables that belong to one, mean something else.
    let changes = |name: &str| {
        let inside = s.inside(name);
        db.table(&inside).filter(|_| db.object(Space::Relation, &inside).is_none())
    };
    let plain = |t: &Arc<Table>| db.triggers_of(t.id).is_none() && t.schema().broken.is_none();
    let mut m = Maker { template: constants.is_some(), next: 0 };
    let (table, kind): (Arc<Table>, Kind) = match stmt {
        Stmt::Select(q) => {
            let Some(TableRef::Name { name, .. }) = &q.from else { return None };
            let more = !q.ctes.is_empty() || !q.joins.is_empty() || q.distinct || !q.distinct_on.is_empty();
            let more = more || !q.group_by.is_empty() || q.having.is_some() || !q.order_by.is_empty();
            let more = more || q.locking.is_some() || !q.sets.is_empty() || q.ties || !q.names.is_empty();
            if more || q.limit.is_some() || q.offset.is_some() || q.next.is_some() {
                return None;
            }
            let t = db.table(&s.inside(name)).filter(|t| !t.schema().unfilled)?;
            let k = m.select(q, &t.schema())?;
            (t, k)
        }
        Stmt::Change(q) if q.returning.is_empty() && q.from.is_none() => {
            let t = changes(&q.table).filter(plain)?;
            let Kind::Update { key, col, value, add, minus } = m.update(q, &t.schema())? else { return None };
            // It enters nothing into indexes, and a condition of a partial index may depend on the column.
            if t.indexes().iter().any(|ix| ix.schema.cols.contains(&col) || ix.pred_cols.contains(&col)) {
                return None;
            }
            if db.has_foreign() && db.referencing(t.id).iter().any(|(_, f)| f.to.contains(&col)) {
                return None;
            }
            (t, Kind::Update { key, col, value, add, minus })
        }
        Stmt::Insert(q) if q.returning.is_empty() && matches!(q.on_conflict, OnConflict::Fail) => {
            let t = changes(&q.table).filter(plain)?;
            let k = m.insert(q, &t.schema())?;
            (t, k)
        }
        _ => return None,
    };
    if constants.is_some_and(|n| n != m.next) {
        return None;
    }
    let layout = table.layout();
    let schema = table.schema();
    // The definition must not have changed while all this was looked up.
    (db.version() == version).then_some(Plan { version, path: path.into(), table, layout, schema, kind })
}

fn resolve<'a>(f: &'a From, params: &'a [Value]) -> Option<&'a Value> {
    match f {
        From::Param(i) => params.get(*i),
        From::Const(v) => Some(v),
        From::Now | From::Serial => None,
    }
}

impl Plan {
    pub fn is_valid(&self, db: &Database) -> bool {
        db.version() == self.version
    }

    /// Does the plan mean the same tables as the session?
    pub fn is_for(&self, s: &Session) -> bool {
        !s.has_temps && s.has_path(&self.path)
    }

    /// Columns of the result.
    pub fn columns(&self) -> Option<&[OutCol]> {
        if let Kind::Select { out, .. } = &self.kind { Some(out) } else { None }
    }

    /// Run the plan and write the messages for the client. False: it does not fit these parameters, or the table has
    /// changed; the statement has to take the general way, and nothing has happened.
    pub fn run(
        &self,
        s: &mut Session,
        params: &[Value],
        formats: &[i16],
        describe: bool,
        out: &mut Vec<u8>,
    ) -> Res<bool> {
        if s.tx.failed || !self.is_valid(&s.db) {
            return Ok(false);
        }
        match &self.kind {
            Kind::Select { key, text, uuid, cols, out: names, head } => {
                let Some(k) = resolve(key, params).filter(|v| matches!(v, Value::Text(_)) == *text) else {
                    return Ok(false);
                };
                let canonical;
                let k = if *uuid {
                    let Ok(u) = apply_rule(k.clone(), Rule::Uuid, false) else { return Ok(false) };
                    canonical = u;
                    &canonical
                } else {
                    k
                };
                let Some(k) = KeyRef::of(k) else { return Ok(false) };
                let start = out.len();
                match describe {
                    true if formats.is_empty() => out.extend_from_slice(head),
                    true => row_description(out, names, formats),
                    false => {}
                }
                let pin = s.pin();
                let done = self.select(s, k, cols, names, formats, out);
                s.unpin(pin);
                if !done {
                    out.truncate(start);
                }
                Ok(done)
            }
            Kind::Update { key, col, value, add, minus } => {
                let (Some(Value::Int(k)), Some(Value::Int(v))) = (resolve(key, params), resolve(value, params)) else {
                    return Ok(false);
                };
                let delta = if *minus { v.checked_neg() } else { Some(*v) };
                let Some(delta) = delta else { return Ok(false) };
                match self.update(s, *k, *col, delta, *add)? {
                    Some(n) => command_complete(out, if n { "UPDATE 1" } else { "UPDATE 0" }),
                    None => return Ok(false),
                }
                Ok(true)
            }
            Kind::Insert(slots) => {
                let needed = slots.iter().filter_map(|f| if let From::Param(i) = f { Some(*i) } else { None }).max();
                if needed.is_some_and(|i| i >= params.len()) || !self.insert(s, slots, params)? {
                    return Ok(false);
                }
                command_complete(out, "INSERT 0 1");
                Ok(true)
            }
        }
    }

    fn select(
        &self,
        s: &Session,
        key: KeyRef,
        cols: &[usize],
        names: &[OutCol],
        formats: &[i16],
        out: &mut Vec<u8>,
    ) -> bool {
        let view = s.view();
        let sh = self.table.shard(shard_of_key(key));
        // Whoever changes the columns does this first, and only then locks the shards.
        if self.table.layout() != self.layout {
            return false;
        }
        let found = sh.look_up(key, view);
        if let Some((row, sight)) = found {
            let (b, slot) = crate::table::split_row(row);
            let block = &sh.blocks[b];
            data_row(out, cols.len(), |o, i| {
                let (oid, binary) = (names[i].oid, is_binary(formats, i));
                if sight == Sight::Current {
                    push_stored(o, &block.cols[cols[i]], slot, oid, binary);
                } else {
                    push_value(o, &sh.read(b, slot, cols[i], view), oid, binary);
                }
            });
        }
        drop(sh);
        command_complete(out, if found.is_some() { "SELECT 1" } else { "SELECT 0" });
        true
    }

    /// Returns if there is such a row; `None`: take the general way.
    fn update(&self, s: &mut Session, key: i64, col: usize, delta: i64, add: bool) -> Res<Option<bool>> {
        s.check_halted()?;
        s.may_write()?;
        let t = &self.table;
        if !s.tx.active && s.settings.isolation == IsolationLevel::Serializable {
            return Ok(None);
        }
        let si = shard_of_key(KeyRef::Int(key));
        let mut since = None;
        loop {
            let g = s.gate();
            // Definitions change while the gate is closed, so this cannot be out of date in here.
            if !self.is_valid(&s.db) {
                s.ungate(g);
                return Ok(None);
            }
            let r = self.update_gated(s, si, key, col, delta, add);
            s.ungate(g);
            match r? {
                Done::No => return Ok(Some(false)),
                Done::Changed => return Ok(Some(true)),
                Done::Held(row) => s.wait_for_row(t, si, row, &mut since)?,
                Done::Busy => return Ok(None),
                Done::Committed(time, lsn) => {
                    s.finish_commit(time, lsn)?;
                    if t.shard(si).needs_gc() {
                        s.db.clean_shard(t, &self.schema, si);
                    }
                    return Ok(Some(true));
                }
            }
        }
    }

    fn update_gated(&self, s: &mut Session, si: usize, key: i64, col: usize, delta: i64, add: bool) -> Res<Done> {
        let t = &self.table;
        let me = s.tx_id();
        let mut sh = t.shard_mut(si);
        // Whoever keeps others from writing says so first, and only then looks at the shards.
        if !matches!(t.holder(), 0) && t.holder() != me {
            return Ok(Done::Busy);
        }
        if me != 0 && !s.tx.tables.contains(&t.id) {
            s.tx.tables.push(t.id);
        }
        let Some(row) = sh.find_key(KeyRef::Int(key)) else { return Ok(Done::No) };
        let Some((b, slot)) = sh.locate(row) else { return Ok(Done::No) };
        let block = &sh.blocks[b];
        let (f, time, undo) = (block.flags(slot), block.time(slot), block.undo(slot));
        let repeatable = me != 0 && s.tx.isolation != IsolationLevel::ReadCommitted;
        let conflict = || pg_err("40001", "could not serialize access due to concurrent update");
        if f & LOCKED != 0 && block.owner(slot) != me {
            return if repeatable { Err(conflict()) } else { Ok(Done::Held(row)) };
        }
        if repeatable && f & COMMITTED != 0 && time > s.view().snap {
            return Err(conflict());
        }
        if f & DELETED != 0 {
            return Ok(Done::No);
        }
        let new = match block.cols[col].int(slot) {
            // NULL stays NULL.
            None if add => return Ok(Done::Changed),
            Some(old) if add => old.checked_add(delta),
            _ => Some(delta),
        };
        let fits = |n: &i64| match self.schema.cols[col].ty {
            TypeId::Int2 => i16::try_from(*n).is_ok(),
            TypeId::Int4 => i32::try_from(*n).is_ok(),
            _ => true,
        };
        let Some(new) = new.filter(fits).map(Value::Int) else {
            let name = match self.schema.cols[col].ty {
                TypeId::Int2 => "smallint",
                TypeId::Int4 => "integer",
                _ => "bigint",
            };
            fail!("22003", "{name} out of range");
        };
        s.depend_on(time);
        if me != 0 {
            sh.update(row, col, &new, me, 0);
            drop(sh);
            log_update(s, t, (si, row), &[col], |_| &new);
            s.touch(t, si, row, undo);
            return Ok(Done::Changed);
        }
        // A statement of its own commits at once. Its record goes to the WAL while the row is locked, because the order
        // there has to be that of the changes.
        let whole = crate::session::NoPanic;
        let time = s.db.tm.new_commit();
        sh.update(row, col, &new, 0, time);
        let mut lsn = 0;
        if !t.is_temp {
            let tx = s.db.tm.new_tx();
            let mut b = Vec::with_capacity(128);
            push_record(&mut b, tx, Op::Update, |o| {
                crate::codec::put_u32(o, t.id);
                crate::codec::put_u64(o, si as u64);
                crate::codec::put_u64(o, row as u64);
                crate::codec::put_u32(o, 1);
                crate::codec::put_u32(o, col as u32);
                crate::codec::encode_value(&new, o);
            });
            push_record(&mut b, tx, Op::Commit, |_| {});
            lsn = s.db.wal.append(&mut b);
        }
        drop(whole);
        Ok(Done::Committed(time, lsn))
    }

    fn insert(&self, s: &mut Session, slots: &[From], params: &[Value]) -> Res<bool> {
        s.check_halted()?;
        s.may_write()?;
        let own = s.begin_implicit()?;
        let r = self.insert_row(s, slots, params);
        if let Ok(false) = r {
            // Nothing has happened.
            if own {
                s.rollback();
            }
            return Ok(false);
        }
        s.end_implicit(own, r)
    }

    fn insert_row(&self, s: &mut Session, slots: &[From], params: &[Value]) -> Res<bool> {
        let t = self.table.enter(true);
        if t.holder() != 0 && t.holder() != s.tx.id {
            return Ok(false);
        }
        if !s.tx.tables.contains(&t.id) {
            s.tx.tables.push(t.id);
        }
        let mut row = Row::with_capacity(slots.len());
        for (f, c) in slots.iter().zip(&self.schema.cols) {
            let v = match f {
                From::Serial => {
                    let n = t.take_serial();
                    s.drew(t.id, n);
                    Value::Int(n)
                }
                From::Now => coerce_col(Value::TsTz(s.tx.start_us), c)?,
                f => coerce_col(resolve(f, params).cloned().unwrap_or_default(), c)?,
            };
            if let (true, Value::Int(n)) = (c.is_serial, &v) {
                t.skip_serial(*n);
            }
            row.push(v);
        }
        let g = s.gate();
        if !self.is_valid(&s.db) {
            s.ungate(g);
            return Ok(false);
        }
        let r = insert_row(s, &t, &self.schema, &row);
        s.ungate(g);
        match r? {
            Inserted::At(_) => Ok(true),
            Inserted::Duplicate(_, clash) => Err(clash.error(&t, &self.schema, &row)),
        }
    }
}

/// What came of an attempt to change a row.
enum Done {
    /// There is no such row.
    No,
    Changed,
    Committed(u64, u64),
    /// Another transaction has changed the row and is not over yet.
    Held(usize),
    /// Another transaction has the table for itself.
    Busy,
}

/// Run a statement by a plan for its text, if there is one. Returns its number in the statistics, or `None` if it has to
/// take the general way.
pub fn run_text(s: &mut Session, own: &mut OwnPlans, sql: &[u8], out: &mut Vec<u8>) -> Res<Option<u64>> {
    if s.tx.failed || !template(sql, &mut own.text, &mut own.params) {
        own.text.clear();
        return Ok(None);
    }
    own.end = own.text.len();
    if !s.path_key(&mut own.text) {
        own.text.clear();
        return Ok(None);
    }
    let (plan, id) = match own.plans.iter().rposition(|p| *p.0 == *own.text) {
        Some(i) => {
            own.id = own.plans[i].2;
            (own.plans[i].1.clone(), own.id)
        }
        None => {
            own.id = template_id(&own.text[..own.end]);
            own.key = own.id;
            if own.end < own.text.len() {
                own.key ^= template_id(&own.text[own.end..]).rotate_left(1);
            }
            if own.none.0 == s.db.version() && own.none.1.contains(&own.key) {
                return Ok(None);
            }
            let Some(p) = lock(&s.db.plans.plans).get(own.text.as_slice()).cloned() else { return Ok(None) };
            own.keep(p.clone());
            (p, own.id)
        }
    };
    let Some(plan) = plan else { return Ok(None) };
    if !plan.is_valid(&s.db) {
        own.plans.retain(|p| *p.0 != *own.text);
        return Ok(None);
    }
    let params = std::mem::take(&mut own.params);
    let r = plan.run(s, &params, &[], true, out);
    own.params = params;
    Ok(r?.then_some(id))
}

impl OwnPlans {
    fn keep(&mut self, p: Option<Arc<Plan>>) {
        if self.plans.len() >= OWN {
            self.plans.remove(0);
        }
        self.plans.push((self.text.as_slice().into(), p, self.id));
    }

    /// The number of the last statement in the statistics, if its text could be taken apart.
    pub fn id(&self) -> Option<u64> {
        (!self.text.is_empty()).then_some(self.id)
    }

    /// After [`run_text`] found no plan: make one for the next time, and remember if there can be none.
    pub fn learn(&mut self, s: &Session, stmts: &[Stmt]) {
        let [stmt] = stmts else { return };
        let version = s.db.version();
        if self.text.is_empty() || self.none.0 == version && self.none.1.contains(&self.key) {
            return;
        }
        let Some(plan) = compile(s, stmt, Some(self.params.len())).map(Arc::new) else {
            // There can still be one after the definitions have changed.
            if self.none.0 != version || self.none.1.len() >= OWN {
                self.none = (version, Vec::new());
            }
            return self.none.1.push(self.key);
        };
        let mut all = lock(&s.db.plans.plans);
        if all.len() >= SHARED {
            all.clear();
        }
        all.insert(self.text.as_slice().into(), Some(Arc::clone(&plan)));
        drop(all);
        self.plans.retain(|p| *p.0 != *self.text);
        self.keep(Some(plan));
    }
}
