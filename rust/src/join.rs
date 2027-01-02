//! Hash joins. A joined row has a slot for every column of all tables; joining fills in the slots of one more table.

use std::sync::Arc;

use crate::ast::{BinOp, Expr, JoinKind};
use crate::error::Res;
use crate::eval::holds;
use crate::hash::Map;
use crate::keymap::KeyMap;
use crate::keyset::{Class, push_key};
use crate::monitor::Cell;
use crate::sink::{Collected, Sink, collect, gather};
use crate::sort::{pieces, thread_count};
use crate::sync::lock;
use crate::value::{Row, Value};

/// Kind of the values in a slot. Integers and exact numbers go together.
pub fn slot_class(rows: &[Row], slot: usize) -> Class {
    rows.iter().fold(Class::Null, |c, r| c.and(Class::of(&r[slot]).key()))
}

/// The rows of one side in a hash table, and how to find the partners of a row in it.
pub struct HashJoin {
    build: Arc<Vec<Row>>,
    /// Slots that have to be equal: of the row that looks for partners, and of those in the table.
    keys: Vec<(usize, usize)>,
    /// Further conditions.
    rest: Vec<Expr>,
    /// Slots that a partner fills in.
    fill: Vec<usize>,
    /// The first row with a key: for a single integer, and for everything else.
    ints: Option<KeyMap>,
    others: Map<Box<[u8]>, u32>,
    /// The next row with the same key.
    next: Vec<u32>,
    /// Pass rows without a partner on, too.
    keep: bool,
    /// A row can have so many partners that somebody wants to stop that.
    cell: Arc<Cell>,
}

const END: u32 = u32::MAX;

impl HashJoin {
    /// `classes` are the kinds of the values that will look for partners, one for each key.
    pub fn new(
        build: Arc<Vec<Row>>,
        fill: Vec<usize>,
        keys: &[(usize, usize)],
        classes: &[Class],
        mut rest: Vec<Expr>,
        keep: bool,
        cell: Arc<Cell>,
    ) -> HashJoin {
        let mut usable = Vec::new();
        for ((a, b), other) in keys.iter().zip(classes) {
            let own = slot_class(&build, *b);
            // Different kinds, such as an integer and a float, go by the rules of comparison and not by a hash.
            if own.and(*other) == Class::Mixed {
                rest.push(Expr::bin(BinOp::Eq, Expr::Slot(*a), Expr::Slot(*b)));
            } else {
                usable.push((*a, *b));
            }
        }
        let mut j = HashJoin {
            keys: usable,
            rest,
            fill,
            ints: None,
            others: Map::default(),
            next: Vec::new(),
            keep,
            cell,
            build,
        };
        j.fill_table();
        j
    }

    fn fill_table(&mut self) {
        if self.keys.is_empty() {
            return;
        }
        self.next = vec![END; self.build.len()];
        let build = Arc::clone(&self.build);
        if let [(_, slot)] = self.keys[..]
            && build.iter().all(|r| matches!(r[slot], Value::Int(_) | Value::Null))
        {
            let mut ints = KeyMap::default();
            ints.reserve(build.len());
            // Backwards, so that the partners of a row come in their order.
            for (i, r) in build.iter().enumerate().rev() {
                if let Value::Int(n) = r[slot]
                    && let Some(before) = ints.insert(n, i)
                {
                    self.next[i] = before as u32;
                }
            }
            self.ints = Some(ints);
            return;
        }
        let mut key = Vec::new();
        for (i, r) in build.iter().enumerate().rev() {
            if self.key_of(r, false, &mut key) {
                match self.others.get_mut(key.as_slice()) {
                    Some(first) => self.next[i] = std::mem::replace(first, i as u32),
                    None => {
                        self.others.insert(key.as_slice().into(), i as u32);
                    }
                }
            }
        }
    }

    pub fn has_keys(&self) -> bool {
        !self.keys.is_empty()
    }

    /// False if a value is NULL: such a row has no partner.
    fn key_of(&self, row: &[Value], looking: bool, out: &mut Vec<u8>) -> bool {
        out.clear();
        self.keys.iter().all(|(a, b)| {
            let v = &row[if looking { *a } else { *b }];
            push_key(out, v);
            !v.is_null()
        })
    }

