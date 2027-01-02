//! A session: its transaction, its settings, and how it waits for others.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::atomic::Ordering::*;
use std::sync::{Arc, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::ast::Stmt;
use crate::database::Database;
use crate::define::sql_name;
use crate::error::{PgError, Res, pg_err};
use crate::exec::Notice;
use crate::fail;
use crate::hash::Map;
use crate::locks::{LockKey, Waiter, session_holder};
use crate::monitor::Cell;
use crate::names::{Names, OutCol};
use crate::notify::Inbox;
use crate::objects::{Object, Space};
use crate::schema::{IsolationLevel, TableSchema, plain_name, split_name};
use crate::settings;
use crate::shard::{LOCKED, View, slot_of};
use crate::sync::lock;
use crate::table::{GONE, SHARDS, Table, TableUse};
use crate::txn::{Savepoint, Slot, Touched, TouchedRange, TxState};
use crate::value::Row;
use crate::wal::{Op, push_record, seal_definitions};
use crate::zone::{self, Local, Order};

/// Microseconds since 1970.
pub fn now_us() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_micros() as i64)
}

/// What SET can change.
#[derive(Clone, Debug)]
pub struct Settings {
    /// A commit waits for the disk.
    pub sync_commit: bool,
    pub isolation: IsolationLevel,
    pub app_name: String,
    others: BTreeMap<String, String>,
    pub read_only: bool,
    pub lock_timeout: Option<Duration>,
    pub statement_timeout: Option<Duration>,
    pub idle_timeout: Option<Duration>,
    /// For a session without a transaction, and for a whole transaction.
    pub session_timeout: Option<Duration>,
    pub transaction_timeout: Option<Duration>,
    /// Schemas in which names without one are looked for, in their order. `$user` is the one with the name of the user,
    /// if it is there.
    pub path: Vec<String>,
    /// These are only `public` and perhaps the one of the user.
    plain_path: bool,
    /// Time zone and the like.
    pub times: Local,
    /// `session_replication_role = replica`: triggers and foreign keys do nothing.
    pub replica: bool,
}

impl Settings {
    pub fn new(sync_commit: bool) -> Settings {
        Settings {
            sync_commit,
            isolation: IsolationLevel::ReadCommitted,
            app_name: String::new(),
            others: BTreeMap::new(),
            read_only: false,
            lock_timeout: None,
            statement_timeout: None,
            idle_timeout: None,
            session_timeout: None,
            transaction_timeout: None,
            path: vec!["$user".into(), "public".into()],
            plain_path: true,
            times: Local::PLAIN,
            replica: false,
        }
    }

    /// Put a setting in place, or with `None` its value in `initial`.
    fn set(&mut self, key: &str, value: Option<&str>, initial: &Settings) {
        match (key, value) {
            ("synchronous_commit", Some(v)) => {
                self.sync_commit = !matches!(v.to_ascii_lowercase().as_str(), "off" | "false" | "0" | "no");
                // `local` and the others wait for the disk as well, but are shown by their names.
                self.others.insert(key.to_owned(), v.to_owned());
            }
            ("synchronous_commit", None) => {
                self.sync_commit = initial.sync_commit;
                match initial.others.get(key) {
                    Some(v) => self.others.insert(key.to_owned(), v.clone()),
                    None => self.others.remove(key),
                };
            }
            ("application_name", v) => v.unwrap_or(&initial.app_name).clone_into(&mut self.app_name),
            ("default_transaction_isolation", Some(v)) => self.isolation = isolation_named(v),
            ("default_transaction_isolation", None) => self.isolation = initial.isolation,
            (_, v) => match v.or(initial.others.get(key).map(String::as_str)) {
                Some(v) => drop(self.others.insert(key.to_owned(), v.to_owned())),
                None => drop(self.others.remove(key)),
            },
        }
        let limit = |k: &str| self.others.get(k).and_then(|v| duration(v)).filter(|d| !d.is_zero());
        self.lock_timeout = limit("lock_timeout");
        self.statement_timeout = limit("statement_timeout");
        self.idle_timeout = limit("idle_in_transaction_session_timeout");
        self.session_timeout = limit("idle_session_timeout");
        self.transaction_timeout = limit("transaction_timeout");
        self.read_only = self.others.get("default_transaction_read_only").is_some_and(|v| is_on(v));
        let own = self.others.get(key).map_or("", String::as_str);
        match key {
            "timezone" => self.times.zone = zone::of_setting(own).ok().and_then(|z| z.1),
            "intervalstyle" => self.times.iso_spans = own == "iso_8601",
            "session_replication_role" => self.replica = own.eq_ignore_ascii_case("replica"),
            "datestyle" => {
                self.times.order = match own.rsplit(' ').next() {
                    Some("DMY") => Order::Dmy,
                    Some("YMD") => Order::Ymd,
                    _ => Order::Mdy,
                }
            }
            _ => {}
        }
        if key == "search_path" {
            self.path = schemas(self.others.get("search_path").map_or("\"$user\", public", String::as_str));
            self.plain_path = match self.path.as_slice() {
                [only] => only == "public",
                [user, public] => user == "$user" && public == "public",
                _ => false,
            };
        }
    }
}

fn isolation_named(v: &str) -> IsolationLevel {
    let v = v.to_ascii_lowercase();
    if v.contains("repeatable") {
        IsolationLevel::RepeatableRead
    } else if v.contains("serial") {
        IsolationLevel::Serializable
    } else {
        IsolationLevel::ReadCommitted
    }
}

fn isolation_name(i: IsolationLevel) -> &'static str {
    match i {
        IsolationLevel::ReadCommitted => "read committed",
        IsolationLevel::RepeatableRead => "repeatable read",
        IsolationLevel::Serializable => "serializable",
    }
}

/// The schemas of a search path.
fn schemas(path: &str) -> Vec<String> {
    let one = |s: &str| {
        let s = s.trim_ascii();
        match s.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
            Some(s) => s.replace("\"\"", "\""),
            None => s.trim_matches('\'').to_ascii_lowercase(),
        }
    };
    let mut quoted = false;
    let parts = path.split(|c| {
        quoted ^= c == '"';
        c == ',' && !quoted
    });
    parts.map(one).filter(|s| !s.is_empty()).collect()
}

/// Between the names of a search path in a key. No SQL has this byte.
const PATH_MARK: u8 = 0xff;

/// A name inside: what is in `public` has no schema.
fn full_name(schema: &str, name: &str) -> String {
    if schema == "public" { name.to_owned() } else { format!("{schema}.{name}") }
}

fn is_on(v: &str) -> bool {
    matches!(v.to_ascii_lowercase().as_str(), "on" | "true" | "1" | "yes")
}

fn on_off(b: bool) -> &'static str {
    if b { "on" } else { "off" }
}

/// Milliseconds, or a number with a unit: `500`, `30s`, `5min`.
fn duration(v: &str) -> Option<Duration> {
    let v = v.trim_ascii().to_ascii_lowercase();
    let end = v.find(|c: char| !c.is_ascii_digit()).unwrap_or(v.len());
    let n: u64 = v[..end].parse().ok()?;
    let us = match v[end..].trim_ascii() {
        "us" => 1,
        "" | "ms" => 1000,
        "s" => 1_000_000,
        "min" => 60_000_000,
        "h" => 3_600_000_000,
        "d" => 86_400_000_000,
        _ => return None,
    };
    n.checked_mul(us).filter(|us| us / 1000 <= i32::MAX as u64).map(Duration::from_micros)
}

