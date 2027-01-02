//! The server: accepting connections, and the work that goes on beside them.

use std::io;
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering::*};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};

use crate::auth::Users;
use crate::database::Database;
use crate::datetime::push_timestamp;
use crate::encode;
use crate::error::{Res, pg_err};
use crate::fail;
use crate::follow::{self, Target};
use crate::monitor::ROUND;
use crate::net::{Door, Listener, Socket};
use crate::persist::Found;
use crate::session::now_us;
use crate::sync::lock;
use crate::{backup, metrics, stack, tls, wire};

/// Connections beyond the limit that are let in far enough to be told so, or to cancel a statement.
pub const SPARE: usize = 8;
/// Running statements may take this long to finish when the server ends. Then they are stopped.
const FINISH: Duration = Duration::from_secs(3);
const STOP: Duration = Duration::from_secs(2);

/// Write a line to the log of the server.
pub fn log_line(text: &str) {
    let (mut out, us) = (Vec::new(), now_us());
    push_timestamp(us - us % 1_000_000, false, &mut out);
    let second = String::from_utf8_lossy(&out).replacen(' ', "T", 1);
    eprintln!("{second}.{:03}Z bloodpg: {text}", us % 1_000_000 / 1000);
}

/// Where the server gets its secrets. It reads them again on SIGHUP.
#[derive(Clone, Debug, Default)]
pub struct Files {
    pub passwords: Option<PathBuf>,
    /// Certificate with its chain, and key.
    pub tls: Option<(PathBuf, PathBuf)>,
}

impl Files {
    /// Read everything, and take it over if all of it is right.
    pub fn load(&self, db: &Database) -> Res<()> {
        let users = self.passwords.as_deref().map(Users::read).transpose()?;
        if let Some(u) = &users {
            for (names, what) in [(&db.options.admins, "administrator"), (&db.options.readers, "read-only user")] {
                if let Some(n) = names.iter().find(|n| !u.has(n)) {
                    fail!("F0000", "{what} \"{n}\" has no line in the password file");
                }
            }
        }
        let config = self.tls.as_ref().map(|(cert, key)| tls::load(cert, key)).transpose()?;
        *lock(&db.users) = users.map(Arc::new);
        *lock(&db.tls) = config.map(Arc::new);
        Ok(())
    }
}

/// Signals of the system, as flags.
#[derive(Clone)]
pub(crate) struct Signals {
    stop: Arc<AtomicBool>,
    again: Arc<AtomicBool>,
}

impl Signals {
    pub fn watch() -> io::Result<Signals> {
        let s = Signals { stop: Arc::default(), again: Arc::default() };
        signal_hook::flag::register(SIGTERM, Arc::clone(&s.stop))?;
        signal_hook::flag::register(SIGINT, Arc::clone(&s.stop))?;
        signal_hook::flag::register(SIGHUP, Arc::clone(&s.again))?;
        Ok(s)
    }
}

/// Memory of this process in bytes.
pub fn memory() -> u64 {
    let text = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let line = text.lines().find_map(|l| l.strip_prefix("VmRSS:"));
    let kb = line.and_then(|l| l.trim_ascii().trim_end_matches(" kB").parse::<u64>().ok());
    kb.unwrap_or(0) * 1024
}

/// Watch over signals, time limits and memory until the server is to end.
fn monitor(db: &Database, signals: &Signals, files: &Files) {
    let (mut short, mut round) = (false, 0u32);
    while !db.is_stopping() {
        std::thread::sleep(ROUND);
        if signals.stop.load(Acquire) {
            log_line("shutdown requested by a signal");
            db.stopping.store(true, Release);
            return;
        }
        if signals.again.swap(false, AcqRel) || db.reload.swap(false, AcqRel) {
            match files.load(db) {
                Ok(()) => log_line("password file and certificate read again"),
                Err(e) => log_line(&format!("nothing read again, the old values stay: {}", e.message)),
            }
        }
        round = round.wrapping_add(1);
        crate::monitor::tune_wall();
        // Without a statement there is nothing to end.
        if let Some(most) = db.options.memory_limit
            && round.is_multiple_of(4)
            && (short || db.sessions.running() > 0)
        {
            let over = memory() > most;
            if over && !short {
                log_line("memory limit reached: statements that run longer than 0.25 s are ended");
            }
            short = over;
        }
        db.sessions.watch(short);
    }
}

