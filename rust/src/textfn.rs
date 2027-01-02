//! Functions about texts that go beyond cutting and joining: patterns, formats, encodings, arrays of texts.

use aws_lc_rs::digest;

use crate::bytes::{decode_hex, push_hex};
use crate::error::{Res, pg_err};
use crate::fail;
use crate::func::Func;
use crate::md5::md5;
use crate::regex::{Found, find_all, is_match};
use crate::scalar::quote_name;
use crate::text::Str;
use crate::value::{Value, array_elems, array_text, char_count, char_prefix_len, compare};

/// What the flags of a `regexp_` function say.
struct Flags {
    no_case: bool,
    all: bool,
}

fn flags(v: Option<&Value>) -> Res<Flags> {
    let mut f = Flags { no_case: false, all: false };
    for c in v.map(Value::to_text).unwrap_or_default().chars() {
        match c {
            'i' => f.no_case = true,
            'c' => f.no_case = false,
            'g' => f.all = true,
            // What these ask for is the case anyway.
            's' | 't' | 'e' => {}
            c => fail!("0A000", "the option \"{c}\" of regular expressions is not supported by bloodpg"),
        }
    }
    Ok(f)
}

/// Byte position of character number `n`, counted from 1.
fn char_at(s: &str, n: i64) -> Res<usize> {
    if n < 1 {
        fail!("22023", "invalid value for parameter \"start\": {n}");
    }
    Ok(char_prefix_len(s.as_bytes(), usize::try_from(n - 1).unwrap_or(usize::MAX)))
}

fn groups_text(s: &str, f: &Found) -> Value {
    let part = |r: &std::ops::Range<usize>| &s[r.clone()];
    if f.1.is_empty() {
        return Value::text(array_text([Some(part(&f.0))]));
    }
    Value::text(array_text(f.1.iter().map(|g| g.as_ref().map(part))))
}

/// `regexp_matches`: the groups of every match.
pub fn matches(v: &[Value]) -> Res<Vec<Value>> {
    let s = v[0].to_str();
    let f = flags(v.get(2))?;
    let most = if f.all { usize::MAX } else { 1 };
    let (found, _) = find_all(s.as_str(), v[1].to_str().as_str(), f.no_case, 0, most)?;
    Ok(found.iter().map(|m| groups_text(s.as_str(), m)).collect())
}

/// The parts of a text between the matches of a pattern. A match of nothing at the beginning or the end does not count.
pub fn split(v: &[Value]) -> Res<Vec<String>> {
    let s = v[0].to_str();
    let s = s.as_str();
    let (found, _) = find_all(s, v[1].to_str().as_str(), flags(v.get(2))?.no_case, 0, usize::MAX)?;
    let (mut out, mut from) = (Vec::new(), 0);
    for (r, _) in found {
        if r.is_empty() && (r.start == 0 || r.start >= s.len() || r.start == from) {
            continue;
        }
        out.push(s[from..r.start].to_owned());
        from = r.end;
    }
    out.push(s[from..].to_owned());
    Ok(out)
}

/// `\1`, `\&` and `\\` in the text that takes the place of a match.
fn push_replacement(out: &mut String, with: &str, s: &str, f: &Found) {
    let mut chars = with.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some(d @ '1'..='9') => {
                let g = f.1.get(d as usize - '1' as usize).and_then(Option::as_ref);
                out.push_str(g.map_or("", |g| &s[g.clone()]));
            }
            Some('&') => out.push_str(&s[f.0.clone()]),
            Some('\\') => out.push('\\'),
            Some(c) => {
                out.push('\\');
                out.push(c);
            }
            None => out.push('\\'),
        }
    }
}

