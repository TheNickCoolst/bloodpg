//! Advisory locks, rows that several transactions hold at the same time, and who waits for whom.
//!
//! A transaction that waits for a row or a lock says here which transaction holds it. If that closes a circle, nobody
//! in it can go on: the youngest one gives up with 40P01, and the others continue.

use std::collections::hash_map::Entry;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering::*};
use std::time::{Duration, Instant};

use crate::error::{Res, pg_err};
use crate::hash::Map;
use crate::sync::lock;

/// What an advisory lock is about. Keys of one `bigint` and of two integers do not meet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LockKey {
    One(i64),
    Two(i64),
    /// The turn of a serializable transaction that may write.
    Serial,
}

/// Who has an advisory lock, and how often. A session has its locks until it gives them back or ends; they have a
/// number of their own, which is negative, so that they never meet that of a transaction.
#[derive(Debug, Default)]
struct Holders {
    /// A session and its transaction, if nobody else may have it.
    alone: Vec<(i64, u32)>,
    shared: Vec<(i64, u32)>,
}

impl Holders {
    fn list(&mut self, share: bool) -> &mut Vec<(i64, u32)> {
        if share { &mut self.shared } else { &mut self.alone }
    }

    /// One who is none of `ours` and in the way.
    fn other(&self, ours: [i64; 2], share: bool) -> Option<i64> {
        let shared = if share { &[] } else { self.shared.as_slice() };
        self.alone.iter().chain(shared).map(|h| h.0).find(|h| !ours.contains(h))
    }
}

/// For each row the transactions that have it, and if they keep others from changing anything in it.
type Sharers = Map<(u32, u32), Vec<(u64, bool)>>;

/// Rows that transactions have locked together: with FOR SHARE, or because a foreign key refers to them. They have
/// table and place, and whoever wants to change one of them looks here after locking it for itself.
#[derive(Default)]
pub struct Shares {
    parts: [Mutex<Sharers>; 16],
    /// Number of rows in there.
    count: AtomicUsize,
}

impl Shares {
    fn part(&self, row: (u32, u32)) -> &Mutex<Sharers> {
        &self.parts[(row.0 ^ row.1 ^ row.1 >> 26) as usize % self.parts.len()]
    }

    /// Lock a row for transaction `tx`. `whole`: nobody may change it; otherwise only its keys have to stay. Returns
    /// false if the transaction had it already.
    pub fn take(&self, row: (u32, u32), tx: u64, whole: bool) -> bool {
        let mut p = lock(self.part(row));
        let all = p.entry(row).or_default();
        if let Some(mine) = all.iter_mut().find(|h| h.0 == tx) {
            mine.1 |= whole;
            return false;
        }
        all.push((tx, whole));
        self.count.fetch_add(1, SeqCst);
        true
    }

    /// Another transaction that is in the way of changing the row, or with `keys` its keys as well.
    #[inline]
    pub fn other(&self, row: (u32, u32), tx: u64, keys: bool) -> Option<u64> {
        if self.count.load(SeqCst) == 0 {
            return None;
        }
        let p = lock(self.part(row));
        p.get(&row)?.iter().find(|h| h.0 != tx && (h.1 || keys)).map(|h| h.0)
    }

    /// Another transaction that holds any row of a table.
    pub fn in_table(&self, table: u32, tx: u64) -> Option<u64> {
        if self.count.load(SeqCst) == 0 {
            return None;
        }
        self.parts.iter().find_map(|p| {
            let p = lock(p);
            p.iter().filter(|r| r.0.0 == table).flat_map(|r| r.1).find(|h| h.0 != tx).map(|h| h.0)
        })
    }

    pub fn release(&self, row: (u32, u32), tx: u64) {
        let mut p = lock(self.part(row));
        if let Entry::Occupied(mut e) = p.entry(row) {
            let before = e.get().len();
            e.get_mut().retain(|h| h.0 != tx);
            self.count.fetch_sub(before - e.get().len(), SeqCst);
            if e.get().is_empty() {
                e.remove();
            }
        }
    }
}

struct Waiting {
    holder: u64,
    /// When it last looked and still had to wait. An entry that nobody renews means nothing.
    at: Instant,
}

/// What a transaction remembers about its waiting.
#[derive(Debug, Default)]
pub struct Waiter {
    /// The transaction is in [`Locks::waits`].
    noted: bool,
    /// Since when it seems to be in a deadlock.
    suspect: Option<Instant>,
}

