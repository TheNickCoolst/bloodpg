//! Transactions: their numbers, their commit times, and which snapshots are in use.
//!
//! Commits get their times in the order of the WAL and become visible in that order, each after all of its rows are
//! stamped and its WAL is as durable as requested. A snapshot is the time of the newest visible commit.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

use crate::database::Database;
use crate::schema::IsolationLevel;
use crate::sync::lock;
use crate::table::Hold;
use crate::value::Row;

/// Sessions with a place for their snapshot.
const SLOTS: usize = 1024;
/// There are never more commits than this in flight at once.
const DONE: usize = 4096;
/// A slot nobody has, and one whose session has no snapshot. Otherwise it holds the snapshot + 1.
const FREE: u64 = 0;
const IDLE: u64 = 1;

/// An atomic number with a cache line of its own, so that sessions do not slow each other down.
#[repr(align(64))]
#[derive(Debug, Default)]
struct Line(AtomicU64);

/// What a session publishes about itself. Only the session writes here.
#[repr(align(64))]
#[derive(Debug, Default)]
struct Cell {
    snap: AtomicU64,
    /// Between a change in memory and its record in the WAL.
    writing: AtomicBool,
}

/// Place for the snapshot of a session. `None`: all places were taken.
pub type Slot = Option<usize>;

#[derive(Debug)]
pub struct TxManager {
    next_tx: AtomicU64,
    /// Newest commit time that was given out.
    last_commit: Line,
    /// Newest commit that every new snapshot includes.
    visible: Line,
    /// Counts changes of the schema.
    pub schema_version: AtomicU64,
    pub next_table: AtomicU32,
    pub next_index: AtomicU32,
    /// For schemas, types, views, sequences, conditions and foreign keys.
    pub next_object: AtomicU32,
    slots: Vec<Cell>,
    /// Slots from here on have never been used.
    top: AtomicUsize,
    /// Snapshots of sessions without a slot. While there are any, nothing is cleaned up.
    unslotted: AtomicU64,
    /// Write sections of sessions without a slot.
    unslotted_writers: AtomicU64,
    /// Commits that are done but wait for an earlier one: place time % DONE holds the time.
    done: Vec<AtomicU64>,
    /// The WAL could not be written: nothing more becomes visible, the server has to be started again.
    halted: AtomicBool,
    /// The disk is full: what is being committed waits, and nothing new begins until there is room.
    stalled: AtomicBool,
    /// Sessions that wait for a commit to become visible.
    waiting: AtomicUsize,
    news: (Mutex<()>, Condvar),
    /// Nobody may begin to write.
    closed: AtomicBool,
    /// Who waits for a transaction to end: see [`TxManager::wait_end`].
    ends: Vec<(Mutex<()>, Condvar)>,
    end_waiters: AtomicUsize,
    /// Transactions with rows in the WAL before their commit (bulk loads).
    pub streaming: AtomicU64,
    /// Held during a checkpoint.
    checkpoint: Mutex<()>,
}

impl Default for TxManager {
    fn default() -> Self {
        let lines = |n: u64| Line(AtomicU64::new(n));
        TxManager {
            // Numbers go up from one start of the server to the next, because nobody has more than one in a
            // millisecond for long: some applications keep them (`txid_current()`).
            next_tx: AtomicU64::new((crate::session::now_us() / 1000).max(1) as u64),
            last_commit: lines(1),
            visible: lines(1),
            schema_version: AtomicU64::new(1),
            next_table: AtomicU32::new(1),
            next_index: AtomicU32::new(1),
            next_object: AtomicU32::new(1),
            slots: (0..SLOTS).map(|_| Cell::default()).collect(),
            top: AtomicUsize::new(0),
            unslotted: AtomicU64::new(0),
            unslotted_writers: AtomicU64::new(0),
            done: (0..DONE).map(|_| AtomicU64::new(0)).collect(),
            halted: AtomicBool::new(false),
            stalled: AtomicBool::new(false),
            waiting: AtomicUsize::new(0),
            news: Default::default(),
            closed: AtomicBool::new(false),
            ends: (0..32).map(|_| Default::default()).collect(),
            end_waiters: AtomicUsize::new(0),
            streaming: AtomicU64::new(0),
            checkpoint: Mutex::new(()),
        }
    }
}

