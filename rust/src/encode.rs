//! Messages to the client in version 3 of PostgreSQL's protocol.

use crate::bytes::push_i64;
use crate::column::Column;
use crate::datetime::{DATE_INF, DATE_NEG_INF};
use crate::error::PgError;
use crate::exec::Notice;
use crate::names::OutCol;
use crate::notify::Note;
use crate::numeric::{Dec, push_f32};
use crate::schema::{TypeId, array_elem_oid};
use crate::value::Value;

/// Days and microseconds from 1970 to 2000, where PostgreSQL begins to count.
const EPOCH_DAYS: i64 = 10_957;
const EPOCH_US: i64 = 946_684_800_000_000;

/// Put the length of what follows in front of it. `own`: the length counts itself.
#[inline]
fn sized(out: &mut Vec<u8>, own: bool, fill: impl FnOnce(&mut Vec<u8>)) {
    let at = out.len();
    out.extend_from_slice(&[0; 4]);
    fill(out);
    let n = out.len() - at - if own { 0 } else { 4 };
    out[at..at + 4].copy_from_slice(&(n as u32).to_be_bytes());
}

/// A message with its tag and length.
#[inline]
pub fn message(out: &mut Vec<u8>, tag: u8, fill: impl FnOnce(&mut Vec<u8>)) {
    out.push(tag);
    sized(out, true, fill);
}

/// A message without content.
pub fn signal(out: &mut Vec<u8>, tag: u8) {
    out.extend_from_slice(&[tag, 0, 0, 0, 4]);
}

pub fn put_str(out: &mut Vec<u8>, s: &str) {
    // A zero would end the text early.
    out.extend(s.bytes().filter(|b| *b != 0));
    out.push(0);
}

pub fn parameter_status(out: &mut Vec<u8>, name: &str, value: &str) {
    message(out, b'S', |o| {
        put_str(o, name);
        put_str(o, value);
    });
}

fn report(out: &mut Vec<u8>, tag: u8, severity: &str, e: &PgError) {
    message(out, tag, |o| {
        let mut field = |k: u8, v: &str| {
            o.push(k);
            put_str(o, v);
        };
        field(b'S', severity);
        field(b'V', severity);
        field(b'C', e.code);
        field(b'M', &e.message);
        if let Some(m) = &e.more {
            let all = [
                (b'D', &m.detail),
                (b'H', &m.hint),
                (b's', &m.schema),
                (b't', &m.table),
                (b'c', &m.column),
                (b'n', &m.constraint),
                (b'W', &m.context),
            ];
            all.into_iter().filter(|(_, v)| !v.is_empty()).for_each(|(k, v)| field(k, v));
            if m.position > 0 {
                field(b'P', &m.position.to_string());
            }
        }
        o.push(0);
    });
}

pub fn error(out: &mut Vec<u8>, e: &PgError) {
    report(out, b'E', "ERROR", e);
}

/// An error after which the server closes the connection.
pub fn fatal(out: &mut Vec<u8>, e: &PgError) {
    report(out, b'E', "FATAL", e);
}

/// Something that the client should know beside the result.
pub fn notice(out: &mut Vec<u8>, n: &Notice) {
    match &n.raised {
        Some(r) => report(out, b'N', r.0, &r.1),
        None => {
            let severity = if n.is_warning() { "WARNING" } else { "NOTICE" };
            report(out, b'N', severity, &crate::error::pg_err(n.code, n.text.clone()));
        }
    }
}

/// A message of another session.
pub fn notification(out: &mut Vec<u8>, n: &Note) {
    message(out, b'A', |o| {
        o.extend_from_slice(&n.pid.to_be_bytes());
        put_str(o, &n.channel);
        put_str(o, &n.payload);
    });
}

pub fn command_complete(out: &mut Vec<u8>, tag: &str) {
    message(out, b'C', |o| put_str(o, tag));
}

/// The number of rows in the message of [`command_complete`] with which the output ends.
pub fn rows_told(out: &[u8]) -> u64 {
    let Some((0, rest)) = out.split_last() else { return 0 };
    let digits = rest.iter().rev().take_while(|b| b.is_ascii_digit()).count();
    let n = crate::bytes::parse_i64(&rest[rest.len() - digits..]).unwrap_or(0);
    u64::try_from(n).unwrap_or(0)
}

