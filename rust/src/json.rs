//! JSON: checking the syntax of `json`, and the canonical text in which `jsonb` is stored.

use std::borrow::Cow;

use crate::error::{PgError, Res, pg_err};
use crate::numeric::canonical_numeric;

/// Deeper nesting is refused. It also bounds the recursion below.
const MAX_DEPTH: usize = 500;

fn bad() -> PgError {
    pg_err("22P02", "invalid input syntax for type json")
}

struct Cursor<'a> {
    s: &'a [u8],
    pos: usize,
}

impl Cursor<'_> {
    fn peek(&self) -> Option<u8> {
        self.s.get(self.pos).copied()
    }

    fn next(&mut self) -> Res<u8> {
        let c = self.peek().ok_or_else(bad)?;
        self.pos += 1;
        Ok(c)
    }

    fn space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    /// The next byte that is not a space.
    fn token(&mut self) -> Res<u8> {
        self.space();
        self.next()
    }

    fn hex4(&mut self) -> Res<u32> {
        let mut n = 0;
        for _ in 0..4 {
            n = n * 16 + (self.next()? as char).to_digit(16).ok_or_else(bad)?;
        }
        Ok(n)
    }

    /// The text of a string; the opening quote has been read.
    fn string(&mut self) -> Res<String> {
        let mut out = Vec::with_capacity(32);
        loop {
            match self.next()? {
                b'"' => break,
                b'\\' => {
                    let c = self.escape()?;
                    out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                }
                0..0x20 => return Err(bad()),
                c => out.push(c),
            }
        }
        String::from_utf8(out).map_err(|_| pg_err("22021", "invalid byte sequence for encoding \"UTF8\""))
    }

    /// What stands behind a backslash.
    fn escape(&mut self) -> Res<char> {
        let code = match self.next()? {
            c @ (b'"' | b'\\' | b'/') => u32::from(c),
            b'b' => 8,
            b'f' => 12,
            b'n' => 10,
            b'r' => 13,
            b't' => 9,
            b'u' => match self.hex4()? {
                0 => return Err(pg_err("22P05", "unsupported Unicode escape sequence")),
                hi @ 0xD800..0xDC00 => {
                    if self.next()? != b'\\' || self.next()? != b'u' {
                        return Err(bad());
                    }
                    match self.hex4()? {
                        lo @ 0xDC00..0xE000 => 0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00),
                        _ => return Err(bad()),
                    }
                }
                c => c,
            },
            _ => return Err(bad()),
        };
        char::from_u32(code).ok_or_else(bad)
    }

    /// Skip a string without decoding it: `json` keeps its escapes as they are.
    fn skip_string(&mut self) -> Res<()> {
        loop {
            match self.next()? {
                b'"' => return Ok(()),
                b'\\' => match self.next()? {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {}
                    b'u' => {
                        self.hex4()?;
                    }
                    _ => return Err(bad()),
                },
                0..0x20 => return Err(bad()),
                _ => {}
            }
        }
    }

    fn digits(&mut self) -> usize {
        let from = self.pos;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        self.pos - from
    }

    /// `true`, `false`, `null` or a number, as written; `c` is its first byte.
    fn word(&mut self, c: u8) -> Res<&str> {
        let from = self.pos - 1;
        for w in ["true", "false", "null"] {
            if self.s[from..].starts_with(w.as_bytes()) {
                self.pos = from + w.len();
                return Ok(w);
            }
        }
        if c != b'-' {
            self.pos = from;
        }
        let first = self.peek();
        let whole = self.digits();
        if whole == 0 || whole > 1 && first == Some(b'0') {
            return Err(bad());
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if self.digits() == 0 {
                return Err(bad());
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if self.digits() == 0 {
                return Err(bad());
            }
        }
        std::str::from_utf8(&self.s[from..self.pos]).map_err(|_| bad())
    }

    /// Check the next value.
    fn skip(&mut self, depth: usize) -> Res<()> {
        if depth > MAX_DEPTH {
            return Err(pg_err("54001", "JSON is nested too deeply"));
        }
        match self.token()? {
            b'"' => self.skip_string(),
            open @ (b'{' | b'[') => {
                let close = if open == b'{' { b'}' } else { b']' };
                self.space();
                if self.peek() == Some(close) {
                    self.pos += 1;
                    return Ok(());
                }
                loop {
                    if open == b'{' {
                        if self.token()? != b'"' {
                            return Err(bad());
                        }
                        self.skip_string()?;
                        if self.token()? != b':' {
                            return Err(bad());
                        }
                    }
                    self.skip(depth + 1)?;
                    match self.token()? {
                        b',' => {}
                        c if c == close => return Ok(()),
                        _ => return Err(bad()),
                    }
                }
            }
            c => self.word(c).map(|_| ()),
        }
    }

    /// Append the next value as PostgreSQL prints `jsonb`.
    fn canon(&mut self, depth: usize, out: &mut Vec<u8>) -> Res<()> {
        if depth > MAX_DEPTH {
            return Err(pg_err("54001", "JSON is nested too deeply"));
        }
        match self.token()? {
            b'"' => push_string(out, &self.string()?),
            b'{' => self.canon_object(depth, out)?,
            b'[' => {
                out.push(b'[');
                self.space();
                if self.peek() == Some(b']') {
                    self.pos += 1;
                } else {
                    loop {
                        self.canon(depth + 1, out)?;
                        match self.token()? {
                            b',' => out.extend_from_slice(b", "),
                            b']' => break,
                            _ => return Err(bad()),
                        }
                    }
                }
                out.push(b']');
            }
            c => match self.word(c)? {
                w @ ("true" | "false" | "null") => out.extend_from_slice(w.as_bytes()),
                n => out.extend_from_slice(canonical_numeric(n.as_bytes()).ok_or_else(bad)?.as_bytes()),
            },
        }
        Ok(())
    }

    /// Members ordered by the length of their key and then by its bytes; the last of several with one key counts.
    fn canon_object(&mut self, depth: usize, out: &mut Vec<u8>) -> Res<()> {
        let mut members: Vec<(String, Vec<u8>)> = Vec::new();
        self.space();
        if self.peek() == Some(b'}') {
            self.pos += 1;
        } else {
            loop {
                if self.token()? != b'"' {
                    return Err(bad());
                }
                let key = self.string()?;
                if self.token()? != b':' {
                    return Err(bad());
                }
                let mut value = Vec::new();
                self.canon(depth + 1, &mut value)?;
                members.push((key, value));
                match self.token()? {
                    b',' => {}
                    b'}' => break,
                    _ => return Err(bad()),
                }
            }
        }
        members.sort_by(|a, b| a.0.len().cmp(&b.0.len()).then_with(|| a.0.cmp(&b.0)));
        out.push(b'{');
        let mut first = true;
        for (i, (key, value)) in members.iter().enumerate() {
            if members.get(i + 1).is_some_and(|next| next.0 == *key) {
                continue;
            }
            if !std::mem::take(&mut first) {
                out.extend_from_slice(b", ");
            }
            push_string(out, key);
            out.extend_from_slice(b": ");
            out.extend_from_slice(value);
        }
        out.push(b'}');
        Ok(())
    }
}

