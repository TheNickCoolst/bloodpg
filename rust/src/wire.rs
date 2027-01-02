//! A connection: login, then messages of PostgreSQL's protocol in version 3 until the client leaves.

use std::cell::{Cell as Once, RefCell};
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering::*;
use std::time::{Duration, Instant};

use crate::ast::{Copy, Stmt};
use crate::auth::{SCRAM, SCRAM_PLUS, Scram};
use crate::bytes::{read_u16_be, read_u32_be, read_u64_be};
use crate::copy::{self, Loader};
use crate::database::Database;
use crate::encode::{
    self, command_complete, data_row, is_binary, message, parameter_status, push_value, put_str, signal,
};
use crate::error::{PgError, Res, pg_err};
use crate::exec::{QueryResult, Stream as CopyStream};
use crate::fail;
use crate::feed::Feed;
use crate::follow::Request;
use crate::hash::Map;
use crate::history::History;
use crate::lexer::{shape_id, shape_text, split};
use crate::live::random_bytes;
use crate::monitor::{Cell, Count, Doing};
use crate::names::OutCol;
use crate::net::{Link, Socket};
use crate::notify::Inbox;
use crate::params;
use crate::parser;
use crate::plans::{self, OwnPlans, Plan};
use crate::pool;
use crate::server::{SPARE, log_line};
use crate::session::{Session, Settings, now_us};
use crate::sort::{pieces, thread_count};
use crate::sync::lock;
use crate::tls::{Identity, Stream};
use crate::value::{Row, Value};
use crate::wal::record_size;

/// Largest message of a client. Memory is taken as the data arrives.
const MOST: usize = 1 << 30;
/// Output is sent once there is so much of it, and buffers keep so much memory.
const FLUSH: usize = 1 << 20;
const KEPT: usize = 1 << 22;

/// Why handling a message ends.
enum Stop {
    Sql(PgError),
    /// The client is gone.
    Gone,
}

impl From<PgError> for Stop {
    fn from(e: PgError) -> Stop {
        Stop::Sql(e)
    }
}

impl From<io::Error> for Stop {
    fn from(_: io::Error) -> Stop {
        Stop::Gone
    }
}

type Step<T> = Result<T, Stop>;

/// What has arrived and was not handled yet.
struct Input {
    buf: Vec<u8>,
    from: usize,
    to: usize,
}

impl Input {
    fn have(&self) -> &[u8] {
        &self.buf[self.from..self.to]
    }

    fn skip(&mut self, n: usize) {
        self.from += n;
        if self.from == self.to {
            (self.from, self.to) = (0, 0);
            if self.buf.len() > KEPT {
                self.buf = vec![0; 8192];
            }
        }
    }

    /// Wait until there are at least `n` bytes. False: the client has closed the connection.
    fn fill(&mut self, stream: &mut Stream, n: usize) -> io::Result<bool> {
        while self.to - self.from < n {
            if self.from > 0 {
                self.buf.copy_within(self.from..self.to, 0);
                (self.from, self.to) = (0, self.to - self.from);
            }
            if self.to == self.buf.len() {
                self.buf.resize(self.buf.len() * 2, 0);
            }
            match stream.read(&mut self.buf[self.to..]) {
                Ok(0) => return Ok(false),
                Ok(got) => self.to += got,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    }
}

/// Reads the content of a message.
struct Body<'a> {
    data: &'a [u8],
}

fn short() -> PgError {
    pg_err("08P01", "insufficient data left in message")
}

impl<'a> Body<'a> {
    fn take(&mut self, n: usize) -> Res<&'a [u8]> {
        let (a, b) = self.data.split_at_checked(n).ok_or_else(short)?;
        self.data = b;
        Ok(a)
    }

    fn u16(&mut self) -> Res<u16> {
        Ok(read_u16_be(self.take(2)?, 0))
    }

    fn u32(&mut self) -> Res<u32> {
        Ok(read_u32_be(self.take(4)?, 0))
    }

    fn bytes_to_zero(&mut self) -> Res<&'a [u8]> {
        let n = self.data.iter().position(|b| *b == 0).ok_or_else(short)?;
        let s = self.take(n)?;
        self.take(1)?;
        Ok(s)
    }

    fn str(&mut self) -> Res<&'a str> {
        let raw = self.bytes_to_zero()?;
        std::str::from_utf8(raw).map_err(|_| pg_err("22021", "invalid byte sequence for encoding \"UTF8\""))
    }

    fn formats(&mut self) -> Res<Vec<i16>> {
        let n = self.u16()?;
        let of = |_| match self.u16()? {
            f @ (0 | 1) => Ok(f as i16),
            f => fail!("08P01", "unsupported format code: {f}"),
        };
        (0..n).map(of).collect()
    }
}

/// A prepared statement.
struct Prepared {
    sql: String,
    /// Its number in the statistics.
    id: u64,
    /// Parameters that it needs.
    needed: usize,
    oids: RefCell<Vec<u32>>,
    /// The types that the client left open were looked up.
    looked_up: Once<bool>,
    /// `None`: the text was empty.
    stmt: Option<Stmt>,
    plan: RefCell<Option<Plan>>,
    /// Columns of the result as the client was told. Execution sticks to them.
    cols: Option<Vec<OutCol>>,
}

/// A prepared statement with its parameters.
struct Portal {
    stmt: Rc<Prepared>,
    params: Vec<Value>,
    formats: Vec<i16>,
    /// The result of an execution that was limited to some rows, and how many were sent.
    open: Option<(QueryResult, usize)>,
}

