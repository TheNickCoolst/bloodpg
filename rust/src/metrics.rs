//! A small HTTP server for monitoring: `/metrics` has numbers for Prometheus, and `/healthz`, `/ready`, `/primary` and
//! `/standby` tell load balancers and the like by their status how the server is.

use std::fmt::Write as _;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::*};
use std::time::{Duration, Instant};

use crate::backup;
use crate::database::Database;
use crate::server::{log_line, memory, spawn};
use crate::session::now_us;
use crate::sync::lock;

/// Requests that are answered at the same time. Others are turned away.
const MOST: usize = 16;
/// So long a client may take to send its request and to take the answer.
const PATIENCE: Duration = Duration::from_secs(3);
/// Tables with numbers of their own: the largest ones.
const TABLES: usize = 200;

/// Collects numbers in the text format of Prometheus.
#[derive(Default)]
struct Page {
    out: String,
}

impl Page {
    fn head(&mut self, name: &str, kind: &str, help: &str) {
        let _ = writeln!(self.out, "# HELP bloodpg_{name} {help}\n# TYPE bloodpg_{name} {kind}");
    }

    fn line(&mut self, name: &str, labels: &[(&str, &str)], v: f64) {
        let _ = write!(self.out, "bloodpg_{name}");
        for (i, (k, v)) in labels.iter().enumerate() {
            let v = v.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n");
            let _ = write!(self.out, "{}{k}=\"{v}\"", if i == 0 { '{' } else { ',' });
        }
        let _ = writeln!(self.out, "{} {v}", if labels.is_empty() { "" } else { "}" });
    }

    /// Something that goes up and down.
    fn gauge(&mut self, name: &str, help: &str, v: f64) {
        self.head(name, "gauge", help);
        self.line(name, &[], v);
    }

    /// Something that only grows.
    fn counter(&mut self, name: &str, help: &str, v: f64) {
        self.head(name, "counter", help);
        self.line(name, &[], v);
    }
}

const fn on(b: bool) -> f64 {
    if b { 1.0 } else { 0.0 }
}

/// All numbers.
fn numbers(db: &Database) -> String {
    let mut p = Page::default();
    let (now, seconds) = (now_us(), |us: i64| us as f64 / 1e6);
    p.head("info", "gauge", "The version of the server.");
    p.line("info", &[("version", crate::VERSION.trim_start_matches("bloodpg ")), ("postgres", "17.2")], 1.0);
    p.gauge("start_time_seconds", "When the server began, in seconds since 1970.", seconds(db.started));
    p.gauge("resident_memory_bytes", "Memory of the process.", memory() as f64);
    if let Some(most) = db.options.memory_limit {
        p.gauge("memory_limit_bytes", "From here on long statements are ended.", most as f64);
    }

    let all = db.sessions.activity();
    p.head("connections", "gauge", "Open connections by what they do.");
    for state in ["active", "idle", "idle in transaction"] {
        p.line("connections", &[("state", state)], all.iter().filter(|a| a.state == state).count() as f64);
    }
    p.gauge("connections_limit", "Most connections at a time.", db.options.max_connections as f64);
    let oldest = |since: &dyn Fn(&crate::monitor::Activity) -> i64| {
        all.iter().map(since).filter(|t| *t > 0).min().map_or(0.0, |t| seconds((now - t).max(0)))
    };
    let running = oldest(&|a| if a.state == "active" { a.query_start } else { 0 });
    p.gauge("oldest_statement_seconds", "How long the oldest running statement has been running.", running);
    p.gauge("oldest_transaction_seconds", "Age of the oldest open transaction.", oldest(&|a| a.transaction));
    p.gauge(
        "waiting_transactions",
        "Transactions that wait for a lock of another one.",
        db.locks.waiting().len() as f64,
    );

    let [statements, errors, commits, rollbacks] = db.sessions.counts().map(|n| n as f64);
    p.counter("statements_total", "Statements of clients.", statements);
    p.counter("errors_total", "Statements that failed.", errors);
    p.head("transactions_total", "counter", "Finished transactions. Every statement outside of one is its own.");
    p.line("transactions_total", &[("end", "commit")], commits);
    p.line("transactions_total", &[("end", "rollback")], rollbacks);
    let behind = db.tm.latest().saturating_sub(db.tm.safe());
    let help = "Commits since the oldest snapshot in use: old versions of rows are kept for so long.";
    p.gauge("oldest_snapshot_commits", help, behind as f64);

    storage(db, &mut p, now);
    let mut tables: Vec<_> = db.tables().into_iter().filter(|t| !t.is_temp).collect();
    p.gauge("tables", "Tables, without temporary ones.", tables.len() as f64);
    p.gauge("rows", "Rows in all of them.", tables.iter().map(|t| t.estimate() as f64).sum());
    tables.sort_by_key(|t| std::cmp::Reverse(t.estimate()));
    if !tables.is_empty() {
        p.head("table_rows", "gauge", "Rows of the largest tables.");
    }
    for t in tables.iter().take(TABLES) {
        let d = t.schema();
        let (schema, name) = d.split();
        p.line("table_rows", &[("schema", schema), ("table", name)], t.estimate() as f64);
    }
    p.out
}

