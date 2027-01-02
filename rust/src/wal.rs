//! The write-ahead log: every change is in there, and on the disk, before its commit is confirmed.
//!
//! A record is `magic:u32 position:u64 transaction:u64 kind:u8 length:u32 crc32c:u32` followed by its content. Sessions
//! that commit at the same time share one `fsync`: the first one leads and writes for all.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::codec::{put_u32, put_u64};
use crate::disk::{self, AtomicFile, write_durable};
use crate::feed::Feeds;
use crate::hash::crc32c;
use crate::server::log_line;
use crate::sync::lock;
use crate::txn::TxManager;

const MAGIC: u32 = 0x4250_4731;
pub const HEAD: usize = 29;

/// What a record does. The numbers are part of the file format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Op {
    Begin = 1,
    Commit = 2,
    Abort = 3,
    /// `[table:u32][shard:u64][columns:u32][values]`, from earlier versions.
    Insert = 4,
    /// `[table:u32][shard:u64][row:u64][columns:u32]` then `[column:u32][value]` for each.
    Update = 5,
    /// `[table:u32][shard:u64][row:u64]`
    Delete = 6,
    CreateTable = 7,
    DropTable = 8,
    Truncate = 9,
    AddColumn = 10,
    /// Index over one column, from earlier versions.
    CreateIndex = 11,
    DropIndex = 12,
    Checkpoint = 13,
    AddPrimaryKey = 14,
    DropColumn = 15,
    RenameColumn = 16,
    RenameTable = 17,
    SetSerial = 18,
    SetColumn = 19,
    /// `[table:u32][position:u64][columns:u32][values]`. Changes refer to rows by position, so recovery has to put
    /// every row exactly where it was.
    InsertAt = 20,
    CreateIndex2 = 21,
    /// Neighbouring rows: `[table:u32][first position:u64][columns:u32][rows:u32][values]`.
    InsertMany = 22,
    /// The primary key becomes an ordinary column.
    DropPrimaryKey = 23,
    /// Conditions, foreign keys, identity and generated columns of a table: all of them, in place of what was there.
    SetExtras = 24,
    /// A schema, type, view, sequence or comment, new or changed.
    SetObject = 25,
    /// `[object:u32]`
    DropObject = 26,
    /// `[object:u32][last number:u64][it was given out:u8]`
    SetSequence = 27,
    /// `[table:u32][column:u32][definition]`: the column has another type and is NULL everywhere. Its values follow.
    RetypeColumn = 28,
    /// As `CreateIndex2`, followed by the expressions in the index.
    CreateIndex3 = 29,
}

impl Op {
    /// Is it about rows? Everything else changes definitions.
    pub fn is_row(self) -> bool {
        matches!(self, Op::Insert | Op::InsertAt | Op::InsertMany | Op::Update | Op::Delete)
    }

    fn of(n: u8) -> Option<Op> {
        use Op::*;
        [
            Begin,
            Commit,
            Abort,
            Insert,
            Update,
            Delete,
            CreateTable,
            DropTable,
            Truncate,
            AddColumn,
            CreateIndex,
            DropIndex,
            Checkpoint,
            AddPrimaryKey,
            DropColumn,
            RenameColumn,
            RenameTable,
            SetSerial,
            SetColumn,
            InsertAt,
            CreateIndex2,
            InsertMany,
            DropPrimaryKey,
            SetExtras,
            SetObject,
            DropObject,
            SetSequence,
            RetypeColumn,
            CreateIndex3,
        ]
        .into_iter()
        .find(|op| *op as u8 == n)
    }
}

/// Append a record whose content `fill` writes. Its position and checksum follow in [`Wal::append`].
#[inline]
pub fn push_record(out: &mut Vec<u8>, tx: u64, op: Op, fill: impl FnOnce(&mut Vec<u8>)) {
    let start = out.len();
    put_u32(out, MAGIC);
    put_u64(out, 0);
    put_u64(out, tx);
    out.push(op as u8);
    put_u64(out, 0);
    fill(out);
    let len = (out.len() - start - HEAD) as u32;
    out[start + 21..start + 25].copy_from_slice(&len.to_le_bytes());
}

/// The content of a `CreateTable` that no table has. Versions that do not know transactions with definitions would pass
/// over their records without a word; this one they cannot read, so that they refuse the whole log instead.
const STRANGE: &[u8] = &[0xff; 24];

