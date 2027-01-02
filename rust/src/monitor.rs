//! Open connections and what others may ask of them: cancel a statement, keep to a time limit, end the connection.
//!
//! A session only says what it is doing. A thread looks at that every [`ROUND`] and raises a flag, and the loops of
//! the executor look at the flag.

use std::cell::RefCell;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::error::{PgError, Res, pg_err};
use crate::net::Link;
use crate::session::now_us;
use crate::sync::lock;
use crate::tally::{Tally, Totals};

/// There are never more connections than this.
pub const MOST: usize = 1000;
/// Time between two looks, and with that how exact the limits are.
pub const ROUND: Duration = Duration::from_millis(25);
/// So long a client has to log in.
const LOGIN: Duration = Duration::from_secs(30);
/// If memory is short, statements that run longer than this are ended.
const MEMORY_GRACE: Duration = Duration::from_millis(250);

/// What a session does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u64)]
pub enum Doing {
    /// Waiting for its client.
    Idle = 0,
    Running = 1,
    /// Waiting for its client with an open transaction.
    IdleInTransaction = 2,
    LoggingIn = 3,
}

/// Why something has to stop.
#[derive(Clone, Copy, Debug)]
#[repr(u64)]
enum Stop {
    Cancel = 1,
    Timeout = 2,
    Memory = 3,
    Shutdown = 4,
    /// It did nothing for too long, inside of a transaction, at the login, or at all.
    Idle = 5,
    /// Its transaction is too old.
    Transaction = 6,
    /// What it reads is about to be changed by the server that this one follows.
    Conflict = 7,
}

/// There is room for so many reasons beside the number of what was going on.
const REASONS: u64 = 16;

/// Places of the limits in [`Cell::limits`].
const STATEMENT: usize = 0;
const IDLE_IN_TRANSACTION: usize = 1;
const IDLE: usize = 2;
const TRANSACTION: usize = 3;

/// What a session counts.
#[derive(Clone, Copy, Debug)]
pub enum Count {
    Statements,
    /// Those that failed.
    Errors,
    /// Transactions, also those of single statements.
    Commits,
    Rollbacks,
}

/// Numbers in the order of [`Count`].
pub type Counts = [u64; 4];

/// The public side of a session.
#[repr(align(64))]
#[derive(Debug, Default)]
pub struct Cell {
    /// The value of `doing` that this is meant for, times [`REASONS`], plus a [`Stop`]. A request that comes late therefore
    /// never hits the next statement.
    stop: AtomicU64,
    /// A counter times 4 plus a [`Doing`].
    doing: AtomicU64,
    /// Limits in ns, 0 for none: for a statement, for waiting inside of a transaction and outside of one, and for a
    /// whole transaction.
    limits: [AtomicU64; 4],
    /// Number of the open transaction, or 0, and when it began.
    tx: AtomicU64,
    tx_start: AtomicI64,
    /// When the session began what it is doing.
    changed: AtomicI64,
    /// Only the session itself writes here.
    counts: [AtomicU64; 4],
    /// The place of its snapshot, counted from 1: see [`crate::txn::Slot`].
    slot: AtomicUsize,
    about: Mutex<About>,
    tally: Mutex<Tally>,
}

/// What others can see of a session (`pg_stat_activity`).
#[derive(Debug, Default)]
struct About {
    user: String,
    database: String,
    app: String,
    since: i64,
    /// The running statement, or the last one, and when it began.
    query: Vec<u8>,
    query_start: i64,
}

thread_local! {
    /// The session that this thread works for.
    static HERE: RefCell<Option<Arc<Cell>>> = const { RefCell::new(None) };
}

/// This thread works for a session from now on. Returns for which one it did before.
pub fn enter(cell: Option<Arc<Cell>>) -> Option<Arc<Cell>> {
    HERE.with(|h| h.replace(cell))
}

pub fn current() -> Option<Arc<Cell>> {
    HERE.with(|h| h.borrow().clone())
}

/// [`Cell::check`] for functions that know nothing but their arguments and can still take long.
pub fn check_here() -> Res<()> {
    HERE.with(|h| h.borrow().as_ref().map_or(Ok(()), |c| c.check()))
}

