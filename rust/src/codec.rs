//! Values and definitions in the form in which the WAL and checkpoints store them. The Blood version of bloodpg reads
//! and writes the same bytes.

use crate::error::{PgError, Res, pg_err};
use crate::schema::{ColDef, TableSchema, TypeId};
use crate::text::Str;
use crate::value::Value;

/// A position in stored bytes. Reading past their end is an error.
pub struct Reader<'a> {
    src: &'a [u8],
    pos: usize,
}

fn truncated() -> PgError {
    pg_err("XX000", "truncated stored value")
}

impl<'a> Reader<'a> {
    pub fn new(src: &'a [u8]) -> Self {
        Reader { src, pos: 0 }
    }

    /// Bytes read so far.
    pub fn pos(&self) -> usize {
        self.pos
    }

    #[inline]
    pub fn take(&mut self, n: usize) -> Res<&'a [u8]> {
        let end = self.pos.checked_add(n).ok_or_else(truncated)?;
        let part = self.src.get(self.pos..end).ok_or_else(truncated)?;
        self.pos = end;
        Ok(part)
    }

    #[inline]
    fn array<const N: usize>(&mut self) -> Res<[u8; N]> {
        let part = self.src.get(self.pos..).and_then(|r| r.first_chunk::<N>()).ok_or_else(truncated)?;
        self.pos += N;
        Ok(*part)
    }

    #[inline]
    pub fn u8(&mut self) -> Res<u8> {
        Ok(self.array::<1>()?[0])
    }

    #[inline]
    pub fn u32(&mut self) -> Res<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    #[inline]
    pub fn u64(&mut self) -> Res<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    #[inline]
    pub fn i64(&mut self) -> Res<i64> {
        Ok(self.u64()? as i64)
    }

    /// A 32-bit number as a size or position.
    #[inline]
    pub fn size(&mut self) -> Res<usize> {
        Ok(self.u32()? as usize)
    }

    /// Bytes with their length in front.
    pub fn bytes(&mut self) -> Res<&'a [u8]> {
        let n = self.size()?;
        self.take(n)
    }

    /// Text with its length in front.
    pub fn str(&mut self) -> Res<&'a str> {
        std::str::from_utf8(self.bytes()?).map_err(|_| pg_err("XX000", "invalid UTF-8 string"))
    }

    fn text(&mut self, n: usize) -> Res<Str> {
        Str::from_utf8(self.take(n)?).ok_or_else(|| pg_err("XX000", "invalid text in stored value"))
    }
}

#[inline]
pub fn put_u32(out: &mut Vec<u8>, x: u32) {
    out.extend_from_slice(&x.to_le_bytes());
}

#[inline]
pub fn put_u64(out: &mut Vec<u8>, x: u64) {
    out.extend_from_slice(&x.to_le_bytes());
}

/// Bytes with their length in front.
pub fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    put_u32(out, b.len() as u32);
    out.extend_from_slice(b);
}

/// An integer takes 1, 2, 4 or 8 bytes behind its tag.
#[inline]
pub fn encode_int(n: i64, out: &mut Vec<u8>) {
    if let Ok(x) = i8::try_from(n) {
        out.extend_from_slice(&[10, (x as u8) ^ 0x80]);
    } else if let Ok(x) = i16::try_from(n) {
        out.push(11);
        out.extend_from_slice(&((x as u16) ^ 0x8000).to_le_bytes());
    } else if let Ok(x) = i32::try_from(n) {
        out.push(12);
        put_u32(out, (x as u32) ^ 0x8000_0000);
    } else {
        out.push(2);
        put_u64(out, n as u64);
    }
}

fn encode_sized(short: u8, long: u8, s: &[u8], out: &mut Vec<u8>) {
    if let Ok(n) = u8::try_from(s.len()) {
        out.extend_from_slice(&[short, n]);
        out.extend_from_slice(s);
    } else {
        out.push(long);
        put_bytes(out, s);
    }
}

