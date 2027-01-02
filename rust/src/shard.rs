//! Rows of a part of a table, with the older versions that running transactions can still see.
//!
//! A change happens in place. What was there before goes to the undo log, where rollback and older snapshots find it.

use crate::column::Column;
use crate::hash::Map;
use crate::keymap::KeyMap;
use crate::schema::{TableSchema, TypeId};
use crate::text::Str;
use crate::value::{Row, Value};

const BLOCK_SHIFT: usize = 12;
/// Rows per block.
pub const BLOCK_SIZE: usize = 1 << BLOCK_SHIFT;

/// So many rows of a bulk load at once make a block of their own. Fewer go to the end of the last one.
pub const MOST_IN_TAIL: usize = 1024;

/// Position of a row in its shard.
#[inline]
pub fn local_row(block: usize, slot: usize) -> usize {
    block << BLOCK_SHIFT | slot
}

#[inline]
pub fn block_of(local: usize) -> usize {
    local >> BLOCK_SHIFT
}

#[inline]
pub fn slot_of(local: usize) -> usize {
    local & (BLOCK_SIZE - 1)
}

/// The change was committed.
pub const COMMITTED: u8 = 1;
/// The row is gone, or will be when its transaction commits.
pub const DELETED: u8 = 2;
/// The row has a change that is not committed yet.
pub const LOCKED: u8 = 4;

/// What a statement can see: everything committed until `snap`, and what transaction `tx` did itself. 0 is no
/// transaction.
#[derive(Clone, Copy, Debug)]
pub struct View {
    pub tx: u64,
    pub snap: u64,
}

/// How a row looks to a [`View`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sight {
    /// Not at all.
    Hidden,
    /// As it is stored.
    Current,
    /// As it was: the undo log has the values.
    Older,
}

/// Up to [`BLOCK_SIZE`] rows, column by column.
#[derive(Clone, Debug)]
pub struct Block {
    pub cols: Vec<Column>,
    flags: Vec<u8>,
    /// Commit time of each row; empty if all have `newest`.
    times: Vec<u64>,
    /// Commit time of the newest change.
    newest: u64,
    /// Transaction that locks each row; empty if it is `owner` for all.
    owners: Vec<u64>,
    owner: u64,
    /// Newest entry of each row in the undo log; empty if none has one.
    undo: Vec<u32>,
    /// Rows with changes that are not committed.
    dirty: usize,
    deleted: usize,
    /// So many values have been replaced or are gone since the bounds of the columns were exact.
    worn: usize,
}

/// So many of them make it worth looking at all rows of a block again.
const WORN: usize = 32;

impl Block {
    fn new(schema: &TableSchema, cap: usize) -> Block {
        Block {
            cols: schema.cols.iter().map(|c| Column::new(c.ty, cap)).collect(),
            flags: Vec::with_capacity(cap),
            times: Vec::new(),
            newest: 0,
            owners: Vec::new(),
            owner: 0,
            undo: Vec::new(),
            dirty: 0,
            deleted: 0,
            worn: 0,
        }
    }

    /// Make the bounds of the columns exact again. Everybody has to see the same rows in the block.
    fn tighten(&mut self) {
        let flags = &self.flags;
        self.cols.iter_mut().for_each(|c| c.tighten(|s| flags[s] & (DELETED | LOCKED) == DELETED));
        self.worn = 0;
    }

    /// Number of slots in use, with deleted rows.
    #[inline]
    pub fn rows(&self) -> usize {
        self.flags.len()
    }

    #[inline]
    pub fn flags(&self, slot: usize) -> u8 {
        self.flags[slot]
    }

    /// Is this row deleted in its newest version?
    #[inline]
    pub fn is_deleted(&self, slot: usize) -> bool {
        self.flags[slot] & DELETED != 0
    }

    /// Is this row deleted for everybody?
    #[inline]
    pub fn is_gone(&self, slot: usize) -> bool {
        self.flags[slot] & (DELETED | LOCKED) == DELETED
    }

    #[inline]
    pub fn time(&self, slot: usize) -> u64 {
        if self.times.is_empty() { self.newest } else { self.times[slot] }
    }

    #[inline]
    pub fn owner(&self, slot: usize) -> u64 {
        if self.owners.is_empty() { self.owner } else { self.owners[slot] }
    }

    /// Newest entry of a row in the undo log, 0 for none.
    #[inline]
    pub fn undo(&self, slot: usize) -> usize {
        self.undo.get(slot).map_or(0, |u| *u as usize)
    }

    /// Are there changes that are not committed?
    #[inline]
    pub fn is_dirty(&self) -> bool {
        self.dirty > 0
    }

    pub fn newest(&self) -> u64 {
        self.newest
    }

    /// Does everybody with this snapshot see every row as it is stored?
    #[inline]
    pub fn all_visible(&self, snap: u64) -> bool {
        self.dirty == 0 && self.deleted == 0 && snap >= self.newest
    }

    fn set_time(&mut self, slot: usize, t: u64) {
        if self.times.is_empty() {
            if t == self.newest {
                return;
            }
            self.times = vec![self.newest; self.rows()];
        }
        self.times[slot] = t;
        self.newest = self.newest.max(t);
    }

    fn set_owner(&mut self, slot: usize, tx: u64) {
        if self.owners.is_empty() {
            if tx == self.owner {
                return;
            }
            self.owners = vec![self.owner; self.rows()];
        }
        self.owners[slot] = tx;
    }

    fn set_undo(&mut self, slot: usize, u: usize) {
        if self.undo.is_empty() {
            if u == 0 {
                return;
            }
            self.undo = vec![0; self.rows()];
        }
        self.undo[slot] = u as u32;
    }

    /// Everything about a row except for its values.
    fn push_state(&mut self, time: u64, flags: u8, owner: u64, undo: usize) {
        let n = self.rows();
        if n == 0 {
            (self.newest, self.owner) = (time, owner);
        }
        if !self.times.is_empty() || time != self.newest {
            self.times.resize(n, self.newest);
            self.times.push(time);
            self.newest = self.newest.max(time);
        }
        if !self.owners.is_empty() || owner != self.owner {
            self.owners.resize(n, self.owner);
            self.owners.push(owner);
        }
        if !self.undo.is_empty() || undo != 0 {
            self.undo.resize(n, 0);
            self.undo.push(undo as u32);
        }
        self.flags.push(flags);
    }

    /// Set a row to a committed state.
    fn settle(&mut self, slot: usize, time: u64, flags: u8) {
        self.set_time(slot, time);
        self.set_owner(slot, 0);
        self.flags[slot] = flags;
    }

    /// A row has no changes any more that are not committed.
    fn cleaned(&mut self) {
        self.dirty = self.dirty.saturating_sub(1);
        if self.dirty == 0 {
            self.owner = 0;
            self.owners = Vec::new();
        }
    }

