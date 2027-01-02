//! The command line.

use std::ffi::OsStr;
use std::fmt::Display;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::Ordering::*;
use std::time::{Duration, Instant};

use crate::auth::Verifier;
use crate::database::{Database, Options};
use crate::datetime::parse_timestamp;
use crate::error::{PgError, Res, pg_err};
use crate::exec::{Notice, QueryResult, Stream};
use crate::fail;
use crate::follow::{self, Target};
use crate::live::random_bytes;
use crate::monitor;
use crate::server::{self, Files, SPARE, Signals, log_line};
use crate::session::{Session, Settings};
use crate::sync::lock;
use crate::{archive, copy, dump, stack, tls};

const USAGE: &str = "\
Usage: bloodpg [OPTIONS]

Server:
  --data DIR             Data directory for WAL and checkpoints (default: keep everything in memory)
  --host IP              Address to listen on (default: 127.0.0.1)
  --port PORT, -p PORT   TCP port (default: 5433)
  --socket-dir DIR       Listen on the Unix socket DIR/.s.PGSQL.PORT as well: faster for clients on this machine
  --password-file FILE   Users and passwords, `name:password` or `name:SCRAM-SHA-256$...` per line (mode 600)
  --trust                Let everybody in who can reach a --host other than 127.x.x.x
  --tls-cert FILE        Certificate with its chain (PEM), for encrypted connections
  --tls-key FILE         Its key (PEM, mode 600)
  --require-tls          Refuse connections that are not encrypted
  --max-connections N    (default: 200)
  --sync on|off          Default of synchronous_commit (default: on)
  --memory-limit SIZE    Resident memory from which on long statements are ended, such as 12G, or off
                         (default: 80% of the memory of this machine or container)
  --admin NAME           Only this user may SHUTDOWN, BACKUP, CHECKPOINT and cancel others; can be repeated
                         (default: everybody)
  --read-only NAME       This user may not change anything; can be repeated
  --backup-dir DIR       Allow the statement BACKUP, which writes a copy of the database below DIR
  --backup-every HOURS   Do that automatically
  --backup-keep N        Automatic backups remove all but the newest N (default: 7)
  --archive              Also copy the WAL to DIR/wal every second, so that --restore can go to any point in time
  --allow-server-files   Allow COPY with files of the server
  --follow [USER@]HOST[:PORT]
                         Be a standby: take over everything from that server and keep following it. Queries can read
                         meanwhile, and SELECT pg_promote() makes it a server of its own. USER has to be one of its
                         administrators (default: postgres). Needs --data with an empty directory at first
  --follow-password-file FILE
                         The password of USER there (mode 600)
  --follow-ca FILE       Encrypt the connection, and accept the certificates in FILE (PEM) and those that they issued
  --standby-name NAME    How this server calls itself there (default: the name of this machine)
  --wait-for-standby SECONDS
                         Confirm a commit when a standby has it on its disk as well. If none answers for SECONDS, go
                         on without one until it has caught up (0: never)
  --log-slow MS          Log statements that take at least this long
  --metrics [IP:]PORT    Serve /metrics for Prometheus, and /healthz, /ready, /primary, /standby over HTTP there
                         (default IP: 127.0.0.1)

Commands, for which no server may use the data directory:
  --restore DIR          Build the new directory given by --data from the backups and the archive in DIR
  --until TIME           ... as of this time in UTC, such as '2026-12-31 23:59:00' (default: the end)
  --exec SQL, -c SQL     Run SQL and exit
  --dump FILE|-          Write a PostgreSQL dump to FILE or stdout
  --load FILE            Load a PostgreSQL dump into the data directory
  --export DIR           Write schema.json and one COPY file per table to DIR
  --check                Read everything and list values that occur more than once in a unique index

Other:
  --hash-password NAME   Read a password from stdin and print the line for the password file
  --version, -V   --help, -h

On SIGHUP the server reads the password file, the certificate and its key again.
";

/// What to do.
enum Task {
    Serve,
    Exec(String),
    Dump(String),
    Load(PathBuf),
    Export(PathBuf),
    Check,
    Restore(PathBuf),
    HashPassword(String),
    Help,
    Version,
}

struct Args {
    task: Task,
    data: Option<PathBuf>,
    host: IpAddr,
    port: u16,
    sync: bool,
    trust: bool,
    until: Option<i64>,
    files: Files,
    memory_given: bool,
    options: Options,
    follow: Option<Target>,
    /// So long a commit waits for a standby.
    wait_standby: Option<Duration>,
}

