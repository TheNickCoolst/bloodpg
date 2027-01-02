//! The database: its tables, and everything that all sessions share.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use crate::auth::Users;
use crate::codec::{put_u32, put_u64};
use crate::error::{PgError, Res, pg_err};
use crate::fail;
use crate::follow::Following;
use crate::hash::{Map, Set};
use crate::history::History;
use crate::locks::{Locks, Shares};
use crate::monitor::Sessions;
use crate::notify::Notes;
use crate::objects::{EnumType, Kind, Object, Space, Trigger};
use crate::routine::Routines;
use crate::schema::{IndexSchema, short_name, split_name};
use crate::sync::{lock, read, write};
use crate::table::{Index, SHARDS, Table};
use crate::tls::Identity;
use crate::txn::TxManager;
use crate::wal::{Op, Wal, push_record};

/// How the server was started.
#[derive(Clone, Debug)]
pub struct Options {
    pub max_connections: usize,
    /// COPY may read and write files of the server.
    pub server_files: bool,
    /// Where BACKUP writes. Without it there are no backups.
    pub backup_dir: Option<PathBuf>,
    /// Time between two automatic backups, and how many are kept.
    pub backup_every: Option<Duration>,
    pub backup_keep: usize,
    /// Copy the WAL to `backup_dir` all the time.
    pub archive: bool,
    /// If there are any, only these may shut down, back up, and end the work of others.
    pub admins: Vec<String>,
    /// Users who may not change anything.
    pub readers: Vec<String>,
    /// Statements that take at least this long go to the log.
    pub log_slow: Option<Duration>,
    /// Memory of the process from which on long statements are ended.
    pub memory_limit: Option<u64>,
    /// Refuse connections that are not encrypted.
    pub only_tls: bool,
    /// Listen there on a Unix socket as well.
    pub socket_dir: Option<PathBuf>,
    /// Answer requests for metrics there.
    pub metrics: Option<SocketAddr>,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            max_connections: 200,
            server_files: false,
            backup_dir: None,
            backup_every: None,
            backup_keep: 7,
            archive: false,
            admins: Vec::new(),
            readers: Vec::new(),
            log_slow: None,
            memory_limit: None,
            only_tls: false,
            socket_dir: None,
            metrics: None,
        }
    }
}

/// What tables, indexes and other things there are. A copy shares all of them.
#[derive(Clone, Default)]
pub struct Catalog {
    /// In the order in which they were created.
    tables: BTreeMap<u32, Arc<Table>>,
    names: Map<String, u32>,
    /// Indexes by name, with their tables.
    indexes: Map<String, u32>,
    objects: BTreeMap<u32, Arc<Object>>,
    object_names: Map<(Space, String), u32>,
    enums: Arc<Map<u32, Arc<EnumType>>>,
    /// Those of each table, in the order of their names, in which they are called.
    triggers: Map<u32, Arc<Vec<Arc<Trigger>>>>,
    has_functions: bool,
    /// There are views or types.
    has_meanings: bool,
}

impl Catalog {
    /// Call this after the objects have changed.
    fn note_objects(&mut self) {
        let of = |o: &Arc<Object>| if let Kind::Enum(e) = &o.kind { Some((e.oid, Arc::clone(e))) } else { None };
        self.enums = Arc::new(self.objects.values().filter_map(of).collect());
        self.has_functions = self.objects.values().any(|o| matches!(o.kind, Kind::Function(_)));
        let means = |o: &Arc<Object>| matches!(o.kind, Kind::View(_) | Kind::Enum(_) | Kind::Domain(_));
        self.has_meanings = self.objects.values().any(means);
        let mut all: Map<u32, Vec<Arc<Trigger>>> = Map::default();
        for o in self.objects.values() {
            if let Kind::Trigger(t) = &o.kind {
                all.entry(t.table).or_default().push(Arc::clone(t));
            }
        }
        all.values_mut().for_each(|l| l.sort_by(|a, b| a.name.cmp(&b.name)));
        self.triggers = all.into_iter().map(|(t, l)| (t, Arc::new(l))).collect();
    }

