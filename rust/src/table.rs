//! Tables: 64 shards with the rows, and the indexes over them.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::ast::Expr;
use crate::btree::{BPlusTree, KEY_WORDS, Key, LEAF_CAP, Leaf, Range};
use crate::error::Res;
use crate::eval::value as eval;
use crate::hash::{Keyed, Map, hash_bytes, hash_i64};
use crate::names::{Names, expr_type};
use crate::numeric::{pow10, small_decimal};
use crate::pool;
use crate::schema::{ColDef, EXPR, IndexSchema, Rule, TableSchema, TypeId};
use crate::shard::{KeyRef, Shard, block_of, local_row, slot_of};
use crate::sort::split_sort;
use crate::sync::{lock, read, write};
use crate::value::{Row, Value, float_bits, hash_value};
use crate::zone::in_utc;

/// Parts of a table that are locked on their own.
pub const SHARDS: usize = 64;
/// Rows that a shard can have: as many as a [`short_row`] can tell apart.
pub const MOST_ROWS: usize = 1 << 26;

/// A row of a table in 32 bits, as indexes store it: shard and position there.
#[inline]
pub fn short_row(shard: usize, row: usize) -> u32 {
    debug_assert!(row < MOST_ROWS);
    (shard << 26 | row) as u32
}

/// Shard and position of a [`short_row`].
#[inline]
pub fn long_row(r: u32) -> (usize, usize) {
    (r as usize >> 26, r as usize & (MOST_ROWS - 1))
}

/// Shard of a row with this key. Data directories depend on it.
#[inline]
pub fn shard_of_key(key: KeyRef) -> usize {
    let h = match key {
        KeyRef::Int(n) => hash_i64(n),
        KeyRef::Text(s) => hash_bytes(s),
    };
    h as usize % SHARDS
}

/// Word of NULL in an index: behind all values, as in ascending order.
pub const NULL_WORD: i64 = i64::MAX;

/// A number that never gets smaller when the value gets larger, for values of a column with this type and rule.
/// Different values can have the same word: whoever reads an index has to check the row.
pub fn key_word(v: &Value, ty: TypeId, rule: Rule) -> i64 {
    if v.is_null() {
        return NULL_WORD;
    }
    let w = match (ty, v) {
        (TypeId::Int2 | TypeId::Int4 | TypeId::Int8, _) => v.as_i64().unwrap_or(0),
        (TypeId::Date, Value::Date(n)) => *n,
        (TypeId::Timestamp | TypeId::Timestamptz, Value::Ts(n) | Value::TsTz(n)) => *n,
        (TypeId::Bool, Value::Bool(b)) => i64::from(*b),
        (TypeId::Float4 | TypeId::Float8, _) => float_word(v.as_f64().unwrap_or(0.0)),
        (TypeId::Numeric, _) => numeric_word(v, rule),
        (TypeId::Text, _) => text_word(v.to_str().as_bytes()),
        (TypeId::Bytea, Value::Bytes(b)) => text_word(b),
        _ => 0,
    };
    w.min(NULL_WORD - 1)
}

/// The part of a word that follows the order of the values. Texts with the same beginning are in no order.
pub fn order_mask(ty: TypeId) -> i64 {
    if matches!(ty, TypeId::Text | TypeId::Bytea) { -1 << 32 } else { -1 }
}

/// The first four bytes, then a hash of everything: a secret one, because all rows with the same word are looked at.
fn text_word(s: &[u8]) -> i64 {
    let mut first = [0; 4];
    let n = s.len().min(4);
    first[..n].copy_from_slice(&s[..n]);
    ((u64::from(u32::from_be_bytes(first)) << 32 | Keyed::default().bytes(s) >> 32) ^ 1 << 63) as i64
}

/// Floats in their order, with `NaN` at the end.
pub fn float_word(f: f64) -> i64 {
    if f.is_nan() {
        return NULL_WORD;
    }
    let bits = float_bits(f);
    let size = (bits & !(1 << 63)) as i64;
    if bits >> 63 == 0 { size } else { -size }
}

/// Scale of the words of a `numeric(p, s)` whose values fit into 64 bits.
fn fixed_scale(rule: Rule) -> Option<usize> {
    match rule {
        Rule::Numeric(p, s) if p <= 18 && (0..=18).contains(&s) => Some(s as usize),
        _ => None,
    }
}

fn numeric_word(v: &Value, rule: Rule) -> i64 {
    let parts = match v {
        Value::Num(s) => small_decimal(s.as_bytes()),
        Value::Int(n) => Some((*n, 0)),
        _ => None,
    };
    match (fixed_scale(rule), parts) {
        (Some(want), Some((m, s))) if s <= want => m.saturating_mul(pow10(want - s)),
        // More digits than the column keeps: round down.
        (Some(want), Some((m, s))) => m.div_euclid(pow10(s - want)),
        (Some(want), None) => {
            let x = v.as_f64().unwrap_or(0.0);
            if x.is_nan() { NULL_WORD } else { (x * pow10(want) as f64) as i64 }
        }
        // Up to 2^53 / 10^18 one division gives the nearest float, just as reading the text does.
        (None, Some((m, s))) if m.unsigned_abs() < 1 << 53 => float_word(m as f64 / pow10(s) as f64),
        (None, _) => float_word(v.as_f64().unwrap_or(0.0)),
    }
}

/// Condition of a partial index.
pub type Covers = Arc<dyn Fn(&[Value]) -> bool + Send + Sync>;

/// An expression for the columns of a table, and which of them it reads.
pub type RowExpr = (Arc<Expr>, Vec<usize>);

