//! A server that follows another one: it gets a copy of everything and then the WAL as it is written, repeats it, and
//! answers queries meanwhile. `pg_promote()` makes it a server of its own.
//!
//! It logs in to the other one as an administrator and sends the statement
//! `FOLLOW 1 <history> <position> <length> <checksum> <name>`: where it is, and the length and checksum of its last
//! record. From then on both sides send `CopyData`, which begins with a letter:
//!
//! - `I` the history of the other server: see [`crate::history`]
//! - `B` `C` `D` a copy of everything, as a checkpoint, if the WAL does not go on from there: its position, pieces, size
//! - `W` clock and end of the other server, and a piece of its WAL
//! - `H` the same without anything new, at least once a second
//! - `E` the other server ends, and this was everything
//! - `R` the answer: positions of what is on the disk here, what is visible, and what the oldest query sees

use std::fs;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, StreamOwned};

use crate::auth::{SCRAM, SCRAM_PLUS, ScramClient};
use crate::bytes::{read_u32_be, read_u64_be};
use crate::cli::nap;
use crate::database::{Database, Options};
use crate::datetime::push_timestamp;
use crate::disk::{AtomicFile, sync_dir};
use crate::error::{PgError, Res, pg_err};
use crate::fail;
use crate::hash::crc32c;
use crate::history::History;
use crate::net::{Link, Socket};
use crate::persist::{CHECKPOINT, Found, OLD_WAL, WAL_FILE};
use crate::repeat::Repeater;
use crate::server::log_line;
use crate::session::now_us;
use crate::sync::lock;
use crate::tls;
use crate::wal::{HEAD, Op, push_record, scan};

/// Without a word for so long, the other server is gone.
const SILENCE: Duration = Duration::from_secs(20);
/// Time between two attempts to reach it.
const RETRY: Duration = Duration::from_secs(2);
/// Copies of everything do not follow each other faster than this.
const AGAIN: Duration = Duration::from_secs(300);
/// Messages are read in pieces of this size, and so much of the WAL is taken over at once.
const ROOM: usize = 1 << 20;
const TOGETHER: usize = 8 << 20;
/// No message is larger than this.
const MOST: usize = 1 << 30;

/// The server to follow.
#[derive(Clone)]
pub struct Target {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: Option<String>,
    pub tls: Option<Arc<ClientConfig>>,
    /// How this server calls itself there.
    pub name: String,
    /// When it got the last copy of everything.
    copied: Arc<Mutex<Option<Instant>>>,
}

impl Target {
    /// `[USER@]HOST[:PORT]`
    pub fn parse(s: &str) -> Option<Target> {
        let (user, rest) = s.rsplit_once('@').unwrap_or(("postgres", s));
        let (host, port) = match rest.strip_prefix('[') {
            // An IPv6 address.
            Some(r) => r.split_once(']').map(|(h, p)| (h, p.strip_prefix(':')))?,
            None => rest.split_once(':').map_or((rest, None), |(h, p)| (h, Some(p))),
        };
        let port = port.map_or(Some(5433), |p| p.parse().ok())?;
        let name = fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
        let name: String = name.trim_ascii().chars().map(|c| if plain(c) { c } else { '_' }).collect();
        let name = if name.is_empty() { "standby".into() } else { name };
        let (host, user) = (host.to_owned(), user.to_owned());
        let copied = Arc::default();
        let t = Target { host, port, user, password: None, tls: None, name, copied };
        (!t.host.is_empty() && !t.user.is_empty()).then_some(t)
    }