    /// Replace some tables and objects by those of another catalog, or remove them if it has none.
    fn take(&mut self, from: &Catalog, ids: &Set<u32>, objects: &Set<u32>) {
        self.names.retain(|_, id| !ids.contains(id));
        self.indexes.retain(|_, id| !ids.contains(id));
        self.object_names.retain(|_, id| !objects.contains(id));
        for id in ids {
            match from.tables.get(id) {
                Some(t) => self.tables.insert(*id, Arc::clone(t)),
                None => self.tables.remove(id),
            };
        }
        for id in objects {
            match from.objects.get(id) {
                Some(o) => self.objects.insert(*id, Arc::clone(o)),
                None => self.objects.remove(id),
            };
        }
        let ours = |(_, id): &(&String, &u32)| ids.contains(id);
        self.names.extend(from.names.iter().filter(ours).map(|(n, id)| (n.clone(), *id)));
        self.indexes.extend(from.indexes.iter().filter(ours).map(|(n, id)| (n.clone(), *id)));
        let ours = |(_, id): &(&(Space, String), &u32)| objects.contains(id);
        self.object_names.extend(from.object_names.iter().filter(ours).map(|(n, id)| (n.clone(), *id)));
        self.note_objects();
    }
}

/// What sessions can see of the archive (`pg_stat_archiver`).
#[derive(Clone, Debug, Default)]
pub struct ArchiveState {
    pub timeline: String,
    pub copies: i64,
    pub last_us: i64,
    pub failures: i64,
    pub failed_us: i64,
}

/// What is known about checkpoints since the server began.
#[derive(Clone, Debug, Default)]
pub struct CheckpointState {
    pub done: u64,
    pub failures: u64,
    /// When the last one ended, and how long it took.
    pub last_us: i64,
    pub took_us: i64,
}

/// What belongs to the server as a whole, whoever works with which definitions.
pub struct Shared {
    pub name: String,
    /// `None`: everything is in memory only.
    pub dir: Option<PathBuf>,
    pub options: Options,
    pub wal: Wal,
    pub tm: Arc<TxManager>,
    pub locks: Locks,
    pub shares: Shares,
    /// Who listens to messages.
    pub notes: Notes,
    pub sessions: Sessions,
    pub archive: Mutex<ArchiveState>,
    pub checkpoints: Mutex<CheckpointState>,
    /// Commits wait for the disk unless a session says otherwise.
    pub sync: bool,
    /// Who may log in; `None`: everybody under any name.
    pub users: Mutex<Option<Arc<Users>>>,
    /// Which history the data belongs to. `None` as long as nobody follows this server.
    pub history: Mutex<Option<History>>,
    /// Following another server.
    pub follow: Following,
    /// Certificate and key for encrypted connections.
    pub tls: Mutex<Option<Arc<Identity>>>,
    /// The server is about to end.
    pub stopping: AtomicBool,
    /// Somebody asked for the password file and the certificate to be read again.
    pub reload: AtomicBool,
    /// When the server began, in microseconds since 1970.
    pub started: i64,
    /// Size of the last checkpoint.
    pub checkpoint_size: AtomicU64,
    /// Names that open transactions have given to something, with the transaction.
    reserved: Mutex<Map<(Space, String), u64>>,
    /// Transactions make their definitions those of everybody one after the other.
    pub(crate) defining: Mutex<()>,
}

/// The definitions as everybody sees them, or as a transaction has changed them for itself: see [`Fork`].
pub struct Database {
    shared: Arc<Shared>,
    catalog: RwLock<Catalog>,
    pub plans: crate::plans::PlanCache,
    pub virtuals: Mutex<crate::catalog::Kept>,
    /// Different after every change of the definitions, and in every fork.
    version: AtomicU64,
    /// Twice the version for which it is known whether there are foreign keys, plus that.
    foreign: AtomicU64,
    /// The functions as of a version.
    routines: Mutex<(u64, Arc<Routines>)>,
    fork: Option<Fork>,
}