/// So much of a statement is kept.
const QUERY_SHOWN: usize = 1024;

/// A line of `pg_stat_activity`.
#[derive(Clone, Debug)]
pub struct Activity {
    pub pid: i32,
    pub user: String,
    pub database: String,
    pub app: String,
    pub since: i64,
    pub transaction: i64,
    pub query: String,
    pub query_start: i64,
    pub changed: i64,
    pub state: &'static str,
}

/// The moment when the server began, and what the clock of the day said then.
static BEGAN: LazyLock<(Instant, AtomicI64)> = LazyLock::new(|| (Instant::now(), AtomicI64::new(now_us())));

/// Microseconds since 1970 for a moment, without asking the clock of the day.
#[inline]
pub fn wall(at: Instant) -> i64 {
    let (began, day) = &*BEGAN;
    day.load(Relaxed) + micros(at.saturating_duration_since(*began))
}

fn micros(d: Duration) -> i64 {
    d.as_secs() as i64 * 1_000_000 + i64::from(d.subsec_micros())
}

/// Somebody may have set the clock of the day.
pub fn tune_wall() {
    let (began, day) = &*BEGAN;
    day.store(now_us() - micros(began.elapsed()), Relaxed);
}

impl Cell {
    /// Say what the session does from now on.
    #[inline]
    pub fn set(&self, what: Doing) {
        self.set_at(what, Instant::now());
    }

    /// The same for a moment that is known already.
    #[inline]
    pub fn set_at(&self, what: Doing, at: Instant) {
        self.changed.store(wall(at), Relaxed);
        self.doing.store((self.doing.load(Relaxed) / 4 + 1) * 4 + what as u64, Release);
    }

    fn is(&self, what: Doing) -> bool {
        self.doing.load(Acquire) % 4 == what as u64
    }

    /// When it began what it is doing now: for a running statement, when that began.
    pub fn changed(&self) -> i64 {
        self.changed.load(Relaxed)
    }

    /// Where the snapshots of the session are.
    pub fn note_slot(&self, slot: crate::txn::Slot) {
        self.slot.store(slot.map_or(0, |s| s + 1), Release);
    }

    /// Who has logged in.
    pub fn introduce(&self, user: &str, database: &str, app: &str) {
        let mut a = lock(&self.about);
        (a.user, a.database, a.app) = (user.to_owned(), database.to_owned(), app.to_owned());
        if a.since == 0 {
            a.since = now_us();
        }
    }

    /// The statement that runs from now on.
    #[inline]
    pub fn note_query(&self, sql: &[u8]) {
        let mut a = lock(&self.about);
        a.query.clear();
        a.query.extend_from_slice(&sql[..sql.len().min(QUERY_SHOWN)]);
        a.query_start = self.changed.load(Relaxed);
    }

    #[inline]
    pub fn bump(&self, what: Count) {
        let n = &self.counts[what as usize];
        n.store(n.load(Relaxed) + 1, Relaxed);
    }

    /// A statement has run: see [`Tally::count`].
    #[inline]
    pub fn count(&self, id: u64, ns: u64, rows: u64, text: impl FnOnce() -> String) -> bool {
        lock(&self.tally).count(id, ns, rows, text)
    }

    /// A transaction begins, or ends with 0.
    #[inline]
    pub fn note_transaction(&self, tx: u64, start: i64) {
        self.tx_start.store(start, Relaxed);
        self.tx.store(tx, Release);
    }

    /// Set the limits, in the order of [`Cell::limits`].
    pub fn limit(&self, all: [Option<Duration>; 4]) {
        for (to, d) in self.limits.iter().zip(all) {
            to.store(d.map_or(0, |d| d.as_nanos() as u64), Release);
        }
    }

    /// Is this longer than a limit allows?
    fn is_over(&self, limit: usize, took: Duration) -> bool {
        let ns = self.limits[limit].load(Acquire);
        ns != 0 && took.as_nanos() >= u128::from(ns)
    }

    /// An error if somebody asked to stop this statement. Cheap enough for every block of rows.
    #[inline]
    pub fn check(&self) -> Res<()> {
        if self.stop.load(Acquire) == 0 { Ok(()) } else { self.stopped() }
    }