fn regexp_replace(v: &[Value]) -> Res<Value> {
    let (s, pattern, with) = (v[0].to_str(), v[1].to_str(), v[2].to_str());
    let s = s.as_str();
    // `(.., flags)` or `(.., start [, which [, flags]])`
    let by_place = matches!(v.get(3), Some(Value::Int(_)));
    let (from, which) = if by_place {
        let number = |i: usize| v.get(i).and_then(Value::as_i64);
        (char_at(s, number(3).unwrap_or(1))?, number(4).unwrap_or(1))
    } else {
        (0, 1)
    };
    let f = flags(v.get(if by_place { 5 } else { 3 }))?;
    let all = f.all || by_place && which == 0;
    let most = if all { usize::MAX } else { usize::try_from(which).unwrap_or(1) };
    let (found, _) = find_all(s, pattern.as_str(), f.no_case, from, most)?;
    let found = if all { &found[..] } else { found.get(most - 1..).unwrap_or_default() };
    let (mut out, mut at) = (String::with_capacity(s.len()), 0);
    for m in found {
        out.push_str(&s[at..m.0.start]);
        push_replacement(&mut out, with.as_str(), s, m);
        at = m.0.end;
    }
    out.push_str(&s[at..]);
    Ok(Value::text(out))
}

/// SIMILAR TO as a regular expression over the whole text.
fn similar(pattern: &str, escape: Option<char>) -> String {
    let mut out = String::from("^(?:");
    let mut chars = pattern.chars();
    let mut inside = false;
    while let Some(c) = chars.next() {
        match c {
            c if Some(c) == escape => {
                if let Some(next) = chars.next() {
                    if !next.is_alphanumeric() {
                        out.push('\\');
                    }
                    out.push(next);
                }
            }
            '[' | ']' => {
                inside = c == '[';
                out.push(c);
            }
            c if inside => out.push(c),
            '%' => out.push_str(".*"),
            '_' => out.push('.'),
            '(' => out.push_str("(?:"),
            '.' | '^' | '$' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push_str(")$");
    out
}

/// The pattern of LIKE with its own escape character, as one with a backslash.
fn like_escape(pattern: &str, escape: &str) -> Res<String> {
    let mut e = escape.chars();
    let escape = match (e.next(), e.next()) {
        (c, None) => c,
        _ => fail!("22025", "invalid escape string"),
    };
    let mut out = String::with_capacity(pattern.len() + 4);
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if Some(c) == escape {
            let Some(next) = chars.next() else { fail!("22025", "LIKE pattern must not end with escape character") };
            out.push('\\');
            out.push(next);
        } else {
            if c == '\\' {
                out.push('\\');
            }
            out.push(c);
        }
    }
    Ok(out)
}

/// `format('%s %I %L', ..)`
fn format(v: &[Value]) -> Res<Value> {
    let Some(f) = v.first().filter(|f| !f.is_null()) else { return Ok(Value::Null) };
    let f = f.to_str();
    let (mut out, mut next) = (String::new(), 1);
    let mut chars = f.as_str().chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        if chars.next_if_eq(&'%').is_some() {
            out.push('%');
            continue;
        }
        // `%[position$][-][width]type`
        let number = |chars: &mut std::iter::Peekable<std::str::Chars>| {
            let d: String = std::iter::from_fn(|| chars.next_if(char::is_ascii_digit)).collect();
            d.parse::<usize>().ok()
        };
        let (mut left, mut width) = (false, None);
        if let Some(n) = number(&mut chars) {
            if chars.next_if_eq(&'$').is_some() {
                if n == 0 {
                    fail!("22023", "format specifies argument 0, but arguments are numbered from 1");
                }
                next = n;
            } else {
                width = Some(n);
            }
        }
        if width.is_none() {
            while chars.next_if_eq(&'-').is_some() {
                left = true;
            }
            width = number(&mut chars);
        }
        let Some(kind) = chars.next() else { fail!("22023", "unterminated format() type specifier") };
        if !matches!(kind, 's' | 'I' | 'L') {
            fail!("22023", "unrecognized format() type specifier \"{kind}\"");
        }
        let Some(arg) = v.get(next) else { fail!("22023", "too few arguments for format()") };
        next += 1;
        let text = match (kind, arg) {
            ('I', Value::Null) => fail!("22004", "null values cannot be formatted as an SQL identifier"),
            ('L', Value::Null) => "NULL".to_owned(),
            ('I', x) => quote_name(x.to_str().as_str()),
            ('L', x) => quoted(x.to_str().as_str()),
            (_, x) => x.to_text(),
        };
        let blanks = " ".repeat(width.unwrap_or(0).saturating_sub(char_count(text.as_bytes())));
        out += &if left { text + &blanks } else { blanks + &text };
    }
    Ok(Value::text(out))
}