/// No statement is in the middle of a change as long as this lives and [`Closed::open`] was not called.
#[must_use]
pub struct Closed<'a> {
    tm: &'a TxManager,
    _checkpoint: MutexGuard<'a, ()>,
}

impl Closed<'_> {
    /// Let writers go on. Other checkpoints still wait.
    pub fn open(&self) {
        self.tm.closed.store(false, SeqCst);
    }
}

impl Drop for Closed<'_> {
    fn drop(&mut self) {
        self.open();
    }
}

impl TxManager {
    // ---- changes and checkpoints

    /// Begin something that a checkpoint must see completely or not at all. Do not nest it.
    #[inline]
    pub fn enter_write(&self, slot: Slot) {
        loop {
            match slot {
                Some(i) => self.slots[i].writing.store(true, SeqCst),
                None => {
                    self.unslotted_writers.fetch_add(1, SeqCst);
                }
            }
            if !self.closed.load(SeqCst) {
                return;
            }
            self.leave_write(slot);
            // The gate opens long before the checkpoint is finished.
            while self.closed.load(SeqCst) {
                std::thread::sleep(Duration::from_micros(20));
            }
        }
    }

    #[inline]
    pub fn leave_write(&self, slot: Slot) {
        match slot {
            Some(i) => self.slots[i].writing.store(false, SeqCst),
            None => {
                self.unslotted_writers.fetch_sub(1, SeqCst);
            }
        }
    }

