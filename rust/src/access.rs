//! Finding rows without reading the whole table: by primary key and through indexes.

use crate::ast::{BinOp, Expr};
use crate::btree::{KEY_WORDS, Key, Range};
use crate::schema::{EXPR, PLACE, Rule, TableSchema, TypeId};
use crate::shard::KeyRef;
use crate::table::{Index, NULL_WORD, Table, key_word, order_mask, shard_of_key, short_row};
use crate::value::{Value, coerce, compare};

/// What a condition says about one column: equal to one of some values, or between bounds.
pub enum Probe {
    Keys(Vec<Value>),
    Range(Option<Value>, Option<Value>),
}

/// The slot that a condition is about, and what it says. `None` if it is of another form.
pub fn probe_of(e: &Expr) -> Option<(usize, Probe)> {
    match e {
        Expr::Bin { op, left, right } => {
            let (slot, v, op) = match (&**left, &**right) {
                (Expr::Slot(i), Expr::Lit(v)) => (*i, v, *op),
                (Expr::Lit(v), Expr::Slot(i)) => (*i, v, op.flipped()),
                _ => return None,
            };
            if v.is_null() {
                return None;
            }
            Some((
                slot,
                match op {
                    BinOp::Eq => Probe::Keys(vec![v.clone()]),
                    BinOp::Gt | BinOp::Ge => Probe::Range(Some(v.clone()), None),
                    BinOp::Lt | BinOp::Le => Probe::Range(None, Some(v.clone())),
                    _ => return None,
                },
            ))
        }
        Expr::Between { parts, negated: false } => match &**parts {
            [Expr::Slot(i), Expr::Lit(lo), Expr::Lit(hi)] if !lo.is_null() && !hi.is_null() => {
                Some((*i, Probe::Range(Some(lo.clone()), Some(hi.clone()))))
            }
            _ => None,
        },
        Expr::IsNull { expr, negated: false } => match **expr {
            Expr::Slot(i) => Some((i, Probe::Keys(vec![Value::Null]))),
            _ => None,
        },
        Expr::InSet(s) if !s.negated => match s.exprs[..] {
            [Expr::Slot(i)] => Some((i, Probe::Keys(s.set.items.iter().map(|k| k[0].clone()).collect()))),
            _ => None,
        },
        _ => None,
    }
}

/// A value as one of a column's type, if that keeps it equal.
fn key_value(v: &Value, ty: TypeId) -> Option<Value> {
    coerce(v.clone(), ty).ok().filter(|k| k.same(v))
}

/// What the conditions of a scan say about single columns of the table.
#[derive(Debug, Default)]
pub struct Wanted {
    keys: Vec<(usize, Vec<Value>)>,
    ranges: Vec<(usize, Option<Value>, Option<Value>)>,
    /// Expressions about the columns of the table that have to be equal to a value.
    exprs: Vec<(Expr, Value)>,
    /// The places of the rows themselves.
    places: Option<Vec<u32>>,
}

impl Wanted {
    /// `cols` are the columns behind the slots from `base` on. Lists with more than `most` values are left out.
    pub fn new(schema: &TableSchema, cols: &[usize], base: usize, conditions: &[Expr], most: usize) -> Wanted {
        let mut w = Wanted::default();
        conditions.iter().for_each(|c| w.note_expr(c, cols, base));
        for (slot, probe) in conditions.iter().filter_map(probe_of) {
            let Some(&col) = slot.checked_sub(base).and_then(|i| cols.get(i)) else { continue };
            if col == PLACE {
                if let Probe::Keys(keys) = probe {
                    let mut all: Vec<u32> = keys.iter().filter_map(|v| u32::try_from(v.as_i64()?).ok()).collect();
                    all.sort_unstable();
                    all.dedup();
                    w.places = Some(all);
                }
                continue;
            }
            let ty = schema.cols[col].ty;
            match probe {
                Probe::Keys(keys) if keys.len() <= most => {
                    // A value that the column cannot have has no rows.
                    let fits = |k: Value| if k.is_null() { Some(k) } else { key_value(&k, ty) };
                    w.keys.push((col, keys.into_iter().filter_map(fits).collect()));
                }
                Probe::Keys(_) => {}
                Probe::Range(lo, hi) => {
                    let lo = lo.and_then(|v| key_value(&v, ty));
                    let hi = hi.and_then(|v| key_value(&v, ty));
                    if lo.is_none() && hi.is_none() {
                        continue;
                    }
                    w.narrow(col, lo, hi);
                }
            }
        }
        w
    }