/// What makes a [`Database`] the copy of a transaction that changes definitions. Others go on with what they have until
/// it commits; if it does not, the copy is forgotten.
pub struct Fork {
    /// What it was made from: the definitions of everybody, or a copy that belongs to a savepoint.
    pub parent: Arc<Database>,
    tx: u64,
    /// Numbers of the tables and objects that are not as everybody has them.
    changed: Mutex<Set<u32>>,
    changed_objects: Mutex<Set<u32>>,
    /// The tables of everybody that were changed, as they were before.
    bases: Mutex<Map<u32, Arc<Table>>>,
    /// Tables that only this copy has, so that they can be changed in place.
    own: Mutex<Set<u32>>,
    /// Those that also have rows of their own, and how many changes of the transaction those rows contain: see
    /// [`Fork::mark`].
    copied: Mutex<Map<u32, (usize, usize)>>,
    /// Changed rows and ranges of the transaction at this moment.
    pub mark: Mutex<(usize, usize)>,
    /// Names that it has given to something and that are not reserved yet.
    named: Mutex<Vec<(Space, String)>>,
    /// Records for the WAL.
    log: Mutex<Vec<u8>>,
    /// Version of the definitions of everybody when this copy was last brought up to date.
    seen: AtomicU64,
}

impl std::ops::Deref for Database {
    type Target = Shared;
    fn deref(&self) -> &Shared {
        &self.shared
    }
}

impl Fork {
    /// The tables that are not as everybody has them, and whether there are other things like that.
    pub fn changes(&self) -> (Set<u32>, bool) {
        (lock(&self.changed).clone(), !lock(&self.changed_objects).is_empty())
    }

    /// Was the table made, emptied or rebuilt by this transaction?
    pub fn has_own_rows(&self, table: u32) -> bool {
        lock(&self.copied).contains_key(&table)
    }

    /// Was this change of the transaction made to rows that only this copy has? Then it is gone with the copy.
    pub fn has_own(&self, table: u32, change: usize, range: bool) -> bool {
        let m = lock(&self.copied).get(&table).copied();
        m.is_some_and(|m| change >= if range { m.1 } else { m.0 })
    }
}

impl Database {
    /// A database without a directory.
    pub fn memory(name: &str, options: Options) -> Database {
        let tm = Arc::new(TxManager::default());
        let shared = Shared {
            name: name.to_owned(),
            dir: None,
            options,
            wal: Wal::none(Arc::clone(&tm)),
            tm,
            locks: Locks::default(),
            shares: Shares::default(),
            notes: Notes::default(),
            sessions: Sessions::default(),
            archive: Mutex::default(),
            checkpoints: Mutex::default(),
            sync: true,
            users: Mutex::default(),
            history: Mutex::default(),
            follow: Following::default(),
            tls: Mutex::default(),
            stopping: AtomicBool::new(false),
            reload: AtomicBool::new(false),
            started: crate::session::now_us(),
            checkpoint_size: AtomicU64::new(0),
            reserved: Mutex::default(),
            defining: Mutex::default(),
        };
        Database {
            shared: Arc::new(shared),
            catalog: RwLock::default(),
            plans: crate::plans::PlanCache::default(),
            virtuals: Mutex::default(),
            version: AtomicU64::new(1),
            foreign: AtomicU64::new(0),
            routines: Mutex::default(),
            fork: None,
        }
    }

    /// Change the shared part before anybody else has it.
    pub(crate) fn prepare(&mut self, f: impl FnOnce(&mut Shared)) {
        if let Some(s) = Arc::get_mut(&mut self.shared) {
            f(s);
        }
    }

    /// Number of these definitions. Whatever was derived from others is not valid.
    #[inline]
    pub fn version(&self) -> u64 {
        self.version.load(Acquire)
    }

    // ---- copies of a transaction

    /// A copy in which transaction `tx` can change definitions.
    pub fn fork(self: &Arc<Self>, tx: u64) -> Arc<Database> {
        let (changed, changed_objects, bases) = match &self.fork {
            Some(f) => (lock(&f.changed).clone(), lock(&f.changed_objects).clone(), lock(&f.bases).clone()),
            None => Default::default(),
        };
        let (catalog, seen) = {
            let c = read(&self.catalog);
            // A copy of a copy is as old as that one, whatever others have committed since.
            (c.clone(), self.fork.as_ref().map_or_else(|| self.version(), |f| f.seen.load(Acquire)))
        };
        let fork = Fork {
            parent: Arc::clone(self),
            tx,
            changed: Mutex::new(changed),
            changed_objects: Mutex::new(changed_objects),
            bases: Mutex::new(bases),
            own: Mutex::default(),
            copied: Mutex::default(),
            mark: Mutex::default(),
            named: Mutex::default(),
            log: Mutex::default(),
            seen: AtomicU64::new(seen),
        };
        let copy = Database {
            shared: Arc::clone(&self.shared),
            catalog: RwLock::new(catalog),
            plans: crate::plans::PlanCache::default(),
            virtuals: Mutex::default(),
            version: AtomicU64::new(0),
            foreign: AtomicU64::new(0),
            routines: Mutex::default(),
            fork: Some(fork),
        };
        copy.changed();
        Arc::new(copy)
    }