#[inline]
pub fn encode_text(s: &[u8], out: &mut Vec<u8>) {
    encode_sized(13, 4, s, out);
}

pub fn encode_value(v: &Value, out: &mut Vec<u8>) {
    let mut word = |tag, x: u64| {
        out.push(tag);
        put_u64(out, x);
    };
    match v {
        Value::Null => out.push(0),
        Value::Bool(b) => out.extend_from_slice(&[1, u8::from(*b)]),
        Value::Int(n) => encode_int(*n, out),
        Value::Float(f) => word(3, f.to_bits()),
        Value::Text(s) => encode_text(s.as_bytes(), out),
        Value::Bytes(raw) => {
            out.push(5);
            put_bytes(out, raw);
        }
        Value::Num(s) => encode_sized(14, 6, s.as_bytes(), out),
        // Columns keep intervals as texts.
        Value::Interval(iv) => encode_text(iv.to_text().as_bytes(), out),
        Value::Date(d) => word(7, *d as u64),
        Value::Ts(us) => word(8, *us as u64),
        Value::TsTz(us) => word(9, *us as u64),
    }
}

#[inline]
pub fn decode_value(r: &mut Reader) -> Res<Value> {
    Ok(match r.u8()? {
        0 => Value::Null,
        1 => Value::Bool(r.u8()? != 0),
        2 => Value::Int(r.i64()?),
        3 => Value::Float(f64::from_bits(r.u64()?)),
        4 => {
            let n = r.size()?;
            Value::Text(r.text(n)?)
        }
        5 => Value::Bytes(r.bytes()?.to_vec()),
        6 => {
            let n = r.size()?;
            Value::Num(r.text(n)?)
        }
        7 => Value::Date(r.i64()?),
        8 => Value::Ts(r.i64()?),
        9 => Value::TsTz(r.i64()?),
        10 => Value::Int(i64::from(r.u8()?) - 0x80),
        11 => Value::Int(i64::from(u16::from_le_bytes(r.array()?)) - 0x8000),
        12 => Value::Int(i64::from(r.u32()?) - 0x8000_0000),
        13 => {
            let n = usize::from(r.u8()?);
            Value::Text(r.text(n)?)
        }
        14 => {
            let n = usize::from(r.u8()?);
            Value::Num(r.text(n)?)
        }
        _ => return Err(pg_err("XX000", "unknown WAL value tag")),
    })
}

pub fn encode_col_def(c: &ColDef, out: &mut Vec<u8>) {
    put_bytes(out, c.name.as_bytes());
    // The high bit of the tag says that the declared type and a DEFAULT expression follow at the end.
    let more = !c.decl().is_empty() || !c.default_expr.is_empty();
    out.push(c.ty.tag() | if more { 0x80 } else { 0 });
    let kind = match c.default {
        Value::Int(_) => 16,
        Value::Text(_) => 32,
        Value::Float(_) => 64,
        Value::Bool(_) => 128,
        _ => 0,
    };
    out.push(
        u8::from(c.nullable) | u8::from(c.is_pk) << 1 | u8::from(c.is_unique) << 2 | u8::from(c.is_serial) << 3 | kind,
    );
    match &c.default {
        Value::Int(n) => put_u64(out, *n as u64),
        Value::Text(s) => put_bytes(out, s.as_bytes()),
        Value::Float(f) => put_u64(out, f.to_bits()),
        Value::Bool(b) => out.push(u8::from(*b)),
        _ => {}
    }
    if more {
        put_bytes(out, c.decl().as_bytes());
        put_bytes(out, c.default_expr.as_bytes());
    }
}