    /// Note `f(columns) = value`, for indexes over expressions.
    fn note_expr(&mut self, c: &Expr, cols: &[usize], base: usize) {
        let Expr::Bin { op: BinOp::Eq, left, right } = c else { return };
        let (e, v) = match (&**left, &**right) {
            (Expr::Slot(_), _) | (_, Expr::Slot(_)) => return,
            (e, Expr::Lit(v)) | (Expr::Lit(v), e) if !v.is_null() && !matches!(e, Expr::Lit(_)) => (e, v),
            _ => return,
        };
        // In an index, columns are counted as in the table.
        let (mut e, mut ours) = (e.clone(), true);
        let done = e.replace(&mut |x| {
            let Expr::Slot(s) = x else { return Ok(None) };
            let col = s.checked_sub(base).and_then(|i| cols.get(i)).copied();
            ours &= col.is_some();
            Ok(col.map(Expr::Slot))
        });
        if ours && done.is_ok() {
            self.exprs.push((e, v.clone()));
        }
    }

    /// The only value that a column or an expression of an index may have.
    fn only<'a>(&'a self, ix: &Index, col: usize) -> Option<&'a Value> {
        if col < EXPR {
            return self.single(col);
        }
        let e = ix.expr(col)?;
        self.exprs.iter().find(|x| crate::select::same_expr(&x.0, e)).map(|x| &x.1)
    }

    fn narrow(&mut self, col: usize, lo: Option<Value>, hi: Option<Value>) {
        let Some((_, l, h)) = self.ranges.iter_mut().find(|r| r.0 == col) else {
            self.ranges.push((col, lo, hi));
            return;
        };
        if let Some(a) = lo
            && l.as_ref().is_none_or(|b| compare(&a, b).is_some_and(|c| c.is_gt()))
        {
            *l = Some(a);
        }
        if let Some(a) = hi
            && h.as_ref().is_none_or(|b| compare(&a, b).is_some_and(|c| c.is_lt()))
        {
            *h = Some(a);
        }
    }

    /// The only value that a column may have.
    pub fn single(&self, col: usize) -> Option<&Value> {
        self.keys.iter().find(|(c, k)| *c == col && k.len() == 1).map(|(_, k)| &k[0])
    }

    /// Rows that may meet all conditions, found by key or through an index, without duplicates and in the order in
    /// which they are stored. `None` if reading the table is the better choice: nothing fits, or more than `most`
    /// rows do.
    pub fn candidates(&self, t: &Table, schema: &TableSchema, most: usize) -> Option<Vec<u32>> {
        let mut out = Vec::new();
        if let Some(p) = &self.places {
            return Some(p.clone());
        }
        if let Some(pk) = schema.pk_col {
            if let Some((_, keys)) = self.keys.iter().find(|(c, k)| *c == pk && k.len() <= most) {
                rows_by_key(t, keys, &mut out);
                return Some(out);
            }
            if let Some((_, Some(Value::Int(a)), Some(Value::Int(b)))) = self.ranges.iter().find(|r| r.0 == pk) {
                // A short range of integers is a handful of lookups.
                if b < a {
                    return Some(out);
                }
                if b.abs_diff(*a) < most as u64 {
                    rows_by_key(t, &(*a..=*b).map(Value::Int).collect::<Vec<_>>(), &mut out);
                    return Some(out);
                }
            }
        }
        if !t.has_indexes() || self.keys.is_empty() && self.ranges.is_empty() && self.exprs.is_empty() {
            return None;
        }
        let indexes = t.indexes();
        let mut best: Option<(usize, &Index, Part)> = None;
        for ix in indexes.iter() {
            let Some(p) = Part::of(ix, self) else { continue };
            let least = best.as_ref().map_or(most + 1, |b| b.0);
            let n = p.size(ix, least);
            if n < least {
                best = Some((n, ix, p));
            }
        }
        let (_, ix, p) = best?;
        p.rows(ix, &mut out);
        drop(indexes);
        // A row can have entries for older values as well: report it once.
        out.sort_unstable();
        out.dedup();
        Some(out)
    }
}