/// The WAL, checkpoints, backups and the archive.
fn storage(db: &Database, p: &mut Page, now: i64) {
    let seconds = |us: i64| us as f64 / 1e6;
    let help = "1 if no change is accepted until the server is restarted, because the WAL could not be written.";
    p.gauge("halted", help, on(db.tm.is_halted()));
    p.gauge("disk_full", "1 if changes wait for room on the disk.", on(db.tm.is_stalled()));
    let Some(dir) = &db.dir else { return };
    p.counter("wal_bytes_total", "Position in the WAL.", db.wal.position() as f64);
    let (syncs, ns) = db.wal.syncs();
    p.counter("wal_syncs_total", "How often the WAL was written to the disk.", syncs as f64);
    p.counter("wal_sync_seconds_total", "How long that took.", ns as f64 / 1e9);
    p.gauge("wal_since_checkpoint_bytes", "WAL that the next start has to repeat.", db.wal.since_checkpoint() as f64);
    if let Ok(fs) = rustix::fs::statvfs(dir) {
        let size = |blocks: u64| blocks as f64 * fs.f_frsize as f64;
        p.gauge("disk_free_bytes", "Room that is left where the data directory is.", size(fs.f_bavail));
        p.gauge("disk_size_bytes", "Size of that file system.", size(fs.f_blocks));
    }
    let c = lock(&db.checkpoints).clone();
    p.counter("checkpoints_total", "Finished checkpoints.", c.done as f64);
    p.counter("checkpoint_failures_total", "Checkpoints that failed.", c.failures as f64);
    p.gauge("checkpoint_bytes", "Size of the last checkpoint.", db.checkpoint_size.load(Relaxed) as f64);
    if c.done > 0 {
        p.gauge("checkpoint_seconds", "How long the last checkpoint took.", seconds(c.took_us));
        p.gauge("checkpoint_time_seconds", "When it ended, in seconds since 1970.", seconds(c.last_us));
    }
    if let Some(root) = &db.options.backup_dir
        && let Some(last) = backup::newest(root)
    {
        p.gauge("backup_time_seconds", "When the newest backup was made, in seconds since 1970.", seconds(last));
    }
    replication(db, p);
    if db.options.archive {
        let a = lock(&db.archive).clone();
        p.counter("archive_copies_total", "How often the WAL was copied to the archive.", a.copies as f64);
        p.counter("archive_failures_total", "How often that failed.", a.failures as f64);
        let age = if a.last_us == 0 { now - db.started } else { now - a.last_us };
        p.gauge("archive_age_seconds", "So much would be lost together with the data directory.", seconds(age.max(0)));
    }
}

/// Servers that follow this one, or the one that it follows.
fn replication(db: &Database, p: &mut Page) {
    let following = db.follow.is_active();
    p.gauge("standby", "1 if this server follows another one.", on(following));
    if following {
        let f = db.follow.state();
        p.gauge("connected", "1 if this standby is connected to the server that it follows.", on(f.connected));
        p.gauge(
            "behind_bytes",
            "WAL of the other server that is not visible here yet, as far as it is known.",
            f.their_end.saturating_sub(f.applied) as f64,
        );
        p.gauge("behind_seconds", "How old the state is that queries see here.", f.behind() as f64 / 1e6);
        return;
    }
    let (all, end) = (db.wal.feeds.all(), db.wal.written());
    p.gauge("standbys", "Servers that follow this one.", all.len() as f64);
    let (waits, answers) = db.wal.feeds.waits();
    if waits {
        let help = "1 if commits should wait for a standby, but none has answered in time.";
        p.gauge("standby_missing", help, on(!answers));
    }
    if all.is_empty() {
        return;
    }
    p.head("standby_behind_bytes", "gauge", "WAL that is not visible on a standby yet.");
    for f in &all {
        let n = end.saturating_sub(f.applied.load(Relaxed));
        p.line("standby_behind_bytes", &[("name", &f.name)], n as f64);
    }
    p.head("standby_behind_seconds", "gauge", "Age of the oldest change that is not visible there.");
    for f in &all {
        p.line("standby_behind_seconds", &[("name", &f.name)], f.behind.load(Relaxed) as f64 / 1e6);
    }
}