/// A circle has to be there for so long before it counts.
const DEADLOCK: Duration = Duration::from_millis(5);

#[derive(Default)]
pub struct Locks {
    held: Mutex<Map<LockKey, Holders>>,
    waits: Mutex<Map<u64, Waiting>>,
    /// Transaction that each session has open, for waiting for one of its locks.
    sessions: Mutex<Map<i64, u64>>,
}

/// The number under which a session has its advisory locks.
pub fn session_holder(pid: i32) -> i64 {
    -i64::from(pid) - 1
}

impl Locks {
    /// Take a lock for `holder`, a transaction or a session. `also` is the other number of the same session, whose
    /// locks are not in the way. If another one holds it, returns that.
    pub fn take(&self, key: LockKey, holder: i64, also: i64, share: bool) -> Result<(), i64> {
        let mut held = lock(&self.held);
        let h = held.entry(key).or_default();
        if let Some(other) = h.other([holder, also], share) {
            return Err(other);
        }
        let list = h.list(share);
        match list.iter_mut().find(|x| x.0 == holder) {
            Some(x) => x.1 += 1,
            None => list.push((holder, 1)),
        }
        Ok(())
    }

    /// Would [`Locks::take`] work now?
    pub fn holder(&self, key: LockKey, ours: [i64; 2], share: bool) -> Option<i64> {
        lock(&self.held).get(&key).and_then(|h| h.other(ours, share))
    }

    /// Give a lock back once. False: `holder` does not have it.
    pub fn give_back(&self, key: LockKey, holder: i64, share: bool) -> bool {
        let mut held = lock(&self.held);
        let Entry::Occupied(mut e) = held.entry(key) else { return false };
        let list = e.get_mut().list(share);
        let hit = list.iter_mut().find(|x| x.0 == holder).map(|x| x.1 -= 1).is_some();
        list.retain(|x| x.1 > 0);
        if e.get().alone.is_empty() && e.get().shared.is_empty() {
            e.remove();
        }
        hit
    }

    /// Release all locks of a transaction or session.
    pub fn release(&self, holder: i64) {
        lock(&self.held).retain(|_, h| {
            h.alone.retain(|x| x.0 != holder);
            h.shared.retain(|x| x.0 != holder);
            !h.alone.is_empty() || !h.shared.is_empty()
        });
    }

    /// All advisory locks: key, holder, and if others can share it.
    pub fn all(&self) -> Vec<(LockKey, i64, bool)> {
        let held = lock(&self.held);
        let of = |(k, h): (&LockKey, &Holders)| {
            let alone = h.alone.iter().map(|x| (*k, x.0, false));
            alone.chain(h.shared.iter().map(|x| (*k, x.0, true))).collect::<Vec<_>>()
        };
        held.iter().flat_map(of).collect()
    }

    /// Session `pid` has opened this transaction, or with 0 none any more.
    pub fn opened(&self, pid: i32, tx: u64) {
        let mut s = lock(&self.sessions);
        if tx == 0 {
            s.remove(&session_holder(pid))
        } else {
            s.insert(session_holder(pid), tx)
        };
    }

    /// The transaction behind a holder; 0 if it is a session without one.
    pub fn transaction_of(&self, holder: i64) -> u64 {
        u64::try_from(holder).unwrap_or_else(|_| lock(&self.sessions).get(&holder).copied().unwrap_or(0))
    }

    /// Who waits for whom, by transactions.
    pub fn waiting(&self) -> Vec<(u64, u64)> {
        let now = Instant::now();
        let fresh = |w: &Waiting| now.duration_since(w.at) < Duration::from_secs(1);
        lock(&self.waits).iter().filter(|(_, w)| fresh(w)).map(|(me, w)| (*me, w.holder)).collect()
    }