    fn first(&self, row: &[Value], key: &mut Vec<u8>) -> u32 {
        if let Some(ints) = &self.ints {
            let n = match &row[self.keys[0].0] {
                Value::Int(n) => Some(*n),
                v @ Value::Num(_) => {
                    v.as_dec().filter(|d| d.is_finite() && d.trunc(0).compare(d).is_eq()).and_then(|d| d.to_i64())
                }
                _ => None,
            };
            return n.and_then(|n| ints.get(n)).map_or(END, |i| i as u32);
        }
        if self.key_of(row, true, key) { self.others.get(key.as_slice()).copied().unwrap_or(END) } else { END }
    }

    /// Pass `row` on once for each partner, whose values take their places in it. It may be empty afterwards, because it
    /// was kept; otherwise these places are NULL again. `used` notes which rows of the table had a partner.
    pub fn feed(&self, row: &mut Row, sink: &Sink, c: &mut Collected, used: &mut [bool]) -> Res<()> {
        let all = self.keys.is_empty();
        let mut at = if !all {
            self.first(row, &mut c.key)
        } else if self.build.is_empty() {
            END
        } else {
            0
        };
        let (mut matched, mut dirty) = (false, false);
        let mut n = 0u32;
        while at != END {
            n += 1;
            if n.is_multiple_of(1024) {
                self.cell.check()?;
            }
            let i = at as usize;
            let partner = &self.build[i];
            for f in &self.fill {
                row[*f].clone_from(&partner[*f]);
            }
            dirty = true;
            at = if !all {
                self.next[i]
            } else if i + 1 < self.build.len() {
                at + 1
            } else {
                END
            };
            let mut ok = true;
            for x in &self.rest {
                ok = ok && holds(x, row)?;
            }
            if ok {
                matched = true;
                if let Some(u) = used.get_mut(i) {
                    *u = true;
                }
                // The sink may keep the row, but there can be another partner for it.
                if at == END || !sink.takes_rows() {
                    c.accept(row, sink)?;
                } else {
                    c.accept(&mut row.clone(), sink)?;
                }
            }
        }
        if dirty && !row.is_empty() {
            self.fill.iter().for_each(|f| row[*f] = Value::Null);
        }
        if !matched && self.keep {
            c.accept(row, sink)?;
        }
        Ok(())
    }
}

/// What to join on and how.
pub struct JoinSpec {
    /// Pairs of slots that have to be equal: on the left and on the right.
    pub keys: Vec<(usize, usize)>,
    pub rest: Vec<Expr>,
    /// Slots of the right side.
    pub fill: Vec<usize>,
    pub kind: JoinKind,
}