    pub fn shown(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

/// May this be in the name of a standby?
pub fn plain(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')
}

/// What a server knows about following another one.
#[derive(Debug, Default)]
pub struct Following {
    active: AtomicBool,
    /// Changes when it begins or ends.
    epoch: AtomicU64,
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Clone, Debug, Default)]
pub struct State {
    pub source: String,
    pub connected: bool,
    /// When the connection began, and when the last message came.
    pub since: i64,
    pub heard: i64,
    /// Clock and end of the WAL of the other server as of the last message.
    pub their_time: i64,
    pub their_end: u64,
    /// What is on the disk here, and what is visible.
    pub stored: u64,
    pub applied: u64,
    /// The clock of the other server when it had all of that.
    pub applied_time: i64,
    /// Somebody has asked for the end of this.
    promote: bool,
    /// The WAL cannot go on from here. There is a new copy, with which the server has to begin again.
    pub again: bool,
    link: Option<Arc<Link>>,
}

impl State {
    /// How far this server is behind, in µs.
    pub fn behind(&self) -> i64 {
        if self.connected && self.applied >= self.their_end || self.applied_time == 0 {
            return 0;
        }
        // Their clock now, as far as it is known here.
        (self.their_time + (now_us() - self.heard) - self.applied_time).max(0)
    }
}

impl Following {
    #[inline]
    pub fn is_active(&self) -> bool {
        self.active.load(Acquire)
    }

    pub fn epoch(&self) -> u64 {
        self.epoch.load(Acquire)
    }

    pub fn state(&self) -> State {
        lock(&self.state).clone()
    }

    pub(crate) fn begin(&self, source: &str) {
        source.clone_into(&mut lock(&self.state).source);
        self.active.store(true, Release);
        self.epoch.fetch_add(1, AcqRel);
    }

    fn end(&self) {
        let mut s = lock(&self.state);
        (s.connected, s.link) = (false, None);
        self.active.store(false, Release);
        self.epoch.fetch_add(1, AcqRel);
        self.changed.notify_all();
    }

    fn with<T>(&self, f: impl FnOnce(&mut State) -> T) -> T {
        f(&mut lock(&self.state))
    }

    /// Ask for the end of following, and wait for it. False: it takes longer.
    pub fn promote(&self, most: Duration) -> bool {
        let mut s = lock(&self.state);
        s.promote = true;
        if let Some(l) = &s.link {
            l.end_input();
        }
        let begin = Instant::now();
        while self.is_active() && begin.elapsed() < most {
            s = match self.changed.wait_timeout(s, Duration::from_millis(50)) {
                Ok((g, _)) => g,
                Err(e) => e.into_inner().0,
            };
        }
        !self.is_active()
    }

    /// End the connection, so that whoever waits for a message notices that the server ends.
    pub fn hang_up(&self) {
        if let Some(l) = &lock(&self.state).link {
            l.end_input();
        }
    }
}

// ---- the connection

enum Line {
    Plain(Socket),
    Tls(Box<StreamOwned<ClientConnection, Socket>>),
}

impl Read for Line {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Line::Plain(s) => s.read(buf),
            Line::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Line {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Line::Plain(s) => s.write(buf),
            Line::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Line::Plain(s) => s.flush(),
            Line::Tls(s) => s.flush(),
        }
    }
}

/// The client side of a connection to the other server.
struct Caller {
    line: Line,
    link: Arc<Link>,
    /// What has arrived: from `from` to `to` nobody has looked at it yet.
    buf: Vec<u8>,
    from: usize,
    to: usize,
}

/// An error that the other server reports.
fn reported(body: &[u8]) -> PgError {
    let field = |k: u8| {
        let found = body.split(|b| *b == 0).find_map(|f| f.split_first().filter(|(c, _)| **c == k));
        found.map_or(String::new(), |(_, v)| String::from_utf8_lossy(v).into_owned())
    };
    pg_err(crate::error::known_code(&field(b'C')), format!("the other server says: {}", field(b'M')))
}

fn gone(e: &io::Error) -> PgError {
    let what = match e.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => "it does not answer".to_owned(),
        io::ErrorKind::UnexpectedEof => "the connection has ended".to_owned(),
        _ => e.to_string(),
    };
    pg_err("08006", what)
}

