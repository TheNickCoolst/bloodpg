//! Functions whose result only depends on their arguments. Texts count in characters.

use crate::bytes::{code_point, push_hex};
use crate::datetime::{
    DATE_INF, DATE_NEG_INF, DAY_US, Interval, MAX_TS_DAYS, civil_from_days, days_from_civil, difference, parse_interval,
};
use crate::error::{PgError, Res, pg_err};
use crate::fail;
use crate::func::Func;
use crate::json;
use crate::md5::md5;
use crate::numeric::{Dec, scaled_text};
use crate::pghash::pg_hash;
use crate::regex::is_word_char;
use crate::schema::TypeId;
use crate::text::{Str, lower, upper};
use crate::value::{Value, array_elems, array_text, char_count, char_prefix_len, coerce, compare};
use crate::zone;

/// Longest text that a function builds. PostgreSQL stops at 1 GB.
pub const MAX_TEXT: usize = 1 << 28;

pub fn text_too_long() -> PgError {
    pg_err("54000", "requested length too large: bloodpg builds texts of up to 256 MB")
}

fn no_function(name: &str) -> PgError {
    pg_err("42883", format!("function {name} does not exist with these arguments"))
}

fn int_arg(v: &Value, name: &str) -> Res<i64> {
    match v {
        Value::Int(n) => Ok(*n),
        Value::Text(s) => {
            let n = crate::bytes::parse_i64(s.as_bytes().trim_ascii());
            n.ok_or_else(|| pg_err("22P02", format!("invalid input syntax for type integer: \"{s}\"")))
        }
        _ => Err(no_function(name)),
    }
}

fn float_arg(v: &Value, name: &str) -> Res<f64> {
    v.as_f64().ok_or_else(|| no_function(name))
}

// ---- texts

/// The characters from `from` up to, but without `to`.
fn chars_between(s: &str, from: usize, to: usize) -> &str {
    if to <= from {
        return "";
    }
    let rest = &s[char_prefix_len(s.as_bytes(), from)..];
    &rest[..char_prefix_len(rest.as_bytes(), to - from)]
}

/// Positions in front of the first character count, but have nothing to give.
fn substring(s: &str, start: i64, len: Option<i64>) -> Res<&str> {
    if len.is_some_and(|n| n < 0) {
        fail!("22011", "negative substring length not allowed");
    }
    let before = |n: i64| usize::try_from(n - 1).unwrap_or(0);
    let to = len.and_then(|n| start.checked_add(n)).map_or(usize::MAX, before);
    Ok(chars_between(s, before(start.max(1)), to))
}

/// The first or last `n` characters. A negative number says how many to leave out at the other end.
fn left_right(s: &str, n: i64, left: bool) -> &str {
    let len = char_count(s.as_bytes());
    let size = usize::try_from(n.unsigned_abs()).unwrap_or(usize::MAX);
    let k = if n >= 0 { size.min(len) } else { len.saturating_sub(size) };
    if left { chars_between(s, 0, k) } else { chars_between(s, len - k, len) }
}

fn pad(s: &str, n: i64, fill: &str, left: bool) -> Res<String> {
    let want = usize::try_from(n).unwrap_or(0);
    let len = char_count(s.as_bytes());
    if len >= want || fill.is_empty() {
        return Ok(chars_between(s, 0, want).to_owned());
    }
    let (need, each) = (want - len, char_count(fill.as_bytes()));
    if want > MAX_TEXT || (need / each + 1) * fill.len() + s.len() > MAX_TEXT {
        return Err(text_too_long());
    }
    let padding = fill.repeat(need / each) + chars_between(fill, 0, need % each);
    Ok(if left { padding + s } else { s.to_owned() + &padding })
}

fn replace(s: &str, from: &str, to: &str) -> Res<String> {
    if from.is_empty() {
        return Ok(s.to_owned());
    }
    if to.len() > from.len() && s.len() / from.len() * to.len() > MAX_TEXT {
        // The most that can come out is too much: count what really does.
        if s.len() + s.matches(from).count() * (to.len() - from.len()) > MAX_TEXT {
            return Err(text_too_long());
        }
    }
    Ok(s.replace(from, to))
}

fn split_part(s: &str, sep: &str, n: i64) -> Res<String> {
    if n == 0 {
        fail!("22023", "field position must not be zero");
    }
    if sep.is_empty() {
        return Ok(if n == 1 || n == -1 { s.to_owned() } else { String::new() });
    }
    let at = usize::try_from(n.unsigned_abs() - 1).unwrap_or(usize::MAX);
    let part = if n > 0 { s.split(sep).nth(at) } else { s.rsplit(sep).nth(at) };
    Ok(part.unwrap_or_default().to_owned())
}

/// Upper case behind everything that is not a letter or digit.
fn initcap(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut inside = false;
    for c in s.chars() {
        let one = c.encode_utf8(&mut [0; 4]).to_owned();
        out += &if inside { lower(&one) } else { upper(&one) };
        inside = c != '_' && is_word_char(u32::from(c));
    }
    out
}

/// A name with `"` around it if it needs that.
pub fn quote_name(s: &str) -> String {
    let plain = s.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
        && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && RESERVED.binary_search(&s).is_err();
    if plain { s.to_owned() } else { format!("\"{}\"", s.replace('"', "\"\"")) }
}

/// Words that PostgreSQL does not take as a name without quotes, in their order.
pub const RESERVED: &[&str] = &[
    "all",
    "analyse",
    "analyze",
    "and",
    "any",
    "array",
    "as",
    "asc",
    "asymmetric",
    "authorization",
    "between",
    "bigint",
    "binary",
    "bit",
    "boolean",
    "both",
    "case",
    "cast",
    "char",
    "character",
    "check",
    "coalesce",
    "collate",
    "collation",
    "column",
    "concurrently",
    "constraint",
    "create",
    "cross",
    "current_catalog",
    "current_date",
    "current_role",
    "current_schema",
    "current_time",
    "current_timestamp",
    "current_user",
    "dec",
    "decimal",
    "default",
    "deferrable",
    "desc",
    "distinct",
    "do",
    "else",
    "end",
    "except",
    "exists",
    "extract",
    "false",
    "fetch",
    "float",
    "for",
    "foreign",
    "freeze",
    "from",
    "full",
    "grant",
    "greatest",
    "group",
    "grouping",
    "having",
    "ilike",
    "in",
    "initially",
    "inner",
    "inout",
    "int",
    "integer",
    "intersect",
    "interval",
    "into",
    "is",
    "isnull",
    "join",
    "lateral",
    "leading",
    "least",
    "left",
    "like",
    "limit",
    "localtime",
    "localtimestamp",
    "national",
    "natural",
    "nchar",
    "none",
    "normalize",
    "not",
    "notnull",
    "null",
    "nullif",
    "numeric",
    "offset",
    "on",
    "only",
    "or",
    "order",
    "out",
    "outer",
    "overlaps",
    "overlay",
    "placing",
    "position",
    "precision",
    "primary",
    "real",
    "references",
    "returning",
    "right",
    "row",
    "select",
    "session_user",
    "setof",
    "similar",
    "smallint",
    "some",
    "substring",
    "symmetric",
    "system_user",
    "table",
    "tablesample",
    "then",
    "time",
    "timestamp",
    "to",
    "trailing",
    "treat",
    "trim",
    "true",
    "union",
    "unique",
    "user",
    "using",
    "values",
    "varchar",
    "variadic",
    "verbose",
    "when",
    "where",
    "window",
    "with",
];