/// Where the values of a key come from.
#[derive(Clone, Default)]
struct Parts {
    /// Columns, or from [`EXPR`] on expressions.
    cols: Vec<usize>,
    /// Type and rule of each.
    kinds: Vec<(TypeId, Rule)>,
    exprs: Vec<RowExpr>,
    /// Columns of the table that the key depends on.
    reads: Vec<usize>,
    /// An expression depends on the time zone; the keys are those for UTC.
    zoned: bool,
}

impl Parts {
    /// The value in a place. What cannot be calculated counts as NULL: whoever enters a row has tried it before.
    fn value<'a>(&self, row: &'a [Value], c: usize) -> Cow<'a, Value> {
        match c.checked_sub(EXPR) {
            None => Cow::Borrowed(&row[c]),
            Some(e) => Cow::Owned(self.exprs.get(e).and_then(|e| self.eval(e, row).ok()).unwrap_or_default()),
        }
    }

    fn eval(&self, e: &RowExpr, row: &[Value]) -> Res<Value> {
        if self.zoned { in_utc(|| eval(&e.0, row)) } else { eval(&e.0, row) }
    }

    fn find_reads(&mut self) {
        let mut all: Vec<usize> = self.cols.iter().copied().filter(|c| *c < EXPR).collect();
        all.extend(self.exprs.iter().flat_map(|e| e.1.iter().copied()));
        all.sort_unstable();
        all.dedup();
        self.reads = all;
    }

    /// The key of a row. If there are more columns than words, the last word is a hash of the remaining ones.
    fn key_of(&self, row: &[Value]) -> Key {
        let mut k = [0; KEY_WORDS];
        let cols = &self.cols;
        let own = if cols.len() > KEY_WORDS { KEY_WORDS - 1 } else { cols.len() };
        for j in 0..own {
            k[j] = key_word(&self.value(row, cols[j]), self.kinds[j].0, self.kinds[j].1);
        }
        if own < cols.len() {
            let (rest, hash) = (cols[own..].iter(), Keyed::default());
            k[own] = rest.fold(0, |h, c| hash.mix(hash.mix(h) ^ hash_value(&self.value(row, *c)))) as i64;
        }
        k
    }
}

/// An index: key -> rows that may have it. Entries can be out of date, because there is one for every version of a
/// row, so readers check the row itself.
#[derive(Clone)]
pub struct Index {
    pub schema: IndexSchema,
    parts: Parts,
    pub tree: BPlusTree,
    /// Number of entries at which those out of date are worth building the index again.
    limit: usize,
    /// Does uniqueness apply to a row? `None`: to all of them.
    covers: Option<Covers>,
    /// Columns that the condition reads.
    pub pred_cols: Vec<usize>,
}

impl Index {
    pub fn new(
        schema: IndexSchema,
        table: &TableSchema,
        covers: Option<(Covers, Vec<usize>)>,
        exprs: Vec<RowExpr>,
    ) -> Index {
        let tree = BPlusTree::new(schema.cols.len().min(KEY_WORDS));
        let parts = Parts { exprs, ..Parts::default() };
        let mut ix = Index { parts, schema, tree, limit: 4096, covers: None, pred_cols: Vec::new() };
        ix.refresh(table, covers);
        ix
    }

    /// Type and rule of each column.
    pub fn kinds(&self) -> &[(TypeId, Rule)] {
        &self.parts.kinds
    }

    /// Does uniqueness apply to this row?
    pub fn covers(&self, row: &[Value]) -> bool {
        self.covers.as_ref().is_none_or(|f| f(row))
    }

    /// Does the index or its condition depend on a column?
    pub fn reads(&self, col: usize) -> bool {
        self.parts.reads.contains(&col) || self.pred_cols.contains(&col)
    }

    /// Columns of the table that the keys depend on.
    pub fn key_reads(&self) -> &[usize] {
        &self.parts.reads
    }

    /// Does a part of the definition only exist as a text with the names of columns?
    pub fn has_text(&self) -> bool {
        !self.schema.pred.is_empty() || !self.schema.exprs.is_empty()
    }

    /// The expressions in it that mean the same in the session, and for each its place in the key.
    pub fn exprs(&self) -> impl Iterator<Item = (usize, &Expr)> {
        let place = |e: usize| self.schema.cols.iter().position(move |c| *c == EXPR + e).unwrap_or(0);
        let same = !self.parts.zoned || crate::zone::is_utc();
        self.parts.exprs.iter().enumerate().filter(move |_| same).map(move |(i, e)| (place(i), &*e.0))
    }

    /// The expression that an entry of [`IndexSchema::cols`] stands for.
    pub fn expr(&self, col: usize) -> Option<&Expr> {
        let same = !self.parts.zoned || crate::zone::is_utc();
        self.parts.exprs.get(col.checked_sub(EXPR)?).filter(|_| same).map(|e| &*e.0)
    }

    pub fn key_of(&self, row: &[Value]) -> Key {
        self.parts.key_of(row)
    }

    /// An error if an expression cannot be calculated for this row.
    pub fn check(&self, row: &[Value]) -> Res<()> {
        self.parts.exprs.iter().try_for_each(|e| self.parts.eval(e, row).map(drop))
    }

    /// Rows with NULL in the key are never duplicates.
    pub fn has_null(&self, row: &[Value]) -> bool {
        self.schema.cols.iter().any(|c| self.parts.value(row, *c).is_null())
    }

    pub fn same_key(&self, a: &[Value], b: &[Value]) -> bool {
        self.schema.cols.iter().all(|c| {
            let (a, b) = (self.parts.value(a, *c), self.parts.value(b, *c));
            !a.is_null() && a.same(&b)
        })
    }