impl Caller {
    /// Connect and log in.
    fn call(t: &Target) -> Res<Caller> {
        let addrs = (t.host.as_str(), t.port).to_socket_addrs().map_err(|e| gone(&e))?;
        let (mut stream, mut last) = (None, None);
        for a in addrs {
            match TcpStream::connect_timeout(&a, Duration::from_secs(5)) {
                Ok(s) => {
                    stream = Some(s);
                    break;
                }
                Err(e) => last = Some(e),
            }
        }
        let Some(stream) = stream else {
            return Err(last.map_or_else(|| pg_err("08006", "it has no address"), |e| gone(&e)));
        };
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(SILENCE))?;
        stream.set_write_timeout(Some(SILENCE))?;
        let link = Arc::new(Link::from(stream));
        let mut plain = Socket::new(Arc::clone(&link));
        let line = match &t.tls {
            None => Line::Plain(plain),
            Some(config) => {
                plain.write_all(&[0, 0, 0, 8, 4, 210, 22, 47]).map_err(|e| gone(&e))?;
                let mut answer = [0];
                plain.read_exact(&mut answer).map_err(|e| gone(&e))?;
                if answer != *b"S" {
                    fail!("08001", "it does not offer encrypted connections");
                }
                let name = ServerName::try_from(t.host.clone())
                    .map_err(|_| pg_err("22023", format!("\"{}\" is not the name of a server", t.host)))?;
                let conn = ClientConnection::new(Arc::clone(config), name)
                    .map_err(|e| pg_err("08001", format!("cannot begin an encrypted connection: {e}")))?;
                Line::Tls(Box::new(StreamOwned::new(conn, plain)))
            }
        };
        let mut c = Caller { line, link, buf: vec![0; ROOM], from: 0, to: 0 };
        c.log_in(t)?;
        Ok(c)
    }

    fn log_in(&mut self, t: &Target) -> Res<()> {
        let mut body = Vec::new();
        for (k, v) in [("user", &*t.user), ("database", "postgres"), ("application_name", &*t.name)] {
            for s in [k, v] {
                body.extend_from_slice(s.as_bytes());
                body.push(0);
            }
        }
        body.push(0);
        let mut first = (body.len() as u32 + 8).to_be_bytes().to_vec();
        first.extend_from_slice(&(3u32 << 16).to_be_bytes());
        first.extend(body);
        self.line.write_all(&first).and_then(|()| self.line.flush()).map_err(|e| gone(&e))?;
        let mut scram: Option<ScramClient> = None;
        let mut proven = true;
        loop {
            let (tag, body) = self.next()?;
            match tag {
                b'Z' if proven => return Ok(()),
                b'R' if body.len() >= 4 => match read_u32_be(&body, 0) {
                    0 => {}
                    10 => {
                        let Some(password) = &t.password else {
                            fail!("28000", "it wants a password: use --follow-password-file");
                        };
                        let offers = |m: &str| body[4..].split(|b| *b == 0).any(|x| x == m.as_bytes());
                        let seen = match &self.line {
                            Line::Tls(s) => s.conn.peer_certificates().and_then(|c| tls::end_point(c.first()?)),
                            Line::Plain(_) => None,
                        };
                        let bound = seen.filter(|_| offers(SCRAM_PLUS));
                        let method = if bound.is_some() { SCRAM_PLUS } else { SCRAM };
                        let (login, text) = ScramClient::new(password, bound.as_deref())?;
                        let mut b = method.as_bytes().to_vec();
                        b.push(0);
                        b.extend_from_slice(&(text.len() as u32).to_be_bytes());
                        b.extend_from_slice(text.as_bytes());
                        self.send(b'p', &b)?;
                        (scram, proven) = (Some(login), false);
                    }
                    11 if let Some(login) = &mut scram => {
                        let answer = login.answer(&String::from_utf8_lossy(&body[4..]))?;
                        self.send(b'p', answer.as_bytes())?;
                    }
                    12 if let Some(login) = &scram => {
                        proven = login.is_proven(&String::from_utf8_lossy(&body[4..]));
                        if !proven {
                            fail!("28000", "it does not know the password itself");
                        }
                    }
                    _ => fail!("28000", "it wants a login that this server does not know"),
                },
                b'E' => return Err(reported(&body)),
                _ => {}
            }
        }
    }

    /// Wait until `n` bytes are there.
    fn fill(&mut self, n: usize) -> Res<()> {
        if self.from > 0 && (self.from == self.to || self.from + n > self.buf.len()) {
            self.buf.copy_within(self.from..self.to, 0);
            (self.from, self.to) = (0, self.to - self.from);
        }
        if n > self.buf.len() {
            self.buf.resize(n, 0);
        } else if self.to == 0 && self.buf.len() > ROOM && n <= ROOM {
            // A single large message does not take memory forever.
            self.buf = vec![0; ROOM];
        }
        while self.to - self.from < n {
            match self.line.read(&mut self.buf[self.to..]) {
                Ok(0) => return Err(gone(&io::ErrorKind::UnexpectedEof.into())),
                Ok(got) => self.to += got,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(gone(&e)),
            }
        }
        Ok(())
    }

    /// The size of the next message, once its beginning is there.
    fn size(&self) -> Res<usize> {
        let n = read_u32_be(&self.buf, self.from + 1) as usize;
        if !(4..=MOST).contains(&n) {
            fail!("08P01", "it does not speak the protocol of PostgreSQL");
        }
        Ok(n + 1)
    }

    fn next(&mut self) -> Res<(u8, Vec<u8>)> {
        self.fill(5)?;
        let n = self.size()?;
        self.fill(n)?;
        let m = &self.buf[self.from..self.from + n];
        let m = (m[0], m[5..].to_vec());
        self.from += n;
        Ok(m)
    }

    /// Is there another whole message with a piece of the WAL already?
    fn has_more_wal(&self) -> bool {
        let have = self.to - self.from;
        have > 6
            && self.buf[self.from] == b'd'
            && self.buf[self.from + 5] == b'W'
            && self.size().is_ok_and(|n| n <= have)
    }

    fn send(&mut self, tag: u8, body: &[u8]) -> Res<()> {
        let mut out = vec![tag];
        out.extend_from_slice(&(body.len() as u32 + 4).to_be_bytes());
        out.extend_from_slice(body);
        self.line.write_all(&out).and_then(|()| self.line.flush()).map_err(|e| gone(&e))
    }

    /// Ask for everything behind a position. Returns the history of the other server.
    fn ask(&mut self, t: &Target, id: &str, at: u64, last: (usize, u32)) -> Res<History> {
        let text = format!("FOLLOW 1 {id} {at:016x} {} {:08x} {}\0", last.0, last.1, t.name);
        self.send(b'Q', text.as_bytes())?;
        loop {
            match self.next()? {
                (b'E', body) => return Err(reported(&body)),
                (b'd', body) if body.first() == Some(&b'I') => {
                    let h = History::of_text(&String::from_utf8_lossy(&body[1..]));
                    return h.ok_or_else(|| pg_err("08P01", "it does not say who it is"));
                }
                _ => {}
            }
        }
    }

    /// The next message about the WAL.
    fn news(&mut self) -> Res<Vec<u8>> {
        loop {
            match self.next()? {
                (b'E', body) => return Err(reported(&body)),
                (b'd', body) if !body.is_empty() => return Ok(body),
                _ => {}
            }
        }
    }

    /// Get a copy of everything, whose pieces come next, into `dir`.
    fn fetch(&mut self, dir: &Path, id: &str) -> Res<()> {
        remove_copies(dir)?;
        let mut f = AtomicFile::create(&copy_of(dir, id))?;
        let (mut size, mut said) = (0u64, Instant::now());
        loop {
            let m = self.news()?;
            match m[0] {
                b'C' => {
                    f.write(&m[1..])?;
                    size += m.len() as u64 - 1;
                }
                b'D' if m.len() == 9 && read_u64_be(&m, 1) == size => break,
                _ => fail!("08P01", "the copy is not complete"),
            }
            if said.elapsed() > Duration::from_secs(10) {
                log_line(&format!("{} MB so far", size >> 20));
                said = Instant::now();
            }
        }
        f.commit()?;
        log_line(&format!("got a copy of everything, {size} bytes"));
        Ok(())
    }
}