// ---- numbers

/// An infinite result is an error unless an argument was infinite.
fn finite(x: f64, args: &[f64]) -> Res<Value> {
    if x.is_infinite() && args.iter().all(|a| a.is_finite()) {
        fail!("22003", "value out of range: overflow");
    }
    Ok(Value::Float(x))
}

fn float_function(func: Func, name: &str, v: &[Value]) -> Res<Value> {
    let x = float_arg(&v[0], name)?;
    Ok(Value::Float(match func {
        Func::Sqrt if x < 0.0 => fail!("2201F", "cannot take square root of a negative number"),
        Func::Sqrt => x.sqrt(),
        Func::Cbrt => {
            // One step of Newton's method corrects the last digit.
            let y = x.cbrt();
            if y == 0.0 || !y.is_finite() { y } else { y - (y * y * y - x) / (3.0 * y * y) }
        }
        Func::Exp => return finite(x.exp(), &[x]),
        Func::Ln | Func::Log | Func::Log10 => {
            for a in v {
                let y = float_arg(a, name)?;
                if y <= 0.0 {
                    let what = if y == 0.0 { "zero" } else { "a negative number" };
                    fail!("2201E", "cannot take logarithm of {what}");
                }
            }
            match v.get(1) {
                _ if func == Func::Ln => x.ln(),
                None => x.log10(),
                Some(_) if x == 1.0 => fail!("22012", "division by zero"),
                Some(y) => float_arg(y, name)?.ln() / x.ln(),
            }
        }
        Func::Power => {
            let y = float_arg(&v[1], name)?;
            if x == 0.0 && y < 0.0 {
                fail!("2201F", "zero raised to a negative power is undefined");
            }
            if x < 0.0 && y.is_finite() && y != y.floor() {
                fail!("2201F", "a negative number raised to a non-integer power yields a complex result");
            }
            return finite(x.powf(y), &[x, y]);
        }
        Func::Asin | Func::Acos if x.abs() > 1.0 => fail!("22003", "input is out of range"),
        Func::Asin => x.asin(),
        Func::Acos => x.acos(),
        Func::Atan => x.atan(),
        Func::Atan2 => x.atan2(float_arg(&v[1], name)?),
        Func::Sinh => x.sinh(),
        Func::Cosh => x.cosh(),
        Func::Tanh => x.tanh(),
        Func::Degrees => return finite(x.to_degrees(), &[x]),
        Func::Radians => x.to_radians(),
        _ if x.is_infinite() => fail!("22003", "input is out of range"),
        Func::Cot => 1.0 / x.tan(),
        Func::Sin => x.sin(),
        Func::Cos => x.cos(),
        _ => x.tan(),
    }))
}

fn abs(v: &Value, name: &str) -> Res<Value> {
    Ok(match v {
        Value::Int(x) => Value::Int(x.checked_abs().ok_or_else(|| pg_err("22003", "bigint out of range"))?),
        Value::Float(x) => Value::Float(x.abs()),
        _ => {
            let d = v.as_dec().ok_or_else(|| no_function(name))?;
            Value::num(&if d.neg { d.negate() } else { d })
        }
    })
}

fn sign(v: &Value, name: &str) -> Res<Value> {
    Ok(match v {
        Value::Int(x) => Value::Int(x.signum()),
        Value::Float(x) => Value::Float(if *x == 0.0 || x.is_nan() { 0.0 } else { x.signum() }),
        _ => {
            let d = v.as_dec().ok_or_else(|| no_function(name))?;
            Value::Num(
                if d.is_nan() {
                    "NaN"
                } else if d.is_zero() {
                    "0"
                } else if d.neg {
                    "-1"
                } else {
                    "1"
                }
                .into(),
            )
        }
    })
}

fn round(func: Func, name: &str, v: &[Value]) -> Res<Value> {
    match (func, &v[0]) {
        (Func::Floor | Func::Ceil, Value::Int(x)) => return Ok(Value::Int(*x)),
        (Func::Floor, Value::Float(x)) => return Ok(Value::Float(x.floor())),
        (Func::Ceil, Value::Float(x)) => return Ok(Value::Float(x.ceil())),
        (Func::Round, Value::Float(x)) if v.len() == 1 => return Ok(Value::Float(x.round_ties_even())),
        (Func::Trunc, Value::Float(x)) if v.len() == 1 => return Ok(Value::Float(x.trunc())),
        _ => {}
    }
    let d = v[0].as_dec().ok_or_else(|| no_function(name))?;
    let places = v.get(1).map_or(Ok(0), |p| int_arg(p, name))?.clamp(-2000, 2000);
    Ok(Value::num(&match func {
        Func::Floor => d.floor(),
        Func::Ceil => d.ceil(),
        Func::Round => d.round(places),
        _ => d.trunc(places),
    }))
}

// ---- dates

/// What the clocks of the session show at a moment, in microseconds; the same as [`instant`] for everything that has no
/// zone.
pub fn clock(v: &Value) -> Res<i64> {
    let us = instant(v)?;
    Ok(if matches!(v, Value::TsTz(_)) { zone::to_local(us) } else { us })
}

/// The moment that a date or time means: without a zone, it is one on the clocks of the session.
pub fn moment(v: &Value) -> Res<i64> {
    let us = instant(v)?;
    Ok(if matches!(v, Value::TsTz(_)) { us } else { zone::from_local(us) })
}

/// Microseconds since 1970. A text is read as a timestamp.
pub fn instant(v: &Value) -> Res<i64> {
    match v {
        Value::Ts(u) | Value::TsTz(u) => Ok(*u),
        Value::Date(d) if *d >= DATE_INF => Ok(i64::MAX),
        Value::Date(d) if *d <= DATE_NEG_INF => Ok(i64::MIN),
        Value::Date(d) if d.abs() > MAX_TS_DAYS => Err(pg_err("22008", "date out of range for timestamp")),
        Value::Date(d) => Ok(d * DAY_US),
        Value::Text(_) => match coerce(v.clone(), TypeId::Timestamp)? {
            Value::Ts(u) => Ok(u),
            _ => Err(pg_err("22007", "invalid input syntax for type timestamp")),
        },
        _ => Err(pg_err("42883", "a date or time was expected")),
    }
}

/// n / 10^scale as `numeric`.
fn decimal(n: i64, scale: usize) -> Value {
    Value::text(scaled_text(n, scale)).into_num()
}

impl Value {
    fn into_num(self) -> Value {
        if let Value::Text(s) = self { Value::Num(s) } else { self }
    }
}

/// 0 is Sunday.
pub fn weekday(days: i64) -> i64 {
    (days + 4).rem_euclid(7)
}

fn monday(days: i64) -> i64 {
    days - (weekday(days) + 6) % 7
}

/// Year and number of the ISO week. It belongs to the year in which its Thursday is.
pub fn iso_week(days: i64) -> (i64, i64) {
    let thursday = monday(days) + 3;
    let (y, ..) = civil_from_days(thursday);
    (y, (thursday - days_from_civil(y, 1, 1)) / 7 + 1)
}

fn no_unit(unit: &str, ty: &str) -> PgError {
    pg_err("0A000", format!("unit \"{unit}\" not supported for type {ty}"))
}

/// Shown years have no year 0.
fn shown_year(y: i64) -> i64 {
    if y > 0 { y } else { y - 1 }
}