/// Is this record only there for versions that cannot read the log?
pub fn is_strange(op: Option<Op>, body: &[u8]) -> bool {
    op == Some(Op::CreateTable) && body == STRANGE
}

/// Make the records of transaction `tx`, which has changed definitions, ready for its commit. `all`: none of its records
/// are in the log yet.
pub fn seal_definitions(records: &mut Vec<u8>, tx: u64, all: bool) {
    let size = |b: &[u8]| HEAD + u32::from_le_bytes(number(b, 21)) as usize;
    let single = all && records.len() >= HEAD && size(records) == records.len();
    if single && Op::of(records[20]).is_some_and(|op| !op.is_row()) {
        // One record happens or does not happen: it needs no transaction, and every version can read it.
        records[12..20].copy_from_slice(&0u64.to_le_bytes());
        return;
    }
    let mut all = Vec::with_capacity(records.len() + 2 * HEAD + STRANGE.len());
    push_record(&mut all, 0, Op::CreateTable, |o| o.extend_from_slice(STRANGE));
    all.append(records);
    push_record(&mut all, tx, Op::Commit, |_| {});
    *records = all;
}

#[inline]
fn number<const N: usize>(b: &[u8], at: usize) -> [u8; N] {
    b.get(at..).and_then(|r| r.first_chunk::<N>()).copied().unwrap_or([0; N])
}

fn checksum(record: &[u8]) -> u32 {
    crc32c(crc32c(0, &record[..25]), &record[HEAD..])
}

/// Give the records of a batch their positions from `at` on, and their checksums. Returns where they end.
fn seal(batch: &mut [u8], at: u64) -> u64 {
    let end = at + batch.len() as u64;
    let (mut rest, mut lsn) = (batch, at);
    while rest.len() >= HEAD {
        let n = HEAD + u32::from_le_bytes(number(rest, 21)) as usize;
        let (record, behind) = rest.split_at_mut(n);
        record[4..12].copy_from_slice(&lsn.to_le_bytes());
        let crc = checksum(record);
        record[25..29].copy_from_slice(&crc.to_le_bytes());
        lsn += n as u64;
        rest = behind;
    }
    end
}

/// A record in a piece of the WAL.
#[derive(Clone, Debug)]
pub struct Record {
    pub lsn: u64,
    pub tx: u64,
    /// `None`: written by a later version.
    pub op: Option<Op>,
    /// Where its content is.
    pub body: std::ops::Range<usize>,
}

impl Record {
    /// Position behind the record.
    pub fn end(&self) -> u64 {
        self.lsn + (HEAD + self.body.len()) as u64
    }
}

/// The valid records at the beginning of `raw` and where they end.
pub fn scan(raw: &[u8]) -> (Vec<Record>, usize) {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(rest) = raw.get(at..).filter(|r| r.len() >= HEAD) {
        let n = HEAD + u32::from_le_bytes(number(rest, 21)) as usize;
        let magic = u32::from_le_bytes(number(rest, 0));
        let Some(record) = rest.get(..n).filter(|_| magic == MAGIC) else { break };
        if checksum(record) != u32::from_le_bytes(number(record, 25)) {
            break;
        }
        let word = |i| u64::from_le_bytes(number(record, i));
        out.push(Record { lsn: word(4), tx: word(12), op: Op::of(record[20]), body: at + HEAD..at + n });
        at += n;
    }
    (out, at)
}

/// The size of the record that begins here.
pub fn record_size(raw: &[u8]) -> Option<usize> {
    (raw.len() >= HEAD && has_magic(raw)).then(|| HEAD + u32::from_le_bytes(number(raw, 21)) as usize)
}

/// The position of the record that begins here.
pub fn position_of(raw: &[u8]) -> Option<u64> {
    (raw.len() >= 12 && has_magic(raw)).then(|| u64::from_le_bytes(number(raw, 4)))
}

/// Does a record begin here?
pub fn has_magic(raw: &[u8]) -> bool {
    raw.len() >= 4 && u32::from_le_bytes(number(raw, 0)) == MAGIC
}