    /// Wait until nothing is in the middle of a change, and keep it that way.
    pub fn close(&self) -> Closed<'_> {
        let guard = Closed { tm: self, _checkpoint: lock(&self.checkpoint) };
        self.closed.store(true, SeqCst);
        // No slot is claimed below the limit without raising it first, so this sees everybody who did not see `closed`.
        while self.unslotted_writers.load(SeqCst) != 0
            || self.slots[..self.top.load(SeqCst)].iter().any(|c| c.writing.load(SeqCst))
        {
            std::thread::sleep(Duration::from_micros(20));
        }
        guard
    }

    // ---- waiting for a transaction

    fn end_of(&self, tx: u64) -> &(Mutex<()>, Condvar) {
        &self.ends[tx as usize % self.ends.len()]
    }

    /// Transaction `tx` is over and its rows are not locked any more.
    #[inline]
    pub fn ended(&self, tx: u64) {
        if self.end_waiters.load(SeqCst) > 0 {
            let (m, cv) = self.end_of(tx);
            let _ends = lock(m);
            cv.notify_all();
        }
    }

    /// Wait for the end of `tx`, but not longer than `most`. `locked` tells if it still holds what the caller wants.
    pub fn wait_end(&self, tx: u64, most: Duration, locked: impl Fn() -> bool) {
        self.end_waiters.fetch_add(1, SeqCst);
        let (m, cv) = self.end_of(tx);
        let ends = lock(m);
        // Whoever ends a transaction first releases its rows, then looks for waiters: one of the two sees the other.
        if locked() {
            let _ = cv.wait_timeout(ends, most);
        } else {
            drop(ends);
        }
        self.end_waiters.fetch_sub(1, SeqCst);
    }

    // ---- snapshots

    /// A place for the snapshots of a session.
    pub fn claim_slot(&self) -> Slot {
        (0..SLOTS).find(|i| {
            // First raise the limit: a clean-up must not overlook a slot that is in use.
            self.top.fetch_max(i + 1, SeqCst);
            let s = &self.slots[*i].snap;
            s.load(Relaxed) == FREE && s.compare_exchange(FREE, IDLE, SeqCst, Relaxed).is_ok()
        })
    }

    pub fn release_slot(&self, slot: Slot) {
        if let Some(i) = slot {
            self.slots[i].snap.store(FREE, SeqCst);
        }
    }

    /// Take a snapshot and keep all versions of rows that it needs until [`TxManager::unpin`].
    #[inline]
    pub fn pin(&self, slot: Slot) -> u64 {
        self.pin_at(slot, self.visible.0.load(SeqCst));
        // Read it again: a clean-up that did not see the announcement took an older limit.
        self.visible.0.load(SeqCst)
    }

    /// Keep the versions of a snapshot that is not older than any one in use.
    #[inline]
    pub fn pin_at(&self, slot: Slot, snap: u64) {
        match slot {
            Some(i) => self.slots[i].snap.store(snap + 1, SeqCst),
            None => {
                self.unslotted.fetch_add(1, SeqCst);
            }
        }
    }

    #[inline]
    pub fn unpin(&self, slot: Slot) {
        match slot {
            Some(i) => self.slots[i].snap.store(IDLE, Release),
            None => {
                self.unslotted.fetch_sub(1, SeqCst);
            }
        }
    }

    fn pinned(&self) -> impl Iterator<Item = u64> + '_ {
        let used = &self.slots[..self.top.load(SeqCst)];
        used.iter().map(|s| s.snap.load(SeqCst)).filter(|s| *s > IDLE).map(|s| s - 1)
    }

    /// The snapshot of a session with this place, if it has one now.
    pub fn snapshot_of(&self, slot: usize) -> Option<u64> {
        self.slots.get(slot).map(|s| s.snap.load(SeqCst)).filter(|s| *s > IDLE).map(|s| s - 1)
    }

    /// Snapshots in use right now.
    pub fn active(&self) -> usize {
        self.unslotted.load(SeqCst) as usize + self.pinned().count()
    }

    /// Every snapshot, now and later, is at least this new.
    pub fn safe(&self) -> u64 {
        let visible = self.visible.0.load(SeqCst);
        if self.unslotted.load(SeqCst) != 0 { 0 } else { self.pinned().fold(visible, u64::min) }
    }

    // ---- commits

    #[inline]
    pub fn new_tx(&self) -> u64 {
        self.next_tx.fetch_add(1, Relaxed)
    }

    /// After recovery: transactions up to this one exist already.
    pub fn skip_tx(&self, last: u64) {
        self.next_tx.fetch_max(last + 1, SeqCst);
    }

    /// The time of a commit that is about to happen. It has to be [`TxManager::publish`]ed.
    #[inline]
    pub fn new_commit(&self) -> u64 {
        self.last_commit.0.fetch_add(1, AcqRel) + 1
    }

    /// Up to this time, all commits can be seen.
    pub fn visible(&self) -> u64 {
        self.visible.0.load(SeqCst)
    }

    /// Newest commit time that was given out.
    #[inline]
    pub fn latest(&self) -> u64 {
        self.last_commit.0.load(Acquire)
    }

    /// The time of the newest commit during recovery, when nothing else runs.
    pub fn recovered(&self, time: u64) {
        self.last_commit.0.fetch_max(time, SeqCst);
        self.visible.0.fetch_max(self.last_commit.0.load(SeqCst), SeqCst);
    }

    /// Nothing more may become visible.
    pub fn halt(&self) {
        self.halted.store(true, SeqCst);
        self.tell();
    }

    pub fn is_halted(&self) -> bool {
        self.halted.load(Acquire)
    }

    /// Commits wait for room on the disk from now on, or not any more.
    pub fn stall(&self, on: bool) {
        self.stalled.store(on, SeqCst);
    }

    pub fn is_stalled(&self) -> bool {
        self.stalled.load(Acquire)
    }

    fn tell(&self) {
        if self.waiting.load(SeqCst) > 0 {
            let _news = lock(&self.news.0);
            self.news.1.notify_all();
        }
    }

    /// Wait until new snapshots include a commit. False: the database was halted instead.
    pub fn wait_visible(&self, time: u64) -> bool {
        for _ in 0..200 {
            if self.visible.0.load(Acquire) >= time {
                return true;
            }
            std::hint::spin_loop();
        }
        self.waiting.fetch_add(1, SeqCst);
        let mut news = lock(&self.news.0);
        let ok = loop {
            if self.visible.0.load(SeqCst) >= time {
                break true;
            }
            if self.is_halted() {
                break false;
            }
            news = match self.news.1.wait_timeout(news, Duration::from_millis(50)) {
                Ok((g, _)) => g,
                Err(e) => e.into_inner().0,
            };
        };
        drop(news);
        self.waiting.fetch_sub(1, SeqCst);
        ok
    }

    /// Make a commit visible after all earlier ones. Whoever is done last does that for everybody, so that nobody
    /// waits for a thread that sleeps. False: the database was halted.
    pub fn publish(&self, time: u64) -> bool {
        self.publish_all(&mut [time]);
        self.wait_visible(time)
    }

    /// The same for several commits at once, without waiting for earlier ones of others.
    pub fn publish_all(&self, times: &mut [u64]) {
        let place = |t: u64| &self.done[t as usize % DONE];
        times.sort_unstable();
        for time in times.iter().copied() {
            if time > DONE as u64 && !self.wait_visible(time - DONE as u64) {
                return;
            }
            place(time).store(time, SeqCst);
        }
        let mut v = self.visible.0.load(SeqCst);
        let mut moved = false;
        while place(v + 1).load(SeqCst) == v + 1 {
            moved |= self.visible.0.compare_exchange(v, v + 1, SeqCst, SeqCst).is_ok();
            v = self.visible.0.load(SeqCst);
        }
        if moved {
            self.tell();
        }
    }
}