fn say(text: &str) {
    eprintln!("bloodpg: {text}");
}

fn usage(text: impl Into<String>) -> PgError {
    pg_err("22023", text.into())
}

/// Bytes from `512M`, `12G`; `None` for `off`.
fn size(s: &str) -> Option<Option<u64>> {
    if s == "off" {
        return Some(None);
    }
    let unit = match s.bytes().last()? {
        b'K' | b'k' => 10,
        b'M' | b'm' => 20,
        b'G' | b'g' => 30,
        b'T' | b't' => 40,
        _ => return None,
    };
    let n: u64 = s[..s.len() - 1].parse().ok().filter(|n| (1..=1 << 20).contains(n))?;
    Some(Some(n << unit))
}

fn parse(args: impl Iterator<Item = String>) -> Res<Args> {
    let mut o = Args {
        task: Task::Serve,
        data: None,
        host: IpAddr::V4(Ipv4Addr::LOCALHOST),
        port: 5433,
        sync: true,
        trust: false,
        until: None,
        files: Files::default(),
        memory_given: false,
        options: Options::default(),
        follow: None,
        wait_standby: None,
    };
    let (mut cert, mut key) = (None, None);
    let mut args = args.peekable();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--help" | "-h" => {
                o.task = Task::Help;
                return Ok(o);
            }
            "--version" | "-V" => {
                o.task = Task::Version;
                return Ok(o);
            }
            "--check" => o.task = Task::Check,
            "--trust" => o.trust = true,
            "--archive" => o.options.archive = true,
            "--allow-server-files" => o.options.server_files = true,
            "--require-tls" => o.options.only_tls = true,
            "--dump" if args.peek().is_none_or(|n| n.starts_with("--")) => o.task = Task::Dump("-".into()),
            _ => {
                let mut value = || args.next().ok_or_else(|| usage(format!("{a} needs a value")));
                one(&mut o, &a, &mut value, &mut cert, &mut key)?;
            }
        }
    }
    o.files.tls = match (cert, key) {
        (Some(c), Some(k)) => Some((c, k)),
        (None, None) => None,
        _ => return Err(usage("--tls-cert and --tls-key belong together")),
    };
    check(&mut o)?;
    Ok(o)
}

