//! Values of a row: reading them from text, comparing and converting them as PostgreSQL does.

use std::cmp::Ordering;

use crate::bytes::{decode_hex, parse_i64, push_hex, push_i64};
use crate::datetime::{
    DATE_INF, DATE_NEG_INF, DAY_US, Interval, MAX_TS_DAYS, canonical_time, parse_date, parse_interval, parse_timestamp,
    push_date, push_timestamp, time_text,
};
use crate::error::{PgError, Res, pg_err};
use crate::fail;
use crate::hash::{Keyed, hash_i64, hash_u64};
use crate::json;
use crate::numeric::{Dec, parse_float, pow10, push_f64, small_cmp, small_decimal};
use crate::schema::{ColDef, Rule, TypeId, UserType};
use crate::text::Str;
use crate::zone;

/// A value.
#[derive(Clone, Debug, Default)]
pub enum Value {
    #[default]
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(Str),
    Bytes(Vec<u8>),
    /// A `numeric` as its canonical text, which is exact.
    Num(Str),
    /// Days since 1970-01-01.
    Date(i64),
    /// Microseconds since 1970-01-01.
    Ts(i64),
    /// The same in UTC.
    TsTz(i64),
    Interval(Interval),
}

/// A row.
pub type Row = Vec<Value>;

impl From<bool> for Value {
    fn from(b: bool) -> Self {
        Value::Bool(b)
    }
}

impl Value {
    pub fn text(s: impl Into<Str>) -> Value {
        Value::Text(s.into())
    }

    pub fn num(d: &Dec) -> Value {
        Value::Num(d.to_text().into())
    }

    #[inline]
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    #[inline]
    fn is_number(&self) -> bool {
        matches!(self, Value::Int(_) | Value::Float(_) | Value::Num(_))
    }