/// The newest rows with these keys. Versions that only older snapshots see are found through them.
fn rows_by_key(t: &Table, keys: &[Value], out: &mut Vec<u32>) {
    for k in keys.iter().filter_map(KeyRef::of) {
        let si = shard_of_key(k);
        t.shard(si).each_with_key(k, |row| out.push(short_row(si, row)));
    }
    out.sort_unstable();
    out.dedup();
}

/// A part of an index: the first `fixed` words have one value, and the next one may have a range. With a list, word
/// `at` has one of its values, and further bounds may follow.
#[derive(Clone, Debug)]
pub struct Part {
    pub range: Range,
    pub fixed: usize,
    list: Option<(usize, Vec<i64>)>,
}

impl Part {
    pub const ALL: Part =
        Part { range: Range { lo: [0; KEY_WORDS], nlo: 0, hi: [0; KEY_WORDS], nhi: 0 }, fixed: 0, list: None };

    /// How far the conditions narrow an index down: values for its first columns, then one range. `None` if they say
    /// nothing about its first column.
    pub fn of(ix: &Index, w: &Wanted) -> Option<Part> {
        let mut p = Part::ALL;
        let cols = &ix.schema.cols;
        let words = ix.tree.words();
        for j in 0..words {
            let (ty, rule) = ix.kinds()[j];
            if cols.len() > KEY_WORDS && j == KEY_WORDS - 1 {
                // The last word stands for all remaining columns.
                let plain = ix.schema.exprs.is_empty();
                let single = |c: &usize| w.single(*c).filter(|_| plain).map(|v| (*c, v));
                let all: Option<Vec<_>> = cols[j..].iter().map(single).collect();
                if let (Some(all), None) = (all, &p.list) {
                    let mut row = vec![Value::Null; cols.iter().max().map_or(0, |m| m + 1)];
                    all.into_iter().for_each(|(c, v)| row[c] = v.clone());
                    let k = ix.key_of(&row)[j];
                    (p.range.lo[j], p.range.hi[j]) = (k, k);
                    p.fixed += 1;
                }
                break;
            }
            if let Some(v) = w.only(ix, cols[j]) {
                let k = key_word(v, ty, rule);
                (p.range.lo[j], p.range.hi[j]) = (k, k);
                if p.list.is_some() {
                    (p.range.nlo, p.range.nhi) = (j + 1, j + 1);
                } else {
                    p.fixed += 1;
                }
                continue;
            }
            if p.list.is_none()
                && let Some((_, keys)) = w.keys.iter().find(|k| k.0 == cols[j])
            {
                // The next columns can narrow down each of its values.
                let mut words: Vec<i64> = keys.iter().map(|v| key_word(v, ty, rule)).collect();
                words.sort_unstable();
                words.dedup();
                p.list = Some((j, words));
                continue;
            }
            if let Some((_, lo, hi)) = w.ranges.iter().find(|r| r.0 == cols[j]) {
                let mask = order_mask(ty);
                // Without an upper bound, everything up to the NULLs counts.
                p.range.hi[j] = hi.as_ref().map_or(NULL_WORD - 1, |v| key_word(v, ty, rule) | !mask);
                p.range.nhi = j + 1;
                if let Some(v) = lo {
                    p.range.lo[j] = key_word(v, ty, rule) & mask;
                    p.range.nlo = j + 1;
                }
            }
            break;
        }
        let least = p.list.as_ref().map_or(p.fixed, |l| l.0 + 1);
        p.range.nlo = p.range.nlo.max(least);
        p.range.nhi = p.range.nhi.max(least);
        (p.range.nlo > 0 || p.range.nhi > 0).then_some(p)
    }

    /// What comes in front of a list: across its values, the entries are in no order.
    pub fn before_list(mut self) -> Part {
        if self.list.take().is_some() {
            (self.range.nlo, self.range.nhi) = (self.fixed, self.fixed);
        }
        self
    }

    fn each_range(&self, mut f: impl FnMut(&Range) -> bool) {
        let Some((at, list)) = &self.list else {
            f(&self.range);
            return;
        };
        let mut r = self.range;
        for x in list {
            (r.lo[*at], r.hi[*at]) = (*x, *x);
            if !f(&r) {
                return;
            }
        }
    }

    /// Number of entries, or something larger than `most`.
    fn size(&self, ix: &Index, most: usize) -> usize {
        let mut n = 0;
        self.each_range(|r| {
            n += ix.tree.count(r, most);
            n <= most
        });
        n
    }