fn century(y: i64, len: i64) -> i64 {
    if y > 0 { (y + len - 1) / len } else { -((len - y) / len) }
}

/// `years`, `mons` and so on under one name.
fn unit_name(raw: &str) -> String {
    let low = raw.to_lowercase();
    match low.as_str() {
        "years" | "y" | "yr" | "yrs" => "year",
        "months" | "mon" | "mons" => "month",
        "days" | "d" => "day",
        "hours" | "h" | "hr" | "hrs" => "hour",
        "minutes" | "m" | "min" | "mins" => "minute",
        "seconds" | "s" | "sec" | "secs" => "second",
        "milliseconds" | "ms" | "msec" => "millisecond",
        "microseconds" | "us" | "usec" => "microsecond",
        "weeks" | "w" => "week",
        "qtr" => "quarter",
        "decades" | "dec" => "decade",
        "centuries" | "c" | "cent" => "century",
        "millennia" | "mil" => "millennium",
        _ => return low,
    }
    .to_owned()
}

fn extract(unit: &str, v: &Value) -> Res<Value> {
    let f = unit_name(unit);
    if let Value::Interval(iv) = v {
        return interval_field(&f, *iv);
    }
    if let Value::Text(s) = v
        && let Some(iv) = parse_interval(s.as_str())
    {
        return interval_field(&f, iv);
    }
    let us = instant(v)?;
    let ty = match v {
        Value::Date(_) => "date",
        Value::TsTz(_) => "timestamp with time zone",
        _ => "timestamp without time zone",
    };
    let of_zone = matches!(f.as_str(), "timezone" | "timezone_hour" | "timezone_minute");
    let of_day = of_zone || matches!(f.as_str(), "hour" | "minute" | "second" | "millisecond" | "microsecond");
    if matches!(v, Value::Date(_)) && of_day {
        return Err(no_unit(&f, ty));
    }
    if us == i64::MAX || us == i64::MIN {
        return match f.as_str() {
            "epoch" | "year" | "decade" | "century" | "millennium" | "julian" | "isoyear" => {
                Ok(Value::Num(if us > 0 { "Infinity" } else { "-Infinity" }.into()))
            }
            "day" | "month" | "quarter" | "week" | "dow" | "isodow" | "doy" => Ok(Value::Null),
            _ if of_day => Ok(Value::Null),
            _ => Err(no_unit(&f, ty)),
        };
    }
    let shown = clock(v)?;
    let (days, tod) = (shown.div_euclid(DAY_US), shown.rem_euclid(DAY_US));
    let (y, m, d) = civil_from_days(days);
    Ok(Value::Int(match f.as_str() {
        "epoch" if matches!(v, Value::Date(_)) => return Ok(decimal(days * 86_400, 0)),
        "epoch" => return Ok(decimal(us, 6)),
        "second" => return Ok(decimal(tod % 60_000_000, 6)),
        "millisecond" => return Ok(decimal(tod % 60_000_000, 3)),
        "year" => shown_year(y),
        "month" => m,
        "day" => d,
        "hour" => tod / 3_600_000_000,
        "minute" => tod / 60_000_000 % 60,
        "microsecond" => tod % 60_000_000,
        "quarter" => (m - 1) / 3 + 1,
        "dow" => weekday(days),
        "isodow" => (weekday(days) + 6) % 7 + 1,
        "doy" => days - days_from_civil(y, 1, 1) + 1,
        "week" => iso_week(days).1,
        "isoyear" => shown_year(iso_week(days).0),
        "decade" => y.div_euclid(10),
        "century" => century(y, 100),
        "millennium" => century(y, 1000),
        "timezone" if matches!(v, Value::TsTz(_)) => zone::offset_at(us),
        "timezone_hour" if matches!(v, Value::TsTz(_)) => zone::offset_at(us) / 3600,
        "timezone_minute" if matches!(v, Value::TsTz(_)) => zone::offset_at(us) / 60 % 60,
        _ => return Err(no_unit(&f, ty)),
    }))
}

fn interval_field(f: &str, iv: Interval) -> Res<Value> {
    let (months, days) = (i64::from(iv.months), i64::from(iv.days));
    let years = months / 12;
    Ok(Value::Int(match f {
        "epoch" => {
            // A year has 365.25 days, a month 30.
            let secs =
                (years * 1461 / 4 * 86_400 + years * 1461 % 4 * 21_600).checked_add((months % 12 * 30 + days) * 86_400);
            let us = secs.and_then(|s| s.checked_mul(1_000_000)).and_then(|us| us.checked_add(iv.us));
            return Ok(decimal(us.ok_or_else(|| pg_err("22008", "interval out of range"))?, 6));
        }
        "second" => return Ok(decimal(iv.us % 60_000_000, 6)),
        "millisecond" => return Ok(decimal(iv.us % 60_000_000, 3)),
        "year" => years,
        "month" => months % 12,
        "day" => days,
        "hour" => iv.us / 3_600_000_000,
        "minute" => iv.us / 60_000_000 % 60,
        "microsecond" => iv.us % 60_000_000,
        "quarter" => months % 12 / 3 + 1,
        "decade" => years / 10,
        "century" => years / 100,
        "millennium" => years / 1000,
        _ => return Err(no_unit(f, "interval")),
    }))
}

pub fn date_trunc(unit: &str, v: &Value) -> Res<Value> {
    let f = unit_name(unit);
    if let Value::Interval(iv) = v {
        let (months, us) = (|n: i32| iv.months / n * n, |n: i64| iv.us / n * n);
        let whole = |months| Interval { months, days: 0, us: 0 };
        return Ok(Value::Interval(match f.as_str() {
            "microsecond" => *iv,
            "millisecond" => Interval { us: us(1000), ..*iv },
            "second" => Interval { us: us(1_000_000), ..*iv },
            "minute" => Interval { us: us(60_000_000), ..*iv },
            "hour" => Interval { us: us(3_600_000_000), ..*iv },
            "day" => Interval { us: 0, ..*iv },
            "month" => whole(iv.months),
            "quarter" => whole(months(3)),
            "year" => whole(months(12)),
            "decade" => whole(months(120)),
            "century" => whole(months(1200)),
            "millennium" => whole(months(12_000)),
            _ => return Err(no_unit(&f, "interval")),
        }));
    }
    // A date becomes a timestamp with time zone, as in PostgreSQL.
    let zoned = matches!(v, Value::TsTz(_) | Value::Date(_));
    let us = clock(v)?;
    if us == i64::MAX || us == i64::MIN {
        return Ok(if zoned { Value::TsTz(us) } else { Value::Ts(us) });
    }
    if let (Value::TsTz(at), false, "microsecond" | "millisecond" | "second" | "minute" | "hour") =
        (v, zone::is_utc(), f.as_str())
    {
        // Within an hour that comes twice, the distance to UTC stays what it is.
        let offset = us - at;
        return match date_trunc(unit, &Value::Ts(us))? {
            Value::Ts(us) => Ok(Value::TsTz(us - offset)),
            v => Ok(v),
        };
    }
    let wrap = |us| if zoned { Value::TsTz(zone::from_local(us)) } else { Value::Ts(us) };
    let days = us.div_euclid(DAY_US);
    let (y, m, _) = civil_from_days(days);
    let first = match f.as_str() {
        "microsecond" => return Ok(wrap(us)),
        "millisecond" => return Ok(wrap(us.div_euclid(1000) * 1000)),
        "second" => return Ok(wrap(us.div_euclid(1_000_000) * 1_000_000)),
        "minute" => return Ok(wrap(us.div_euclid(60_000_000) * 60_000_000)),
        "hour" => return Ok(wrap(us.div_euclid(3_600_000_000) * 3_600_000_000)),
        "day" => days,
        "week" => monday(days),
        "month" => days_from_civil(y, m, 1),
        "quarter" => days_from_civil(y, (m - 1) / 3 * 3 + 1, 1),
        "year" => days_from_civil(y, 1, 1),
        "decade" => days_from_civil(y.div_euclid(10) * 10, 1, 1),
        "century" => days_from_civil((y - 1).div_euclid(100) * 100 + 1, 1, 1),
        "millennium" => days_from_civil((y - 1).div_euclid(1000) * 1000 + 1, 1, 1),
        _ => return Err(no_unit(&f, if zoned { "timestamp with time zone" } else { "timestamp without time zone" })),
    };
    if first < -MAX_TS_DAYS {
        fail!("22008", "timestamp out of range");
    }
    Ok(wrap(first * DAY_US))
}

