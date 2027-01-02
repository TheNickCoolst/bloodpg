//! Inserts many rows at once: first into the shards, each of which one thread takes, and then into the indexes, each of
//! which gets its keys in order.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::btree::{Key, Range};
use crate::codec::{encode_value, put_u32, put_u64};
use crate::dml::{Holder, duplicate, holder, not_null};
use crate::error::{PgError, Res};
use crate::fail;
use crate::persist::join_place;
use crate::pool;
use crate::schema::TableSchema;
use crate::session::{Session, next_shard};
use crate::shard::{BLOCK_SIZE, DELETED, KeyRef, LOCKED};
use crate::sort::thread_count;
use crate::sync::lock;
use crate::table::{Index, MOST_ROWS, SHARDS, Table, long_row, short_row};
use crate::value::Row;
use crate::wal::{Op, push_record};

/// Fewer rows go in one by one.
pub const FEW: usize = 128;
/// So many at a time, so that nobody has to wait long for the indexes.
pub const BATCH: usize = 1 << 16;

/// What became of the rows that belong to a shard.
#[derive(Default)]
struct Placed {
    /// Row and position in the shard.
    at: Vec<(u32, u32)>,
    log: Vec<u8>,
    /// Another transaction has to decide first.
    held: Vec<u32>,
    /// This row has a key that is there already.
    clash: Option<u32>,
    full: bool,
}

/// Put rows into a shard.
fn place(t: &Table, schema: &TableSchema, si: usize, list: &[u32], rows: &[Row], me: u64, logs: bool) -> Placed {
    let mut out = Placed { at: Vec::with_capacity(list.len()), ..Placed::default() };
    {
        let mut sh = t.shard_mut(si);
        if sh.blocks.len() * BLOCK_SIZE + list.len() > MOST_ROWS {
            out.full = true;
            return out;
        }
        if schema.pk_col.is_some_and(|c| schema.cols[c].ty.is_int()) {
            sh.reserve_int_keys(list.len());
        }
        for i in list {
            let row = &rows[*i as usize];
            let key = schema.pk_col.and_then(|c| KeyRef::of(&row[c]));
            if let Some(old) = key.and_then(|k| sh.find_key(k))
                && let Some((b, slot)) = sh.locate(old)
            {
                let f = sh.blocks[b].flags(slot);
                if f & LOCKED != 0 && sh.blocks[b].owner(slot) != me {
                    out.held.push(*i);
                    continue;
                }
                if f & DELETED == 0 {
                    out.clash = Some(*i);
                    break;
                }
            }
            out.at.push((*i, sh.insert(schema, row, me, 0) as u32));
        }
    }
    if logs {
        // Rows that follow each other share a record.
        for run in out.at.chunk_by(|a, b| a.1 + 1 == b.1) {
            push_record(&mut out.log, me, Op::InsertMany, |o| {
                put_u32(o, t.id);
                put_u64(o, join_place(si, run[0].1 as usize));
                put_u32(o, schema.cols.len() as u32);
                put_u32(o, run.len() as u32);
                run.iter().flat_map(|(i, _)| &rows[*i as usize]).for_each(|v| encode_value(v, o));
            });
        }
    }
    out
}

/// What can keep rows out of an index.
enum Trouble {
    Failed(PgError),
    /// It depends on the transaction that is changing this row.
    Open((usize, usize)),
}

/// Enter rows, which are at these places, into an index.
fn enter(
    t: &Arc<Table>,
    ix: &mut Index,
    schema: &TableSchema,
    rows: &[Row],
    at: &[u32],
    me: u64,
) -> Result<(), Trouble> {
    rows.iter().zip(at).filter(|(_, p)| **p != u32::MAX).try_for_each(|(r, _)| ix.check(r)).map_err(Trouble::Failed)?;
    let there = (0..rows.len()).filter(|i| at[*i] != u32::MAX);
    let mut all: Vec<(Key, u32)> = there.map(|i| (ix.key_of(&rows[i]), i as u32)).collect();
    // Rows with equal keys stay in their order.
    if !all.is_sorted_by(|a, b| a.0 <= b.0) {
        all.sort_unstable();
    }
    if ix.schema.unique {
        let taken = |i: usize| {
            let key = ix.shown_key(schema, &rows[i]);
            Trouble::Failed(duplicate(schema, &ix.schema.name, &key))
        };
        for run in all.chunk_by(|a, b| a.0 == b.0).filter(|r| r.len() > 1) {
            let run: Vec<&Row> = run.iter().map(|e| &rows[e.1 as usize]).collect();
            for (n, a) in run.iter().enumerate().filter(|(_, r)| !ix.has_null(r) && ix.covers(r)) {
                if run[..n].iter().any(|b| ix.same_key(a, b) && ix.covers(b)) {
                    let key = ix.shown_key(schema, a);
                    return Err(Trouble::Failed(duplicate(schema, &ix.schema.name, &key)));
                }
            }
        }
        // Often all keys go behind those that are there.
        let words = ix.tree.words();
        let span = all.first().zip(all.last()).map(|(a, b)| Range { lo: a.0, nlo: words, hi: b.0, nhi: words });
        if span.is_some_and(|r| ix.tree.count(&r, 0) > 0) {
            for i in all.iter().map(|e| e.1 as usize).filter(|i| !ix.has_null(&rows[*i]) && ix.covers(&rows[*i])) {
                match holder(t, ix, Some(long_row(at[i])), &rows[i], me) {
                    Holder::Nobody => {}
                    Holder::Row(_) => return Err(taken(i)),
                    Holder::Open(r) => return Err(Trouble::Open(r)),
                }
            }
        }
    }
    for e in &mut all {
        e.1 = at[e.1 as usize];
    }
    t.index_rows(ix, &all);
    Ok(())
}