/// A row that a transaction changed.
#[derive(Clone, Copy, Debug)]
pub struct Touched {
    pub table: u32,
    pub shard: usize,
    pub row: usize,
    /// Newest entry of the row in the undo log before the change. Taking the change back stops there.
    pub before: usize,
}

/// Neighbouring rows that a transaction loaded with COPY.
#[derive(Clone, Copy, Debug)]
pub struct TouchedRange {
    pub table: u32,
    pub shard: usize,
    pub block: usize,
    pub from: usize,
    pub count: usize,
}

#[derive(Clone)]
pub struct Savepoint {
    pub name: String,
    /// The definitions at that point.
    pub db: Arc<Database>,
    /// Lengths of [`TxState::touched`], [`TxState::ranges`] and [`TxState::wal`] at that point.
    pub touched: usize,
    pub ranges: usize,
    pub wal: usize,
    /// The same for [`TxState::deferred`] and [`TxState::notes`].
    pub deferred: usize,
    pub notes: usize,
}

/// A foreign key that is checked at the end of the transaction: the values of these rows.
#[derive(Clone, Debug)]
pub struct Deferred {
    /// The table with the key, and the number of the key.
    pub table: u32,
    pub key: u32,
    pub rows: Vec<Row>,
    /// The rows are gone from the other table, and not new in the one with the key.
    pub gone: bool,
}

/// The transaction of a session.
pub struct TxState {
    pub active: bool,
    /// A statement failed: only the end of the transaction or going back to a savepoint is allowed.
    pub failed: bool,
    pub id: u64,
    pub isolation: IsolationLevel,
    pub touched: Vec<Touched>,
    pub ranges: Vec<TouchedRange>,
    /// Records for the WAL, written with the commit.
    pub wal: Vec<u8>,
    /// Some records are in the WAL already.
    pub streamed: bool,
    /// Opened by the server around a single message; ends with it.
    pub implicit: bool,
    /// When it began, in microseconds since 1970: the value of `now()`.
    pub start_us: i64,
    pub savepoints: Vec<Savepoint>,
    pub read_only: bool,
    /// Tables in which it has changed rows.
    pub tables: Vec<u32>,
    /// Tables that nobody else may change before it ends.
    pub holds: Vec<Hold>,
    pub deferred: Vec<Deferred>,
    /// What SET CONSTRAINTS said about all foreign keys, and about some by their numbers.
    pub defer_all: Option<bool>,
    pub defer: Vec<(u32, bool)>,
    /// Rows that it keeps others from changing: see [`crate::locks::Shares`].
    pub shares: Vec<(u32, u32)>,
    /// Messages for other sessions.
    pub notes: Vec<(String, String)>,
    /// LISTEN and UNLISTEN take effect at the end.
    pub listens: Vec<(Option<String>, bool)>,
}

impl Default for TxState {
    fn default() -> Self {
        TxState {
            active: false,
            failed: false,
            id: 0,
            isolation: IsolationLevel::ReadCommitted,
            touched: Vec::new(),
            ranges: Vec::new(),
            wal: Vec::new(),
            streamed: false,
            implicit: false,
            start_us: 0,
            savepoints: Vec::new(),
            read_only: false,
            tables: Vec::new(),
            holds: Vec::new(),
            deferred: Vec::new(),
            defer_all: None,
            defer: Vec::new(),
            notes: Vec::new(),
            listens: Vec::new(),
            shares: Vec::new(),
        }
    }
}