/// Smallest and largest step in which the file is filled with zeros ahead of the records, and the size of a batch for
/// which that does not pay off (`lean/Efficiency.lean`, section 11).
const ROOM_MIN: u64 = 1 << 16;
const ROOM_MAX: u64 = 1 << 20;
const BIG_BATCH: u64 = 1 << 18;
/// Commits that need not be durable are written once there is this much.
const FLUSH_AT: usize = 1 << 16;
/// So much may wait for the disk before those who do not wait for it have to.
const PENDING_MOST: usize = 1 << 26;

/// The open file. Behind the records it has zeros: writing over them does not change its size, which saves the file
/// system two of three disk accesses per commit. Recovery cuts them off.
#[derive(Debug)]
struct LogFile {
    file: Option<File>,
    end: u64,
    size: u64,
}

impl LogFile {
    /// Append records, and with `room` zeros behind them. After an error `buf` is as it was, and it can be tried again.
    fn put(&mut self, buf: &mut Vec<u8>, room: bool) -> io::Result<()> {
        let Some(f) = &self.file else { return Err(failed()) };
        let n = buf.len();
        if n == 0 {
            return Ok(());
        }
        let end = self.end + n as u64;
        if room && end > self.size && (n as u64) < BIG_BATCH {
            // As much room again as there are records, so that little is written twice.
            buf.resize(n + self.end.clamp(ROOM_MIN, ROOM_MAX) as usize, 0);
        }
        let mut done = f.write_all_at(buf, self.end);
        if done.as_ref().is_err_and(is_full) && buf.len() > n {
            // The records alone may still fit.
            buf.truncate(n);
            done = f.write_all_at(buf, self.end);
        }
        if done.is_ok() {
            self.size = self.size.max(self.end + buf.len() as u64);
            self.end = end;
        }
        buf.truncate(n);
        done
    }

    fn sync(&self) -> io::Result<()> {
        self.file.as_ref().map_or_else(|| Err(failed()), File::sync_data)
    }

    /// Cut the zeros off.
    fn trim(&mut self) -> io::Result<()> {
        if let Some(f) = &self.file {
            f.set_len(self.end)?;
            f.sync_all()?;
            self.size = self.end;
        }
        Ok(())
    }
}

#[derive(Debug)]
struct Core {
    /// Position of the next record.
    next: u64,
    pending: Vec<u8>,
    spare: Vec<u8>,
    flushing: bool,
    /// Somebody waits for the running flush to end and then writes what has come together.
    successor: bool,
    /// Number of the batch that is written next, and where the one before it ends.
    batch: u64,
    taken: u64,
    /// Times of the commits in the next batch that wait for it.
    commits: Vec<u64>,
    /// Writing failed. Nobody knows what reached the disk, so nothing more is written.
    failed: bool,
    /// Bytes since the last checkpoint.
    since_checkpoint: u64,
    /// Where the part before the last rotation ends.
    old_end: u64,
    gather: Gather,
}

/// Sessions sleep here until their batch is on the disk. There are several places, so that they do not get in each
/// other's way when all of them wake up at once.
#[derive(Debug, Default)]
struct Bed {
    sleepers: AtomicUsize,
    lock: Mutex<()>,
    wake: Condvar,
}

/// For every other batch.
const BEDS: usize = 8;

/// When to wait a moment before an `fsync`, so that the sessions confirmed by the last one can take part in the next
/// (`lean/Efficiency.lean`, section 2).
#[derive(Debug)]
struct Gather {
    /// Commits that wait for the next `fsync`, and how many of those confirmed last are not back yet.
    arrived: u64,
    returning: u64,
    /// When the last `fsync` ended, and how long one takes on average.
    sync_end: Instant,
    sync_ns: u64,
    /// How many of `returned_of` confirmed sessions came back within each 1/32 of an `fsync`. Older rounds fade out.
    returned: [u64; 32],
    returned_of: u64,
    /// How long to wait, which follows from that.
    wait_ns: u64,
    active: bool,
}

impl Gather {
    fn arrive(&mut self) {
        self.arrived += 1;
        if self.returning > 0 {
            self.returning -= 1;
            let step = self.sync_end.elapsed().as_nanos() as u64 * 32 / (self.sync_ns + 1);
            if let Some(r) = self.returned.get_mut(step as usize) {
                *r += 64;
            }
        }
    }