/// A text as a literal.
pub fn quoted(s: &str) -> String {
    let q = s.replace('\'', "''");
    if q.contains('\\') { format!("E'{}'", q.replace('\\', "\\\\")) } else { format!("'{q}'") }
}

fn bytes_of(v: &Value) -> Vec<u8> {
    match v {
        Value::Bytes(b) => b.clone(),
        v => v.to_str().as_bytes().to_vec(),
    }
}

const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// PostgreSQL begins a new line after 76 letters.
fn base64(raw: &[u8]) -> String {
    let mut out = String::with_capacity(raw.len().div_ceil(3) * 4);
    for (i, part) in raw.chunks(3).enumerate() {
        if i > 0 && i % 19 == 0 {
            out.push('\n');
        }
        let n = part.iter().enumerate().fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            let letter = LETTERS[(n >> (18 - 6 * i) & 63) as usize];
            out.push(if i <= part.len() { char::from(letter) } else { '=' });
        }
    }
    out
}

fn unbase64(s: &[u8]) -> Res<Vec<u8>> {
    let bad = || pg_err("22023", "invalid symbol found while decoding base64 sequence");
    let data: Vec<u8> = s.iter().copied().filter(|b| !b.is_ascii_whitespace()).collect();
    let body = data.strip_suffix(b"==").or(data.strip_suffix(b"=")).unwrap_or(&data);
    if !data.len().is_multiple_of(4) {
        return Err(pg_err("22023", "invalid base64 end sequence"));
    }
    let mut out = Vec::with_capacity(body.len() * 3 / 4);
    for part in body.chunks(4) {
        let mut n = 0u32;
        for b in part {
            n = n << 6 | LETTERS.iter().position(|l| l == b).ok_or_else(bad)? as u32;
        }
        n <<= 6 * (4 - part.len());
        out.extend_from_slice(&n.to_be_bytes()[1..part.len()]);
    }
    Ok(out)
}

fn encode(raw: &[u8], format: &str) -> Res<String> {
    Ok(match format {
        "hex" => {
            let mut out = Vec::with_capacity(raw.len() * 2);
            push_hex(&mut out, raw);
            String::from_utf8_lossy(&out).into_owned()
        }
        "base64" => base64(raw),
        "escape" => {
            let mut out = String::new();
            for b in raw {
                match b {
                    b'\\' => out.push_str("\\\\"),
                    0 | 128.. => out += &format!("\\{b:03o}"),
                    b => out.push(char::from(*b)),
                }
            }
            out
        }
        _ => fail!("22023", "unrecognized encoding: \"{format}\""),
    })
}

fn decode(s: &str, format: &str) -> Res<Vec<u8>> {
    match format {
        "hex" => decode_hex(s.as_bytes()),
        "base64" => unbase64(s.as_bytes()),
        "escape" => match crate::value::coerce(Value::text(s), crate::schema::TypeId::Bytea)? {
            Value::Bytes(b) => Ok(b),
            _ => Ok(Vec::new()),
        },
        _ => fail!("22023", "unrecognized encoding: \"{format}\""),
    }
}

fn hash(algorithm: &'static digest::Algorithm, raw: &[u8]) -> Value {
    Value::Bytes(digest::digest(algorithm, raw).as_ref().to_vec())
}

fn utf8(name: &Value) -> Res<()> {
    let n = name.to_text().to_ascii_lowercase().replace(['-', '_'], "");
    if !matches!(n.as_str(), "utf8" | "unicode" | "sqlascii") {
        fail!("0A000", "bloodpg only converts texts to and from UTF8, not \"{}\"", name.to_str());
    }
    Ok(())
}

// ---- arrays

fn elems(v: &Value) -> Res<Vec<Option<Str>>> {
    let raw = v.to_str();
    array_elems(raw.as_str()).ok_or_else(|| pg_err("22P02", format!("malformed array literal: \"{raw}\"")))
}

fn array(all: &[Option<Str>]) -> Value {
    Value::text(array_text(all.iter().map(|x| x.as_ref().map(Str::as_str))))
}

/// Is an element equal to a value? Numbers are compared as such.
fn is_same(e: &Option<Str>, v: &Value) -> bool {
    match (e, v) {
        (None, Value::Null) => true,
        (None, _) | (_, Value::Null) => false,
        (Some(e), Value::Text(t)) => e == t,
        (Some(e), Value::Bool(b)) => e.as_str() == if *b { "t" } else { "f" },
        (Some(e), v) => compare(v, &Value::Text(e.clone())).is_some_and(|c| c.is_eq()),
    }
}