    /// Transaction `me` waits for `holder`; an error if it has to give up. Call it again as long as that lasts.
    pub fn wait(&self, me: u64, holder: u64, w: &mut Waiter) -> Res<()> {
        // Whoever holds nothing cannot be part of a circle.
        if me == 0 || holder == 0 || me == holder {
            return Ok(());
        }
        let now = Instant::now();
        let mut waits = lock(&self.waits);
        waits.insert(me, Waiting { holder, at: now });
        w.noted = true;
        let (mut oldest, mut youngest, mut cur) = (now, me, holder);
        // Everybody waits for one transaction at a time: following them ends, or comes back to the beginning.
        let circle = (0..=waits.len()).find_map(|_| {
            let Some(x) = waits.get(&cur) else { return Some(false) };
            oldest = oldest.min(x.at);
            youngest = youngest.max(cur);
            cur = x.holder;
            (cur == me).then_some(youngest == me)
        });
        drop(waits);
        if circle != Some(true) {
            w.suspect = None;
            return Ok(());
        }
        let since = *w.suspect.get_or_insert(now);
        // All of them have looked again since the circle was first seen, and still wait.
        if now - since >= DEADLOCK && oldest > since {
            w.suspect = None;
            return Err(pg_err("40P01", "deadlock detected"));
        }
        Ok(())
    }

    /// The transaction is over.
    pub fn forget(&self, tx: u64, w: &mut Waiter) {
        if std::mem::take(&mut w.noted) {
            lock(&self.waits).remove(&tx);
        }
        w.suspect = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locks_belong_to_transactions() {
        let l = Locks::default();
        let take = |key, me, share| l.take(key, me, me, share);
        assert_eq!(take(LockKey::One(5), 1, false), Ok(()));
        assert_eq!(take(LockKey::One(5), 1, false), Ok(()));
        assert_eq!(take(LockKey::One(5), 2, false), Err(1));
        assert_eq!(take(LockKey::Two(5), 2, false), Ok(()));
        assert_eq!(l.holder(LockKey::One(5), [2, 2], false), Some(1));
        l.release(1);
        assert_eq!(take(LockKey::One(5), 2, false), Ok(()));
    }

    #[test]
    fn sessions_count_and_share() {
        let l = Locks::default();
        let (a, b) = (session_holder(7), session_holder(8));
        assert!(l.take(LockKey::One(1), a, 1, false).is_ok() && l.take(LockKey::One(1), a, 1, false).is_ok());
        assert!(l.give_back(LockKey::One(1), a, false));
        assert_eq!(l.take(LockKey::One(1), b, 2, false), Err(a));
        // Its own transaction is not kept out, but another one is.
        assert!(l.take(LockKey::One(1), 1, a, false).is_ok());
        assert!(l.give_back(LockKey::One(1), a, false) && !l.give_back(LockKey::One(1), a, false));
        assert_eq!(l.take(LockKey::One(1), b, 2, true), Err(1));
        l.release(1);
        assert!(l.take(LockKey::One(1), b, 2, true).is_ok() && l.take(LockKey::One(1), a, 1, true).is_ok());
        assert_eq!(l.take(LockKey::One(1), a, 1, false), Err(b));
        l.release(b);
        assert!(l.take(LockKey::One(1), a, 1, false).is_ok() && l.all().len() == 2);
        l.opened(7, 99);
        assert_eq!((l.transaction_of(a), l.transaction_of(b), l.transaction_of(5)), (99, 0, 5));
    }

    #[test]
    fn rows_can_have_several_holders() {
        let s = Shares::default();
        assert_eq!(s.other((1, 2), 9, true), None);
        assert!(s.take((1, 2), 5, false) && !s.take((1, 2), 5, false) && s.take((1, 2), 6, false));
        assert_eq!((s.other((1, 2), 5, true), s.other((1, 2), 5, false)), (Some(6), None));
        s.take((1, 2), 6, true);
        assert_eq!((s.other((1, 2), 5, false), s.in_table(1, 6), s.in_table(2, 6)), (Some(6), Some(5), None));
        s.release((1, 2), 6);
        s.release((1, 2), 5);
        assert_eq!((s.other((1, 2), 9, true), s.count.load(SeqCst)), (None, 0));
    }

    #[test]
    fn the_youngest_in_a_circle_gives_up() {
        let l = Locks::default();
        let mut w = [Waiter::default(), Waiter::default(), Waiter::default()];
        let mut lost = None;
        for _ in 0..50 {
            for (i, (me, holder)) in [(1, 2), (2, 3), (3, 1)].into_iter().enumerate() {
                if l.wait(me, holder, &mut w[i]).is_err() {
                    lost = lost.or(Some(me));
                }
            }
            std::thread::sleep(Duration::from_millis(1));
            if lost.is_some() {
                break;
            }
        }
        assert_eq!(lost, Some(3));
        l.forget(3, &mut w[2]);
        for _ in 0..10 {
            assert!(l.wait(1, 2, &mut w[0]).is_ok() && l.wait(2, 3, &mut w[1]).is_ok());
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