    /// The values of the key as a text for messages: `(a, b)=(1, x)`.
    pub fn shown_key(&self, table: &TableSchema, row: &[Value]) -> String {
        let names = self.schema.parts(table);
        let names: Vec<&str> = names.iter().map(|n| n.trim_start_matches('(').trim_end_matches(')')).collect();
        let vals: Vec<String> = self.schema.cols.iter().map(|c| self.parts.value(row, *c).to_text()).collect();
        format!("({})=({})", names.join(", "), vals.join(", "))
    }

    /// The table has changed: take over the types of the columns and the condition.
    pub fn refresh(&mut self, table: &TableSchema, covers: Option<(Covers, Vec<usize>)>) {
        self.parts.cols.clone_from(&self.schema.cols);
        self.parts.find_reads();
        let zoned = |c: &usize| table.cols.get(*c).is_some_and(|c| c.ty == TypeId::Timestamptz);
        self.parts.zoned = self.parts.exprs.iter().any(|e| e.1.iter().any(zoned));
        let names = Names::of_table(table, "");
        let kind = |c: &usize| match c.checked_sub(EXPR) {
            None => table.cols.get(*c).map_or((TypeId::Text, Rule::None), |c| (c.ty, c.rule())),
            Some(e) => {
                let oid = self.parts.exprs.get(e).map_or(25, |e| expr_type(&e.0, &names));
                (TypeId::from_oid(oid), Rule::None)
            }
        };
        self.parts.kinds = self.schema.cols.iter().map(kind).collect();
        let (covers, pred_cols) = covers.map_or((None, Vec::new()), |(c, cols)| (Some(c), cols));
        (self.covers, self.pred_cols) = (covers, pred_cols);
    }

    /// The expressions for the columns as they are now.
    pub fn set_exprs(&mut self, exprs: Vec<RowExpr>) {
        self.parts.exprs = exprs;
    }

    /// Are there two rows with the same key? For an index that was just built.
    pub fn has_duplicate(&self, t: &Table) -> bool {
        let n = self.schema.cols.len();
        let exact = if n > KEY_WORDS { KEY_WORDS - 1 } else { n };
        let all: Vec<usize> = (0..n).collect();
        // Different values can share a word, so the rows decide.
        self.tree.equal_runs(exact, NULL_WORD).into_iter().any(|mut run| {
            // A row can have entries for several of its versions.
            run.sort_unstable();
            run.dedup();
            let mut keys: Vec<Row> = Vec::with_capacity(run.len());
            for r in run {
                let (si, local) = long_row(r);
                let (sh, (b, slot)) = (t.shard(si), split_row(local));
                if sh.blocks[b].is_deleted(slot) {
                    continue;
                }
                let mut row = Row::new();
                sh.read_current(b, slot, &mut row);
                let key: Row = self.schema.cols.iter().map(|c| self.parts.value(&row, *c).into_owned()).collect();
                if !key.iter().any(Value::is_null) && self.covers(&row) {
                    keys.push(key);
                }
            }
            keys.sort_by(|a, b| compare_keys(&all, a, b));
            keys.windows(2).any(|w| w[0].iter().zip(&w[1]).all(|(a, b)| a.same(b)))
        })
    }

    /// Rows that may have exactly this key.
    pub fn candidates(&self, key: Key) -> Vec<u32> {
        let w = self.tree.words();
        let mut out = Vec::new();
        self.tree.scan(&Range { lo: key, nlo: w, hi: key, nhi: w }, false, usize::MAX, &mut out);
        out
    }
}

/// Numbers for a serial column.
#[derive(Debug)]
struct Serial {
    next: i64,
    /// Numbers below this one never come again after a crash, whatever the WAL says about rows.
    logged: i64,
    /// The next number when somebody wrote it down last, or read it.
    settled: i64,
}

/// [`Table::holder`] of a table that is not the one in the catalog any more.
pub const GONE: u64 = u64::MAX;

/// A table in use by a statement. Its columns and the places of its rows stay as they are: whoever changes them makes
/// a new table.
pub struct TableUse {
    table: Arc<Table>,
    /// The statement may change rows.
    writes: bool,
}

impl std::ops::Deref for TableUse {
    type Target = Arc<Table>;
    fn deref(&self) -> &Arc<Table> {
        &self.table
    }
}

impl Drop for TableUse {
    fn drop(&mut self) {
        if self.writes {
            self.table.writers.fetch_sub(1, SeqCst);
        }
    }
}

/// The rows of a table are kept for a transaction that changes its definition: others can read them, but not change
/// them.
pub struct Hold {
    table: Arc<Table>,
    tx: u64,
}

impl Hold {
    pub fn table(&self) -> &Arc<Table> {
        &self.table
    }

    /// Does a statement of somebody else still change rows?
    pub fn has_writers(&self) -> bool {
        self.table.writers.load(SeqCst) > 0
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        let _ = self.table.holder.compare_exchange(self.tx, 0, SeqCst, SeqCst);
    }
}

fn empty_shard(index: usize) -> RwLock<Shard> {
    RwLock::new(Shard::at(index))
}