/// A date some days later or earlier.
pub fn shift_date(d: i64, n: i64) -> Res<Value> {
    if d >= DATE_INF || d <= DATE_NEG_INF {
        return Ok(Value::Date(d));
    }
    // 4713-01-01 BC to 5874897-12-31
    let r = d.checked_add(n).filter(|r| (-2_440_588..=2_145_031_948).contains(r));
    r.map(Value::Date).ok_or_else(|| pg_err("22008", "date out of range"))
}

/// The time from `b` to `a`.
pub fn time_between(a: i64, b: i64) -> Res<Value> {
    if [a, b].iter().any(|x| *x == i64::MAX || *x == i64::MIN) {
        fail!("22008", "interval out of range: bloodpg has no infinite intervals");
    }
    let d = a.checked_sub(b).ok_or_else(|| pg_err("22008", "interval out of range"))?;
    difference(d).map(Value::Interval).ok_or_else(|| pg_err("22008", "interval out of range"))
}

// ---- arrays and JSON

/// The elements of an array. Lists of the catalog (`int2vector`) have blanks between theirs.
pub fn elems(v: &Value) -> Res<Vec<Option<Str>>> {
    let raw = v.to_str();
    if !raw.as_str().starts_with('{')
        && !raw.is_empty()
        && raw.as_bytes().iter().all(|c| matches!(c, b'0'..=b'9' | b' '))
    {
        return Ok(raw.as_str().split_ascii_whitespace().map(|n| Some(Str::from(n))).collect());
    }
    array_elems(raw.as_str()).ok_or_else(|| pg_err("22P02", format!("malformed array literal: \"{raw}\"")))
}

fn joined(l: &[Option<Str>], r: &[Option<Str>]) -> Value {
    Value::text(array_text(l.iter().chain(r).map(|x| x.as_ref().map(Str::as_str))))
}

fn element(v: &Value) -> Vec<Option<Str>> {
    vec![(!v.is_null()).then(|| v.to_str())]
}

fn array_cat(func: Func, l: &Value, r: &Value) -> Res<Value> {
    if func == Func::ArrayCat && l.is_null() && r.is_null() {
        return Ok(Value::Null);
    }
    let list = |v: &Value| if v.is_null() { Ok(Vec::new()) } else { elems(v) };
    let l = if func == Func::ArrayPrepend { element(l) } else { list(l)? };
    let r = if func == Func::ArrayAppend { element(r) } else { list(r)? };
    Ok(joined(&l, &r))
}

fn json_get(v: &Value, key: &Value, as_text: bool) -> Res<Value> {
    let (doc, name) = (v.to_str(), key.to_str());
    let key = if let Value::Int(n) = key { json::Key::Element(*n) } else { json::Key::Member(name.as_str()) };
    Ok(match json::get(doc.as_str(), &key)? {
        Some(raw) if as_text => json::as_text(raw)?.map_or(Value::Null, Value::text),
        raw => raw.map_or(Value::Null, Value::text),
    })
}

// ---- the catalog

/// A type as SQL names it. Those that somebody made are for `Live`.
pub fn format_type(oid: i64, typmod: i64) -> String {
    let Ok(oid) = u32::try_from(oid) else { return "-".to_owned() };
    let elem = crate::schema::array_elem_oid(oid);
    if elem != 0 {
        return format!("{}[]", format_type(i64::from(elem), typmod));
    }
    let Some(t) = crate::schema::sql_type(oid) else { return if oid == 0 { "-" } else { "???" }.to_owned() };
    let base = t.sql;
    match oid {
        1042 | 1043 if typmod >= 4 => format!("{base}({})", typmod - 4),
        // Without a length, `character` would mean one letter.
        1042 => "bpchar".to_owned(),
        1700 if typmod >= 4 => format!("{base}({},{})", (typmod - 4) >> 16, (typmod - 4) & 0x7ff),
        1083 | 1114 | 1184 | 1266 if typmod >= 0 => {
            let (word, rest) = base.split_once(' ').unwrap_or((base, ""));
            format!("{word}({typmod}) {rest}")
        }
        1560 | 1562 if typmod >= 0 => format!("{base}({typmod})"),
        _ => base.to_owned(),
    }
}

fn size_pretty(bytes: i64) -> String {
    // Each unit with the limit up to which it is used. All but the first are rounded at the very end.
    let units = [("bytes", 10 * 1024), ("kB", 20 * 1024 - 1), ("MB", 20 * 1024 - 1), ("GB", 20 * 1024 - 1)];
    let (mut n, mut halves) = (i128::from(bytes), false);
    for (i, (name, limit)) in units.into_iter().chain([("TB", 20 * 1024 - 1), ("PB", i128::MAX)]).enumerate() {
        if n.abs() < limit {
            let n = if halves { (n + n.signum()) / 2 } else { n };
            return format!("{n} {name}");
        }
        // From kB on, numbers count halves.
        n /= if i == 0 { 512 } else { 1024 };
        halves = true;
    }
    format!("{n} bytes")
}

// ---- all of them