    /// The reason to stop what the session does now.
    fn reason(&self) -> Option<u64> {
        let flag = self.stop.load(Acquire);
        (flag / REASONS == self.doing.load(Acquire) && flag != 0).then_some(flag % REASONS)
    }

    #[cold]
    fn stopped(&self) -> Res<()> {
        let Some(why) = self.reason() else { return Ok(()) };
        Err(match why {
            w if w == Stop::Timeout as u64 => pg_err("57014", "canceling statement due to statement timeout"),
            w if w == Stop::Memory as u64 => {
                pg_err("53200", "out of memory: the server is at its memory limit and ends long statements")
            }
            w if w == Stop::Shutdown as u64 => pg_err("57P01", "terminating connection due to administrator command"),
            w if w == Stop::Transaction as u64 => pg_err("25P04", "terminating connection due to transaction timeout"),
            w if w == Stop::Conflict as u64 => pg_err("40001", "canceling statement due to conflict with recovery")
                .detail("The server that this one follows has changed definitions that the statement may depend on."),
            _ => pg_err("57014", "canceling statement due to user request"),
        })
    }

    /// Why the connection was ended while it waited for its client.
    pub fn ended_by(&self) -> Option<PgError> {
        match self.reason()? {
            w if w == Stop::Shutdown as u64 => {
                Some(pg_err("57P01", "terminating connection due to administrator command"))
            }
            w if w == Stop::Transaction as u64 => {
                Some(pg_err("25P04", "terminating connection due to transaction timeout"))
            }
            w if w == Stop::Conflict as u64 => {
                Some(pg_err("40001", "terminating connection due to conflict with recovery"))
            }
            w if w != Stop::Idle as u64 => None,
            _ if self.is(Doing::LoggingIn) => Some(pg_err("57014", "canceling authentication due to timeout")),
            _ if self.is(Doing::Idle) => Some(pg_err("57P05", "terminating connection due to idle-session timeout")),
            _ => Some(pg_err("25P03", "terminating connection due to idle-in-transaction timeout")),
        }
    }

    fn raise(&self, why: Stop) {
        self.stop.store(self.doing.load(Acquire) * REASONS + why as u64, Release);
    }

    /// Ask a running statement to stop.
    fn stop(&self, why: Stop) {
        if self.is(Doing::Running) {
            self.raise(why);
        }
    }
}

/// What is known about a connection.
#[derive(Debug)]
struct Card {
    pid: i32,
    secret: i32,
    stream: Option<Arc<Link>>,
    cell: Arc<Cell>,
    /// The connection has to end, and why.
    doomed: Option<Stop>,
    /// What the session did when the monitor looked last, and since when.
    doing: u64,
    since: Instant,
}

impl Card {
    /// End the connection: its next read finds the end of the stream. It can still send, so the client learns why.
    fn hang_up(&self, why: Stop) {
        self.cell.raise(why);
        if let Some(s) = &self.stream {
            s.end_input();
        }
    }
}

/// All open connections.
#[derive(Debug, Default)]
pub struct Sessions {
    cards: Mutex<Vec<Card>>,
    /// What closed connections had counted.
    past: Mutex<Counts>,
    totals: Mutex<Totals>,
}

impl Sessions {
    /// Register a connection. `None` if there are `most` already.
    pub fn open(&self, pid: i32, secret: i32, stream: Option<Arc<Link>>, most: usize) -> Option<Arc<Cell>> {
        let mut cards = lock(&self.cards);
        if cards.len() >= most.min(MOST) {
            return None;
        }
        let cell = Arc::new(Cell::default());
        cell.set(Doing::LoggingIn);
        let doing = cell.doing.load(Relaxed);
        cards.push(Card { pid, secret, stream, cell: Arc::clone(&cell), doomed: None, doing, since: Instant::now() });
        Some(cell)
    }

    pub fn close(&self, pid: i32) {
        let mut cards = lock(&self.cards);
        let Some(i) = cards.iter().position(|c| c.pid == pid) else { return };
        let card = cards.remove(i);
        // As long as the lock is held, nobody can see the sum without this session.
        for (sum, n) in lock(&self.past).iter_mut().zip(&card.cell.counts) {
            *sum += n.load(Relaxed);
        }
        drop(cards);
        self.collect(&card.cell);
    }