/// Append `s` as a JSON string.
pub fn push_string(out: &mut Vec<u8>, s: &str) {
    out.push(b'"');
    for c in s.bytes() {
        match c {
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            8 => out.extend_from_slice(b"\\b"),
            12 => out.extend_from_slice(b"\\f"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            0..0x20 => out.extend_from_slice(format!("\\u{c:04x}").as_bytes()),
            _ => out.push(c),
        }
    }
    out.push(b'"');
}

/// Is `text` one valid JSON value?
pub fn check(text: &str) -> Res<()> {
    let mut c = Cursor { s: text.as_bytes(), pos: 0 };
    c.skip(0)?;
    c.space();
    if c.pos == c.s.len() { Ok(()) } else { Err(bad()) }
}

/// Canonical text of a `jsonb` value: equal values have equal text.
pub fn canon(text: &str) -> Res<String> {
    let mut c = Cursor { s: text.as_bytes(), pos: 0 };
    let mut out = Vec::with_capacity(text.len() + 16);
    c.canon(0, &mut out)?;
    c.space();
    if c.pos != c.s.len() {
        return Err(bad());
    }
    String::from_utf8(out).map_err(|_| bad())
}

/// What `->` and `->>` look for.
pub enum Key<'a> {
    Member(&'a str),
    /// Counted from the end if negative.
    Element(i64),
}

/// What a value is at the top.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    Object,
    Array,
    Scalar,
}

/// Call `each` with the members or elements of a value: the name of a member, and the value as it is written. Nothing
/// is copied or brought into another form; what is inside of `jsonb` is canonical already.
pub fn parts<'a>(text: &'a str, each: &mut dyn FnMut(Option<&str>, &'a str)) -> Res<Shape> {
    let mut c = Cursor { s: text.as_bytes(), pos: 0 };
    c.space();
    let (shape, close) = match c.peek() {
        Some(b'{') => (Shape::Object, b'}'),
        Some(b'[') => (Shape::Array, b']'),
        _ => {
            c.skip(0)?;
            return Ok(Shape::Scalar);
        }
    };
    c.pos += 1;
    c.space();
    if c.peek() == Some(close) {
        return Ok(shape);
    }
    loop {
        let mut name = None;
        if shape == Shape::Object {
            if c.token()? != b'"' {
                return Err(bad());
            }
            let from = c.pos;
            c.skip_string()?;
            let raw = &text[from..c.pos - 1];
            name = Some(if raw.contains('\\') {
                Cow::Owned(Cursor { s: text.as_bytes(), pos: from }.string()?)
            } else {
                Cow::Borrowed(raw)
            });
            if c.token()? != b':' {
                return Err(bad());
            }
        }
        c.space();
        let from = c.pos;
        c.skip(1)?;
        each(name.as_deref(), &text[from..c.pos]);
        match c.token()? {
            b',' => {}
            b if b == close => return Ok(shape),
            _ => return Err(bad()),
        }
    }
}