/// Keep the WAL short and make backups.
fn housekeeping(db: &Database) {
    let (mut next, mut next_backup) = (Instant::now(), Instant::now());
    let (mut halted, mut round) = (false, 0u32);
    while !db.is_stopping() {
        std::thread::sleep(Duration::from_millis(100));
        round = round.wrapping_add(1);
        if !db.wal.feeds.is_empty() {
            // Commits that do not wait for the disk go to other servers soon as well.
            if round.is_multiple_of(2) && db.wal.written() < db.wal.position() && !db.tm.is_stalled() {
                let _ = db.wal.flush();
            }
            if round.is_multiple_of(10) {
                db.wal.feeds.wake();
            }
        }
        if round.is_multiple_of(50) && db.wal_piles_up() {
            db.wal.feeds.give_up(db.wal.old_end());
        }
        if !halted && db.tm.is_halted() {
            halted = true;
            log_line("the WAL cannot be written: no change is accepted until the server is restarted");
        }
        if db.tm.is_stalled() {
            // Nothing that needs room has a chance now.
            continue;
        }
        if db.options.backup_every.is_some() && Instant::now() >= next_backup {
            let done = backup::automatic(db);
            next_backup = Instant::now() + Duration::from_secs(if done { 60 } else { 600 });
        }
        if Instant::now() >= next
            && db.checkpoint_due()
            && let Err(e) = db.checkpoint()
        {
            log_line(&format!("automatic checkpoint failed; the WAL is kept, next attempt in 30 s: {}", e.message));
            next = Instant::now() + Duration::from_secs(30);
        }
    }
}

pub fn spawn(name: &str, stack: usize, f: impl FnOnce() + Send + 'static) -> io::Result<JoinHandle<()>> {
    std::thread::Builder::new().name(name.to_owned()).stack_size(stack).spawn(f)
}

