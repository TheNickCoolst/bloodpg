//! The servers that follow this one, as its WAL sees them: what they have got, what has to be kept for them, and whether
//! a commit has to wait for them. The connection of each is in `wire.rs`, and the other side of it in `follow.rs`.

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::net::Link;
use crate::server::log_line;
use crate::session::now_us;
use crate::sync::lock;

/// The WAL that a server needs is kept for so long after its connection has ended.
const RETURN: Duration = Duration::from_secs(600);

/// A server that follows this one.
#[derive(Debug)]
pub struct Feed {
    pub pid: i32,
    pub user: String,
    pub name: String,
    pub since: i64,
    link: Arc<Link>,
    /// It is getting a copy of everything first.
    pub base: AtomicBool,
    /// Positions in the WAL: sent, on its disk, and visible there.
    pub sent: AtomicU64,
    pub stored: AtomicU64,
    pub applied: AtomicU64,
    /// When it has answered last, and how far it was behind then, in µs.
    pub replied: AtomicI64,
    pub behind: AtomicI64,
}

impl Feed {
    pub fn new(pid: i32, user: &str, name: &str, link: Arc<Link>, at: u64) -> Feed {
        let now = now_us();
        let position = || AtomicU64::new(at);
        Feed {
            pid,
            user: user.to_owned(),
            name: name.to_owned(),
            since: now,
            link,
            base: AtomicBool::new(false),
            sent: position(),
            stored: position(),
            applied: position(),
            replied: AtomicI64::new(now),
            behind: AtomicI64::new(0),
        }
    }
}

/// One that has left: its name, what it has on its disk, and when that was.
#[derive(Debug)]
struct Left {
    name: String,
    stored: u64,
    at: Instant,
}

/// All of them.
#[derive(Debug, Default)]
pub struct Feeds {
    all: Mutex<Vec<Arc<Feed>>>,
    count: AtomicUsize,
    left: Mutex<Vec<Left>>,
    /// Somebody has stored more.
    progress: Condvar,
    /// How long a commit waits until one of them has stored it, in ms. 0: not at all.
    wait_ms: AtomicU64,
    /// That took too long: nobody waits until one of them has caught up.
    alone: AtomicBool,
    /// The server ends: they get the rest, and then they have to go.
    ending: AtomicBool,
}

impl Feeds {
    /// From now on a commit waits so long for another server; `Duration::MAX` is forever.
    pub fn wait_for_one(&self, most: Duration) {
        self.wait_ms.store(u64::try_from(most.as_millis()).unwrap_or(u64::MAX), Release);
    }

    /// Do commits wait? And if they should, are there servers that answer?
    pub fn waits(&self) -> (bool, bool) {
        (self.wait_ms.load(Acquire) != 0, !self.alone.load(Acquire))
    }

    pub fn enter(&self, f: Feed) -> Arc<Feed> {
        let f = Arc::new(f);
        let mut all = lock(&self.all);
        // It is back.
        lock(&self.left).retain(|l| l.name != f.name);
        all.push(Arc::clone(&f));
        self.count.store(all.len(), Release);
        f
    }

    /// The connection has ended. With `returns`, the WAL that it needs to go on is kept for a while.
    pub fn leave(&self, f: &Arc<Feed>, returns: bool) {
        let mut all = lock(&self.all);
        all.retain(|x| !Arc::ptr_eq(x, f));
        if returns && !f.base.load(Acquire) {
            let gone = Left { name: f.name.clone(), stored: f.stored.load(Acquire), at: Instant::now() };
            lock(&self.left).push(gone);
        }
        self.count.store(all.len(), Release);
        self.progress.notify_all();
    }

    pub fn all(&self) -> Vec<Arc<Feed>> {
        lock(&self.all).clone()
    }

    pub fn is_empty(&self) -> bool {
        self.count.load(Acquire) == 0
    }

    /// There is something for them: more of the WAL, or it is time for a sign of life.
    pub fn wake(&self) {
        if !self.is_empty() {
            lock(&self.all).iter().for_each(|f| f.link.wake());
        }
    }

    /// One of them has stored everything up to here. `end`: where the log of this server is.
    pub fn stored(&self, f: &Feed, at: u64, end: u64) {
        let _all = lock(&self.all);
        f.stored.fetch_max(at, AcqRel);
        if at >= end && self.alone.swap(false, AcqRel) {
            log_line(&format!("standby \"{}\" has caught up: commits wait for it again", f.name));
        }
        self.progress.notify_all();
    }