    /// What all sessions have counted since the server began.
    pub fn counts(&self) -> Counts {
        let cards = lock(&self.cards);
        let mut sum = *lock(&self.past);
        for c in cards.iter() {
            sum.iter_mut().zip(&c.cell.counts).for_each(|(sum, n)| *sum += n.load(Relaxed));
        }
        sum
    }

    /// Take over what a session has counted about its statements.
    pub fn collect(&self, cell: &Cell) {
        let user = lock(&cell.about).user.clone();
        lock(&self.totals).collect(&user, &mut lock(&cell.tally));
    }

    /// Do something with the statistics about all statements so far.
    pub fn statements<T>(&self, f: impl FnOnce(&mut Totals) -> T) -> T {
        let cells: Vec<Arc<Cell>> = lock(&self.cards).iter().map(|c| Arc::clone(&c.cell)).collect();
        cells.iter().for_each(|c| self.collect(c));
        f(&mut lock(&self.totals))
    }

    /// Number of statements that run right now.
    pub fn running(&self) -> usize {
        lock(&self.cards).iter().filter(|c| c.cell.is(Doing::Running)).count()
    }

    pub fn count(&self) -> usize {
        lock(&self.cards).len()
    }

    /// What all of them are doing.
    pub fn activity(&self) -> Vec<Activity> {
        let of = |c: &Card| {
            let a = lock(&c.cell.about);
            Activity {
                pid: c.pid,
                user: a.user.clone(),
                database: a.database.clone(),
                app: a.app.clone(),
                since: a.since,
                transaction: if c.cell.tx.load(Acquire) == 0 { 0 } else { c.cell.tx_start.load(Relaxed) },
                query: String::from_utf8_lossy(&a.query).into_owned(),
                query_start: a.query_start,
                changed: c.cell.changed(),
                state: match c.cell.doing.load(Acquire) % 4 {
                    1 => "active",
                    2 => "idle in transaction",
                    _ => "idle",
                },
            }
        };
        lock(&self.cards).iter().map(of).collect()
    }

    /// Sessions with the numbers of their open transactions.
    pub fn transactions(&self) -> Vec<(i32, u64)> {
        let all = lock(&self.cards);
        all.iter().map(|c| (c.pid, c.cell.tx.load(Acquire))).filter(|x| x.1 != 0).collect()
    }

    /// Stop the statement of a session. A request from outside needs its secret.
    pub fn cancel(&self, pid: i32, secret: Option<i32>) -> bool {
        let cards = lock(&self.cards);
        let card = cards.iter().find(|c| c.pid == pid && secret.is_none_or(|s| s == c.secret));
        card.inspect(|c| c.cell.stop(Stop::Cancel)).is_some()
    }

    /// Stop the statement of a session and end its connection.
    pub fn terminate(&self, pid: i32) -> bool {
        let mut cards = lock(&self.cards);
        let card = cards.iter_mut().find(|c| c.pid == pid);
        card.map(|c| {
            c.doomed = Some(Stop::Shutdown);
            c.cell.stop(Stop::Shutdown);
        })
        .is_some()
    }

    /// End the statements of all sessions whose snapshots, by their place, are in the way of changes from another
    /// server. Returns how many there are.
    pub fn conflict(&self, in_the_way: impl Fn(usize) -> bool) -> usize {
        let mut n = 0;
        for c in lock(&self.cards).iter_mut() {
            let slot = c.cell.slot.load(Acquire);
            if slot == 0 || !in_the_way(slot - 1) {
                continue;
            }
            n += 1;
            c.cell.stop(Stop::Conflict);
            // A transaction that keeps its snapshot while its client thinks can only end with the connection.
            if c.cell.is(Doing::IdleInTransaction) {
                c.doomed = Some(Stop::Conflict);
            }
        }
        n
    }

    /// Stop all statements because the server ends.
    pub fn stop_all(&self) {
        lock(&self.cards).iter().for_each(|c| c.cell.stop(Stop::Shutdown));
    }

    /// End all connections that wait for their client.
    pub fn hang_up_all(&self) {
        lock(&self.cards).iter().for_each(|c| c.hang_up(Stop::Shutdown));
    }