/// The indexes of a table, taken out of their list for some threads. They go back whatever happens.
struct Out<'a> {
    list: &'a mut Vec<Index>,
    parts: Arc<Vec<Mutex<Option<Index>>>>,
}

impl<'a> Out<'a> {
    fn new(list: &'a mut Vec<Index>) -> Out<'a> {
        let parts = Arc::new(std::mem::take(list).into_iter().map(|ix| Mutex::new(Some(ix))).collect());
        Out { list, parts }
    }
}

impl Drop for Out<'_> {
    fn drop(&mut self) {
        self.list.extend(self.parts.iter().filter_map(|p| lock(p).take()));
    }
}

/// Insert rows in the open transaction, all of them or with an error. The caller is inside of the write gate. Returns
/// the rows.
pub fn insert_rows(s: &mut Session, t: &Arc<Table>, schema: &Arc<TableSchema>, rows: Vec<Row>) -> Res<Vec<Row>> {
    for row in &rows {
        if let Some(c) = schema.cols.iter().zip(row).position(|(c, v)| !c.nullable && v.is_null()) {
            return Err(not_null(schema, c, row));
        }
    }
    let me = s.tx.id;
    let active = s.db.tm.active();
    let logs = !schema.is_temp && s.db.dir.is_some();
    let mut lists: Vec<Vec<u32>> = vec![Vec::new(); SHARDS];
    if schema.pk_col.is_some() {
        rows.iter().enumerate().for_each(|(i, r)| lists[next_shard(t, schema, r)].push(i as u32));
    } else {
        // Without a key that says more, rows stay together, and one block after the other goes to the next shard. Where the
        // last one went follows from how many rows there are.
        let first = t.estimate() / BLOCK_SIZE;
        for (k, part) in (0..rows.len() as u32).collect::<Vec<_>>().chunks(BLOCK_SIZE).enumerate() {
            lists[(first + k) % SHARDS].extend_from_slice(part);
        }
    }
    let (rows, lists) = (Arc::new(rows), Arc::new(lists));
    let ways = thread_count(rows.len() * (400 + 60 * schema.cols.len()), active);
    let (table, sc, r, l) = (Arc::clone(t), Arc::clone(schema), Arc::clone(&rows), Arc::clone(&lists));
    let placed = pool::map(SHARDS, ways, move |si| {
        if l[si].is_empty() { Placed::default() } else { place(&table, &sc, si, &l[si], &r, me, logs) }
    });
    // Whatever went in has to be known, so that it can be taken back.
    let mut at = vec![u32::MAX; rows.len()];
    let mut count = 0;
    for (si, p) in placed.iter().enumerate() {
        for (i, local) in &p.at {
            s.touch(t, si, *local as usize, 0);
            at[*i as usize] = short_row(si, *local as usize);
        }
        count += p.at.len();
        s.tx.wal.extend_from_slice(&p.log);
    }
    t.count(count as i64);
    if placed.iter().any(|p| p.full) {
        fail!("54000", "table \"{}\" has too many rows", schema.name);
    }
    if let Some(i) = placed.iter().filter_map(|p| p.clash).min() {
        let c = schema.pk_col.unwrap_or(0);
        let key = format!("({})=({})", schema.cols[c].name, rows[i as usize][c].to_str());
        return Err(duplicate(schema, &schema.pkey_name(), &key));
    }
    if t.has_indexes() {
        index_all(s, t, schema, &rows, at, me, active)?;
    }
    // These have to wait for others.
    for i in placed.iter().flat_map(|p| &p.held) {
        match crate::dml::insert_row(s, t, schema, &rows[*i as usize])? {
            crate::dml::Inserted::At(_) => {}
            crate::dml::Inserted::Duplicate(_, clash) => return Err(clash.error(t, schema, &rows[*i as usize])),
        }
    }
    drop(lists);
    Ok(Arc::try_unwrap(rows).unwrap_or_else(|r| Vec::clone(&r)))
}