/// Settings with their values if nobody sets them, by name.
pub const SETTINGS: [(&str, &str); 51] = [
    ("application_name", ""),
    ("archive_mode", "off"),
    ("autovacuum", "on"),
    ("block_size", "8192"),
    ("bytea_output", "hex"),
    ("check_function_bodies", "on"),
    ("client_encoding", "UTF8"),
    ("client_min_messages", "notice"),
    ("datestyle", "ISO, MDY"),
    ("default_transaction_isolation", "read committed"),
    ("default_transaction_deferrable", "off"),
    ("default_transaction_read_only", "off"),
    ("enable_seqscan", "on"),
    ("extra_float_digits", "1"),
    ("fsync", "on"),
    ("gin_fuzzy_search_limit", "0"),
    ("idle_session_timeout", "0"),
    ("idle_in_transaction_session_timeout", "0"),
    ("integer_datetimes", "on"),
    ("in_hot_standby", "off"),
    ("intervalstyle", "postgres"),
    ("is_superuser", "on"),
    ("jit", "off"),
    ("lc_collate", "C.UTF-8"),
    ("lc_ctype", "C.UTF-8"),
    ("listen_addresses", "localhost"),
    ("lock_timeout", "0"),
    ("log_statement", "none"),
    ("maintenance_work_mem", "64MB"),
    ("max_connections", "1024"),
    ("max_identifier_length", "63"),
    ("max_index_keys", "32"),
    ("port", "5433"),
    ("row_security", "on"),
    ("search_path", "\"$user\", public"),
    ("server_encoding", "UTF8"),
    ("server_version", "17.2"),
    ("server_version_num", "170002"),
    ("session_replication_role", "origin"),
    ("shared_buffers", "128MB"),
    ("ssl", "off"),
    ("standard_conforming_strings", "on"),
    ("statement_timeout", "0"),
    ("synchronous_commit", "on"),
    ("timezone", "UTC"),
    ("transaction_isolation", "read committed"),
    ("transaction_read_only", "off"),
    ("transaction_timeout", "0"),
    ("wal_level", "replica"),
    ("work_mem", "4MB"),
    ("xmlbinary", "base64"),
];

/// Rows of a WITH query, for everything inside of the statement that defines it.
#[derive(Clone, Debug)]
pub struct Cte {
    pub name: String,
    pub names: Names,
    pub rows: Arc<Vec<Row>>,
}

/// A statement of PREPARE.
pub struct PreparedSql {
    pub types: Vec<u32>,
    pub stmt: Arc<Stmt>,
}

/// A cursor: all rows of its query, and where it is.
pub struct Cursor {
    pub cols: Vec<OutCol>,
    pub rows: Vec<Row>,
    /// Rows in front of it; the current row is the last of them.
    pub at: usize,
    /// It stays after the transaction.
    pub hold: bool,
    /// Savepoints that were open when it was declared.
    pub depth: usize,
}

/// Takes messages for the client.
pub type Ear = Box<dyn FnMut(&Notice)>;

pub struct Session {
    /// The definitions: those of everybody, or a copy as long as the transaction has changed some.
    pub db: Arc<Database>,
    pub cell: Arc<Cell>,
    pub pid: i32,
    pub user: String,
    pub database: String,
    /// Rights of the user: see `Options::admins` and `Options::readers`.
    pub admin: bool,
    pub reader: bool,
    /// The session belongs to a connection, not to the command line.
    pub remote: bool,
    pub tx: TxState,
    pub settings: Settings,
    /// Changes whenever the settings do.
    pub settings_version: u64,
    /// What RESET goes back to.
    pub initial: Settings,
    /// Settings before the open transaction changed the first one, and those it set with SET LOCAL.
    before: Option<Box<Settings>>,
    local: Vec<String>,
    slot: Slot,
    /// Snapshot of the statement, or above READ COMMITTED of the whole transaction.
    snap: u64,
    pinned: bool,
    /// Newest commit that this session built on and that new snapshots may not include yet.
    depends: u64,
    /// The session is inside of the write gate: see [`crate::txn::TxManager::enter_write`].
    gated: bool,
    /// Nothing was read under the snapshot of this statement yet, so it can still be replaced.
    pub fresh: bool,
    /// WITH queries in scope, the innermost last.
    pub ctes: Vec<Cte>,
    /// Results of subqueries of the running statement.
    pub memo: crate::select::Memo,
    waiter: Waiter,
    /// The transaction holds advisory locks, and the session does.
    holds_locks: bool,
    session_locks: bool,
    pub prepared: Map<String, Arc<PreparedSql>>,
    pub cursors: Map<String, Cursor>,
    /// The last numbers that this session got, by table or sequence; the newest is the last one.
    drawn: Vec<(u32, i64)>,
    /// The session has made temporary tables.
    pub has_temps: bool,
    /// Temporary tables that are emptied or dropped with every commit.
    pub on_commit: Vec<(String, bool)>,
    /// Messages of other sessions.
    pub inbox: Option<Arc<Inbox>>,
    /// Foreign keys that are at work inside of each other.
    pub nested: u32,
    /// Functions that are running inside of each other, and triggers among them.
    pub depth: u32,
    pub triggers: u32,
    /// What is known about functions in PL/pgSQL from earlier calls.
    pub bodies: Map<u32, crate::interpret::Known>,
    /// Takes messages of functions for the client while they still run. Without it they wait in `notices` for the end
    /// of the statement.
    pub ear: Option<Ear>,
    pub notices: Vec<Notice>,
    /// Cursors that got a name by themselves so far.
    pub portals: u32,
    /// The next procedure may end the transaction.
    pub may_commit: bool,
    /// The rows that a statement has changed, under the names that a trigger gives them.
    pub transitions: Vec<Cte>,
    /// Tables whose changes by this transaction the running statement does not see: those of its own WITH queries.
    pub blind: Vec<u32>,
    /// Changed rows and ranges of the transaction when the statement began.
    pub began: (usize, usize),
    /// Tables that were used last, as long as the schema is the same.
    known: (u64, Vec<Arc<Table>>),
    /// Twice the version of the definitions for which it is known whether there is a schema with the name of the user,
    /// plus that.
    own_schema: std::cell::Cell<u64>,
}

impl Session {
    pub fn new(db: Arc<Database>, cell: Arc<Cell>, pid: i32, settings: Settings) -> Session {
        let slot = db.tm.claim_slot();
        cell.note_slot(slot);
        Session {
            user: "postgres".into(),
            database: db.name.clone(),
            db,
            cell,
            pid,
            admin: true,
            reader: false,
            remote: false,
            tx: TxState::default(),
            initial: settings.clone(),
            settings_version: 0,
            settings,
            before: None,
            local: Vec::new(),
            slot,
            snap: 0,
            pinned: false,
            depends: 0,
            gated: false,
            fresh: false,
            ctes: Vec::new(),
            memo: Default::default(),
            waiter: Waiter::default(),
            holds_locks: false,
            session_locks: false,
            prepared: Map::default(),
            cursors: Map::default(),
            drawn: Vec::new(),
            has_temps: false,
            on_commit: Vec::new(),
            inbox: None,
            nested: 0,
            depth: 0,
            triggers: 0,
            bodies: Map::default(),
            ear: None,
            notices: Vec::new(),
            portals: 0,
            may_commit: false,
            transitions: Vec::new(),
            blind: Vec::new(),
            began: (0, 0),
            known: (0, Vec::new()),
            own_schema: std::cell::Cell::new(0),
        }
    }

    // ---- tables