/// An option with a value.
fn one(
    o: &mut Args,
    name: &str,
    value: &mut dyn FnMut() -> Res<String>,
    cert: &mut Option<PathBuf>,
    key: &mut Option<PathBuf>,
) -> Res<()> {
    fn number<T: FromStr + PartialOrd + Display>(name: &str, v: &str, least: T, most: T) -> Res<T> {
        let n = v.parse().ok().filter(|n| *n >= least && *n <= most);
        n.ok_or_else(|| usage(format!("{name} is a number from {least} to {most}, not \"{v}\"")))
    }
    match name {
        "--data" => o.data = Some(value()?.into()),
        "--host" => {
            let v = value()?;
            let ip = if v == "localhost" { Some(IpAddr::V4(Ipv4Addr::LOCALHOST)) } else { v.parse().ok() };
            o.host = ip.ok_or_else(|| usage(format!("--host needs an IPv4 or IPv6 address, not \"{v}\"")))?;
        }
        "--port" | "-p" => {
            let v = value()?;
            o.port = v.parse().map_err(|_| usage(format!("\"{v}\" is not a port")))?;
        }
        "--socket-dir" => o.options.socket_dir = Some(value()?.into()),
        "--metrics" => {
            let v = value()?;
            let at = v.parse().ok().or_else(|| Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), v.parse().ok()?)));
            o.options.metrics =
                Some(at.ok_or_else(|| {
                    usage(format!("--metrics needs a port such as 9187 or 0.0.0.0:9187, not \"{v}\""))
                })?);
        }
        "--sync" => {
            o.sync = match value()?.to_ascii_lowercase().as_str() {
                "on" | "true" | "1" | "yes" => true,
                "off" | "false" | "0" | "no" => false,
                v => fail!("22023", "--sync is on or off, not \"{v}\""),
            };
        }
        "--exec" | "-c" => o.task = Task::Exec(value()?),
        "--dump" => o.task = Task::Dump(value()?),
        "--load" => o.task = Task::Load(value()?.into()),
        "--export" => o.task = Task::Export(value()?.into()),
        "--restore" => o.task = Task::Restore(value()?.into()),
        "--hash-password" => o.task = Task::HashPassword(value()?),
        "--password-file" => o.files.passwords = Some(value()?.into()),
        "--tls-cert" => *cert = Some(value()?.into()),
        "--tls-key" => *key = Some(value()?.into()),
        "--backup-dir" => o.options.backup_dir = Some(value()?.into()),
        "--until" => {
            let v = value()?;
            let t = parse_timestamp(v.as_bytes(), true);
            o.until =
                Some(t.ok_or_else(|| usage(format!("--until is a time such as '2026-12-31 23:59:00', not \"{v}\"")))?);
        }
        "--admin" => o.options.admins.push(value()?),
        "--read-only" => o.options.readers.push(value()?),
        "--backup-every" => {
            o.options.backup_every = Some(Duration::from_secs(3600 * number(name, &value()?, 1, 10_000u64)?));
        }
        "--backup-keep" => o.options.backup_keep = number(name, &value()?, 1, 10_000)?,
        "--max-connections" => {
            let n: usize = number(name, &value()?, 1, monitor::MOST)?;
            o.options.max_connections = n.min(monitor::MOST - SPARE);
        }
        "--follow" => {
            let v = value()?;
            let t = Target::parse(&v);
            o.follow = Some(t.ok_or_else(|| usage(format!("--follow needs [USER@]HOST[:PORT], not \"{v}\"")))?);
        }
        "--follow-password-file" | "--follow-ca" | "--standby-name" => {
            let v = value()?;
            let Some(t) = &mut o.follow else { return Err(usage(format!("{name} comes after --follow"))) };
            match name {
                "--follow-ca" => t.tls = Some(tls::trust(Path::new(&v))?),
                "--standby-name" if !v.is_empty() && v.chars().all(follow::plain) => t.name = v,
                "--standby-name" => return Err(usage("a name has letters, digits and .-_ only")),
                _ => {
                    crate::disk::check_private(Path::new(&v))?;
                    let text = fs::read_to_string(&v).map_err(|e| usage(format!("cannot read \"{v}\": {e}")))?;
                    t.password = Some(text.trim_end_matches(['\n', '\r']).to_owned());
                }
            }
        }
        "--wait-for-standby" => {
            let n: u64 = number(name, &value()?, 0, 1_000_000)?;
            o.wait_standby = Some(if n == 0 { Duration::MAX } else { Duration::from_secs(n) });
        }
        "--log-slow" => {
            let v = value()?;
            let ms = v.parse().map_err(|_| usage(format!("--log-slow needs milliseconds, not \"{v}\"")))?;
            o.options.log_slow = Some(Duration::from_millis(ms));
        }
        "--memory-limit" => {
            let v = value()?;
            let bad = || usage(format!("--memory-limit is a size such as 512M or 12G, or off, not \"{v}\""));
            o.options.memory_limit = size(&v).ok_or_else(bad)?;
            o.memory_given = true;
        }
        _ => return Err(usage(format!("unknown option {name}"))),
    }
    Ok(())
}

/// Do the options go together?
fn check(o: &mut Args) -> Res<()> {
    let p = &mut o.options;
    if p.archive {
        if p.backup_dir.is_none() || o.data.is_none() {
            fail!("22023", "--archive needs --backup-dir and --data");
        }
        p.backup_every.get_or_insert(Duration::from_secs(24 * 3600));
    }
    if (o.follow.is_some() || o.wait_standby.is_some()) && o.data.is_none() {
        fail!("22023", "--follow and --wait-for-standby need --data");
    }
    let restores = matches!(o.task, Task::Restore(_));
    if o.until.is_some() && !restores {
        fail!("22023", "--until belongs to --restore");
    }
    if restores && o.data.is_none() {
        fail!("22023", "--restore needs --data with the directory to create");
    }
    if p.backup_every.is_some() && p.backup_dir.is_none() {
        fail!("22023", "--backup-every needs --backup-dir");
    }
    if !(p.admins.is_empty() && p.readers.is_empty()) && o.files.passwords.is_none() {
        fail!("22023", "--admin and --read-only need --password-file");
    }
    if let Some(n) = p.readers.iter().find(|n| p.admins.contains(n)) {
        fail!("22023", "\"{n}\" cannot be both --admin and --read-only");
    }
    if p.only_tls && o.files.tls.is_none() {
        fail!("22023", "--require-tls needs --tls-cert and --tls-key");
    }
    Ok(())
}