    /// An `fsync` for `batch` commits is over.
    fn synced(&mut self, took: Duration, batch: u64) {
        let took = took.as_nanos() as u64;
        self.sync_ns = if self.sync_ns == 0 { took } else { (self.sync_ns * 7 + took) / 8 };
        self.sync_end = Instant::now();
        self.wait_ns = self.best_wait();
        self.returned.iter_mut().for_each(|r| *r = *r * 7 / 8);
        self.returned_of = self.returned_of * 7 / 8 + batch * 64;
        self.returning = batch;
    }

    /// Of n sessions, q are back after d: the best d has the largest (n + q) / (F + d), and has to be an eighth better
    /// than not waiting, because sessions that change the same rows slow each other down.
    fn best_wait(&self) -> u64 {
        let f = self.sync_ns / 1024 + 1;
        let (mut best_d, mut best_q, mut q) = (0, 0, 0);
        for (i, r) in self.returned.iter().enumerate() {
            q += r;
            let d = (i as u64 + 1) * f / 32;
            if (self.returned_of + q) * (f + best_d) > (self.returned_of + best_q) * (f + d) {
                (best_d, best_q) = (d, q);
            }
        }
        if (self.returned_of + best_q) * f * 8 > self.returned_of * (f + best_d) * 9 { best_d * 1024 } else { 0 }
    }
}

/// Is there no room? Then the same can work later.
fn is_full(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded)
}

fn failed() -> io::Error {
    io::Error::other("the write-ahead log could not be written; the server has to be started again")
}

/// The open write-ahead log.
#[derive(Debug)]
pub struct Wal {
    /// `None`: a database without a directory keeps no log.
    path: Option<PathBuf>,
    /// Do commits wait for the disk unless the session says otherwise?
    sync: bool,
    core: Mutex<Core>,
    /// A flush is over.
    turn: Condvar,
    /// The last session that a leader waited for is back.
    gathered: Condvar,
    file: Mutex<LogFile>,
    /// Everything before this position is on the disk.
    durable: AtomicU64,
    /// The same for the disk of this server alone, if commits have to be on another one as well.
    written: AtomicU64,
    /// Servers that follow this one.
    pub feeds: Feeds,
    /// Number of batches that are finished, and where those wait who have a record in one.
    finished: AtomicU64,
    beds: [[Bed; BEDS]; 2],
    /// Whoever writes a batch also makes its commits visible.
    tm: Arc<TxManager>,
    /// The log before this position is in the archive. Without an archive that is all of it.
    archived: AtomicU64,
    /// How often a batch was written durably, and how long that took in ns.
    syncs: (AtomicU64, AtomicU64),
    /// If the disk is full, wait for room. Otherwise that is an error like any other.
    patient: AtomicBool,
}

/// Name of the part before the last rotation, as long as a checkpoint is not complete.
fn old_path(live: &Path) -> PathBuf {
    live.with_file_name("pg_wal.old")
}

impl Wal {
    fn new(
        path: Option<PathBuf>,
        next: u64,
        sync: bool,
        since_checkpoint: u64,
        file: LogFile,
        tm: Arc<TxManager>,
    ) -> Wal {
        let gather = Gather {
            arrived: 0,
            returning: 0,
            sync_end: Instant::now(),
            sync_ns: 0,
            returned: [0; 32],
            returned_of: 0,
            wait_ns: 0,
            active: false,
        };
        let core = Core {
            next,
            pending: Vec::new(),
            spare: Vec::new(),
            flushing: false,
            successor: false,
            batch: 0,
            taken: next,
            commits: Vec::new(),
            failed: false,
            since_checkpoint,
            old_end: 0,
            gather,
        };
        Wal {
            path,
            sync,
            core: Mutex::new(core),
            turn: Condvar::new(),
            gathered: Condvar::new(),
            file: Mutex::new(file),
            durable: AtomicU64::new(next),
            written: AtomicU64::new(next),
            feeds: Feeds::default(),
            finished: AtomicU64::new(0),
            beds: Default::default(),
            tm,
            archived: AtomicU64::new(u64::MAX),
            syncs: Default::default(),
            patient: AtomicBool::new(false),
        }
    }

    /// For a database that exists in memory only.
    pub fn none(tm: Arc<TxManager>) -> Wal {
        Wal::new(None, 0, false, 0, LogFile { file: None, end: 0, size: 0 }, tm)
    }