/// `json -> key` as it is written there.
pub fn get<'a>(text: &'a str, key: &Key) -> Res<Option<&'a str>> {
    let (mut hit, mut all) = (None, Vec::new());
    let mut each = |name: Option<&str>, value: &'a str| match (key, name) {
        // Of several members with one name, the last one counts.
        (Key::Member(k), Some(n)) if n == *k => hit = Some(value),
        (Key::Element(_), None) => all.push(value),
        _ => {}
    };
    parts(text, &mut each)?;
    let Key::Element(at) = key else { return Ok(hit) };
    let at = if *at < 0 { at.saturating_add(all.len() as i64) } else { *at };
    Ok(usize::try_from(at).ok().and_then(|i| all.get(i)).copied())
}

/// What `->>` makes of a value: the text of a string, nothing for `null`, and everything else as it is.
pub fn as_text(raw: &str) -> Res<Option<String>> {
    if raw == "null" {
        return Ok(None);
    }
    if raw.starts_with('"') {
        return Cursor { s: raw.as_bytes(), pos: 1 }.string().map(Some);
    }
    Ok(Some(raw.to_owned()))
}

/// `jsonb_typeof`.
pub fn kind(text: &str) -> Res<&'static str> {
    check(text)?;
    Ok(match text.trim_ascii().as_bytes().first() {
        Some(b'{') => "object",
        Some(b'[') => "array",
        Some(b'"') => "string",
        Some(b't' | b'f') => "boolean",
        Some(b'n') => "null",
        _ => "number",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_form() {
        for (raw, want) in [
            (r#" {"bb":1,"a":[1,2.50, {"x":null}],"a":true} "#, r#"{"a": true, "bb": 1}"#),
            (r#"{"b":1,"aa":2,"c":3,"aa":4}"#, r#"{"b": 1, "c": 3, "aa": 4}"#),
            (r#"[ ]"#, "[]"),
            ("{ }", "{}"),
            (r#""\u00e4\ud83d\ude00\n\u0001""#, "\"ä😀\\n\\u0001\""),
            ("1.50e2", "150"),
            ("-0", "0"),
            ("-0.5", "-0.5"),
        ] {
            assert_eq!(canon(raw).unwrap(), want);
        }
        for bad in [
            "",
            "{",
            "[1,]",
            "{\"a\"}",
            "01",
            "1.",
            "tru",
            "\"\\x\"",
            "[1] 2",
            "\"\u{1}\"",
            "{a:1}",
            "-",
            "\"\\ud800\"",
        ] {
            assert!(canon(bad).is_err(), "{bad}");
        }
        assert!(check(r#"{"a": [1, "\u0000", -1e5]}"#).is_ok() && check("[1,]").is_err() && check("1 1").is_err());
        assert!(canon(&"[".repeat(100_000)).is_err() && check(&"[".repeat(100_000)).is_err());
    }

    #[test]
    fn many_members_take_no_quadratic_time() {
        let raw =
            format!("{{{}}}", (0..200_000).map(|i| format!("\"k{}\":{i}", i % 150_000)).collect::<Vec<_>>().join(","));
        assert!(canon(&raw).unwrap().starts_with("{\"k0\": 150000, "));
    }

    #[test]
    fn members_and_elements() {
        let doc = r#"{"a":{"b":[10,"x",null]},"n":5}"#;
        let a = get(doc, &Key::Member("a")).unwrap().unwrap();
        assert_eq!(a, r#"{"b":[10,"x",null]}"#);
        let b = get(a, &Key::Member("b")).unwrap().unwrap();
        assert_eq!(get(b, &Key::Element(0)).unwrap(), Some("10"));
        assert_eq!(get(b, &Key::Element(-2)).unwrap(), Some("\"x\""));
        assert_eq!(get(b, &Key::Element(3)).unwrap(), None);
        assert_eq!(get(r#" { "a" : 1 , "\u0061" : [ 2 ] } "#, &Key::Member("a")).unwrap(), Some("[ 2 ]"));
        assert_eq!(get(doc, &Key::Element(0)).unwrap(), None);
        assert_eq!(get("5", &Key::Member("a")).unwrap(), None);
        assert_eq!(as_text("\"x\\n\"").unwrap().as_deref(), Some("x\n"));
        assert_eq!(as_text("null").unwrap(), None);
        assert_eq!(kind(" -1").unwrap(), "number");
    }
}