/// A table that is shared by all sessions.
pub struct Table {
    pub id: u32,
    pub is_temp: bool,
    schema: RwLock<Arc<TableSchema>>,
    /// Shared with the copies that transactions make: a number that one of them has taken is gone for all.
    serial: Arc<Mutex<Serial>>,
    /// Statements that change rows.
    writers: AtomicUsize,
    /// The transaction that has the table for itself: see [`Hold`]. [`GONE`] if another one has taken its place.
    holder: AtomicU64,
    /// Counts these changes. Whoever works without being a user has to look at it after locking a shard.
    layout: AtomicU64,
    shards: Arc<Vec<RwLock<Shard>>>,
    /// Lock this before any shard.
    indexes: RwLock<Vec<Index>>,
    index_count: AtomicUsize,
    /// About how many rows there are. Whoever shares the rows shares this as well.
    rows: Arc<AtomicI64>,
}

impl Table {
    pub fn new(schema: TableSchema) -> Table {
        Table {
            id: schema.id,
            is_temp: schema.is_temp,
            schema: RwLock::new(Arc::new(schema)),
            serial: Arc::new(Mutex::new(Serial { next: 1, logged: 1, settled: 1 })),
            writers: AtomicUsize::new(0),
            holder: AtomicU64::new(0),
            layout: AtomicU64::new(0),
            shards: Arc::new((0..SHARDS).map(empty_shard).collect()),
            indexes: RwLock::default(),
            index_count: AtomicUsize::new(0),
            rows: Arc::default(),
        }
    }

    /// The same table for a transaction that changes its definition or its indexes. The rows are the same ones.
    pub fn fork(&self) -> Table {
        let indexes = self.indexes();
        Table {
            id: self.id,
            is_temp: self.is_temp,
            schema: RwLock::new(self.schema()),
            serial: Arc::clone(&self.serial),
            writers: AtomicUsize::new(0),
            holder: AtomicU64::new(0),
            layout: AtomicU64::new(self.layout()),
            shards: Arc::clone(&self.shards),
            index_count: AtomicUsize::new(indexes.len()),
            indexes: RwLock::new(indexes.clone()),
            rows: Arc::clone(&self.rows),
        }
    }

    /// The same table with a copy of all rows, so that they can be changed or moved without anybody noticing.
    pub fn with_own_rows(&self) -> Table {
        let ways = (self.estimate() / 4096).clamp(1, pool::width().min(16));
        let old = Arc::clone(&self.shards);
        let shards = pool::map(SHARDS, ways, move |i| RwLock::new(read(&old[i]).clone()));
        let rows = Arc::new(AtomicI64::new(self.rows.load(Relaxed)));
        Table { shards: Arc::new(shards), rows, ..self.fork() }
    }

    /// The same table without any rows.
    pub fn without_rows(&self) -> Table {
        let mut t = self.fork();
        t.shards = Arc::new((0..SHARDS).map(empty_shard).collect());
        t.rows = Arc::default();
        t.indexes_mut().iter_mut().for_each(|ix| ix.tree = BPlusTree::new(ix.tree.words()));
        t
    }

    pub fn schema(&self) -> Arc<TableSchema> {
        Arc::clone(&read(&self.schema))
    }

    /// Change the definition.
    pub fn alter<R>(&self, f: impl FnOnce(&mut TableSchema) -> R) -> R {
        let mut s = write(&self.schema);
        f(Arc::make_mut(&mut s))
    }