/// Join two sets of rows in full width and pass the result to `sink`.
pub fn join_rows(
    left: Vec<Row>,
    right: Vec<Row>,
    spec: JoinSpec,
    sink: &Arc<Sink>,
    cell: &Arc<Cell>,
) -> Res<Collected> {
    let classes: Vec<Class> = spec.keys.iter().map(|k| slot_class(&left, k.0)).collect();
    let keep = matches!(spec.kind, JoinKind::Left | JoinKind::Full);
    let keep_right = matches!(spec.kind, JoinKind::Right | JoinKind::Full);
    let right = Arc::new(right);
    let j =
        Arc::new(HashJoin::new(Arc::clone(&right), spec.fill, &spec.keys, &classes, spec.rest, keep, Arc::clone(cell)));
    let partners = if j.has_keys() { 1 } else { right.len().max(1) };
    let ways = if keep_right { 1 } else { thread_count(left.len().saturating_mul(partners) * 150, sink.active) };
    let mut used = vec![false; if keep_right { right.len() } else { 0 }];
    let mut c = if ways == 1 {
        let mut c = Collected::default();
        for (i, mut l) in left.into_iter().enumerate() {
            if i % 64 == 0 || partners > 64 {
                cell.check()?;
            }
            j.feed(&mut l, sink, &mut c, &mut used)?;
        }
        c
    } else {
        const PIECE: usize = 256;
        let n = left.len().div_ceil(PIECE);
        let (left, s, cell) = (Arc::new(pieces(left, n)), Arc::clone(sink), Arc::clone(cell));
        let parts = collect(left.len(), ways, None, sink.agg.is_none(), move |c, i| {
            cell.check()?;
            let own = std::mem::take(&mut *lock(&left[i]));
            own.into_iter().try_for_each(|mut l| j.feed(&mut l, &s, c, &mut []))
        })?;
        gather(parts, sink)?
    };
    if keep_right {
        for (r, _) in right.iter().zip(&used).filter(|(_, u)| !**u) {
            c.accept(&mut r.clone(), sink)?;
        }
    }
    if sink.is_top() {
        c.trim(sink);
    }
    Ok(c)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::hash_u64;

    /// Rows with two slots on the left and two on the right.
    fn side(n: u64, at: usize, kind: u64) -> Vec<Row> {
        (0..n)
            .map(|i| {
                let h = hash_u64(i + 1000 * at as u64);
                let k = (h % 40) as i64;
                let key = match (h >> 10) % 8 {
                    0 => Value::Null,
                    _ if kind == 0 => Value::Int(k),
                    _ if kind == 1 => Value::text(format!("k{k}")),
                    _ if kind == 2 && h & 1 == 0 => Value::Num(format!("{k}.0").into()),
                    _ if kind == 3 => Value::Float(k as f64),
                    _ => Value::Int(k),
                };
                let mut row = vec![Value::Null; 4];
                row[at] = key;
                row[at + 1] = Value::Int(i as i64);
                row
            })
            .collect()
    }

    fn naive(l: &[Row], r: &[Row], kind: JoinKind, extra: bool) -> Vec<String> {
        let mut out = Vec::new();
        let mut used = vec![false; r.len()];
        for a in l {
            let mut hit = false;
            for (i, b) in r.iter().enumerate() {
                let same = !a[0].is_null() && !b[2].is_null() && a[0].same(&b[2]);
                if same && (!extra || a[1].as_i64() < b[3].as_i64()) {
                    hit = true;
                    used[i] = true;
                    out.push(format!("{:?}", [&a[0], &a[1], &b[2], &b[3]]));
                }
            }
            if !hit && matches!(kind, JoinKind::Left | JoinKind::Full) {
                out.push(format!("{:?}", a.iter().collect::<Vec<_>>()));
            }
        }
        for (b, u) in r.iter().zip(used) {
            if !u && matches!(kind, JoinKind::Right | JoinKind::Full) {
                out.push(format!("{:?}", b.iter().collect::<Vec<_>>()));
            }
        }
        out.sort();
        out
    }

    #[test]
    fn same_rows_as_comparing_everything() {
        let cell = Arc::new(Cell::default());
        for (nl, nr) in [(0, 10), (10, 0), (60, 50), (3000, 40)] {
            for (kl, kr) in [(0, 0), (1, 1), (0, 2), (2, 0), (0, 3), (3, 3)] {
                let (l, r) = (side(nl, 0, kl), side(nr, 2, kr));
                for kind in [JoinKind::Inner, JoinKind::Left, JoinKind::Right, JoinKind::Full] {
                    for extra in [false, true] {
                        let rest =
                            if extra { vec![Expr::bin(BinOp::Lt, Expr::Slot(1), Expr::Slot(3))] } else { Vec::new() };
                        let spec = JoinSpec { keys: vec![(0, 2)], rest, fill: vec![2, 3], kind };
                        let sink = Arc::new(Sink::all(4, 1));
                        let got = join_rows(l.clone(), r.clone(), spec, &sink, &cell).unwrap();
                        let mut got: Vec<String> =
                            got.rows.iter().map(|r| format!("{:?}", r.iter().collect::<Vec<_>>())).collect();
                        got.sort();
                        assert_eq!(got, naive(&l, &r, kind, extra), "{nl}x{nr} {kl}/{kr} {kind:?} {extra}");
                    }
                }
            }
        }
    }

    #[test]
    fn without_keys_everything_meets_everything() {
        let cell = Arc::new(Cell::default());
        let spec = JoinSpec { keys: Vec::new(), rest: Vec::new(), fill: vec![2, 3], kind: JoinKind::Cross };
        let c = join_rows(side(500, 0, 0), side(30, 2, 0), spec, &Arc::new(Sink::all(4, 1)), &cell).unwrap();
        assert_eq!(c.rows.len(), 15_000);
    }
}
