//! Repeating the WAL of another server while queries go on reading.
//!
//! Recovery changes rows in place, because nobody looks. Here every change leaves the old version behind, as on the
//! server where it happened: whoever has an older snapshot goes on seeing it. Transactions become visible in the order
//! of their commits, and definitions change in a copy that everybody gets at once.

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::Ordering::*;
use std::time::{Duration, Instant};

use crate::codec::{Reader, decode_value};
use crate::database::Database;
use crate::error::{PgError, Res, pg_err};
use crate::fail;
use crate::hash::{Map, Set};
use crate::objects::Kind;
use crate::persist::{Found, join_place, split_place};
use crate::pool;
use crate::schema::TableSchema;
use crate::server::log_line;
use crate::shard::Shard;
use crate::table::{Index, SHARDS, Table, short_row, split_row};
use crate::txn::Slot;
use crate::value::{Row, Value};
use crate::wal::{Op, Record, is_strange, scan};

/// So many records are repeated at a time before they become visible.
const BATCH: usize = 20_000;
/// So many points in time are remembered.
const MOST_STEPS: usize = 8192;
/// The WAL of a long transaction is read again in pieces of this size.
const PIECE: u64 = 16 << 20;

/// Repeats what another server has done.
pub struct Repeater {
    db: Arc<Database>,
    slot: Slot,
    /// Numbers that are in use, and transactions whose end has not arrived yet.
    found: Found,
    /// Commit times of this server with the positions in the WAL that they stand for, oldest first.
    steps: VecDeque<(u64, u64)>,
    /// Everything before this position is visible.
    applied: u64,
    /// There are such transactions: a checkpoint must not drop the WAL that they need.
    waits: bool,
    /// How long queries may keep the changes waiting.
    pub patience: Duration,
}

/// A piece of the WAL and some of the records in it.
#[derive(Clone)]
struct Part {
    raw: Arc<Vec<u8>>,
    records: Vec<Record>,
}

/// Transactions that only change rows, and that become visible together.
#[derive(Default)]
struct Batch {
    records: Vec<Record>,
    /// Places that their rows have left.
    left: Set<(u32, u64)>,
}

impl Batch {
    fn add(&mut self, raw: &[u8], own: &[Record]) -> Res<()> {
        for r in own.iter().filter(|r| r.op == Some(Op::Delete)) {
            let mut b = Reader::new(&raw[r.body.clone()]);
            self.left.insert((b.u32()?, join_place(b.u64()? as usize % SHARDS, b.u64()? as usize)));
        }
        self.records.extend_from_slice(own);
        Ok(())
    }