    /// Continue the log at `path` at position `next`. Recovery has cut off everything behind its last valid record.
    /// `since_checkpoint`: bytes of the log that recovery would have to repeat now.
    pub fn open(path: &Path, next: u64, sync: bool, since_checkpoint: u64, tm: Arc<TxManager>) -> io::Result<Wal> {
        if disk::size(path)?.is_none() {
            write_durable(path, b"")?;
        }
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let end = file.metadata()?.len();
        let file = LogFile { file: Some(file), end, size: end };
        Ok(Wal::new(Some(path.to_owned()), next, sync, since_checkpoint, file, tm))
    }

    /// Append records without waiting for the disk; rows may be locked meanwhile. Returns where they end, or 0 if this
    /// database keeps no log.
    pub fn append(&self, batch: &mut Vec<u8>) -> u64 {
        if self.path.is_none() || batch.is_empty() {
            return 0;
        }
        let mut c = lock(&self.core);
        let end = seal(batch, c.next);
        if c.pending.is_empty() && batch.len() > FLUSH_AT {
            // Much at once is not copied. The caller gets something empty in exchange.
            std::mem::swap(&mut c.pending, batch);
        } else {
            c.pending.extend_from_slice(batch);
        }
        c.since_checkpoint += end - c.next;
        c.next = end;
        end
    }

    /// Append records that have their positions already, because another server has written them. They have to go on where
    /// this log ends.
    pub fn append_copy(&self, records: &[u8]) -> io::Result<()> {
        let mut c = lock(&self.core);
        if self.path.is_none() || position_of(records) != Some(c.next) {
            return Err(io::Error::other(format!("the records do not go on at position {}", c.next)));
        }
        c.pending.extend_from_slice(records);
        c.since_checkpoint += records.len() as u64;
        c.next += records.len() as u64;
        Ok(())
    }

    /// Read the log from `from` up to `to`, where it has to be written already. Returns less at the end of a file, and
    /// nothing if a checkpoint has dropped it.
    pub fn read(&self, from: u64, to: u64) -> io::Result<Vec<u8>> {
        let Some(path) = &self.path else { return Ok(Vec::new()) };
        for name in [path.clone(), old_path(path)] {
            let Ok(f) = File::open(name) else { continue };
            let size = f.metadata()?.len();
            let mut head = vec![0; HEAD.min(size as usize)];
            f.read_exact_at(&mut head, 0)?;
            // The position of the first record; there can be none yet.
            let Some(start) = position_of(&head).filter(|s| *s <= from) else { continue };
            let at = from - start;
            if at < size {
                let mut buf = vec![0; (to - from).min(size - at) as usize];
                f.read_exact_at(&mut buf, at)?;
                return Ok(buf);
            }
        }
        Ok(Vec::new())
    }

    /// Wait until the log is on the disk up to `target`, if `sync` or the setting of the server demand it. `time` is
    /// that of the commit this is about. True: whoever wrote the batch has made it visible already, or does so once all
    /// earlier commits are.
    pub fn settle(&self, target: u64, sync: Option<bool>, time: Option<u64>) -> io::Result<bool> {
        if target == 0 {
            return Ok(false);
        }
        let mut c = lock(&self.core);
        if !sync.unwrap_or(self.sync) {
            loop {
                if c.failed {
                    return Err(failed());
                }
                if c.pending.len() < FLUSH_AT || c.flushing && c.pending.len() <= PENDING_MOST {
                    return Ok(false);
                }
                if !c.flushing {
                    return self.lead(c, false).map(|()| false);
                }
                c = wait(&self.turn, c);
            }
        }
        c.gather.arrive();
        if c.gather.returning == 0 && c.gather.active {
            self.gathered.notify_one();
        }
        if c.failed {
            return Err(failed());
        }
        let nth = c.gather.arrived as usize;
        if self.durable.load(Acquire) >= target {
            return Ok(false);
        }
        if target <= c.taken {
            // The record is being written at this moment.
            let batch = c.batch - 1;
            drop(c);
            self.sleep(batch, nth);
            return self.confirm(target).map(|()| false);
        }
        c.commits.extend(time);
        if c.successor {
            let batch = c.batch;
            drop(c);
            self.sleep(batch, nth);
        } else {
            while c.flushing {
                c.successor = true;
                c = wait(&self.turn, c);
            }
            c.successor = false;
            if c.failed {
                return Err(failed());
            }
            self.lead(c, true)?;
        }
        self.confirm(target).map(|()| time.is_some())
    }