/// 80% of what this machine or container has.
fn default_memory_limit() -> Option<u64> {
    let info = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let total = info.lines().find_map(|l| l.strip_prefix("MemTotal:"));
    let total = total.and_then(|l| l.trim_ascii().trim_end_matches(" kB").parse::<u64>().ok()).map(|kb| kb * 1024);
    let own = fs::read_to_string("/sys/fs/cgroup/memory.max").ok().and_then(|s| s.trim_ascii().parse().ok());
    [total, own].into_iter().flatten().min().map(|n| n / 10 * 8)
}

fn say_notice(n: &Notice) {
    say(&format!("{}: {}", if n.is_warning() { "warning" } else { "notice" }, n.text));
}

/// The text of some results, as `--exec` prints it: columns with tabs between them.
fn write_results(s: &mut Session, results: Vec<QueryResult>, out: &mut dyn Write) -> Res<()> {
    for mut r in results {
        r.show_names(s, &[]);
        r.notices.iter().for_each(say_notice);
        match &r.stream {
            Some(Stream::Out(c)) => {
                copy::send(s, c, &mut |part| Ok(out.write_all(part)?))?;
                continue;
            }
            Some(Stream::In(_)) => fail!("0A000", "COPY FROM STDIN needs a connection"),
            None => {}
        }
        let mut text = Vec::new();
        if r.cols.is_empty() {
            text.extend_from_slice(r.tag.as_bytes());
            if !r.tag.is_empty() {
                text.push(b'\n');
            }
        } else {
            let names: Vec<&str> = r.cols.iter().map(|c| c.name.as_str()).collect();
            text.extend_from_slice(names.join("\t").as_bytes());
            text.push(b'\n');
            for row in &r.rows {
                for (i, v) in row.iter().enumerate() {
                    if i > 0 {
                        text.push(b'\t');
                    }
                    if v.is_null() { text.extend_from_slice(b"\\N") } else { v.push_text(&mut text) }
                }
                text.push(b'\n');
            }
        }
        out.write_all(&text)?;
    }
    Ok(())
}

fn hash_password(name: &str) -> Res<()> {
    let mut text = String::new();
    if io::stdin().take(4096).read_to_string(&mut text).is_err() {
        fail!("58030", "cannot read the password from stdin");
    }
    let password = text.trim_end_matches(['\n', '\r']);
    if password.is_empty() || password.contains('\n') || name.contains(':') || name.is_empty() {
        fail!("22023", "--hash-password needs a name without colon, and one line with a password on stdin");
    }
    println!("{name}:{}", Verifier::of_password(password, &random_bytes::<16>()?).to_text());
    Ok(())
}

/// Keep others out of a data directory while this process uses it.
fn lock_directory(dir: &Path, create: bool) -> Res<File> {
    let shown = dir.display();
    match fs::metadata(dir) {
        Ok(m) if m.is_dir() => {
            if m.permissions().mode() & 0o077 != 0 {
                say(&format!("warning: other users of this machine can enter '{shown}': chmod 700"));
            }
        }
        Ok(_) => fail!("58P01", "'{shown}' is not a directory"),
        Err(_) if !create => fail!("58P01", "data directory '{shown}' does not exist"),
        Err(_) => {
            let made = fs::DirBuilder::new().recursive(true).mode(0o700).create(dir);
            made.map_err(|e| pg_err("58030", format!("cannot create data directory '{shown}': {e}")))?;
        }
    }
    let cannot = |e: io::Error| pg_err("58030", format!("cannot lock data directory '{shown}': {e}"));
    let path = dir.join("bloodpg.lock");
    let f = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path).map_err(cannot)?;
    // Two processes on one data directory would overwrite each other's WAL.
    match f.try_lock() {
        Ok(()) => Ok(f),
        Err(fs::TryLockError::WouldBlock) => {
            fail!("55006", "data directory '{shown}' is in use by another bloodpg process")
        }
        Err(fs::TryLockError::Error(e)) => Err(cannot(e)),
    }
}

