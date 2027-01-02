//! A column of a block of rows: typed values side by side, a bit per NULL, and the smallest and largest integer.

use crate::schema::TypeId;
use crate::text::Str;
use crate::value::Value;

/// The values. Slots with NULL hold 0, an empty text and so on: sums do not have to look for them.
#[derive(Clone, Debug)]
enum Data {
    I32(Vec<i32>),
    I64(Vec<i64>),
    F64(Vec<f64>),
    Bool(Vec<bool>),
    Text(Texts),
    Bytes(Vec<Vec<u8>>),
}

/// Integers of a column as they are stored.
#[derive(Clone, Copy, Debug)]
pub enum Ints<'a> {
    I32(&'a [i32]),
    I64(&'a [i64]),
}

/// Call `$body` with `$xs` as `&[i32]` or `&[i64]`.
#[macro_export]
macro_rules! with_ints {
    ($ints:expr, $xs:ident => $body:expr) => {
        match $ints {
            $crate::column::Ints::I32($xs) => $body,
            $crate::column::Ints::I64($xs) => {
                // Only for the smaller integers a conversion changes something.
                #[allow(clippy::useless_conversion)]
                let r = $body;
                r
            }
        }
    };
}

/// Texts one behind the other. Equal neighbours share their bytes, and a column of empty texts needs no memory.
#[derive(Clone, Debug, Default)]
struct Texts {
    bytes: Vec<u8>,
    spans: Vec<Span>,
    count: usize,
    /// Size of `bytes` at which it pays to remove the texts nobody refers to any more.
    limit: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Span {
    at: u32,
    len: u32,
}

/// Most bytes the texts of a column can have in one block.
const TEXT_MOST: usize = u32::MAX as usize;

/// The bounds of integers and whether they never go down, see [`Column::tighten`].
fn smooth<T: Copy + Ord + Into<i64>>(
    v: &mut [T],
    least: T,
    gone: impl Fn(usize) -> bool,
    null: impl Fn(usize) -> bool,
) -> (i64, i64, bool) {
    let (mut lo, mut hi, mut sorted) = (i64::MAX, i64::MIN, true);
    // What the next row that is gone gets. In front of the first row that is there, this is less than anything.
    let mut last = least;
    for (s, n) in v.iter_mut().enumerate() {
        if gone(s) {
            *n = last;
        } else if null(s) {
            sorted = false;
        } else {
            sorted &= last <= *n;
            last = *n;
            (lo, hi) = (lo.min(last.into()), hi.max(last.into()));
        }
    }
    (lo, hi, sorted)
}

impl Texts {
    #[inline]
    fn bytes_of(&self, s: Span) -> &[u8] {
        &self.bytes[s.at as usize..s.at as usize + s.len as usize]
    }

    #[inline]
    fn get(&self, slot: usize) -> &[u8] {
        if self.spans.is_empty() { &[] } else { self.bytes_of(self.spans[slot]) }
    }

    /// Where `raw` is stored: at the end, or where the last slot has the same text.
    fn store(&mut self, raw: &[u8]) -> Span {
        if let Some(last) = self.spans.last()
            && last.len as usize == raw.len()
            && self.bytes_of(*last) == raw
        {
            return *last;
        }
        let at = self.bytes.len();
        assert!(at + raw.len() <= TEXT_MOST, "the caller checks that a text fits");
        self.bytes.extend_from_slice(raw);
        Span { at: at as u32, len: raw.len() as u32 }
    }

    fn push(&mut self, raw: &[u8]) {
        if !raw.is_empty() && self.spans.is_empty() {
            self.spans = vec![Span::default(); self.count];
        }
        if !raw.is_empty() {
            let s = self.store(raw);
            self.spans.push(s);
        } else if !self.spans.is_empty() {
            self.spans.push(Span::default());
        }
        self.count += 1;
    }

    fn set(&mut self, slot: usize, raw: &[u8]) {
        if self.spans.is_empty() {
            if raw.is_empty() {
                return;
            }
            self.spans = vec![Span::default(); self.count];
        }
        if raw.is_empty() {
            self.spans[slot] = Span::default();
            return;
        }
        if self.bytes.len() + raw.len() > self.limit {
            self.compact(raw.len());
        }
        self.spans[slot] = self.store(raw);
    }

    /// Bytes the slots refer to. They can share some, so there may be fewer.
    fn live(&self) -> usize {
        self.spans.iter().map(|s| s.len as usize).sum()
    }

    /// Keep only what the slots refer to. The next time is after as much new text again.
    fn compact(&mut self, more: usize) {
        let live = self.live();
        if live * 2 < self.bytes.len() || self.bytes.len() + more > TEXT_MOST {
            let mut new = Vec::with_capacity(live + live / 2);
            let (mut from, mut to) = (Span::default(), Span::default());
            for s in self.spans.iter_mut().filter(|s| s.len > 0) {
                // Neighbours with the same text go on sharing it.
                if *s != from {
                    from = *s;
                    to = Span { at: new.len() as u32, len: s.len };
                    new.extend_from_slice(&self.bytes[s.at as usize..s.at as usize + s.len as usize]);
                }
                *s = to;
            }
            self.bytes = new;
        }
        self.limit = if self.bytes.len() < 2048 { 4096 } else { self.bytes.len() * 2 };
    }

    fn pop(&mut self) {
        self.count = self.count.saturating_sub(1);
        if let Some(s) = self.spans.pop()
            && s.len > 0
            && (s.at + s.len) as usize == self.bytes.len()
            && self.spans.last().is_none_or(|l| l.at != s.at)
        {
            self.bytes.truncate(s.at as usize);
        }
    }
}

/// One column of a block.
#[derive(Clone, Debug)]
pub struct Column {
    data: Data,
    ty: TypeId,
    /// A bit per row, as long as there is a NULL.
    nulls: Vec<u64>,
    null_count: u32,
    /// Integers that never went down from one row to the next, in no version, and without NULL.
    sorted: bool,
    /// Bounds of all integers that were ever here; `lo > hi` if there were none.
    lo: i64,
    hi: i64,
}

impl Column {
    /// A column with room for `cap` rows.
    pub fn new(ty: TypeId, cap: usize) -> Column {
        let data = match ty {
            TypeId::Int2 | TypeId::Int4 | TypeId::Date => Data::I32(Vec::with_capacity(cap)),
            TypeId::Int8 | TypeId::Timestamp | TypeId::Timestamptz => Data::I64(Vec::with_capacity(cap)),
            TypeId::Float4 | TypeId::Float8 => Data::F64(Vec::with_capacity(cap)),
            TypeId::Bool => Data::Bool(Vec::with_capacity(cap)),
            TypeId::Text | TypeId::Numeric => Data::Text(Texts::default()),
            TypeId::Bytea => Data::Bytes(Vec::new()),
        };
        Column { data, ty, nulls: Vec::new(), null_count: 0, sorted: true, lo: i64::MAX, hi: i64::MIN }
    }

    pub fn ty(&self) -> TypeId {
        self.ty
    }

    pub fn len(&self) -> usize {
        match &self.data {
            Data::I32(v) => v.len(),
            Data::I64(v) => v.len(),
            Data::F64(v) => v.len(),
            Data::Bool(v) => v.len(),
            Data::Text(t) => t.count,
            Data::Bytes(v) => v.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn is_null(&self, slot: usize) -> bool {
        self.nulls.get(slot >> 6).is_some_and(|w| w >> (slot & 63) & 1 != 0)
    }

    pub fn null_count(&self) -> usize {
        self.null_count as usize
    }

    /// The bits of the NULLs, if there are any. Rows behind the last word have a value.
    #[inline]
    pub fn nulls(&self) -> Option<&[u64]> {
        (!self.nulls.is_empty()).then_some(&self.nulls)
    }

    fn set_null(&mut self, slot: usize, null: bool) {
        if null == self.is_null(slot) {
            return;
        }
        let bit = 1 << (slot & 63);
        if null {
            if self.nulls.len() <= slot >> 6 {
                self.nulls.resize((slot >> 6) + 1, 0);
            }
            self.nulls[slot >> 6] |= bit;
            self.null_count += 1;
            self.sorted = false;
        } else {
            self.nulls[slot >> 6] &= !bit;
            self.null_count -= 1;
            if self.null_count == 0 {
                self.nulls = Vec::new();
            }
        }
    }

    #[inline]
    fn note(&mut self, n: i64) {
        self.sorted &= n >= self.hi;
        self.lo = self.lo.min(n);
        self.hi = self.hi.max(n);
    }

    /// Bounds of all integers in here; older versions of rows count as well.
    #[inline]
    pub fn bounds(&self) -> Option<(i64, i64)> {
        (self.lo <= self.hi).then_some((self.lo, self.hi))
    }

    /// Do the integers never decrease from row to row? Then there is no NULL either.
    #[inline]
    pub fn is_sorted(&self) -> bool {
        self.sorted
    }

    /// The integers of a column that holds integers, dates or timestamps.
    #[inline]
    pub fn ints(&self) -> Option<Ints<'_>> {
        match &self.data {
            Data::I32(v) => Some(Ints::I32(v)),
            Data::I64(v) => Some(Ints::I64(v)),
            _ => None,
        }
    }

    /// The integer in a slot; `None` for NULL and for columns without integers.
    #[inline]
    pub fn int(&self, slot: usize) -> Option<i64> {
        if self.is_null(slot) {
            return None;
        }
        match &self.data {
            Data::I32(v) => Some(i64::from(v[slot])),
            Data::I64(v) => Some(v[slot]),
            _ => None,
        }
    }

    /// Bytes of a text or `numeric`.
    #[inline]
    pub fn text(&self, slot: usize) -> &[u8] {
        if let Data::Text(t) = &self.data { t.get(slot) } else { &[] }
    }

    /// The slots from 0 to `rows` of a sorted column whose integers lie between `lo` and `hi`.
    pub fn sorted_range(&self, lo: i64, hi: i64, rows: usize) -> (usize, usize) {
        match &self.data {
            Data::I32(v) => between(&v[..rows], lo, hi),
            Data::I64(v) => between(&v[..rows], lo, hi),
            _ => (0, rows),
        }
    }

    /// Is there room for this value? Only the texts of a block have a limit.
    pub fn has_room(&self, v: &Value) -> bool {
        match (&self.data, v) {
            (Data::Text(t), Value::Text(s) | Value::Num(s)) => {
                t.bytes.len() + s.len() <= TEXT_MOST || t.live() + s.len() <= TEXT_MOST
            }
            _ => true,
        }
    }

    pub fn push(&mut self, v: &Value) {
        let slot = self.len();
        match &mut self.data {
            Data::I32(d) => d.push(int_of(v) as i32),
            Data::I64(d) => d.push(int_of(v)),
            Data::F64(d) => d.push(v.as_f64().unwrap_or(0.0)),
            Data::Bool(d) => d.push(matches!(v, Value::Bool(true))),
            Data::Text(t) => match v {
                Value::Text(s) | Value::Num(s) => t.push(s.as_bytes()),
                other => t.push(other.to_str().as_bytes()),
            },
            Data::Bytes(d) => d.push(if let Value::Bytes(b) = v { b.clone() } else { Vec::new() }),
        }
        self.noted(slot, v);
    }

    pub fn set(&mut self, slot: usize, v: &Value) {
        if self.sorted && !v.is_null() && self.int(slot).is_some_and(|old| old != int_of(v)) {
            self.sorted = false;
        }
        match &mut self.data {
            Data::I32(d) => d[slot] = int_of(v) as i32,
            Data::I64(d) => d[slot] = int_of(v),
            Data::F64(d) => d[slot] = v.as_f64().unwrap_or(0.0),
            Data::Bool(d) => d[slot] = matches!(v, Value::Bool(true)),
            Data::Text(t) => match v {
                Value::Text(s) | Value::Num(s) => t.set(slot, s.as_bytes()),
                other => t.set(slot, other.to_str().as_bytes()),
            },
            Data::Bytes(d) => d[slot] = if let Value::Bytes(b) = v { b.clone() } else { Vec::new() },
        }
        let sorted = self.sorted;
        self.noted(slot, v);
        // The value was there before, so its place among its neighbours is the same.
        self.sorted = sorted && !v.is_null();
    }

    /// Bounds and order of integers as the rows have them that are still there. Nobody sees older versions any more, nor
    /// the rows that are `gone`: these get values of their neighbours, so that they are not in the way.
    pub fn tighten(&mut self, gone: impl Fn(usize) -> bool) {
        if !matches!(self.data, Data::I32(_) | Data::I64(_)) {
            return;
        }
        if self.null_count > 0 {
            (0..self.len()).filter(|s| gone(*s)).for_each(|s| self.set_null(s, false));
        }
        let nulls = &self.nulls;
        let null = |s: usize| nulls.get(s >> 6).is_some_and(|w| w >> (s & 63) & 1 != 0);
        (self.lo, self.hi, self.sorted) = match &mut self.data {
            Data::I32(v) => smooth(v, i32::MIN, gone, null),
            Data::I64(v) => smooth(v, i64::MIN, gone, null),
            _ => return,
        };
    }

    fn noted(&mut self, slot: usize, v: &Value) {
        self.set_null(slot, v.is_null());
        if !v.is_null() && matches!(self.data, Data::I32(_) | Data::I64(_)) {
            self.note(int_of(v));
        }
    }

    /// Append an integer to a column of integers; any other column gets it as a value.
    #[inline]
    pub fn push_int(&mut self, n: i64) {
        match &mut self.data {
            Data::I32(d) => d.push(n as i32),
            Data::I64(d) => d.push(n),
            _ => return self.push(&Value::Int(n)),
        }
        self.note(n);
    }

    /// Append a text to a column of texts.
    #[inline]
    pub fn push_text(&mut self, raw: &[u8]) {
        match &mut self.data {
            Data::Text(t) => t.push(raw),
            _ => self.push(&Value::Text(Str::from_stored(raw))),
        }
    }

    /// Nothing more comes for now: give back the memory that was taken ahead.
    pub fn seal(&mut self) {
        fn fit<T>(v: &mut Vec<T>) {
            if v.capacity() > v.len() + v.len() / 8 {
                v.shrink_to_fit();
            }
        }
        match &mut self.data {
            Data::I32(v) => fit(v),
            Data::I64(v) => fit(v),
            Data::F64(v) => fit(v),
            Data::Bool(v) => fit(v),
            Data::Text(t) => {
                fit(&mut t.bytes);
                fit(&mut t.spans);
            }
            Data::Bytes(v) => fit(v),
        }
    }

    /// Is there room for a text of this length at the end?
    pub fn has_room_for(&self, len: usize) -> bool {
        if let Data::Text(t) = &self.data { t.bytes.len() + len <= TEXT_MOST } else { true }
    }

    /// Append a value of another column of the same type.
    pub fn push_from(&mut self, from: &Column, slot: usize) {
        match (from.is_null(slot), &self.data, &from.data) {
            (true, ..) => self.push(&Value::Null),
            (_, Data::Text(_), Data::Text(t)) => self.push_text(t.get(slot)),
            _ => self.push(&from.get(slot)),
        }
    }

    /// Remove the last value.
    pub fn pop(&mut self) {
        let Some(slot) = self.len().checked_sub(1) else { return };
        let sorted = self.sorted;
        self.set_null(slot, false);
        self.sorted = sorted;
        match &mut self.data {
            Data::I32(v) => v.truncate(slot),
            Data::I64(v) => v.truncate(slot),
            Data::F64(v) => v.truncate(slot),
            Data::Bool(v) => v.truncate(slot),
            Data::Text(t) => t.pop(),
            Data::Bytes(v) => v.truncate(slot),
        }
    }

    /// Append a value as the WAL and checkpoints have it.
    pub fn encode(&self, slot: usize, out: &mut Vec<u8>) {
        match &self.data {
            _ if self.is_null(slot) => out.push(0),
            Data::I32(v) if self.ty != TypeId::Date => crate::codec::encode_int(i64::from(v[slot]), out),
            Data::I64(v) if self.ty == TypeId::Int8 => crate::codec::encode_int(v[slot], out),
            Data::Text(t) if self.ty == TypeId::Text => crate::codec::encode_text(t.get(slot), out),
            _ => crate::codec::encode_value(&self.get(slot), out),
        }
    }

    #[inline]
    pub fn get(&self, slot: usize) -> Value {
        if self.is_null(slot) {
            return Value::Null;
        }
        match &self.data {
            Data::I32(v) if self.ty == TypeId::Date => Value::Date(i64::from(v[slot])),
            Data::I32(v) => Value::Int(i64::from(v[slot])),
            Data::I64(v) => match self.ty {
                TypeId::Timestamp => Value::Ts(v[slot]),
                TypeId::Timestamptz => Value::TsTz(v[slot]),
                _ => Value::Int(v[slot]),
            },
            Data::F64(v) => Value::Float(v[slot]),
            Data::Bool(v) => Value::Bool(v[slot]),
            Data::Text(t) => {
                let s = Str::from_stored(t.get(slot));
                if self.ty == TypeId::Numeric { Value::Num(s) } else { Value::Text(s) }
            }
            Data::Bytes(v) => Value::Bytes(v[slot].clone()),
        }
    }
}

/// The integer behind a value of a column of integers, dates or timestamps.
#[inline]
fn int_of(v: &Value) -> i64 {
    match v {
        Value::Int(n) | Value::Date(n) | Value::Ts(n) | Value::TsTz(n) => *n,
        _ => 0,
    }
}

fn between<T: Copy + Into<i64>>(v: &[T], lo: i64, hi: i64) -> (usize, usize) {
    let from = v.partition_point(|x| (*x).into() < lo);
    (from, from + v[from..].partition_point(|x| (*x).into() <= hi))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(c: &Column) -> Vec<String> {
        (0..c.len()).map(|i| c.get(i).to_text()).collect()
    }

    #[test]
    fn every_type_keeps_its_values() {
        for (ty, a, b) in [
            (TypeId::Int4, Value::Int(-5), Value::Int(7)),
            (TypeId::Int8, Value::Int(1 << 40), Value::Int(3)),
            (TypeId::Float8, Value::Float(1.5), Value::Float(-2.0)),
            (TypeId::Bool, Value::Bool(true), Value::Bool(false)),
            (TypeId::Text, Value::text("ä"), Value::text("")),
            (TypeId::Numeric, Value::Num("1.50".into()), Value::Num("2".into())),
            (TypeId::Bytea, Value::Bytes(vec![1, 2]), Value::Bytes(vec![])),
            (TypeId::Date, Value::Date(3), Value::Date(-3)),
            (TypeId::Timestamptz, Value::TsTz(5), Value::TsTz(-5)),
        ] {
            let mut c = Column::new(ty, 4);
            let all = [&a, &Value::Null, &b, &a];
            all.iter().for_each(|v| c.push(v));
            for (i, v) in all.iter().enumerate() {
                assert_eq!(format!("{:?}", c.get(i)), format!("{v:?}"));
            }
            c.set(1, &b);
            c.set(0, &Value::Null);
            assert!(c.is_null(0) && c.get(1).same(&b) && c.null_count() == 1);
            c.set(0, &a);
            assert!(c.nulls().is_none() && c.get(0).same(&a));
            let mut d = Column::new(ty, 0);
            d.push_from(&c, 2);
            assert!(d.get(0).same(&b));
            c.pop();
            assert_eq!(c.len(), 3);
        }
    }

    #[test]
    fn sorted_columns_and_bounds() {
        let mut c = Column::new(TypeId::Int4, 0);
        assert_eq!(c.bounds(), None);
        [1, 3, 3, 8].iter().for_each(|n| c.push_int(*n));
        assert!(c.is_sorted());
        assert_eq!(c.sorted_range(2, 3, 4), (1, 3));
        assert_eq!(c.sorted_range(9, 10, 4), (4, 4));
        c.set(1, &Value::Int(3));
        assert!(c.is_sorted());
        c.set(1, &Value::Int(2));
        assert!(!c.is_sorted());
        assert_eq!(c.bounds(), Some((1, 8)));
        let mut d = Column::new(TypeId::Int8, 0);
        d.push_int(5);
        d.push(&Value::Null);
        assert!(!d.is_sorted());
    }

    #[test]
    fn overwritten_texts_do_not_pile_up() {
        let mut c = Column::new(TypeId::Text, 0);
        (0..100).for_each(|i| c.push(&Value::text(if i < 50 { "same" } else { "other" })));
        for round in 0..2000 {
            c.set(round % 100, &Value::text(format!("text number {round}")));
        }
        let Data::Text(t) = &c.data else { unreachable!() };
        assert!(t.bytes.len() < 10_000, "{}", t.bytes.len());
        assert_eq!(texts(&c)[7], "text number 1907");
        let mut empty = Column::new(TypeId::Text, 0);
        (0..3).for_each(|_| empty.push_text(b""));
        empty.set(1, &Value::text("x"));
        assert_eq!(texts(&empty), ["", "x", ""]);
    }
}
