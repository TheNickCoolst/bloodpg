//! Sorting rows, on several threads if there are many.

use std::cmp::Ordering;
use std::ops::Range;
use std::sync::{Arc, Mutex};

use crate::keyset::Class;
use crate::pool;
use crate::schema::{Rule, TypeId};
use crate::sync::lock;
use crate::table::{float_word, key_word};
use crate::value::{Row, Value, compare_for_sort};

/// One thing to sort by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SortKey {
    pub slot: usize,
    pub desc: bool,
    pub nulls_first: bool,
}

pub fn compare_rows(a: &[Value], b: &[Value], keys: &[SortKey]) -> Ordering {
    for k in keys {
        let c = compare_for_sort(&a[k.slot], &b[k.slot], k.nulls_first != k.desc);
        if c.is_ne() {
            return if k.desc { c.reverse() } else { c };
        }
    }
    Ordering::Equal
}

/// Sort what several threads collected: divide everything among `parts` by a sample, sort each part, and pass it to
/// `finish`. Returns the results in order. `compare` must not find two things equal.
pub fn split_sort<T, U>(
    runs: Vec<Vec<T>>,
    ways: usize,
    compare: impl Fn(&T, &T) -> Ordering + Send + Sync + 'static,
    finish: impl Fn(Vec<T>) -> U + Send + Sync + 'static,
) -> Vec<U>
where
    T: Copy + Send + Sync + 'static,
    U: Send + 'static,
{
    let n: usize = runs.iter().map(Vec::len).sum();
    let parts = if ways > 1 && n >= 4096 { ways * 4 } else { 1 };
    if parts == 1 {
        let mut all = runs.concat();
        all.sort_unstable_by(compare);
        return vec![finish(all)];
    }
    let step = (n / (parts * 32)).max(1);
    let mut sample: Vec<T> = runs.iter().flat_map(|r| r.iter().step_by(step)).copied().collect();
    sample.sort_unstable_by(&compare);
    let bounds: Vec<T> = (1..parts).map(|k| sample[k * sample.len() / parts]).collect();
    let runs: Arc<Vec<Mutex<Vec<T>>>> = Arc::new(runs.into_iter().map(Mutex::new).collect());
    let compare = Arc::new(compare);
    let by = Arc::clone(&compare);
    // Each run is put in the order of the parts, in one piece: thousands of small ones would stay with the threads that
    // release them.
    let split = Arc::new(pool::map(runs.len(), ways, move |i| {
        let run = std::mem::take(&mut *lock(&runs[i]));
        let part: Vec<u16> = run.iter().map(|e| bounds.partition_point(|b| by(b, e).is_le()) as u16).collect();
        let mut starts = vec![0; parts + 1];
        part.iter().for_each(|p| starts[usize::from(*p) + 1] += 1);
        (0..parts).for_each(|p| starts[p + 1] += starts[p]);
        let (mut next, mut out) = (starts.clone(), run.first().map_or(Vec::new(), |e| vec![*e; run.len()]));
        for (e, p) in run.iter().zip(part) {
            let at = &mut next[usize::from(p)];
            out[*at] = *e;
            *at += 1;
        }
        (out, starts)
    }));
    pool::map(parts, ways, move |p| {
        let pieces: Vec<&[T]> = split.iter().map(|(all, starts)| &all[starts[p]..starts[p + 1]]).collect();
        let mut all = pieces.concat();
        all.sort_unstable_by(&*compare);
        finish(all)
    })
}

/// A number that sorts like the first key of a row as far as two of them differ, with the position of the row.
type Word = (i64, u32);

/// The first eight bytes as a number.
fn start_word(s: &[u8]) -> i64 {
    let mut first = [0; 8];
    let n = s.len().min(8);
    first[..n].copy_from_slice(&s[..n]);
    (u64::from_be_bytes(first) ^ 1 << 63) as i64
}

/// Kind of the values in a slot, and whether there is a `numeric` beside integers.
fn kind_of(rows: &[Row], slot: usize) -> (Class, bool) {
    let mut num = false;
    let class = rows.iter().fold(Class::Null, |c, r| {
        let k = Class::of(&r[slot]);
        num |= k == Class::Num;
        // Integers and exact numbers go by one scale.
        c.and(if k == Class::Num { Class::Int } else { k })
    });
    (class, num)
}

fn words(rows: &[Row], first: usize, k: SortKey, num: bool) -> Vec<Word> {
    let word = |v: &Value| match v {
        Value::Null => None,
        Value::Int(n) if num => Some(float_word(*n as f64)),
        Value::Int(n) | Value::Date(n) | Value::Ts(n) | Value::TsTz(n) => Some(*n),
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Text(s) => Some(start_word(s.as_bytes())),
        Value::Bytes(b) => Some(start_word(b)),
        Value::Float(_) => Some(key_word(v, TypeId::Float8, Rule::None)),
        Value::Num(_) => Some(key_word(v, TypeId::Numeric, Rule::None)),
        // Nearly in order: what is equal here is compared in full.
        Value::Interval(iv) => Some((iv.total() >> 32) as i64),
    };
    let of = |r: &Row| match word(&r[k.slot]) {
        None if k.nulls_first => i64::MIN,
        None => i64::MAX,
        Some(w) if k.desc => !w,
        Some(w) => w,
    };
    rows.iter().enumerate().map(|(i, r)| (of(r), (first + i) as u32)).collect()
}