    pub fn as_fork(&self) -> Option<&Fork> {
        self.fork.as_ref()
    }

    /// The definitions of everybody.
    pub fn main(self: &Arc<Self>) -> Arc<Database> {
        let mut db = Arc::clone(self);
        while let Some(f) = &db.fork {
            let parent = Arc::clone(&f.parent);
            db = parent;
        }
        db
    }

    /// A table to change: in a copy one that nobody else has, and with `rows` also rows that nobody else has.
    pub(crate) fn to_change(&self, t: Arc<Table>, rows: bool) -> Arc<Table> {
        let Some(f) = &self.fork else { return t };
        let mut t = t;
        if !lock(&f.own).contains(&t.id) {
            t = self.exchange(t.fork());
        }
        if rows && !lock(&f.copied).contains_key(&t.id) {
            t = self.exchange(t.with_own_rows());
            lock(&f.copied).insert(t.id, *lock(&f.mark));
        }
        t
    }

    /// The same table without its rows.
    pub(crate) fn to_empty(&self, t: Arc<Table>) -> Arc<Table> {
        let Some(f) = &self.fork else {
            t.clear();
            return t;
        };
        let t = self.exchange(t.without_rows());
        lock(&f.copied).insert(t.id, *lock(&f.mark));
        t
    }

    /// Put a copy of a table in its place.
    fn exchange(&self, t: Table) -> Arc<Table> {
        let t = Arc::new(t);
        let old = write(&self.catalog).tables.insert(t.id, Arc::clone(&t));
        if let Some(f) = &self.fork {
            lock(&f.own).insert(t.id);
            if lock(&f.changed).insert(t.id) {
                lock(&f.bases).extend(old.map(|old| (t.id, old)));
            }
        }
        t
    }

    /// Records for the WAL from changes of definitions since the last call.
    pub(crate) fn take_log(&self) -> Vec<u8> {
        self.fork.as_ref().map_or(Vec::new(), |f| std::mem::take(&mut *lock(&f.log)))
    }

    /// Where the sequences stand that are new in this copy, for the end of the transaction: what was written down
    /// meanwhile was about things that recovery does not know before it comes here.
    pub(crate) fn places(&self, out: &mut Vec<u8>) {
        let Some(f) = &self.fork else { return };
        let mut main = &f.parent;
        while let Some(f) = &main.fork {
            main = &f.parent;
        }
        let c = read(&self.catalog);
        let is_new = |t: &&Arc<Table>| !t.is_temp && main.table_by_id(t.id).is_none();
        for t in lock(&f.changed).iter().filter_map(|id| c.tables.get(id)).filter(is_new) {
            // It begins with 1 anyway.
            if t.schema().cols.iter().any(|c| c.is_serial) && t.saved_serial() != 1 {
                push_record(out, f.tx, Op::SetSerial, |o| {
                    put_u32(o, t.id);
                    put_u64(o, t.saved_serial() as u64);
                });
            }
        }
        for o in lock(&f.changed_objects).iter().filter_map(|id| c.objects.get(id)) {
            if let Kind::Sequence(s) = &o.kind {
                let (last, called) = s.saved();
                push_record(out, f.tx, Op::SetSequence, |b| {
                    put_u32(b, o.id);
                    put_u64(b, last as u64);
                    b.push(u8::from(called));
                });
            }
        }
    }

    /// Bring a copy up to date with what others have committed meanwhile.
    pub(crate) fn refresh(self: &Arc<Self>) {
        let Some(f) = &self.fork else { return };
        let main = self.main();
        if f.seen.load(Acquire) == main.version() {
            return;
        }
        let mut new = {
            let c = read(&main.catalog);
            // Both belong together: see `take_over`.
            f.seen.store(main.version(), Release);
            c.clone()
        };
        new.take(&read(&self.catalog), &lock(&f.changed), &lock(&f.changed_objects));
        *write(&self.catalog) = new;
        self.changed();
    }

