//! Durable state on disk: a checkpoint, which has all tables as of one moment, and the WAL written since then.
//!
//! A checkpoint is `BPGCKPT4` followed by parts `[kind:u8][length:u64][crc32c:u32][content]`:
//!
//! - `H` position in the WAL and commit time of the snapshot
//! - `T` definition of a table and the next number of its serial column
//! - `S` a shard of the last table: `[shard:u32][rows:u64]`, then `[position:u32][values]` for each row
//! - `O` a schema, type, view, sequence or comment
//! - `C` conditions, foreign keys, identity and generated columns of the last table
//! - `X` definitions of the indexes; their contents are built again
//! - `Y` the same for indexes over expressions
//! - `E` the end; without it the file is incomplete
//!
//! Files without `O`, `C` and `Y` are the same as those of the Blood version, which refuses any other.
//!
//! The WAL is `pg_wal.log`. While a checkpoint is being written, the part before it is `pg_wal.old`.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering::*;
use std::time::Duration;

use crate::codec::{
    Reader, decode_col_def, decode_schema, decode_value, encode_schema, encode_value, put_u32, put_u64,
};
use crate::database::{Database, Options};
use crate::ddl::{encode_extras, encode_index, is_simple};
use crate::disk::{self, AtomicFile};
use crate::error::{PgError, Res, pg_err};
use crate::fail;
use crate::hash::{Map, Set, crc32c};
use crate::history::History;
use crate::numeric::Dec;
use crate::objects::{Kind, Object};
use crate::pool;
use crate::schema::{EXPR, IndexKind, IndexSchema, TableSchema, TypeId};
use crate::session::now_us;
use crate::shard::{KeyRef, Shard, Sight, View, is_key_type, local_row};
use crate::sync::lock;
use crate::table::{Index, SHARDS, Table, shard_of_key};
use crate::txn::{Slot, TxManager};
use crate::value::{Row, Value, coerce_col};
use crate::wal::{Op, Record, Wal, has_magic, is_strange, scan};

const MAGIC: &[u8; 8] = b"BPGCKPT4";
const PART_HEAD: usize = 13;
/// The WAL is read in pieces of this size.
const PIECE: usize = 1 << 24;
/// Shards that are decoded together.
const HELD: usize = 1 << 25;
/// But not fewer shards than this, so that large ones are decoded in parallel as well.
const TOGETHER: usize = 4;
/// Size of the WAL at which a checkpoint pays off, unless the last one was larger.
const WAL_LIMIT: u64 = 1 << 27;
pub const WAL_FILE: &str = "pg_wal.log";
pub const OLD_WAL: &str = "pg_wal.old";
pub const CHECKPOINT: &str = "checkpoint.bpg";

fn push_part(out: &mut Vec<u8>, kind: u8, content: &[u8]) {
    out.push(kind);
    put_u64(out, content.len() as u64);
    put_u32(out, crc32c(0, content));
    out.extend_from_slice(content);
}

fn damaged() -> PgError {
    pg_err("XX001", "the checkpoint file is damaged")
}

/// The rows of a shard as a snapshot sees them; empty if there are none.
fn encode_shard(t: &Table, cols: usize, si: usize, snap: u64) -> Vec<u8> {
    let (mut out, mut n) = (Vec::new(), 0u64);
    let view = View { tx: 0, snap };
    put_u32(&mut out, si as u32);
    put_u64(&mut out, 0);
    let mut bi = 0;
    loop {
        // One lock for each block, so that writers never wait for a whole shard.
        let sh = t.shard(si);
        let Some(b) = sh.blocks.get(bi) else { break };
        sh.each_visible(bi, view, |slot, sight| {
            n += 1;
            put_u32(&mut out, local_row(bi, slot) as u32);
            for (c, col) in b.cols.iter().enumerate().take(cols) {
                if sight == Sight::Current {
                    col.encode(slot, &mut out);
                } else {
                    encode_value(&sh.read(bi, slot, c, view), &mut out);
                }
            }
        });
        bi += 1;
    }
    if n == 0 {
        return Vec::new();
    }
    out[4..12].copy_from_slice(&n.to_le_bytes());
    out
}

/// The database as of one moment: its definitions, and a snapshot that keeps all versions of rows as they were then.
/// Whatever changes afterwards, also in the definitions, does not change this.
pub struct Picture {
    tm: Arc<TxManager>,
    slot: Slot,
    snap: u64,
    /// The position in the WAL up to which everything is in it.
    pub lsn: u64,
    /// Schemas, types, views and the like, as they are written.
    objects: Vec<Vec<u8>>,
    /// Tables with their definitions and the next number of their serial column.
    tables: Vec<(Arc<Table>, Arc<TableSchema>, i64)>,
    indexes: Vec<IndexSchema>,
}

impl Drop for Picture {
    fn drop(&mut self) {
        self.tm.unpin(self.slot);
        self.tm.release_slot(self.slot);
    }
}

/// What recovery has found out so far.
#[derive(Debug, Default)]
pub(crate) struct Found {
    /// Where the WAL goes on.
    pub lsn: u64,
    time: u64,
    pub max_table: u32,
    pub max_index: u32,
    pub max_tx: u64,
    /// Where `pg_wal.old` ends.
    old_end: u64,
    /// Transactions whose end is not in the WAL, and where their records are.
    pub open: Map<u64, Vec<Range<u64>>>,
}

impl Found {
    /// Note that there is a record of a transaction that is not complete yet.
    pub fn note(&mut self, tx: u64, record: &Record) {
        let all = self.open.entry(tx).or_default();
        match all.last_mut().filter(|last| last.end == record.lsn) {
            Some(last) => last.end = record.end(),
            None => all.push(record.lsn..record.end()),
        }
    }
}