    #[inline]
    pub fn shard(&self, i: usize) -> RwLockReadGuard<'_, Shard> {
        read(&self.shards[i])
    }

    #[inline]
    pub fn shard_mut(&self, i: usize) -> RwLockWriteGuard<'_, Shard> {
        write(&self.shards[i])
    }

    /// About how many rows there are.
    pub fn estimate(&self) -> usize {
        usize::try_from(self.rows.load(Relaxed)).unwrap_or(0)
    }

    /// So many rows have come, or with a number below zero gone.
    pub fn count(&self, by: i64) {
        self.rows.fetch_add(by, Relaxed);
    }

    /// The exact number of rows in their newest version.
    pub fn live_rows(&self) -> usize {
        (0..SHARDS).map(|i| self.shard(i).live()).sum()
    }

    /// Set the estimate to the exact number.
    pub fn count_rows(&self) {
        self.rows.store(self.live_rows() as i64, Relaxed);
    }

    /// All rows are gone, and the indexes are empty.
    pub fn clear(&self) {
        let mut indexes = self.indexes_mut();
        self.changes();
        (0..SHARDS).for_each(|i| *self.shard_mut(i) = Shard::at(i));
        indexes.iter_mut().for_each(|ix| ix.tree = BPlusTree::new(ix.tree.words()));
        self.rows.store(0, Release);
    }

    // ---- serial columns

    pub fn take_serial(&self) -> i64 {
        let mut s = lock(&self.serial);
        let n = s.next;
        // At the end the last number comes again, and the key refuses it.
        s.next = n.saturating_add(1);
        n
    }

    /// The next number for nextval(). Every 32 of them `log` gets one: numbers below it must not come again after a
    /// crash.
    pub fn take_logged_serial<T>(&self, log: impl FnOnce(i64) -> T) -> (i64, Option<T>) {
        let mut s = lock(&self.serial);
        let n = s.next;
        s.next = n.saturating_add(1);
        if s.next <= s.logged {
            return (n, None);
        }
        s.logged = s.next.saturating_add(31);
        (n, Some(log(s.logged)))
    }

    /// The next number has to be larger than this one.
    pub fn skip_serial(&self, used: i64) {
        let mut s = lock(&self.serial);
        s.next = s.next.max(used.saturating_add(1));
    }

    /// The next number.
    pub fn serial(&self) -> i64 {
        lock(&self.serial).next
    }

    /// The number with which to go on after a restart.
    pub fn saved_serial(&self) -> i64 {
        let s = lock(&self.serial);
        s.next.max(s.logged)
    }

    /// The next number, if it has to be written down before the server ends: some were set aside but not given out, or
    /// were given out for rows that did not stay.
    pub fn give_back_serial(&self) -> Option<i64> {
        let mut s = lock(&self.serial);
        let differs = s.logged > s.next || s.next != s.settled;
        s.logged = s.logged.min(s.next);
        s.settled = s.next;
        differs.then_some(s.next)
    }

    pub fn set_serial(&self, n: i64) {
        *lock(&self.serial) = Serial { next: n.max(1), logged: n.max(1), settled: n.max(1) };
    }

    /// After recovery: what the WAL says is how it stands.
    pub fn settle_serial(&self) {
        let mut s = lock(&self.serial);
        s.settled = s.next;
    }

    // ---- who uses the table

    /// Use the table for a statement. With `writes`, look at [`Table::holder`] afterwards: whoever holds the table does
    /// these two steps the other way round, so that one of the two sees the other.
    pub fn enter(self: &Arc<Self>, writes: bool) -> TableUse {
        if writes {
            self.writers.fetch_add(1, SeqCst);
        }
        TableUse { table: Arc::clone(self), writes }
    }

    /// Another table has taken its place in the catalog.
    pub fn retire(&self) {
        self.holder.store(GONE, SeqCst);
        self.changes();
    }

    /// The transaction that has the table for itself, or 0.
    #[inline]
    pub fn holder(&self) -> u64 {
        self.holder.load(SeqCst)
    }

    /// Keep everybody but transaction `tx` from changing rows. An error with the transaction that does that already.
    pub fn hold(self: &Arc<Self>, tx: u64) -> Result<Hold, u64> {
        self.holder.compare_exchange(0, tx, SeqCst, SeqCst)?;
        // Shortcuts that do not enter the table look at the holder under the lock of a shard.
        for s in self.shards.iter() {
            drop(write(s));
        }
        Ok(Hold { table: Arc::clone(self), tx })
    }

    /// How often the columns or the places of the rows have changed.
    #[inline]
    pub fn layout(&self) -> u64 {
        self.layout.load(Acquire)
    }

    /// Call this before such a change.
    pub fn changes(&self) {
        self.layout.fetch_add(1, AcqRel);
    }

    /// Are there changes that are not committed: of `tx`, and of others?
    pub fn open_changes(&self, tx: u64) -> (bool, bool) {
        let (ours, other) = self.open_change(tx);
        (ours, other.is_some())
    }

    /// The same with one of the other transactions.
    pub fn open_change(&self, tx: u64) -> (bool, Option<u64>) {
        let each = (0..SHARDS).map(|i| self.shard(i).open_changes(tx));
        each.fold((false, None), |a, b| (a.0 || b.0, a.1.or(b.1)))
    }

    // ---- changes of the definition

    /// Append a column with `fill` in every row, or with what `each` returns for a row.
    pub fn add_column(&self, col: ColDef, fill: &Value, mut each: Option<&mut dyn FnMut() -> Value>) {
        self.changes();
        for si in 0..SHARDS {
            match &mut each {
                Some(f) => self.shard_mut(si).add_column(col.ty, fill, Some(&mut **f)),
                None if col.is_serial => {
                    self.shard_mut(si).add_column(col.ty, fill, Some(&mut || Value::Int(self.take_serial())));
                }
                None => self.shard_mut(si).add_column(col.ty, fill, None),
            }
        }
        self.alter(|s| s.cols.push(col));
    }

    /// Remove a column. Indexes that use it have to be gone by now; the others follow their columns.
    pub fn drop_column(&self, col: usize) {
        self.changes();
        let was_key = self.schema().pk_col == Some(col);
        for si in 0..SHARDS {
            let mut sh = self.shard_mut(si);
            sh.drop_column(col);
            if was_key {
                sh.forget_keys();
            }
        }
        self.alter(|s| {
            s.cols.remove(col);
            s.pk_col = s.pk_col.filter(|c| *c != col).map(|c| c - usize::from(c > col));
        });
    }

    /// Give a column another type with the values in `vals`, by shard and position. Rows without one get NULL.
    pub fn retype_column(&self, col: usize, def: ColDef, vals: &Map<(usize, usize), Value>) {
        self.changes();
        for si in 0..SHARDS {
            self.shard_mut(si).retype_column(col, def.ty, |row| vals.get(&(si, row)));
        }
        self.alter(|s| s.cols[col] = def);
    }

    /// The key that divides the rows becomes an ordinary column.
    pub fn drop_key(&self) {
        self.changes();
        (0..SHARDS).for_each(|si| self.shard_mut(si).forget_keys());
        self.alter(|s| {
            if let Some(c) = s.pk_col.take() {
                (s.cols[c].is_pk, s.cols[c].is_unique) = (false, false);
            }
        });
    }

    /// Divide the rows by a new key. Returns the definition and the shards for [`Table::set_key`], or `None` if the key
    /// is not unique or NULL somewhere. Recovery repeats this: the place of a row depends only on the order of the old
    /// places.
    pub fn divide_by(self: &Arc<Self>, key: usize) -> Option<(TableSchema, Vec<Shard>)> {
        let mut schema = TableSchema::clone(&self.schema());
        schema.pk_col = Some(key);
        let c = &mut schema.cols[key];
        (c.is_pk, c.is_unique, c.nullable) = (true, true, false);
        let ways = (self.estimate() / 4096).clamp(1, pool::width());
        let t = Arc::clone(self);
        // First the new shard of every row, then each of these on its own.
        let split = pool::map(SHARDS, ways, move |si| {
            let sh = t.shard(si);
            let mut parts: Vec<Vec<u32>> = vec![Vec::new(); SHARDS];
            for (bi, b) in sh.blocks.iter().enumerate() {
                for slot in (0..b.rows()).filter(|s| !b.is_deleted(*s)) {
                    let to = match (b.cols[key].int(slot), b.cols[key].ty()) {
                        _ if b.cols[key].is_null(slot) => return None,
                        (Some(n), _) => shard_of_key(KeyRef::Int(n)),
                        (None, TypeId::Text) => shard_of_key(KeyRef::Text(b.cols[key].text(slot))),
                        _ => return None,
                    };
                    parts[to].push(local_row(bi, slot) as u32);
                }
            }
            Some(parts)
        });
        let split = Arc::new(split.into_iter().collect::<Option<Vec<_>>>()?);
        let (t, s) = (Arc::clone(self), Arc::new(schema.clone()));
        let shards = pool::map(SHARDS, ways, move |to| {
            let mut new = Shard::at(to);
            if s.cols[key].ty.is_int() {
                new.reserve_int_keys(split.iter().map(|p| p[to].len()).sum());
            }
            for (si, parts) in split.iter().enumerate() {
                let old = t.shard(si);
                for row in &parts[to] {
                    let (b, slot) = split_row(*row as usize);
                    // Every snapshot goes on seeing the rows: they only move.
                    if !new.adopt(&s, &old.blocks[b], slot, 1) {
                        return None;
                    }
                }
            }
            Some(new)
        });
        Some((schema, shards.into_iter().collect::<Option<Vec<_>>>()?))
    }

    /// Put the result of [`Table::divide_by`] in place.
    pub fn set_key(self: &Arc<Self>, schema: TableSchema, shards: Vec<Shard>) {
        self.changes();
        for (si, new) in shards.into_iter().enumerate() {
            *self.shard_mut(si) = new;
        }
        self.alter(|s| *s = schema);
        self.count_rows();
        self.rebuild_indexes();
    }

    // ---- indexes

    /// Does its definition contain one of these names?
    pub fn mentions(&self, names: &[String]) -> bool {
        let hit = |sql: &str| names.iter().any(|n| sql.contains(n));
        let s = self.schema();
        let col =
            |c: &ColDef| hit(c.decl()) || hit(&c.default_expr) || c.generated.as_ref().is_some_and(|g| hit(&g.sql));
        s.cols.iter().any(col)
            || s.checks.iter().any(|c| hit(&c.sql))
            || self.indexes().iter().any(|ix| hit(&ix.schema.pred) || ix.schema.exprs.iter().any(|e| hit(e)))
    }

    #[inline]
    pub fn has_indexes(&self) -> bool {
        self.index_count.load(Acquire) > 0
    }

    pub fn indexes(&self) -> RwLockReadGuard<'_, Vec<Index>> {
        read(&self.indexes)
    }

    pub fn indexes_mut(&self) -> RwLockWriteGuard<'_, Vec<Index>> {
        write(&self.indexes)
    }

    /// Call this after the list of indexes has changed, with the lock.
    pub fn counted(&self, list: &[Index]) {
        self.index_count.store(list.len(), Release);
    }

    /// Enter a row into an index. Once entries that are out of date dominate, it is built again.
    pub fn index_row(self: &Arc<Self>, ix: &mut Index, key: Key, shard: usize, row: usize) {
        ix.tree.insert(key, short_row(shard, row));
        if ix.tree.len() > ix.limit {
            self.fill(ix, true);
        }
    }

    /// The same for many rows in the order of their keys.
    pub fn index_rows(self: &Arc<Self>, ix: &mut Index, entries: &[(Key, u32)]) {
        ix.tree.insert_sorted(entries);
        if ix.tree.len() > ix.limit {
            // Entries that are out of date are not worth more than the others.
            let live = self.estimate();
            if ix.tree.len() > live * 2 + 4096 {
                self.fill(ix, true);
            } else {
                ix.limit = (ix.tree.len() * 2).max(4096);
            }
        }
    }

    /// Build all indexes from the rows.
    pub fn rebuild_indexes(self: &Arc<Self>) {
        // One after the other: all at once need a third more memory.
        for ix in self.indexes_mut().iter_mut() {
            self.fill(ix, true);
        }
    }

    /// Build an index from the rows as they are, and with `history` also from older versions that somebody may still
    /// see.
    pub fn fill(self: &Arc<Self>, ix: &mut Index, history: bool) {
        let words = ix.tree.words();
        let ints = ix.schema.cols.len() == 1 && ix.schema.exprs.is_empty() && ix.kinds()[0].0.is_int() && !history;
        let parts = ix.parts.clone();
        ix.tree = if words == 1 {
            self.build(words, move |t, si, out: &mut Vec<(i64, u32)>| {
                if ints {
                    int_entries(&t.shard(si), si, parts.cols[0], out)
                } else {
                    entries(&t.shard(si), si, &parts, history, |k| k[0], out)
                }
            })
        } else if words == 2 {
            self.build(words, move |t, si, out: &mut Vec<([i64; 2], u32)>| {
                entries(&t.shard(si), si, &parts, history, |k| [k[0], k[1]], out)
            })
        } else {
            self.build(words, move |t, si, out: &mut Vec<(Key, u32)>| {
                entries(&t.shard(si), si, &parts, history, |k| k, out)
            })
        };
        ix.limit = (ix.tree.len() * 2).max(4096);
    }

    /// Collect the entries of all shards, divide them among the threads by their keys, and sort and pack each part.
    fn build<K: IndexKey>(
        self: &Arc<Self>,
        words: usize,
        collect: impl Fn(&Table, usize, &mut Vec<(K, u32)>) + Send + Sync + 'static,
    ) -> BPlusTree {
        // Below this, one thread is done before the others have begun.
        let ways = (self.estimate() / 4096).clamp(1, pool::width().min(32));
        let (t, each) = (Arc::clone(self), self.estimate() / ways);
        let room = move || Vec::with_capacity(each + each / 8);
        let mut runs = pool::fold(SHARDS, ways, room, move |out, si| collect(&t, si, out), |out| out);
        let n: usize = runs.iter().map(Vec::len).sum();
        if ways == 1 || n < 16_384 {
            let mut all = runs.pop().unwrap_or_default();
            runs.into_iter().for_each(|r| all.extend(r));
            all.sort_unstable();
            all.dedup();
            return BPlusTree::from_leaves(words, all.chunks(LEAF_CAP).map(|c| K::pack(words, c)).collect());
        }
        // A row whose key came back has the same entry twice.
        let leaves = split_sort(runs, ways, Ord::cmp, move |mut part: Vec<(K, u32)>| {
            part.dedup();
            part.chunks(LEAF_CAP).map(|c| K::pack(words, c)).collect::<Vec<_>>()
        });
        BPlusTree::from_leaves(words, leaves.into_iter().flatten().collect())
    }
}