    /// Name of a temporary table of this session inside.
    fn temp_name(&self, name: &str) -> String {
        format!("pg_temp_{}.{name}", self.pid)
    }

    /// What is meant by the name of a table, view or sequence: temporary ones come first, then the search path.
    pub fn inside<'a>(&self, name: &'a str) -> Cow<'a, str> {
        if let Some((schema, rest)) = name.split_once('.') {
            return match schema {
                "pg_temp" => self.temp_name(rest).into(),
                "public" => rest.into(),
                _ => name.into(),
            };
        }
        let mut temp = self.has_temps.then(|| self.temp_name(name)).filter(|t| self.db.is_taken(t));
        if temp.is_some() && !self.settings.path.iter().any(|p| p == "pg_temp") {
            return temp.unwrap_or_default().into();
        }
        if temp.is_none() && self.has_plain_path() {
            return name.into();
        }
        let mut in_public = false;
        for schema in self.places() {
            match schema {
                "pg_temp" => {
                    if let Some(t) = temp.take() {
                        return t.into();
                    }
                }
                "public" if self.db.is_taken(name) => return name.into(),
                "public" => in_public = true,
                _ => {
                    let full = full_name(schema, name);
                    if self.db.is_taken(&full) {
                        return full.into();
                    }
                }
            }
        }
        // What is nowhere in the search path must not be found in `public` all the same.
        if in_public { name.into() } else { format!(".{name}").into() }
    }

    /// The schemas of the search path in their order, whether they are there or not.
    pub fn places(&self) -> impl Iterator<Item = &str> {
        self.settings.path.iter().map(|p| if p == "$user" { self.user.as_str() } else { p.as_str() })
    }

    /// Append the search path to the key of something that depends on it: nothing for the usual one. False: names can
    /// mean temporary tables, which are not for everybody.
    #[inline]
    pub fn path_key(&self, out: &mut Vec<u8>) -> bool {
        if !self.has_plain_path() {
            out.push(PATH_MARK);
            for p in self.places() {
                out.extend_from_slice(p.as_bytes());
                out.push(PATH_MARK);
            }
        }
        !self.has_temps
    }

    /// Does the session have the search path behind this key?
    #[inline]
    pub fn has_path(&self, key: &[u8]) -> bool {
        if self.has_plain_path() {
            return key.is_empty();
        }
        let Some(mut rest) = key.strip_prefix(&[PATH_MARK]) else { return false };
        for p in self.places() {
            let Some(r) = rest.strip_prefix(p.as_bytes()).and_then(|r| r.strip_prefix(&[PATH_MARK])) else {
                return false;
            };
            rest = r;
        }
        rest.is_empty()
    }

    /// The search path as a text, empty for the usual one.
    pub fn path_text(&self) -> String {
        if self.has_plain_path() { String::new() } else { format!("{};", self.places().collect::<Vec<_>>().join(",")) }
    }

    /// What a name without a schema stands for: the first name inside in the search path that is `there`.
    pub fn in_path(&self, name: &str, there: impl Fn(&str) -> bool) -> Option<String> {
        self.places().map(|p| full_name(p, name)).find(|n| there(n))
    }

    /// Is something found by its name alone, and nothing else in front of it? `there`: is there something like it?
    pub fn sees(&self, inside: &str, there: impl Fn(&str) -> bool) -> bool {
        let (schema, name) = split_name(inside);
        for p in self.places() {
            if p == schema {
                return true;
            }
            if there(&full_name(p, name)) {
                return false;
            }
        }
        false
    }

    /// The schema in which something new is made: the first of the search path that is there.
    pub fn current_schema(&self) -> Option<&str> {
        self.places().find(|p| *p != "pg_temp" && self.has_schema(p))
    }

    /// A type by the name that a statement has for it.
    pub fn type_named(&self, name: &str) -> Option<Arc<Object>> {
        let find = |n: &str| self.db.object(Space::Type, n);
        if name.contains('.') {
            return find(plain_name(name));
        }
        if self.has_plain_path() { find(name) } else { self.places().find_map(|p| find(&full_name(p, name))) }
    }

    /// The declaration of a type with the schema in which it was found, unless that is `public`.
    pub fn type_in_path<'a>(&self, decl: &'a str) -> Res<Cow<'a, str>> {
        if self.has_plain_path() {
            return Ok(decl.into());
        }
        let (base, array) = decl.strip_suffix("[]").map_or((decl, ""), |b| (b, "[]"));
        let name = crate::catalog::inside_name(base);
        if name.contains('.') {
            return Ok(decl.into());
        }
        match self.type_named(&name) {
            Some(o) if o.name.contains('.') => Ok(format!("{}{array}", sql_name(&o.name)).into()),
            Some(_) => Ok(decl.into()),
            None if self.db.object(Space::Type, &name).is_some() => {
                fail!("42704", "type \"{decl}\" does not exist")
            }
            None => Ok(decl.into()),
        }
    }

    /// The name inside of something new.
    pub fn new_name(&self, name: &str, temp: bool) -> Res<String> {
        let (schema, rest) = match name.split_once('.') {
            Some((s, r)) => (Some(s), r),
            None => (None, name),
        };
        if temp || schema == Some("pg_temp") {
            if schema.is_some_and(|s| s != "pg_temp") {
                fail!("42P16", "cannot create temporary relation in non-temporary schema");
            }
            return Ok(self.temp_name(rest));
        }
        let Some(schema) = schema.or_else(|| self.current_schema()) else {
            fail!("3F000", "no schema has been selected to create in");
        };
        if schema == "pg_catalog" {
            return Err(pg_err("42501", format!("permission denied to create \"pg_catalog.{rest}\""))
                .detail("System catalog modifications are currently disallowed."));
        }
        if schema == "public" {
            return Ok(rest.to_owned());
        }
        if !self.has_schema(schema) {
            fail!("3F000", "schema \"{schema}\" does not exist");
        }
        Ok(format!("{schema}.{rest}"))
    }

    pub fn has_schema(&self, schema: &str) -> bool {
        let prefix = format!("{schema}.");
        matches!(schema, "public" | "pg_catalog" | "information_schema")
            || self.db.object(crate::objects::Space::Schema, schema).is_some()
            // Databases of earlier versions have tables in schemas that nobody has made.
            || self.db.tables().iter().any(|t| t.schema().name.starts_with(&prefix))
    }

    pub fn table(&self, name: &str) -> Option<Arc<Table>> {
        self.db.table(&self.inside(name))
    }

    pub fn find_table(&self, name: &str) -> Res<Arc<Table>> {
        match self.table(name) {
            Some(t) => Ok(t),
            None => fail!("42P01", "relation \"{name}\" does not exist"),
        }
    }

    /// Use a table for reading.
    pub fn use_table(&self, name: &str) -> Res<TableUse> {
        self.find_table(name).map(|t| t.enter(false))
    }

    /// Use a table for changing rows. If a transaction has it for itself, wait for that.
    pub fn write_table(&mut self, name: &str) -> Res<TableUse> {
        let start = Instant::now();
        loop {
            let t = self.find_table(name)?;
            let used = t.enter(true);
            match t.holder() {
                0 => {}
                h if h == self.tx_id() => {}
                // It is already changed in this transaction: whoever wants the table waits for us.
                h if h != GONE && self.tx.tables.contains(&t.id) => {}
                GONE => {
                    drop(used);
                    self.db.refresh();
                    self.cell.check()?;
                    continue;
                }
                h => {
                    drop(used);
                    self.wait_for(h, start, || t.holder() == h)?;
                    self.db.refresh();
                    continue;
                }
            }
            if let Some(why) = &t.schema().broken {
                let table = crate::schema::short_name(name);
                return Err(pg_err("55000", format!("table \"{table}\" can only be read: {why}"))
                    .hint("Make again what is missing, or drop the constraint, column or index that needs it."));
            }
            if self.tx.active && !self.tx.tables.contains(&t.id) {
                self.tx.tables.push(t.id);
            }
            return Ok(used);
        }
    }

    /// Keep everybody else from changing rows of a table until the transaction ends.
    pub fn hold_table(&mut self, t: &Arc<Table>, wait: bool) -> Res<()> {
        let me = self.tx_id();
        let id = t.id;
        if self.tx.holds.iter().any(|h| h.table().id == id) {
            return Ok(());
        }
        let start = Instant::now();
        loop {
            self.cell.check()?;
            // In a copy of the definitions, it is the table of everybody that counts, as it is now.
            let Some(t) = self.db.main().table_by_id(id) else { return Ok(()) };
            let busy = match t.hold(me) {
                Err(GONE) => continue,
                Err(other) => other,
                Ok(hold) => {
                    let begin = Instant::now();
                    while hold.has_writers() && begin.elapsed() < Duration::from_millis(50) {
                        std::thread::yield_now();
                    }
                    let other = t.open_change(me).1.or(self.db.shares.in_table(t.id, me));
                    match other {
                        None if !hold.has_writers() => {
                            self.tx.holds.push(hold);
                            return Ok(());
                        }
                        // Let those go on who are in the middle of something.
                        None => 0,
                        Some(other) => other,
                    }
                }
            };
            if !wait {
                fail!("55P03", "could not obtain lock on relation \"{}\"", crate::schema::short_name(&t.schema().name));
            }
            if busy == 0 {
                std::thread::sleep(Duration::from_millis(1));
                self.check_lock_timeout(start)?;
                continue;
            }
            let (db, table) = (Arc::clone(&self.db), t.id);
            let held = || {
                t.holder() == busy || t.open_change(me).1 == Some(busy) || db.shares.in_table(table, me) == Some(busy)
            };
            self.wait_for(busy, start, held)?;
        }
    }

    /// Names without a schema mean the same as for every other session.
    #[inline]
    pub fn has_plain_names(&self) -> bool {
        !self.has_temps && self.has_plain_path()
    }

    /// Names without a schema are in `public`, apart from temporary tables.
    #[inline]
    fn has_plain_path(&self) -> bool {
        self.settings.plain_path && !self.has_own_schema()
    }

    /// Is there a schema with the name of the user? It comes before `public` in the usual search path.
    fn has_own_schema(&self) -> bool {
        let version = self.db.version();
        let known = self.own_schema.get();
        if known / 2 == version {
            return known % 2 == 1;
        }
        let any = self.db.object(Space::Schema, &self.user).is_some();
        self.own_schema.set(version * 2 + u64::from(any));
        any
    }

    // ---- definitions in a transaction

    /// From now on the transaction works with definitions of its own.
    pub fn fork(&mut self) {
        let shared = self.db.as_fork().is_none() || self.tx.savepoints.iter().any(|s| Arc::ptr_eq(&s.db, &self.db));
        if shared {
            self.db = self.db.fork(self.tx.id);
        }
        if let Some(f) = self.db.as_fork() {
            *lock(&f.mark) = (self.tx.touched.len(), self.tx.ranges.len());
        }
    }

    /// Changes of definitions since the last call go to the records of the transaction, behind the rows that were
    /// changed before them.
    pub fn note_definitions(&mut self) {
        self.tx.wal.append(&mut self.db.take_log());
    }

    /// A message for the client, if it wants to have it.
    pub fn tell(&mut self, n: Notice) {
        if !n.is_wanted(&self.setting("client_min_messages").unwrap_or_default()) {
            return;
        }
        match &mut self.ear {
            Some(ear) => ear(&n),
            None => self.notices.push(n),
        }
    }

    // ---- numbers of sequences

    /// The session got this number from a serial column or a sequence.
    #[inline]
    pub fn drew(&mut self, oid: u32, n: i64) {
        if let Some(last) = self.drawn.last_mut()
            && last.0 == oid
        {
            last.1 = n;
            return;
        }
        self.drawn.retain(|d| d.0 != oid);
        self.drawn.push((oid, n));
    }

    /// The last one, of any or of this sequence.
    pub fn last_drawn(&self, oid: Option<u32>) -> Option<i64> {
        match oid {
            None => self.drawn.last().map(|d| d.1),
            Some(oid) => self.drawn.iter().find(|d| d.0 == oid).map(|d| d.1),
        }
    }

    pub fn forget_drawn(&mut self) {
        self.drawn.clear();
    }

    /// A table by its number, as long as it exists.
    pub fn known_table(&mut self, id: u32) -> Option<Arc<Table>> {
        let version = self.db.version();
        if self.known.0 != version {
            self.known = (version, Vec::new());
        }
        if let Some(t) = self.known.1.iter().find(|t| t.id == id) {
            return Some(Arc::clone(t));
        }
        let t = self.db.table_by_id(id)?;
        if self.known.1.len() >= 16 {
            self.known.1.clear();
        }
        self.known.1.push(Arc::clone(&t));
        Some(t)
    }

    // ---- snapshots

    /// Take a snapshot for a statement. Statements inside of it share it: then this returns false.
    pub fn pin(&mut self) -> bool {
        if self.pinned {
            return false;
        }
        // A later statement must see everything that an earlier one of this session was based on.
        if self.depends != 0 {
            self.db.tm.wait_visible(self.depends);
            self.depends = 0;
        }
        self.snap = self.db.tm.pin(self.slot);
        self.pinned = true;
        true
    }

    /// A newer snapshot for a statement inside of another one, if `again` and the transaction allow that. The old one
    /// stays pinned, so that nothing is cleaned away that the statement around it still needs.
    pub fn look_again(&mut self, again: bool) -> u64 {
        let before = self.snap;
        if again && self.pinned && !(self.tx.active && self.tx.isolation != IsolationLevel::ReadCommitted) {
            if self.depends != 0 {
                self.db.tm.wait_visible(self.depends);
                self.depends = 0;
            }
            self.snap = self.db.tm.visible();
        }
        before
    }

    /// Back to the snapshot of the statement around it.
    pub fn go_back(&mut self, snap: u64) {
        self.snap = snap;
    }

    /// COMMIT or ROLLBACK in a procedure: another transaction begins at once.
    pub fn end_inside(&mut self, commits: bool) -> Res<()> {
        if commits {
            self.commit()?;
        } else {
            self.rollback();
        }
        self.drop_snapshot();
        self.begin(true);
        self.pin();
        Ok(())
    }

    /// The statement that took the snapshot is over.
    pub fn unpin(&mut self, own: bool) {
        if own && !(self.tx.active && self.tx.isolation != IsolationLevel::ReadCommitted) {
            self.drop_snapshot();
        }
    }

    fn drop_snapshot(&mut self) {
        if self.pinned {
            self.db.tm.unpin(self.slot);
            self.pinned = false;
        }
    }

    /// A new snapshot for a statement that has read nothing yet, and whether the transaction allows that.
    pub fn renew_snapshot(&mut self) -> bool {
        if !self.fresh || self.tx.isolation != IsolationLevel::ReadCommitted {
            return false;
        }
        self.drop_snapshot();
        self.pin();
        true
    }

    /// Number of the open transaction, or 0.
    #[inline]
    pub fn tx_id(&self) -> u64 {
        if self.tx.active { self.tx.id } else { 0 }
    }

    /// What the statement can see.
    #[inline]
    pub fn view(&self) -> View {
        View { tx: self.tx_id(), snap: self.snap }
    }

    /// What a query can see of a table.
    #[inline]
    pub fn view_of(&self, table: u32) -> View {
        let mut v = self.view();
        if !self.blind.is_empty() && self.blind.contains(&table) {
            v.tx = 0;
        }
        v
    }

    /// The statement builds on a version that was committed at `time`.
    #[inline]
    pub fn depend_on(&mut self, time: u64) {
        self.depends = self.depends.max(time);
    }

    // ---- writing

    /// Every statement that changes something asks here first.
    pub fn may_write(&self) -> Res<()> {
        if self.db.follow.is_active() {
            return Err(pg_err("25006", "cannot change data in a read-only transaction")
                .detail("This server follows another one."));
        }
        if self.reader {
            fail!("42501", "permission denied: user \"{}\" may only read", self.user);
        }
        if if self.tx.active { self.tx.read_only } else { self.settings.read_only } {
            fail!("25006", "cannot change data in a read-only transaction");
        }
        Ok(())
    }

    pub fn need_admin(&self, what: &str) -> Res<()> {
        if !self.admin {
            fail!("42501", "permission denied: {what} is for administrators");
        }
        Ok(())
    }

    /// Hold off checkpoints and changes of definitions while memory and WAL change together. Returns false if the
    /// session does that already.
    #[inline]
    pub fn gate(&mut self) -> bool {
        if self.gated {
            return false;
        }
        self.db.tm.enter_write(self.slot);
        self.gated = true;
        true
    }

    #[inline]
    pub fn ungate(&mut self, own: bool) {
        if own {
            self.db.tm.leave_write(self.slot);
            self.gated = false;
        }
    }

    /// Do something while the gate is closed for everybody else.
    pub fn alone<T>(&mut self, f: impl FnOnce(&mut Session) -> T) -> T {
        let db = Arc::clone(&self.db);
        let _closed = db.tm.close();
        self.gated = true;
        let r = f(self);
        self.gated = false;
        r
    }

    // ---- waiting

    fn check_lock_timeout(&self, since: Instant) -> Res<()> {
        if self.settings.lock_timeout.is_some_and(|most| since.elapsed() > most) {
            fail!("55P03", "canceling statement due to lock timeout");
        }
        Ok(())
    }

    /// Wait a moment for transaction `holder`, for as long as `held` is true. The gate is open meanwhile: otherwise the
    /// other one could never commit behind a waiting checkpoint.
    pub fn wait_for(&mut self, holder: u64, since: Instant, held: impl Fn() -> bool) -> Res<()> {
        self.cell.check()?;
        self.check_lock_timeout(since)?;
        // Most waits are over at once; only long ones can be a deadlock.
        if since.elapsed() > Duration::from_millis(2) {
            let db = Arc::clone(&self.db);
            // Somebody who has advisory locks of the session can be part of a circle without a transaction.
            if self.session_locks {
                db.locks.opened(self.pid, self.tx_id());
            }
            db.locks.wait(self.tx_id(), holder, &mut self.waiter)?;
        }
        let gated = self.gated;
        self.ungate(gated);
        self.db.tm.wait_end(holder, Duration::from_millis(3), held);
        if gated {
            self.gate();
        }
        Ok(())
    }

    /// Wait until another transaction is done with a row. `since` is for the whole wait; call it again if the row is
    /// still locked.
    pub fn wait_for_row(&mut self, t: &Table, si: usize, row: usize, since: &mut Option<Instant>) -> Res<()> {
        let start = *since.get_or_insert_with(Instant::now);
        let me = self.tx_id();
        let holder = || {
            let sh = t.shard(si);
            let (b, slot) = sh.locate(row)?;
            let b = &sh.blocks[b];
            (b.flags(slot) & LOCKED != 0 && b.owner(slot) != me).then(|| b.owner(slot))
        };
        let Some(tx) = holder() else { return self.cell.check() };
        self.wait_for(tx, start, || holder() == Some(tx))
    }

    /// Take an advisory lock until the transaction ends, or with `session` until the session gives it back. Without a
    /// transaction block, or if `wait` is false and another one has it, nothing is taken. Returns if it was free.
    pub fn take_lock(&mut self, key: LockKey, wait: bool, session: bool, share: bool) -> Res<bool> {
        let block = self.tx.active && (!self.tx.implicit || key == LockKey::Serial);
        let ours = [self.tx_id() as i64, session_holder(self.pid)];
        let (me, also) = if session { (ours[1], ours[0]) } else { (ours[0], ours[1]) };
        let start = Instant::now();
        loop {
            let holder = if !session && !block {
                match self.db.locks.holder(key, ours, share) {
                    None => return Ok(true),
                    Some(h) => h,
                }
            } else {
                match self.db.locks.take(key, me, also, share) {
                    Ok(()) => {
                        *(if session { &mut self.session_locks } else { &mut self.holds_locks }) = true;
                        return Ok(true);
                    }
                    Err(h) => h,
                }
            };
            if !wait {
                return Ok(false);
            }
            if key == LockKey::Serial && start.elapsed() > Duration::from_secs(60) {
                fail!("40001", "could not serialize access: another serializable transaction is still open");
            }
            let db = Arc::clone(&self.db);
            let behind = db.locks.transaction_of(holder);
            let held = || db.locks.holder(key, ours, share) == Some(holder);
            self.wait_for(behind, start, held)?;
        }
    }

    /// Give an advisory lock of the session back. False: it does not have it.
    pub fn give_lock_back(&mut self, key: LockKey, share: bool) -> bool {
        let hit = self.db.locks.give_back(key, session_holder(self.pid), share);
        self.db.tm.ended(0);
        hit
    }

    pub fn give_all_back(&mut self) {
        if std::mem::take(&mut self.session_locks) {
            self.db.locks.release(session_holder(self.pid));
            self.db.tm.ended(0);
        }
    }

    // ---- transactions

    /// Begin a transaction. `implicit`: it ends with the statement or message for which the server opened it.
    pub fn begin(&mut self, implicit: bool) {
        self.tx.reset();
        self.tx.active = true;
        self.tx.implicit = implicit;
        self.tx.id = self.db.tm.new_tx();
        self.tx.isolation = IsolationLevel::ReadCommitted;
        self.tx.read_only = false;
        self.tx.start_us = now_us();
        self.cell.note_transaction(self.tx.id, self.tx.start_us);
    }

    /// Set what BEGIN or SET TRANSACTION say.
    pub fn set_modes(&mut self, isolation: IsolationLevel, read_only: bool) -> Res<()> {
        // Nobody but the user can take the right to write away, and nothing gives it back.
        self.tx.read_only = read_only || self.reader;
        self.tx.isolation = isolation;
        if isolation == IsolationLevel::ReadCommitted {
            return Ok(());
        }
        // Serializable transactions that write take turns: then each sees everything that the ones before it did.
        if isolation == IsolationLevel::Serializable && !self.tx.read_only {
            self.take_lock(LockKey::Serial, true, false, false)?;
        }
        // The snapshot of this statement was taken before the wait.
        self.drop_snapshot();
        self.pin();
        Ok(())
    }

    /// A statement of its own runs in its own transaction, so that it applies completely or not at all. Returns false if
    /// there is a transaction already.
    pub fn begin_implicit(&mut self) -> Res<bool> {
        if self.tx.active {
            return Ok(false);
        }
        self.begin(true);
        if self.settings.isolation == IsolationLevel::Serializable
            && let Err(e) = self.set_modes(IsolationLevel::Serializable, self.settings.read_only)
        {
            self.rollback();
            return Err(e);
        }
        Ok(true)
    }

    /// The statement is over. Keeps its result unless the commit fails.
    pub fn end_implicit<T>(&mut self, own: bool, r: Res<T>) -> Res<T> {
        if !own {
            self.tx.failed |= r.is_err();
            return r;
        }
        match r {
            Ok(x) => self.commit().map(|()| x),
            Err(e) => {
                self.rollback();
                Err(e)
            }
        }
    }

    /// The database accepts no more changes.
    fn halted() -> PgError {
        pg_err(
            "58030",
            "could not write WAL; the change is not confirmed and the database accepts no more changes until it is \
             restarted",
        )
    }

    pub fn check_halted(&self) -> Res<()> {
        if self.db.tm.is_halted() {
            return Err(Self::halted());
        }
        if self.db.tm.is_stalled() {
            return Err(pg_err("53100", "could not write WAL: no space left on device").hint(
                "Reading goes on. Changes go on as soon as there is room in the data directory; no restart is needed.",
            ));
        }
        Ok(())
    }

    /// Make a commit as durable as requested and then visible. Its rows are not locked any more: whoever builds on it
    /// comes later in the WAL and becomes visible later.
    pub fn finish_commit(&self, time: u64, lsn: u64) -> Res<()> {
        let db = &self.db;
        let published = db.wal.settle(lsn, Some(self.settings.sync_commit), Some(time)).unwrap_or_else(|_| {
            db.tm.halt();
            false
        });
        let ok = !db.tm.is_halted() && if published { db.tm.wait_visible(time) } else { db.tm.publish(time) };
        if ok { Ok(()) } else { Err(Self::halted()) }
    }

    /// End the transaction and keep what it did. A failed one is rolled back.
    pub fn commit(&mut self) -> Res<()> {
        if !self.tx.active {
            return Ok(());
        }
        if self.tx.failed {
            self.rollback();
            return Ok(());
        }
        // What was put off until now can still fail.
        if (!self.tx.deferred.is_empty() || !self.on_commit.is_empty())
            && let Err(e) = crate::rules::before_commit(self)
        {
            self.rollback();
            return Err(e);
        }
        // Definitions are committed by one transaction after the other.
        let main = self.db.as_fork().map(|_| self.db.main());
        let turn = main.as_ref().map(|m| lock(&m.defining));
        if turn.is_some()
            && let Err(e) = self.db.verify()
        {
            drop(turn);
            self.rollback();
            return Err(e);
        }
        let id = self.tx.id;
        let (notes, listens) = (std::mem::take(&mut self.tx.notes), std::mem::take(&mut self.tx.listens));
        let r = self.commit_open(turn);
        self.tx_over(id, r.is_ok());
        if r.is_ok() {
            self.say(notes, listens);
        }
        r
    }

    /// The transaction is over: others hear of it, and LISTEN takes effect.
    fn say(&mut self, notes: Vec<(String, String)>, listens: Vec<(Option<String>, bool)>) {
        if let Some(inbox) = &self.inbox {
            listens.into_iter().for_each(|(channel, on)| self.db.notes.listen(inbox, channel, on));
        }
        if !notes.is_empty() {
            self.db.notes.send(self.pid, notes);
        }
    }

    /// Give up what the transaction has kept others from.
    fn let_go(&mut self) {
        let id = self.tx.id;
        for row in std::mem::take(&mut self.tx.shares) {
            self.db.shares.release(row, id);
        }
    }

    /// `turn`: see [`crate::database::Shared::defining`]. It is over as soon as everybody has the definitions.
    fn commit_open(&mut self, turn: Option<MutexGuard<()>>) -> Res<()> {
        let tx = &self.tx;
        let forked = self.db.as_fork().is_some();
        if tx.touched.is_empty() && tx.ranges.is_empty() && tx.wal.is_empty() && !tx.streamed && !forked {
            // What this transaction saw has to be confirmed before its client learns about it.
            let ok = self.depends == 0 || self.db.tm.wait_visible(self.depends);
            self.depends = 0;
            self.let_go();
            self.tx.reset();
            self.drop_snapshot();
            return if ok { Ok(()) } else { Err(Self::halted()) };
        }
        // No statement should get this far without the right to write; if one does, its changes end here.
        if let Err(e) = self.check_halted().and_then(|()| self.may_write()) {
            self.take_back();
            return Err(e);
        }
        let db = Arc::clone(&self.db);
        let own = self.gate();
        let id = self.tx.id;
        let mut lsn = 0;
        // From here on the transaction is committed: a panic must not leave it half done.
        let whole = NoPanic;
        if forked {
            db.places(&mut self.tx.wal);
        }
        if !self.tx.wal.is_empty() || self.tx.streamed {
            if forked {
                seal_definitions(&mut self.tx.wal, id, !self.tx.streamed);
            } else {
                push_record(&mut self.tx.wal, id, Op::Commit, |_| {});
            }
            lsn = db.wal.append(&mut self.tx.wal);
        }
        let time = db.tm.new_commit();
        for r in std::mem::take(&mut self.tx.ranges) {
            if let Some(t) = self.known_table(r.table) {
                let gone = t.shard_mut(r.shard).commit_range(r.block, r.from, r.count, id, time);
                t.count(-(gone as i64));
            }
        }
        let mut touched = std::mem::take(&mut self.tx.touched);
        if touched.len() > 256 {
            // Many rows: go through them shard by shard, and lock each once.
            touched.sort_by_key(|t| (t.table, t.shard));
        }
        let mut clean: Vec<(Arc<Table>, usize)> = Vec::new();
        for group in touched.chunk_by(|a, b| (a.table, a.shard) == (b.table, b.shard)) {
            let Some(t) = self.known_table(group[0].table) else { continue };
            let mut sh = t.shard_mut(group[0].shard);
            let gone = group.iter().filter(|r| sh.commit(r.row, id, time)).count();
            let gc = sh.needs_gc();
            drop(sh);
            t.count(-(gone as i64));
            if gc {
                clean.push((t, group[0].shard));
            }
        }
        if forked {
            let main = db.main();
            main.take_over(&db);
            self.db = main;
        }
        drop(turn);
        drop(whole);
        touched.clear();
        self.tx.touched = touched;
        self.end_streaming();
        self.let_go();
        self.tx.reset();
        self.depends = 0;
        self.ungate(own);
        self.drop_snapshot();
        db.tm.ended(id);
        self.finish_commit(time, lsn)?;
        for (t, si) in clean {
            db.clean_shard(&t, &t.schema(), si);
        }
        Ok(())
    }

    /// Rows of a bulk load are in the WAL ahead of their commit. That matters until the transaction ends.
    fn end_streaming(&mut self) {
        if std::mem::take(&mut self.tx.streamed) {
            self.db.tm.streaming.fetch_sub(1, SeqCst);
        }
    }

    /// Note that rows of the open transaction go to the WAL before its commit.
    pub fn begin_streaming(&mut self) {
        if !std::mem::replace(&mut self.tx.streamed, true) {
            self.db.tm.streaming.fetch_add(1, SeqCst);
        }
    }

    /// Take everything back.
    fn take_back(&mut self) {
        let own = self.gate();
        let main = self.db.main();
        self.undo_to(0, 0, &main);
        if self.tx.streamed {
            // Recovery finds out by itself. A server that follows this one learns that it can forget the rows.
            let mut end = Vec::new();
            push_record(&mut end, self.tx.id, Op::Abort, |_| {});
            self.db.wal.append(&mut end);
        }
        self.end_streaming();
        let id = self.tx.id;
        self.let_go();
        self.tx.reset();
        self.ungate(own);
        self.drop_snapshot();
        self.db.tm.ended(id);
    }

    /// End the transaction and take back what it did.
    pub fn rollback(&mut self) {
        if self.tx.active {
            let id = self.tx.id;
            self.take_back();
            self.tx_over(id, false);
        }
    }

    /// Release the locks. Whoever waits for one sees what this transaction wrote.
    fn tx_over(&mut self, id: u64, committed: bool) {
        self.cell.note_transaction(0, 0);
        self.db.locks.forget(id, &mut self.waiter);
        if std::mem::take(&mut self.holds_locks) {
            self.db.locks.release(id as i64);
            self.db.tm.ended(id);
        }
        if self.session_locks {
            self.db.locks.opened(self.pid, 0);
        }
        self.db.release_names(id);
        if !self.cursors.is_empty() {
            self.cursors.retain(|_, c| c.hold && committed || c.hold && c.depth == usize::MAX);
            // A cursor that has survived its transaction does not depend on any later one.
            self.cursors.values_mut().for_each(|c| c.depth = usize::MAX);
        }
        // SET LOCAL ends with the transaction, and after a rollback so does every other SET in it.
        if let Some(before) = self.before.take() {
            let now = std::mem::replace(&mut self.settings, *before);
            if committed {
                let before = std::mem::replace(&mut self.settings, now);
                for k in std::mem::take(&mut self.local) {
                    let old = before.value(&k);
                    self.settings.set(&k, old.as_deref(), &Settings::new(self.initial.sync_commit));
                }
            }
            self.local.clear();
            self.apply_limits();
        }
    }

    /// Take back the changes behind these marks: of a failed statement, or back to a savepoint. `db` are the definitions
    /// at that point; whatever is only in later copies of them is gone with these.
    pub fn undo_to(&mut self, touched: usize, ranges: usize, db: &Arc<Database>) {
        let mut copies = Vec::new();
        while !Arc::ptr_eq(&self.db, db) {
            let Some(parent) = self.db.as_fork().map(|f| Arc::clone(&f.parent)) else { break };
            copies.push(std::mem::replace(&mut self.db, parent));
        }
        let only_copied = |table: u32, at: usize, range: bool| {
            copies.iter().filter_map(|c| c.as_fork()).any(|f| f.has_own(table, at, range))
        };
        let id = self.tx.id;
        let mut worn: Vec<(u32, usize)> = Vec::new();
        // Single changes first, the newest first. A row that was changed before the mark keeps that change.
        let rows = self.tx.touched.split_off(touched.min(self.tx.touched.len()));
        for (i, r) in rows.into_iter().enumerate().rev() {
            if only_copied(r.table, touched + i, false) {
                continue;
            }
            if let Some(t) = self.known_table(r.table) {
                let gone = t.shard_mut(r.shard).rollback(&t.schema(), r.row, id, r.before);
                t.count(-i64::from(gone));
                if worn.last() != Some(&(r.table, r.shard)) {
                    worn.push((r.table, r.shard));
                }
            }
        }
        let all = self.tx.ranges.split_off(ranges.min(self.tx.ranges.len()));
        for (i, r) in all.into_iter().enumerate().rev() {
            if only_copied(r.table, ranges + i, true) {
                continue;
            }
            if let Some(t) = self.known_table(r.table) {
                let schema = t.schema();
                let mut sh = t.shard_mut(r.shard);
                let mut back = |slot: &usize| sh.rollback_bulk(&schema, crate::shard::local_row(r.block, *slot), id);
                let gone = (r.from..r.from + r.count).filter(|s| back(s)).count();
                drop(sh);
                t.count(-(gone as i64));
                worn.push((r.table, r.shard));
            }
        }
        // What was taken back can stand in the way of everybody who looks for rows by their bounds.
        worn.sort_unstable();
        worn.dedup();
        for (table, si) in worn {
            if let Some(t) = self.known_table(table)
                && t.shard(si).needs_gc()
            {
                self.db.clean_shard(&t, &t.schema(), si);
            }
        }
    }

    pub fn touch(&mut self, t: &Table, shard: usize, row: usize, before: usize) {
        self.tx.touched.push(Touched { table: t.id, shard, row, before });
    }

    pub fn touch_range(&mut self, r: TouchedRange) {
        self.tx.ranges.push(r);
    }

    pub fn savepoint(&mut self, name: &str) {
        let tx = &self.tx;
        let point = Savepoint {
            name: name.to_owned(),
            db: Arc::clone(&self.db),
            touched: tx.touched.len(),
            ranges: tx.ranges.len(),
            wal: tx.wal.len(),
            deferred: tx.deferred.len(),
            notes: tx.notes.len(),
        };
        self.tx.savepoints.push(point);
    }

    fn find_savepoint(&self, name: &str) -> Res<usize> {
        match self.tx.savepoints.iter().rposition(|s| s.name == name) {
            Some(i) => Ok(i),
            None => fail!("3B001", "savepoint \"{name}\" does not exist"),
        }
    }

    pub fn rollback_to(&mut self, name: &str) -> Res<()> {
        let i = self.find_savepoint(name)?;
        let s = self.tx.savepoints[i].clone();
        let own = self.gate();
        self.undo_to(s.touched, s.ranges, &s.db);
        self.ungate(own);
        self.tx.wal.truncate(s.wal);
        self.tx.deferred.truncate(s.deferred);
        self.tx.notes.truncate(s.notes);
        self.cursors.retain(|_, c| c.depth <= i || c.depth == usize::MAX);
        self.tx.savepoints.truncate(i + 1);
        self.tx.failed = false;
        Ok(())
    }

    pub fn release_savepoint(&mut self, name: &str) -> Res<()> {
        let i = self.find_savepoint(name)?;
        self.tx.savepoints.truncate(i);
        Ok(())
    }

    /// Something panicked in the middle of a statement: bring the session back to a state in which the next one can run.
    pub fn recover(&mut self) {
        let gated = self.gated;
        self.ungate(gated);
        self.ctes.clear();
        self.blind.clear();
        self.memo = Default::default();
        self.fresh = false;
        (self.depth, self.triggers, self.nested, self.may_commit) = (0, 0, 0, false);
        self.transitions.clear();
        if self.tx.active && !self.tx.implicit {
            self.tx.failed = true;
            self.unpin(true);
        } else if self.tx.active {
            self.rollback();
        } else {
            self.drop_snapshot();
        }
    }

    // ---- settings

    /// Let the limits take effect.
    /// Settings have changed: let everybody know who does not ask for them.
    fn apply_limits(&mut self) {
        self.settings_version += 1;
        let s = &self.settings;
        self.cell.limit([s.statement_timeout, s.idle_timeout, s.session_timeout, s.transaction_timeout]);
        self.use_times();
    }

    /// This thread works for the session from now on.
    pub fn use_times(&self) {
        zone::enter(self.settings.times.clone());
    }

    /// The setting `DateStyle`: the order of day and month can be chosen, the style is always ISO.
    fn date_style(&self, v: &str) -> Res<String> {
        let mut order = match self.settings.times.order {
            Order::Mdy => "MDY",
            Order::Dmy => "DMY",
            Order::Ymd => "YMD",
        };
        for w in v.split([',', ' ']).filter(|w| !w.is_empty()) {
            match w.to_ascii_lowercase().as_str() {
                "iso" => {}
                "mdy" | "us" | "noneuro" | "noneuropean" => order = "MDY",
                "dmy" | "euro" | "european" => order = "DMY",
                "ymd" => order = "YMD",
                "sql" | "postgres" | "german" => fail!("0A000", "bloodpg only has the date style ISO, not {w}"),
                _ => fail!("22023", "invalid value for parameter \"DateStyle\": \"{v}\""),
            }
        }
        Ok(format!("ISO, {order}"))
    }

    /// The value of a setting, `None` if there is none with this name.
    pub fn setting(&self, name: &str) -> Option<String> {
        let key = name.to_ascii_lowercase();
        let own = match key.as_str() {
            "transaction_isolation" => {
                isolation_name(if self.tx.active { self.tx.isolation } else { self.settings.isolation })
            }
            "transaction_read_only" => {
                let own = if self.tx.active { self.tx.read_only } else { self.settings.read_only };
                on_off(self.reader || own || self.db.follow.is_active())
            }
            "in_hot_standby" => on_off(self.db.follow.is_active()),
            "is_superuser" => on_off(self.admin),
            _ => {
                let default = || SETTINGS.iter().find(|s| s.0 == key).map(|s| s.1.to_owned());
                let usual = || settings::usual(&key);
                return self.settings.value(&key).or_else(default).or_else(usual);
            }
        };
        Some(own.to_owned())
    }

    /// SET, SET LOCAL and set_config(); without a value RESET. Returns a warning for the client.
    pub fn change_setting(&mut self, name: &str, value: Option<&str>, local: bool) -> Res<Option<String>> {
        let key = name.to_ascii_lowercase();
        if !settings::exists(&key)? && SETTINGS.iter().all(|s| s.0 != key) {
            fail!("42704", "unrecognized configuration parameter \"{key}\"");
        }
        settings::may_change(&key, self.admin)?;
        let value = value.filter(|v| !v.eq_ignore_ascii_case("default"));
        let block = self.tx.active && !self.tx.implicit;
        if local && !block {
            return Ok(Some("SET LOCAL can only be used in transaction blocks".into()));
        }
        let v = value.unwrap_or_default();
        let lower = v.to_ascii_lowercase();
        let mut time = None;
        match key.as_str() {
            "is_superuser" | "lc_collate" | "lc_ctype" | "in_hot_standby" => {
                fail!("55P02", "parameter \"{key}\" cannot be changed")
            }
            "transaction_isolation" | "transaction_read_only" => {
                fail!("0A000", "use SET TRANSACTION instead of the parameter \"{key}\"")
            }
            "client_encoding" if value.is_some() && !matches!(lower.as_str(), "utf8" | "utf-8" | "unicode") => {
                fail!("22023", "bloodpg only supports client_encoding UTF8, not \"{v}\"")
            }
            "standard_conforming_strings" if value.is_some() && !is_on(v) => {
                fail!("0A000", "standard_conforming_strings is always on in bloodpg")
            }
            "timezone" if value.is_some() => time = Some(zone::of_setting(v)?.0),
            "datestyle" if value.is_some() => time = Some(self.date_style(v)?),
            "intervalstyle" if value.is_some() => match lower.as_str() {
                "postgres" | "iso_8601" => time = Some(lower.clone()),
                "sql_standard" | "postgres_verbose" => {
                    fail!("0A000", "bloodpg only has the interval styles postgres and iso_8601, not {lower}")
                }
                _ => fail!("22023", "invalid value for parameter \"IntervalStyle\": \"{v}\""),
            },
            // Somebody may rely on it that the other role sees less.
            "role" | "session_authorization" if value.is_some() && lower != "none" && v != self.user => {
                fail!("0A000", "bloodpg cannot give a session the rights of another user: \"{v}\"")
            }
            "bytea_output" if lower == "escape" => {
                fail!("0A000", "bloodpg always shows bytea in hexadecimal form")
            }
            "client_min_messages" if matches!(lower.as_str(), "debug" | "info") => {}
            "standard_conforming_strings" | "client_encoding" => {}
            _ if value.is_some() => time = Some(settings::checked(&key, v)?),
            _ => {}
        }
        if block {
            self.before.get_or_insert_with(|| Box::new(self.settings.clone()));
            self.local.retain(|k| *k != key);
            if local {
                self.local.push(key.clone());
            }
        }
        self.settings.set(&key, time.as_deref().or(value), &self.initial);
        self.apply_limits();
        Ok(None)
    }

    /// DISCARD ALL
    pub fn discard(&mut self) {
        self.reset_settings();
        self.cursors.clear();
        self.prepared.clear();
        self.give_all_back();
        self.forget_drawn();
        self.drop_temps();
        if let Some(inbox) = &self.inbox {
            self.db.notes.listen(inbox, None, false);
        }
    }

    /// Temporary tables go with the session, or with DISCARD.
    pub fn drop_temps(&mut self) {
        if !std::mem::take(&mut self.has_temps) {
            return;
        }
        let prefix = self.temp_name("");
        let all: Vec<Arc<Table>> =
            self.db.tables().into_iter().filter(|t| t.schema().name.starts_with(&prefix)).collect();
        for t in &all {
            self.db.remove_table(t);
        }
        for o in self.db.objects().into_iter().filter(|o| o.name.starts_with(&prefix)) {
            self.db.remove_object(o.id);
        }
        self.on_commit.clear();
        self.db.changed();
    }

    /// Settings as they were before a function changed them for itself.
    pub fn restore_settings(&mut self, old: Settings) {
        self.settings = old;
        self.apply_limits();
    }

    /// RESET ALL
    pub fn reset_settings(&mut self) {
        if self.tx.active && !self.tx.implicit {
            self.before.get_or_insert_with(|| Box::new(self.settings.clone()));
            self.local.clear();
        }
        self.settings = self.initial.clone();
        self.apply_limits();
    }
}