    /// The log of this server is on its disk up to `end`. If commits have to be on the disk of another server as well,
    /// wait for that.
    pub fn written(&self, end: u64) {
        self.wake();
        let most = self.wait_ms.load(Acquire);
        if most == 0 || self.alone.load(Acquire) {
            return;
        }
        let begin = Instant::now();
        let mut all = lock(&self.all);
        while !all.iter().any(|f| f.stored.load(Acquire) >= end) && !self.ending.load(Acquire) {
            if begin.elapsed().as_millis() as u64 >= most {
                self.alone.store(true, Release);
                log_line("no standby confirms the changes: this server goes on without one");
                return;
            }
            all = match self.progress.wait_timeout(all, Duration::from_millis(100)) {
                Ok((g, _)) => g,
                Err(e) => e.into_inner().0,
            };
        }
    }

    /// The WAL from this position on is still needed.
    pub fn needed(&self) -> u64 {
        let of_all = lock(&self.all).iter().map(|f| f.stored.load(Acquire)).min();
        let mut left = lock(&self.left);
        left.retain(|l| l.at.elapsed() < RETURN);
        left.iter().map(|l| l.stored).chain(of_all).min().unwrap_or(u64::MAX)
    }

    /// Keep nothing for those who need the WAL before this position: they begin again from a copy.
    pub fn give_up(&self, before: u64) {
        for l in lock(&self.left).extract_if(.., |l| l.stored < before) {
            log_line(&format!("standby \"{}\" has been away for too long: its changes are not kept any more", l.name));
        }
        for f in lock(&self.all).iter().filter(|f| f.stored.load(Acquire) < before) {
            log_line(&format!("standby \"{}\" is too far behind: it has to begin again", f.name));
            f.base.store(true, Release);
            f.link.end_input();
        }
    }

    /// The server ends. They get what there is, and nobody waits for them any more.
    pub fn end(&self) {
        self.ending.store(true, Release);
        self.progress.notify_all();
        self.wake();
    }

    pub fn is_ending(&self) -> bool {
        self.ending.load(Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    fn feed(name: &str, at: u64) -> (Feed, UnixStream) {
        let (a, b) = UnixStream::pair().unwrap();
        (Feed::new(1, "u", name, Arc::new(Link::from(a)), at), b)
    }

    #[test]
    fn what_is_kept_for_whom() {
        let all = Feeds::default();
        assert_eq!((all.needed(), all.is_empty()), (u64::MAX, true));
        let (a, _a) = feed("a", 100);
        let (b, _b) = feed("b", 50);
        let (a, b) = (all.enter(a), all.enter(b));
        assert_eq!((all.needed(), all.all().len()), (50, 2));
        all.stored(&b, 200, 300);
        assert_eq!(all.needed(), 100);
        all.leave(&a, true);
        assert_eq!(all.needed(), 100);
        // It returns and goes on.
        let (a, _a) = feed("a", 150);
        let a = all.enter(a);
        assert_eq!(all.needed(), 150);
        all.leave(&a, true);
        all.give_up(160);
        assert_eq!(all.needed(), 200);
        all.leave(&b, false);
        assert_eq!(all.needed(), u64::MAX);
    }

    #[test]
    fn commits_wait_for_one() {
        let all = Arc::new(Feeds::default());
        all.written(5);
        all.wait_for_one(Duration::from_secs(20));
        let (a, _a) = feed("a", 0);
        let a = all.enter(a);
        let other = {
            let (all, a) = (Arc::clone(&all), Arc::clone(&a));
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(30));
                all.stored(&a, 4, 5);
                std::thread::sleep(Duration::from_millis(30));
                all.stored(&a, 5, 5);
            })
        };
        let begin = Instant::now();
        all.written(5);
        assert!(begin.elapsed() >= Duration::from_millis(55) && begin.elapsed() < Duration::from_secs(10));
        other.join().unwrap();
        // Nobody answers: then it goes on alone, until somebody has caught up.
        all.wait_for_one(Duration::from_millis(50));
        all.written(9);
        assert_eq!(all.waits(), (true, false));
        all.stored(&a, 8, 9);
        assert_eq!(all.waits(), (true, false));
        all.stored(&a, 9, 9);
        assert_eq!(all.waits(), (true, true));
        all.end();
        let begin = Instant::now();
        all.wait_for_one(Duration::MAX);
        all.written(99);
        assert!(begin.elapsed() < Duration::from_secs(5));
    }
}