/// Decode an index definition. `single`: as versions wrote it that only knew indexes over one column.
fn decode_index(r: &mut Reader, single: bool, with_exprs: bool) -> Res<IndexSchema> {
    let (id, table_id) = (r.u32()?, r.u32()?);
    let n = if single { 1 } else { r.u32()? };
    let cols = (0..n).map(|_| Ok(r.u32()? as usize)).collect::<Res<Vec<_>>>()?;
    let unique = r.u8()? != 0;
    let kind = if r.u8()? != 0 { IndexKind::Hash } else { IndexKind::BTree };
    let more = if single { 0 } else { r.u8()? };
    let name = r.str()?.to_owned();
    let pred = if more & 2 != 0 { r.str()?.to_owned() } else { String::new() };
    let n = if with_exprs { cols.iter().filter(|c| **c >= EXPR).count() } else { 0 };
    let exprs = (0..n).map(|_| Ok(r.str()?.to_owned())).collect::<Res<Vec<_>>>()?;
    let primary = more & 1 != 0;
    let order = if more & 0x80 != 0 {
        r.bytes()?.to_vec()
    } else if more & 0x78 != 0 {
        let of = |i| if i < 2 { more >> (3 + 2 * i) & 3 } else { 0 };
        (0..cols.len()).map(of).collect()
    } else {
        Vec::new()
    };
    Ok(IndexSchema {
        id,
        name,
        table_id,
        table_name: String::new(),
        cols,
        unique,
        kind,
        primary,
        pred,
        exprs,
        plain: more & 4 != 0,
        order,
    })
}

/// Early versions stored dates, times and numbers as plain integers and texts.
fn upgrade(v: Value, ty: TypeId) -> Value {
    match (ty, v) {
        (TypeId::Date, Value::Int(us)) => Value::Date(us.div_euclid(crate::datetime::DAY_US)),
        (TypeId::Timestamp, Value::Int(us)) => Value::Ts(us),
        (TypeId::Timestamptz, Value::Int(us)) => Value::TsTz(us),
        (TypeId::Numeric, v @ (Value::Int(_) | Value::Text(_) | Value::Float(_))) => {
            v.as_dec().map_or(Value::Null, |d: Dec| Value::num(&d))
        }
        (_, v) => v,
    }
}

/// The shard of a row without a place of its own. `n` counts the rows.
pub fn insert_shard(s: &TableSchema, row: &[Value], n: usize) -> usize {
    s.pk_col.and_then(|c| KeyRef::of(&row[c])).map_or(n % SHARDS, shard_of_key)
}

/// Read the next piece of a WAL file: its complete and valid records, and where they end.
pub fn read_wal(f: &File, at: &mut u64, size: u64) -> io::Result<Option<(Vec<u8>, Vec<Record>)>> {
    let mut want = PIECE as u64;
    loop {
        let n = want.min(size - *at);
        let mut buf = vec![0; n as usize];
        f.read_exact_at(&mut buf, *at)?;
        let (records, end) = scan(&buf);
        if end > 0 {
            *at += end as u64;
            return Ok(Some((buf, records)));
        }
        // The end, possibly with zeros written ahead of the records. A single record can be longer than a piece.
        if !has_magic(&buf) || n < want {
            return Ok(None);
        }
        want *= 4;
    }
}

impl Database {
    /// Open the database in `dir`, or begin one: load the checkpoint and repeat what the WAL has beyond it.
    pub fn open(dir: &Path, name: &str, sync: bool, options: Options) -> Res<Database> {
        Ok(Self::recover(dir, name, sync, options)?.0)
    }

    /// The same, and what has come to light on the way.
    pub(crate) fn recover(dir: &Path, name: &str, sync: bool, options: Options) -> Res<(Database, Found)> {
        fs::create_dir_all(dir)?;
        // A server that ended while it wrote a checkpoint leaves a file as large as the database behind.
        disk::remove_leftovers(dir, &[CHECKPOINT, WAL_FILE])?;
        let mut db = Database::memory(name, options);
        let history = History::read(dir)?;
        db.prepare(|s| (s.dir, s.sync) = (Some(dir.to_owned()), sync));
        *lock(&db.history) = history;
        let mut found = Found { time: 1, ..Found::default() };
        let mut kept = 0;
        let path = dir.join(CHECKPOINT);
        if disk::size(&path)?.is_some() {
            db.load_checkpoint(&path, &mut found)?;
        }
        // `pg_wal.old` is there if a checkpoint was not finished: it comes first.
        let (old, live) = (dir.join(OLD_WAL), dir.join(WAL_FILE));
        if let Some(size) = disk::size(&old)? {
            db.replay(&old, true, &mut found)?;
            found.old_end = found.lsn;
            kept += size;
        }
        if disk::size(&live)?.is_some() {
            db.replay(&live, false, &mut found)?;
            kept += disk::size(&live)?.unwrap_or(0);
        }
        db.tm.recovered(found.time);
        db.bind_all();
        for t in db.tables() {
            for si in 0..SHARDS {
                let mut sh = t.shard_mut(si);
                sh.find_free();
                sh.tighten();
            }
            t.count_rows();
            t.rebuild_indexes();
            t.settle_serial();
        }
        db.go_on_behind(&found);
        let wal = Wal::open(&live, found.lsn, sync, kept, Arc::clone(&db.tm))?;
        db.prepare(|s| s.wal = wal);
        if disk::size(&old)?.is_some() {
            db.wal.set_old_end(found.old_end);
        }
        Ok((db, found))
    }