    /// Append records and wait for the disk.
    pub fn commit(&self, batch: &mut Vec<u8>, sync: Option<bool>) -> io::Result<()> {
        self.settle(self.append(batch), sync, None).map(|_| ())
    }

    fn confirm(&self, target: u64) -> io::Result<()> {
        if self.durable.load(Acquire) >= target { Ok(()) } else { Err(failed()) }
    }

    /// Sleep until a batch is finished.
    fn sleep(&self, batch: u64, nth: usize) {
        let bed = &self.beds[batch as usize % 2][nth % BEDS];
        bed.sleepers.fetch_add(1, SeqCst);
        let mut g = lock(&bed.lock);
        while self.finished.load(SeqCst) <= batch {
            g = wait(&bed.wake, g);
        }
        drop(g);
        bed.sleepers.fetch_sub(1, SeqCst);
    }

    /// Write everything that is pending, and with `sync` wait for the disk.
    fn lead(&self, mut c: MutexGuard<'_, Core>, sync: bool) -> io::Result<()> {
        c.flushing = true;
        let wait_for = Duration::from_nanos(c.gather.wait_ns).saturating_sub(c.gather.sync_end.elapsed());
        // Below 50 µs, waking up costs more than it brings.
        if sync && c.gather.returning > 0 && wait_for > Duration::from_micros(50) {
            c.gather.active = true;
            c = match self.gathered.wait_timeout_while(c, wait_for, |c| c.gather.returning > 0) {
                Ok((c, _)) => c,
                Err(e) => e.into_inner().0,
            };
            c.gather.active = false;
        }
        let end = c.next;
        let (mut arrived, mut commits, batch) = (0, Vec::new(), c.batch);
        if sync {
            arrived = std::mem::take(&mut c.gather.arrived);
            commits = std::mem::take(&mut c.commits);
            c.batch += 1;
            c.taken = end;
        }
        let spare = std::mem::take(&mut c.spare);
        let mut buf = std::mem::replace(&mut c.pending, spare);
        drop(c);
        let done = self.write_out(&mut buf, sync);
        if sync && done.is_ok() {
            self.written.store(end, Release);
            self.feeds.written(end);
            self.durable.store(end, Release);
            self.tm.publish_all(&mut commits);
        }
        let mut c = lock(&self.core);
        c.flushing = false;
        if let Ok(took) = done {
            buf.clear();
            if buf.capacity() <= PENDING_MOST / 4 {
                c.spare = buf;
            }
            if sync {
                c.gather.synced(took, arrived);
                self.syncs.0.fetch_add(1, Relaxed);
                self.syncs.1.fetch_add(took.as_nanos() as u64, Relaxed);
            }
        } else {
            c.failed = true;
            c.pending = Vec::new();
        }
        drop(c);
        self.turn.notify_all();
        if sync {
            self.finished.store(batch + 1, SeqCst);
            for bed in self.beds[batch as usize % 2].iter().filter(|b| b.sleepers.load(SeqCst) > 0) {
                drop(lock(&bed.lock));
                bed.wake.notify_all();
            }
        }
        done.map(|_| ())
    }