pub fn decode_col_def(r: &mut Reader) -> Res<ColDef> {
    let name = r.str()?;
    let (tag, flags) = (r.u8()?, r.u8()?);
    let ty = TypeId::from_tag(tag & 0x7f).ok_or_else(|| pg_err("XX000", "bad column type tag"))?;
    let mut c = ColDef::new(name, ty);
    c.nullable = flags & 1 != 0;
    c.is_pk = flags & 2 != 0;
    c.is_unique = flags & 4 != 0;
    c.is_serial = flags & 8 != 0;
    // Older files can hold several of them, and the first one counts.
    let mut defaults = Vec::new();
    if flags & 16 != 0 {
        defaults.push(Value::Int(r.i64()?));
    }
    if flags & 32 != 0 {
        defaults.push(Value::text(r.str()?));
    }
    if flags & 64 != 0 {
        defaults.push(Value::Float(f64::from_bits(r.u64()?)));
    }
    if flags & 128 != 0 {
        defaults.push(Value::Bool(r.u8()? != 0));
    }
    c.default = defaults.into_iter().next().unwrap_or_default();
    if tag & 0x80 != 0 {
        c.set_decl(r.str()?);
        c.default_expr = r.str()?.to_owned();
    }
    Ok(c)
}

pub fn encode_schema(s: &TableSchema, out: &mut Vec<u8>) {
    put_u32(out, s.id);
    put_bytes(out, s.name.as_bytes());
    put_u32(out, s.pk_col.map_or(0, |c| c as u32 + 1));
    put_u32(out, s.cols.len() as u32);
    s.cols.iter().for_each(|c| encode_col_def(c, out));
}

pub fn decode_schema(r: &mut Reader) -> Res<TableSchema> {
    let id = r.u32()?;
    let name = r.str()?.to_owned();
    let pk_col = r.size()?.checked_sub(1);
    let n = r.size()?;
    let cols = (0..n).map(|_| decode_col_def(r)).collect::<Res<Vec<_>>>()?;
    if pk_col.is_some_and(|c| c >= cols.len()) {
        return Err(pg_err("XX000", "bad key column in table definition"));
    }
    Ok(TableSchema::new(id, name, cols, pk_col))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_survive_a_round_trip() {
        let mut all = vec![
            Value::Null,
            Value::Bool(true),
            Value::Float(-1.5),
            Value::text("short"),
            Value::text("ä".repeat(300)),
            Value::Bytes(vec![0, 255]),
            Value::Num("-12.50".into()),
            Value::Num("9".repeat(400).into()),
            Value::Date(-5),
            Value::Ts(i64::MIN),
            Value::TsTz(i64::MAX),
        ];
        for n in [
            0,
            127,
            128,
            -128,
            -129,
            32767,
            32768,
            -32768,
            -32769,
            1 << 31,
            (1 << 31) - 1,
            -(1 << 31),
            i64::MAX,
            i64::MIN,
        ] {
            all.push(Value::Int(n));
        }
        let mut b = Vec::new();
        all.iter().for_each(|v| encode_value(v, &mut b));
        let mut r = Reader::new(&b);
        for v in &all {
            assert_eq!(format!("{:?}", decode_value(&mut r).unwrap()), format!("{v:?}"));
        }
        assert_eq!(r.pos(), b.len());
        // Every shorter version is an error, not a panic.
        for cut in 0..b.len() {
            let mut r = Reader::new(&b[..cut]);
            assert!((0..all.len()).any(|_| decode_value(&mut r).is_err()));
        }
    }

    #[test]
    fn definitions_survive_a_round_trip() {
        let mut a = ColDef::new("id", TypeId::Int8);
        a.is_serial = true;
        a.nullable = false;
        let mut b = ColDef::new("ä", TypeId::Text);
        b.set_decl("character varying(7)");
        b.default = Value::text("x'y");
        let mut c = ColDef::new("at", TypeId::Timestamptz);
        c.default_expr = "now()".into();
        let s = TableSchema::new(7, "t", vec![a, b, c], Some(0));
        let mut raw = Vec::new();
        encode_schema(&s, &mut raw);
        assert_eq!(format!("{:?}", decode_schema(&mut Reader::new(&raw)).unwrap()), format!("{s:?}"));
        for cut in 0..raw.len() {
            assert!(decode_schema(&mut Reader::new(&raw[..cut])).is_err());
        }
    }
}