    /// New tables, indexes and transactions get numbers that the WAL does not have.
    pub(crate) fn go_on_behind(&self, found: &Found) {
        self.tm.next_table.fetch_max(found.max_table + 1, SeqCst);
        self.tm.next_index.fetch_max(found.max_index + 1, SeqCst);
        // Transactions that the WAL has without their end must not be completed by a new one with the same number.
        self.tm.skip_tx(found.max_tx);
    }

    /// Give everything its meaning that is kept as text: types, conditions, expressions. A definition can refer to
    /// another one that comes later, so this waits until all of them are there.
    fn bind_all(&self) {
        // What was derived from definitions on the way may be out of date.
        self.changed();
        for t in self.tables() {
            self.bind_kept_table(&t);
        }
        self.mark_unfilled();
        self.changed();
    }

    /// The same for what is there already, and may not fit any more.
    pub(crate) fn bind_kept_table(&self, t: &Table) {
        let mut s = TableSchema::clone(&t.schema());
        let mut indexes = t.indexes_mut();
        self.bind_kept(&mut s, &indexes.iter().map(|ix| ix.schema.clone()).collect::<Vec<_>>());
        for ix in indexes.iter_mut().filter(|ix| ix.has_text()) {
            self.refresh_index(ix, &s);
        }
        drop(indexes);
        t.alter(|old| *old = s);
    }

    /// What the texts of a table mean, after something that they name has changed. The caller holds it.
    pub(crate) fn bind_table(&self, t: Arc<Table>) -> Res<()> {
        let t = self.to_change(t, false);
        let mut s = TableSchema::clone(&t.schema());
        self.bind_schema(&mut s)?;
        for ix in t.indexes_mut().iter_mut().filter(|ix| ix.has_text()) {
            self.refresh_index(ix, &s);
        }
        t.alter(|old| *old = s);
        Ok(())
    }

    /// The same for a copy in which another server's definitions have changed: for the tables that are new in it, and
    /// if there are new types or functions, for all tables that can depend on them.
    pub(crate) fn bind_changed(&self) {
        let Some(f) = self.as_fork() else { return };
        self.changed();
        let (tables, objects) = f.changes();
        for t in self.tables() {
            let s = t.schema();
            let texts = !s.checks.is_empty()
                || s.cols.iter().any(|c| !c.is_built_in() || c.generated.is_some())
                || t.indexes().iter().any(Index::has_text);
            if tables.contains(&t.id) || objects && texts {
                self.bind_kept_table(&self.to_change(t, false));
            }
        }
        self.mark_unfilled();
        self.changed();
    }

    // ---- writing a checkpoint

    /// Hold on to everything as it is now. Nobody may be writing. `lsn` is the position of the next record in the WAL.
    fn picture(&self, lsn: u64) -> Picture {
        let snap = self.tm.latest();
        let slot = self.tm.claim_slot();
        self.tm.pin_at(slot, snap);
        let encoded = |o: &Arc<Object>| {
            let mut def = Vec::new();
            o.encode(&mut def);
            def
        };
        let lasting = self.tables().into_iter().filter(|t| !t.is_temp);
        let tables: Vec<_> = lasting.map(|t| (Arc::clone(&t), t.schema(), t.saved_serial())).collect();
        let of = |t: &Arc<Table>| t.indexes().iter().map(|ix| ix.schema.clone()).collect::<Vec<_>>();
        let mut indexes: Vec<IndexSchema> = tables.iter().flat_map(|t| of(&t.0)).collect();
        indexes.sort_by_key(|ix| ix.id);
        let objects = self.objects().iter().map(encoded).collect();
        Picture { tm: Arc::clone(&self.tm), slot, snap, lsn, objects, tables, indexes }
    }

    /// Write everything that is committed to a new checkpoint and drop the WAL that it replaces. Others only wait
    /// while the snapshot is taken.
    pub fn checkpoint(&self) -> Res<()> {
        let (start, r) = (now_us(), self.make_checkpoint());
        let mut c = lock(&self.checkpoints);
        match &r {
            Ok(true) => {
                let now = now_us();
                (c.done, c.last_us, c.took_us) = (c.done + 1, now, now - start);
            }
            Ok(false) => {}
            Err(_) => c.failures += 1,
        }
        r.map(|_| ())
    }