    /// Does one of these new rows go to a place that another one has just left?
    fn meets(&self, raw: &[u8], new: &[Record]) -> Res<bool> {
        if self.left.is_empty() {
            return Ok(false);
        }
        for r in new.iter().filter(|r| is_insert(r.op)) {
            let (table, (si, row, n)) = (head(raw, r)?.0, inserted(raw, r)?);
            if (row..row + n).any(|row| self.left.contains(&(table, join_place(si, row)))) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn take(&mut self) -> Vec<Record> {
        self.left.clear();
        std::mem::take(&mut self.records)
    }
}

fn damaged(what: &str) -> PgError {
    pg_err("XX001", format!("the WAL of the other server does not fit: {what}"))
}

/// Table, place and the rest of a record about rows.
fn head(raw: &[u8], r: &Record) -> Res<(u32, u64)> {
    let mut body = Reader::new(&raw[r.body.clone()]);
    Ok((body.u32()?, body.u64()?))
}

fn is_insert(op: Option<Op>) -> bool {
    matches!(op, Some(Op::InsertAt | Op::InsertMany))
}

/// The places of the rows that a record inserts: shard, first row and number of rows.
fn inserted(raw: &[u8], r: &Record) -> Res<(usize, usize, usize)> {
    let mut body = Reader::new(&raw[r.body.clone()]);
    let (_, place, _) = (body.u32()?, body.u64()?, body.u32()?);
    let (si, row) = split_place(place);
    Ok((si, row, if r.op == Some(Op::InsertMany) { body.u32()? as usize } else { 1 }))
}

impl Repeater {
    /// Go on behind what recovery has `found`.
    pub(crate) fn new(db: Arc<Database>, found: Found) -> Repeater {
        let slot = db.tm.claim_slot();
        let applied = db.wal.position();
        let steps = VecDeque::from([(db.tm.visible(), applied)]);
        let patience = Duration::from_secs(30);
        let mut r = Repeater { db, slot, found, steps, applied, waits: false, patience };
        r.hold();
        r
    }

    /// As long as there are transactions without an end, a checkpoint must not drop the WAL that they need.
    fn hold(&mut self) {
        let streaming = &self.db.tm.streaming;
        match (self.waits, !self.found.open.is_empty()) {
            (false, true) => drop(streaming.fetch_add(1, SeqCst)),
            (true, false) => drop(streaming.fetch_sub(1, SeqCst)),
            _ => {}
        }
        self.waits = !self.found.open.is_empty();
    }

    /// Everything before this position is visible.
    pub fn applied(&self) -> u64 {
        self.applied
    }

    /// The position in the WAL that the oldest snapshot in use stands for. The other server has to keep old versions of
    /// rows from there on.
    pub fn oldest(&mut self) -> u64 {
        let safe = self.db.tm.safe();
        while self.steps.get(1).is_some_and(|s| s.0 <= safe) {
            self.steps.pop_front();
        }
        self.steps.front().filter(|s| s.0 <= safe).map_or(0, |s| s.1)
    }

    /// Take over the next piece of the WAL, which ends with a whole record, and make it durable. `stored` is called as
    /// soon as it is. Then repeat what it says.
    pub fn take(&mut self, raw: Vec<u8>, stored: impl FnOnce(u64)) -> Res<()> {
        let (records, end) = scan(&raw);
        if end != raw.len() || records.is_empty() {
            return Err(damaged("a record is broken"));
        }
        let db = Arc::clone(&self.db);
        // A checkpoint sees all of this or nothing.
        db.tm.enter_write(self.slot);
        let r = db.wal.append_copy(&raw).and_then(|()| db.wal.flush()).map_err(PgError::from).and_then(|at| {
            stored(at);
            // Half of a transaction may be there by now, and nothing behind it can become visible any more. Only a new copy
            // of everything helps.
            let lost =
                |e: PgError| if e.code == "57P01" { e } else { damaged(&format!("cannot be repeated: {}", e.message)) };
            self.repeat(&Arc::new(raw), &records).map_err(lost)
        });
        db.tm.leave_write(self.slot);
        r
    }

    fn repeat(&mut self, raw: &Arc<Vec<u8>>, records: &[Record]) -> Res<()> {
        let mut batch = Batch::default();
        let mut at = 0;
        while let Some(r) = records.get(at) {
            let n = records[at..].iter().take_while(|x| x.tx == r.tx).count();
            let group = &records[at..at + n];
            at += n;
            if r.tx == 0 {
                for r in group {
                    self.alone(raw, r, &mut batch)?;
                }
                continue;
            }
            self.found.max_tx = self.found.max_tx.max(r.tx);
            let mut rest = group;
            while let Some(i) = rest.iter().position(|r| matches!(r.op, Some(Op::Commit | Op::Abort))) {
                let (own, end) = (&rest[..i], &rest[i]);
                rest = &rest[i + 1..];
                let early = self.found.open.remove(&r.tx);
                if end.op == Some(Op::Abort) {
                    continue;
                }
                if early.is_some() || own.iter().any(|r| !r.op.is_some_and(Op::is_row)) {
                    self.rows(raw, batch.take(), own.first().map_or(end.lsn, |r| r.lsn))?;
                    self.long(raw, r.tx, early.unwrap_or_default(), own, end.end())?;
                    continue;
                }
                // A place that one of these transactions has given up cannot be taken by the next one at the same time.
                if batch.records.len() > BATCH || batch.meets(raw, own)? {
                    self.rows(raw, batch.take(), own.first().map_or(end.lsn, |r| r.lsn))?;
                }
                batch.add(raw, own)?;
            }
            rest.iter().filter(|r| r.op != Some(Op::Begin)).for_each(|r| self.found.note(r.tx, r));
        }
        self.rows(raw, batch.records, records.last().map_or(0, Record::end))?;
        self.hold();
        Ok(())
    }

    /// A record that belongs to no transaction: where a counter stands, or a change of definitions that is complete.
    fn alone(&mut self, raw: &Arc<Vec<u8>>, r: &Record, batch: &mut Batch) -> Res<()> {
        let body = &raw[r.body.clone()];
        let mut b = Reader::new(body);
        match r.op {
            op if is_strange(op, body) => {}
            Some(Op::SetSerial) => {
                // Rows that came before must not move the counter afterwards.
                self.rows(raw, batch.take(), r.lsn)?;
                if let Some(t) = self.db.table_by_id(b.u32()?) {
                    t.set_serial(b.i64()?);
                }
            }
            Some(Op::SetSequence) => {
                let (id, last, called) = (b.u32()?, b.i64()?, b.u8()? != 0);
                if let Some(Kind::Sequence(s)) = self.db.object_by_id(id).map(|o| o.kind.clone()) {
                    s.set(last, called);
                }
            }
            Some(Op::Checkpoint) => {}
            _ => {
                self.rows(raw, batch.take(), r.lsn)?;
                self.long(raw, 0, Vec::new(), std::slice::from_ref(r), r.end())?;
            }
        }
        Ok(())
    }

    /// Repeat changes of rows by whole transactions. Everything before `end` is done then.
    fn rows(&mut self, raw: &Arc<Vec<u8>>, records: Vec<Record>, end: u64) -> Res<()> {
        if records.is_empty() {
            self.applied = self.applied.max(end);
            if let Some(last) = self.steps.back_mut() {
                last.1 = last.1.max(end);
            }
            return Ok(());
        }
        let part = Part { raw: Arc::clone(raw), records };
        let db = Arc::clone(&self.db);
        self.make_room(&db, &part)?;
        let time = db.tm.new_commit();
        let touched = apply(&db, &part, time)?;
        self.show(time, end);
        clean(&db, touched);
        Ok(())
    }

    /// Changes up to `time` are complete, and with them everything in the WAL before `end`.
    fn show(&mut self, time: u64, end: u64) {
        self.db.tm.publish(time);
        self.applied = end;
        self.steps.push_back((time, end));
        if self.steps.len() > MOST_STEPS {
            // A query that takes very long: half of them are enough to go by.
            let mut n = 0;
            self.steps.retain(|_| {
                n += 1;
                n % 2 == 1
            });
        }
        // Without anybody reading there is nothing to remember.
        self.oldest();
    }

    /// Repeat a transaction that is long or changes definitions. `early`: where its first records are in the WAL.
    fn long(&mut self, raw: &Arc<Vec<u8>>, tx: u64, early: Vec<Range<u64>>, own: &[Record], end: u64) -> Res<()> {
        let main = Arc::clone(&self.db);
        // The copy is made when the first definition comes.
        let mut db = Arc::clone(&main);
        let time = main.tm.new_commit();
        let mut touched = Vec::new();
        let last = Part { raw: Arc::clone(raw), records: own.to_vec() };
        for range in early {
            let mut at = range.start;
            while at < range.end {
                let part = self.read_again(at, range.end, tx)?;
                at = part.records.last().map_or(range.end, Record::end);
                self.part(&mut db, tx, &part, time, &mut touched)?;
            }
        }
        self.part(&mut db, tx, &last, time, &mut touched)?;
        if db.as_fork().is_some() {
            db.bind_changed();
            main.take_over(&db);
        }
        self.show(time, end);
        clean(&main, touched);
        Ok(())
    }

    /// Records of a transaction from the files of the WAL.
    fn read_again(&self, from: u64, to: u64, tx: u64) -> Res<Part> {
        let mut most = PIECE;
        loop {
            let raw = self.db.wal.read(from, to.min(from + most))?;
            let (mut records, _) = scan(&raw);
            records.retain(|r| r.tx == tx);
            if !records.is_empty() {
                return Ok(Part { raw: Arc::new(raw), records });
            }
            if raw.is_empty() || from + most >= to {
                return Err(damaged("the beginning of a transaction is missing"));
            }
            // A single record can be longer than a piece.
            most *= 4;
        }
    }

    /// Repeat some records of a transaction in their order.
    fn part(
        &mut self,
        db: &mut Arc<Database>,
        tx: u64,
        part: &Part,
        time: u64,
        touched: &mut Vec<(Arc<Table>, usize)>,
    ) -> Res<()> {
        let none = Set::default();
        let mut i = 0;
        while let Some(r) = part.records.get(i) {
            if r.op.is_some_and(Op::is_row) {
                let n = part.records[i..].iter().take_while(|r| r.op.is_some_and(Op::is_row)).count();
                let rows = Part { raw: Arc::clone(&part.raw), records: part.records[i..i + n].to_vec() };
                self.make_room(db, &rows)?;
                touched.extend(apply(db, &rows, time)?);
                i += n;
                continue;
            }
            if db.as_fork().is_none() {
                *db = db.fork(tx);
            }
            db.replay_definition(&part.raw[r.body.clone()], r.op, &none, &mut self.found)?;
            // A new type means new indexes, once the values are there.
            if r.op == Some(Op::RetypeColumn) {
                let id = head(&part.raw, r)?.0;
                let n = part.records[i + 1..].iter().take_while(|r| r.op == Some(Op::Update)).count();
                let rows = Part { raw: Arc::clone(&part.raw), records: part.records[i + 1..i + 1 + n].to_vec() };
                touched.extend(apply(db, &rows, time)?);
                i += n;
                if let Some(t) = db.table_by_id(id) {
                    let schema = t.schema();
                    t.indexes_mut().iter_mut().for_each(|ix| db.refresh_index(ix, &schema));
                    t.rebuild_indexes();
                }
            }
            i += 1;
        }
        Ok(())
    }

    /// New rows can go to places of rows that were deleted long ago. Wait until nobody here sees those any more.
    fn make_room(&self, db: &Arc<Database>, part: &Part) -> Res<()> {
        let mut safe = db.tm.safe();
        let mut until = 0;
        for r in part.records.iter().filter(|r| is_insert(r.op)) {
            let Some(t) = db.table_by_id(head(&part.raw, r)?.0) else { continue };
            let (si, row, n) = inserted(&part.raw, r)?;
            let sh = t.shard(si);
            until = (row..row + n)
                .map_while(|row| sh.locate(row).map(|_| sh.occupied_until(row)))
                .flatten()
                .fold(until, u64::max);
        }
        let begin = Instant::now();
        let mut said = false;
        while safe < until {
            if begin.elapsed() > self.patience {
                // These read what is about to go away.
                let n = db.sessions.conflict(|slot| db.tm.snapshot_of(slot).is_some_and(|s| s < until));
                if !said && n > 0 {
                    log_line(&format!("{n} queries ended, because they kept changes of the other server waiting"));
                }
                said = true;
            }
            if db.is_stopping() {
                fail!("57P01", "the server is about to end");
            }
            std::thread::sleep(Duration::from_millis(2));
            safe = db.tm.safe();
        }
        Ok(())
    }

    /// Stop repeating: from now on this server decides what happens. Returns what is left of transactions that have no
    /// end.
    pub fn finish(mut self) -> Vec<u64> {
        let db = Arc::clone(&self.db);
        let closed = db.tm.close();
        db.go_on_behind(&self.found);
        for t in db.tables() {
            (0..SHARDS).for_each(|si| t.shard_mut(si).find_free());
            t.count_rows();
        }
        let open = std::mem::take(&mut self.found.open).into_keys().collect();
        self.hold();
        drop(closed);
        open
    }
}

impl Drop for Repeater {
    fn drop(&mut self) {
        self.found.open = Map::default();
        self.hold();
        self.db.tm.release_slot(self.slot);
    }
}

/// Release old versions where there are many.
fn clean(db: &Database, mut touched: Vec<(Arc<Table>, usize)>) {
    touched.sort_by_key(|(t, si)| (t.id, *si));
    touched.dedup_by_key(|(t, si)| (t.id, *si));
    for (t, si) in touched {
        if t.shard(si).needs_gc() {
            db.clean_shard(&t, &t.schema(), si);
            t.shard_mut(si).forget_free();
        }
    }
}

/// Keys that an index gets, by the place of the index in its list.
type Entries = Vec<Vec<(crate::btree::Key, u32)>>;

/// Repeat changes of rows, committed at `time`. Returns where that was.
fn apply(db: &Arc<Database>, part: &Part, time: u64) -> Res<Vec<(Arc<Table>, usize)>> {
    // Every shard has its changes in their order; different shards do not depend on each other.
    let mut tables: Map<u32, Option<Arc<Table>>> = Map::default();
    let mut lists: Map<(u32, usize), Vec<Record>> = Map::default();
    for r in &part.records {
        let (id, place) = head(&part.raw, r)?;
        if tables.entry(id).or_insert_with(|| db.table_by_id(id)).is_none() {
            continue;
        }
        let si = if is_insert(r.op) { split_place(place).0 } else { place as usize % SHARDS };
        lists.entry((id, si)).or_default().push(r.clone());
    }
    let lists: Vec<(Arc<Table>, usize, Vec<Record>)> =
        lists.into_iter().filter_map(|((id, si), l)| Some((Arc::clone(tables.get(&id)?.as_ref()?), si, l))).collect();
    let touched: Vec<(Arc<Table>, usize)> = lists.iter().map(|l| (Arc::clone(&l.0), l.1)).collect();
    let bytes: usize = part.records.iter().map(|r| r.body.len()).sum();
    let ways = if bytes < 1 << 18 { 1 } else { pool::width().min(lists.len()) };
    let (raw, n) = (Arc::clone(&part.raw), lists.len());
    let lists = Arc::new(lists);
    let l = Arc::clone(&lists);
    let done = pool::map(n, ways, move |i| {
        let (t, si, records) = &l[i];
        apply_shard(t, *si, records, &raw, time)
    });
    let mut all: Map<u32, (Arc<Table>, Entries)> = Map::default();
    for (entries, (t, _, _)) in done.into_iter().zip(lists.iter()) {
        let entries = entries?;
        if entries.iter().all(Vec::is_empty) {
            continue;
        }
        let of = all.entry(t.id).or_insert_with(|| (Arc::clone(t), vec![Vec::new(); entries.len()]));
        of.1.iter_mut().zip(entries).for_each(|(to, mut from)| to.append(&mut from));
    }
    for (t, entries) in all.into_values() {
        let mut list = t.indexes_mut();
        for (ix, mut new) in list.iter_mut().zip(entries) {
            new.sort_unstable();
            t.index_rows(ix, &new);
        }
    }
    Ok(touched)
}

/// Repeat the changes of a shard. Returns what the indexes of the table get.
fn apply_shard(t: &Arc<Table>, si: usize, records: &[Record], raw: &[u8], time: u64) -> Res<Entries> {
    let schema = t.schema();
    let indexes = t.indexes();
    let mut out: Entries = vec![Vec::new(); indexes.len()];
    let (mut vals, mut serial, mut rows) = (Row::new(), 0, 0i64);
    let mut sh = t.shard_mut(si);
    for r in records {
        let mut b = Reader::new(&raw[r.body.clone()]);
        let (_, place) = (b.u32()?, b.u64()?);
        match r.op {
            Some(op @ (Op::InsertAt | Op::InsertMany)) => {
                let (_, first) = split_place(place);
                let width = b.u32()? as usize;
                let n = if op == Op::InsertMany { b.u32()? as usize } else { 1 };
                for row in first..first + n {
                    vals.clear();
                    for c in 0..width {
                        let v = decode_value(&mut b)?;
                        if let (Some(true), Value::Int(x)) = (schema.cols.get(c).map(|c| c.is_serial), &v) {
                            serial = serial.max(*x);
                        }
                        vals.push(v);
                    }
                    if vals.len() != schema.cols.len() || !sh.repeat_insert(&schema, &vals, row, time) {
                        return Err(damaged("there is a row already, or it has other columns"));
                    }
                    enter(&indexes, None, &vals, short_row(si, row), &mut out);
                }
                rows += n as i64;
            }
            Some(Op::Delete) => {
                if !sh.repeat_delete(b.u64()? as usize, time) {
                    return Err(damaged("a deleted row is not there"));
                }
                rows -= 1;
            }
            Some(Op::Update) => update(&mut sh, &schema, &indexes, si, &mut b, time, &mut vals, &mut serial, &mut out)?,
            _ => return Err(damaged("this version does not know a record")),
        }
    }
    drop(sh);
    if serial > 0 {
        t.skip_serial(serial);
    }
    t.count(rows);
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn update(
    sh: &mut Shard,
    schema: &TableSchema,
    indexes: &[Index],
    si: usize,
    b: &mut Reader,
    time: u64,
    vals: &mut Row,
    serial: &mut i64,
    out: &mut Entries,
) -> Res<()> {
    let row = b.u64()? as usize;
    let (bi, slot) = split_row(row);
    if sh.locate(row).is_none() || sh.blocks[bi].is_deleted(slot) {
        return Err(damaged("a changed row is not there"));
    }
    let n = b.u32()?;
    let mut changed = Vec::with_capacity(n as usize);
    for _ in 0..n {
        let (c, v) = (b.u32()? as usize, decode_value(b)?);
        let Some(col) = schema.cols.get(c) else { return Err(damaged("a changed column is not there")) };
        if let (true, Value::Int(x)) = (col.is_serial, &v) {
            *serial = (*serial).max(*x);
        }
        sh.update(row, c, &v, 0, time);
        changed.push(c);
    }
    if indexes.iter().any(|ix| changed.iter().any(|c| ix.reads(*c))) {
        sh.read_current(bi, slot, vals);
        enter(indexes, Some(&changed), vals, short_row(si, row), out);
    }
    Ok(())
}

/// Collect the keys of a row for the indexes, or only for those that depend on the `changed` columns.
fn enter(indexes: &[Index], changed: Option<&[usize]>, vals: &[Value], row: u32, out: &mut Entries) {
    for (ix, to) in indexes.iter().zip(out) {
        if changed.is_none_or(|ch| ch.iter().any(|c| ix.reads(*c))) {
            to.push((ix.key_of(vals), row));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::Stmt;
    use crate::copy::Loader;
    use crate::database::Options;
    use crate::disk::testing::TempDir;
    use crate::hash::hash_u64;
    use crate::session::{Session, Settings};
    use std::sync::atomic::AtomicBool;

    fn session(db: &Arc<Database>, pid: i32) -> Session {
        Session::new(Arc::clone(db), Arc::default(), pid, Settings::new(false))
    }

    fn run(s: &mut Session, sql: &str) -> Result<Vec<String>, String> {
        let mut all = s.exec_sql(sql.as_bytes()).map_err(|e| format!("{} {}", e.code, e.message))?;
        let rows = all.pop().map(|r| r.rows).unwrap_or_default();
        Ok(rows.iter().map(|r| r.iter().map(Value::to_text).collect::<Vec<_>>().join("|")).collect())
    }

    fn dump(db: &Arc<Database>) -> String {
        let mut out = Vec::new();
        crate::dump::write(&mut session(db, 99), &mut |part| {
            out.extend_from_slice(part);
            Ok(())
        })
        .unwrap();
        String::from_utf8(out).unwrap()
    }

    /// A server and another one that follows it.
    struct Pair {
        main: Arc<Database>,
        copy: Arc<Database>,
        repeater: Option<Repeater>,
        dirs: (TempDir, TempDir),
        seed: u64,
    }

    impl Pair {
        fn new(setup: &str) -> Pair {
            let dirs = (TempDir::create(), TempDir::create());
            let main = Arc::new(Database::open(&dirs.0.0, "x", true, Options::default()).unwrap());
            run(&mut session(&main, 1), setup).unwrap();
            main.backup(&dirs.1.0).unwrap();
            let mut p = Pair { copy: Arc::clone(&main), main, repeater: None, dirs, seed: 1 };
            p.begin();
            p
        }

        fn begin(&mut self) {
            let (db, found) = Database::recover(&self.dirs.1.0, "x", true, Options::default()).unwrap();
            self.copy = Arc::new(db);
            self.repeater = Some(Repeater::new(Arc::clone(&self.copy), found));
        }

        /// As after a crash: nothing but the files is left.
        fn restart(&mut self) {
            self.repeater = None;
            self.begin();
        }

        /// Repeat everything that the first server has by now, in pieces of random size.
        fn follow(&mut self) {
            let end = self.main.wal.flush().unwrap();
            let r = self.repeater.as_mut().unwrap();
            loop {
                let from = self.copy.wal.position();
                if from == end {
                    break;
                }
                let mut raw = self.main.wal.read(from, end).unwrap();
                let (records, _) = scan(&raw);
                self.seed = hash_u64(self.seed);
                let some = if self.seed % 3 == 0 { records.len() } else { self.seed as usize % records.len() + 1 };
                raw.truncate((records[some - 1].end() - from) as usize);
                let mut stored = 0;
                r.take(raw, |at| stored = at).unwrap();
                assert_eq!(stored, records[some - 1].end());
            }
        }

        fn same(&self) {
            // Sequences are ahead by the numbers that were set aside, as after a crash.
            let (a, b) = (dump(&self.main), dump(&self.copy));
            let same = |(a, b): (&str, &str)| a == b || a.contains("pg_catalog.setval(") && b.contains(".setval(");
            if a.lines().count() != b.lines().count() || !a.lines().zip(b.lines()).all(same) {
                let at = a.lines().zip(b.lines()).position(|x| !same(x)).unwrap_or(0);
                let some = |s: &str| s.lines().skip(at.saturating_sub(3)).take(8).collect::<Vec<_>>().join("\n");
                panic!("line {at}:\n{}\n---- is there, here is\n{}", some(&a), some(&b));
            }
        }
    }

    #[test]
    fn everything_arrives() {
        let mut p = Pair::new(
            "create table t(id int primary key, a int, b text); create index ta on t(a); create unique index tb on t(b);
             create table n(x int, y numeric); create type mood as enum ('bad', 'good');
             insert into t select g, g % 7, 'b' || g from generate_series(1, 500) g",
        );
        let mut s = session(&p.main, 1);
        for sql in [
            "update t set a = a + 10 where id % 3 = 0",
            "delete from t where id between 100 and 150",
            "insert into t values (100, 1, 'again'), (600, 2, 'new')",
            "update t set id = id + 1000 where id < 10",
            "begin; update t set b = 'x' || b where a = 1; savepoint a; delete from t; rollback to a; insert into n values (1, 1.5); commit",
            "begin; delete from t; rollback",
            "create table c(id serial primary key, m mood default 'good', r int references t(id) on delete cascade, check (r <> 5))",
            "insert into c(r) select id from t where id % 50 = 0",
            "delete from t where id = 200",
            "alter table t add column d date default '2024-02-03'",
            "update t set d = d + a where id > 300",
            "begin; alter table t drop column a; insert into t values (7000, 'seven', null); create index td on t(d, b); update t set d = '2000-01-01' where id = 301; commit",
            "alter table n alter column x type text using 'n' || x",
            "insert into n select g::text, g / 7.0 from generate_series(1, 3000) g",
            "create index nx on n(upper(x)) where y > 100",
            "alter table n add column id int; delete from n where y = 1.5",
            "update n set id = y * 7",
            "alter table n add primary key (id)",
            "update n set y = -y where id % 5 = 0",
            "alter type mood add value 'great'",
            "insert into c(m) values ('great')",
            "create sequence q start 5; select nextval('q'), nextval('q')",
            "create view v as select id, b from t where d is null; create schema other; create table other.z(a int[], j jsonb)",
            "insert into other.z values ('{1,2}', '{\"a\": 1}')",
            "create function f(int) returns int language sql as 'select $1 + 1'; create table g(a int, b int generated always as (a * 2) stored)",
            "insert into g values (4)",
            "truncate n",
            "insert into n values ('later', 1, 1)",
            "alter table n rename to m; alter table m rename column y to yy",
            "comment on table m is 'renamed'",
            "drop table g; drop view v; drop index tb",
            "begin; create table twice(a int primary key); insert into twice values (1); drop table twice; create table twice(b text); insert into twice values ('x'); commit",
            "select setval('q', 100); insert into c(id) values (900)",
            "alter table c drop constraint c_r_check; alter table c drop column r",
            "delete from t; insert into t select g, 'n' || g, null from generate_series(1, 200) g",
            "vacuum",
        ] {
            run(&mut s, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
            p.follow();
            p.same();
        }
        for q in [
            "select count(*) from t where b = 'n7'",
            "select id from t where d = '2000-01-01'",
            "select * from m where upper(x) = 'LATER' and yy > 100",
            "select id, b from t where id in (3, 5, 1005) order by 1",
            "select * from other.z",
        ] {
            assert_eq!(run(&mut s, q), run(&mut session(&p.copy, 2), q), "{q}");
        }
        // The same after a restart, and again when everything comes from a checkpoint.
        p.restart();
        p.same();
        p.copy.checkpoint().unwrap();
        run(&mut s, "insert into t values (-1, 'end', null)").unwrap();
        p.follow();
        p.restart();
        p.same();
        // Now it decides for itself.
        assert!(p.repeater.take().unwrap().finish().is_empty());
        let mut c = session(&p.copy, 3);
        run(&mut c, "insert into t values (-2, 'own', null); insert into c default values; create table own(a int)")
            .unwrap();
        assert_eq!(run(&mut c, "select max(id) from c").unwrap(), ["901"]);
        assert_eq!(run(&mut c, "select nextval('q')").unwrap(), ["101"]);
        drop(s);
        assert_eq!(p.copy.tables().len(), p.main.tables().len() + 1);
        let before = dump(&p.copy);
        drop(c);
        p.copy.close().unwrap();
        p.begin();
        assert_eq!(dump(&p.copy), before);
    }

    /// Rows of a bulk load are in the WAL long before its commit, or never get one.
    #[test]
    fn long_transactions() {
        let mut p = Pair::new("create table t(id int primary key, v text); create index tv on t(v)");
        let mut s = session(&p.main, 1);
        let all = crate::parser::parse(b"copy t from stdin").unwrap();
        let Stmt::CopyFrom(c) = &all[0] else { panic!() };
        // COPY takes over some MB at a time.
        let wide = "x".repeat(220);
        let lines = |from: usize, n: usize| {
            (from..from + n).fold(String::new(), |s, i| s + &format!("{i}\tvalue {i} {wide}\n"))
        };
        for (round, commits) in [(0, true), (1, false), (2, true)] {
            let first = round * 1_000_000;
            let mut l = Loader::new(&mut s, c).unwrap();
            for part in 0..4 {
                l.feed(&mut s, lines(first + part * 40_000, 40_000).as_bytes()).unwrap();
                p.follow();
                // Somebody else is faster.
                let mut other = session(&p.main, 2);
                run(&mut other, &format!("insert into t values ({}, 'other')", first + 900_000 + part)).unwrap();
                p.follow();
                let want = round.div_ceil(2) * 160_000 + round * 4 + part + 1;
                assert_eq!(run(&mut session(&p.copy, 3), "select count(*) from t").unwrap(), [want.to_string()]);
                if part == 2 {
                    assert!(p.repeater.as_ref().unwrap().waits, "the rows are not ahead of their commit");
                    p.copy.checkpoint().unwrap();
                    p.restart();
                }
            }
            if commits {
                assert_eq!(l.finish(&mut s).unwrap(), 160_000);
            } else {
                l.abort(&mut s);
            }
            p.follow();
            p.same();
            assert!(!p.repeater.as_ref().unwrap().waits);
        }
        let q = "select id from t where v like 'value 2000007 %'";
        assert_eq!(run(&mut session(&p.copy, 3), q).unwrap(), ["2000007"]);
        // The load of somebody whose server dies then: the one that takes over does not see any of it.
        let mut l = Loader::new(&mut s, c).unwrap();
        l.feed(&mut s, lines(5_000_000, 40_000).as_bytes()).unwrap();
        p.follow();
        let open = p.repeater.take().unwrap().finish();
        assert_eq!((open.len(), p.copy.tm.streaming.load(SeqCst)), (1, 0));
        let mut c = session(&p.copy, 4);
        run(&mut c, "insert into t select g, 'mine' from generate_series(5000000, 5000100) g").unwrap();
        assert_eq!(run(&mut c, "select count(*) from t where id >= 5000000").unwrap(), ["101"]);
        l.abort(&mut s);
    }

    /// Random statements of several sessions, with readers that always have to find a state that existed.
    #[test]
    fn readers_see_whole_transactions() {
        let mut p = Pair::new(
            "create table a(id int primary key, n int, v text); create index an on a(n); create table log(id int, n int);
             insert into a select g, 100, 'x' from generate_series(0, 99) g",
        );
        /// Also if the test fails.
        struct Ends(Arc<AtomicBool>);
        impl Drop for Ends {
            fn drop(&mut self) {
                self.0.store(true, SeqCst);
            }
        }
        let stop = Arc::new(AtomicBool::new(false));
        let ends = Ends(Arc::clone(&stop));
        let readers: Vec<_> = (0..4)
            .map(|k| {
                let (db, stop) = (Arc::clone(&p.copy), Arc::clone(&stop));
                std::thread::spawn(move || {
                    let mut s = session(&db, 10 + k);
                    let mut n = 0;
                    while !stop.load(SeqCst) {
                        // Money only moves, and every move has a line in the log.
                        if k % 2 == 0 {
                            run(&mut s, "begin isolation level repeatable read").unwrap();
                        }
                        let first = run(&mut s, "select sum(n), count(*) from a").unwrap();
                        assert!(first[0].starts_with("10000|"), "{first:?}");
                        if k % 2 == 0 {
                            let log = run(&mut s, "select count(*), coalesce(sum(n), 0) from log").unwrap();
                            std::thread::sleep(Duration::from_millis(1));
                            assert_eq!(run(&mut s, "select sum(n), count(*) from a").unwrap(), first);
                            assert_eq!(run(&mut s, "select count(*), coalesce(sum(n), 0) from log").unwrap(), log);
                            let by_index = run(&mut s, "select count(*), sum(id) from a where n between 95 and 105");
                            let by_row = run(&mut s, "select count(*), sum(id) from a where n + 0 between 95 and 105");
                            assert_eq!(by_index, by_row);
                            for id in [3, 50, 97] {
                                let by_key = run(&mut s, &format!("select n, v from a where id = {id}")).unwrap();
                                let by_row = run(&mut s, &format!("select n, v from a where id + 0 = {id}")).unwrap();
                                assert_eq!(by_key, by_row);
                            }
                            run(&mut s, "commit").unwrap();
                        }
                        n += 1;
                    }
                    n
                })
            })
            .collect();
        let mut s = session(&p.main, 1);
        let mut seed = 7;
        let mut next = || {
            seed = hash_u64(seed);
            (seed >> 20) as usize
        };
        for i in 0..1500 {
            let (x, y, n) = (next() % 100, next() % 100, next() % 40);
            let sql = match next() % 10 {
                // An account ends, its money goes to another one, and a new one takes its key: places are used again.
                0 | 1 if x != y => format!(
                    "begin; update a set n = n + (select n from a where id = {x}) where id = {y}; delete from a where id = {x};
                     insert into a values ({x}, 0, 'again {i}'); commit"
                ),
                2 => format!("begin; update a set n = n - {n} where id = {x}; rollback"),
                3 if i % 30 == 0 => "alter table log add column if not exists more text default 'm'; delete from log".into(),
                4 if i % 20 == 0 => "drop index if exists an; create index an on a(n, v)".into(),
                _ => format!(
                    "begin; update a set n = n - {n}, v = 'v{i}' where id = {x}; update a set n = n + {n} where id = {y};
                     insert into log(id, n) values ({i}, {n}); commit"
                ),
            };
            run(&mut s, &sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
            if next() % 4 == 0 {
                p.follow();
            }
            if i % 300 == 299 {
                p.follow();
                p.same();
            }
        }
        drop(ends);
        for r in readers {
            assert!(r.join().unwrap() > 3);
        }
    }

    /// A query keeps the place of a deleted row that a new one needs, until patience ends.
    #[test]
    fn queries_that_are_in_the_way() {
        let mut p = Pair::new(
            "create table t(id int primary key, v int); insert into t select g, g from generate_series(1, 200) g",
        );
        let cell = p.copy.sessions.open(5, 0, None, 9).unwrap();
        let mut old = Session::new(Arc::clone(&p.copy), Arc::clone(&cell), 5, Settings::new(true));
        cell.set(crate::monitor::Doing::IdleInTransaction);
        run(&mut old, "begin isolation level repeatable read; select 1").unwrap();
        let first = run(&mut old, "select count(*), sum(v) from t").unwrap();
        let mut s = session(&p.main, 1);
        p.repeater.as_mut().unwrap().patience = Duration::from_millis(50);
        let oldest = p.repeater.as_mut().unwrap().oldest();
        for i in 0..200 {
            run(&mut s, &format!("delete from t where id = {}", i + 1)).unwrap();
            run(&mut s, "vacuum").unwrap();
            run(&mut s, &format!("insert into t values ({}, 1)", i + 1000)).unwrap();
        }
        // The first server would keep these places free if it knew what is going on here.
        p.follow_until_conflict();
        assert_eq!(run(&mut old, "select count(*), sum(v) from t").unwrap(), first);
        assert_eq!(p.repeater.as_mut().unwrap().oldest(), oldest);
        let db = Arc::clone(&p.copy);
        std::thread::scope(|scope| {
            scope.spawn(|| p.follow());
            while db.sessions.watch(false) == 0 {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(cell.ended_by().unwrap().code, "40001");
            drop(old);
        });
        p.same();
        assert!(p.repeater.as_mut().unwrap().oldest() > oldest);
    }

    impl Pair {
        /// Take pieces of one record each as long as nothing has to wait.
        fn follow_until_conflict(&mut self) {
            let end = self.main.wal.flush().unwrap();
            loop {
                let from = self.copy.wal.position();
                if from == end {
                    panic!("nothing was in the way");
                }
                let raw = self.main.wal.read(from, end).unwrap();
                let (records, _) = scan(&raw);
                let n = records.iter().position(|r| r.op == Some(Op::Commit)).unwrap() + 1;
                let part = Part { raw: Arc::new(raw.clone()), records: records[..n].to_vec() };
                for r in part.records.iter().filter(|r| is_insert(r.op)) {
                    let (si, row, _) = inserted(&part.raw, r).unwrap();
                    let t = self.copy.table("t").unwrap();
                    if t.shard(si).occupied_until(row).is_some_and(|t| t > self.copy.tm.safe()) {
                        return;
                    }
                }
                let size = (records[n - 1].end() - from) as usize;
                self.repeater.as_mut().unwrap().take(raw[..size].to_vec(), |_| {}).unwrap();
            }
        }
    }
}