/// The answer to a request: its status, the type of the content, and the content.
fn answer(db: &Database, path: &str) -> (&'static str, &'static str, String) {
    const PLAIN: &str = "text/plain; charset=utf-8";
    let state = |bad: Option<&str>| match bad {
        None => ("200 OK", PLAIN, "ok\n".to_owned()),
        Some(why) => ("503 Service Unavailable", PLAIN, format!("{why}\n")),
    };
    let halted = db.tm.is_halted().then_some("the WAL could not be written; the server has to be restarted");
    let stopping = db.is_stopping().then_some("the server is shutting down");
    let full = db.tm.is_stalled().then_some("the disk is full");
    let follows = db.follow.is_active();
    match path {
        "/metrics" => ("200 OK", "text/plain; version=0.0.4; charset=utf-8", numbers(db)),
        "/healthz" | "/health" => state(halted),
        "/ready" => state(stopping.or(halted)),
        // May it be written to?
        "/primary" => state(stopping.or(halted).or(full).or(follows.then_some("this is a standby"))),
        // Does it follow another server, and is that there?
        "/standby" if !follows => state(Some("this is not a standby")),
        "/standby" => state(stopping.or((!db.follow.state().connected).then_some("not connected to the other server"))),
        "/" => ("200 OK", PLAIN, "/metrics /healthz /ready /primary /standby\n".to_owned()),
        _ => ("404 Not Found", PLAIN, "not found\n".to_owned()),
    }
}

fn handle(db: &Database, mut s: TcpStream) -> io::Result<()> {
    s.set_write_timeout(Some(PATIENCE))?;
    let end = Instant::now() + PATIENCE;
    let (mut buf, mut n) = ([0; 4096], 0);
    while !buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() || n == buf.len() {
            return Ok(());
        }
        s.set_read_timeout(Some(left))?;
        match s.read(&mut buf[n..])? {
            0 => return Ok(()),
            more => n += more,
        }
    }
    let head = String::from_utf8_lossy(&buf[..n]);
    let mut words = head.split(' ');
    let (method, target) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
    let (status, kind, body) = match method {
        "GET" | "HEAD" => answer(db, target.split('?').next().unwrap_or("")),
        _ => ("405 Method Not Allowed", "text/plain", "only GET\n".to_owned()),
    };
    let mut out = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    if method != "HEAD" {
        out += &body;
    }
    s.write_all(out.as_bytes())?;
    s.flush()
}

/// Answer requests until the server ends.
pub fn run(db: &Arc<Database>, listener: &TcpListener) {
    let busy = Arc::new(AtomicUsize::new(0));
    loop {
        let next = listener.accept();
        if db.is_stopping() {
            return;
        }
        let Ok((stream, _)) = next else {
            std::thread::sleep(Duration::from_millis(250));
            continue;
        };
        if busy.load(Acquire) >= MOST {
            continue;
        }
        busy.fetch_add(1, AcqRel);
        let (d, b) = (Arc::clone(db), Arc::clone(&busy));
        let done = spawn("monitoring", 1 << 20, move || {
            // A client that does not know what it wants is not worth a message.
            let _ = handle(&d, stream);
            b.fetch_sub(1, AcqRel);
        });
        if let Err(e) = done {
            busy.fetch_sub(1, AcqRel);
            log_line(&format!("cannot answer a request for metrics: {e}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::Options;

    fn get(addr: std::net::SocketAddr, request: &str) -> String {
        let mut s = TcpStream::connect(addr).unwrap();
        s.write_all(request.as_bytes()).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        out
    }

    #[test]
    fn answers() {
        let db = Arc::new(Database::memory("x", Options::default()));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let d = Arc::clone(&db);
        let t = std::thread::spawn(move || run(&d, &listener));
        let r = get(addr, "GET /metrics?x HTTP/1.1\r\nHost: x\r\n\r\n");
        assert!(
            r.starts_with("HTTP/1.1 200 OK\r\n") && r.contains("\nbloodpg_connections{state=\"active\"} 0\n"),
            "{r}"
        );
        // Every line is a comment or a name with a number.
        for l in r.split("\r\n\r\n").nth(1).unwrap().lines().filter(|l| !l.starts_with('#')) {
            let (name, v) = l.rsplit_once(' ').unwrap();
            assert!(name.starts_with("bloodpg_") && v.parse::<f64>().is_ok(), "{l}");
        }
        assert!(get(addr, "HEAD /ready HTTP/1.0\r\n\r\n").ends_with("\r\n\r\n"));
        assert!(get(addr, "GET /standby HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 503"));
        assert!(get(addr, "GET /x HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 404"));
        assert!(get(addr, "POST /metrics HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 405"));
        db.tm.stall(true);
        assert!(get(addr, "GET /primary HTTP/1.1\r\n\r\n").ends_with("the disk is full\n"));
        assert!(get(addr, "GET /healthz HTTP/1.1\r\n\r\n").ends_with("ok\n"));
        db.stopping.store(true, SeqCst);
        drop(TcpStream::connect(addr));
        t.join().unwrap();
    }

    #[test]
    fn labels() {
        let mut p = Page::default();
        p.line("x", &[("a", "b\"c\\d\ne"), ("f", "")], 1.5);
        assert_eq!(p.out, "bloodpg_x{a=\"b\\\"c\\\\d\\ne\",f=\"\"} 1.5\n");
    }
}