fn index_all(
    s: &mut Session,
    t: &Arc<Table>,
    schema: &Arc<TableSchema>,
    rows: &Arc<Vec<Row>>,
    at: Vec<u32>,
    me: u64,
    active: usize,
) -> Res<()> {
    let at = Arc::new(at);
    let mut done: Vec<u32> = Vec::new();
    let mut since: Option<Instant> = None;
    loop {
        let open = {
            let mut list = t.indexes_mut();
            let n = list.len();
            let out = Out::new(&mut list);
            let ways = thread_count(n * rows.len() * 200, active).min(n.max(1));
            let (table, sc, r, a) = (Arc::clone(t), Arc::clone(schema), Arc::clone(rows), Arc::clone(&at));
            let (parts, known) = (Arc::clone(&out.parts), done.clone());
            let all = pool::map(n, ways, move |k| {
                let mut ix = lock(&parts[k]);
                let Some(ix) = ix.as_mut() else { return (0, Ok(())) };
                if known.contains(&ix.schema.id) {
                    return (ix.schema.id, Ok(()));
                }
                (ix.schema.id, enter(&table, ix, &sc, &r, &a, me))
            });
            let mut open = None;
            for (id, r) in all {
                match r {
                    Ok(()) => done.push(id),
                    Err(Trouble::Failed(e)) => return Err(e),
                    Err(Trouble::Open(r)) => open = Some(r),
                }
            }
            open
        };
        let Some(r) = open else { return Ok(()) };
        s.wait_for_row(t, r.0, r.1, &mut since)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::{Database, Options};
    use crate::session::Settings;
    use crate::value::Value;

    #[test]
    fn many_rows_are_the_same_as_one_after_the_other() {
        let db = Arc::new(Database::memory("t", Options::default()));
        let mut s = Session::new(Arc::clone(&db), Arc::default(), 1, Settings::new(false));
        let run = |s: &mut Session, sql: &str| -> Result<Vec<String>, &'static str> {
            s.exec_sql(sql.as_bytes())
                .map(|r| {
                    let last = r.last().expect("there is a result");
                    last.rows.iter().map(|r| r.iter().map(Value::to_text).collect::<Vec<_>>().join("|")).collect()
                })
                .map_err(|e| e.code)
        };
        let setup = "create table src(k int, a text, b int);
            insert into src select g, 'text ' || (g * 7919 % 1000), g % 37 from generate_series(1, 5000) g;
            create table t(k int primary key, a text, b int, unique(b, k));
            create index t_a on t(a); create index t_b on t(b desc, a);
            create table u(x text, y int, primary key(x, y)); create unique index u_y on u(y) where y > 100";
        run(&mut s, setup).unwrap();
        assert!(run(&mut s, "insert into t select * from src").is_ok());
        assert_eq!(
            run(&mut s, "select count(*), count(distinct k), min(k), max(k) from t").unwrap(),
            ["5000|5000|1|5000"]
        );
        assert_eq!(run(&mut s, "select count(*) from t where a = 'text 5'").unwrap(), ["5"]);
        assert_eq!(run(&mut s, "select k from t where b = 5 order by a, k limit 2").unwrap().len(), 2);
        // A key that is there already, and one that comes twice, take all back.
        assert_eq!(run(&mut s, "insert into t select k + 4900, a, b from src"), Err("23505"));
        assert_eq!(run(&mut s, "insert into t select k % 400 + 9000, a, b from src"), Err("23505"));
        assert_eq!(
            run(&mut s, "insert into t select k + 9000, a, nullif(k, 77) + null from src where k < 0").map(|r| r.len()),
            Ok(0)
        );
        assert_eq!(run(&mut s, "insert into t select nullif(k, 4000) + 9000, a, b from src"), Err("23502"));
        assert_eq!(run(&mut s, "select count(*) from t").unwrap(), ["5000"]);
        assert_eq!(run(&mut s, "select count(*) from t where a like 'text 1%'").unwrap(), ["555"]);
        // A partial unique index only looks at some rows.
        assert!(run(&mut s, "insert into u select a || k, k % 100 from src").is_ok());
        assert_eq!(run(&mut s, "insert into u select a, k % 200 + 50 from src"), Err("23505"));
        assert!(run(&mut s, "insert into u select 'z' || k, k + 200 from src").is_ok());
        assert_eq!(run(&mut s, "insert into u select 'q' || k, k + 5000 from src where k <= 1000"), Err("23505"));
        assert_eq!(run(&mut s, "select count(*), sum(y) from u").unwrap(), ["10000|13750000"]);
        // In a transaction, with rows that are deleted before.
        let sql =
            "begin; delete from t where k <= 3000; insert into t select k, 'new', b from src where k <= 2000; commit;
            select count(*), count(*) filter (where a = 'new') from t";
        assert_eq!(run(&mut s, sql).unwrap(), ["4000|2000"]);
        assert_eq!(run(&mut s, "select count(*) from t where a = 'new' and b = 3").unwrap(), ["54"]);
        let sql = "begin; insert into t select k + 20000, 'gone', b from src; rollback; select count(*) from t where a = 'gone'";
        assert_eq!(run(&mut s, sql).unwrap(), ["0"]);
    }
}