    /// Write a batch to the file, and with `sync` to the disk. Returns how long that took. While the disk is full this
    /// waits for room: no change is lost, and reading goes on. If a sync fails, nobody knows what has reached the disk,
    /// so that is the end.
    fn write_out(&self, buf: &mut Vec<u8>, sync: bool) -> io::Result<Duration> {
        let mut full: Option<Instant> = None;
        let (start, written) = loop {
            let start = Instant::now();
            let r = lock(&self.file).put(buf, sync);
            if !r.as_ref().is_err_and(is_full) || !self.patient.load(Acquire) {
                break (start, r);
            }
            if full.is_none() {
                full = Some(start);
                self.tm.stall(true);
                log_line("the disk of the data directory is full: changes wait until there is room, reading goes on");
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        if let Some(since) = full {
            self.tm.stall(false);
            if written.is_ok() {
                log_line(&format!(
                    "there is room on the disk again after {} s: changes go on",
                    since.elapsed().as_secs()
                ));
            }
        }
        written?;
        if sync {
            lock(&self.file).sync()?;
        }
        Ok(start.elapsed())
    }

    /// Wait for room from now on if the disk is full, or give up, which ends all commits that wait.
    pub fn be_patient(&self, on: bool) {
        self.patient.store(on, Release);
    }

    /// Bring everything to the disk, also commits that did not wait for it. Returns the position up to which that is so.
    pub fn flush(&self) -> io::Result<u64> {
        if self.path.is_none() {
            return Ok(0);
        }
        loop {
            let c = lock(&self.core);
            if c.failed {
                return Err(failed());
            }
            if self.durable.load(Acquire) >= c.next {
                return Ok(c.next);
            }
            if c.flushing || c.successor { drop(wait(&self.turn, c)) } else { self.lead(c, true)? }
        }
    }

    /// How often a batch was written durably, and how long that took in ns.
    pub fn syncs(&self) -> (u64, u64) {
        (self.syncs.0.load(Relaxed), self.syncs.1.load(Relaxed))
    }

    /// The position of the next record.
    pub fn position(&self) -> u64 {
        lock(&self.core).next
    }

    /// Everything before this position is on the disk.
    pub fn durable(&self) -> u64 {
        self.durable.load(Acquire)
    }

    /// Everything before this position is on the disk of this server, and can be sent to others.
    pub fn written(&self) -> u64 {
        self.written.load(Acquire)
    }

    /// The oldest position that the files still have.
    pub fn start(&self) -> io::Result<u64> {
        let Some(path) = &self.path else { return Ok(0) };
        for name in [old_path(path), path.clone()] {
            let Ok(f) = File::open(name) else { continue };
            let mut head = vec![0; HEAD.min(f.metadata()?.len() as usize)];
            f.read_exact_at(&mut head, 0)?;
            if let Some(start) = position_of(&head) {
                return Ok(start);
            }
        }
        Ok(self.written())
    }

    /// Bytes since the last checkpoint.
    pub fn since_checkpoint(&self) -> u64 {
        let c = lock(&self.core);
        if c.failed || self.path.is_none() { 0 } else { c.since_checkpoint }
    }

    /// Continue in a new file, so that a checkpoint can replace everything before the returned position. Nobody may be
    /// writing. If the part before is still there because an earlier checkpoint failed, the log goes on as it is.
    pub fn rotate(&self) -> io::Result<u64> {
        let Some(path) = &self.path else { return Ok(0) };
        let at = self.flush()?;
        let old = old_path(path);
        if disk::size(&old)?.is_some() {
            return Ok(at);
        }
        // Without room for the new file nothing changes.
        let new = AtomicFile::create(path)?;
        let mut f = lock(&self.file);
        // A finished part has to be valid up to its end, so the zeros go before it gets its name.
        f.trim()?;
        fs::rename(path, &old)?;
        f.file = None;
        new.commit()?;
        *f = LogFile { file: Some(OpenOptions::new().read(true).write(true).open(path)?), end: 0, size: 0 };
        drop(f);
        let mut c = lock(&self.core);
        c.since_checkpoint = 0;
        c.old_end = at;
        Ok(at)
    }

    /// The checkpoint is complete: the part before it is not needed any more.
    pub fn drop_old(&self) -> io::Result<()> {
        let Some(path) = &self.path else { return Ok(()) };
        match fs::remove_file(old_path(path)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// The log before this position is in the archive.
    pub fn set_archived(&self, at: u64) {
        self.archived.store(at, Release);
    }

    /// Position up to which the log is in the archive.
    pub fn archived(&self) -> u64 {
        self.archived.load(Acquire)
    }

    /// After a start with a checkpoint that was not finished.
    pub fn set_old_end(&self, at: u64) {
        lock(&self.core).old_end = at;
    }

    /// Does the archive or another server still need the part before the last rotation?
    pub fn old_is_wanted(&self) -> bool {
        self.archived.load(Acquire).min(self.feeds.needed()) < lock(&self.core).old_end
    }

    /// Where the part before the last rotation ends.
    pub fn old_end(&self) -> u64 {
        lock(&self.core).old_end
    }

    /// Write everything and cut off the zeros. Nothing may be appended afterwards.
    pub fn close(&self) -> io::Result<()> {
        self.flush()?;
        lock(&self.file).trim()
    }
}

fn wait<'a, T>(cv: &Condvar, c: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
    match cv.wait_timeout(c, Duration::from_millis(100)) {
        Ok((c, _)) => c,
        Err(e) => e.into_inner().0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::testing::TempDir;

    fn record(tx: u64, body: &[u8]) -> Vec<u8> {
        let mut b = Vec::new();
        push_record(&mut b, tx, Op::Delete, |o| o.extend_from_slice(body));
        b
    }

    #[test]
    fn records_from_many_sessions_survive() {
        let dir = TempDir::create();
        let path = dir.0.join("pg_wal.log");
        let tm = Arc::new(TxManager::default());
        let before = tm.latest();
        let wal = Arc::new(Wal::open(&path, 1000, true, 0, Arc::clone(&tm)).unwrap());
        let threads: Vec<_> = (1..9u64)
            .map(|t| {
                let (wal, tm) = (Arc::clone(&wal), Arc::clone(&tm));
                std::thread::spawn(move || {
                    for i in 0..100u64 {
                        let mut b = record(t, &i.to_le_bytes());
                        let end = wal.append(&mut b);
                        let time = tm.new_commit();
                        let published = wal.settle(end, Some(i % 7 != 0), Some(time)).unwrap();
                        assert!(i % 7 == 0 || wal.durable() >= end);
                        assert!(if published { tm.wait_visible(time) } else { tm.publish(time) });
                    }
                })
            })
            .collect();
        threads.into_iter().for_each(|t| t.join().unwrap());
        // Every commit is visible, and none counts twice.
        assert_eq!((tm.latest(), tm.pin(None)), (before + 800, before + 800));
        wal.flush().unwrap();
        // Behind the records there may be zeros.
        let raw = fs::read(&path).unwrap();
        let (recs, end) = scan(&raw);
        assert!(raw[end..].iter().all(|b| *b == 0));
        assert_eq!(recs.len(), 800);
        assert!(recs.windows(2).all(|w| w[0].end() == w[1].lsn) && recs[0].lsn == 1000);
        for t in 1..9 {
            let of: Vec<u64> =
                recs.iter().filter(|r| r.tx == t).map(|r| u64::from_le_bytes(number(&raw, r.body.start))).collect();
            assert_eq!(of, (0..100).collect::<Vec<_>>());
        }
        wal.close().unwrap();
        assert_eq!(fs::read(&path).unwrap().len(), end);
    }

    #[test]
    fn damage_ends_the_valid_part() {
        let mut raw = record(1, b"first");
        let first = raw.len();
        raw.extend(record(2, b"second"));
        seal(&mut raw, 7);
        assert_eq!(scan(&raw).1, raw.len());
        for i in first..raw.len() {
            let mut bad = raw.clone();
            bad[i] ^= 1;
            assert_eq!(scan(&bad).1, first, "byte {i}");
            assert_eq!(scan(&raw[..i]).1, first);
        }
        assert!(has_magic(&raw) && !has_magic(&[0; 8]));
    }

    #[test]
    fn rotation_keeps_positions() {
        let dir = TempDir::create();
        let path = dir.0.join("pg_wal.log");
        let wal = Wal::open(&path, 0, true, 0, Arc::default()).unwrap();
        wal.commit(&mut record(1, b"a"), None).unwrap();
        let at = wal.rotate().unwrap();
        wal.commit(&mut record(2, b"b"), None).unwrap();
        // The old part is still there, so this changes nothing.
        assert!(wal.rotate().unwrap() > at);
        let old = fs::read(dir.0.join("pg_wal.old")).unwrap();
        assert_eq!(scan(&old).1, old.len());
        assert_eq!(scan(&fs::read(&path).unwrap()).0[0].lsn, at);
        wal.set_archived(at - 1);
        assert!(wal.old_is_wanted());
        wal.set_archived(at);
        assert!(!wal.old_is_wanted());
        wal.drop_old().unwrap();
        wal.drop_old().unwrap();
        assert!(wal.since_checkpoint() > 0);
        assert_eq!(Wal::none(Arc::default()).append(&mut record(1, b"")), 0);
    }
}