    fn has_room(&self, vals: &[Value]) -> bool {
        self.cols.iter().zip(vals).all(|(c, v)| c.has_room(v))
    }
}

/// What an entry of the undo log takes back.
#[derive(Clone, Debug)]
enum Change {
    /// The entry is free.
    Nothing,
    Insert,
    Update {
        col: usize,
        old: Value,
    },
    /// An update of a column that was dropped since. Only the state of the row still matters.
    Dropped,
    /// The row was only locked.
    Lock,
    Delete,
}

#[derive(Clone, Debug)]
struct Undo {
    change: Change,
    row: usize,
    /// State of the row before the change.
    time: u64,
    flags: u8,
    /// Older entry of the same row, 0 for none.
    prev: usize,
    tx: u64,
}

impl Undo {
    const FREE: Undo = Undo { change: Change::Nothing, row: 0, time: 0, flags: 0, prev: 0, tx: 0 };

    /// Does a snapshot see the version that this entry brings back?
    #[inline]
    fn visible(&self, snap: u64) -> bool {
        self.flags & COMMITTED != 0 && self.time <= snap
    }
}

/// One of the parts of a table.
#[derive(Clone, Debug, Default)]
pub struct Shard {
    /// Its number in the table.
    pub index: usize,
    pub blocks: Vec<Block>,
    /// Slots of rows nobody can see any more.
    free: Vec<usize>,
    /// Position 0 stays unused: it stands for the end of a chain.
    undo: Vec<Undo>,
    undo_free: Vec<usize>,
    /// Number of entries at which the next clean-up pays off.
    undo_limit: usize,
    /// Deleted rows with the time of their deletion. Their slots get free once no snapshot sees them.
    dead: Vec<(usize, u64)>,
    keys: KeyMap,
    text_keys: Map<Str, usize>,
    /// Row that took over the key of a deleted one -> the deleted one. Older snapshots find that through here.
    replaced: Map<usize, usize>,
    live: usize,
    /// The sum of [`Block::worn`], and from where on a clean-up should see to that.
    worn: usize,
    worn_limit: usize,
}

/// Value of an integer or text key.
#[derive(Clone, Copy, Debug)]
pub enum KeyRef<'a> {
    Int(i64),
    Text(&'a [u8]),
}

impl<'a> KeyRef<'a> {
    /// `None` for values that no such key has.
    #[inline]
    pub fn of(v: &'a Value) -> Option<KeyRef<'a>> {
        match v {
            Value::Int(n) => Some(KeyRef::Int(*n)),
            Value::Text(s) => Some(KeyRef::Text(s.as_bytes())),
            _ => None,
        }
    }
}

impl Shard {
    /// An empty one with this number.
    pub fn at(index: usize) -> Shard {
        Shard { index, ..Shard::default() }
    }

    /// Number of rows in their newest version.
    pub fn live(&self) -> usize {
        self.live
    }

    /// The block and slot of a position, unless it is behind the last row.
    #[inline]
    pub fn locate(&self, row: usize) -> Option<(usize, usize)> {
        let (b, s) = (block_of(row), slot_of(row));
        (self.blocks.get(b)?.rows() > s).then_some((b, s))
    }

    // ---- keys

    /// The newest row with this key. It may be deleted or not committed.
    #[inline]
    pub fn find_key(&self, key: KeyRef) -> Option<usize> {
        match key {
            KeyRef::Int(n) => self.keys.get(n),
            KeyRef::Text(s) => self.text_keys.get(s).copied(),
        }
    }

    /// The row with this key that `view` sees, and how it sees it.
    #[inline]
    pub fn look_up(&self, key: KeyRef, view: View) -> Option<(usize, Sight)> {
        let mut row = self.find_key(key)?;
        loop {
            match self.sight(block_of(row), slot_of(row), view) {
                Sight::Hidden => row = *self.replaced.get(&row)?,
                s => return Some((row, s)),
            }
        }
    }

    /// Call `f` with all rows that have or had this key and that somebody may still see.
    pub fn each_with_key(&self, key: KeyRef, mut f: impl FnMut(usize)) {
        let mut next = self.find_key(key);
        while let Some(row) = next {
            f(row);
            next = self.replaced.get(&row).copied();
        }
    }

    pub fn reserve_int_keys(&mut self, more: usize) {
        self.keys.reserve(more);
    }

    /// The key of a row as it is stored.
    fn key_of(&self, schema: &TableSchema, row: usize) -> Value {
        schema.pk_col.map_or(Value::Null, |c| self.blocks[block_of(row)].cols[c].get(slot_of(row)))
    }

    fn set_key(&mut self, key: &Value, row: usize) -> Option<usize> {
        match key {
            Value::Int(n) => self.keys.insert(*n, row),
            Value::Text(s) => self.text_keys.insert(s.clone(), row),
            _ => None,
        }
    }

    fn add_key(&mut self, schema: &TableSchema, row: usize) {
        let key = self.key_of(schema, row);
        if let Some(old) = self.set_key(&key, row)
            && old != row
        {
            self.replaced.insert(row, old);
        }
    }

    /// Remove a row from the chain of rows that had its key.
    fn remove_key(&mut self, schema: &TableSchema, row: usize) {
        let key = self.key_of(schema, row);
        let Some(mut at) = KeyRef::of(&key).and_then(|k| self.find_key(k)) else { return };
        let older = self.replaced.remove(&row);
        if at == row {
            match (older, &key) {
                (Some(o), _) => {
                    self.set_key(&key, o);
                }
                (None, Value::Int(n)) => {
                    self.keys.remove(*n);
                }
                (None, Value::Text(s)) => {
                    self.text_keys.remove(s);
                }
                _ => {}
            }
            return;
        }
        while let Some(next) = self.replaced.get(&at).copied() {
            if next == row {
                match older {
                    Some(o) => self.replaced.insert(at, o),
                    None => self.replaced.remove(&at),
                };
                return;
            }
            at = next;
        }
    }

    // ---- reading

    /// How `view` sees a row.
    #[inline]
    pub fn sight(&self, block: usize, slot: usize, view: View) -> Sight {
        let b = &self.blocks[block];
        let f = b.flags[slot];
        if f == COMMITTED && b.time(slot) <= view.snap {
            return Sight::Current;
        }
        if view.tx != 0 && b.owner(slot) == view.tx {
            return if f & DELETED == 0 { Sight::Current } else { Sight::Hidden };
        }
        self.older_sight(b, slot, f, view)
    }