/// Serve clients until a signal or the statement SHUTDOWN ends that.
pub(crate) fn run(
    db: &Arc<Database>,
    addr: SocketAddr,
    files: Files,
    signals: Signals,
    follower: Option<(Target, Found)>,
) -> Res<()> {
    let cannot = |e: io::Error| pg_err("58030", format!("cannot listen on {addr}: {e}"));
    let listener = Listener::tcp(addr).map_err(cannot)?;
    let door = listener.door().map_err(cannot)?;
    let Door::Tcp(local) = &door else { fail!("XX000", "this is not an address") };
    let port = local.port();
    let socket = match &db.options.socket_dir {
        Some(dir) => {
            // Without passwords, only the user that the server runs as gets in.
            let l = Listener::unix(dir, port, files.passwords.is_some());
            Some(l.map_err(|e| pg_err("58030", format!("cannot listen in {}: {e}", dir.display())))?)
        }
        None => None,
    };
    let encrypted = match (&files.tls, db.options.only_tls) {
        (None, _) => "",
        (Some(_), false) => ", TLS",
        (Some(_), true) => ", only with TLS",
    };
    let more = match &socket {
        Some(Listener::Unix(_, path)) => format!(" and {}", path.display()),
        _ => String::new(),
    };
    log_line(&format!(
        "{} listening on {}{more} (PostgreSQL 17.2 wire v3, sync={}, up to {} connections{encrypted})",
        crate::VERSION,
        SocketAddr::new(addr.ip(), port),
        db.sync,
        db.options.max_connections
    ));
    db.wal.be_patient(true);
    let mut helpers = Vec::new();
    let mut doors: Vec<Door> =
        [Some(door.clone()), socket.as_ref().and_then(|s| s.door().ok())].into_iter().flatten().collect();
    if let Some(at) = db.options.metrics {
        let cannot = |e: io::Error| pg_err("58030", format!("cannot listen on {at} for metrics: {e}"));
        let l = TcpListener::bind(at).map_err(cannot)?;
        let at = l.local_addr().map_err(cannot)?;
        log_line(&format!("metrics at http://{at}/metrics"));
        doors.push(Door::Tcp(at));
        let d = Arc::clone(db);
        helpers.push(spawn("metrics", 1 << 20, move || metrics::run(&d, &l))?);
    }
    {
        let d = Arc::clone(db);
        helpers.push(spawn("monitor", 1 << 20, move || {
            monitor(&d, &signals, &files);
            // The threads that accept connections wait for one: here it is.
            doors.iter().for_each(Door::knock);
        })?);
        let d = Arc::clone(db);
        helpers.push(spawn("housekeeping", 4 << 20, move || housekeeping(&d))?);
    }
    if let Some((target, found)) = follower {
        let d = Arc::clone(db);
        helpers.push(spawn("follow", 16 << 20, move || follow::run(&d, &target, found))?);
    }
    if db.options.archive {
        // Nothing is in the archive yet: keep all of the WAL until the archiver says otherwise. What comes from another
        // server is archived there.
        if !db.follow.is_active() {
            db.wal.set_archived(0);
        }
        let d = Arc::clone(db);
        helpers.push(spawn("archive", 4 << 20, move || crate::archive::run(&d))?);
    }
    let count = Arc::new(Count::default());
    if let Some(l) = socket {
        let (d, c) = (Arc::clone(db), Arc::clone(&count));
        helpers.push(spawn("accept", 1 << 20, move || accept(&d, &l, &c))?);
    }
    tell_systemd("READY=1");
    accept(db, &listener, &count);
    tell_systemd("STOPPING=1");
    drop(listener);
    // Let running statements finish, stop the others, and then end the connections that wait for their clients.
    let start = Instant::now();
    while db.sessions.running() > 0 && start.elapsed() < FINISH + STOP {
        if start.elapsed() > FINISH {
            db.sessions.stop_all();
            db.wal.be_patient(false);
        }
        std::thread::sleep(ROUND);
    }
    db.wal.be_patient(false);
    db.follow.hang_up();
    if !db.wal.feeds.is_empty() {
        // Other servers get the rest, so that one of them can go on right away.
        if let Err(e) = db.settle_counters() {
            log_line(&format!("cannot write down where the sequences stand: {}", e.message));
        }
        let _ = db.wal.flush();
        db.wal.feeds.end();
        let start = Instant::now();
        while !db.wal.feeds.is_empty() && start.elapsed() < Duration::from_secs(6) {
            db.wal.feeds.wake();
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    db.sessions.hang_up_all();
    let start = Instant::now();
    while db.sessions.count() > 0 && start.elapsed() < STOP {
        std::thread::sleep(Duration::from_millis(5));
    }
    for h in helpers {
        let _ = h.join();
    }
    log_line("shut down");
    Ok(())
}

/// Let systemd know how things stand, if the unit has `Type=notify`.
fn tell_systemd(state: &str) {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::net::{SocketAddr, UnixDatagram};
    let Some(to) = std::env::var_os("NOTIFY_SOCKET") else { return };
    let to = match to.as_bytes() {
        [b'@', name @ ..] => SocketAddr::from_abstract_name(name),
        _ => SocketAddr::from_pathname(&to),
    };
    let sent = to.and_then(|to| UnixDatagram::unbound()?.send_to_addr(state.as_bytes(), &to));
    if let Err(e) = sent {
        log_line(&format!("cannot tell systemd {state}: {e}"));
    }
}

/// Connections that are open, and the number that the last one got.
struct Count {
    open: AtomicUsize,
    pid: AtomicI32,
}

impl Default for Count {
    fn default() -> Count {
        Count { open: AtomicUsize::new(0), pid: AtomicI32::new(1000) }
    }
}

impl Count {
    fn next_pid(&self) -> i32 {
        let step = |p: i32| Some(if p == i32::MAX { 1000 } else { p + 1 });
        self.pid.try_update(AcqRel, Acquire, step).unwrap_or(1000)
    }
}

fn accept(db: &Arc<Database>, listener: &Listener, count: &Arc<Count>) {
    loop {
        let next = listener.accept();
        if db.is_stopping() {
            return;
        }
        let failed = |e: io::Error| {
            // The client gave up, or this process is out of files or memory: that passes.
            log_line(&format!("cannot accept a connection: {e}"));
            std::thread::sleep(Duration::from_millis(250));
        };
        let link = match next {
            Ok(l) => l,
            Err(e) => {
                failed(e);
                continue;
            }
        };
        if count.open.load(Acquire) >= db.options.max_connections + SPARE {
            let mut out = Vec::new();
            encode::fatal(&mut out, &pg_err("53300", "sorry, too many clients already"));
            let _ = io::Write::write_all(&mut Socket::new(Arc::new(link)), &out);
            continue;
        }
        count.open.fetch_add(1, AcqRel);
        let pid = count.next_pid();
        let (d, c) = (Arc::clone(db), Arc::clone(count));
        let done = spawn("session", stack::SIZE, move || {
            stack::begin();
            // An internal error outside of a statement ends this connection only.
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| wire::serve(&d, link, pid)));
            if r.is_err() {
                d.sessions.close(pid);
                log_line(&format!("internal error in session {pid}: its connection was closed"));
            }
            c.open.fetch_sub(1, AcqRel);
        });
        if let Err(e) = done {
            count.open.fetch_sub(1, AcqRel);
            failed(e);
        }
    }
}