pub fn string_to_array(v: &[Value]) -> Res<Option<Vec<Option<Str>>>> {
    if v[0].is_null() {
        return Ok(None);
    }
    let (s, null) = (v[0].to_str(), v.get(2).filter(|n| !n.is_null()).map(Value::to_str));
    let s = s.as_str();
    let one = |p: &str| if null.as_ref().is_some_and(|n| n.as_str() == p) { None } else { Some(Str::from(p)) };
    Ok(Some(match &v[1] {
        _ if s.is_empty() => Vec::new(),
        Value::Null => s.chars().map(|c| one(c.encode_utf8(&mut [0; 4]))).collect(),
        sep => match sep.to_str().as_str() {
            "" => vec![one(s)],
            sep => s.split(sep).map(one).collect(),
        },
    }))
}

/// Number of dimensions, and how long each is.
pub fn dimensions(raw: &str) -> Vec<usize> {
    let mut out = Vec::new();
    let mut part = raw.to_owned();
    while let Some(inner) = part.strip_prefix('{').and_then(|p| p.strip_suffix('}')) {
        if inner.trim_ascii().is_empty() {
            return out;
        }
        if !inner.starts_with('{') {
            out.push(array_elems(&part).map_or(0, |e| e.len()));
            return out;
        }
        // The elements are arrays themselves: count them at their own level.
        let (mut depth, mut n, mut quoted, mut escaped, mut first) = (0, 1, false, false, None);
        for (i, c) in inner.bytes().enumerate() {
            match c {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => quoted = !quoted,
                b'{' if !quoted => depth += 1,
                b'}' if !quoted => {
                    depth -= 1;
                    if depth == 0 {
                        first.get_or_insert(i + 1);
                    }
                }
                b',' if !quoted && depth == 0 => n += 1,
                _ => {}
            }
        }
        out.push(n);
        part = inner[..first.unwrap_or(0)].to_owned();
    }
    out
}

fn array_call(func: Func, v: &[Value]) -> Res<Value> {
    let int = |i: usize| v.get(i).and_then(Value::as_i64);
    Ok(match func {
        Func::ArrayNdims | Func::ArrayDims => {
            let d = dimensions(v[0].to_str().as_str());
            match (d.len(), func) {
                (0, _) => Value::Null,
                (n, Func::ArrayNdims) => Value::Int(n as i64),
                _ => Value::text(d.iter().map(|n| format!("[1:{n}]")).collect::<String>()),
            }
        }
        Func::ArrayRemove | Func::ArrayReplace | Func::ArrayPosition | Func::ArrayPositions if v[0].is_null() => {
            Value::Null
        }
        Func::ArrayRemove => {
            let mut all = elems(&v[0])?;
            all.retain(|e| !is_same(e, &v[1]));
            array(&all)
        }
        Func::ArrayReplace => {
            let new = (!v[2].is_null()).then(|| v[2].to_str());
            let of = |e: Option<Str>| if is_same(&e, &v[1]) { new.clone() } else { e };
            array(&elems(&v[0])?.into_iter().map(of).collect::<Vec<_>>())
        }
        Func::ArrayPosition => {
            let from = int(2).map_or(0, |n| usize::try_from(n - 1).unwrap_or(0));
            let all = elems(&v[0])?;
            let at = all.iter().enumerate().skip(from).find(|(_, e)| is_same(e, &v[1]));
            at.map_or(Value::Null, |(i, _)| Value::Int(i as i64 + 1))
        }
        Func::ArrayPositions => {
            let all = elems(&v[0])?;
            let hits = all.iter().enumerate().filter(|(_, e)| is_same(e, &v[1]));
            array(&hits.map(|(i, _)| Some(Str::from((i + 1).to_string().as_str()))).collect::<Vec<_>>())
        }
        Func::ArrayFill => {
            let n = elems(&v[1])?;
            let [Some(n)] = n.as_slice() else {
                fail!("0A000", "array_fill is supported by bloodpg for one dimension only");
            };
            let n: usize = n
                .as_str()
                .parse()
                .ok()
                .filter(|n| *n <= 10_000_000)
                .ok_or_else(|| pg_err("54000", "array size exceeds the maximum allowed"))?;
            array(&vec![(!v[0].is_null()).then(|| v[0].to_str()); n])
        }
        Func::TrimArray => {
            let mut all = elems(&v[0])?;
            let n = int(1).and_then(|n| usize::try_from(n).ok()).filter(|n| *n <= all.len());
            let Some(n) = n else {
                fail!("2202E", "number of elements to trim must be between 0 and {}", all.len());
            };
            all.truncate(all.len() - n);
            array(&all)
        }
        // Open ends are NULL.
        _ => {
            let all = elems(&v[0])?;
            let from = int(1).unwrap_or(1).max(1) as usize;
            let to = int(2).map_or(all.len(), |n| usize::try_from(n).unwrap_or(0).min(all.len()));
            array(all.get(from - 1..to).unwrap_or_default())
        }
    })
}