/// Keys of an index with one word, or with several.
trait IndexKey: Copy + Ord + Send + Sync + 'static {
    fn pack(words: usize, entries: &[(Self, u32)]) -> Leaf;
}

impl IndexKey for i64 {
    fn pack(_: usize, entries: &[(i64, u32)]) -> Leaf {
        Leaf::pack_one(entries)
    }
}

/// Only as many words as the index has: then millions of entries need much less room while they are sorted.
impl<const N: usize> IndexKey for [i64; N] {
    fn pack(words: usize, entries: &[([i64; N], u32)]) -> Leaf {
        let whole = |k: &[i64; N]| {
            let mut key = [0; KEY_WORDS];
            key[..N].copy_from_slice(k);
            key
        };
        Leaf::pack_keys(words, entries.iter().map(|(k, row)| (whole(k), *row)))
    }
}

/// Entries of a shard for an index over one integer column.
fn int_entries(s: &Shard, si: usize, col: usize, out: &mut Vec<(i64, u32)>) {
    for (bi, b) in s.blocks.iter().enumerate() {
        let c = &b.cols[col];
        out.reserve(b.rows());
        out.extend(
            (0..b.rows())
                .filter(|r| !b.is_gone(*r))
                .map(|r| (c.int(r).map_or(NULL_WORD, |n| n.min(NULL_WORD - 1)), short_row(si, local_row(bi, r)))),
        );
    }
}