    /// The integer with which a column stores an integer, date or time.
    #[inline]
    pub fn stored_int(&self) -> Option<i64> {
        match self {
            Value::Int(n) | Value::Date(n) | Value::Ts(n) | Value::TsTz(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Int(n) => Some(*n),
            Value::Float(f) => Some(*f as i64),
            Value::Bool(b) => Some(i64::from(*b)),
            Value::Text(s) => parse_i64(s.as_bytes().trim_ascii()),
            Value::Num(s) => Dec::parse(s.as_bytes())?.to_i64(),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Float(f) => Some(*f),
            Value::Int(n) => Some(*n as f64),
            Value::Text(s) => parse_float(s.as_bytes()),
            Value::Num(s) => Some(Dec::parse(s.as_bytes())?.to_f64()),
            _ => None,
        }
    }

    /// The exact number; a text only counts if it is one.
    pub fn as_dec(&self) -> Option<Dec> {
        match self {
            Value::Num(s) | Value::Text(s) => Dec::parse(s.as_bytes()),
            Value::Int(n) => Some(Dec::from_i64(*n)),
            Value::Float(f) => Some(Dec::from_f64(*f)),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            Value::Int(n) => Some(*n != 0),
            Value::Text(s) => {
                let t = s.as_bytes().trim_ascii();
                let is = |words: &[&str]| words.iter().any(|w| t.eq_ignore_ascii_case(w.as_bytes()));
                if is(&["true", "t", "1", "yes", "y", "on"]) {
                    Some(true)
                } else if is(&["false", "f", "0", "no", "n", "off"]) {
                    Some(false)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// Append the value as PostgreSQL shows it; nothing for NULL.
    pub fn push_text(&self, out: &mut Vec<u8>) {
        match self {
            Value::Null => {}
            Value::Bool(b) => out.push(if *b { b't' } else { b'f' }),
            Value::Int(n) => push_i64(out, *n),
            Value::Float(f) => push_f64(*f, out),
            Value::Text(s) | Value::Num(s) => out.extend_from_slice(s.as_bytes()),
            Value::Bytes(raw) => {
                out.extend_from_slice(b"\\x");
                push_hex(out, raw);
            }
            Value::Date(d) => push_date(*d, out),
            Value::Ts(us) => push_timestamp(*us, false, out),
            Value::TsTz(us) => push_timestamp(*us, true, out),
            Value::Interval(iv) => out.extend_from_slice(iv.shown().as_bytes()),
        }
    }

    /// The value as text. What is text already is not copied.
    pub fn to_str(&self) -> Str {
        match self {
            Value::Text(s) | Value::Num(s) => s.clone(),
            other => {
                let mut b = Vec::with_capacity(32);
                other.push_text(&mut b);
                Str::from_stored(&b)
            }
        }
    }

    pub fn to_text(&self) -> String {
        self.to_str().as_str().to_owned()
    }

    /// Equal under the rules of `=`, and NULL equal to NULL.
    #[inline]
    pub fn same(&self, other: &Value) -> bool {
        match (self, other) {
            (Value::Int(x), Value::Int(y)) => x == y,
            (Value::Text(x), Value::Text(y)) => x == y,
            (Value::Null, Value::Null) => true,
            _ => compare(self, other) == Some(Ordering::Equal),
        }
    }

    /// The moment that a date or timestamp means. Without a zone, it is one on the clocks of the session.
    pub fn moment(&self) -> Option<i64> {
        let us = self.instant()?;
        Some(if matches!(self, Value::TsTz(_)) { us } else { zone::from_local(us) })
    }

    /// Microseconds of a date or timestamp; dates out of reach are infinite.
    fn instant(&self) -> Option<i64> {
        match self {
            Value::Date(d) if *d > MAX_TS_DAYS => Some(i64::MAX),
            Value::Date(d) if *d < -MAX_TS_DAYS => Some(i64::MIN),
            Value::Date(d) => Some(d * DAY_US),
            Value::Ts(us) | Value::TsTz(us) => Some(*us),
            _ => None,
        }
    }
}

/// Compare as `<`, `=` and `>` do; `None` if one is NULL or the types do not go together. A text is read as the type
/// of the other value, as PostgreSQL does with a literal.
pub fn compare(a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => Some(x.cmp(y)),
        (Value::Text(x), Value::Text(y)) => Some(x.cmp(y)),
        (Value::Null, _) | (_, Value::Null) => None,
        (Value::Bool(x), Value::Bool(_) | Value::Text(_)) => Some(x.cmp(&b.as_bool()?)),
        (Value::Bytes(x), Value::Bytes(y)) => Some(x.cmp(y)),
        (Value::Bytes(x), Value::Text(_)) => match coerce(b.clone(), TypeId::Bytea) {
            Ok(Value::Bytes(y)) => Some(x.cmp(&y)),
            _ => None,
        },
        (Value::Date(x), Value::Date(y)) => Some(x.cmp(y)),
        (Value::Date(x), Value::Text(s)) => Some(x.cmp(&parse_date(s.as_bytes())?)),
        (Value::Ts(x), Value::Text(s)) => Some(x.cmp(&parse_timestamp(s.as_bytes(), false)?)),
        (Value::TsTz(x), Value::Text(s)) => Some(x.cmp(&parse_timestamp(s.as_bytes(), true)?)),
        (Value::TsTz(x), _) => Some(x.cmp(&b.moment()?)),
        (_, Value::TsTz(y)) if !matches!(a, Value::Text(_)) => Some(a.moment()?.cmp(y)),
        (Value::Date(_) | Value::Ts(_), _) => Some(a.instant()?.cmp(&b.instant()?)),
        (Value::Interval(x), Value::Interval(y)) => Some(x.cmp(y)),
        (Value::Interval(x), Value::Text(s)) => Some(x.cmp(&parse_interval(s.as_str())?)),
        (Value::Num(s), Value::Num(t)) => small_cmp(s.as_bytes(), t.as_bytes()).or_else(|| compare_numbers(a, b)),
        (Value::Text(_), _) if !b.is_number() => compare(b, a).map(Ordering::reverse),
        _ if (a.is_number() || b.is_number()) => compare_numbers(a, b),
        _ => None,
    }
}

fn compare_numbers(a: &Value, b: &Value) -> Option<Ordering> {
    if matches!(a, Value::Float(_)) || matches!(b, Value::Float(_)) {
        return Some(compare_floats(a.as_f64()?, b.as_f64()?));
    }
    Some(a.as_dec()?.compare(&b.as_dec()?))
}

/// Order of floats in PostgreSQL: `NaN` is above everything else, and -0 equals 0.
#[inline]
pub fn compare_floats(a: f64, b: f64) -> Ordering {
    a.partial_cmp(&b).unwrap_or_else(|| a.is_nan().cmp(&b.is_nan()))
}

/// Order for sorting, in which NULL has a place.
#[inline]
pub fn compare_for_sort(a: &Value, b: &Value, nulls_first: bool) -> Ordering {
    match (a.is_null(), b.is_null()) {
        (false, false) => compare(a, b).unwrap_or(Ordering::Equal),
        (x, y) => {
            let c = x.cmp(&y);
            if nulls_first { c.reverse() } else { c }
        }
    }
}

/// A hash that is the same for all values that are [`Value::same`], whatever type a number has. It is another one in
/// every process.
pub fn hash_value(v: &Value) -> u64 {
    match v {
        Value::Null => 0x9e37_79b9_7f4a_7c15,
        Value::Bool(true) => 0x0100_0000_01b3,
        Value::Bool(false) => 0x0200_0000_01b3,
        Value::Int(n) | Value::Ts(n) | Value::TsTz(n) => hash_i64(*n),
        Value::Float(f) => hash_float(*f),
        Value::Text(s) => Keyed::default().bytes(s.as_bytes()),
        Value::Bytes(raw) => Keyed::default().bytes(raw),
        Value::Num(s) => {
            if let Some((m, scale)) = small_decimal(s.as_bytes())
                && m % pow10(scale) == 0
            {
                return hash_i64(m / pow10(scale));
            }
            let d = Dec::parse(s.as_bytes()).unwrap_or(Dec::ZERO);
            match d.to_i64() {
                Some(n) if d.trunc(0).compare(&d).is_eq() => hash_i64(n),
                _ => hash_float(d.to_f64()),
            }
        }
        Value::Date(_) => hash_i64(v.instant().unwrap_or(0)),
        Value::Interval(iv) => hash_i64(iv.total() as i64),
    }
}

fn hash_float(f: f64) -> u64 {
    if f > -9.0e15 && f < 9.0e15 && f.trunc() == f { hash_i64(f as i64) } else { hash_u64(float_bits(f)) }
}

/// The bits of a float, the same for 0 and -0.
#[inline]
pub fn float_bits(f: f64) -> u64 {
    if f == 0.0 { 0 } else { f.to_bits() }
}

fn to_int(v: &Value, ty: &str) -> Res<i64> {
    match v {
        Value::Int(n) => Ok(*n),
        Value::Bool(b) => Ok(i64::from(*b)),
        Value::Text(s) => {
            if let Some(n) = parse_i64(s.as_bytes().trim_ascii()) {
                return Ok(n);
            }
            if Dec::parse(s.as_bytes()).is_some_and(|d| d.scale == 0 && d.is_finite()) {
                fail!("22003", "value \"{s}\" is out of range for type {ty}");
            }
            fail!("22P02", "invalid input syntax for type {ty}: \"{s}\"")
        }
        Value::Num(s) => {
            let n = Dec::parse(s.as_bytes()).and_then(|d| d.to_i64());
            n.ok_or_else(|| pg_err("22003", format!("{ty} out of range")))
        }
        // A half goes to the even neighbour, like `rint()` in PostgreSQL.
        Value::Float(f) if *f > -9.223_372_036_854_7e18 && *f < 9.223_372_036_854_7e18 => {
            Ok(f.round_ties_even() as i64)
        }
        Value::Float(_) => fail!("22003", "{ty} out of range"),
        _ => fail!("42804", "cannot convert value to type {ty}"),
    }
}

/// A text is no date or time. If it has the form of one, a part of it is out of range.
fn bad_time(s: &str, ty: TypeId) -> PgError {
    let form = s.bytes().all(|c| c.is_ascii_digit() || b" -:.+TZ".contains(&c));
    if form && s.bytes().filter(|c| *c == b'-').count() >= 2 {
        return pg_err("22008", format!("date/time field value out of range: \"{s}\""));
    }
    pg_err("22007", format!("invalid input syntax for type {}: \"{s}\"", ty.sql_name()))
}

/// Convert a value to a type. Nothing is lost silently.
pub fn coerce(v: Value, ty: TypeId) -> Res<Value> {
    let malformed =
        |v: &Value| pg_err("22P02", format!("invalid input syntax for type {}: \"{}\"", ty.sql_name(), v.to_str()));
    Ok(match (ty, v) {
        (_, Value::Null) => Value::Null,
        // Most values have the right type already.
        (TypeId::Int8, v @ Value::Int(_))
        | (TypeId::Text, v @ Value::Text(_))
        | (TypeId::Numeric, v @ Value::Num(_))
        | (TypeId::Float8, v @ Value::Float(_))
        | (TypeId::Bool, v @ Value::Bool(_))
        | (TypeId::Date, v @ Value::Date(_))
        | (TypeId::Timestamp, v @ Value::Ts(_))
        | (TypeId::Timestamptz, v @ Value::TsTz(_))
        | (TypeId::Bytea, v @ Value::Bytes(_)) => v,
        (TypeId::Bool, v) => Value::Bool(v.as_bool().ok_or_else(|| malformed(&v))?),
        (TypeId::Int2, v) => {
            Value::Int(in_range(to_int(&v, "smallint")?, i64::from(i16::MIN), i64::from(i16::MAX), "smallint")?)
        }
        (TypeId::Int4, v) => {
            Value::Int(in_range(to_int(&v, "integer")?, i64::from(i32::MIN), i64::from(i32::MAX), "integer")?)
        }
        (TypeId::Int8, v) => Value::Int(to_int(&v, "bigint")?),
        (TypeId::Date, v @ (Value::Ts(us) | Value::TsTz(us))) => Value::Date(match us {
            i64::MAX => DATE_INF,
            i64::MIN => DATE_NEG_INF,
            _ if matches!(v, Value::TsTz(_)) => zone::to_local(us).div_euclid(DAY_US),
            _ => us.div_euclid(DAY_US),
        }),
        (TypeId::Date, Value::Text(s)) => match parse_date(s.as_bytes()) {
            Some(d) => Value::Date(d),
            None => return Err(bad_time(s.as_str(), ty)),
        },
        (TypeId::Date, _) => fail!("42804", "cannot convert value to type date"),
        (TypeId::Timestamp | TypeId::Timestamptz, v) => {
            let zoned = ty == TypeId::Timestamptz;
            let us = match &v {
                Value::Ts(u) if zoned => zone::from_local(*u),
                Value::TsTz(u) if !zoned => zone::to_local(*u),
                Value::Ts(u) | Value::TsTz(u) => *u,
                Value::Date(d) => {
                    if d.abs() > MAX_TS_DAYS && *d != DATE_INF && *d != DATE_NEG_INF {
                        fail!("22008", "date out of range for timestamp");
                    }
                    let us = v.instant().unwrap_or(0);
                    if zoned { zone::from_local(us) } else { us }
                }
                Value::Text(s) => match parse_timestamp(s.as_bytes(), zoned) {
                    Some(u) => u,
                    None => return Err(bad_time(s.as_str(), ty)),
                },
                _ => fail!("42804", "cannot convert value to type {}", ty.sql_name()),
            };
            if zoned { Value::TsTz(us) } else { Value::Ts(us) }
        }
        (TypeId::Float8, v) => {
            let f = v.as_f64().ok_or_else(|| malformed(&v))?;
            if f.is_infinite() && matches!(v, Value::Num(_)) && v.as_dec().is_some_and(|d| d.is_finite()) {
                fail!("22003", "\"{}\" is out of range for type double precision", v.to_str());
            }
            Value::Float(f)
        }
        (TypeId::Float4, v) => {
            let f = v.as_f64().ok_or_else(|| malformed(&v))?;
            let g = f64::from(f as f32);
            if g.is_infinite() && !f.is_infinite() || g == 0.0 && f != 0.0 {
                fail!("22003", "value out of range for type real");
            }
            Value::Float(g)
        }
        (TypeId::Text, Value::Bool(b)) => Value::text(if b { "true" } else { "false" }),
        (TypeId::Text, v) => Value::Text(v.to_str()),
        (TypeId::Numeric, v) => Value::num(&v.as_dec().ok_or_else(|| malformed(&v))?),
        (TypeId::Bytea, Value::Text(s)) => Value::Bytes(parse_bytea(s.as_bytes())?),
        (TypeId::Bytea, _) => fail!("22P02", "invalid input syntax for type bytea"),
    })
}

fn in_range(n: i64, lo: i64, hi: i64, ty: &str) -> Res<i64> {
    if (lo..=hi).contains(&n) { Ok(n) } else { Err(pg_err("22003", format!("{ty} out of range"))) }
}

/// `\x0aff`, or the older form with `\\` and `\012`.
fn parse_bytea(raw: &[u8]) -> Res<Vec<u8>> {
    if let [b'\\', b'x' | b'X', hex @ ..] = raw {
        return decode_hex(hex);
    }
    let mut out = Vec::with_capacity(raw.len());
    let mut rest = raw;
    loop {
        rest = match rest {
            [] => return Ok(out),
            [b'\\', b'\\', r @ ..] => {
                out.push(b'\\');
                r
            }
            [b'\\', a @ b'0'..=b'3', b @ b'0'..=b'7', c @ b'0'..=b'7', r @ ..] => {
                out.push((a - b'0') << 6 | (b - b'0') << 3 | (c - b'0'));
                r
            }
            [b'\\', ..] => return Err(pg_err("22P02", "invalid input syntax for type bytea")),
            [c, r @ ..] => {
                out.push(*c);
                r
            }
        };
    }
}

/// Number of characters.
pub fn char_count(s: &[u8]) -> usize {
    s.iter().filter(|b| **b & 0xC0 != 0x80).count()
}

/// Number of bytes of the first `n` characters.
pub fn char_prefix_len(s: &[u8], n: usize) -> usize {
    if s.is_ascii() {
        return n.min(s.len());
    }
    s.iter().enumerate().filter(|(_, b)| **b & 0xC0 != 0x80).nth(n).map_or(s.len(), |(i, _)| i)
}

fn canonical_uuid(s: &Str) -> Option<Str> {
    let mut raw = s.as_bytes().trim_ascii();
    if let [b'{', inner @ .., b'}'] = raw {
        raw = inner;
    }
    let mut out = Vec::with_capacity(36);
    let mut digits = 0;
    for c in raw {
        if *c == b'-' {
            // Hyphens are allowed behind every group of four digits.
            if digits == 0 || digits % 4 != 0 {
                return None;
            }
            continue;
        }
        if !c.is_ascii_hexdigit() || digits == 32 {
            return None;
        }
        if matches!(digits, 8 | 12 | 16 | 20) {
            out.push(b'-');
        }
        out.push(c.to_ascii_lowercase());
        digits += 1;
    }
    (digits == 32).then(|| Str::from_stored(&out))
}

/// Enforce what the declared type demands: length, precision, a valid `uuid` or `json`. An explicit cast cuts texts
/// that are too long, as `'abc'::varchar(2)` does.
pub fn apply_rule(v: Value, rule: Rule, cast: bool) -> Res<Value> {
    Ok(match (rule, v) {
        (Rule::None, v) => v,
        (Rule::Varchar(n) | Rule::Bpchar(n), Value::Text(s)) => {
            let blank = matches!(rule, Rule::Bpchar(_));
            let mut body = s.as_bytes();
            while blank && let [r @ .., b' '] = body {
                body = r;
            }
            let cut = char_prefix_len(body, n.max(0) as usize);
            // What is too long may only be blanks.
            if !cast && body[cut..].iter().any(|c| *c != b' ') {
                let ty = if blank { "character" } else { "character varying" };
                fail!("22001", "value too long for type {ty}({n})");
            }
            if cut == s.len() { Value::Text(s) } else { Value::Text(Str::from_stored(&body[..cut])) }
        }
        (Rule::Uuid, Value::Text(s)) => match canonical_uuid(&s) {
            Some(u) => Value::Text(u),
            None => fail!("22P02", "invalid input syntax for type uuid: \"{s}\""),
        },
        (Rule::Json, Value::Text(s)) => {
            json::check(s.as_str())?;
            Value::Text(s)
        }
        (Rule::Jsonb, Value::Text(s)) => Value::text(json::canon(s.as_str())?),
        (Rule::Numeric(p, scale), Value::Num(s)) => {
            // Values from another column of this type have the right form already.
            if let Some((m, have)) = small_decimal(s.as_bytes())
                && (1..=18).contains(&p)
                && have as i64 == scale
                && m != 0
                && m.abs() < pow10(p as usize)
            {
                return Ok(Value::Num(s));
            }
            let d = Dec::parse(s.as_bytes()).unwrap_or(Dec::NAN);
            if d.is_nan() {
                return Ok(Value::Num(s));
            }
            let r = d.round(scale);
            if !d.is_finite() {
                return Err(pg_err("22003", "numeric field overflow")
                    .detail(format!("A field with precision {p}, scale {scale} cannot hold an infinite value.")));
            }
            if r.digits.len() as i64 - r.scale as i64 > p - scale {
                let most = if p == scale { "1".to_owned() } else { format!("10^{}", p - scale) };
                return Err(pg_err("22003", "numeric field overflow").detail(format!(
                    "A field with precision {p}, scale {scale} must round to an absolute value less than {most}."
                )));
            }
            Value::num(&r)
        }
        (Rule::Interval, Value::Text(s)) => match parse_interval(s.as_str()) {
            Some(iv) => Value::Interval(iv),
            None => fail!("22007", "invalid input syntax for type interval: \"{s}\""),
        },
        (Rule::Time | Rule::TimeTz, v) if !v.is_null() => time_value(&v, rule == Rule::TimeTz)?,
        (Rule::Precision(n @ 0..6), v @ (Value::Ts(us) | Value::TsTz(us))) if us != i64::MAX && us != i64::MIN => {
            let unit = pow10((6 - n) as usize);
            let r = us.saturating_add(unit / 2).div_euclid(unit) * unit;
            if matches!(v, Value::Ts(_)) { Value::Ts(r) } else { Value::TsTz(r) }
        }
        (_, v) => v,
    })
}

/// Convert a value to the type of a column and enforce what it declares.
#[inline]
pub fn coerce_col(v: Value, c: &ColDef) -> Res<Value> {
    let mut v = coerce(v, c.ty)?;
    if c.rule() != Rule::None {
        v = apply_rule(v, c.rule(), false)?;
        // Columns keep intervals as text.
        if let Value::Interval(iv) = v {
            v = Value::text(iv.to_text());
        }
    }
    if c.ty == TypeId::Text && c.decl().ends_with("[]") {
        v = coerce_array(v, c)?;
    }
    match &c.user {
        None => Ok(v),
        Some(u) => check_user(v, u),
    }
}

/// A time of day as canonical text.
fn time_value(v: &Value, zoned: bool) -> Res<Value> {
    let text = match v {
        Value::Ts(us) => Some(time_text(us.rem_euclid(DAY_US), zoned.then(|| zone::offset_at(zone::from_local(*us))))),
        Value::TsTz(us) => Some(time_text(zone::to_local(*us).rem_euclid(DAY_US), zoned.then(|| zone::offset_at(*us)))),
        Value::Interval(iv) => Some(time_text(iv.us.rem_euclid(DAY_US), zoned.then_some(0))),
        v => canonical_time(v.to_str().as_str(), zoned, None),
    };
    match text {
        Some(t) => Ok(Value::text(t)),
        None => {
            let ty = if zoned { "time with time zone" } else { "time without time zone" };
            let raw = v.to_str();
            let digits = raw
                .as_str()
                .trim_ascii()
                .split(':')
                .take(2)
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
            if digits && raw.as_str().contains(':') {
                fail!("22008", "date/time field value out of range: \"{raw}\"");
            }
            fail!("22007", "invalid input syntax for type {ty}: \"{}\"", v.to_str())
        }
    }
}

/// An array of this declared type: every element as its type demands it, in the notation of PostgreSQL. Arrays with
/// several dimensions stay as they are written.
fn coerce_array(v: Value, c: &ColDef) -> Res<Value> {
    let Value::Text(raw) = &v else { return Ok(v) };
    let text = raw.as_str().trim_ascii();
    if text.starts_with("{{") || c.decl().ends_with("[][]") {
        return Ok(v);
    }
    let Some(elems) = array_elems(text) else {
        fail!("22P02", "malformed array literal: \"{raw}\"");
    };
    let mut one = elem_of(c);
    one.nullable = true;
    let elems = elems
        .into_iter()
        // The text does not depend on who writes it.
        .map(|e| e.map(|e| coerce_col(Value::Text(e), &one).map(|v| zone::in_utc(|| v.to_str()))).transpose())
        .collect::<Res<Vec<_>>>()?;
    Ok(Value::text(array_text(elems.iter().map(|e| e.as_ref().map(Str::as_str)))))
}

/// What the elements of an array column are, as a column.
fn elem_of(c: &ColDef) -> ColDef {
    let base = c.decl().strip_suffix("[]").unwrap_or("");
    let plain = base.split('(').next().unwrap_or("").trim_ascii();
    let ty = crate::schema::named_type(plain).map_or(TypeId::Text, |t| TypeId::from_oid(t.oid));
    let mut one = ColDef::new("", ty);
    one.set_decl(base);
    one
}

pub fn check_user(v: Value, u: &UserType) -> Res<Value> {
    match u {
        UserType::Enum(e) => e.check(v),
        UserType::Enums(e) => {
            for x in array_elems(v.to_str().as_str()).into_iter().flatten().flatten() {
                e.check(Value::Text(x))?;
            }
            Ok(v)
        }
        UserType::Domain(d) => {
            if d.not_null && v.is_null() {
                fail!("23502", "domain {} does not allow null values", d.name);
            }
            let row = [v];
            for (name, e) in &d.checks {
                if crate::eval::value(e, &row)?.as_bool() == Some(false) {
                    fail!("23514", "value for domain {} violates check constraint \"{name}\"", d.name);
                }
            }
            let [v] = row;
            Ok(v)
        }
    }
}

/// A text as an array with elements of the type `elem`.
pub fn convert_array(v: Value, elem: u32) -> Res<Value> {
    // Lists of the catalog (`int2vector`) become arrays.
    let v = match &v {
        Value::Text(s)
            if !s.as_str().starts_with('{')
                && s.as_bytes().iter().all(|c| matches!(c, b'0'..=b'9' | b' '))
                && !s.is_empty() =>
        {
            Value::text(format!("{{{}}}", s.as_str().split_ascii_whitespace().collect::<Vec<_>>().join(",")))
        }
        _ => v,
    };
    let Some(t) = crate::schema::sql_type(elem).filter(|_| matches!(v, Value::Text(_))) else { return Ok(v) };
    let mut c = ColDef::new("", TypeId::Text);
    c.set_decl(&format!("{}[]", t.sql));
    coerce_array(v, &c)
}

/// Elements of an array as text, `{1,"a b",NULL}`; `None` if it is not one, or has more dimensions.
pub fn array_elems(raw: &str) -> Option<Vec<Option<Str>>> {
    let inner = raw.strip_prefix('{')?.strip_suffix('}')?;
    let mut out = Vec::new();
    if inner.trim_ascii().is_empty() {
        return Some(out);
    }
    let mut cur = Vec::new();
    let (mut quoted, mut inside, mut escaped) = (false, false, false);
    for c in inner.bytes().chain(*b",") {
        if inside {
            match c {
                _ if escaped => {
                    cur.push(c);
                    escaped = false;
                }
                b'\\' => escaped = true,
                b'"' => inside = false,
                _ => cur.push(c),
            }
            continue;
        }
        match c {
            b'{' => return None,
            b'"' => {
                inside = true;
                quoted = true;
            }
            b',' => {
                let e = if quoted { cur.as_slice() } else { cur.trim_ascii() };
                let null = !quoted && e.eq_ignore_ascii_case(b"null");
                out.push(if null { None } else { Some(Str::from_utf8(e).unwrap_or_default()) });
                cur.clear();
                quoted = false;
            }
            _ => cur.push(c),
        }
    }
    (!inside).then_some(out)
}

/// Append an element of an array, in quotes if it needs them.
fn push_array_elem(out: &mut String, s: &str) {
    let special = |c: char| matches!(c, '{' | '}' | ',' | '"' | '\\' | ' ' | '\t' | '\n');
    if !s.is_empty() && !s.eq_ignore_ascii_case("null") && !s.contains(special) {
        out.push_str(s);
        return;
    }
    out.push('"');
    for c in s.chars() {
        if matches!(c, '"' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
}

/// An array in text form.
pub fn array_text<'a>(elems: impl IntoIterator<Item = Option<&'a str>>) -> String {
    let mut out = String::from("{");
    for (i, e) in elems.into_iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        match e {
            Some(s) => push_array_elem(&mut out, s),
            None => out.push_str("NULL"),
        }
    }
    out.push('}');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> Value {
        Value::text(s)
    }

    fn n(s: &str) -> Value {
        Value::Num(s.into())
    }

    #[test]
    fn values_stay_small() {
        assert_eq!(size_of::<Str>(), 24);
        assert_eq!(size_of::<Value>(), 32);
    }

    #[test]
    fn comparisons_across_types() {
        use Ordering::{Equal, Greater, Less};
        for (a, b, want) in [
            (Value::Int(2), t("10"), Some(Less)),
            (t("10"), Value::Int(2), Some(Greater)),
            (Value::Int(2), n("2.00"), Some(Equal)),
            (Value::Int(2), Value::Float(1.5), Some(Greater)),
            (Value::Int(2), t("x"), None),
            (Value::Null, Value::Int(1), None),
            (Value::Bool(true), t("no"), Some(Greater)),
            (Value::Bool(true), Value::Int(1), None),
            (t("no"), Value::Bool(true), Some(Less)),
            (Value::Date(0), t("1970-01-02"), Some(Less)),
            (t("1970-01-02"), Value::Date(0), Some(Greater)),
            (Value::Date(1), Value::Ts(DAY_US), Some(Equal)),
            (Value::Date(DATE_INF), Value::Ts(i64::MAX), Some(Equal)),
            (Value::Bytes(vec![1]), t("\\x02"), Some(Less)),
            (t("\\x02"), Value::Bytes(vec![1]), Some(Greater)),
            (Value::Float(f64::NAN), Value::Float(1.0), Some(Greater)),
            (Value::Float(-0.0), Value::Float(0.0), Some(Equal)),
            (Value::Int(1), Value::Date(1), None),
            (t("b"), t("a"), Some(Greater)),
        ] {
            assert_eq!(compare(&a, &b), want, "{a:?} {b:?}");
        }
    }

    #[test]
    fn equal_numbers_have_equal_hashes() {
        let h = |v: Value| hash_value(&v);
        assert_eq!(h(Value::Int(5)), h(n("5.00")));
        assert_eq!(h(Value::Int(5)), h(Value::Float(5.0)));
        assert_eq!(h(n("12345678901234567890")), h(n("12345678901234567890.0")));
        assert_eq!(h(n("0.5")), h(Value::Float(0.5)));
        assert_eq!(h(n("0.50")), h(n("0.5")));
        assert_eq!(h(Value::Date(3)), h(Value::Ts(3 * DAY_US)));
        assert_eq!(h(Value::Float(0.0)), h(Value::Float(-0.0)));
    }

    #[test]
    fn conversions() {
        let to = |v, ty| coerce(v, ty).map(|v| v.to_text()).map_err(|e| e.code);
        assert_eq!(to(t(" 42 "), TypeId::Int4).as_deref(), Ok("42"));
        assert_eq!(to(Value::Float(2.5), TypeId::Int4).as_deref(), Ok("2"));
        assert_eq!(to(Value::Float(-3.5), TypeId::Int8).as_deref(), Ok("-4"));
        assert_eq!(to(Value::Int(40000), TypeId::Int2), Err("22003"));
        assert_eq!(to(t("99999999999999999999"), TypeId::Int8), Err("22003"));
        assert_eq!(to(t("1.5"), TypeId::Int8), Err("22P02"));
        assert_eq!(to(Value::Bool(true), TypeId::Text).as_deref(), Ok("true"));
        assert_eq!(to(Value::Float(1e300), TypeId::Float4), Err("22003"));
        assert_eq!(to(t("a\\\\b\\001"), TypeId::Bytea).as_deref(), Ok("\\x615c6201"));
        assert_eq!(to(Value::Int(1), TypeId::Date), Err("42804"));
        assert_eq!(to(Value::Ts(-1), TypeId::Date).as_deref(), Ok("1969-12-31"));
    }

    #[test]
    fn declared_lengths_and_forms() {
        let apply = |v, r, cast| apply_rule(v, r, cast).map(|v| v.to_text()).map_err(|e| e.code);
        assert_eq!(apply(t("äöü"), Rule::Varchar(3), false).as_deref(), Ok("äöü"));
        assert_eq!(apply(t("äöü  "), Rule::Varchar(4), false).as_deref(), Ok("äöü "));
        assert_eq!(apply(t("äöüx"), Rule::Varchar(3), false), Err("22001"));
        assert_eq!(apply(t("äöüx"), Rule::Varchar(3), true).as_deref(), Ok("äöü"));
        assert_eq!(apply(t("ab   "), Rule::Bpchar(3), false).as_deref(), Ok("ab"));
        assert_eq!(apply(n("1.005"), Rule::Numeric(5, 2), false).as_deref(), Ok("1.01"));
        assert_eq!(apply(n("1.50"), Rule::Numeric(5, 2), false).as_deref(), Ok("1.50"));
        assert_eq!(apply(n("999.995"), Rule::Numeric(5, 2), false), Err("22003"));
        assert_eq!(apply(n("Infinity"), Rule::Numeric(5, 2), false), Err("22003"));
        assert_eq!(apply(n("NaN"), Rule::Numeric(5, 2), false).as_deref(), Ok("NaN"));
        let u = "{A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11}";
        assert_eq!(apply(t(u), Rule::Uuid, false).as_deref(), Ok("a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"));
        assert_eq!(apply(t("a0eebc99"), Rule::Uuid, false), Err("22P02"));
        assert_eq!(apply(t("a0e-ebc999c0b4ef8bb6d6bb9bd380a11"), Rule::Uuid, false), Err("22P02"));
        assert_eq!(apply(Value::Ts(1_234_567), Rule::Precision(1), false).as_deref(), Ok("1970-01-01 00:00:01.2"));
    }

    #[test]
    fn arrays() {
        let show = |s: &str| array_elems(s).map(|e| array_text(e.iter().map(|x| x.as_ref().map(Str::as_str))));
        for s in ["{}", "{1,2}", "{\"a b\",NULL,\"NULL\"}", "{\"\"}", "{\"a\\\"b\\\\\"}"] {
            assert_eq!(show(s).as_deref(), Some(s));
        }
        assert_eq!(show("{ a , null }").as_deref(), Some("{a,NULL}"));
        for bad in ["", "1,2", "{{1}}", "{\"a}"] {
            assert_eq!(show(bad), None, "{bad}");
        }
    }
}