fn open(o: &Args) -> Res<Database> {
    match &o.data {
        Some(d) => Database::open(d, "postgres", o.sync, o.options.clone()),
        None => {
            let mut db = Database::memory("postgres", o.options.clone());
            db.prepare(|s| s.sync = o.sync);
            Ok(db)
        }
    }
}

fn serve(mut o: Args) -> Res<()> {
    if !o.memory_given {
        o.options.memory_limit = default_memory_limit();
    }
    if !o.host.is_loopback() && o.files.passwords.is_none() && !o.trust {
        fail!(
            "22023",
            "refusing to listen on {} without passwords: use --password-file, or --trust if only trusted clients can \
             reach it",
            o.host
        );
    }
    let mut signals = None;
    // A server that follows another one begins again whenever it has to go on with a new copy.
    let db = loop {
        let start = Instant::now();
        let mut follower = None;
        let db = match (&o.follow, &o.data) {
            (Some(target), Some(dir)) => match follow::prepare(target, dir, o.sync, o.options.clone())? {
                Some((db, found)) => {
                    follower = Some((target.clone(), found));
                    db
                }
                None => open(&o)?,
            },
            _ => open(&o)?,
        };
        let db = Arc::new(db);
        o.files.load(&db)?;
        if let Some(d) = &o.data {
            if follower.is_none() && lock(&db.history).as_ref().is_some_and(|h| h.standby) {
                fail!(
                    "55000",
                    "the data directory \"{}\" belongs to a standby: give the server to follow with --follow. SELECT \
                     pg_promote() then makes it a server of its own",
                    d.display()
                );
            }
            log_line(&format!("data directory {} ready after {} ms", d.display(), start.elapsed().as_millis()));
        }
        if let Some(most) = o.wait_standby {
            db.wal.feeds.wait_for_one(most);
        }
        let watch = match &signals {
            Some(s) => Signals::clone(s),
            None => signals.insert(Signals::watch()?).clone(),
        };
        server::run(&db, SocketAddr::new(o.host, o.port), o.files.clone(), watch, follower)?;
        if !db.follow.state().again {
            break db;
        }
        close(&db);
    };
    if db.options.archive {
        archive::rest(&db);
    }
    if let Err(e) = db.settle_counters() {
        say(&format!("cannot write down where the sequences stand: {}", e.message));
    }
    // The next start then has nothing to repeat.
    if db.wal.since_checkpoint() > 0
        && let Err(e) = db.checkpoint()
    {
        say(&format!("checkpoint at shutdown failed; the WAL is kept: {}", e.message));
    }
    close(&db);
    Ok(())
}

fn close(db: &Database) {
    if let Err(e) = db.close() {
        say(&format!("cannot finish the WAL: {}", e.message));
    }
}

/// Run a command that needs the database but no server. Returns the exit status.
fn command(o: &Args) -> Res<u8> {
    let db = Arc::new(open(o)?);
    if lock(&db.history).as_ref().is_some_and(|h| h.standby) {
        // Changes of its own would keep it from following the other server.
        db.follow.begin("");
    }
    let mut s = Session::new(Arc::clone(&db), Arc::default(), 1, Settings::new(o.sync));
    s.ear = Some(Box::new(say_notice));
    let mut out = io::stdout().lock();
    let code = match &o.task {
        Task::Exec(sql) => {
            let r = s.guarded(|s| s.exec_sql(sql.as_bytes()))?;
            write_results(&mut s, r, &mut out)?;
            0
        }
        Task::Dump(to) if to == "-" => {
            dump::write(&mut s, &mut |part| Ok(out.write_all(part)?))?;
            0
        }
        Task::Dump(to) => {
            let cannot = |e: io::Error| pg_err("58030", format!("could not write the dump to '{to}': {e}"));
            let mut f = crate::disk::AtomicFile::create(Path::new(to)).map_err(cannot)?;
            dump::write(&mut s, &mut |part| f.write(part).map_err(cannot))?;
            f.commit().map_err(cannot)?;
            0
        }
        Task::Export(dir) => {
            dump::export(&mut s, dir)?;
            0
        }
        Task::Load(path) => {
            let (rows, notes) = s.guarded(|s| dump::load(s, path))?;
            notes.iter().for_each(|n| say(&format!("note: not carried over: {n}")));
            say(&format!("loaded '{}' ({rows} rows)", path.display()));
            0
        }
        Task::Check => {
            let found = dump::check(&mut s)?;
            if found.is_empty() {
                out.write_all(b"no duplicates in unique indexes\n")?;
            }
            found.iter().try_for_each(|l| writeln!(out, "{l}"))?;
            if found.is_empty() { 0 } else { 3 }
        }
        _ => 0,
    };
    out.flush()?;
    drop(s);
    close(&db);
    Ok(code)
}