impl TxState {
    /// Back to the state without a transaction. Memory of ordinary size is kept for the next one.
    pub fn reset(&mut self) {
        let small = |cap: usize| cap <= 1 << 16;
        let fresh = TxState {
            isolation: self.isolation,
            touched: std::mem::take(&mut self.touched),
            ranges: std::mem::take(&mut self.ranges),
            wal: std::mem::take(&mut self.wal),
            savepoints: std::mem::take(&mut self.savepoints),
            tables: std::mem::take(&mut self.tables),
            ..TxState::default()
        };
        *self = fresh;
        self.touched.clear();
        self.ranges.clear();
        self.wal.clear();
        self.savepoints.clear();
        self.tables.clear();
        if !small(self.touched.capacity() * size_of::<Touched>()) {
            self.touched = Vec::new();
        }
        if !small(self.wal.capacity()) {
            self.wal = Vec::new();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn commits_become_visible_in_order() {
        let tm = Arc::new(TxManager::default());
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let tm = Arc::clone(&tm);
                std::thread::spawn(move || {
                    let slot = tm.claim_slot();
                    for _ in 0..3000 {
                        let t = tm.new_commit();
                        assert!(tm.publish(t));
                        assert!(tm.pin(slot) >= t);
                        assert!(tm.safe() <= tm.visible.0.load(SeqCst));
                        tm.unpin(slot);
                    }
                    tm.release_slot(slot);
                })
            })
            .collect();
        threads.into_iter().for_each(|t| t.join().unwrap());
        assert_eq!((tm.latest(), tm.safe(), tm.active()), (24_001, 24_001, 0));
    }

    #[test]
    fn a_snapshot_holds_back_the_clean_up() {
        let tm = TxManager::default();
        let (a, b) = (tm.claim_slot(), tm.claim_slot());
        assert_ne!(a, b);
        assert_eq!(tm.pin(a), 1);
        assert!(tm.publish(tm.new_commit()));
        assert_eq!((tm.pin(b), tm.safe(), tm.active()), (2, 1, 2));
        tm.unpin(a);
        assert_eq!(tm.safe(), 2);
        tm.pin(None);
        assert_eq!(tm.safe(), 0);
        tm.unpin(None);
        tm.release_slot(a);
        assert_eq!(tm.claim_slot(), a);
    }

    #[test]
    fn halting_ends_all_waiting() {
        let tm = Arc::new(TxManager::default());
        let _never_published = tm.new_commit();
        let t = tm.new_commit();
        let waiter = {
            let tm = Arc::clone(&tm);
            std::thread::spawn(move || tm.publish(t))
        };
        std::thread::sleep(Duration::from_millis(20));
        tm.halt();
        assert!(!waiter.join().unwrap());
    }

    #[test]
    fn a_checkpoint_waits_for_writers_and_they_for_it() {
        for slotted in [true, false] {
            let tm = Arc::new(TxManager::default());
            let slot = if slotted { tm.claim_slot() } else { None };
            tm.enter_write(slot);
            let other = {
                let tm = Arc::clone(&tm);
                std::thread::spawn(move || {
                    let closed = tm.close();
                    std::thread::sleep(Duration::from_millis(20));
                    closed.open();
                })
            };
            // Only once the gate is closed does it matter that somebody writes.
            while !tm.closed.load(SeqCst) {
                std::thread::yield_now();
            }
            assert!(!other.is_finished());
            tm.leave_write(slot);
            tm.enter_write(slot);
            tm.leave_write(slot);
            other.join().unwrap();
        }
    }

    #[test]
    fn waiting_for_the_end_of_a_transaction() {
        let tm = Arc::new(TxManager::default());
        let held = Arc::new(AtomicBool::new(true));
        let (t, h) = (Arc::clone(&tm), Arc::clone(&held));
        let waiter = std::thread::spawn(move || {
            let start = Instant::now();
            t.wait_end(7, Duration::from_secs(10), || h.load(SeqCst));
            start.elapsed()
        });
        std::thread::sleep(Duration::from_millis(30));
        held.store(false, SeqCst);
        tm.ended(7);
        assert!(waiter.join().unwrap() < Duration::from_secs(5));
        tm.wait_end(7, Duration::from_secs(10), || false);
    }
}