/// Numbers of arguments that a function takes, and whether it gives NULL as soon as one of them is NULL.
fn shape(func: Func) -> (std::ops::RangeInclusive<usize>, bool) {
    use Func::*;
    match func {
        Left | Right | Repeat | Strpos | StartsWith | EndsWith | Power | Atan2 | Div | Mod | Extract | DatePart
        | ArrayElem | ArrayLower | ArrayUpper | JsonGet | JsonText | Contains | HashtextExtended | JsonHasKey
        | JsonHasAny | JsonHasAll | JsonContains | JsonCat | JsonRemovePath | Overlaps | BitAnd | BitOr | BitXor
        | ShiftLeft | ShiftRight | EnumPlace | LikeEscape | ToChar | ToDate | ToNumber | Timezone | Encode | Decode
        | Digest | ConvertFrom | ConvertTo | Gcd | Lcm | TrimArray | PgWalLsnDiff => (2..=2, true),
        DateTrunc | JsonRemove | SimilarTo | RegexpMatch | RegexpLike | RegexpSplitToArray => (2..=3, true),
        RegexpReplace => (3..=6, true),
        RegexpCount => (2..=4, true),
        RegexpSubstr => (2..=6, true),
        RegexpInstr => (2..=7, true),
        JsonPath | JsonPathText => (2..=usize::MAX, true),
        JsonbSet | JsonbInsert => (3..=4, true),
        Translate | MakeDate | MakeTime | DateBin => (3..=3, true),
        Overlay => (3..=4, true),
        ArrayRemove | ArrayPositions => (2..=2, false),
        Part => (3..=3, true),
        ArrayReplace | ArraySlice => (3..=3, false),
        ArrayPosition | StringToArray => (2..=3, false),
        ArrayFill => (2..=3, false),
        WidthBucket => (4..=4, true),
        TimeMath => (5..=5, true),
        ToTimestamp | Age | JsonObject => (1..=2, true),
        MakeTimestamp => (6..=6, true),
        MakeTimestamptz => (6..=7, true),
        MakeInterval => (0..=7, true),
        QuoteNullable | ArrayNdims | ArrayDims | JsonArrayLength | JsonStripNulls | JsonbPretty | JsonValue
        | BitNot | Sha224 | Sha256 | Sha384 | Sha512 | IsNormalized | Cot | Sinh | Cosh | Tanh | Degrees | Radians
        | Factorial | Scale | MinScale | TrimScale | JustifyDays | JustifyHours | JustifyInterval | IsFinite
        | PgColumnSize => (1..=2, func != QuoteNullable),
        ArrayToString => (2..=3, true),
        Replace | SplitPart => (3..=3, true),
        Lpad | Rpad | Substr | Substring => (2..=3, true),
        Btrim | Ltrim | Rtrim | Round | Trunc | ArrayLength | Log => (1..=2, true),
        ArrayCat | ArrayAppend | ArrayPrepend | Nullif => (2..=2, false),
        SetElem => (3..=usize::MAX, false),
        Periods => (4..=4, false),
        SubstringSimilar => (3..=3, true),
        PgGetExpr => (1..=3, true),
        Upper | Lower | Initcap | Reverse | Ascii | Chr | QuoteIdent | QuoteLiteral | ToHex | Abs | Sign | Floor
        | Ceil | Sqrt | Cbrt | Exp | Ln | Log10 | Asin | Acos | Atan | Sin | Cos | Tan | Cardinality | Md5 | Length
        | OctetLength | BitLength | JsonTypeof | Hashtext | PgSizePretty => (1..=1, true),
        ConcatWs | Greatest | Least => (1..=usize::MAX, false),
        PgTypeof => (1..=1, false),
        _ => (0..=usize::MAX, false),
    }
}