// ---- the data directory

/// A complete copy that is not in use yet: `copy-<history>.bpg`.
fn copy_of(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("copy-{id}.bpg"))
}

fn copies(dir: &Path) -> io::Result<Vec<(PathBuf, String)>> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir)? {
        let e = e?;
        let name = e.file_name().to_string_lossy().into_owned();
        if let Some(id) = name.strip_prefix("copy-").and_then(|n| n.strip_suffix(".bpg")) {
            out.push((e.path(), id.to_owned()));
        } else if name.starts_with(".copy-") {
            // Somebody was interrupted.
            fs::remove_file(e.path())?;
        }
    }
    Ok(out)
}

fn remove_copies(dir: &Path) -> io::Result<()> {
    copies(dir)?.iter().try_for_each(|(p, _)| fs::remove_file(p))
}

/// A complete copy takes the place of whatever was there. A crash on the way changes nothing: then this happens again.
fn install(dir: &Path) -> Res<()> {
    let Some((path, id)) = copies(dir)?.pop() else { return Ok(()) };
    History { id, standby: true, ..History::default() }.write(dir)?;
    for name in [WAL_FILE, OLD_WAL, "timeline"] {
        match fs::remove_file(dir.join(name)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    sync_dir(dir)?;
    fs::rename(path, dir.join(CHECKPOINT))?;
    Ok(sync_dir(dir)?)
}

/// Get the data directory ready, with a copy of everything if there is none yet, and open it. `None`: the server was
/// promoted and does not follow any more.
pub(crate) fn prepare(t: &Target, dir: &Path, sync: bool, options: Options) -> Res<Option<(Database, Found)>> {
    fs::create_dir_all(dir)?;
    install(dir)?;
    match &History::read(dir)? {
        Some(h) if h.standby => {}
        Some(h) if let Some(at) = &h.promoted => {
            log_line(&format!(
                "this server was promoted at {at}: it does not follow {} any more. Leave --follow out, or give it an \
                 empty data directory to let it begin again",
                t.shown()
            ));
            return Ok(None);
        }
        h => {
            if h.is_some() || [CHECKPOINT, WAL_FILE, OLD_WAL].iter().any(|n| dir.join(n).exists()) {
                fail!(
                    "55000",
                    "the data directory \"{}\" has data of its own, which following another server would replace: give \
                     an empty one",
                    dir.display()
                );
            }
            log_line(&format!("getting a copy of everything from {}", t.shown()));
            let mut said = String::new();
            let get = || -> Res<()> {
                let mut c = Caller::call(t)?;
                let h = c.ask(t, "-", 0, (0, 0))?;
                if c.news()?.first() != Some(&b'B') {
                    fail!("08P01", "it does not send a copy");
                }
                c.fetch(dir, &h.id)
            };
            while let Err(e) = get() {
                if e.message != said {
                    log_line(&format!("cannot get a copy from {}: {}; trying again", t.shown(), e.message));
                    said = e.message.to_string();
                }
                std::thread::sleep(RETRY);
            }
            install(dir)?;
        }
    }
    let (db, found) = Database::recover(dir, "postgres", sync, options)?;
    db.follow.begin(&t.shown());
    Ok(Some((db, found)))
}

// ---- following

/// Do two messages say the same, except for numbers in them?
fn same(a: &str, b: &str) -> bool {
    let letters = |s: &str| s.chars().filter(|c| !c.is_ascii_digit()).collect::<String>();
    letters(a) == letters(b)
}

/// How a connection ended.
enum End {
    /// There is a new copy of everything.
    Again,
    /// The other server has ended, and everything that it had is here.
    Complete,
}

/// Follow the other server until this one ends or is promoted.
pub(crate) fn run(db: &Arc<Database>, t: &Target, found: Found) {
    let mut repeater = Repeater::new(Arc::clone(db), found);
    let mut said = String::new();
    db.follow.with(|s| (s.stored, s.applied) = (repeater.applied(), repeater.applied()));
    while !db.is_stopping() {
        if db.follow.with(|s| s.promote) {
            match promote(db, repeater) {
                Ok(at) => log_line(&format!("promoted: this server accepts changes from position {at} on")),
                Err(e) => {
                    log_line(&format!("cannot be promoted: {}; the server ends", e.message));
                    db.stopping.store(true, Release);
                }
            }
            return;
        }
        let r = talk(db, t, &mut repeater);
        let was = db.follow.with(|s| {
            s.link = None;
            std::mem::take(&mut s.connected)
        });
        match r {
            Ok(End::Again) => {
                log_line("beginning again with a new copy");
                db.follow.with(|s| s.again = true);
                db.stopping.store(true, Release);
                return;
            }
            Ok(End::Complete) => log_line(&format!("{} has ended; everything that it had is here", t.shown())),
            Err(e) => {
                let quiet = db.is_stopping() || db.follow.with(|s| s.promote);
                if !quiet && (was || !same(&e.message, &said)) {
                    log_line(&format!("not following {}: {}; trying again", t.shown(), e.message));
                }
                // What does not fit will not fit next time either.
                if e.code == "XX001"
                    && let Err(e) = forget(db)
                {
                    log_line(&format!("cannot begin again: {}", e.message));
                }
                said = e.message.to_string();
            }
        }
        // Somebody wants this to end, or it is worth another attempt.
        let end = Instant::now() + RETRY;
        while Instant::now() < end && !db.follow.with(|s| s.promote) {
            if nap(db, Duration::from_millis(50)) {
                return;
            }
        }
    }
}

/// Make sure that the next request is answered with a copy of everything.
fn forget(db: &Database) -> Res<()> {
    let Some(dir) = &db.dir else { return Ok(()) };
    let h = History { standby: true, ..History::begin()? };
    h.write(dir)?;
    *lock(&db.history) = Some(h);
    Ok(())
}

/// Length and checksum of the last record in the WAL, by which the other server sees that both have the same. Nothing if
/// the WAL begins here.
fn last_record(db: &Database) -> Res<(usize, u32)> {
    let end = db.wal.position();
    let mut from = end.saturating_sub(1 << 16);
    loop {
        let start = db.wal.start()?;
        if start >= end {
            return Ok((0, 0));
        }
        let raw = db.wal.read(from.max(start), end)?;
        // Records can only be told apart from their beginning on: look for the last one that reaches the end.
        for at in (0..raw.len().saturating_sub(HEAD - 1)).rev() {
            if crate::wal::has_magic(&raw[at..]) {
                let (records, n) = scan(&raw[at..]);
                if records.len() == 1 && at + n == raw.len() {
                    return Ok((n, crc32c(0, &raw[at..])));
                }
            }
        }
        if from <= start {
            return Ok((0, 0));
        }
        from = end.saturating_sub((end - from) * 16).max(start);
    }
}

/// One connection, from the login to its end.
fn talk(db: &Arc<Database>, t: &Target, repeater: &mut Repeater) -> Res<End> {
    let Some(dir) = db.dir.clone() else { fail!("55000", "there is no data directory") };
    let mut c = Caller::call(t)?;
    let own = lock(&db.history).clone().unwrap_or_default();
    let at = db.wal.position();
    let theirs = c.ask(t, &own.id, at, last_record(db)?)?;
    let now = now_us();
    let promote = db.follow.with(|s| {
        (s.link, s.since, s.heard) = (Some(Arc::clone(&c.link)), now, now);
        s.promote
    });
    if promote || db.is_stopping() {
        fail!("57P01", "this is about to end");
    }
    let mut first = true;
    loop {
        let m = c.news()?;
        let now = now_us();
        db.follow.with(|s| s.heard = now);
        if first && m[0] != b'B' {
            first = false;
            let h = History { standby: true, ..theirs.clone() };
            if h != own {
                h.write(&dir)?;
                *lock(&db.history) = Some(h);
            }
            db.follow.with(|s| s.connected = true);
            log_line(&format!("following {} from position {at} on", t.shown()));
        }
        match m[0] {
            b'B' => {
                // If even a new copy does not help, there is something wrong that another one will not change.
                if let Some(t) = lock(&t.copied).filter(|t| t.elapsed() < AGAIN) {
                    let left = (AGAIN - t.elapsed()).as_secs() + 1;
                    fail!("55000", "another copy of everything is needed so soon; waiting for {left} s");
                }
                log_line(&format!(
                    "{} does not have the changes since position {at} any more: getting a copy",
                    t.shown()
                ));
                c.fetch(&dir, &theirs.id)?;
                *lock(&t.copied) = Some(Instant::now());
                return Ok(End::Again);
            }
            b'W' | b'H' if m.len() >= 17 => {
                // What has come meanwhile goes to the disk at once.
                let mut m = m;
                while c.has_more_wal() && m.len() < TOGETHER {
                    let more = c.news()?;
                    m.extend_from_slice(more.get(17..).unwrap_or(&[]));
                    m[1..17].copy_from_slice(&more[1..17]);
                }
                let (time, end) = (read_u64_be(&m, 1) as i64, read_u64_be(&m, 9));
                db.follow.with(|s| (s.their_time, s.their_end) = (time, end));
                if m.len() > 17 {
                    let (applied, oldest) = (repeater.applied(), repeater.oldest());
                    let mut sent = Ok(());
                    repeater.take(m[17..].to_vec(), |stored| {
                        db.follow.with(|s| s.stored = stored);
                        sent = answer(&mut c, stored, applied, oldest);
                    })?;
                    sent?;
                }
                let (applied, oldest) = (repeater.applied(), repeater.oldest());
                let stored = db.follow.with(|s| {
                    s.applied = applied;
                    if applied > 0 {
                        s.applied_time = time;
                    }
                    s.stored = db.wal.position();
                    s.stored
                });
                answer(&mut c, stored, applied, oldest)?;
            }
            b'E' => return Ok(End::Complete),
            _ => {}
        }
    }
}

fn answer(c: &mut Caller, stored: u64, applied: u64, oldest: u64) -> Res<()> {
    let mut b = vec![b'R'];
    [stored, applied, oldest].iter().for_each(|n| b.extend_from_slice(&n.to_be_bytes()));
    c.send(b'd', &b)
}

/// From now on this server decides for itself. Returns the position in the WAL from which on it does.
fn promote(db: &Arc<Database>, repeater: Repeater) -> Res<u64> {
    let Some(dir) = &db.dir else { fail!("55000", "there is no data directory") };
    let open = repeater.finish();
    let at = db.wal.flush()?;
    let (mut out, now) = (Vec::new(), now_us());
    push_timestamp(now - now.rem_euclid(1_000_000), false, &mut out);
    let time = String::from_utf8_lossy(&out).replacen(' ', "T", 1) + "Z";
    let h = lock(&db.history).clone().unwrap_or_default().branch(at, time)?;
    // First this is written down: after a crash it must not follow the other server again.
    h.write(dir)?;
    *lock(&db.history) = Some(h);
    // Transactions that the other server could not finish never happened.
    let mut ends = Vec::new();
    open.iter().for_each(|tx| push_record(&mut ends, *tx, Op::Abort, |_| {}));
    db.wal.append(&mut ends);
    db.follow.end();
    Ok(at)
}

/// The rest of what a request `FOLLOW ..` says.
#[derive(Debug, PartialEq, Eq)]
pub struct Request {
    pub id: String,
    pub at: u64,
    /// Length and checksum of the record before that.
    pub last: (u64, u32),
    pub name: String,
}

impl Request {
    pub fn parse(text: &str) -> Option<Request> {
        let words: Vec<&str> = text.split(' ').collect();
        let ["FOLLOW", "1", id, at, len, crc, name] = words[..] else { return None };
        if name.is_empty() || !name.chars().all(plain) {
            return None;
        }
        Some(Request {
            id: id.to_owned(),
            at: u64::from_str_radix(at, 16).ok()?,
            last: (len.parse().ok()?, u32::from_str_radix(crc, 16).ok()?),
            name: name.chars().take(63).collect(),
        })
    }

    /// Can the WAL of this server go on where the other one is?
    pub fn fits(&self, db: &Database, own: &History) -> io::Result<bool> {
        if !own.has(&self.id, self.at) || self.at > db.wal.written() || self.at < db.wal.start()? {
            return Ok(false);
        }
        if self.last.0 == 0 || self.last.0 > self.at || self.at - self.last.0 < db.wal.start()? {
            return Ok(true);
        }
        let raw = db.wal.read(self.at - self.last.0, self.at)?;
        Ok(raw.len() as u64 == self.last.0 && crc32c(0, &raw) == self.last.1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::testing::TempDir;

    #[test]
    fn targets_and_requests() {
        let t = |s: &str| Target::parse(s).map(|t| (t.user.clone(), t.host.clone(), t.port, t.shown()));
        let want = |u: &str, h: &str, p, s: &str| Some((u.to_owned(), h.to_owned(), p, s.to_owned()));
        assert_eq!(t("db1"), want("postgres", "db1", 5433, "db1:5433"));
        assert_eq!(t("copy@10.0.0.1:77"), want("copy", "10.0.0.1", 77, "10.0.0.1:77"));
        assert_eq!(t("a@[::1]:5"), want("a", "::1", 5, "[::1]:5"));
        for bad in ["", "@x", "a@", "x:y", "x:70000", "[::1"] {
            assert_eq!(t(bad), None, "{bad}");
        }
        let r = Request::parse("FOLLOW 1 0123456789abcdef 00000000000000ff 12 0000000a db-2.x").unwrap();
        assert_eq!((r.at, r.last, r.name.as_str()), (255, (12, 10), "db-2.x"));
        for bad in ["FOLLOW 2 a 0 0 0 x", "FOLLOW 1 a 0 0 0", "FOLLOW 1 a x 0 0 n", "FOLLOW 1 a 0 0 0 a'b"] {
            assert_eq!(Request::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_copy_replaces_what_was_there() {
        let dir = TempDir::create();
        let id = "0123456789abcdef";
        fs::write(dir.0.join(WAL_FILE), "old").unwrap();
        fs::write(dir.0.join(CHECKPOINT), "old").unwrap();
        install(&dir.0).unwrap();
        assert_eq!(fs::read(dir.0.join(CHECKPOINT)).unwrap(), b"old");
        fs::write(copy_of(&dir.0, id), "new").unwrap();
        install(&dir.0).unwrap();
        assert_eq!(fs::read(dir.0.join(CHECKPOINT)).unwrap(), b"new");
        assert!(!dir.0.join(WAL_FILE).exists() && copies(&dir.0).unwrap().is_empty());
        let h = History::read(&dir.0).unwrap().unwrap();
        assert!(h.standby && h.id == id);
    }
}