    /// False: there was none to make.
    fn make_checkpoint(&self) -> Res<bool> {
        let Some(dir) = &self.dir else { return Ok(false) };
        let closed = self.tm.close();
        // A bulk load has rows in the WAL before its commit. They would be in the part that is dropped, so everything
        // stays as it is, and the next checkpoint catches up.
        if self.tm.streaming.load(SeqCst) != 0 {
            return Ok(false);
        }
        let p = self.picture(self.wal.rotate()?);
        closed.open();
        let size = write_checkpoint(&p, dir)?;
        drop(p);
        self.checkpoint_size.store(size, Relaxed);
        // The archive needs a moment for the rest of the old part. If it cannot get it done, the part stays, and the
        // next checkpoint tries again.
        for _ in 0..30 {
            if !self.wal.old_is_wanted() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if !self.wal.old_is_wanted() {
            self.wal.drop_old()?;
        }
        Ok(true)
    }

    /// Sequences set numbers aside, which are lost if the server crashes. Before it ends, they give them back.
    pub fn settle_counters(&self) -> Res<()> {
        // The WAL of a server that follows another one has nothing that the other one has not written.
        if self.dir.is_none() || self.follow.is_active() {
            return Ok(());
        }
        for t in self.tables().iter().filter(|t| !t.is_temp) {
            if let Some(next) = t.give_back_serial() {
                self.set_serial(t, next)?;
            }
        }
        for o in self.objects() {
            if let Kind::Sequence(s) = &o.kind
                && let Some((last, called)) = s.give_back()
            {
                self.log_place(o.id, last, called)?;
            }
        }
        Ok(())
    }

    /// The end of a server or command: nothing may be changed any more.
    pub fn close(&self) -> Res<()> {
        self.settle_counters()?;
        Ok(self.wal.close()?)
    }

    /// Is there so much of it that servers that need its beginning should rather begin again with a copy?
    pub fn wal_piles_up(&self) -> bool {
        self.wal.old_is_wanted() && self.wal.since_checkpoint() > 8 * self.checkpoint_size.load(Relaxed).max(WAL_LIMIT)
    }

    /// Has the WAL grown so much that a checkpoint pays off?
    pub fn checkpoint_due(&self) -> bool {
        // As long as the archive does not work, a checkpoint would not free anything.
        !self.wal.old_is_wanted() && self.wal.since_checkpoint() > self.checkpoint_size.load(Relaxed).max(WAL_LIMIT)
    }

    /// Everything that is committed now, in such a way that the WAL from there on can be repeated. With `whole`, rows of a
    /// bulk load are not in the WAL before it while the commit is behind it: that waits until there is none.
    pub fn picture_now(&self, whole: bool) -> Res<Picture> {
        for _ in 0..600 {
            let closed = self.tm.close();
            if whole && self.tm.streaming.load(SeqCst) != 0 {
                drop(closed);
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            let p = self.picture(self.wal.position());
            drop(closed);
            // What is in it must not be lost in the WAL.
            self.wal.flush()?;
            return Ok(p);
        }
        Err(pg_err("55P03", "a bulk load does not end"))
    }

    /// Write everything that is committed now to the new directory `dir`, which then is a complete data directory.
    /// Returns its size and the position in the WAL at which it was made.
    pub fn backup(&self, dir: &Path) -> Res<(u64, u64)> {
        fs::create_dir_all(dir)?;
        // Without an archive the WAL does not matter.
        let p = self.picture_now(self.options.archive)?;
        Ok((write_checkpoint(&p, dir)?, p.lsn))
    }

    // ---- loading a checkpoint

    fn load_checkpoint(&self, path: &Path, found: &mut Found) -> Res<()> {
        let f = File::open(path)?;
        let size = f.metadata()?.len();
        self.checkpoint_size.store(size, Relaxed);
        let mut magic = [0; 8];
        if size < 8 {
            return Err(damaged());
        }
        f.read_exact_at(&mut magic, 0)?;
        if &magic != MAGIC {
            return self.load_old_checkpoint(&fs::read(path)?, found);
        }
        let mut at = 8;
        let mut table: Option<Arc<Table>> = None;
        let (mut shards, mut held) = (Vec::new(), 0);
        loop {
            let mut head = [0; PART_HEAD];
            if at + PART_HEAD as u64 > size {
                return Err(damaged());
            }
            f.read_exact_at(&mut head, at)?;
            let mut r = Reader::new(&head);
            let (kind, len, crc) = (r.u8()?, r.u64()?, r.u32()?);
            at += PART_HEAD as u64;
            if len > size - at {
                return Err(damaged());
            }
            // Decode what was collected before the next table begins, or if it is a lot.
            if !shards.is_empty() && (kind != b'S' || held > HELD && shards.len() >= TOGETHER) {
                load_shards(table.as_ref().ok_or_else(damaged)?, std::mem::take(&mut shards), found.time)?;
                held = 0;
            }
            let mut body = vec![0; len as usize];
            f.read_exact_at(&mut body, at)?;
            at += len;
            if kind == b'S' {
                // The checksum is for the threads that decode the shards.
                held += body.len();
                shards.push((body, crc));
                continue;
            }
            if crc32c(0, &body) != crc {
                return Err(damaged());
            }
            let mut r = Reader::new(&body);
            match kind {
                b'H' => (found.lsn, found.time) = (r.u64()?, r.u64()?.max(1)),
                b'T' => {
                    let schema = decode_schema(&mut r)?;
                    found.max_table = found.max_table.max(schema.id);
                    let t = self.enter_table(Table::new(schema));
                    t.set_serial(r.i64()?);
                    table = Some(t);
                }
                b'O' => self.load_object(Object::decode(&mut r)?),
                b'C' => self.apply_extras(table.as_ref().ok_or_else(damaged)?, &mut r)?,
                b'X' | b'Y' => {
                    for _ in 0..r.u32()? {
                        let ix = decode_index(&mut r, false, kind == b'Y')?;
                        found.max_index = found.max_index.max(ix.id);
                        self.attach_index(ix);
                    }
                }
                b'E' => return Ok(()),
                _ => return Err(damaged()),
            }
        }
    }

    /// Checkpoints of versions 1 to 3, from earlier releases.
    fn load_old_checkpoint(&self, raw: &[u8], found: &mut Found) -> Res<()> {
        let version = match raw.get(..8) {
            Some(b"BPGCKPT1") => 1,
            Some(b"BPGCKPT2") => 2,
            Some(b"BPGCKPT3") => 3,
            _ => fail!("XX000", "this is not a checkpoint of bloodpg"),
        };
        let (body, crc) = raw.split_last_chunk::<4>().filter(|(b, _)| b.len() >= 8).ok_or_else(damaged)?;
        if crc32c(0, body) != u32::from_le_bytes(*crc) {
            return Err(damaged());
        }
        let mut r = Reader::new(&body[8..]);
        (found.lsn, found.time) = (r.u64()?, r.u64()?.max(1));
        for _ in 0..r.u32()? {
            let schema = decode_schema(&mut r)?;
            found.max_table = found.max_table.max(schema.id);
            let (serial, rows) = (r.i64()?, r.u64()?);
            let t = self.enter_table(Table::new(schema));
            t.set_serial(serial);
            let schema = t.schema();
            for n in 0..rows as usize {
                let place = if version == 3 { Some(r.u64()?) } else { None };
                let row: Row =
                    schema.cols.iter().map(|c| Ok(upgrade(decode_value(&mut r)?, c.ty))).collect::<Res<_>>()?;
                match place {
                    Some(p) => {
                        let (si, local) = split_place(p);
                        t.shard_mut(si).place(&schema, &row, local, found.time);
                    }
                    None => {
                        t.shard_mut(insert_shard(&schema, &row, n)).insert(&schema, &row, 0, found.time);
                    }
                }
            }
        }
        if version > 1 {
            for _ in 0..r.u32()? {
                let ix = decode_index(&mut r, version == 2, false)?;
                found.max_index = found.max_index.max(ix.id);
                self.attach_index(ix);
            }
        }
        Ok(())
    }

    /// Enter an index definition unless it is known already. During recovery its contents follow at the end.
    fn attach_index(&self, mut ix: IndexSchema) {
        let Some(t) = self.table_by_id(ix.table_id) else { return };
        let schema = t.schema();
        let wrong = |c: &usize| *c >= schema.cols.len() && !(EXPR..EXPR + ix.exprs.len()).contains(c);
        if ix.cols.is_empty() || ix.cols.iter().any(wrong) || self.index_table(&ix.name).is_some() {
            return;
        }
        ix.table_name.clone_from(&schema.name);
        let t = self.to_change(t, false);
        if ix.primary {
            t.alter(|s| ix.cols.iter().for_each(|c| s.cols[*c].nullable = false));
        }
        let mut ix = Index::new(ix, &schema, None, Vec::new());
        self.refresh_index(&mut ix, &schema);
        if self.as_fork().is_some() {
            t.fill(&mut ix, true);
        }
        self.enter_index(&t, ix);
    }

    fn load_object(&self, o: Object) {
        self.tm.next_object.fetch_max(o.id + 1, SeqCst);
        self.enter_object(o);
    }

    // ---- repeating the WAL

    /// Apply everything that a WAL file has beyond the checkpoint. The torn end of the last file is cut off; a
    /// `complete` file must be valid to its end.
    fn replay(&self, path: &Path, complete: bool, found: &mut Found) -> Res<()> {
        let f = OpenOptions::new().read(true).write(true).open(path)?;
        let size = f.metadata()?.len();
        // First check every record and find the transactions that were never committed.
        let mut open: Set<u64> = Set::default();
        let (mut at, mut end) = (0, 0);
        while let Some((_, records)) = read_wal(&f, &mut at, size)? {
            let mut last = 0;
            for r in records.iter().filter(|r| r.tx != 0) {
                found.max_tx = found.max_tx.max(r.tx);
                if r.op == Some(Op::Commit) {
                    open.remove(&r.tx);
                    last = 0;
                } else if r.tx != last {
                    open.insert(r.tx);
                    last = r.tx;
                }
            }
            end = records.last().map_or(end, Record::end);
        }
        found.open = Map::default();
        if at < size {
            if complete {
                fail!(
                    "XX001",
                    "{OLD_WAL} is damaged; restore a backup or remove the file to accept losing the changes after the \
                     damage"
                );
            }
            f.set_len(at)?;
            f.sync_all()?;
        }
        // Then apply them: definitions alone, rows in parallel.
        let size = at;
        at = 0;
        while let Some((raw, records)) = read_wal(&f, &mut at, size)? {
            let raw = Arc::new(raw);
            let mut rows: Vec<Record> = Vec::new();
            for r in records {
                if r.op != Some(Op::Abort) && open.contains(&r.tx) {
                    found.note(r.tx, &r);
                }
                if r.op == Some(Op::Abort) {
                    found.open.remove(&r.tx);
                }
                if r.lsn < found.lsn || r.op == Some(Op::Commit) || open.contains(&r.tx) {
                    continue;
                }
                if r.tx != 0 && r.op.is_some_and(Op::is_row) {
                    rows.push(r);
                    continue;
                }
                self.replay_rows(&raw, std::mem::take(&mut rows), found.time)?;
                self.replay_definition(&raw[r.body.clone()], r.op, &open, found)?;
            }
            self.replay_rows(&raw, rows, found.time)?;
        }
        found.lsn = found.lsn.max(end);
        Ok(())
    }

    fn replay_rows(&self, raw: &Arc<Vec<u8>>, records: Vec<Record>, time: u64) -> Res<()> {
        if records.is_empty() {
            return Ok(());
        }
        let ways = if records.len() < 1000 { 1 } else { pool::width() };
        let mut tables: Map<u32, Option<Arc<Table>>> = Map::default();
        // Every shard has its changes in their order; different shards do not depend on each other.
        type Change = (Arc<Table>, Op, std::ops::Range<usize>);
        let mut lists: Vec<Vec<Change>> = vec![Vec::new(); SHARDS];
        for r in records {
            let mut body = Reader::new(&raw[r.body.clone()]);
            let (id, place) = (body.u32()?, body.u64()?);
            let Some(t) = tables.entry(id).or_insert_with(|| self.table_by_id(id)) else { continue };
            let Some(op) = r.op else { fail!("XX001", "the WAL was written by a later version of bloodpg") };
            let si = match op {
                Op::InsertAt | Op::InsertMany => split_place(place).0,
                _ => place as usize % SHARDS,
            };
            lists[si].push((Arc::clone(t), op, r.body));
        }
        let (raw, lists) = (Arc::clone(raw), Arc::new(lists));
        let done = pool::map(SHARDS, ways, move |si| {
            let mut vals = Row::new();
            for group in lists[si].chunk_by(|a, b| Arc::ptr_eq(&a.0, &b.0)) {
                let t = &group[0].0;
                let schema = t.schema();
                let mut serial = 0;
                let mut sh = t.shard_mut(si);
                for (_, op, body) in group {
                    replay_row(&mut sh, &schema, *op, &raw[body.clone()], time, &mut vals, &mut serial)?;
                }
                if serial > 0 {
                    t.skip_serial(serial);
                }
            }
            Ok(())
        });
        done.into_iter().collect()
    }

    /// Repeat a change of definitions.
    pub(crate) fn replay_definition(&self, body: &[u8], op: Option<Op>, open: &Set<u64>, found: &mut Found) -> Res<()> {
        let mut r = Reader::new(body);
        let Some(op) = op else { fail!("XX001", "the WAL was written by a later version of bloodpg") };
        match op {
            Op::CreateTable if is_strange(Some(op), body) => return Ok(()),
            Op::CreateTable => {
                let schema = decode_schema(&mut r)?;
                found.max_table = found.max_table.max(schema.id);
                if self.table_by_id(schema.id).is_none() {
                    self.enter_table(Table::new(schema));
                }
                return Ok(());
            }
            Op::SetObject => {
                self.load_object(Object::decode(&mut r)?);
                return Ok(());
            }
            Op::DropObject => {
                self.remove_object(r.u32()?);
                return Ok(());
            }
            Op::SetSequence => {
                let (id, last, called) = (r.u32()?, r.i64()?, r.u8()? != 0);
                // One that is not known was made by a transaction whose end says where it stands.
                if let Some(Kind::Sequence(s)) = self.object_by_id(id).map(|o| o.kind.clone()) {
                    s.set(last, called);
                }
                return Ok(());
            }
            Op::CreateIndex | Op::CreateIndex2 | Op::CreateIndex3 => {
                let ix = decode_index(&mut r, op == Op::CreateIndex, op == Op::CreateIndex3)?;
                found.max_index = found.max_index.max(ix.id);
                self.attach_index(ix);
                return Ok(());
            }
            Op::DropIndex => {
                let name = r.str()?;
                if let Some(t) = self.index_table(name) {
                    self.to_change(t, false);
                    self.remove_index(name);
                }
                return Ok(());
            }
            _ => {}
        }
        let Some(t) = self.table_by_id(r.u32()?) else { return Ok(()) };
        // In a copy, others go on with the table as it was: what follows changes one of its own.
        let t = match op {
            Op::DropTable | Op::Truncate | Op::AddPrimaryKey => t,
            _ => {
                self.to_change(t, matches!(op, Op::AddColumn | Op::DropPrimaryKey | Op::DropColumn | Op::RetypeColumn))
            }
        };
        match op {
            Op::DropTable => self.remove_table(&t),
            Op::Truncate => drop(self.to_empty(t)),
            Op::AddColumn => {
                let col = decode_col_def(&mut r)?;
                let left = body.len() - r.pos();
                let fill = if left > 0 { decode_value(&mut r)? } else { coerce_col(col.default.clone(), &col)? };
                // A transaction that belongs to this change was not completed: then the change did not happen.
                let whole = body.len() - r.pos() < 8 || !open.contains(&r.u64()?);
                // A checkpoint can contain the change already.
                if whole && t.schema().cols.iter().all(|c| c.name != col.name) {
                    t.add_column(col, &fill, None);
                }
            }
            Op::AddPrimaryKey => {
                let col = r.u32()? as usize;
                let schema = t.schema();
                if schema.pk_col != Some(col) && schema.cols.get(col).is_some_and(|c| is_key_type(c.ty)) {
                    t.count_rows();
                    let Some((schema, shards)) = t.divide_by(col) else {
                        fail!("XX001", "the primary key of \"{}\" in the WAL does not fit its rows", schema.name);
                    };
                    self.to_empty(t).set_key(schema, shards);
                }
            }
            Op::DropPrimaryKey => t.drop_key(),
            Op::DropColumn => self.apply_drop_column(&t, r.str()?),
            Op::RenameColumn => {
                let (old, new) = (r.str()?, r.str()?);
                if let Some(c) = t.schema().find_col(old) {
                    t.alter(|s| new.clone_into(&mut s.cols[c].name));
                }
            }
            Op::RenameTable => self.rename(&t, r.str()?),
            Op::SetExtras => self.apply_extras(&t, &mut r)?,
            Op::RetypeColumn => {
                let (c, col) = (r.u32()? as usize, decode_col_def(&mut r)?);
                if c < t.schema().cols.len() {
                    t.retype_column(c, col, &Map::default());
                }
            }
            Op::SetSerial => t.set_serial(r.i64()?),
            Op::SetColumn => {
                let (c, col) = (r.u32()? as usize, decode_col_def(&mut r)?);
                t.alter(|s| {
                    if let Some(old) = s.cols.get_mut(c) {
                        *old = col;
                    }
                });
            }
            _ => {}
        }
        Ok(())
    }
}

/// Returns the size of the file.
fn write_checkpoint(p: &Picture, dir: &Path) -> io::Result<u64> {
    let mut f = AtomicFile::create(&dir.join(CHECKPOINT))?;
    let size = p.write(&mut |part| f.write(part))?;
    f.commit()?;
    Ok(size)
}

impl Picture {
    /// Pass a whole checkpoint to `sink`, piece by piece. Returns its size.
    pub fn write(&self, sink: &mut dyn FnMut(&[u8]) -> io::Result<()>) -> io::Result<u64> {
        let (mut out, mut size) = (MAGIC.to_vec(), 0);
        let mut head = Vec::new();
        put_u64(&mut head, self.lsn);
        put_u64(&mut head, self.snap);
        push_part(&mut out, b'H', &head);
        let mut flush = |out: &mut Vec<u8>, least: usize| {
            if out.len() >= least {
                size += out.len() as u64;
                sink(out)?;
                out.clear();
            }
            Ok::<(), io::Error>(())
        };
        self.objects.iter().for_each(|def| push_part(&mut out, b'O', def));
        for (t, schema, serial) in &self.tables {
            let mut def = Vec::new();
            encode_schema(schema, &mut def);
            put_u64(&mut def, *serial as u64);
            push_part(&mut out, b'T', &def);
            if schema.has_extras() {
                let mut extras = Vec::new();
                encode_extras(schema, &mut extras);
                push_part(&mut out, b'C', &extras);
            }
            let (cols, snap) = (schema.cols.len(), self.snap);
            let ways = (t.estimate() / 8192).clamp(1, 8);
            // A few shards at a time, so that it does not take much memory.
            for first in (0..SHARDS).step_by(8) {
                let t = Arc::clone(t);
                for part in pool::map(8, ways, move |k| encode_shard(&t, cols, first + k, snap)) {
                    if !part.is_empty() {
                        push_part(&mut out, b'S', &part);
                        flush(&mut out, 1 << 20)?;
                    }
                }
            }
        }
        let (plain, special): (Vec<&IndexSchema>, Vec<&IndexSchema>) =
            self.indexes.iter().partition(|ix| is_simple(ix));
        for (kind, defs) in [(b'X', plain), (b'Y', special)] {
            if kind == b'Y' && defs.is_empty() {
                continue;
            }
            let mut part = Vec::new();
            put_u32(&mut part, defs.len() as u32);
            defs.iter().for_each(|ix| encode_index(ix, &mut part));
            push_part(&mut out, kind, &part);
        }
        push_part(&mut out, b'E', b"");
        flush(&mut out, 0)?;
        Ok(size)
    }
}

/// Shard and position of a row in 64 bits, as the WAL has them.
pub fn split_place(p: u64) -> (usize, usize) {
    ((p >> 48) as usize % SHARDS, (p & 0xffff_ffff_ffff) as usize)
}

/// The other way round.
pub fn join_place(shard: usize, row: usize) -> u64 {
    (shard as u64) << 48 | row as u64
}

fn load_shards(t: &Arc<Table>, shards: Vec<(Vec<u8>, u32)>, time: u64) -> Res<()> {
    let (t, shards) = (Arc::clone(t), Arc::new(shards));
    let ways = if shards.iter().map(|s| s.0.len()).sum::<usize>() < 1 << 18 { 1 } else { pool::width() };
    let done = pool::map(shards.len(), ways, move |i| {
        let (raw, crc) = &shards[i];
        if crc32c(0, raw) != *crc {
            return Err(damaged());
        }
        let schema = t.schema();
        let mut r = Reader::new(raw);
        let (si, n) = (r.u32()? as usize, r.u64()?);
        if si >= SHARDS {
            return Err(damaged());
        }
        let mut sh = t.shard_mut(si);
        if schema.pk_col.is_some_and(|c| schema.cols[c].ty.is_int()) {
            sh.reserve_int_keys(n as usize);
        }
        let mut row = Row::new();
        for _ in 0..n {
            let local = r.u32()? as usize;
            row.clear();
            for _ in &schema.cols {
                row.push(decode_value(&mut r)?);
            }
            sh.place(&schema, &row, local, time);
        }
        Ok(())
    });
    done.into_iter().collect()
}

/// Repeat the change of a row. `body` begins with the table and the place.
fn replay_row(
    sh: &mut Shard,
    s: &TableSchema,
    op: Op,
    body: &[u8],
    time: u64,
    vals: &mut Row,
    serial: &mut i64,
) -> Res<()> {
    let mut r = Reader::new(body);
    let (_, place) = (r.u32()?, r.u64()?);
    match op {
        Op::Insert | Op::InsertAt | Op::InsertMany => {
            let n = r.u32()? as usize;
            let rows = if op == Op::InsertMany { r.u32()? as usize } else { 1 };
            for i in 0..rows {
                vals.clear();
                for c in 0..n {
                    let mut v = decode_value(&mut r)?;
                    if let Some(col) = s.cols.get(c) {
                        if op == Op::Insert {
                            v = upgrade(v, col.ty);
                        }
                        if let (true, Value::Int(x)) = (col.is_serial, &v) {
                            *serial = (*serial).max(*x);
                        }
                    }
                    vals.push(v);
                }
                if op == Op::Insert {
                    vals.resize(s.cols.len(), Value::Null);
                    sh.insert(s, vals, 0, time);
                } else {
                    sh.place(s, vals, split_place(place).1 + i, time);
                }
            }
        }
        Op::Update | Op::Delete => {
            let row = r.u64()? as usize;
            if sh.locate(row).is_none() {
                return Ok(());
            }
            if op == Op::Delete {
                sh.delete(s, row, 0, time);
                return Ok(());
            }
            for _ in 0..r.u32()? {
                let (c, v) = (r.u32()? as usize, decode_value(&mut r)?);
                if let Some(col) = s.cols.get(c) {
                    if let (true, Value::Int(x)) = (col.is_serial, &v) {
                        *serial = (*serial).max(*x);
                    }
                    sh.replay_update(row, c, &upgrade(v, col.ty), time);
                }
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::testing::TempDir;
    use crate::session::{Session, Settings};

    fn open(dir: &Path) -> Arc<Database> {
        Arc::new(Database::open(dir, "x", true, Options::default()).unwrap())
    }

    fn run(db: &Arc<Database>, sql: &str) -> Vec<String> {
        let mut s = Session::new(Arc::clone(db), Arc::default(), 1, Settings::new(true));
        let mut all = s.exec_sql(sql.as_bytes()).unwrap();
        let rows = all.pop().unwrap().rows;
        rows.iter().map(|r| r.iter().map(Value::to_text).collect::<Vec<_>>().join("|")).collect()
    }

    /// Whatever is committed while a checkpoint is being written, also by changes of definitions, comes from the WAL.
    /// Older versions could drop a function that a table still used. That must not keep the server from starting.
    #[test]
    fn a_table_that_does_not_fit_any_more_can_be_read() {
        let dir = TempDir::create();
        let db = open(&dir.0);
        let session = |db: &Arc<Database>| Session::new(Arc::clone(db), Arc::default(), 1, Settings::new(false));
        let mut s = session(&db);
        s.exec_sql(
            b"create function norm(t text) returns text language sql immutable as 'select lower(t)';
              create table words(w text, n text generated always as (norm(w)) stored, check (norm(w) <> 'bad'));
              create index on words(norm(w)); create table other(a int); insert into words values ('A')",
        )
        .unwrap();
        let id = db.objects().iter().find(|o| o.name.starts_with("norm(")).unwrap().id;
        db.drop_object(id).unwrap();
        drop((s, db));

        let db = open(&dir.0);
        let mut s = session(&db);
        let text = |r: Vec<Value>| r.iter().map(Value::to_text).collect::<Vec<_>>().join("|");
        let mut run = |sql: &str| match s.exec_sql(sql.as_bytes()) {
            Ok(mut r) => r.pop().unwrap().rows.into_iter().map(text).collect::<Vec<_>>().join(" "),
            Err(e) => e.code.to_owned(),
        };
        assert_eq!(run("select * from words"), "A|a");
        assert_eq!(run("insert into other values (1) returning a"), "1");
        for change in ["insert into words values ('B')", "update words set w = 'B'", "delete from words"] {
            assert_eq!(run(change), "55000", "{change}");
        }
        // Either what is missing comes back, or what needs it goes.
        let drop = "begin; alter table words drop column n; alter table words drop constraint words_w_check";
        assert_eq!(run(drop), "");
        assert_eq!(run("insert into words values ('B')"), "55000", "the index is still there");
        assert_eq!(run("rollback"), "");
        assert_eq!(run(drop), "");
        assert_eq!(run("drop index words_norm_idx; insert into words values ('B') returning *"), "B");
        assert_eq!(run("rollback"), "");
        assert_eq!(run("create function norm(t text) returns text language sql immutable as 'select upper(t)'"), "");
        assert_eq!(run("insert into words values ('b') returning *"), "b|B");
        assert_eq!(run("insert into words values ('bad') returning n"), "BAD");
        assert_eq!(run("drop function norm(text)"), "2BP01");
    }

    #[test]
    fn definitions_change_during_a_checkpoint() {
        let dir = TempDir::create();
        let db = open(&dir.0);
        run(
            &db,
            "create table t(a int primary key, b int, c text, d int); create table gone(x int); create table u(x int);
             create sequence s; create view v as select a from t; create index i on t(d);
             insert into t select g, g, 'c' || g, g from generate_series(1, 300) g; insert into u values (1), (2);
             select nextval('s')",
        );
        // As `make_checkpoint` does it, with others in between.
        let closed = db.tm.close();
        let p = db.picture(db.wal.rotate().unwrap());
        drop(closed);
        run(
            &db,
            "update t set d = d + 1000, c = 'new' where a <= 100; alter table t drop column b; drop table gone;
             update t set d = -1 where a = 7; truncate u; insert into u values (3); drop view v; drop index i;
             create table fresh(x int primary key); insert into fresh values (5); delete from t where a > 290;
             alter table u add primary key (x); create index j on t(c) where d < 0; select nextval('s')",
        );
        write_checkpoint(&p, &dir.0).unwrap();
        drop(p);
        db.wal.drop_old().unwrap();
        let ask = "select count(*), sum(d), min(d), count(*) filter (where c = 'new') from t
                   union all select x, 0, 0, 0 from fresh union all select x, 1, 1, 1 from u
                   union all select a, d, 2, 2 from t where c = 'new' and d < 0
                   union all select nextval('s'), 0, 0, 0";
        let want = run(&db, ask);
        assert_eq!(want, ["290|141187|-1|100", "5|0|0|0", "3|1|1|1", "7|-1|2|2", "3|0|0|0"]);
        db.close().unwrap();
        drop(db);
        let db = open(&dir.0);
        let again = run(&db, ask);
        assert_eq!(again[..4], want[..4]);
        assert_eq!(again[4], "4|0|0|0");
        assert!(db.table("gone").is_none() && db.index_table("i").is_none() && db.index_table("j").is_some());
        assert_eq!(db.table("t").unwrap().schema().cols.len(), 3);
    }
}