/// Entries of a shard for any index.
fn entries<K>(s: &Shard, si: usize, parts: &Parts, history: bool, take: impl Fn(Key) -> K, out: &mut Vec<(K, u32)>) {
    let cols = &parts.reads;
    let mut row: Row = Vec::new();
    for (bi, b) in s.blocks.iter().enumerate() {
        row.resize(b.cols.len(), Value::Null);
        for r in 0..b.rows() {
            if b.is_gone(r) && !(history && b.undo(r) != 0) {
                continue;
            }
            let id = short_row(si, local_row(bi, r));
            cols.iter().for_each(|c| row[*c] = b.cols[*c].get(r));
            let mut last = parts.key_of(&row);
            out.push((take(last), id));
            if history && b.undo(r) != 0 {
                s.each_older(bi, r, &mut row, |old| {
                    let k = parts.key_of(old);
                    if k != last {
                        out.push((take(k), id));
                        last = k;
                    }
                });
            }
        }
    }
}

/// Order of two rows by some columns, for finding duplicates.
pub fn compare_keys(cols: &[usize], a: &[Value], b: &[Value]) -> Ordering {
    let each = cols.iter().map(|c| crate::value::compare_for_sort(&a[*c], &b[*c], false));
    each.fold(Ordering::Equal, Ordering::then)
}

/// Block and slot of a position that an index gave, unless the row is gone for everybody.
#[inline]
pub fn locate(s: &Shard, row: usize) -> Option<(usize, usize)> {
    s.locate(row).filter(|(b, r)| !s.blocks[*b].is_gone(*r) || s.blocks[*b].undo(*r) != 0)
}