impl Settings {
    fn value(&self, key: &str) -> Option<String> {
        Some(match key {
            "synchronous_commit" if !self.others.contains_key(key) => on_off(self.sync_commit).to_owned(),
            "application_name" => self.app_name.clone(),
            "default_transaction_isolation" => isolation_name(self.isolation).to_owned(),
            _ => return self.others.get(key).cloned(),
        })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }
        self.rollback();
        self.drop_snapshot();
        self.give_all_back();
        self.drop_temps();
        if let Some(inbox) = self.inbox.take() {
            self.db.notes.forget(&inbox);
        }
        self.db.tm.release_slot(self.slot);
    }
}

/// As long as one of these lives, a panic ends the process: recovery then finds a consistent state in the WAL.
pub struct NoPanic;

impl Drop for NoPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("bloodpg: a commit was interrupted by an internal error; the server has to be started again");
            std::process::abort();
        }
    }
}

/// The shard for a row without a key that divides the rows.
pub fn next_shard(t: &Table, schema: &TableSchema, row: &[crate::value::Value]) -> usize {
    crate::persist::insert_shard(schema, row, t.estimate() % SHARDS)
}

/// Newest entry of a row in the undo log: see [`Touched::before`].
pub fn undo_mark(sh: &crate::shard::Shard, row: usize) -> usize {
    sh.blocks[crate::shard::block_of(row)].undo(slot_of(row))
}