    fn older_sight(&self, b: &Block, slot: usize, f: u8, view: View) -> Sight {
        if f & (COMMITTED | LOCKED) == COMMITTED && b.time(slot) <= view.snap {
            // Committed and not as stored: it is deleted.
            return Sight::Hidden;
        }
        let mut u = b.undo(slot);
        while u != 0 {
            let e = &self.undo[u];
            if e.visible(view.snap) {
                return if e.flags & DELETED == 0 { Sight::Older } else { Sight::Hidden };
            }
            u = e.prev;
        }
        Sight::Hidden
    }

    /// A value of a row that `view` sees.
    pub fn read(&self, block: usize, slot: usize, col: usize, view: View) -> Value {
        let b = &self.blocks[block];
        let f = b.flags[slot];
        let own = view.tx != 0 && b.owner(slot) == view.tx;
        let mut older = None;
        if !own && !(f & (COMMITTED | LOCKED) == COMMITTED && b.time(slot) <= view.snap) {
            let mut u = b.undo(slot);
            while u != 0 {
                let e = &self.undo[u];
                if let Change::Update { col: c, old } = &e.change
                    && *c == col
                {
                    older = Some(old);
                }
                if e.visible(view.snap) {
                    break;
                }
                u = e.prev;
            }
        }
        older.cloned().unwrap_or_else(|| b.cols[col].get(slot))
    }

    /// Call `f` for every row of a block that `view` sees.
    #[inline]
    pub fn each_visible(&self, bi: usize, view: View, mut f: impl FnMut(usize, Sight)) {
        for slot in 0..self.blocks[bi].rows() {
            let s = self.sight(bi, slot, view);
            if s != Sight::Hidden {
                f(slot, s);
            }
        }
    }

    /// The integer of a row that `view` sees in this way.
    #[inline]
    pub fn read_int(&self, block: usize, slot: usize, col: usize, view: View, sight: Sight) -> Option<i64> {
        if sight == Sight::Current {
            self.blocks[block].cols[col].int(slot)
        } else {
            self.read(block, slot, col, view).stored_int()
        }
    }

    /// All values of a row that `view` sees.
    pub fn read_row(&self, block: usize, slot: usize, view: View, out: &mut Row) {
        out.clear();
        let n = self.blocks[block].cols.len();
        if self.sight(block, slot, view) == Sight::Current {
            out.extend(self.blocks[block].cols.iter().map(|c| c.get(slot)));
        } else {
            out.extend((0..n).map(|c| self.read(block, slot, c, view)));
        }
    }

    /// All values of a row as they are stored.
    pub fn read_current(&self, block: usize, slot: usize, out: &mut Row) {
        out.clear();
        out.extend(self.blocks[block].cols.iter().map(|c| c.get(slot)));
    }

    /// Go through the committed versions of a row, newest first, that the undo log still has. `row` holds the values
    /// as they are stored and is changed to each older version.
    pub fn each_older(&self, block: usize, slot: usize, row: &mut [Value], mut f: impl FnMut(&[Value])) {
        let mut u = self.blocks[block].undo(slot);
        while u != 0 {
            let e = &self.undo[u];
            if let Change::Update { col, old } = &e.change {
                row[*col] = old.clone();
            }
            if e.flags & COMMITTED != 0 {
                f(row);
            }
            u = e.prev;
        }
    }

    // ---- writing

    fn push_undo(&mut self, entry: Undo) -> usize {
        if let Some(u) = self.undo_free.pop() {
            self.undo[u] = entry;
            return u;
        }
        if self.undo.is_empty() {
            self.undo.push(Undo::FREE);
        }
        self.undo.push(entry);
        self.undo.len() - 1
    }

    fn free_undo(&mut self, u: usize) -> Undo {
        self.undo_free.push(u);
        std::mem::replace(&mut self.undo[u], Undo::FREE)
    }

    /// The first block grows with the table. In a table that has filled one, the next will be full as well.
    fn add_block(&mut self, schema: &TableSchema) {
        let cap = if self.blocks.is_empty() { 16 } else { BLOCK_SIZE };
        self.blocks.push(Block::new(schema, cap));
    }

    /// The last block, or a new one if it is full.
    fn tail(&mut self, schema: &TableSchema, fits: impl Fn(&Block) -> bool) -> usize {
        if !self.blocks.last().is_some_and(|b| b.rows() < BLOCK_SIZE && fits(b)) {
            if let Some(b) = self.blocks.last_mut() {
                b.cols.iter_mut().for_each(Column::seal);
            }
            self.add_block(schema);
        }
        self.blocks.len() - 1
    }

    /// Insert a row and return its position. It is committed at `time`, or locked by `tx` if that is 0.
    pub fn insert(&mut self, schema: &TableSchema, vals: &[Value], tx: u64, time: u64) -> usize {
        let reuse = self.free.last().is_some_and(|r| self.blocks[block_of(*r)].has_room(vals));
        let row = match if reuse { self.free.pop() } else { None } {
            Some(row) => {
                let b = &mut self.blocks[block_of(row)];
                let slot = slot_of(row);
                b.cols.iter_mut().zip(vals).for_each(|(c, v)| c.set(slot, v));
                b.deleted -= usize::from(b.flags[slot] & DELETED != 0);
                b.set_undo(slot, 0);
                b.settle(slot, time, COMMITTED);
                row
            }
            None => {
                let bi = self.tail(schema, |b| b.has_room(vals));
                let b = &mut self.blocks[bi];
                b.cols.iter_mut().zip(vals).for_each(|(c, v)| c.push(v));
                b.push_state(time, if time > 0 { COMMITTED } else { LOCKED }, if time > 0 { 0 } else { tx }, 0);
                local_row(bi, b.rows() - 1)
            }
        };
        if time == 0 {
            let u = self.push_undo(Undo { change: Change::Insert, row, time: 0, flags: DELETED, prev: 0, tx });
            let b = &mut self.blocks[block_of(row)];
            b.flags[slot_of(row)] = LOCKED;
            b.set_owner(slot_of(row), tx);
            b.set_undo(slot_of(row), u);
            b.dirty += 1;
        }
        self.live += 1;
        self.add_key(schema, row);
        row
    }

    /// Append a row of a bulk load: `fill` adds one value to each column. Nothing goes to the undo log; rolling back
    /// takes [`Shard::rollback_bulk`]. `sizes` are the lengths of its texts.
    pub fn append_bulk(
        &mut self,
        schema: &TableSchema,
        tx: u64,
        sizes: &[usize],
        fill: impl FnOnce(&mut [Column]),
    ) -> usize {
        let bi = self.tail(schema, |b| b.cols.iter().zip(sizes).all(|(c, n)| c.has_room_for(*n)));
        let b = &mut self.blocks[bi];
        fill(&mut b.cols);
        b.push_state(0, LOCKED, tx, 0);
        b.dirty += 1;
        self.live += 1;
        local_row(bi, self.blocks[bi].rows() - 1)
    }