    fn rows(&self, ix: &Index, out: &mut Vec<u32>) {
        self.each_range(|r| {
            ix.tree.scan(r, false, usize::MAX, out);
            true
        });
    }
}

/// An index that has rows in the order of some sort keys.
pub struct Ordered {
    pub index: u32,
    pub part: Part,
    pub desc: bool,
    /// Slots of the sort keys that it covers, with the types of their words.
    pub used: Vec<(usize, TypeId, Rule)>,
}

impl Ordered {
    /// Do all rows that were not read come behind one with these values? `end` is the last key that was read.
    pub fn complete(&self, last: &[Value], end: &Key) -> bool {
        for (k, (slot, ty, rule)) in self.used.iter().enumerate() {
            let mask = order_mask(*ty);
            let (x, y) = (key_word(&last[*slot], *ty, *rule) & mask, end[self.part.fixed + k] & mask);
            if x != y {
                return (x < y) != self.desc;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::names::{Names, Outer, Params, Scope};
    use crate::parser::parse_expr;
    use crate::schema::{ColDef, IndexKind, IndexSchema};
    use std::sync::Arc;

    fn row(id: i64) -> [Value; 3] {
        let a = if id % 50 == 0 { Value::Null } else { Value::Int(id % 20) };
        [Value::Int(id), a, Value::text(format!("b{}", id % 7))]
    }

    fn table() -> Arc<Table> {
        let cols =
            vec![ColDef::new("id", TypeId::Int4), ColDef::new("a", TypeId::Int4), ColDef::new("b", TypeId::Text)];
        let schema = TableSchema::new(1, "t", cols, Some(0));
        let t = Arc::new(Table::new(schema.clone()));
        for id in 0..2000 {
            t.shard_mut(shard_of_key(KeyRef::Int(id))).insert(&schema, &row(id), 0, 1);
        }
        t.count_rows();
        let ix = IndexSchema {
            id: 1,
            name: "i".into(),
            table_id: 1,
            table_name: "t".into(),
            cols: vec![1, 2],
            unique: false,
            kind: IndexKind::BTree,
            primary: false,
            pred: String::new(),
            exprs: Vec::new(),
            plain: false,
            order: Vec::new(),
        };
        let mut ix = Index::new(ix, &schema, None, Vec::new());
        t.fill(&mut ix, false);
        let mut list = t.indexes_mut();
        list.push(ix);
        t.counted(&list);
        drop(list);
        t
    }

    /// Rows that the keys and indexes find, and rows that meet the condition.
    fn found(t: &Table, sql: &str, most: usize) -> (Option<usize>, usize) {
        let schema = t.schema();
        let (outer, params) = (Outer::default(), Params::default());
        let scope = Scope { names: Names::of_table(&schema, "t"), lenient: false, outer: &outer, params: &params };
        let e = scope.bind(&parse_expr(sql).unwrap()).unwrap();
        let mut all = Vec::new();
        crate::scanplan::split_and(e.clone(), &mut all);
        let rows = Wanted::new(&schema, &[0, 1, 2], 0, &all, most).candidates(t, &schema, most);
        let meets = (0..2000).filter(|id| crate::eval::holds(&e, &row(*id)).unwrap()).count();
        (rows.map(|r| r.len()), meets)
    }

    #[test]
    fn rows_found_by_key_and_index() {
        let t = table();
        for sql in [
            "id = 5",
            "id = 5000",
            "id in (1, 2, 2, null)",
            "id between 10 and 19",
            "id between 19 and 10",
            "id = 1.5",
            "a = 3",
            "3 = a",
            "a = 3 and b = 'b1'",
            "a in (1, 2) and b = 'b1'",
            "a > 17",
            "a > 17 and a <= 18",
            "a is null",
            "a is null and b = 'b3'",
            "a < 1",
            "a = 4 and b > 'b3'",
        ] {
            let (rows, meets) = found(&t, sql, 300);
            // Bounds are included, and the conditions are tested again on what was found.
            let spare = if sql.contains(['<', '>']) { 120 } else { 0 };
            assert!(rows.is_some_and(|n| n >= meets && n <= meets + spare), "{sql}: {rows:?} instead of {meets}");
        }
        for sql in ["b = 'b1'", "a <> 3", "a > 2", "a + 0 = 3"] {
            assert_eq!(found(&t, sql, 300).0, None, "{sql}");
        }
        assert_eq!(found(&t, "a = 3", 50).0, None);
    }
}
