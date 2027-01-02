//! Keys for hashing: distinct rows, groups, and sets of values.

use crate::bytes::{push_i64, push_u64};
use crate::hash::Map;
use crate::keymap::KeyMap;
use crate::numeric::{Dec, pow10, push_f64, small_decimal};
use crate::value::{Row, Value};

/// Values of the same kind are equal if and only if their keys are; see [`push_key`]. Values of different kinds have
/// to be compared one by one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Class {
    /// Nothing but NULL so far.
    #[default]
    Null,
    Bool,
    /// Integers, and `numeric` beside them.
    Int,
    Num,
    Float,
    Text,
    Bytes,
    Date,
    Ts,
    TsTz,
    Interval,
    /// Several kinds.
    Mixed,
}

impl Class {
    #[inline]
    pub fn of(v: &Value) -> Class {
        match v {
            Value::Null => Class::Null,
            Value::Bool(_) => Class::Bool,
            Value::Int(_) => Class::Int,
            Value::Num(_) => Class::Num,
            Value::Float(_) => Class::Float,
            Value::Text(_) => Class::Text,
            Value::Bytes(_) => Class::Bytes,
            Value::Date(_) => Class::Date,
            Value::Ts(_) => Class::Ts,
            Value::TsTz(_) => Class::TsTz,
            Value::Interval(_) => Class::Interval,
        }
    }

    /// The class of the keys: integers and exact numbers go together.
    #[inline]
    pub fn key(self) -> Class {
        if self == Class::Num { Class::Int } else { self }
    }

    /// The class of values of both kinds.
    #[inline]
    pub fn and(self, other: Class) -> Class {
        match (self, other) {
            (a, b) if a == b => a,
            (Class::Null, x) | (x, Class::Null) => x,
            _ => Class::Mixed,
        }
    }
}

/// The integer that a value is equal to.
#[inline]
pub fn whole(v: &Value) -> Option<i64> {
    match v {
        Value::Int(n) => Some(*n),
        Value::Num(s) => match small_decimal(s.as_bytes()) {
            Some((m, 0)) => Some(m),
            Some((m, scale)) => (m % pow10(scale) == 0).then(|| m / pow10(scale)),
            None => {
                let d = v.as_dec().filter(Dec::is_finite)?;
                if d.trunc(0).compare(&d).is_eq() { d.to_i64() } else { None }
            }
        },
        _ => None,
    }
}

/// Append bytes that are the same exactly for equal values of one kind.
#[inline]
pub fn push_key(out: &mut Vec<u8>, v: &Value) {
    match v {
        Value::Null => out.push(b'N'),
        Value::Bool(b) => out.push(b'0' + u8::from(*b)),
        Value::Int(n) => {
            out.push(b'I');
            push_i64(out, *n);
            out.push(b'|');
        }
        Value::Num(s) => {
            // 1.0 and 1.00 are the same key, and 2.0 is the integer 2.
            let mut raw = s.as_bytes();
            if raw.contains(&b'.') {
                while let [r @ .., b'0'] = raw {
                    raw = r;
                }
                if let [r @ .., b'.'] = raw {
                    raw = r;
                }
            }
            out.push(b'I');
            out.extend_from_slice(raw);
            out.push(b'|');
        }
        Value::Date(n) | Value::Ts(n) | Value::TsTz(n) => {
            out.push(b'V');
            out.extend_from_slice(&n.to_le_bytes());
        }
        Value::Interval(iv) => {
            out.push(b'L');
            out.extend_from_slice(&iv.total().to_le_bytes());
        }
        Value::Float(f) => {
            out.push(b'F');
            push_f64(if *f == 0.0 { 0.0 } else { *f }, out);
            out.push(b'|');
        }
        Value::Text(s) => {
            out.push(b'T');
            push_u64(out, s.len() as u64);
            out.push(b':');
            out.extend_from_slice(s.as_bytes());
        }
        Value::Bytes(b) => {
            out.push(b'X');
            push_u64(out, b.len() as u64);
            out.push(b':');
            out.extend_from_slice(b);
        }
    }
}

/// Key of several values.
pub fn key_of(vals: &[Value]) -> Vec<u8> {
    let mut b = Vec::with_capacity(vals.len() * 12);
    vals.iter().for_each(|v| push_key(&mut b, v));
    b
}