    /// Take over finished columns as a new block, locked by `tx`. Returns its number.
    pub fn adopt_block(&mut self, mut cols: Vec<Column>, rows: usize, tx: u64) -> usize {
        cols.iter_mut().for_each(Column::seal);
        self.blocks.push(Block {
            cols,
            flags: vec![LOCKED; rows],
            times: Vec::new(),
            newest: 0,
            owners: Vec::new(),
            owner: tx,
            undo: Vec::new(),
            dirty: rows,
            deleted: 0,
            worn: 0,
        });
        self.live += rows;
        self.blocks.len() - 1
    }

    /// Does the next row of a bulk load go to this slot of this block?
    pub fn fits_behind(&self, bi: usize, slot: usize, sizes: &[usize]) -> bool {
        let fits = |b: &Block| b.rows() == slot && b.cols.iter().zip(sizes).all(|(c, n)| c.has_room_for(*n));
        slot < BLOCK_SIZE && bi + 1 == self.blocks.len() && self.blocks.last().is_some_and(fits)
    }

    /// Enter the key of a row of a bulk load.
    pub fn set_bulk_key(&mut self, schema: &TableSchema, row: usize) {
        self.add_key(schema, row);
    }

    /// Is there room to change a row like this? Ask before the change goes to the WAL.
    pub fn can_update(&self, row: usize, col: usize, v: &Value) -> bool {
        self.blocks[block_of(row)].cols[col].has_room(v)
    }

    /// Change a value. The old one stays for older snapshots and for rollback. The change is committed at `time`, or
    /// the row is locked by `tx` if that is 0.
    pub fn update(&mut self, row: usize, col: usize, v: &Value, tx: u64, time: u64) {
        let (bi, slot) = (block_of(row), slot_of(row));
        let b = &self.blocks[bi];
        let before = b.flags[slot];
        let change = Change::Update { col, old: b.cols[col].get(slot) };
        let u = self.push_undo(Undo { change, row, time: b.time(slot), flags: before, prev: b.undo(slot), tx });
        let b = &mut self.blocks[bi];
        b.cols[col].set(slot, v);
        b.set_undo(slot, u);
        self.wear(bi, 1);
        let b = &mut self.blocks[bi];
        if time > 0 {
            b.settle(slot, time, COMMITTED);
            return;
        }
        b.flags[slot] = LOCKED;
        b.set_owner(slot, tx);
        b.dirty += usize::from(before & LOCKED == 0);
    }

    /// Lock a row without changing it.
    pub fn lock(&mut self, row: usize, tx: u64) {
        let (bi, slot) = (block_of(row), slot_of(row));
        let b = &self.blocks[bi];
        let before = b.flags[slot];
        let u = self.push_undo(Undo {
            change: Change::Lock,
            row,
            time: b.time(slot),
            flags: before,
            prev: b.undo(slot),
            tx,
        });
        let b = &mut self.blocks[bi];
        b.set_undo(slot, u);
        b.flags[slot] = before & DELETED | LOCKED;
        b.set_owner(slot, tx);
        b.dirty += usize::from(before & LOCKED == 0);
    }

    /// If `tx` did nothing but lock the row, it is as it was before.
    fn unlock(&mut self, row: usize, tx: u64) -> bool {
        let (bi, slot) = (block_of(row), slot_of(row));
        let first = self.blocks[bi].undo(slot);
        let (mut u, mut last) = (first, 0);
        while u != 0 && self.undo[u].tx == tx {
            if !matches!(self.undo[u].change, Change::Lock) {
                return false;
            }
            (last, u) = (u, self.undo[u].prev);
        }
        if last == 0 {
            return false;
        }
        let (time, flags) = (self.undo[last].time, self.undo[last].flags);
        let b = &mut self.blocks[bi];
        b.settle(slot, time, flags);
        b.set_undo(slot, u);
        b.cleaned();
        let mut v = first;
        while v != u {
            v = self.free_undo(v).prev;
        }
        true
    }

    /// Repeat an update from the WAL: nobody needs the old value.
    pub fn replay_update(&mut self, row: usize, col: usize, v: &Value, time: u64) {
        let b = &mut self.blocks[block_of(row)];
        b.cols[col].set(slot_of(row), v);
        b.set_time(slot_of(row), time);
        self.wear(block_of(row), 1);
    }

    /// Values of a block have been replaced, or rows are gone.
    fn wear(&mut self, bi: usize, n: usize) {
        self.blocks[bi].worn += n;
        self.worn += n;
    }

    /// Delete a row, committed at `time` or locked by `tx` if that is 0.
    pub fn delete(&mut self, schema: &TableSchema, row: usize, tx: u64, time: u64) {
        let (bi, slot) = (block_of(row), slot_of(row));
        let b = &self.blocks[bi];
        let before = b.flags[slot];
        if before & DELETED != 0 {
            return;
        }
        if time > 0 {
            self.remove_key(schema, row);
            self.free.push(row);
            let b = &mut self.blocks[bi];
            b.settle(slot, time, COMMITTED | DELETED);
            b.deleted += 1;
            self.wear(bi, 1);
        } else {
            let entry = Undo { change: Change::Delete, row, time: b.time(slot), flags: before, prev: b.undo(slot), tx };
            let u = self.push_undo(entry);
            let b = &mut self.blocks[bi];
            b.flags[slot] = LOCKED | DELETED;
            b.set_owner(slot, tx);
            b.set_undo(slot, u);
            b.deleted += 1;
            b.dirty += usize::from(before & LOCKED == 0);
        }
        self.live -= 1;
    }

    // ---- recovery

    /// Put a committed row at an exact position. Positions left out become deleted rows, which
    /// [`Shard::find_free`] releases afterwards.
    pub fn place(&mut self, schema: &TableSchema, vals: &[Value], row: usize, time: u64) {
        let (bi, slot) = (block_of(row), slot_of(row));
        while self.blocks.len() <= bi {
            if let Some(last) = self.blocks.len().checked_sub(1) {
                self.pad(last, BLOCK_SIZE);
            }
            self.add_block(schema);
        }
        if slot < self.blocks[bi].rows() {
            if self.blocks[bi].flags[slot] & DELETED == 0 {
                self.remove_key(schema, row);
                self.live -= 1;
            } else {
                self.blocks[bi].deleted -= 1;
            }
            let b = &mut self.blocks[bi];
            for (c, col) in b.cols.iter_mut().enumerate() {
                col.set(slot, vals.get(c).unwrap_or(&Value::Null));
            }
            b.set_undo(slot, 0);
            b.settle(slot, time, COMMITTED);
            self.wear(bi, 1);
        } else {
            self.pad(bi, slot);
            let b = &mut self.blocks[bi];
            for (c, col) in b.cols.iter_mut().enumerate() {
                col.push(vals.get(c).unwrap_or(&Value::Null));
            }
            b.push_state(time, COMMITTED, 0, 0);
        }
        self.live += 1;
        let key = self.key_of(schema, row);
        self.set_key(&key, row);
    }