/// Everything about a connection but the session.
struct Conn {
    /// Shared with the session, whose functions can have messages for the client at any time.
    stream: Rc<RefCell<Stream>>,
    input: Input,
    out: Vec<u8>,
    statements: Map<String, Rc<Prepared>>,
    portals: Map<String, Portal>,
    /// After an error everything up to the next Sync is ignored.
    skipping: bool,
    /// Output up to here is complete. An error takes back what is behind it.
    mark: usize,
    /// The message that is being handled was taken out of the input already.
    taken: bool,
    /// The client knows the settings as of this [`Session::settings_version`], and whether this server follows another
    /// one, with these values.
    told: ((u64, u64), Vec<(&'static str, String)>),
    /// The transaction has failed or was taken back.
    undone: bool,
    /// The certificate with which the connection is encrypted.
    identity: Option<Arc<Identity>>,
    link: Arc<Link>,
    /// When the message that is being handled came, and behind it when its statement ended.
    now: Instant,
    /// Nothing was done since then.
    fresh: bool,
}

fn write_out(stream: &RefCell<Stream>, data: &[u8]) -> io::Result<()> {
    let mut s = stream.borrow_mut();
    s.write_all(data)?;
    s.flush()
}

impl Conn {
    fn send(&mut self) -> io::Result<()> {
        if !self.out.is_empty() {
            write_out(&self.stream, &self.out)?;
        }
        // One large result must not take memory for as long as the connection lasts.
        if self.out.capacity() > KEPT {
            self.out = Vec::with_capacity(8192)
        } else {
            self.out.clear()
        }
        self.mark = 0;
        Ok(())
    }

    /// Take the message that is being handled out of the input.
    fn take(&mut self, n: usize) {
        if !self.taken {
            self.input.skip(n);
            self.taken = true;
        }
    }

    fn ready(&mut self, s: &Session) -> io::Result<()> {
        let state = match (s.tx.failed, s.tx.active && !s.tx.implicit) {
            (true, _) => b'E',
            (_, true) => b'T',
            _ => {
                let undone = std::mem::take(&mut self.undone);
                s.cell.bump(if undone { Count::Rollbacks } else { Count::Commits });
                b'I'
            }
        };
        self.notifications(s);
        if self.told.0 != (s.settings_version, s.db.follow.epoch()) {
            self.tell_settings(s);
        }
        message(&mut self.out, b'Z', |o| o.push(state));
        self.send()
    }

    /// Tell the client which of the settings that drivers rely on have changed.
    fn tell_settings(&mut self, s: &Session) {
        const REPORTED: [&str; 6] = [
            "TimeZone",
            "DateStyle",
            "IntervalStyle",
            "application_name",
            "default_transaction_read_only",
            "in_hot_standby",
        ];
        let all: Vec<(&'static str, String)> =
            REPORTED.iter().map(|n| (*n, s.setting(n).unwrap_or_default())).collect();
        for new in all.iter().filter(|new| !self.told.1.contains(new)) {
            parameter_status(&mut self.out, new.0, &new.1);
        }
        self.told = ((s.settings_version, s.db.follow.epoch()), all);
    }

    /// Wait for a whole message. Returns its tag and length; its content is behind the first 5 bytes of the input.
    fn next(&mut self, s: &Session) -> Step<(u8, usize)> {
        if self.input.have().len() < 5 {
            s.cell.set_at(if s.tx.active { Doing::IdleInTransaction } else { Doing::Idle }, self.now);
            self.stream.borrow_mut().socket().since = self.now;
            loop {
                let more = self.input.fill(&mut self.stream.borrow_mut(), 5);
                match more {
                    Ok(true) => break,
                    Ok(false) => return Err(Stop::Gone),
                    // Another session has a message for this one.
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        self.notifications(s);
                        self.send()?;
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            (self.now, self.fresh) = (self.stream.borrow_mut().socket().arrived, true);
            s.cell.set_at(Doing::Running, self.now);
        }
        let head = self.input.have();
        let (tag, n) = (head[0], read_u32_be(head, 1) as usize);
        if !(4..=MOST).contains(&n) {
            self.out.clear();
            encode::fatal(&mut self.out, &pg_err("08P01", "invalid message length"));
            self.send()?;
            return Err(Stop::Gone);
        }
        loop {
            match self.input.fill(&mut self.stream.borrow_mut(), n + 1) {
                Ok(true) => return Ok((tag, n + 1)),
                Ok(false) => return Err(Stop::Gone),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Messages of other sessions. They never arrive in the middle of a transaction.
    fn notifications(&mut self, s: &Session) {
        if let Some(inbox) = s.inbox.as_ref().filter(|_| !s.tx.active) {
            inbox.take().iter().for_each(|n| encode::notification(&mut self.out, n));
        }
    }

    // ---- results

    fn rows(&mut self, rows: Vec<Row>, cols: &[OutCol], formats: &[i16]) -> io::Result<()> {
        let ways = thread_count(rows.len() * cols.len() * 40, 0);
        let put = |o: &mut Vec<u8>, r: &Row, cols: &[OutCol], formats: &[i16]| {
            data_row(o, cols.len(), |o, i| push_value(o, &r[i], cols[i].oid, is_binary(formats, i)));
        };
        if ways == 1 {
            rows.iter().for_each(|r| put(&mut self.out, r, cols, formats));
            return Ok(());
        }
        const PIECE: usize = 4096;
        let n = rows.len().div_ceil(PIECE);
        let (rows, cols, formats) = (Arc::new(pieces(rows, n)), Arc::new(cols.to_vec()), Arc::new(formats.to_vec()));
        // So many pieces at a time, so that the client gets the first rows early and memory stays small.
        let group = pool::width() * 2;
        for first in (0..n).step_by(group) {
            let (r, c, f) = (Arc::clone(&rows), Arc::clone(&cols), Arc::clone(&formats));
            let parts = pool::map(group.min(n - first), ways, move |i| {
                let rows = std::mem::take(&mut *lock(&r[first + i]));
                let mut o = Vec::with_capacity(rows.len() * (c.len() * 12 + 8));
                rows.iter().for_each(|r| put(&mut o, r, &c, &f));
                o
            });
            for p in parts {
                if self.out.len() + p.len() > FLUSH {
                    self.send()?;
                }
                if p.len() > FLUSH { write_out(&self.stream, &p)? } else { self.out.extend_from_slice(&p) }
            }
        }
        Ok(())
    }

    /// Everything about the result of a statement. `describe`: tell the columns first.
    fn result(&mut self, s: &mut Session, mut r: QueryResult, formats: &[i16], describe: bool) -> Step<()> {
        let mut r = s.guarded(|s| {
            r.show_names(s, formats);
            Ok(r)
        })?;
        r.notices.iter().for_each(|n| encode::notice(&mut self.out, n));
        r.notices.clear();
        match r.stream {
            Some(CopyStream::In(c)) => return self.copy_in(s, &c),
            Some(CopyStream::Out(c)) => return self.copy_out(s, &c),
            None => {}
        }
        if !r.cols.is_empty() {
            if describe {
                encode::row_description(&mut self.out, &r.cols, formats);
            }
            self.rows(r.rows, &r.cols, formats)?;
        }
        if r.tag.is_empty() {
            signal(&mut self.out, b'I')
        } else {
            command_complete(&mut self.out, &r.tag)
        }
        Ok(())
    }

    fn copy_response(&mut self, tag: u8, width: usize) {
        message(&mut self.out, tag, |o| {
            o.push(0);
            o.extend_from_slice(&(width as u16).to_be_bytes());
            o.extend(std::iter::repeat_n(0, width * 2));
        });
    }

    fn copy_out(&mut self, s: &mut Session, c: &Copy) -> Step<()> {
        let width = copy::width(s, c)?;
        self.copy_response(b'H', width);
        let mut lost = false;
        let n = copy::send(s, c, &mut |part| {
            for p in part.split_inclusive(|b| *b == b'\n') {
                message(&mut self.out, b'd', |o| o.extend_from_slice(p));
            }
            if self.out.len() >= FLUSH && self.send().is_err() {
                lost = true;
                fail!("08006", "the client is gone");
            }
            Ok(())
        });
        if lost {
            return Err(Stop::Gone);
        }
        let n = n?;
        signal(&mut self.out, b'c');
        command_complete(&mut self.out, &format!("COPY {n}"));
        Ok(())
    }

    /// Take the rows that the client sends until it says that these are all.
    fn copy_in(&mut self, s: &mut Session, c: &Copy) -> Step<()> {
        let mut loader = Some(Loader::new(s, c)?);
        self.copy_response(b'G', loader.as_ref().map_or(0, Loader::width));
        self.send()?;
        let mut failed: Option<PgError> = None;
        loop {
            let (tag, n) = match self.next(s) {
                Ok(m) => m,
                Err(e) => {
                    if let Some(l) = loader {
                        l.abort(s);
                    }
                    return Err(e);
                }
            };
            match tag {
                b'd' => {
                    if let Some(mut l) = loader.take() {
                        let data = &self.input.have()[5..n];
                        // A panic in there takes the loader with it, and the transaction back.
                        match s.guarded(|s| l.feed(s, data).map(|()| l)) {
                            Ok(l) => loader = Some(l),
                            Err(e) => {
                                failed = Some(e);
                                if s.tx.implicit { s.rollback() } else { s.tx.failed = true }
                            }
                        }
                    }
                }
                b'c' | b'f' => {
                    let text = Body { data: &self.input.have()[5..n] }.str().unwrap_or("").to_owned();
                    self.input.skip(n);
                    if tag == b'f' {
                        if let Some(l) = loader {
                            l.abort(s);
                        }
                        return Err(pg_err("57014", format!("COPY from stdin failed: {text}")).into());
                    }
                    let Some(l) = loader else { return Err(failed.unwrap_or_else(short).into()) };
                    let rows = s.guarded(|s| l.finish(s))?;
                    command_complete(&mut self.out, &format!("COPY {rows}"));
                    return Ok(());
                }
                // Flush and Sync mean nothing here.
                b'H' | b'S' => {}
                _ => {
                    if let Some(l) = loader {
                        l.abort(s);
                    }
                    self.out.clear();
                    encode::fatal(&mut self.out, &pg_err("08P01", "unexpected message during COPY from stdin"));
                    self.send()?;
                    return Err(Stop::Gone);
                }
            }
            self.input.skip(n);
        }
    }
}

// ---- login

/// Settings that a client passes along: `-c name=value` and `--name=value`.
fn start_options(raw: &str) -> Res<Vec<(String, String)>> {
    let (mut words, mut word, mut chars) = (Vec::new(), String::new(), raw.chars());
    while let Some(c) = chars.next() {
        match c {
            '\\' => word.extend(chars.next()),
            c if c.is_ascii_whitespace() => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            c => word.push(c),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    let (mut out, mut words) = (Vec::new(), words.into_iter());
    while let Some(w) = words.next() {
        let next = if w == "-c" { words.next() } else { None };
        let one = next.as_deref().or(w.strip_prefix("--")).or(w.strip_prefix("-c")).unwrap_or("");
        let Some((k, v)) = one.split_once('=') else {
            fail!("22023", "invalid command-line argument for the server: {w}");
        };
        out.push((k.replace('-', "_"), v.to_owned()));
    }
    Ok(out)
}

/// A message with a password or SASL data.
fn password_message(c: &mut Conn) -> Step<Vec<u8>> {
    if !c.input.fill(&mut c.stream.borrow_mut(), 5)? || c.input.have()[0] != b'p' {
        return Err(Stop::Gone);
    }
    let n = read_u32_be(c.input.have(), 1) as usize;
    if !(4..=8192).contains(&n) || !c.input.fill(&mut c.stream.borrow_mut(), n + 1)? {
        return Err(Stop::Gone);
    }
    let body = c.input.have()[5..n + 1].to_vec();
    c.input.skip(n + 1);
    Ok(body)
}

fn sasl(out: &mut Vec<u8>, kind: u32, data: &[u8]) {
    message(out, b'R', |o| {
        o.extend_from_slice(&kind.to_be_bytes());
        o.extend_from_slice(data);
    });
}

fn log_in(c: &mut Conn, db: &Database, user: &str) -> Step<()> {
    let Some(users) = lock(&db.users).clone() else { return Ok(()) };
    // Over an encrypted connection, the client can tie its login to the certificate.
    let end_point = c.identity.as_ref().and_then(|i| i.end_point.clone());
    let plus = if end_point.is_some() { "SCRAM-SHA-256-PLUS\0" } else { "" };
    let mut login = Scram::new(&users, user, end_point)?;
    sasl(&mut c.out, 10, format!("{plus}SCRAM-SHA-256\0\0").as_bytes());
    c.send()?;
    let first = password_message(c)?;
    let mut b = Body { data: &first };
    let method = b.str()?;
    if method != SCRAM && method != SCRAM_PLUS {
        return Err(pg_err("28000", "this server expects SCRAM-SHA-256 authentication").into());
    }
    b.u32()?;
    let bad = |_| pg_err("08P01", "malformed SCRAM message");
    let answer = login.begin(method, std::str::from_utf8(b.data).map_err(bad)?)?;
    sasl(&mut c.out, 11, answer.as_bytes());
    c.send()?;
    let last = password_message(c)?;
    match login.finish(std::str::from_utf8(&last).map_err(bad)?)? {
        Some(done) => {
            sasl(&mut c.out, 12, done.as_bytes());
            Ok(())
        }
        None => Err(pg_err("28P01", format!("password authentication failed for user \"{user}\"")).into()),
    }
}

/// Everything before the first statement.
fn start(
    c: &mut Conn,
    db: &Arc<Database>,
    cell: &Arc<Cell>,
    link: Option<&Arc<Link>>,
    pid: i32,
    secret: i32,
) -> Step<Session> {
    let tls = lock(&db.tls).clone();
    let (mut settings, mut unknown) = (Vec::new(), Vec::new());
    let (body, minor) = loop {
        if !c.input.fill(&mut c.stream.borrow_mut(), 8)? {
            return Err(Stop::Gone);
        }
        let (n, code) = (read_u32_be(c.input.have(), 0) as usize, read_u32_be(c.input.have(), 4));
        if !(8..=16_384).contains(&n) || !c.input.fill(&mut c.stream.borrow_mut(), n)? {
            return Err(Stop::Gone);
        }
        let body = c.input.have()[8..n].to_vec();
        c.input.skip(n);
        match code {
            // SSLRequest and GSSENCRequest
            80_877_103 | 80_877_104 => {
                // Nothing may be there yet that an attacker could have put in front of the encrypted data.
                if !c.input.have().is_empty() {
                    return Err(Stop::Gone);
                }
                let config = tls.clone().filter(|_| code == 80_877_103 && !c.stream.borrow().is_tls());
                c.out.push(if config.is_some() { b'S' } else { b'N' });
                c.send()?;
                if let Some(identity) = config {
                    c.stream.borrow_mut().encrypt(Arc::clone(&identity.config))?;
                    c.identity = Some(identity);
                }
            }
            // CancelRequest
            80_877_102 => {
                if body.len() == 8 {
                    db.sessions.cancel(read_u32_be(&body, 0) as i32, Some(read_u32_be(&body, 4) as i32));
                }
                return Err(Stop::Gone);
            }
            _ if code >> 16 == 3 => break (body, code & 0xffff),
            _ => {
                let (a, b) = (code >> 16, code & 0xffff);
                let e = format!("unsupported frontend protocol {a}.{b}: server supports 3.0");
                return Err(pg_err("0A000", e).into());
            }
        }
    };
    let mut s = Session::new(Arc::clone(db), Arc::clone(cell), pid, Settings::new(db.sync));
    s.remote = true;
    let mut b = Body { data: &body };
    while b.data.first().is_some_and(|x| *x != 0) {
        let (k, v) = (b.str()?, b.str()?);
        match k {
            "user" => v.clone_into(&mut s.user),
            "database" => v.clone_into(&mut s.database),
            "options" => settings.extend(start_options(v)?),
            "replication" if matches!(v, "false" | "off" | "0" | "no") => {}
            "replication" => return Err(pg_err("0A000", "bloodpg does not support replication connections").into()),
            k if k.starts_with("_pq_.") => unknown.push(k.to_owned()),
            k => settings.push((k.to_owned(), v.to_owned())),
        }
    }
    if db.is_stopping() {
        return Err(pg_err("57P03", "the database system is shutting down").into());
    }
    if db.sessions.count() > db.options.max_connections {
        return Err(pg_err("53300", "sorry, too many clients already").into());
    }
    if db.options.only_tls && !c.stream.borrow().is_tls() {
        return Err(pg_err("28000", "this server only accepts encrypted connections: use sslmode=require").into());
    }
    if minor > 0 || !unknown.is_empty() {
        message(&mut c.out, b'v', |o| {
            o.extend_from_slice(&0u32.to_be_bytes());
            o.extend_from_slice(&(unknown.len() as u32).to_be_bytes());
            unknown.iter().for_each(|u| put_str(o, u));
        });
    }
    log_in(c, db, &s.user)?;
    s.inbox = Some(Inbox::new(link.cloned()));
    let stream = Rc::clone(&c.stream);
    s.ear = Some(Box::new(move |n| {
        let mut out = Vec::new();
        encode::notice(&mut out, n);
        // If the client is gone, the end of the statement finds out.
        let _ = write_out(&stream, &out);
    }));
    s.admin = db.options.admins.is_empty() || db.options.admins.contains(&s.user);
    s.reader = db.options.readers.contains(&s.user);
    for (k, v) in settings {
        s.change_setting(&k, Some(&v), false)?;
    }
    s.initial = s.settings.clone();
    cell.introduce(&s.user, &s.database, &s.settings.app_name);

    sasl(&mut c.out, 0, b"");
    let admin = if s.admin { "on" } else { "off" };
    for (k, v) in [
        ("server_version", "17.2"),
        ("client_encoding", "UTF8"),
        ("server_encoding", "UTF8"),
        ("integer_datetimes", "on"),
        ("standard_conforming_strings", "on"),
        ("is_superuser", admin),
        ("session_authorization", &s.user),
    ] {
        parameter_status(&mut c.out, k, v);
    }
    c.tell_settings(&s);
    message(&mut c.out, b'K', |o| {
        o.extend_from_slice(&pid.to_be_bytes());
        o.extend_from_slice(&secret.to_be_bytes());
    });
    c.ready(&s)?;
    Ok(s)
}

// ---- messages

impl Conn {
    fn query(&mut self, s: &mut Session, own: &mut OwnPlans, n: usize) -> Step<()> {
        let body = &self.input.have()[5..n];
        let sql = body.strip_suffix(b"\0").unwrap_or(body);
        let start = self.now;
        // First the shortcut for statements that were there before.
        let sql: Vec<u8> = {
            let out = &mut self.out;
            if let Some(id) = s.guarded(|s| plans::run_text(s, own, sql, out))? {
                self.now = account(s, &self.out, id, start, sql, true);
                return Ok(());
            }
            sql.to_vec()
        };
        if sql.starts_with(b"FOLLOW ") {
            self.take(n);
            return self.feed(s, &String::from_utf8_lossy(&sql));
        }
        let stmts = s.guarded(|_| parser::parse(&sql))?;
        if parser::count_params(&sql)? > 0 && !stmts.iter().any(|s| matches!(s, Stmt::Prepare { .. })) {
            return Err(pg_err("42P02", "there is no parameter $1").into());
        }
        own.learn(s, &stmts);
        let known = own.id();
        self.take(n);
        if stmts.is_empty() {
            signal(&mut self.out, b'I');
            return Ok(());
        }
        // Several statements form one transaction, as in PostgreSQL.
        let texts = split(&sql);
        let (many, same) = (stmts.len() > 1, texts.len() == stmts.len());
        let mut start = start;
        for (i, stmt) in stmts.iter().enumerate() {
            let text = if same { texts[i] } else { &sql };
            let r = self.statement_of(s, stmt, i, if many { stmts.len() } else { 1 });
            let id = match known {
                Some(id) if !many => id,
                _ => shape_id(text),
            };
            start = account(s, &self.out, id, start, text, r.is_ok());
            self.now = start;
            r?;
            self.mark = self.out.len();
        }
        Ok(())
    }

    /// Run one of the statements of a message that has `all` of them.
    fn statement_of(&mut self, s: &mut Session, stmt: &Stmt, i: usize, all: usize) -> Step<()> {
        // SQL can name what was prepared by a message.
        if let Stmt::Deallocate(Some(name)) = stmt
            && self.statements.remove(name).is_some()
        {
            command_complete(&mut self.out, "DEALLOCATE");
            return Ok(());
        }
        // Messages of these go out at once: what came before them has to be there by then.
        if i > 0 && matches!(stmt, Stmt::Do(_) | Stmt::Call(_)) {
            self.send()?;
        }
        s.guarded(|s| s.between(stmt, all > 1))?;
        let r = s.guarded(|s| s.exec(stmt, Vec::new()));
        // The client learns that a statement worked when it can rely on it.
        let last = i + 1 == all;
        let r = if last && s.tx.active && s.tx.implicit { s.guarded(|s| s.end_implicit(true, r))? } else { r? };
        match r.tag.as_str() {
            "DISCARD ALL" | "DEALLOCATE ALL" => {
                self.statements.clear();
                self.portals.clear();
            }
            "ROLLBACK" => self.undone |= !s.tx.active,
            "SHUTDOWN" => {
                self.result(s, r, &[], true)?;
                self.ready(s)?;
                return Err(Stop::Gone);
            }
            _ => {}
        }
        self.result(s, r, &[], true)
    }

    fn parse(&mut self, s: &mut Session, n: usize) -> Step<()> {
        let mut b = Body { data: &self.input.have()[5..n] };
        let (name, sql) = (b.str()?.to_owned(), b.str()?.to_owned());
        let count = b.u16()?;
        let oids = (0..count).map(|_| b.u32()).collect::<Res<Vec<u32>>>()?;
        let mut all = s.guarded(|_| parser::parse(sql.as_bytes()))?;
        if all.len() > 1 {
            return Err(pg_err("42601", "cannot insert multiple commands into a prepared statement").into());
        }
        let stmt = all.pop().filter(|s| !matches!(s, Stmt::Empty));
        let plan = stmt.as_ref().and_then(|x| plans::compile(s, x, None));
        let needed = parser::count_params(sql.as_bytes())?;
        let known = oids.len() >= needed && oids.iter().all(|o| *o != 0);
        if !name.is_empty() && self.statements.contains_key(&name) {
            return Err(pg_err("42P05", format!("prepared statement \"{name}\" already exists")).into());
        }
        let mut p = Prepared {
            id: if stmt.is_some() { shape_id(sql.as_bytes()) } else { 0 },
            sql,
            needed,
            oids: RefCell::new(oids),
            looked_up: Once::new(known),
            stmt,
            plan: RefCell::new(plan),
            cols: None,
        };
        if let Some(plan) = &*p.plan.borrow() {
            p.cols = plan.columns().map(<[OutCol]>::to_vec);
        } else if !s.tx.failed {
            look_up(s, &p);
            if let Some(x) = &p.stmt {
                p.cols = s.guarded(|s| s.describe(x, p.oids.borrow().clone()))?;
            }
        }
        self.statements.insert(name, Rc::new(p));
        signal(&mut self.out, b'1');
        Ok(())
    }

    fn statement(&self, name: &str) -> Res<Rc<Prepared>> {
        match self.statements.get(name) {
            Some(p) => Ok(Rc::clone(p)),
            None => fail!("26000", "prepared statement \"{name}\" does not exist"),
        }
    }

    fn bind(&mut self, s: &mut Session, n: usize) -> Step<()> {
        let mut b = Body { data: &self.input.have()[5..n] };
        let (portal, name) = (b.str()?.to_owned(), b.str()?);
        let stmt = self.statement(name)?;
        let formats = b.formats()?;
        let count = usize::from(b.u16()?);
        if count < stmt.needed || count > stmt.needed.max(stmt.oids.borrow().len()) {
            let m = format!(
                "bind message supplies {count} parameters, but prepared statement \"{name}\" requires {}",
                stmt.needed
            );
            return Err(pg_err("08P01", m).into());
        }
        if formats.len() > 1 && formats.len() != count {
            return Err(pg_err("08P01", "bind message has incorrect format code count").into());
        }
        // '123' for a text column is not a number. A plan knows its column anyway, except for binary values.
        if count > 0 && (stmt.plan.borrow().is_none() || formats.contains(&1)) {
            look_up(s, &stmt);
        }
        let mut params = Vec::with_capacity(count);
        {
            let oids = stmt.oids.borrow();
            for i in 0..count {
                let len = b.u32()? as i32;
                params.push(match usize::try_from(len) {
                    Ok(len) => params::decode(b.take(len)?, is_binary(&formats, i), oids.get(i).copied().unwrap_or(0))?,
                    Err(_) if len == -1 => Value::Null,
                    Err(_) => return Err(pg_err("08P01", "invalid parameter length").into()),
                });
            }
        }
        let formats = b.formats()?;
        if !portal.is_empty() && self.portals.contains_key(&portal) {
            return Err(pg_err("42P03", format!("portal \"{portal}\" already exists")).into());
        }
        self.portals.insert(portal, Portal { stmt, params, formats, open: None });
        signal(&mut self.out, b'2');
        Ok(())
    }

    fn describe(&mut self, s: &mut Session, n: usize) -> Step<()> {
        let mut b = Body { data: &self.input.have()[5..n] };
        let kind = b.take(1)?[0];
        let name = b.str()?;
        let (stmt, formats) = match kind {
            b'S' => {
                let p = self.statement(name)?;
                look_up(s, &p);
                message(&mut self.out, b't', |o| {
                    let oids = p.oids.borrow();
                    o.extend_from_slice(&(p.needed.max(oids.len()) as u16).to_be_bytes());
                    for i in 0..p.needed.max(oids.len()) {
                        let oid = oids.get(i).copied().filter(|o| *o != 0).unwrap_or(25);
                        o.extend_from_slice(&oid.to_be_bytes());
                    }
                });
                (p, Vec::new())
            }
            b'P' => match self.portals.get(name) {
                Some(p) => (Rc::clone(&p.stmt), p.formats.clone()),
                // A cursor of SQL is a portal as well.
                None if let Some(c) = s.cursors.get(name) => {
                    encode::row_description(&mut self.out, &c.cols, &[]);
                    return Ok(());
                }
                None => return Err(pg_err("34000", format!("portal \"{name}\" does not exist")).into()),
            },
            _ => return Err(pg_err("08P01", "invalid Describe target").into()),
        };
        match &stmt.cols {
            Some(cols) => encode::row_description(&mut self.out, cols, &formats),
            None => signal(&mut self.out, b'n'),
        }
        Ok(())
    }

    /// Is Sync the next message? Then the statement before it stands alone.
    fn is_last(&self, n: usize) -> bool {
        self.input.have().get(n) == Some(&b'S')
    }

    fn execute(&mut self, s: &mut Session, n: usize) -> Step<()> {
        let mut b = Body { data: &self.input.have()[5..n] };
        let (name, most) = (b.str()?.to_owned(), b.u32()? as usize);
        let most = if most == 0 { usize::MAX } else { most };
        let Some(mut portal) = self.portals.remove(&name) else {
            return Err(pg_err("34000", format!("portal \"{name}\" does not exist")).into());
        };
        let alone = self.is_last(n);
        self.take(n);
        let r = self.run_portal(s, &mut portal, most, alone);
        self.now = account(s, &self.out, portal.stmt.id, self.now, portal.stmt.sql.as_bytes(), r.is_ok());
        self.portals.insert(name, portal);
        r
    }

    fn run_portal(&mut self, s: &mut Session, p: &mut Portal, most: usize, alone: bool) -> Step<()> {
        if p.open.is_some() {
            return Ok(self.some_rows(p, most)?);
        }
        let stmt = Rc::clone(&p.stmt);
        let Some(x) = &stmt.stmt else {
            signal(&mut self.out, b'I');
            return Ok(());
        };
        // Everything up to the next Sync is one transaction, unless there is only one statement.
        if !alone && !s.tx.active && (x.is_ddl() || matches!(x, Stmt::Insert(_) | Stmt::Change(_) | Stmt::With { .. }))
        {
            s.begin_implicit()?;
        }
        if let Stmt::Deallocate(Some(name)) = x
            && self.statements.remove(name).is_some()
        {
            command_complete(&mut self.out, "DEALLOCATE");
            return Ok(());
        }
        s.guarded(|s| s.between(x, false))?;
        if most == usize::MAX {
            let old = stmt.plan.borrow().as_ref().is_some_and(|p| !p.is_valid(&s.db) || !p.is_for(s));
            if old {
                let new = plans::compile(s, x, None);
                *stmt.plan.borrow_mut() = new;
            }
            let plan = stmt.plan.borrow();
            // The client has been told the types of the columns.
            let same = |a: &Plan| match (a.columns(), &stmt.cols) {
                (Some(a), Some(b)) => a.iter().map(|c| c.oid).eq(b.iter().map(|c| c.oid)),
                (None, None) => true,
                _ => false,
            };
            if let Some(plan) = plan.as_ref().filter(|a| same(a)) {
                let out = &mut self.out;
                if s.guarded(|s| plan.run(s, &p.params, &p.formats, false, out))? {
                    return Ok(());
                }
            }
        }
        let mut r = s.guarded(|s| s.exec(x, p.params.clone()))?;
        match &stmt.cols {
            // The client decodes by the types that it was told.
            Some(cols) if cols.len() == r.cols.len() => r.cols.clone_from(cols),
            None if r.cols.is_empty() => {}
            _ => return Err(pg_err("0A000", "cached plan must not change result type").into()),
        }
        if matches!(r.tag.as_str(), "DISCARD ALL" | "DEALLOCATE ALL") {
            self.statements.clear();
        }
        self.undone |= r.tag == "ROLLBACK" && !s.tx.active;
        if most < usize::MAX && !r.cols.is_empty() {
            let formats = &p.formats;
            let r = s.guarded(|s| {
                r.show_names(s, formats);
                Ok(r)
            })?;
            p.open = Some((r, 0));
            return Ok(self.some_rows(p, most)?);
        }
        let formats = std::mem::take(&mut p.formats);
        let done = self.result(s, r, &formats, false);
        p.formats = formats;
        done
    }

    /// The next rows of a portal.
    fn some_rows(&mut self, p: &mut Portal, most: usize) -> io::Result<()> {
        let Some((r, sent)) = &mut p.open else { return Ok(()) };
        let end = r.rows.len().min(sent.saturating_add(most));
        let rows: Vec<Row> = r.rows[*sent..end].iter_mut().map(std::mem::take).collect();
        let n = rows.len();
        *sent = end;
        let cols = r.cols.clone();
        self.rows(rows, &cols, &p.formats)?;
        if n == most {
            signal(&mut self.out, b's')
        } else {
            command_complete(&mut self.out, &format!("SELECT {n}"))
        }
        Ok(())
    }

    fn close_one(&mut self, s: &mut Session, n: usize) -> Step<()> {
        let mut b = Body { data: &self.input.have()[5..n] };
        let (kind, name) = (b.take(1)?[0], b.str()?.to_owned());
        if kind == b'S' {
            drop(self.statements.remove(&name))
        } else if self.portals.remove(&name).is_none() {
            s.cursors.remove(&name);
        }
        signal(&mut self.out, b'3');
        Ok(())
    }

    /// Handle a message. What it leaves of the input is skipped afterwards.
    fn handle(&mut self, s: &mut Session, own: &mut OwnPlans, tag: u8, n: usize) -> Step<()> {
        match tag {
            b'Q' => self.query(s, own, n),
            b'P' => self.parse(s, n),
            b'B' => self.bind(s, n),
            b'D' => self.describe(s, n),
            b'E' => self.execute(s, n),
            b'C' => self.close_one(s, n),
            b'H' => Ok(self.send()?),
            // The client may send the end of a COPY that has failed already.
            b'd' | b'c' | b'f' => Ok(()),
            _ => Err(pg_err("08P01", format!("unsupported frontend message {:?}", char::from(tag))).into()),
        }
    }
}

// ---- servers that follow this one

/// So much of the WAL goes into a message.
const WAL_PIECE: u64 = 4 << 20;
const BASE_PIECE: usize = 1 << 20;
/// A sign of life goes out after this time without anything else, and without an answer for so long it is over.
const BEAT: Duration = Duration::from_millis(900);
const SILENCE: Duration = Duration::from_secs(60);

/// Keeps the versions of rows that queries on another server still need.
struct Pins {
    tm: Arc<crate::txn::TxManager>,
    slot: crate::txn::Slot,
    /// Positions in the WAL, the snapshot that has everything before them at most, and when that was.
    marks: VecDeque<(u64, u64, i64)>,
}

impl Pins {
    fn new(db: &Database) -> Pins {
        let slot = db.tm.claim_slot();
        db.tm.pin(slot);
        Pins { tm: Arc::clone(&db.tm), slot, marks: VecDeque::new() }
    }

    /// What is visible now is in the WAL before its end.
    fn mark(&mut self, db: &Database) {
        let (snap, now) = (db.tm.visible(), now_us());
        let at = db.wal.position();
        if self.marks.back().is_none_or(|m| m.0 < at && now - m.2 > 5000) {
            self.marks.push_back((at, snap, now));
            if self.marks.len() > 8192 {
                // A query over there takes very long: half of them are enough to go by.
                let mut n = 0;
                self.marks.retain(|_| {
                    n += 1;
                    n % 2 == 1
                });
            }
        }
    }

    /// The other server needs nothing older than what was visible at position `oldest`.
    fn release(&mut self, oldest: u64) {
        let mut newest = None;
        while self.marks.get(1).is_some_and(|m| m.0 <= oldest) {
            self.marks.pop_front();
        }
        if let Some(m) = self.marks.front().filter(|m| m.0 <= oldest) {
            newest = Some(m.1);
        }
        if let (Some(snap), Some(_)) = (newest, self.slot) {
            self.tm.pin_at(self.slot, snap);
        }
    }

    /// Age of the oldest change that is not visible there, in µs.
    fn behind(&self, applied: u64) -> i64 {
        self.marks.iter().find(|m| m.0 > applied).map_or(0, |m| (now_us() - m.2).max(0))
    }
}

impl Drop for Pins {
    fn drop(&mut self) {
        self.tm.unpin(self.slot);
        self.tm.release_slot(self.slot);
    }
}

/// The whole records at the beginning of a piece of the WAL.
fn whole(raw: &[u8]) -> usize {
    let mut at = 0;
    while let Some(n) = record_size(&raw[at..]).filter(|n| at + n <= raw.len()) {
        at += n;
    }
    at
}

impl Conn {
    /// A server wants to follow this one: send it a copy of everything if it needs one, and then the WAL as it is
    /// written, until one of the two ends. See `follow.rs` for the messages.
    fn feed(&mut self, s: &mut Session, text: &str) -> Step<()> {
        s.need_admin("FOLLOW")?;
        let db = s.db.main();
        let Some(want) = Request::parse(text) else {
            return Err(pg_err("42601", "this is not a request that this version understands").into());
        };
        if db.follow.is_active() {
            return Err(pg_err("55000", "this server follows another one itself").into());
        }
        if s.tx.active {
            return Err(pg_err("25001", "FOLLOW cannot run inside a transaction block").into());
        }
        let own = db.own_history()?;
        self.link.listen(true)?;
        // From here on the WAL that is needed stays.
        let at = if own.has(&want.id, want.at) { want.at } else { db.wal.position() };
        let f = db.wal.feeds.enter(Feed::new(s.pid, &s.user, &want.name, Arc::clone(&self.link), at));
        s.cell.set(Doing::Idle);
        let r = self.feed_all(&db, &f, &want, &own);
        let stays = !matches!(&r, Err(Stop::Sql(_)));
        db.wal.feeds.leave(&f, stays);
        let _ = self.link.listen(false);
        let why = match &r {
            Ok(()) => "this server ends".into(),
            Err(Stop::Gone) => "the connection has ended".into(),
            Err(Stop::Sql(e)) => e.message.clone(),
        };
        log_line(&format!("standby \"{}\" does not follow any more: {why}", f.name));
        r.and(Err(Stop::Gone))
    }

    fn frame(&mut self, kind: u8, parts: &[&[u8]]) {
        message(&mut self.out, b'd', |o| {
            o.push(kind);
            parts.iter().for_each(|p| o.extend_from_slice(p));
        });
    }

    fn feed_all(&mut self, db: &Arc<Database>, f: &Arc<Feed>, want: &Request, own: &History) -> Step<()> {
        // CopyBothResponse: text, no columns.
        message(&mut self.out, b'W', |o| o.extend_from_slice(&[0; 3]));
        self.frame(b'I', &[own.to_text().as_bytes()]);
        let mut pins = Pins::new(db);
        let mut sent = want.at;
        if want.fits(db, own)? {
            log_line(&format!("standby \"{}\" follows from position {sent} on", f.name));
        } else {
            f.base.store(true, Release);
            log_line(&format!("standby \"{}\" gets a copy of everything", f.name));
            sent = self.feed_base(db, f)?;
            log_line(&format!("standby \"{}\" has its copy and follows from position {sent} on", f.name));
            f.base.store(false, Release);
        }
        let mut last = Instant::now();
        f.replied.store(now_us(), Release);
        loop {
            // In this order: once the server ends, nothing more is written.
            let ending = db.wal.feeds.is_ending();
            let end = db.wal.written();
            while sent < end {
                pins.mark(db);
                let mut most = WAL_PIECE;
                let raw = loop {
                    let mut raw = db.wal.read(sent, end.min(sent + most))?;
                    let n = whole(&raw);
                    if n > 0 {
                        raw.truncate(n);
                        break raw;
                    }
                    if raw.is_empty() || sent + most >= end {
                        return Err(pg_err("58030", "the WAL is not there any more").into());
                    }
                    // A single record can be longer.
                    most *= 4;
                };
                self.frame(b'W', &[&now_us().to_be_bytes(), &end.to_be_bytes(), &raw]);
                self.send()?;
                last = Instant::now();
                sent += raw.len() as u64;
                f.sent.store(sent, Release);
                while self.input.have().len() >= 5 && self.feed_answer(db, f, &mut pins)? {}
            }
            if ending {
                self.frame(b'E', &[]);
                self.send()?;
                // It confirms that it has everything, or it takes too long.
                let begin = Instant::now();
                while f.stored.load(Acquire) < end && begin.elapsed() < Duration::from_secs(5) {
                    self.feed_answer(db, f, &mut pins)?;
                }
                return Ok(());
            }
            if last.elapsed() > BEAT {
                self.frame(b'H', &[&now_us().to_be_bytes(), &end.to_be_bytes()]);
                self.send()?;
                last = Instant::now();
            }
            if now_us() - f.replied.load(Acquire) > SILENCE.as_micros() as i64 {
                // The WAL is kept for it as if the connection had ended.
                return Err(Stop::Gone);
            }
            self.feed_answer(db, f, &mut pins)?;
        }
    }

    /// Send a copy of everything. Returns the position in the WAL from which on it has to go on.
    fn feed_base(&mut self, db: &Arc<Database>, f: &Feed) -> Step<u64> {
        let p = db.picture_now(true)?;
        f.stored.store(p.lsn, Release);
        self.frame(b'B', &[&p.lsn.to_be_bytes()]);
        let size = p.write(&mut |part| {
            for x in part.chunks(BASE_PIECE) {
                self.frame(b'C', &[x]);
                self.send()?;
            }
            if db.is_stopping() { Err(io::Error::other("the server ends")) } else { Ok(()) }
        })?;
        self.frame(b'D', &[&size.to_be_bytes()]);
        self.send()?;
        for to in [&f.sent, &f.applied] {
            to.store(p.lsn, Release);
        }
        Ok(p.lsn)
    }

    /// Wait for the next answer of the other server. False: there is something else to do.
    fn feed_answer(&mut self, db: &Database, f: &Feed, pins: &mut Pins) -> Step<bool> {
        for want in [5, 0] {
            let want = if want == 5 { 5 } else { read_u32_be(self.input.have(), 1) as usize + 1 };
            if want > 64 {
                return Err(Stop::Gone);
            }
            let more = self.input.fill(&mut self.stream.borrow_mut(), want);
            match more {
                Ok(true) => {}
                Ok(false) => return Err(Stop::Gone),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(e) => return Err(e.into()),
            }
        }
        let head = self.input.have();
        let n = read_u32_be(head, 1) as usize + 1;
        if head[0] == b'd' && n == 30 && head[5] == b'R' {
            let [stored, applied, oldest] = [6, 14, 22].map(|at| read_u64_be(head, at));
            f.applied.store(applied, Release);
            f.replied.store(now_us(), Release);
            f.behind.store(pins.behind(applied), Release);
            pins.release(oldest);
            db.wal.feeds.stored(f, stored, db.wal.written());
        } else if head[0] != b'd' {
            return Err(Stop::Gone);
        }
        self.input.skip(n);
        Ok(true)
    }
}

/// Find the types of parameters that the client left open.
fn look_up(s: &mut Session, p: &Prepared) {
    if p.looked_up.replace(true) || s.tx.failed {
        return;
    }
    let Some(stmt) = &p.stmt else { return };
    let found = s.guarded(|s| params::types(s, stmt)).unwrap_or_default();
    let mut oids = p.oids.borrow_mut();
    for (i, t) in found.into_iter().enumerate() {
        match oids.get_mut(i) {
            Some(o) if *o == 0 => *o = t,
            Some(_) => {}
            None => oids.push(t),
        }
    }
}

/// A statement is over: add it to the statistics if it worked, and to the log if it took long. `out` ends with the
/// message that says so. The text can hold anything that a client has sent: no line breaks.
fn account(s: &Session, out: &[u8], id: u64, start: Instant, sql: &[u8], worked: bool) -> Instant {
    let end = Instant::now();
    let took = end.saturating_duration_since(start);
    if worked && id != 0 && s.cell.count(id, took.as_nanos() as u64, encode::rows_told(out), || shape_text(sql)) {
        s.db.sessions.collect(&s.cell);
    }
    if s.db.options.log_slow.is_some_and(|most| took >= most) {
        let text = String::from_utf8_lossy(&sql[..sql.len().min(1000)]);
        let text: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
        log_line(&format!("slow statement, {} ms, pid {}, user {}: {text}", took.as_millis(), s.pid, s.user));
    }
    end
}

/// Serve a client until it leaves.
pub fn serve(db: &Arc<Database>, link: Link, pid: i32) {
    let link = Arc::new(link);
    let mut c = Conn {
        stream: Rc::new(RefCell::new(Stream::Plain(Socket::new(Arc::clone(&link))))),
        input: Input { buf: vec![0; 8192], from: 0, to: 0 },
        out: Vec::with_capacity(8192),
        statements: Map::default(),
        portals: Map::default(),
        skipping: false,
        mark: 0,
        taken: false,
        told: ((u64::MAX, 0), Vec::new()),
        undone: false,
        identity: None,
        link: Arc::clone(&link),
        now: Instant::now(),
        fresh: false,
    };
    let secret = random_bytes().map(i32::from_be_bytes).unwrap_or(0);
    let Some(cell) = db.sessions.open(pid, secret, Some(Arc::clone(&link)), db.options.max_connections + SPARE) else {
        encode::fatal(&mut c.out, &pg_err("53300", "sorry, too many clients already"));
        let _ = c.send();
        return;
    };
    crate::monitor::enter(Some(Arc::clone(&cell)));
    match start(&mut c, db, &cell, Some(&link), pid, secret) {
        Ok(mut s) => c.run(&mut s),
        Err(stop) => {
            let why = if let Stop::Sql(e) = stop { Some(e) } else { cell.ended_by() };
            if let Some(e) = why {
                if e.code == "28P01" {
                    log_line(&e.message);
                    // Slow down guessing.
                    std::thread::sleep(Duration::from_millis(500));
                }
                c.out.clear();
                encode::fatal(&mut c.out, &e);
                let _ = c.send();
            }
        }
    }
    c.stream.borrow_mut().close();
    db.sessions.close(pid);
}

impl Conn {
    fn run(&mut self, s: &mut Session) {
        let mut own = OwnPlans::default();
        loop {
            let Ok((tag, n)) = self.next(s) else {
                if let Some(e) = s.cell.ended_by() {
                    self.out.clear();
                    encode::fatal(&mut self.out, &e);
                    let _ = self.send();
                }
                return;
            };
            if tag == b'X' {
                return;
            }
            if s.db.is_stopping() {
                let e = pg_err("57P01", "terminating connection due to administrator command");
                encode::fatal(&mut self.out, &e);
                let _ = self.send();
                return;
            }
            if self.one(s, &mut own, tag, n).is_err() {
                return;
            }
        }
    }

    /// Handle one message, whatever comes of it.
    fn one(&mut self, s: &mut Session, own: &mut OwnPlans, tag: u8, n: usize) -> Step<()> {
        if tag == b'S' {
            self.input.skip(n);
            return self.sync(s);
        }
        if self.skipping {
            self.input.skip(n);
            return Ok(());
        }
        if matches!(tag, b'Q' | b'E') {
            s.cell.bump(Count::Statements);
            // The limit for the time of a statement begins again.
            if !std::mem::take(&mut self.fresh) {
                self.now = Instant::now();
                s.cell.set_at(Doing::Running, self.now);
            }
            let have = self.input.have();
            if tag == b'Q' {
                s.cell.note_query(&have[5..n - 1]);
            } else if let Ok(name) = (Body { data: &have[5..n] }).str()
                && let Some(p) = self.portals.get(name)
            {
                s.cell.note_query(p.stmt.sql.as_bytes());
            }
        }
        (self.mark, self.taken) = (self.out.len(), false);
        let r = self.handle(s, own, tag, n);
        self.take(n);
        match r {
            Err(Stop::Sql(e)) => {
                self.out.truncate(self.mark);
                self.failed(s, &e, tag)
            }
            Ok(()) if tag == b'Q' => Ok(self.ready(s)?),
            r => r,
        }
    }

    /// Tell the client about an error.
    fn failed(&mut self, s: &mut Session, e: &PgError, tag: u8) -> Step<()> {
        if s.tx.active && s.tx.implicit {
            s.rollback();
        }
        s.tx.failed = s.tx.active;
        self.undone = true;
        s.cell.bump(Count::Errors);
        encode::error(&mut self.out, e);
        if tag == b'Q' {
            return Ok(self.ready(s)?);
        }
        self.skipping = true;
        Ok(())
    }

    /// The end of a series of messages, and of the transaction that the server opened for it.
    fn sync(&mut self, s: &mut Session) -> Step<()> {
        self.skipping = false;
        if s.tx.active
            && s.tx.implicit
            && let Err(e) = s.guarded(Session::commit)
        {
            self.undone = true;
            s.cell.bump(Count::Errors);
            encode::error(&mut self.out, &e);
        }
        // Portals end with their transaction.
        if !s.tx.active {
            self.portals.clear();
        }
        Ok(self.ready(s)?)
    }
}