    /// Transaction `tx` is committed: everybody gets the definitions of its copy `new`.
    pub(crate) fn take_over(&self, new: &Database) {
        let Some(f) = &new.fork else { return };
        let ids = lock(&f.changed).clone();
        let mut to = write(&self.catalog);
        // Whoever still has one of these tables sees that it is not the one it was.
        ids.iter().filter_map(|id| to.tables.get(id)).for_each(|t| t.retire());
        to.take(&read(&new.catalog), &ids, &lock(&f.changed_objects));
        // Whoever sees the new definitions has to see the new version as well, or takes its own old ones for these.
        self.changed();
    }

    /// Before a transaction that has changed definitions commits: does everything still fit together with what others have
    /// committed meanwhile? The caller holds [`Shared::defining`], so that nobody else can commit definitions now.
    pub(crate) fn verify(self: &Arc<Self>) -> Res<()> {
        let Some(f) = &self.fork else { return Ok(()) };
        self.refresh();
        let main = self.main();
        for (id, base) in &*lock(&f.bases) {
            if main.table_by_id(*id).is_none_or(|now| !Arc::ptr_eq(&now, base)) {
                fail!("XX000", "table {id} was changed by two transactions at the same time");
            }
        }
        let (tables, objects) = (lock(&f.changed).clone(), lock(&f.changed_objects).clone());
        // Types and functions that are gone, or have another name now. Nobody may still use them.
        let gone: Vec<String> = objects
            .iter()
            .filter_map(|id| main.object_by_id(*id))
            .filter(|o| matches!(o.space(), Space::Type | Space::Function) && self.object(o.space(), &o.name).is_none())
            .map(|o| short_name(o.name.split('(').next().unwrap_or(&o.name)).to_owned())
            .collect();
        let clash = |e: PgError| {
            pg_err("40001", format!("definitions were changed by another transaction at the same time: {}", e.message))
                .hint("The transaction can be repeated.")
        };
        // Nothing may be left in a schema that is gone, and nothing new may be in one. Databases of earlier versions have
        // tables in schemas that nobody has made: these are there as long as their tables are.
        let lost: Vec<String> = objects
            .iter()
            .filter_map(|id| main.object_by_id(*id))
            .filter(|o| matches!(o.kind, Kind::Schema) && self.object(Space::Schema, &o.name).is_none())
            .map(|o| format!("{}.", o.name))
            .collect();
        let others = |schema: &str| {
            let of_others = |t: &Arc<Table>| !tables.contains(&t.id) && split_name(&t.schema().name).0 == schema;
            self.tables().iter().any(of_others)
        };
        let placed = |name: &str, own: bool| {
            let s = split_name(name).0;
            let there =
                || s == "public" || s.starts_with("pg_") || self.object(Space::Schema, s).is_some() || others(s);
            if lost.iter().any(|l| name.starts_with(l)) || own && !there() {
                return Err(clash(pg_err("3F000", format!("schema \"{s}\" does not exist"))));
            }
            Ok(())
        };
        for t in self.tables() {
            placed(&t.schema().name, tables.contains(&t.id))?;
            if tables.contains(&t.id) || !gone.is_empty() && t.mentions(&gone) {
                self.fits(&t).map_err(clash)?;
            }
        }
        for o in self.objects() {
            if matches!(o.space(), Space::Type | Space::Relation | Space::Function) {
                placed(o.name.split('(').next().unwrap_or(&o.name), objects.contains(&o.id))?;
            }
            if let Kind::View(v) = &o.kind
                && let Some(lost) = v.uses.iter().find(|u| !self.is_taken(u))
            {
                let (view, lost) = (crate::catalog::in_schema(&o.name), crate::catalog::in_schema(lost));
                return Err(clash(pg_err("42P01", format!("relation {lost} of view {view} does not exist"))));
            }
        }
        Ok(())
    }

    /// Keep a name for transaction `tx`, which gives it to something that others do not see yet. Returns the
    /// transaction that was faster.
    pub(crate) fn reserve(&self, space: Space, name: &str, tx: u64) -> Option<u64> {
        let key = (space, name.to_owned());
        let mut all = lock(&self.reserved);
        match all.get(&key) {
            Some(other) if *other != tx => Some(*other),
            _ => {
                all.insert(key, tx);
                None
            }
        }
    }