    fn pad(&mut self, bi: usize, upto: usize) {
        let b = &mut self.blocks[bi];
        let more = upto.saturating_sub(b.rows());
        while b.rows() < upto {
            b.cols.iter_mut().for_each(|c| c.push(&Value::Null));
            b.push_state(0, COMMITTED | DELETED, 0, 0);
            b.deleted += 1;
        }
        self.wear(bi, more);
    }

    /// Recovery is over, and nobody has seen anything yet: all bounds can be exact.
    pub fn tighten(&mut self) {
        self.blocks.iter_mut().filter(|b| b.worn > 0).for_each(Block::tighten);
        self.worn = 0;
    }

    /// Find all free slots, once recovery has put every row in its place. Deleted rows that somebody may still see are
    /// not among them: their slots get free later.
    pub fn find_free(&mut self) {
        self.free.clear();
        for (bi, b) in self.blocks.iter().enumerate().filter(|(_, b)| b.deleted > 0) {
            let free = |s: &usize| b.flags[*s] & DELETED != 0 && b.undo(*s) == 0;
            self.free.extend((0..b.rows()).filter(free).map(|s| local_row(bi, s)));
        }
    }

    // ---- repeating what another server has done, while others read here

    /// As long as a snapshot is older than the returned time, somebody may see the deleted row that this place has, and
    /// nothing else can go there.
    pub fn occupied_until(&self, row: usize) -> Option<u64> {
        let (bi, slot) = self.locate(row)?;
        let b = &self.blocks[bi];
        (b.flags[slot] & DELETED != 0 && b.undo(slot) != 0).then(|| b.time(slot))
    }

    /// Put a new row at an exact position, committed at `time`. Nobody may see any more what was there before: see
    /// [`Shard::occupied_until`]. False: there is another row.
    pub fn repeat_insert(&mut self, schema: &TableSchema, vals: &[Value], row: usize, time: u64) -> bool {
        let (bi, slot) = (block_of(row), slot_of(row));
        while self.blocks.len() <= bi {
            if let Some(last) = self.blocks.len().checked_sub(1) {
                self.pad(last, BLOCK_SIZE);
                self.blocks[last].cols.iter_mut().for_each(Column::seal);
            }
            self.add_block(schema);
        }
        if slot < self.blocks[bi].rows() {
            if self.blocks[bi].flags[slot] & DELETED == 0 {
                return false;
            }
            let mut u = self.blocks[bi].undo(slot);
            if u != 0 {
                self.remove_key(schema, row);
            }
            while u != 0 {
                u = self.free_undo(u).prev;
            }
            let b = &mut self.blocks[bi];
            for (c, col) in b.cols.iter_mut().enumerate() {
                col.set(slot, vals.get(c).unwrap_or(&Value::Null));
            }
            b.deleted -= 1;
            b.set_undo(slot, 0);
            b.settle(slot, time, COMMITTED);
            self.wear(bi, 1);
        } else {
            self.pad(bi, slot);
            let b = &mut self.blocks[bi];
            for (c, col) in b.cols.iter_mut().enumerate() {
                col.push(vals.get(c).unwrap_or(&Value::Null));
            }
            b.push_state(time, COMMITTED, 0, 0);
        }
        self.live += 1;
        self.add_key(schema, row);
        true
    }

    /// Delete a row, committed at `time`. Older snapshots go on seeing it. False: there is none.
    pub fn repeat_delete(&mut self, row: usize, time: u64) -> bool {
        let Some((bi, slot)) = self.locate(row) else { return false };
        let b = &self.blocks[bi];
        let before = b.flags[slot];
        if before != COMMITTED {
            return false;
        }
        let entry = Undo { change: Change::Delete, row, time: b.time(slot), flags: before, prev: b.undo(slot), tx: 0 };
        let u = self.push_undo(entry);
        let b = &mut self.blocks[bi];
        b.set_undo(slot, u);
        b.settle(slot, time, COMMITTED | DELETED);
        b.deleted += 1;
        self.dead.push((row, time));
        self.live -= 1;
        self.wear(bi, 1);
        true
    }

    /// The other server decides where new rows go. [`Shard::find_free`] finds the free places again.
    pub fn forget_free(&mut self) {
        self.free = Vec::new();
    }

    // ---- the end of a transaction

    /// Commit the changes of `tx` to a row. Returns if it is deleted now. Its slot and its key stay until nobody can
    /// see it any more.
    pub fn commit(&mut self, row: usize, tx: u64, time: u64) -> bool {
        let slot = slot_of(row);
        // Places from before a change of the definition can be gone.
        let Some(b) = self.blocks.get_mut(block_of(row)).filter(|b| b.rows() > slot) else { return false };
        if b.flags[slot] & LOCKED == 0 || b.owner(slot) != tx || self.unlock(row, tx) {
            return false;
        }
        let b = &mut self.blocks[block_of(row)];
        let gone = b.flags[slot] & DELETED;
        b.settle(slot, time, COMMITTED | gone);
        b.cleaned();
        if gone != 0 {
            self.dead.push((row, time));
            self.wear(block_of(row), 1);
        }
        gone != 0
    }

    /// Commit neighbouring rows of a bulk load. Returns how many of them are deleted again.
    pub fn commit_range(&mut self, bi: usize, from: usize, count: usize, tx: u64, time: u64) -> usize {
        let Some(b) = self.blocks.get_mut(bi) else { return 0 };
        let untouched = b.times.is_empty() && b.newest == 0 && b.owners.is_empty() && b.owner == tx && b.deleted == 0;
        if untouched && from == 0 && count == b.rows() && b.dirty == count {
            (b.newest, b.owner, b.dirty) = (time, 0, 0);
            b.flags.fill(COMMITTED);
            return 0;
        }
        (from..from + count).filter(|s| self.commit(local_row(bi, *s), tx, time)).count()
    }

    /// Take back what `tx` did to a row, newest first, until entry `stop` of the undo log. Returns if the row has never
    /// been there.
    pub fn rollback(&mut self, schema: &TableSchema, row: usize, tx: u64, stop: usize) -> bool {
        let (bi, slot) = (block_of(row), slot_of(row));
        let was_dirty = self.blocks[bi].flags[slot] & LOCKED != 0;
        let mut u = self.blocks[bi].undo(slot);
        let mut gone = false;
        while u != 0 && u != stop && self.undo[u].tx == tx {
            let e = self.free_undo(u);
            u = e.prev;
            if let Change::Insert = e.change {
                self.forget(schema, row);
                gone = true;
                break;
            }
            let b = &mut self.blocks[bi];
            b.set_time(slot, e.time);
            b.flags[slot] = e.flags;
            b.set_owner(slot, if e.flags & LOCKED != 0 { tx } else { 0 });
            b.set_undo(slot, e.prev);
            match e.change {
                Change::Update { col, old } => b.cols[col].set(slot, &old),
                Change::Delete => {
                    b.deleted -= 1;
                    self.live += 1;
                }
                Change::Insert | Change::Dropped | Change::Lock | Change::Nothing => {}
            }
        }
        let b = &mut self.blocks[bi];
        if was_dirty && b.flags[slot] & LOCKED == 0 {
            b.cleaned();
        }
        self.wear(bi, 1);
        gone
    }