/// Call a function with the values of its arguments. `name` is how the statement calls it.
pub fn call(func: Func, name: &str, v: &[Value]) -> Res<Value> {
    let (count, strict) = shape(func);
    if !count.contains(&v.len()) {
        return Err(no_function(name));
    }
    if strict && v.iter().any(Value::is_null) {
        return Ok(Value::Null);
    }
    let text = |i: usize| v.get(i).map_or(Str::EMPTY, Value::to_str);
    let int = |i: usize| int_arg(&v[i], name);
    let size = |n: usize| Value::Int(n as i64);
    Ok(match func {
        Func::Left | Func::Right => Value::text(left_right(text(0).as_str(), int(1)?, func == Func::Left)),
        Func::Substr | Func::Substring => {
            if func == Func::Substring
                && matches!(&v[1], Value::Text(p) if crate::bytes::parse_i64(p.as_bytes()).is_none())
            {
                // `substring(text from pattern)`: the first group, or everything that matches.
                let s = text(0);
                let (found, _) = crate::regex::find_all(s.as_str(), text(1).as_str(), false, 0, 1)?;
                let part = found.first().and_then(|f| f.1.first().cloned().unwrap_or(Some(f.0.clone())));
                return Ok(part.map_or(Value::Null, |r| Value::text(&s.as_str()[r])));
            }
            let len = if v.len() == 3 { Some(int(2)?) } else { None };
            Value::text(substring(text(0).as_str(), int(1)?, len)?)
        }
        Func::Lpad | Func::Rpad => {
            let fill = if v.len() == 3 { text(2) } else { " ".into() };
            Value::text(pad(text(0).as_str(), int(1)?, fill.as_str(), func == Func::Lpad)?)
        }
        Func::Repeat => {
            let (s, n) = (text(0), usize::try_from(int(1)?).unwrap_or(0));
            if s.len().checked_mul(n).is_none_or(|l| l > MAX_TEXT) {
                return Err(text_too_long());
            }
            Value::text(s.as_str().repeat(n))
        }
        Func::Btrim | Func::Ltrim | Func::Rtrim => {
            let (s, set) = (text(0), if v.len() == 2 { text(1) } else { " ".into() });
            let hit = |c: char| set.as_str().contains(c);
            let s = s.as_str();
            let s = if func == Func::Rtrim { s } else { s.trim_start_matches(hit) };
            Value::text(if func == Func::Ltrim { s } else { s.trim_end_matches(hit) })
        }
        Func::Reverse => Value::text(text(0).as_str().chars().rev().collect::<String>()),
        Func::Replace => Value::text(replace(text(0).as_str(), text(1).as_str(), text(2).as_str())?),
        Func::SplitPart => Value::text(split_part(text(0).as_str(), text(1).as_str(), int(2)?)?),
        Func::Strpos => {
            let s = text(0);
            size(s.as_str().find(text(1).as_str()).map_or(0, |at| char_count(&s.as_bytes()[..at]) + 1))
        }
        Func::StartsWith => Value::Bool(text(0).as_bytes().starts_with(text(1).as_bytes())),
        Func::EndsWith => Value::Bool(text(0).as_bytes().ends_with(text(1).as_bytes())),
        Func::Upper => Value::text(upper(text(0).as_str())),
        Func::Lower => Value::text(lower(text(0).as_str())),
        Func::Initcap => Value::text(initcap(text(0).as_str())),
        Func::Ascii => Value::Int(if text(0).is_empty() { 0 } else { i64::from(code_point(text(0).as_bytes(), 0).0) }),
        Func::Chr => match int(0)? {
            0 => fail!("54000", "null character not permitted"),
            c => match u32::try_from(c).ok().and_then(char::from_u32) {
                Some(c) => Value::text(c.to_string()),
                None => fail!("54000", "requested character not valid for encoding: {c}"),
            },
        },
        Func::QuoteIdent => Value::text(quote_name(text(0).as_str())),
        Func::QuoteLiteral => Value::text(crate::textfn::quoted(text(0).as_str())),
        Func::ToHex => {
            let x = int(0)?;
            // Four bytes for an integer, eight for a bigint.
            Value::text(if x < 0 && x >= i64::from(i32::MIN) { format!("{:x}", x as i32) } else { format!("{x:x}") })
        }
        Func::Md5 => {
            let mut out = Vec::with_capacity(32);
            push_hex(&mut out, &if let Value::Bytes(b) = &v[0] { md5(b) } else { md5(text(0).as_bytes()) });
            Value::Text(Str::from_stored(&out))
        }
        Func::Length => size(if let Value::Bytes(b) = &v[0] { b.len() } else { char_count(text(0).as_bytes()) }),
        Func::OctetLength => size(if let Value::Bytes(b) = &v[0] { b.len() } else { text(0).len() }),
        Func::BitLength => size(8 * if let Value::Bytes(b) = &v[0] { b.len() } else { text(0).len() }),
        Func::Concat | Func::ConcatWs => {
            let skip = usize::from(func == Func::ConcatWs);
            if skip == 1 && v[0].is_null() {
                return Ok(Value::Null);
            }
            let parts: Vec<Str> = v[skip..].iter().filter(|x| !x.is_null()).map(Value::to_str).collect();
            let sep = if skip == 1 { text(0) } else { Str::EMPTY };
            if parts.iter().map(|p| p.len() + sep.len()).sum::<usize>() > MAX_TEXT {
                return Err(text_too_long());
            }
            Value::text(parts.iter().map(Str::as_str).collect::<Vec<_>>().join(sep.as_str()))
        }
        Func::Abs => abs(&v[0], name)?,
        Func::Sign => sign(&v[0], name)?,
        Func::Round | Func::Trunc | Func::Floor | Func::Ceil => round(func, name, v)?,
        Func::Div => {
            let arg = |i: usize| v[i].as_dec().ok_or_else(|| no_function(name));
            let (a, b) = (arg(0)?, arg(1)?);
            // a - a % b can be divided without a fraction.
            let q = a.rem(&b).and_then(|r| a.sub(&r).div(&b));
            Value::num(&q.ok_or_else(|| pg_err("22012", "division by zero"))?.trunc(0))
        }
        Func::Mod => crate::eval::binary(crate::ast::BinOp::Mod, &v[0], &v[1])?,
        Func::Pi => Value::Float(std::f64::consts::PI),
        Func::Extract => extract(text(0).as_str(), &v[1])?,
        Func::DatePart => match extract(text(0).as_str(), &v[1])? {
            Value::Null => Value::Null,
            x => Value::Float(x.as_f64().unwrap_or(0.0)),
        },
        Func::DateTrunc if v.len() == 2 => date_trunc(text(0).as_str(), &v[1])?,
        Func::ArrayElem => {
            let raw = text(0);
            if raw.as_str().starts_with("{{") {
                // `{{a,b},{c,d}}[2]` is an array for the next pair of brackets.
                let at = usize::try_from(int(1)?).ok().and_then(|n| n.checked_sub(1));
                let all = crate::rows::inner_arrays(raw.as_str());
                return Ok(at.and_then(|at| all.get(at)).map_or(Value::Null, |a| Value::text(*a)));
            }
            // Lists of the catalog count from 0, and so do the arguments of a trigger: `[0:1]={a,b}`.
            let base = usize::from(text(0).as_str().starts_with('{'));
            let at = usize::try_from(int(1)?).ok().and_then(|n| n.checked_sub(base));
            let raw = text(0);
            let list = raw.as_str().strip_prefix("[0:").and_then(|r| r.split_once('=')).map(|r| Value::text(r.1));
            at.and_then(|at| elems(list.as_ref().unwrap_or(&v[0])).map(|e| e.get(at).cloned().flatten()).transpose())
                .transpose()?
                .map_or(Value::Null, Value::Text)
        }
        Func::ArrayLength | Func::ArrayLower | Func::ArrayUpper => {
            let all = crate::textfn::dimensions(text(0).as_str());
            let at = if v.len() == 2 { int(1)? } else { 1 };
            let n = usize::try_from(at).ok().and_then(|at| all.get(at.checked_sub(1)?));
            n.map_or(Value::Null, |n| size(if func == Func::ArrayLower { 1 } else { *n }))
        }
        Func::Cardinality => size(crate::rows::flat(&v[0])?.len()),
        Func::ArrayToString => match array_elems(text(0).as_str()) {
            Some(e) => {
                let null = v.get(2).map(Value::to_str);
                let parts: Vec<Str> = e.into_iter().filter_map(|x| x.or_else(|| null.clone())).collect();
                Value::text(parts.iter().map(Str::as_str).collect::<Vec<_>>().join(text(1).as_str()))
            }
            None => Value::Text(text(0)),
        },
        Func::ArrayLit
            if v.iter().any(|x| matches!(x, Value::Text(t) if t.as_str().starts_with('{') && name == "arrays")) =>
        {
            let all: Vec<String> = v.iter().map(Value::to_text).collect();
            let count = |s: &str| crate::rows::flat(&Value::text(s)).map(|f| f.len());
            for a in &all[1..] {
                if count(a)? != count(&all[0])? {
                    fail!("2202E", "multidimensional arrays must have array expressions with matching dimensions");
                }
            }
            Value::text(format!("{{{}}}", all.join(",")))
        }
        Func::ArrayLit => {
            let all: Vec<Option<Str>> = v.iter().map(|x| (!x.is_null()).then(|| x.to_str())).collect();
            joined(&all, &[])
        }
        Func::ArrayCat | Func::ArrayAppend | Func::ArrayPrepend => array_cat(func, &v[0], &v[1])?,
        Func::SetElem => {
            let [array, new, at] = v else {
                fail!("0A000", "bloodpg can only change elements of arrays with one dimension");
            };
            let Some(at) = at.as_i64().filter(|_| !at.is_null()) else {
                fail!("22004", "array subscript in assignment must not be null");
            };
            let mut all = if array.is_null() { Vec::new() } else { elems(array)? };
            let Some(i) = usize::try_from(at).ok().and_then(|i| i.checked_sub(1)).filter(|i| *i < 1 << 27) else {
                fail!("2202E", "array subscript out of range");
            };
            if i >= all.len() {
                all.resize(i + 1, None);
            }
            all[i] = (!new.is_null()).then(|| new.to_str());
            joined(&all, &[])
        }
        Func::Contains => {
            let have = elems(&v[0])?;
            Value::Bool(elems(&v[1])?.iter().all(|x| x.is_some() && have.contains(x)))
        }
        Func::JsonGet | Func::JsonText => json_get(&v[0], &v[1], func == Func::JsonText)?,
        Func::JsonTypeof => Value::text(json::kind(text(0).as_str())?),
        Func::Overlaps => {
            let have = elems(&v[0])?;
            Value::Bool(elems(&v[1])?.iter().any(|x| x.is_some() && have.contains(x)))
        }
        Func::BitAnd => Value::Int(int(0)? & int(1)?),
        Func::BitOr => Value::Int(int(0)? | int(1)?),
        Func::BitXor => Value::Int(int(0)? ^ int(1)?),
        Func::BitNot => Value::Int(!int(0)?),
        // The distance counts modulo the size of a bigint.
        Func::ShiftLeft => Value::Int(int(0)?.wrapping_shl(int(1)? as u32)),
        Func::ShiftRight => Value::Int(int(0)?.wrapping_shr(int(1)? as u32)),
        Func::Gcd | Func::Lcm => {
            let (Value::Int(a), Value::Int(b)) = (&v[0], &v[1]) else {
                fail!("0A000", "{name} is supported by bloodpg for integers only");
            };
            let (mut x, mut y) = (a.unsigned_abs(), b.unsigned_abs());
            while y != 0 {
                (x, y) = (y, x % y);
            }
            let big = || pg_err("22003", "bigint out of range");
            if func == Func::Gcd {
                Value::Int(i64::try_from(x).map_err(|_| big())?)
            } else {
                // Two zeros have no divisor, and zero as their multiple.
                let part = a.unsigned_abs().checked_div(x).unwrap_or(0);
                let n = part.checked_mul(b.unsigned_abs()).and_then(|n| i64::try_from(n).ok());
                Value::Int(n.ok_or_else(big)?)
            }
        }
        Func::Factorial => {
            let n = int(0)?;
            if n < 0 {
                fail!("22003", "factorial of a negative number is undefined");
            }
            if n > 1000 {
                fail!("22003", "value overflows numeric format");
            }
            let mut d = Dec::from_i64(1);
            (2..=n).for_each(|i| d = d.mul(&Dec::from_i64(i)));
            Value::num(&d)
        }
        Func::WidthBucket => {
            let (x, lo, hi) = (float_arg(&v[0], name)?, float_arg(&v[1], name)?, float_arg(&v[2], name)?);
            let n = int(3)?;
            if n <= 0 {
                fail!("2201G", "count must be greater than zero");
            }
            if lo == hi {
                fail!("2201G", "lower bound cannot equal upper bound");
            }
            let at = (x - lo) / (hi - lo);
            Value::Int(if at < 0.0 {
                0
            } else if at >= 1.0 {
                n + 1
            } else {
                (at * n as f64) as i64 + 1
            })
        }
        Func::Scale | Func::MinScale | Func::TrimScale => {
            let d = v[0].as_dec().ok_or_else(|| no_function(name))?;
            let t = d.to_text();
            let least = t.split_once('.').map_or(0, |(_, f)| f.trim_end_matches('0').len());
            match func {
                Func::Scale => size(d.scale),
                Func::MinScale => size(least),
                _ => Value::num(&d.trunc(least as i64)),
            }
        }
        Func::EnumPlace => {
            let label = text(0);
            let at = elems(&v[1])?.iter().position(|l| l.as_ref() == Some(&label));
            at.map_or(Value::Null, size)
        }
        // `(1,"a b",)`
        Func::RowText => {
            let mut out = String::from("(");
            for (i, x) in v.iter().skip(2).enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if x.is_null() {
                    continue;
                }
                let s = x.to_str();
                let plain = !s.is_empty() && !s.as_str().contains(['(', ')', ',', '"', '\\', ' ', '\t', '\n']);
                if plain {
                    out.push_str(s.as_str());
                } else {
                    out += &format!("\"{}\"", s.as_str().replace('\\', "\\\\").replace('"', "\"\""));
                }
            }
            out.push(')');
            Value::text(out)
        }
        Func::Part => {
            let (at, width) = (int(1)? as usize, int(2)? as usize);
            crate::routine::taken_apart(&v[0], width).and_then(|r| r.into_iter().nth(at)).unwrap_or_default()
        }
        Func::Grouping => {
            fail!("42803", "arguments to GROUPING must be grouping expressions of the associated query level")
        }
        Func::PgColumnSize => size(text(0).len() + 1),
        Func::PgWalLsnDiff => {
            let at = |i: usize| -> Res<i64> {
                let t = text(i);
                let parts = t.as_str().split_once('/').and_then(|(a, b)| {
                    Some((i64::from_str_radix(a, 16).ok()? << 32) + i64::from_str_radix(b, 16).ok()?)
                });
                parts.ok_or_else(|| pg_err("22P02", format!("invalid input syntax for type pg_lsn: \"{t}\"")))
            };
            Value::num(&Dec::from_i64(at(0)? - at(1)?))
        }
        Func::Coalesce => v.iter().find(|x| !x.is_null()).cloned().unwrap_or_default(),
        Func::Nullif => {
            if v[0].same(&v[1]) {
                Value::Null
            } else {
                v[0].clone()
            }
        }
        Func::Greatest | Func::Least => {
            let better = |a: &Value, b: &Value| {
                let c = compare(a, b);
                if func == Func::Least {
                    c.is_some_and(std::cmp::Ordering::is_lt)
                } else {
                    c.is_some_and(std::cmp::Ordering::is_gt)
                }
            };
            let all = v.iter().filter(|x| !x.is_null());
            all.reduce(|best, x| if better(x, best) { x } else { best }).cloned().unwrap_or_default()
        }
        Func::Hashtext => Value::Int(i64::from(pg_hash(text(0).as_bytes(), 0) as u32 as i32)),
        Func::HashtextExtended => Value::Int(pg_hash(text(0).as_bytes(), int(1)? as u64) as i64),
        Func::Version => {
            Value::text(format!("PostgreSQL 17.2 (bloodpg {}, Rust PAX/MVCC engine)", env!("CARGO_PKG_VERSION")))
        }
        Func::PgMyTempSchema => Value::Int(0),
        Func::PgRelationIsPublishable => Value::Bool(false),
        Func::InetServerAddr => Value::text("127.0.0.1"),
        Func::InetServerPort => Value::Int(5432),
        Func::HasPrivilege => Value::Bool(true),
        Func::PgEncodingToChar | Func::Getdatabaseencoding => Value::text("UTF8"),
        Func::PgNothing => Value::Null,
        Func::PgTablespaceLocation => Value::text(""),
        Func::PgCharToEncoding => Value::Int(6),
        Func::PgGetExpr => Value::Text(text(0)),
        Func::PgSizePretty => Value::text(size_pretty(v[0].as_i64().unwrap_or(0))),
        Func::PgTypeof => Value::text(match &v[0] {
            Value::Bool(_) => "boolean",
            Value::Int(_) => "bigint",
            Value::Float(_) => "double precision",
            Value::Bytes(_) => "bytea",
            Value::Num(_) => "numeric",
            Value::Date(_) => "date",
            Value::Ts(_) => "timestamp without time zone",
            Value::TsTz(_) => "timestamp with time zone",
            Value::Interval(_) => "interval",
            Value::Null | Value::Text(_) => "text",
        }),
        Func::NowMs => {
            let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
            Value::Int(since.map_or(0, |d| d.as_millis() as i64))
        }
        Func::Sqrt
        | Func::Cbrt
        | Func::Exp
        | Func::Ln
        | Func::Log
        | Func::Log10
        | Func::Power
        | Func::Asin
        | Func::Acos
        | Func::Atan
        | Func::Atan2
        | Func::Sin
        | Func::Cos
        | Func::Tan
        | Func::Cot
        | Func::Sinh
        | Func::Cosh
        | Func::Tanh
        | Func::Degrees
        | Func::Radians => float_function(func, name, v)?,
        _ if let Some(v) = crate::jsonfn::call(func, name, v)? => v,
        _ if let Some(v) = crate::textfn::call(func, name, v)? => v,
        _ if let Some(v) = crate::timefn::call(func, name, v)? => v,
        // Helpers of the catalog that psql and drivers only call to show something.
        _ if name.starts_with("pg_") && !name.starts_with("pg_advisory") && !name.starts_with("pg_try") => Value::Null,
        _ => fail!("42883", "function {name} does not exist"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(name: &str, args: &[Value]) -> Result<String, &'static str> {
        call(Func::named(name), name, args)
            .map(|v| if v.is_null() { "NULL".into() } else { v.to_text() })
            .map_err(|e| e.code)
    }

    fn t(s: &str) -> Value {
        Value::text(s)
    }

    fn n(x: i64) -> Value {
        Value::Int(x)
    }

    fn d(s: &str) -> Value {
        Value::Num(s.into())
    }

    #[test]
    fn texts() {
        for (name, args, want) in [
            ("left", vec![t("äöüx"), n(2)], "äö"),
            ("left", vec![t("äöüx"), n(-1)], "äöü"),
            ("right", vec![t("äöüx"), n(-3)], "x"),
            ("right", vec![t("ab"), n(i64::MIN)], ""),
            ("substr", vec![t("hello"), n(-1), n(4)], "he"),
            ("substr", vec![t("hello"), n(2)], "ello"),
            ("substr", vec![t("hello"), n(i64::MAX), n(i64::MAX)], ""),
            ("lpad", vec![t("7"), n(3), t("ab")], "ab7"),
            ("rpad", vec![t("hello"), n(3)], "hel"),
            ("lpad", vec![t("x"), n(-5)], ""),
            ("btrim", vec![t("xyaxy"), t("yx")], "a"),
            ("ltrim", vec![t("  a ")], "a "),
            ("reverse", vec![t("aäb")], "bäa"),
            ("replace", vec![t("aXbX"), t("X"), t("--")], "a--b--"),
            ("split_part", vec![t("a,b,c"), t(","), n(2)], "b"),
            ("split_part", vec![t("a,b,c"), t(","), n(-1)], "c"),
            ("split_part", vec![t("a,b,c"), t(","), n(9)], ""),
            ("strpos", vec![t("äb"), t("b")], "2"),
            ("initcap", vec![t("hello wORLD_x ä1b")], "Hello World_X Ä1b"),
            ("ascii", vec![t("ä")], "228"),
            ("chr", vec![n(228)], "ä"),
            ("quote_ident", vec![t("select")], "\"select\""),
            ("quote_ident", vec![t("a_1")], "a_1"),
            ("quote_literal", vec![t("it's\\")], "E'it''s\\\\'"),
            ("to_hex", vec![n(-1)], "ffffffff"),
            ("to_hex", vec![n(255)], "ff"),
            ("md5", vec![t("abc")], "900150983cd24fb0d6963f7d28e17f72"),
            ("length", vec![t("äöü")], "3"),
            ("octet_length", vec![t("äöü")], "6"),
            ("concat", vec![t("a"), Value::Null, n(1)], "a1"),
            ("concat_ws", vec![t("-"), t("a"), Value::Null, n(1)], "a-1"),
            ("left", vec![Value::Null, n(1)], "NULL"),
        ] {
            assert_eq!(f(name, &args).as_deref(), Ok(want), "{name}{args:?}");
        }
        assert!(RESERVED.is_sorted());
        assert_eq!(f("repeat", &[t("abc"), n(1 << 40)]), Err("54000"));
        assert_eq!(f("chr", &[n(0xD800)]), Err("54000"));
        assert_eq!(f("split_part", &[t("a"), t(","), n(0)]), Err("22023"));
        assert_eq!(f("left", &[t("a")]), Err("42883"));
        assert_eq!(f("nothing", &[]), Err("42883"));
        assert_eq!(f("pg_something", &[]).as_deref(), Ok("NULL"));
    }

    #[test]
    fn numbers() {
        for (name, args, want) in [
            ("round", vec![d("2.5")], "3"),
            ("round", vec![Value::Float(2.5)], "2"),
            ("round", vec![d("1.005"), n(2)], "1.01"),
            ("trunc", vec![d("-1.99"), n(1)], "-1.9"),
            ("ceil", vec![d("-1.5")], "-1"),
            ("abs", vec![d("-1.50")], "1.50"),
            ("sign", vec![Value::Float(-0.5)], "-1"),
            ("div", vec![n(-7), n(2)], "-3"),
            ("power", vec![n(2), n(10)], "1024"),
            ("cbrt", vec![n(27)], "3"),
            ("log", vec![n(2), n(8)], "3"),
            ("greatest", vec![n(1), Value::Null, d("2.5")], "2.5"),
            ("least", vec![n(3), n(-1)], "-1"),
            ("coalesce", vec![Value::Null, n(4)], "4"),
            ("nullif", vec![n(1), d("1.0")], "NULL"),
            ("hashtext", vec![t("abc")], "-785388649"),
        ] {
            assert_eq!(f(name, &args).as_deref(), Ok(want), "{name}{args:?}");
        }
        for (name, args, code) in [
            ("sqrt", vec![n(-1)], "2201F"),
            ("ln", vec![n(0)], "2201E"),
            ("exp", vec![n(1000)], "22003"),
            ("power", vec![n(0), n(-1)], "2201F"),
            ("abs", vec![n(i64::MIN)], "22003"),
            ("div", vec![n(1), n(0)], "22012"),
        ] {
            assert_eq!(f(name, &args), Err(code), "{name}{args:?}");
        }
    }

    #[test]
    fn dates() {
        let ts = |s: &str| coerce(t(s), TypeId::Timestamp).unwrap();
        for (unit, at, want) in [
            ("epoch", "2024-02-29 12:34:56.789", "1709210096.789000"),
            ("seconds", "2024-02-29 12:34:56.789", "56.789000"),
            ("week", "2021-01-01", "53"),
            ("isoyear", "2021-01-01", "2020"),
            ("dow", "2024-02-25", "0"),
            ("isodow", "2024-02-25", "7"),
            ("doy", "2024-12-31", "366"),
            ("century", "2000-01-01", "20"),
            ("year", "0044-03-15 BC", "-44"),
            ("quarter", "2024-05-01", "2"),
        ] {
            assert_eq!(f("extract", &[t(unit), ts(at)]).as_deref(), Ok(want), "{unit} of {at}");
        }
        for (unit, want) in [
            ("week", "2024-02-26 00:00:00"),
            ("quarter", "2024-01-01 00:00:00"),
            ("hour", "2024-02-29 12:00:00"),
            ("century", "2001-01-01 00:00:00"),
        ] {
            assert_eq!(f("date_trunc", &[t(unit), ts("2024-02-29 12:34:56")]).as_deref(), Ok(want));
        }
        assert_eq!(f("extract", &[t("epoch"), t("1 year 2 mons 3 days 04:05:06")]).as_deref(), Ok("37015506.000000"));
        assert_eq!(f("extract", &[t("hour"), Value::Date(0)]), Err("0A000"));
        assert_eq!(shift_date(0, i64::MAX).unwrap_err().code, "22008");
    }

    #[test]
    fn arrays_and_json() {
        for (name, args, want) in [
            ("array_length", vec![t("{1,2,3}"), n(1)], "3"),
            ("array_length", vec![t("{}"), n(1)], "NULL"),
            ("array_elem", vec![t("{a,NULL,c}"), n(3)], "c"),
            ("array_elem", vec![t("{a,NULL,c}"), n(2)], "NULL"),
            ("array_elem", vec![t("{a}"), n(0)], "NULL"),
            ("array_to_string", vec![t("{a,NULL,\"b c\"}"), t("-")], "a-b c"),
            ("array_to_string", vec![t("{a,NULL}"), t("-"), t("*")], "a-*"),
            ("jsonb_typeof", vec![t("[1]")], "array"),
        ] {
            assert_eq!(f(name, &args).as_deref(), Ok(want), "{name}{args:?}");
        }
        let g = |func, l: &str, r: &str| call(func, "", &[t(l), t(r)]).map(|v| v.to_text()).map_err(|e| e.code);
        assert_eq!(g(Func::ArrayCat, "{1}", "{2,NULL}").as_deref(), Ok("{1,2,NULL}"));
        assert_eq!(g(Func::ArrayAppend, "{1}", "a b").as_deref(), Ok("{1,\"a b\"}"));
        assert_eq!(g(Func::Contains, "{1,2}", "{2}").as_deref(), Ok("t"));
        assert_eq!(g(Func::Contains, "{1,2}", "{2,NULL}").as_deref(), Ok("f"));
        assert_eq!(g(Func::JsonText, "{\"a\":\"x\"}", "a").as_deref(), Ok("x"));
        assert_eq!(g(Func::ArrayCat, "x", "{1}"), Err("22P02"));
    }
}