/// Threads for work that takes one of them `ns`: as many as save more time than it takes to wake them. As long as
/// only few statements are `active`, unused processors cost nothing, so there may be more (`lean/Efficiency.lean`,
/// section 1).
pub fn thread_count(ns: usize, active: usize) -> usize {
    let p = ns / 250_000;
    if p <= 1 {
        return 1;
    }
    let n = pool::width();
    let spare = (4 * n).checked_div(active).unwrap_or(0).min(ns / 100_000);
    p.max(spare).min(n)
}

/// The first `most` rows in an order. Rows that are equal stay in their order.
pub fn sorted(mut rows: Vec<Row>, keys: &[SortKey], most: usize, active: usize) -> Vec<Row> {
    let Some(first) = keys.first().copied() else {
        rows.truncate(most);
        return rows;
    };
    let ways = thread_count(rows.len() * 150, active);
    let rows = Arc::new(rows);
    let all = Arc::clone(&rows);
    let pieces = pool::map(ways, ways, move |k| kind_of(&all[piece(all.len(), ways, k)], first.slot));
    let (class, num) = pieces.into_iter().fold((Class::Null, false), |(c, n), (class, num)| (c.and(class), n | num));
    if class == Class::Mixed || rows.len() >= u32::MAX as usize {
        // Values of several kinds only compare one by one.
        let mut rows = Arc::unwrap_or_clone(rows);
        rows.sort_by(|a, b| compare_rows(a, b, keys));
        rows.truncate(most);
        return rows;
    }
    let (shared, by) = (Arc::clone(&rows), keys.to_vec());
    let exact =
        keys.len() == 1 && matches!(class, Class::Int | Class::Date | Class::Ts | Class::TsTz | Class::Bool) && !num;
    let compare = Arc::new(move |a: &Word, b: &Word| {
        let c = a.0.cmp(&b.0);
        // Words of NULL can be those of the largest or smallest value.
        if c.is_ne() || exact && a.0 != i64::MAX && a.0 != i64::MIN {
            return c.then(a.1.cmp(&b.1));
        }
        compare_rows(&shared[a.1 as usize], &shared[b.1 as usize], &by).then(a.1.cmp(&b.1))
    });
    // If only the first ones count, every thread looks for the best of its piece.
    let (all, by) = (Arc::clone(&rows), Arc::clone(&compare));
    let runs = pool::map(ways, ways, move |k| {
        let some = piece(all.len(), ways, k);
        let mut words = words(&all[some.clone()], some.start, first, num);
        if most < words.len() / 4 {
            words.select_nth_unstable_by(most, &*by);
            words.truncate(most);
        }
        words
    });
    let order = split_sort(runs, ways, move |a: &Word, b: &Word| compare(a, b), |part| part);
    let mut rows = Arc::unwrap_or_clone(rows);
    let out = order.iter().flatten().take(most).map(|w| std::mem::take(&mut rows[w.1 as usize])).collect();
    drop_rows(rows, ways);
    out
}

/// Part `k` of `n` rows that `ways` threads share.
fn piece(n: usize, ways: usize, k: usize) -> Range<usize> {
    pool::share_start(n, ways, k)..pool::share_start(n, ways, k + 1)
}

/// Divide rows into `n` parts that several threads can take.
pub fn pieces(mut rows: Vec<Row>, n: usize) -> Vec<Mutex<Vec<Row>>> {
    let size = rows.len() / n + 1;
    let cut = |k: usize| Mutex::new(rows.split_off((k * size).min(rows.len())));
    let mut parts: Vec<_> = (0..n).rev().map(cut).collect();
    parts.reverse();
    parts
}

/// Giving back the memory of many rows takes as long as building them.
pub fn drop_rows(rows: Vec<Row>, ways: usize) {
    if ways > 1 {
        let parts = pieces(rows, ways);
        pool::map(ways, ways, move |k| drop(std::mem::take(&mut *lock(&parts[k]))));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::hash_u64;

    fn check(rows: Vec<Row>, keys: &[SortKey]) {
        let mut want = rows.clone();
        want.sort_by(|a, b| compare_rows(a, b, keys));
        for most in [usize::MAX, rows.len() / 2, 10, 0] {
            let got = sorted(rows.clone(), keys, most, 1);
            let n = most.min(rows.len());
            assert_eq!(format!("{got:?}"), format!("{:?}", &want[..n]), "{keys:?}");
        }
    }

    #[test]
    fn same_order_as_comparing_row_by_row() {
        let key = |slot, desc, nulls_first| SortKey { slot, desc, nulls_first };
        for n in [0, 1, 50, 30_000] {
            let rows: Vec<Row> = (0..n)
                .map(|i| {
                    let h = hash_u64(i);
                    let int = match h % 11 {
                        0 => Value::Null,
                        1 => Value::Int(i64::MAX),
                        2 => Value::Int(i64::MIN),
                        _ => Value::Int((h >> 40) as i64 % 1000),
                    };
                    let num = if h % 7 == 0 { Value::Int(3) } else { Value::Num(format!("{}.5", h >> 50).into()) };
                    let text = Value::text(format!("common start {}", h >> 52));
                    vec![int, num, text, Value::Float((h >> 30) as f64 / 7.0), Value::Int(i as i64)]
                })
                .collect();
            for (slot, desc, nulls) in [
                (0, false, false),
                (0, true, true),
                (0, true, false),
                (0, false, true),
                (1, false, false),
                (2, true, false),
                (3, false, false),
            ] {
                check(rows.clone(), &[key(slot, desc, nulls)]);
                check(rows.clone(), &[key(slot, desc, nulls), key(3, !desc, false)]);
            }
        }
        check(vec![vec![Value::Int(2)], vec![Value::Float(1.5)], vec![Value::text("1")]], &[key(0, false, false)]);
    }
}