    /// An inserted row has never been there.
    fn forget(&mut self, schema: &TableSchema, row: usize) {
        self.remove_key(schema, row);
        let b = &mut self.blocks[block_of(row)];
        b.set_undo(slot_of(row), 0);
        b.settle(slot_of(row), 0, COMMITTED | DELETED);
        b.deleted += 1;
        self.free.push(row);
        self.live -= 1;
    }

    /// Take back a row of a bulk load together with later changes to it.
    pub fn rollback_bulk(&mut self, schema: &TableSchema, row: usize, tx: u64) -> bool {
        self.rollback(schema, row, tx, 0);
        let b = &self.blocks[block_of(row)];
        let own = b.flags[slot_of(row)] & LOCKED != 0 && b.owner(slot_of(row)) == tx;
        if own {
            self.forget(schema, row);
            self.blocks[block_of(row)].cleaned();
            self.wear(block_of(row), 1);
        }
        own
    }

    // ---- changes of the definition; nobody reads or writes the table meanwhile

    /// Are there changes that are not committed: of `tx`, and of which other transaction?
    pub fn open_changes(&self, tx: u64) -> (bool, Option<u64>) {
        let (mut own, mut other) = (false, None);
        for b in self.blocks.iter().filter(|b| b.dirty > 0) {
            for slot in (0..b.rows()).filter(|s| b.flags[*s] & LOCKED != 0) {
                if tx != 0 && b.owner(slot) == tx { own = true } else { other = Some(b.owner(slot)) }
            }
        }
        (own, other)
    }

    /// Append a column. It has `fill` everywhere, or for rows that are not deleted what `each` returns.
    pub fn add_column(&mut self, ty: TypeId, fill: &Value, mut each: Option<&mut dyn FnMut() -> Value>) {
        for b in &mut self.blocks {
            let mut c = Column::new(ty, b.rows());
            for f in &b.flags {
                match &mut each {
                    Some(each) if f & DELETED == 0 => c.push(&each()),
                    _ => c.push(fill),
                }
            }
            b.cols.push(c);
        }
    }

    pub fn drop_column(&mut self, col: usize) {
        self.blocks.iter_mut().for_each(|b| drop(b.cols.remove(col)));
        // Older versions refer to columns by their position.
        for e in &mut self.undo {
            match &mut e.change {
                Change::Update { col: c, .. } if *c == col => e.change = Change::Dropped,
                Change::Update { col: c, .. } if *c > col => *c -= 1,
                _ => {}
            }
        }
    }

    /// Give a column another type. Older versions of the rows get the new values as well.
    pub fn retype_column<'a>(&mut self, col: usize, ty: TypeId, value: impl Fn(usize) -> Option<&'a Value>) {
        for (bi, b) in self.blocks.iter_mut().enumerate() {
            let mut c = Column::new(ty, b.rows());
            (0..b.rows()).for_each(|s| c.push(value(local_row(bi, s)).unwrap_or(&Value::Null)));
            b.cols[col] = c;
        }
        for e in &mut self.undo {
            if matches!(&e.change, Change::Update { col: c, .. } if *c == col) {
                e.change = Change::Dropped;
            }
        }
    }

    /// The key becomes an ordinary column.
    pub fn forget_keys(&mut self) {
        self.keys = KeyMap::default();
        self.text_keys = Map::default();
        self.replaced = Map::default();
    }

    /// Append a row of another shard, committed at `time`. False: its key is there already, or it has none.
    pub fn adopt(&mut self, schema: &TableSchema, from: &Block, slot: usize, time: u64) -> bool {
        let bi = self.tail(schema, |b| b.cols.iter().zip(&from.cols).all(|(c, f)| c.has_room_for(f.text(slot).len())));
        let b = &mut self.blocks[bi];
        b.cols.iter_mut().zip(&from.cols).for_each(|(c, f)| c.push_from(f, slot));
        b.push_state(time, COMMITTED, 0, 0);
        let row = local_row(bi, b.rows() - 1);
        self.live += 1;
        let key = self.key_of(schema, row);
        KeyRef::of(&key).is_some() && self.set_key(&key, row).is_none()
    }

    // ---- clean-up

    /// Does a clean-up pay off?
    #[inline]
    pub fn needs_gc(&self) -> bool {
        let limit = self.undo_limit.max(64);
        self.undo.len() - self.undo_free.len().min(self.undo.len()) > limit
            || self.dead.len() > limit
            || self.worn > self.worn_limit.max(256)
    }

    /// Release what no snapshot can see any more. Every snapshot, now and later, is at least as new as `safe`. `whole`:
    /// also what hardly matters.
    pub fn gc(&mut self, schema: &TableSchema, safe: u64, whole: bool) {
        let (later, now) = std::mem::take(&mut self.dead).into_iter().partition(|d| d.1 > safe);
        self.dead = later;
        for (row, time) in now {
            let b = &self.blocks[block_of(row)];
            // On a server that follows another one, the place can have a new row already.
            if !b.is_gone(slot_of(row)) || b.time(slot_of(row)) != time {
                continue;
            }
            self.remove_key(schema, row);
            self.blocks[block_of(row)].set_undo(slot_of(row), 0);
            self.free.push(row);
        }
        let mut live = vec![false; self.undo.len()];
        let mut kept = 0;
        for u in 1..self.undo.len() {
            let e = &self.undo[u];
            if matches!(e.change, Change::Nothing) {
                continue;
            }
            let slot = slot_of(e.row);
            let b = &mut self.blocks[block_of(e.row)];
            if b.undo(slot) != u {
                continue;
            }
            // The newest entry of its row. Older ones matter only as far back as a snapshot can reach.
            if b.flags[slot] & LOCKED == 0 && b.time(slot) <= safe {
                b.set_undo(slot, 0);
                continue;
            }
            let mut v = u;
            while v != 0 {
                live[v] = true;
                kept += 1;
                if self.undo[v].visible(safe) {
                    self.undo[v].prev = 0;
                }
                v = self.undo[v].prev;
            }
        }
        self.worn = 0;
        for b in &mut self.blocks {
            // All snapshots see the block completely: single times do not matter.
            if b.dirty == 0 && b.newest <= safe {
                b.times = Vec::new();
                if b.worn >= if whole { 1 } else { WORN } {
                    b.tighten();
                }
            }
            if kept == 0 {
                b.undo = Vec::new();
            }
            self.worn += b.worn;
        }
        self.worn_limit = self.worn * 2;
        self.undo_limit = kept * 2;
        self.undo_free.clear();
        if kept == 0 {
            self.undo = Vec::new();
            self.undo_free = Vec::new();
            return;
        }
        for u in (1..live.len()).filter(|u| !live[*u]) {
            self.undo[u] = Undo::FREE;
            self.undo_free.push(u);
        }
    }