/// Build a data directory from an archive and open it once: that repeats the WAL and shows that it is whole.
fn restore(o: &Args, from: &Path) -> Res<()> {
    let Some(to) = &o.data else { fail!("22023", "--restore needs --data") };
    let _lock = {
        let said = archive::restore(from, to, o.until)?;
        say(&said);
        lock_directory(to, false)?
    };
    let db = match open(o) {
        Ok(db) => db,
        Err(e) => return Err(pg_err(e.code, format!("the restored database does not open: {}", e.message))),
    };
    db.checkpoint()?;
    close(&db);
    say(&format!("{} is ready", to.display()));
    Ok(())
}

fn run(o: Args) -> Res<u8> {
    match &o.task {
        Task::Help => print!("{USAGE}"),
        Task::Version => println!("{} (PostgreSQL 17.2 wire v3)", crate::VERSION),
        Task::HashPassword(name) => hash_password(name)?,
        Task::Restore(from) => restore(&o, from)?,
        task => {
            let creates = matches!(task, Task::Serve | Task::Exec(_) | Task::Load(_));
            let _lock = o.data.as_deref().map(|d| lock_directory(d, creates)).transpose()?;
            if !matches!(task, Task::Serve) {
                return command(&o);
            }
            serve(o)?;
        }
    }
    Ok(0)
}

/// Do what the command line says. Returns the exit status.
pub fn main(args: impl Iterator<Item = std::ffi::OsString>) -> u8 {
    let args: Result<Vec<String>, _> = args.map(|a| a.into_string()).collect();
    let o = match args.map_err(|a| usage(format!("{} is not valid UTF-8", AsRef::<OsStr>::as_ref(&a).display()))) {
        Ok(a) => parse(a.into_iter()),
        Err(e) => Err(e),
    };
    let o = match o {
        Ok(o) => o,
        Err(e) => {
            say(&e.message);
            eprintln!("Try bloodpg --help");
            return 2;
        }
    };
    // Deeply nested statements need a large stack in commands as well.
    match stack::with_large_stack(|| run(o)) {
        Ok(Ok(code)) => code,
        Ok(Err(e)) => {
            eprintln!("ERROR ({}): {}", e.code, e.message);
            1
        }
        Err(e) => {
            say(&format!("cannot start a thread: {e}"));
            1
        }
    }
}

/// Is the database about to end? For helpers that wait.
pub fn nap(db: &Database, time: Duration) -> bool {
    let end = Instant::now() + time;
    while Instant::now() < end {
        if db.stopping.load(Acquire) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25).min(time));
    }
    db.stopping.load(Acquire)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Res<Args> {
        parse(line.split_whitespace().map(str::to_owned))
    }

    #[test]
    fn options() {
        let o = args("--data d -p 7 --sync off --memory-limit 2G --admin a --password-file f").unwrap();
        assert_eq!((o.port, o.sync, o.options.memory_limit), (7, false, Some(2 << 30)));
        assert!(matches!(args("--dump").unwrap().task, Task::Dump(t) if t == "-"));
        assert!(matches!(args("--dump --data d").unwrap().task, Task::Dump(t) if t == "-"));
        assert!(args("--memory-limit off").unwrap().options.memory_limit.is_none());
        let metrics = |v: &str| args(&format!("--metrics {v}")).unwrap().options.metrics.unwrap().to_string();
        assert_eq!((metrics("9187"), metrics("[::1]:5")), ("127.0.0.1:9187".into(), "[::1]:5".into()));
        for bad in [
            "--nope",
            "--port",
            "--port x",
            "--port 70000",
            "--archive",
            "--until 2026-01-01",
            "--restore d",
            "--admin a",
            "--password-file f --admin a --read-only a",
            "--tls-cert c",
            "--require-tls",
            "--memory-limit 5",
            "--metrics x",
            "--follow a@",
            "--follow db1",
            "--standby-name x",
            "--data d --follow db1 --standby-name a'b",
            "--wait-for-standby 5",
            "--max-connections 0",
        ] {
            assert!(args(bad).is_err(), "{bad}");
        }
    }
}