    /// One round of the monitor. `short`: the process is at its memory limit. Returns how many connections it ended.
    pub fn watch(&self, short: bool) -> usize {
        let mut ended = 0;
        for c in lock(&self.cards).iter_mut() {
            let doing = c.cell.doing.load(Acquire);
            if matches!(c.cell.reason(), Some(w) if w == Stop::Idle as u64) {
                continue;
            }
            let began = c.cell.tx_start.load(Relaxed);
            if c.doomed.is_none()
                && c.cell.tx.load(Acquire) != 0
                && c.cell.is_over(TRANSACTION, Duration::from_micros((now_us() - began).max(0) as u64))
            {
                c.doomed = Some(Stop::Transaction);
                c.cell.stop(Stop::Transaction);
                continue;
            }
            if let Some(why) = c.doomed {
                c.hang_up(why);
                ended += 1;
                continue;
            }
            if doing != c.doing {
                (c.doing, c.since) = (doing, Instant::now());
                continue;
            }
            let took = c.since.elapsed();
            let is = |what: Doing| doing % 4 == what as u64;
            if is(Doing::Running) {
                if c.cell.is_over(STATEMENT, took) {
                    c.cell.stop(Stop::Timeout);
                } else if short && took >= MEMORY_GRACE {
                    c.cell.stop(Stop::Memory);
                }
            } else if is(Doing::IdleInTransaction) && c.cell.is_over(IDLE_IN_TRANSACTION, took)
                || is(Doing::Idle) && c.cell.is_over(IDLE, took)
                || is(Doing::LoggingIn) && took >= LOGIN
            {
                c.hang_up(Stop::Idle);
                ended += 1;
            }
        }
        ended
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_hits_only_the_statement_it_was_meant_for() {
        let s = Sessions::default();
        let a = s.open(1, 11, None, 2).unwrap();
        let b = s.open(2, 22, None, 2).unwrap();
        assert!(s.open(3, 33, None, 2).is_none());
        a.set(Doing::Running);
        b.set(Doing::Running);
        assert_eq!((s.running(), s.count()), (2, 2));
        assert!(!s.cancel(1, Some(22)) && a.check().is_ok());
        assert!(s.cancel(1, Some(11)) && b.check().is_ok());
        assert_eq!(a.check().unwrap_err().code, "57014");
        a.set(Doing::Running);
        assert!(a.check().is_ok());
        a.set(Doing::Idle);
        assert!(s.cancel(1, None));
        a.set(Doing::Running);
        assert!(a.check().is_ok());
        s.close(1);
        assert!(!s.cancel(1, None) && s.open(4, 0, None, 2).is_some());
    }

    #[test]
    fn limits() {
        let s = Sessions::default();
        let c = s.open(1, 0, None, 9).unwrap();
        let ms = Some(Duration::from_millis(5));
        c.limit([ms, ms, ms, None]);
        for (what, code) in [(Doing::Running, "57014"), (Doing::IdleInTransaction, "25P03"), (Doing::Idle, "57P05")] {
            c.set(what);
            assert_eq!(s.watch(false), 0);
            std::thread::sleep(Duration::from_millis(10));
            s.watch(false);
            let e = if what == Doing::Running { c.check().err() } else { c.ended_by() };
            assert_eq!(e.unwrap().code, code);
        }
        c.set(Doing::Running);
        c.limit([None; 4]);
        s.watch(true);
        s.watch(true);
        assert!(c.check().is_ok());
        // A transaction that takes too long ends with its connection, also in the middle of a statement.
        let old = s.open(7, 0, None, 9).unwrap();
        old.limit([None, None, None, ms]);
        old.set(Doing::Running);
        old.note_transaction(3, now_us() - 1_000_000);
        assert_eq!(s.watch(false), 0);
        assert_eq!(old.check().unwrap_err().code, "25P04");
        assert_eq!((s.watch(false), old.ended_by().unwrap().code), (1, "25P04"));
        s.close(7);
        assert!(s.terminate(1) && !s.terminate(2));
        assert_eq!(c.check().unwrap_err().code, "57P01");
        c.set(Doing::Idle);
        assert_eq!(s.watch(false), 1);
        assert_eq!(c.ended_by().unwrap().code, "57P01");
    }
}