/// Call a function about texts; `None` if it is none of these.
pub fn call(func: Func, name: &str, v: &[Value]) -> Res<Option<Value>> {
    let text = |i: usize| v.get(i).map_or(Str::EMPTY, Value::to_str);
    let int = |i: usize| v.get(i).and_then(Value::as_i64);
    Ok(Some(match func {
        Func::RegexpReplace => regexp_replace(v)?,
        Func::RegexpMatch => matches(&v[..v.len().min(3)])?.into_iter().next().unwrap_or_default(),
        Func::RegexpSplitToArray => {
            let parts = split(v)?;
            Value::text(array_text(parts.iter().map(|p| Some(p.as_str()))))
        }
        Func::RegexpLike => Value::Bool(is_match(text(0).as_str(), text(1).as_str(), flags(v.get(2))?.no_case)?),
        Func::RegexpCount => {
            let s = text(0);
            let from = char_at(s.as_str(), int(2).unwrap_or(1))?;
            let (found, _) = find_all(s.as_str(), text(1).as_str(), flags(v.get(3))?.no_case, from, usize::MAX)?;
            Value::Int(found.len() as i64)
        }
        // (text, pattern, start, which, [end,] flags, group)
        Func::RegexpSubstr | Func::RegexpInstr => {
            let s = text(0);
            let substr = func == Func::RegexpSubstr;
            let from = char_at(s.as_str(), int(2).unwrap_or(1))?;
            let which = usize::try_from(int(3).unwrap_or(1)).unwrap_or(1).max(1);
            let (at_flags, at_group) = if substr { (4, 5) } else { (5, 6) };
            let no_case = flags(v.get(at_flags))?.no_case;
            let (found, _) = find_all(s.as_str(), text(1).as_str(), no_case, from, which)?;
            let group = usize::try_from(int(at_group).unwrap_or(0)).unwrap_or(0);
            let hit = found.get(which - 1).and_then(|f| match group {
                0 => Some(f.0.clone()),
                g => f.1.get(g - 1).cloned().flatten(),
            });
            match hit {
                Some(r) if substr => Value::text(&s.as_str()[r]),
                None if substr => Value::Null,
                None => Value::Int(0),
                Some(r) => {
                    let at = if int(4) == Some(1) { r.end } else { r.start };
                    Value::Int(char_count(&s.as_bytes()[..at]) as i64 + 1)
                }
            }
        }
        Func::SubstringSimilar => {
            let escape = text(2).as_str().chars().next();
            // `%#"o_b#"%`: what stands between the two marks.
            let mark = format!("{}\"", escape.map_or(String::new(), String::from));
            let pattern = text(1);
            let parts: Vec<&str> = pattern.as_str().split(mark.as_str()).collect();
            let bare = |p: &str| {
                let p = similar(p, escape);
                p.strip_prefix('^').and_then(|p| p.strip_suffix('$')).unwrap_or_default().to_owned()
            };
            let pattern = match parts.as_slice() {
                [all] => format!("^({})$", bare(all)),
                [a, b, c] => format!("^{}{{1,1}}?({}){{1,1}}{}$", bare(a), bare(b), bare(c)),
                _ => fail!(
                    "2200B",
                    "SQL regular expression may not contain more than two escape-double-quote separators"
                ),
            };
            let s = text(0);
            let (found, _) = find_all(s.as_str(), &pattern, false, 0, 1)?;
            let part = found.first().and_then(|f| f.1.first().cloned().flatten());
            part.map_or(Value::Null, |r| Value::text(&s.as_str()[r]))
        }
        Func::SimilarTo => {
            let escape = match v.get(2) {
                None => Some('\\'),
                Some(e) => e.to_str().as_str().chars().next(),
            };
            Value::Bool(is_match(text(0).as_str(), &similar(text(1).as_str(), escape), false)?)
        }
        Func::LikeEscape => Value::text(like_escape(text(0).as_str(), text(1).as_str())?),
        Func::Format => format(v)?,
        Func::QuoteNullable => Value::text(if v[0].is_null() { "NULL".to_owned() } else { quoted(text(0).as_str()) }),
        Func::Translate => {
            let (from, to) = (text(1), text(2));
            let to: Vec<char> = to.as_str().chars().collect();
            let of = |c: char| match from.as_str().chars().position(|f| f == c) {
                Some(i) => to.get(i).copied(),
                None => Some(c),
            };
            Value::text(text(0).as_str().chars().filter_map(of).collect::<String>())
        }
        Func::Overlay => {
            let (s, new) = (text(0), text(1));
            let Some(from) = int(2) else { return Ok(Some(Value::Null)) };
            if from < 1 {
                fail!("22011", "negative substring length not allowed");
            }
            let len = int(3).unwrap_or(char_count(new.as_bytes()) as i64);
            let cut = |n: i64| char_prefix_len(s.as_bytes(), usize::try_from(n).unwrap_or(0));
            let (a, b) = (cut(from - 1), cut((from - 1).saturating_add(len)));
            Value::text([&s.as_str()[..a], new.as_str(), &s.as_str()[b..]].concat())
        }
        Func::StringToArray => match string_to_array(v)? {
            Some(all) => array(&all),
            None => Value::Null,
        },
        Func::Encode => Value::text(encode(&bytes_of(&v[0]), &text(1).as_str().to_ascii_lowercase())?),
        Func::Decode => Value::Bytes(decode(text(0).as_str(), &text(1).as_str().to_ascii_lowercase())?),
        Func::Sha224 => hash(&digest::SHA224, &bytes_of(&v[0])),
        Func::Sha256 => hash(&digest::SHA256, &bytes_of(&v[0])),
        Func::Sha384 => hash(&digest::SHA384, &bytes_of(&v[0])),
        Func::Sha512 => hash(&digest::SHA512, &bytes_of(&v[0])),
        Func::Digest => {
            let raw = bytes_of(&v[0]);
            match text(1).as_str().to_ascii_lowercase().as_str() {
                "md5" => Value::Bytes(md5(&raw).to_vec()),
                "sha1" => hash(&digest::SHA1_FOR_LEGACY_USE_ONLY, &raw),
                "sha224" => hash(&digest::SHA224, &raw),
                "sha256" => hash(&digest::SHA256, &raw),
                "sha384" => hash(&digest::SHA384, &raw),
                "sha512" => hash(&digest::SHA512, &raw),
                other => fail!("22023", "Cannot use \"{other}\": No such hash algorithm"),
            }
        }
        Func::ConvertFrom => {
            utf8(&v[1])?;
            match Str::from_utf8(&bytes_of(&v[0])) {
                Some(s) => Value::Text(s),
                None => fail!("22021", "invalid byte sequence for encoding \"UTF8\""),
            }
        }
        Func::ConvertTo => {
            utf8(&v[1])?;
            Value::Bytes(text(0).as_bytes().to_vec())
        }
        // Texts are taken as they come; whether they are in the usual form is not looked at any further.
        Func::IsNormalized => Value::Bool(true),
        Func::ArrayNdims
        | Func::ArrayDims
        | Func::ArrayRemove
        | Func::ArrayReplace
        | Func::ArrayPosition
        | Func::ArrayPositions
        | Func::ArrayFill
        | Func::TrimArray
        | Func::ArraySlice => array_call(func, v)?,
        _ => {
            let _ = name;
            return Ok(None);
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(func: Func, args: &[&str]) -> Result<String, &'static str> {
        let v: Vec<Value> = args
            .iter()
            .map(|a| if *a == "NULL" { Value::Null } else { a.parse().map_or(Value::text(*a), Value::Int) })
            .collect();
        match call(func, "f", &v) {
            Ok(Some(Value::Null)) => Ok("NULL".into()),
            Ok(Some(v)) => Ok(v.to_text()),
            Ok(None) => Err("none"),
            Err(e) => Err(e.code),
        }
    }

    #[test]
    fn as_postgres_does_it() {
        use Func::*;
        for (func, args, want) in [
            (RegexpReplace, vec!["foobarbaz", "b..", "X"], "fooXbaz"),
            (RegexpReplace, vec!["foobarbaz", "b..", "X", "g"], "fooXX"),
            (RegexpReplace, vec!["foobarbaz", "b(..)", "X\\1Y", "g"], "fooXarYXazY"),
            (RegexpReplace, vec!["A PostgreSQL function", "a|e|i|o|u", "X", "1", "0", "i"], "X PXstgrXSQL fXnctXXn"),
            (RegexpReplace, vec!["A PostgreSQL function", "a|e|i|o|u", "X", "1", "3", "i"], "A PostgrXSQL function"),
            (RegexpMatch, vec!["foobarbequebaz", "(bar)(beque)"], "{bar,beque}"),
            (RegexpMatch, vec!["foobarbequebaz", "ba."], "{bar}"),
            (RegexpMatch, vec!["abc", "x"], "NULL"),
            (RegexpSplitToArray, vec!["hello world", "\\s+"], "{hello,world}"),
            (RegexpSplitToArray, vec!["abc", ""], "{a,b,c}"),
            (RegexpCount, vec!["ABCABCAXYaxy", "A.", "1", "i"], "4"),
            (RegexpSubstr, vec!["ABCDEF", "C(.)(..)", "1", "1", "i", "2"], "EF"),
            (RegexpInstr, vec!["ABCDEF", "c(.)(..)", "1", "1", "0", "i", "2"], "5"),
            (SimilarTo, vec!["abc", "%(b|d)%"], "t"),
            (SimilarTo, vec!["abc", "(b|c)%"], "f"),
            (LikeEscape, vec!["a/%b\\", "/"], "a\\%b\\\\"),
            (Translate, vec!["12345", "143", "ax"], "a2x5"),
            (Format, vec!["%s and %I: %L %%", "a", "My Col", "it's"], "a and \"My Col\": 'it''s' %"),
            (Format, vec!["%2$s %1$s", "a", "b"], "b a"),
            (Format, vec!["%-3s|%3s", "a", "b"], "a  |  b"),
            (Overlay, vec!["Txxxxas", "hom", "2", "4"], "Thomas"),
            (StringToArray, vec!["xx~^~yy~^~zz", "~^~", "yy"], "{xx,NULL,zz}"),
            (StringToArray, vec!["abc", "NULL"], "{a,b,c}"),
            (Encode, vec!["123", "base64"], "MTIz"),
            (ArrayRemove, vec!["{1,2,3,2}", "2"], "{1,3}"),
            (ArrayReplace, vec!["{1,2,5,4}", "5", "3"], "{1,2,3,4}"),
            (ArrayPosition, vec!["{sun,mon}", "mon"], "2"),
            (ArrayPositions, vec!["{A,A,B,A}", "A"], "{1,2,4}"),
            (ArrayDims, vec!["{{1,2,3},{4,5,6}}"], "[1:2][1:3]"),
            (ArrayNdims, vec!["{}"], "NULL"),
            (TrimArray, vec!["{1,2,3}", "2"], "{1}"),
            (ArraySlice, vec!["{1,2,3,4}", "2", "3"], "{2,3}"),
            (ArraySlice, vec!["{1,2,3,4}", "NULL", "2"], "{1,2}"),
            (ArrayFill, vec!["7", "{3}"], "{7,7,7}"),
        ] {
            assert_eq!(f(func, &args).as_deref(), Ok(want), "{func:?} {args:?}");
        }
        assert_eq!(f(Decode, &["MTIz", "base64"]).as_deref(), Ok("\\x313233"));
        assert_eq!(f(Sha256, &["abc"]).unwrap()[..14], *"\\xba7816bf8f01");
        assert_eq!(f(RegexpReplace, &["a", "(", "b"]), Err("2201B"));
        assert_eq!(f(Format, &["%s %s", "a"]), Err("22023"));
    }
}