/// Position of a row in its shard, split up.
#[inline]
pub fn split_row(row: usize) -> (usize, usize) {
    (block_of(row), slot_of(row))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::hash_u64;
    use crate::schema::{ColDef, IndexKind};
    use crate::shard::View;

    fn table(tys: &[(TypeId, &str)]) -> Arc<Table> {
        let col = |(i, (ty, decl)): (usize, &(TypeId, &str))| {
            let mut c = ColDef::new(format!("c{i}"), *ty);
            c.set_decl(decl);
            c
        };
        let cols = tys.iter().enumerate().map(col).collect();
        Arc::new(Table::new(TableSchema::new(1, "t", cols, None)))
    }

    fn index(t: &Table, cols: &[usize]) -> Index {
        let s = IndexSchema {
            id: 1,
            name: "i".into(),
            table_id: 1,
            table_name: "t".into(),
            cols: cols.to_vec(),
            unique: false,
            kind: IndexKind::BTree,
            primary: false,
            pred: String::new(),
            exprs: Vec::new(),
            plain: false,
            order: Vec::new(),
        };
        Index::new(s, &t.schema(), None, Vec::new())
    }

    fn rows_in_order(ix: &Index) -> Vec<u32> {
        let mut out = Vec::new();
        ix.tree.scan(&Range { lo: [0; 4], nlo: 0, hi: [0; 4], nhi: 0 }, false, usize::MAX, &mut out);
        out
    }

    #[test]
    fn words_follow_the_order_of_values() {
        let num = |s: &str| Value::Num(s.into());
        let sets: Vec<(TypeId, Rule, Vec<Value>)> = vec![
            (TypeId::Int8, Rule::None, vec![Value::Int(i64::MIN), Value::Int(-1), Value::Int(0), Value::Int(i64::MAX)]),
            (
                TypeId::Float8,
                Rule::None,
                [f64::NEG_INFINITY, -1.5, -0.0, 0.0, 1e-300, 2.0, f64::INFINITY, f64::NAN].map(Value::Float).to_vec(),
            ),
            (
                TypeId::Numeric,
                Rule::None,
                ["-1e30", "-5.5", "0", "0.001", "5", "12345678901234567890", "Infinity", "NaN"].map(num).to_vec(),
            ),
            (
                TypeId::Numeric,
                Rule::Numeric(10, 2),
                ["-99999999", "-1.01", "-1.005", "1.00", "1.001", "99999999.99", "1e30", "NaN"].map(num).to_vec(),
            ),
            (TypeId::Bool, Rule::None, vec![Value::Bool(false), Value::Bool(true)]),
        ];
        for (ty, rule, vals) in sets {
            let words: Vec<i64> = vals.iter().map(|v| key_word(v, ty, rule)).collect();
            assert!(words.is_sorted(), "{vals:?} {words:?}");
            assert!(words.iter().all(|w| *w < NULL_WORD));
            assert_eq!(key_word(&Value::Null, ty, rule), NULL_WORD);
        }
        let texts: Vec<i64> = ["", "a", "ab", "abcd", "b", "ä"]
            .map(|s| key_word(&Value::text(s), TypeId::Text, Rule::None) & order_mask(TypeId::Text))
            .to_vec();
        assert!(texts.is_sorted());
    }

    #[test]
    fn large_indexes_are_built_in_order() {
        let t = table(&[(TypeId::Int8, ""), (TypeId::Text, ""), (TypeId::Numeric, "numeric(8,2)"), (TypeId::Int4, "")]);
        let schema = t.schema();
        for i in 0..40_000u64 {
            let h = hash_u64(i);
            let n = |k: u64| (h >> k) as i64;
            let row = [
                if h % 50 == 0 { Value::Null } else { Value::Int(if h % 7 == 0 { n(1) } else { n(40) % 1000 }) },
                Value::text(format!("t{}", n(50))),
                Value::Num(crate::numeric::scaled_text(n(45) % 1_000_000, 2).into()),
                Value::Int(n(60)),
            ];
            t.shard_mut(h as usize % SHARDS).insert(&schema, &row, 0, 1);
        }
        t.count_rows();
        for cols in [vec![0], vec![3], vec![2], vec![1, 0], vec![3, 2, 0], vec![0, 1, 2, 3, 0]] {
            let mut ix = index(&t, &cols);
            t.fill(&mut ix, false);
            let order = rows_in_order(&ix);
            assert_eq!(order.len(), 40_000);
            assert_eq!(order.iter().collect::<std::collections::BTreeSet<_>>().len(), 40_000);
            let mut row = Row::new();
            let keys: Vec<Key> = order
                .iter()
                .map(|r| {
                    let (si, at) = long_row(*r);
                    let (b, s) = split_row(at);
                    t.shard(si).read_current(b, s, &mut row);
                    ix.key_of(&row)
                })
                .collect();
            assert!(keys.is_sorted(), "{cols:?}");
            // The same index from single entries.
            let mut grown = index(&t, &cols);
            keys.iter().zip(&order).step_by(37).for_each(|(k, r)| grown.tree.insert(*k, *r));
            assert_eq!(rows_in_order(&grown), order.iter().step_by(37).copied().collect::<Vec<_>>());
        }
    }

    #[test]
    fn history_has_an_entry_for_every_version() {
        let t = table(&[(TypeId::Int4, "")]);
        let schema = t.schema();
        {
            let mut s = t.shard_mut(3);
            let r = s.insert(&schema, &[Value::Int(1)], 0, 1);
            s.update(r, 0, &Value::Int(2), 0, 2);
            s.update(r, 0, &Value::Int(3), 5, 0);
            let gone = s.insert(&schema, &[Value::Int(9)], 0, 1);
            s.delete(&schema, gone, 6, 0);
            s.commit(gone, 6, 3);
            assert_eq!(s.read(0, 0, 0, View { tx: 0, snap: 1 }).as_i64(), Some(1));
        }
        let mut ix = index(&t, &[0]);
        t.fill(&mut ix, false);
        assert_eq!(ix.tree.len(), 1);
        t.fill(&mut ix, true);
        let found: Vec<usize> = [1, 2, 3, 9].map(|k| ix.candidates([k, 0, 0, 0]).len()).to_vec();
        assert_eq!(found, [1, 1, 1, 1]);
    }

    #[test]
    fn serial_numbers() {
        let t = table(&[(TypeId::Int8, "")]);
        assert_eq!((t.take_serial(), t.take_serial()), (1, 2));
        t.skip_serial(10);
        t.skip_serial(4);
        assert_eq!(t.take_serial(), 11);
        t.set_serial(i64::MAX);
        assert_eq!((t.take_serial(), t.take_serial()), (i64::MAX, i64::MAX));
    }
}