    /// Names that this copy has given to something since the last call.
    pub(crate) fn take_new_names(&self) -> Vec<(Space, String)> {
        self.fork.as_ref().map_or(Vec::new(), |f| std::mem::take(&mut *lock(&f.named)))
    }

    /// Has somebody else committed something with this name that this copy does not know?
    pub(crate) fn is_taken_elsewhere(self: &Arc<Self>, space: Space, name: &str) -> bool {
        let Some(f) = &self.fork else { return false };
        let main = self.main();
        let (theirs, ours) = (read(&main.catalog), read(&self.catalog));
        let new = |a: Option<&u32>, b: Option<&u32>, changed: &Mutex<Set<u32>>| {
            a.is_some_and(|id| b != Some(id) && !lock(changed).contains(id))
        };
        let key = (space, name.to_owned());
        new(theirs.object_names.get(&key), ours.object_names.get(&key), &f.changed_objects)
            || space == Space::Relation
                && (new(theirs.names.get(name), ours.names.get(name), &f.changed)
                    || new(theirs.indexes.get(name), ours.indexes.get(name), &f.changed))
    }

    /// Something in this copy has a new name.
    pub(crate) fn name(&self, space: Space, name: &str) {
        if let Some(f) = &self.fork {
            lock(&f.named).push((space, name.to_owned()));
        }
    }

    pub(crate) fn release_names(&self, tx: u64) {
        lock(&self.reserved).retain(|_, t| *t != tx);
    }

    // ---- the server

    /// The history of this server, which begins when somebody asks for it.
    pub fn own_history(&self) -> Res<History> {
        let Some(dir) = &self.dir else {
            fail!("55000", "a server without a data directory cannot be followed");
        };
        let mut h = lock(&self.history);
        if let Some(h) = &*h {
            return Ok(h.clone());
        }
        let new = History::begin()?;
        new.write(dir)?;
        *h = Some(new.clone());
        Ok(new)
    }

    pub fn is_stopping(&self) -> bool {
        self.stopping.load(Acquire)
    }

    // ---- looking things up

    pub fn table(&self, name: &str) -> Option<Arc<Table>> {
        let c = read(&self.catalog);
        c.names.get(name).and_then(|id| c.tables.get(id)).map(Arc::clone)
    }

    pub fn table_by_id(&self, id: u32) -> Option<Arc<Table>> {
        read(&self.catalog).tables.get(&id).map(Arc::clone)
    }

    pub fn find_table(&self, name: &str) -> Res<Arc<Table>> {
        match self.table(name) {
            Some(t) => Ok(t),
            None => fail!("42P01", "relation \"{name}\" does not exist"),
        }
    }

    /// All tables in the order in which they were created.
    pub fn tables(&self) -> Vec<Arc<Table>> {
        read(&self.catalog).tables.values().map(Arc::clone).collect()
    }

    /// Definitions of all indexes in the order in which they were created.
    pub fn indexes(&self) -> Vec<IndexSchema> {
        let of = |t: &Arc<Table>| t.indexes().iter().map(|ix| ix.schema.clone()).collect::<Vec<_>>();
        let mut out: Vec<IndexSchema> = self.tables().iter().flat_map(of).collect();
        out.sort_by_key(|ix| ix.id);
        out
    }

    /// The table of an index.
    pub fn index_table(&self, name: &str) -> Option<Arc<Table>> {
        let c = read(&self.catalog);
        c.indexes.get(name).and_then(|id| c.tables.get(id)).map(Arc::clone)
    }

    /// Is there a table, index, view or sequence with this name?
    pub fn is_taken(&self, name: &str) -> bool {
        let c = read(&self.catalog);
        let object = || c.object_names.contains_key(&(Space::Relation, name.to_owned()));
        c.names.contains_key(name) || c.indexes.contains_key(name) || object()
    }

    /// The same, and also the names of keys and sequences that are part of a table.
    pub fn is_used(&self, name: &str) -> bool {
        self.is_taken(name) || self.pkey_table(name).is_some() || self.serial_table(name).is_some()
    }

    /// The table whose rows are divided by the key with this name.
    pub fn pkey_table(&self, name: &str) -> Option<Arc<Table>> {
        let hit = |t: &Arc<Table>| t.schema().pk_col.is_some() && t.schema().pkey_name() == name;
        let usual = name.strip_suffix("_pkey").and_then(|t| self.table(t)).filter(|t| hit(t));
        usual.or_else(|| self.tables().into_iter().find(hit))
    }