/// Formats as Bind gives them: one for all columns, or one for each; text if there is none.
#[inline]
pub fn is_binary(formats: &[i16], i: usize) -> bool {
    match formats {
        [] => false,
        [f] => *f == 1,
        all => all.get(i) == Some(&1),
    }
}

pub fn row_description(out: &mut Vec<u8>, cols: &[OutCol], formats: &[i16]) {
    message(out, b'T', |o| {
        o.extend_from_slice(&(cols.len() as u16).to_be_bytes());
        for (i, c) in cols.iter().enumerate() {
            put_str(o, &c.name);
            // No table and no column of it.
            o.extend_from_slice(&[0; 6]);
            o.extend_from_slice(&c.oid.to_be_bytes());
            o.extend_from_slice(&size_of_type(c.oid).to_be_bytes());
            o.extend_from_slice(&(-1i32).to_be_bytes());
            o.extend_from_slice(&u16::from(is_binary(formats, i)).to_be_bytes());
        }
    });
}

/// Size of the values of a type; -1 if they differ.
fn size_of_type(oid: u32) -> i16 {
    match oid {
        2950 | 1186 => 16,
        1083 => 8,
        1266 => 12,
        26 | 2205 | 2206 => 4,
        oid => crate::schema::sql_type(oid).map_or(-1, |_| TypeId::from_oid(oid).typlen()),
    }
}

/// Types whose binary form is not simply their text.
fn has_form(oid: u32) -> bool {
    matches!(oid, 2950 | 1083 | 1266 | 1186 | 3802 | 26) || array_elem_oid(oid) != 0
}

fn hex_bytes(s: &str) -> Vec<u8> {
    let digits: Vec<u8> = s.chars().filter_map(|c| c.to_digit(16)).map(|d| d as u8).collect();
    digits.chunks(2).map(|c| c[0] << 4 | c.get(1).copied().unwrap_or(0)).collect()
}

/// `[dimensions][has NULL][type]`, `[length][first index]` for each dimension, then the elements.
fn push_array(out: &mut Vec<u8>, v: &Value, elem: u32) {
    let text = v.to_str();
    let word = |out: &mut Vec<u8>, n: usize| out.extend_from_slice(&(n as u32).to_be_bytes());
    let all = crate::rows::flat(v).unwrap_or_default();
    let depth = text.as_str().bytes().take_while(|b| *b == b'{').count().max(1);
    let dims = if all.is_empty() { Vec::new() } else { crate::rows::dimensions(text.as_str(), depth, all.len()) };
    word(out, dims.len());
    word(out, usize::from(all.iter().any(Option::is_none)));
    out.extend_from_slice(&elem.to_be_bytes());
    for n in dims {
        word(out, n);
        word(out, 1);
    }
    for e in all {
        let v = e.map_or(Value::Null, |e| crate::rows::typed(Value::Text(e.clone()), elem).unwrap_or(Value::Text(e)));
        push_value(out, &v, elem, true);
    }
}

fn push_binary(out: &mut Vec<u8>, v: &Value, oid: u32) {
    let int = || v.as_i64().unwrap_or(0);
    match oid {
        2950 => {
            let b = hex_bytes(v.to_str().as_str());
            if b.len() == 16 { out.extend_from_slice(&b) } else { v.push_text(out) }
        }
        1186 => {
            let iv = match v {
                Value::Interval(iv) => *iv,
                v => crate::datetime::parse_interval(v.to_str().as_str()).unwrap_or_default(),
            };
            out.extend_from_slice(&iv.us.to_be_bytes());
            out.extend_from_slice(&iv.days.to_be_bytes());
            out.extend_from_slice(&iv.months.to_be_bytes());
        }
        1083 | 1266 => {
            let (us, zone) = crate::datetime::time_parts(v.to_str().as_str()).unwrap_or_default();
            out.extend_from_slice(&us.to_be_bytes());
            if oid == 1266 {
                // Seconds to the west.
                out.extend_from_slice(&(-zone as i32).to_be_bytes());
            }
        }
        26 => out.extend_from_slice(&(int() as u32).to_be_bytes()),
        oid if array_elem_oid(oid) != 0 => push_array(out, v, array_elem_oid(oid)),
        16 => out.push(u8::from(v.as_bool().unwrap_or(false))),
        21 => out.extend_from_slice(&(int() as i16).to_be_bytes()),
        23 => out.extend_from_slice(&(int() as i32).to_be_bytes()),
        20 => out.extend_from_slice(&int().to_be_bytes()),
        700 => out.extend_from_slice(&(v.as_f64().unwrap_or(0.0) as f32).to_be_bytes()),
        701 => out.extend_from_slice(&v.as_f64().unwrap_or(0.0).to_be_bytes()),
        1700 => v.as_dec().unwrap_or(Dec::ZERO).push_pg_binary(out),
        1082 => {
            let d = v.stored_int().unwrap_or(0);
            let d = if d >= DATE_INF || d <= DATE_NEG_INF { d } else { d - EPOCH_DAYS };
            out.extend_from_slice(&(d as i32).to_be_bytes());
        }
        1114 | 1184 => {
            let us = v.stored_int().unwrap_or(0);
            let us = if us == i64::MAX || us == i64::MIN { us } else { us.saturating_sub(EPOCH_US) };
            out.extend_from_slice(&us.to_be_bytes());
        }
        17 => {
            if let Value::Bytes(b) = v {
                out.extend_from_slice(b);
            }
        }
        // A version number, then the text.
        3802 => {
            out.push(1);
            v.push_text(out);
        }
        _ => v.push_text(out),
    }
}