    /// Number of entries in the undo log.
    pub fn undo_len(&self) -> usize {
        self.undo.len().saturating_sub(1 + self.undo_free.len())
    }
}

/// Can a shard look up rows by a key of this type?
pub fn is_key_type(ty: TypeId) -> bool {
    ty.is_int() || ty == TypeId::Text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::hash_u64;
    use crate::schema::ColDef;

    fn schema() -> TableSchema {
        let cols = vec![ColDef::new("id", TypeId::Int4), ColDef::new("v", TypeId::Text)];
        TableSchema::new(1, "t", cols, Some(0))
    }

    fn row(id: i64, v: &str) -> Row {
        vec![Value::Int(id), Value::text(v)]
    }

    fn by_key(s: &Shard, id: i64, view: View) -> Option<String> {
        let (r, _) = s.look_up(KeyRef::Int(id), view)?;
        Some(s.read(block_of(r), slot_of(r), 1, view).to_text())
    }

    #[test]
    fn snapshots_see_old_versions() {
        let (t, mut s) = (schema(), Shard::default());
        let r = s.insert(&t, &row(1, "a"), 0, 5);
        s.update(r, 1, &Value::text("b"), 9, 0);
        let at = |tx, snap| View { tx, snap };
        assert_eq!(by_key(&s, 1, at(0, 5)).as_deref(), Some("a"));
        assert_eq!(by_key(&s, 1, at(9, 5)).as_deref(), Some("b"));
        assert_eq!(by_key(&s, 1, at(0, 4)), None);
        s.commit(r, 9, 7);
        assert_eq!(by_key(&s, 1, at(0, 6)).as_deref(), Some("a"));
        assert_eq!(by_key(&s, 1, at(0, 7)).as_deref(), Some("b"));
        s.gc(&t, 7, true);
        assert_eq!(s.undo_len(), 0);
        assert_eq!(by_key(&s, 1, at(0, 7)).as_deref(), Some("b"));
    }

    /// The Blood version lost the old row: the key led to the new one only.
    #[test]
    fn a_key_that_was_deleted_and_inserted_again_has_both_rows() {
        let (t, mut s) = (schema(), Shard::default());
        let at = |snap| View { tx: 0, snap };
        let mut r = s.insert(&t, &row(1, "v1"), 0, 1);
        for n in 2..5u64 {
            s.delete(&t, r, n, 0);
            let new = s.insert(&t, &row(1, &format!("v{n}")), n, 0);
            s.commit(r, n, n);
            s.commit(new, n, n);
            r = new;
        }
        for n in 1..5 {
            assert_eq!(by_key(&s, 1, at(n)).unwrap(), format!("v{n}"));
        }
        // The one in the middle goes first if the clean-up gets that far.
        s.gc(&t, 3, true);
        assert_eq!(by_key(&s, 1, at(3)).as_deref(), Some("v3"));
        assert_eq!(by_key(&s, 1, at(4)).as_deref(), Some("v4"));
        s.gc(&t, 4, true);
        assert!(s.replaced.is_empty() && s.free.len() == 3);
        // Rolled back, the key belongs to the old row again.
        s.delete(&t, r, 8, 0);
        let new = s.insert(&t, &row(1, "never"), 8, 0);
        s.rollback(&t, new, 8, 0);
        s.rollback(&t, r, 8, 0);
        assert_eq!(by_key(&s, 1, at(9)).as_deref(), Some("v4"));
        assert_eq!(s.find_key(KeyRef::Int(1)), Some(r));
        assert!(s.replaced.is_empty() && s.live() == 1);
    }

    #[test]
    fn a_lock_alone_changes_nothing() {
        let (t, mut s) = (schema(), Shard::default());
        let r = s.insert(&t, &row(1, "a"), 0, 5);
        s.lock(r, 9);
        s.lock(r, 9);
        let at = |tx, snap| View { tx, snap };
        assert_eq!((by_key(&s, 1, at(0, 5)).as_deref(), s.blocks[0].flags(0)), (Some("a"), LOCKED));
        assert!(!s.commit(r, 9, 7) && s.undo_len() == 0);
        // Whoever has an older snapshot is not disturbed.
        assert_eq!((s.blocks[0].time(0), s.blocks[0].all_visible(5)), (5, true));
        // With a change in between it is a new version.
        s.lock(r, 10);
        s.update(r, 1, &Value::text("b"), 10, 0);
        s.lock(r, 10);
        s.commit(r, 10, 8);
        assert_eq!(by_key(&s, 1, at(0, 7)).as_deref(), Some("a"));
        assert_eq!((by_key(&s, 1, at(0, 8)).as_deref(), s.blocks[0].time(0)), (Some("b"), 8));
        s.lock(r, 11);
        s.rollback(&t, r, 11, s.blocks[0].undo[0] as usize);
        s.rollback(&t, r, 11, 0);
        assert_eq!(s.blocks[0].flags(0), COMMITTED);
    }

    /// Random transactions against a simple model: a map for every commit time.
    #[test]
    fn random_changes_match_a_model() {
        use std::collections::BTreeMap;
        type State = BTreeMap<i64, String>;
        let (t, mut s) = (schema(), Shard::default());
        let mut history: Vec<State> = vec![State::new()];
        let mut seed = 3;
        let mut safe = 0;
        for tx in 1..3000u64 {
            let mut now = history[history.len() - 1].clone();
            let mut touched = Vec::new();
            for _ in 0..hash_u64(tx) % 6 {
                seed = hash_u64(seed);
                let id = (seed >> 8) as i64 % 30;
                let found = s.look_up(KeyRef::Int(id), View { tx, snap: u64::MAX }).map(|f| f.0);
                assert_eq!(found.is_some(), now.contains_key(&id));
                match (found, seed % 3) {
                    (Some(r), 0) => {
                        touched.push((r, s.blocks[block_of(r)].undo(slot_of(r))));
                        s.delete(&t, r, tx, 0);
                        now.remove(&id);
                    }
                    (Some(r), _) => {
                        touched.push((r, s.blocks[block_of(r)].undo(slot_of(r))));
                        s.update(r, 1, &Value::text(format!("{tx}/{seed}")), tx, 0);
                        now.insert(id, format!("{tx}/{seed}"));
                    }
                    (None, _) => {
                        touched.push((s.insert(&t, &row(id, &seed.to_string()), tx, 0), 0));
                        now.insert(id, seed.to_string());
                    }
                }
            }
            let time = history.len() as u64;
            if hash_u64(tx + 7) % 4 == 0 {
                touched.iter().rev().for_each(|(r, stop)| {
                    s.rollback(&t, *r, tx, *stop);
                });
                now = history[history.len() - 1].clone();
            } else {
                touched.iter().for_each(|(r, _)| {
                    s.commit(*r, tx, time);
                });
            }
            history.push(now);
            if tx % 13 == 0 {
                safe = time - hash_u64(tx) % 10.min(time);
                s.gc(&t, safe, true);
            }
            for snap in (safe..=time).rev().take(12) {
                let view = View { tx: 0, snap };
                let mut seen = State::new();
                for (bi, b) in s.blocks.iter().enumerate() {
                    for slot in (0..b.rows()).filter(|sl| s.sight(bi, *sl, view) != Sight::Hidden) {
                        seen.insert(s.read(bi, slot, 0, view).as_i64().unwrap(), s.read(bi, slot, 1, view).to_text());
                    }
                }
                assert_eq!(seen, history[snap as usize], "snapshot {snap} after {tx}");
                for id in 0..30 {
                    assert_eq!(
                        by_key(&s, id, view).as_ref(),
                        history[snap as usize].get(&id),
                        "key {id} at {snap} after {tx}"
                    );
                }
            }
            assert_eq!(s.live(), history[history.len() - 1].len());
        }
        s.gc(&t, history.len() as u64, true);
        assert!(s.undo.is_empty() && s.dead.is_empty() && s.replaced.is_empty());
    }

    /// Whoever skips a block because of its bounds must not miss a row that somebody can see, and after a clean-up the
    /// bounds are those of the rows that are there.
    #[test]
    fn bounds_follow_the_rows() {
        let t = TableSchema::new(
            1,
            "t",
            vec![ColDef::new("id", TypeId::Int4), ColDef::new("n", TypeId::Int8), ColDef::new("d", TypeId::Date)],
            Some(0),
        );
        let day = |n: i64| if n % 11 == 0 { Value::Null } else { Value::Date(n % 1000) };
        let mut s = Shard::default();
        let (mut seed, mut safe, mut exact) = (5, 0, 0);
        for tx in 1..1500u64 {
            let mut touched = Vec::new();
            for _ in 0..hash_u64(tx) % 40 {
                seed = hash_u64(seed);
                let (id, n) = ((seed >> 8) as i64 % 3000, (seed >> 20) as i64 % 100_000 + tx as i64 * 100);
                match (s.look_up(KeyRef::Int(id), View { tx, snap: u64::MAX }).map(|f| f.0), seed % 4) {
                    (Some(r), 0) => {
                        touched.push((r, s.blocks[block_of(r)].undo(slot_of(r))));
                        s.delete(&t, r, tx, 0);
                    }
                    (Some(r), k) => {
                        touched.push((r, s.blocks[block_of(r)].undo(slot_of(r))));
                        s.update(r, 1 + k as usize % 2, &if k % 2 == 0 { Value::Int(n) } else { day(n) }, tx, 0);
                    }
                    (None, _) => touched.push((s.insert(&t, &[Value::Int(id), Value::Int(n), day(n)], tx, 0), 0)),
                }
            }
            if hash_u64(tx + 7) % 3 == 0 {
                touched.iter().rev().for_each(|(r, stop)| {
                    s.rollback(&t, *r, tx, *stop);
                });
            } else {
                touched.iter().for_each(|(r, _)| {
                    s.commit(*r, tx, tx);
                });
            }
            if tx % 9 == 0 {
                safe = tx - hash_u64(tx) % 5;
                s.gc(&t, safe, tx % 2 == 0);
            }
            for (bi, b) in s.blocks.iter().enumerate() {
                for (c, col) in b.cols.iter().enumerate() {
                    let (mut lo, mut hi) = (i64::MAX, i64::MIN);
                    for snap in safe..=tx {
                        let view = View { tx: 0, snap };
                        for slot in (0..b.rows()).filter(|sl| s.sight(bi, *sl, view) != Sight::Hidden) {
                            let v = match s.read(bi, slot, c, view) {
                                Value::Int(n) | Value::Date(n) => n,
                                _ => continue,
                            };
                            (lo, hi) = (lo.min(v), hi.max(v));
                            if snap == tx {
                                let all = col.sorted_range(v, v, b.rows());
                                assert!(!col.is_sorted() || (all.0..all.1).contains(&slot), "{v} at {slot} after {tx}");
                            }
                        }
                    }
                    let known = col.bounds().unwrap_or((i64::MAX, i64::MIN));
                    assert!(known.0 <= lo && known.1 >= hi, "{known:?} and {:?} after {tx}", (lo, hi));
                    if tx == safe && tx % 2 == 0 {
                        assert_eq!(known, (lo, hi), "after {tx}");
                        exact += 1;
                    }
                }
            }
        }
        assert!(exact > 50);
    }

    #[test]
    fn recovery_restores_positions() {
        let (t, mut s) = (schema(), Shard::default());
        s.place(&t, &row(1, "a"), 5, 1);
        s.place(&t, &row(2, "b"), BLOCK_SIZE + 2, 1);
        s.place(&t, &row(3, "c"), 5, 1);
        s.find_free();
        assert_eq!((s.live(), s.blocks[0].rows(), s.free.len()), (2, BLOCK_SIZE, BLOCK_SIZE - 1 + 2));
        assert_eq!(s.find_key(KeyRef::Int(1)), None);
        assert_eq!(s.find_key(KeyRef::Int(3)), Some(5));
        assert_eq!(by_key(&s, 2, View { tx: 0, snap: 1 }).as_deref(), Some("b"));
    }

    #[test]
    fn bulk_rows() {
        let (t, mut s) = (schema(), Shard::default());
        for id in 0..10 {
            let r = s.append_bulk(&t, 3, &[0, 1], |cols| {
                cols[0].push_int(id);
                cols[1].push_text(b"x");
            });
            s.set_bulk_key(&t, r);
        }
        s.delete(&t, 4, 3, 0);
        let all = View { tx: 0, snap: 9 };
        assert_eq!(by_key(&s, 1, all), None);
        assert_eq!(s.commit_range(0, 0, 5, 3, 8), 1);
        (5..10).for_each(|r| {
            s.rollback_bulk(&t, r, 3);
        });
        assert_eq!((s.live(), s.blocks[0].dirty), (4, 0));
        assert!(by_key(&s, 1, all).is_some() && by_key(&s, 4, all).is_none() && by_key(&s, 7, all).is_none());
    }
}