    /// The table and column with the sequence of this name.
    pub fn serial_table(&self, name: &str) -> Option<(Arc<Table>, usize)> {
        let hit = |t: Arc<Table>| {
            let s = t.schema();
            s.serial_col().filter(|c| s.serial_name(*c) == name).map(|c| (t, c))
        };
        let parts = name.strip_suffix("_seq").into_iter();
        let mut usual = parts.flat_map(|n| n.match_indices('_').filter_map(|(i, _)| self.table(&n[..i])));
        usual.find_map(hit).or_else(|| self.tables().into_iter().find_map(hit))
    }

    /// A schema, type, view or sequence.
    pub fn object(&self, space: Space, name: &str) -> Option<Arc<Object>> {
        let c = read(&self.catalog);
        if c.object_names.is_empty() {
            return None;
        }
        c.object_names.get(&(space, name.to_owned())).and_then(|id| c.objects.get(id)).map(Arc::clone)
    }

    pub fn object_by_id(&self, id: u32) -> Option<Arc<Object>> {
        read(&self.catalog).objects.get(&id).map(Arc::clone)
    }

    /// All of them in the order in which they were created.
    pub fn objects(&self) -> Vec<Arc<Object>> {
        read(&self.catalog).objects.values().map(Arc::clone).collect()
    }

    /// Does any table have a foreign key?
    pub fn has_foreign(&self) -> bool {
        let version = self.version();
        let known = self.foreign.load(Acquire);
        if known / 2 == version {
            return known % 2 == 1;
        }
        let any = read(&self.catalog).tables.values().any(|t| !t.schema().foreign.is_empty());
        self.foreign.store(version * 2 + u64::from(any), Release);
        any
    }

    /// The types made of labels, by their OIDs.
    pub fn enums(&self) -> Arc<Map<u32, Arc<EnumType>>> {
        Arc::clone(&read(&self.catalog).enums)
    }

    /// The triggers of a table.
    pub fn triggers_of(&self, table: u32) -> Option<Arc<Vec<Arc<Trigger>>>> {
        let c = read(&self.catalog);
        if c.triggers.is_empty() { None } else { c.triggers.get(&table).map(Arc::clone) }
    }

    /// The functions that somebody made.
    pub fn routines(&self) -> Arc<Routines> {
        if !read(&self.catalog).has_functions {
            return Arc::clone(&crate::routine::NONE);
        }
        if let Some(some) = Routines::in_the_making() {
            return some;
        }
        let version = self.version();
        {
            let kept = lock(&self.routines);
            if kept.0 == version {
                return Arc::clone(&kept.1);
            }
        }
        // Without the lock: the list asks for a lot of definitions, and these can ask for functions.
        let all = Arc::new(Routines::of(self));
        *lock(&self.routines) = (version, Arc::clone(&all));
        all
    }

    /// Are there views or types, for which a statement has to be looked through?
    pub fn has_meanings(&self) -> bool {
        read(&self.catalog).has_meanings
    }

    // ---- entering changes

    /// A copy remembers what it has changed.
    fn note(&self, table: u32) {
        if let Some(f) = &self.fork {
            lock(&f.changed).insert(table);
        }
    }

    pub(crate) fn enter_object(&self, o: Object) {
        if let Some(f) = &self.fork {
            lock(&f.changed_objects).insert(o.id);
        }
        self.name(o.space(), &o.name);
        let mut c = write(&self.catalog);
        c.object_names.retain(|_, id| *id != o.id);
        c.object_names.insert((o.space(), o.name.clone()), o.id);
        c.objects.insert(o.id, Arc::new(o));
        c.note_objects();
    }

    pub(crate) fn remove_object(&self, id: u32) {
        if let Some(f) = &self.fork {
            lock(&f.changed_objects).insert(id);
        }
        let mut c = write(&self.catalog);
        c.object_names.retain(|_, o| *o != id);
        c.objects.remove(&id);
        c.note_objects();
    }