/// A value with its length in front.
#[inline]
pub fn push_value(out: &mut Vec<u8>, v: &Value, oid: u32, binary: bool) {
    match v {
        Value::Null => out.extend_from_slice(&[0xff; 4]),
        Value::Text(s) if oid == 1186 && !binary && crate::zone::iso_spans() => {
            // Columns keep intervals as PostgreSQL shows them by default.
            let shown = crate::datetime::parse_interval(s.as_str()).map_or_else(|| s.to_string(), |iv| iv.shown());
            sized(out, false, |o| o.extend_from_slice(shown.as_bytes()));
        }
        Value::Text(s) if !binary || !has_form(oid) => {
            out.extend_from_slice(&(s.len() as u32).to_be_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        _ if binary => sized(out, false, |o| push_binary(o, v, oid)),
        Value::Int(n) => sized(out, false, |o| push_i64(o, *n)),
        Value::Float(f) if oid == 700 => sized(out, false, |o| push_f32(*f, o)),
        _ => sized(out, false, |o| v.push_text(o)),
    }
}

/// The same for a value in a column, without making one first where that is possible.
#[inline]
pub fn push_stored(out: &mut Vec<u8>, c: &Column, slot: usize, oid: u32, binary: bool) {
    match c.ty() {
        _ if c.is_null(slot) => out.extend_from_slice(&[0xff; 4]),
        TypeId::Text if oid != 1186 && (!binary || !has_form(oid)) => {
            let s = c.text(slot);
            out.extend_from_slice(&(s.len() as u32).to_be_bytes());
            out.extend_from_slice(s);
        }
        ty if ty.is_int() && !binary => sized(out, false, |o| push_i64(o, c.int(slot).unwrap_or(0))),
        _ => push_value(out, &c.get(slot), oid, binary),
    }
}

/// A row; `cell` writes the value with this number.
#[inline]
pub fn data_row(out: &mut Vec<u8>, cols: usize, mut cell: impl FnMut(&mut Vec<u8>, usize)) {
    message(out, b'D', |o| {
        o.extend_from_slice(&(cols as u16).to_be_bytes());
        (0..cols).for_each(|i| cell(o, i));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_as_the_protocol_wants_them() {
        let mut out = Vec::new();
        let row = [Value::Int(7), Value::Null, Value::text("ab"), Value::Bool(true), Value::Date(EPOCH_DAYS + 1)];
        data_row(&mut out, 5, |o, i| push_value(o, &row[i], [23, 25, 25, 16, 1082][i], false));
        let want = b"D\0\0\0\x28\0\x05\0\0\0\x017\xff\xff\xff\xff\0\0\0\x02ab\0\0\0\x01t\0\0\0\x0a2000-01-02";
        assert_eq!(out, want);
        out.clear();
        data_row(&mut out, 5, |o, i| push_value(o, &row[i], [23, 25, 25, 16, 1082][i], true));
        assert_eq!(&out[7..15], b"\0\0\0\x04\0\0\0\x07");
        assert_eq!(&out[out.len() - 8..], b"\0\0\0\x04\0\0\0\x01");
        out.clear();
        error(&mut out, &crate::error::pg_err("42601", "no\0pe"));
        assert_eq!(out, b"E\0\0\0\x20SERROR\0VERROR\0C42601\0Mnope\0\0".as_slice());
    }
}