/// Distinct tuples with a fast test for membership.
#[derive(Debug, Default)]
pub struct KeySet {
    pub items: Vec<Row>,
    /// Kind of each member of the tuples.
    classes: Vec<Class>,
    /// Single integers.
    ints: KeyMap,
    /// Everything else, and the integers as well once there is anything else.
    other: Map<Box<[u8]>, u32>,
}

impl KeySet {
    /// Add a tuple without NULL.
    pub fn add(&mut self, key: Row) {
        self.place(key);
    }

    /// Add a tuple without NULL and return its place in `items`.
    pub fn place(&mut self, key: Row) -> usize {
        self.classes.resize(key.len(), Class::Null);
        for (c, v) in self.classes.iter_mut().zip(&key) {
            *c = c.and(Class::of(v).key());
        }
        if let ([Value::Int(n)], true) = (key.as_slice(), self.other.is_empty()) {
            if let Some(at) = self.ints.get(*n) {
                return at;
            }
            self.ints.insert(*n, self.items.len());
            self.items.push(key);
            return self.items.len() - 1;
        }
        if self.other.is_empty() {
            self.other.extend(self.items.iter().zip(0..).map(|(i, at)| (key_of(i).into_boxed_slice(), at)));
        }
        let new = self.items.len() as u32;
        let at = *self.other.entry(key_of(&key).into_boxed_slice()).or_insert(new);
        if at == new {
            self.items.push(key);
        }
        at as usize
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Kind of the values, for a set of single values.
    pub fn class(&self) -> Class {
        self.classes.first().copied().unwrap_or_default()
    }

    /// Is a tuple without NULL in the set?
    pub fn contains(&self, key: &[Value]) -> bool {
        self.find(key).is_some()
    }

    /// The place of a tuple without NULL in `items`.
    pub fn find(&self, key: &[Value]) -> Option<usize> {
        if self.items.is_empty() {
            return None;
        }
        if key.iter().zip(&self.classes).any(|(v, c)| Class::of(v).key() != *c) {
            return self.items.iter().position(|i| i.iter().zip(key).all(|(a, b)| a.same(b)));
        }
        match key {
            [v] if self.other.is_empty() => self.ints.get(whole(v)?),
            _ => self.other.get(key_of(key).as_slice()).map(|at| *at as usize),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sets_of_one_and_of_several_kinds() {
        let n = |s: &str| Value::Num(s.into());
        let mut s = KeySet::default();
        assert!(!s.contains(&[Value::Int(1)]));
        for i in [1, 5, 5, 9] {
            s.add(vec![Value::Int(i)]);
        }
        assert_eq!(s.items.len(), 3);
        assert!(s.contains(&[Value::Int(5)]) && !s.contains(&[Value::Int(6)]));
        assert!(s.contains(&[n("5.00")]) && !s.contains(&[n("5.01")]) && s.contains(&[Value::Float(9.0)]));
        s.add(vec![n("2.50")]);
        s.add(vec![n("2.5")]);
        s.add(vec![n("5.0")]);
        assert_eq!(s.items.len(), 4);
        assert!(s.contains(&[Value::Int(5)]) && s.contains(&[n("2.500")]) && !s.contains(&[n("3")]));
        let mut t = KeySet::default();
        t.add(vec![Value::text("a"), Value::Int(1)]);
        assert!(t.contains(&[Value::text("a"), Value::Int(1)]));
        assert!(!t.contains(&[Value::text("a1"), Value::Int(1)]) && !t.contains(&[Value::text("a"), Value::Int(2)]));
    }

    #[test]
    fn keys_do_not_run_into_each_other() {
        let t = |s: &str| Value::text(s);
        assert_ne!(key_of(&[t("a"), t("bc")]), key_of(&[t("ab"), t("c")]));
        assert_ne!(key_of(&[t("N")]), key_of(&[Value::Null]));
        assert_ne!(key_of(&[Value::Int(1), Value::Int(23)]), key_of(&[Value::Int(12), Value::Int(3)]));
        assert_eq!(key_of(&[Value::Float(-0.0)]), key_of(&[Value::Float(0.0)]));
    }
}