    pub(crate) fn enter_table(&self, t: Table) -> Arc<Table> {
        let t = Arc::new(t);
        self.note(t.id);
        if let Some(f) = &self.fork {
            lock(&f.own).insert(t.id);
            lock(&f.copied).insert(t.id, (0, 0));
        }
        self.name(Space::Relation, &t.schema().name);
        let mut c = write(&self.catalog);
        c.names.insert(t.schema().name.clone(), t.id);
        c.tables.insert(t.id, Arc::clone(&t));
        t
    }

    pub(crate) fn remove_table(&self, t: &Table) {
        self.note(t.id);
        let mut c = write(&self.catalog);
        c.tables.remove(&t.id);
        c.names.retain(|_, id| *id != t.id);
        c.indexes.retain(|_, id| *id != t.id);
        // Whoever still has the table sees that it is not the one it was. In a copy, nobody has to know yet.
        if self.fork.is_none() {
            t.changes();
        }
    }

    pub(crate) fn rename(&self, t: &Table, new: &str) {
        self.name(Space::Relation, new);
        let mut c = write(&self.catalog);
        c.names.retain(|_, id| *id != t.id);
        c.names.insert(new.to_owned(), t.id);
        t.alter(|s| new.clone_into(&mut s.name));
        t.indexes_mut().iter_mut().for_each(|ix| new.clone_into(&mut ix.schema.table_name));
    }

    pub(crate) fn enter_index(&self, t: &Table, ix: Index) {
        self.name(Space::Relation, &ix.schema.name);
        write(&self.catalog).indexes.insert(ix.schema.name.clone(), t.id);
        let mut list = t.indexes_mut();
        list.push(ix);
        t.counted(&list);
    }

    /// Returns false if there is no such index.
    pub(crate) fn remove_index(&self, name: &str) -> bool {
        let Some(t) = self.index_table(name) else { return false };
        write(&self.catalog).indexes.remove(name);
        let mut list = t.indexes_mut();
        list.retain(|ix| ix.schema.name != name);
        t.counted(&list);
        true
    }

    /// An index becomes a constraint and takes its name.
    pub(crate) fn rename_index(&self, t: &Table, old: &str, new: &str, primary: bool) {
        self.name(Space::Relation, new);
        let mut c = write(&self.catalog);
        c.indexes.remove(old);
        c.indexes.insert(new.to_owned(), t.id);
        for ix in t.indexes_mut().iter_mut().filter(|ix| ix.schema.name == old) {
            (ix.schema.name, ix.schema.primary) = (new.to_owned(), primary);
        }
    }

    /// The schema has changed: plans made before are not valid any more.
    pub(crate) fn changed(&self) {
        self.version.store(self.tm.schema_version.fetch_add(1, SeqCst) + 1, SeqCst);
    }

    /// Write a change of definitions to the WAL and wait until it is on the disk. In a copy, the commit does that.
    pub(crate) fn log(&self, op: Op, fill: impl FnOnce(&mut Vec<u8>)) -> Res<()> {
        if let Some(f) = &self.fork {
            push_record(&mut lock(&f.log), f.tx, op, fill);
            return Ok(());
        }
        let mut b = Vec::with_capacity(128);
        push_record(&mut b, 0, op, fill);
        Ok(self.wal.commit(&mut b, Some(true))?)
    }

    /// Write something to the WAL that stays whatever becomes of the transaction, without waiting for the disk. Returns
    /// where it ends. What only a copy has goes along with its definition.
    pub(crate) fn log_later(&self, op: Op, fill: impl FnOnce(&mut Vec<u8>)) -> Res<u64> {
        let mut b = Vec::with_capacity(64);
        push_record(&mut b, 0, op, fill);
        Ok(self.wal.append(&mut b))
    }

    // ---- clean-up

    /// Release old versions of rows; with `worthwhile` only where there are many.
    pub fn clean_table(&self, t: &Table, worthwhile: bool) {
        let schema = t.schema();
        for si in 0..SHARDS {
            if !worthwhile || t.shard(si).needs_gc() {
                let safe = self.tm.safe();
                t.shard_mut(si).gc(&schema, safe, !worthwhile);
            }
        }
    }

    pub fn clean_shard(&self, t: &Table, schema: &crate::schema::TableSchema, si: usize) {
        let safe = self.tm.safe();
        t.shard_mut(si).gc(schema, safe, false);
    }

    pub fn clean_all(&self) {
        self.tables().iter().for_each(|t| self.clean_table(t, false));
    }
}
