//! Functions and operators for `json` and `jsonb`.

use crate::bytes::parse_i64;
use crate::error::{Res, pg_err};
use crate::fail;
use crate::func::Func;
use crate::json::{self, push_string};
use crate::numeric::Dec;
use crate::schema::array_elem_oid;
use crate::text::Str;
use crate::value::{Value, array_elems};

/// Deeper nesting was refused when the text was read.
#[derive(Clone, Debug)]
pub enum Json {
    Null,
    Bool(bool),
    /// As `numeric` shows it.
    Num(String),
    Str(String),
    Array(Vec<Json>),
    /// In the order of `jsonb`: shorter names first. Every name is there once.
    Object(Vec<(String, Json)>),
}

/// Reads canonical text, which has no errors any more.
struct Reader<'a> {
    s: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn space(&mut self) {
        while self.s.get(self.at) == Some(&b' ') {
            self.at += 1;
        }
    }

    fn eat(&mut self, c: u8) -> bool {
        self.space();
        let hit = self.s.get(self.at) == Some(&c);
        self.at += usize::from(hit);
        hit
    }

    fn value(&mut self) -> Res<Json> {
        self.space();
        let bad = || pg_err("22P02", "invalid input syntax for type json");
        Ok(match self.s.get(self.at).copied().ok_or_else(bad)? {
            b'{' => {
                self.at += 1;
                let mut all = Vec::new();
                while !self.eat(b'}') {
                    self.eat(b',');
                    let name = self.string()?;
                    self.eat(b':');
                    all.push((name, self.value()?));
                }
                Json::Object(all)
            }
            b'[' => {
                self.at += 1;
                let mut all = Vec::new();
                while !self.eat(b']') {
                    self.eat(b',');
                    all.push(self.value()?);
                }
                Json::Array(all)
            }
            b'"' => Json::Str(self.string()?),
            b't' => {
                self.at += 4;
                Json::Bool(true)
            }
            b'f' => {
                self.at += 5;
                Json::Bool(false)
            }
            b'n' => {
                self.at += 4;
                Json::Null
            }
            _ => {
                let from = self.at;
                while self.s.get(self.at).is_some_and(|c| !matches!(c, b',' | b']' | b'}' | b' ')) {
                    self.at += 1;
                }
                Json::Num(String::from_utf8_lossy(&self.s[from..self.at]).into_owned())
            }
        })
    }

    fn string(&mut self) -> Res<String> {
        self.space();
        let from = self.at;
        self.at += 1;
        while self.s.get(self.at).is_some_and(|c| *c != b'"') {
            self.at += if self.s[self.at] == b'\\' { 2 } else { 1 };
        }
        self.at += 1;
        let raw = String::from_utf8_lossy(self.s.get(from..self.at).unwrap_or_default()).into_owned();
        Ok(json::as_text(&raw)?.unwrap_or_default())
    }
}

/// Order of the names in `jsonb`.
fn before(a: &str, b: &str) -> std::cmp::Ordering {
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

impl Json {
    pub fn parse(text: &str) -> Res<Json> {
        let canon = json::canon(text)?;
        Reader { s: canon.as_bytes(), at: 0 }.value()
    }

    fn push(&self, out: &mut Vec<u8>) {
        match self {
            Json::Null => out.extend_from_slice(b"null"),
            Json::Bool(b) => out.extend_from_slice(if *b { b"true" } else { b"false" }),
            Json::Num(n) => out.extend_from_slice(n.as_bytes()),
            Json::Str(s) => push_string(out, s),
            Json::Array(all) => {
                out.push(b'[');
                for (i, x) in all.iter().enumerate() {
                    if i > 0 {
                        out.extend_from_slice(b", ");
                    }
                    x.push(out);
                }
                out.push(b']');
            }
            Json::Object(all) => {
                out.push(b'{');
                for (i, (name, x)) in all.iter().enumerate() {
                    if i > 0 {
                        out.extend_from_slice(b", ");
                    }
                    push_string(out, name);
                    out.extend_from_slice(b": ");
                    x.push(out);
                }
                out.push(b'}');
            }
        }
    }

    /// The canonical text of `jsonb`.
    pub fn to_text(&self) -> String {
        let mut out = Vec::new();
        self.push(&mut out);
        String::from_utf8_lossy(&out).into_owned()
    }

    fn pretty(&self, depth: usize, out: &mut Vec<u8>) {
        let line = |out: &mut Vec<u8>, depth: usize| {
            out.push(b'\n');
            out.extend(std::iter::repeat_n(b' ', depth * 4));
        };
        match self {
            Json::Array(all) => {
                out.push(b'[');
                for (i, x) in all.iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    line(out, depth + 1);
                    x.pretty(depth + 1, out);
                }
                line(out, depth);
                out.push(b']');
            }
            Json::Object(all) => {
                out.push(b'{');
                for (i, (name, x)) in all.iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    line(out, depth + 1);
                    push_string(out, name);
                    out.extend_from_slice(b": ");
                    x.pretty(depth + 1, out);
                }
                line(out, depth);
                out.push(b'}');
            }
            x => x.push(out),
        }
    }

    /// Equal as `jsonb` values; numbers by their value.
    fn same(&self, other: &Json) -> bool {
        match (self, other) {
            (Json::Null, Json::Null) => true,
            (Json::Bool(a), Json::Bool(b)) => a == b,
            (Json::Str(a), Json::Str(b)) => a == b,
            (Json::Num(a), Json::Num(b)) => {
                a == b
                    || matches!((Dec::parse(a.as_bytes()), Dec::parse(b.as_bytes())),
                        (Some(a), Some(b)) if a.compare(&b).is_eq())
            }
            (Json::Array(a), Json::Array(b)) => a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.same(b)),
            (Json::Object(a), Json::Object(b)) => {
                a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.0 == b.0 && a.1.same(&b.1))
            }
            _ => false,
        }
    }

    /// `self @> other`
    fn contains(&self, other: &Json, top: bool) -> bool {
        match (self, other) {
            (Json::Object(a), Json::Object(b)) => {
                b.iter().all(|(name, x)| a.iter().any(|(n, y)| n == name && y.contains(x, false)))
            }
            (Json::Array(a), Json::Array(b)) => b.iter().all(|x| {
                a.iter().any(|y| match x {
                    Json::Array(_) | Json::Object(_) => y.contains(x, false),
                    x => y.same(x),
                })
            }),
            // An array contains a single value, but only at the top.
            (Json::Array(a), x) if top && !matches!(x, Json::Object(_)) => a.iter().any(|y| y.same(x)),
            (a, b) => a.same(b),
        }
    }

    fn step(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Object(all) => all.iter().find(|x| x.0 == key).map(|x| &x.1),
            Json::Array(all) => place(key, all.len()).and_then(|i| all.get(i)),
            _ => None,
        }
    }

    fn strip_nulls(&mut self) {
        match self {
            Json::Array(all) => all.iter_mut().for_each(Json::strip_nulls),
            Json::Object(all) => {
                all.retain(|x| !matches!(x.1, Json::Null));
                all.iter_mut().for_each(|x| x.1.strip_nulls());
            }
            _ => {}
        }
    }

    fn set_member(all: &mut Vec<(String, Json)>, name: &str, v: Json) {
        match all.binary_search_by(|x| before(&x.0, name)) {
            Ok(i) => all[i].1 = v,
            Err(i) => all.insert(i, (name.to_owned(), v)),
        }
    }

    /// Put `new` at a path. `create`: also where there was nothing; `insert`: beside what is there, behind it if `Some(true)`.
    fn set(&mut self, path: &[Str], new: &Json, create: bool, insert: Option<bool>) -> Res<()> {
        let Some((key, rest)) = path.split_first() else { return Ok(()) };
        let key = key.as_str();
        match self {
            Json::Object(all) => {
                let there = all.iter_mut().find(|x| x.0 == key);
                if !rest.is_empty() {
                    return there.map_or(Ok(()), |x| x.1.set(rest, new, create, insert));
                }
                match there {
                    Some(_) if insert.is_some() => {
                        fail!("22023", "cannot replace existing key");
                    }
                    Some(x) => x.1 = new.clone(),
                    None if create => Json::set_member(all, key, new.clone()),
                    None => {}
                }
            }
            Json::Array(all) => {
                let Some(n) = parse_i64(key.as_bytes()) else {
                    fail!("22P02", "path element is not an integer: \"{key}\"");
                };
                let len = all.len() as i64;
                let at = if n < 0 { n + len } else { n };
                let there = usize::try_from(at).ok().filter(|i| *i < all.len());
                if !rest.is_empty() {
                    return there.map_or(Ok(()), |i| all[i].set(rest, new, create, insert));
                }
                match (there, insert) {
                    (Some(i), None) => all[i] = new.clone(),
                    (Some(i), Some(after)) => all.insert(i + usize::from(after), new.clone()),
                    // In front of the first one, or behind the last one.
                    (None, _) if create || insert.is_some() => {
                        if at < 0 {
                            all.insert(0, new.clone())
                        } else {
                            all.push(new.clone())
                        }
                    }
                    (None, _) => {}
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn remove(&mut self, path: &[Str]) -> Res<()> {
        let Some((key, rest)) = path.split_first() else { return Ok(()) };
        let key = key.as_str();
        match self {
            Json::Object(all) => {
                if rest.is_empty() {
                    all.retain(|x| x.0 != key);
                } else if let Some(x) = all.iter_mut().find(|x| x.0 == key) {
                    x.1.remove(rest)?;
                }
            }
            Json::Array(all) => {
                if parse_i64(key.as_bytes()).is_none() {
                    fail!("22P02", "path element is not an integer: \"{key}\"");
                }
                if let Some(i) = place(key, all.len()) {
                    if rest.is_empty() {
                        all.remove(i);
                    } else {
                        all[i].remove(rest)?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// The elements of an array, or an error that names the function.
    pub fn elements(self, name: &str) -> Res<Vec<Json>> {
        match self {
            Json::Array(all) => Ok(all),
            Json::Object(_) => fail!("22023", "cannot call {name} on a non-array"),
            _ => fail!("22023", "cannot call {name} on a scalar"),
        }
    }

    pub fn members(self, name: &str) -> Res<Vec<(String, Json)>> {
        match self {
            Json::Object(all) => Ok(all),
            Json::Array(_) => fail!("22023", "cannot call {name} on an array"),
            _ => fail!("22023", "cannot call {name} on a scalar"),
        }
    }

    /// What `->>` makes of it.
    pub fn as_value(&self) -> Value {
        match self {
            Json::Null => Value::Null,
            Json::Str(s) => Value::text(s.as_str()),
            x => Value::text(x.to_text()),
        }
    }
}

/// Position of an element, counted from the end if negative.
fn place(key: &str, len: usize) -> Option<usize> {
    let n = parse_i64(key.as_bytes())?;
    usize::try_from(if n < 0 { n + len as i64 } else { n }).ok().filter(|i| *i < len)
}

fn texts(v: &Value) -> Res<Vec<Option<Str>>> {
    let raw = v.to_str();
    array_elems(raw.as_str()).ok_or_else(|| pg_err("22P02", format!("malformed array literal: \"{raw}\"")))
}

/// Append a value of the type `oid` as JSON.
pub fn push_json(out: &mut Vec<u8>, v: &Value, oid: u32) -> Res<()> {
    let quoted = |out: &mut Vec<u8>, s: &str| push_string(out, s);
    match v {
        Value::Null => out.extend_from_slice(b"null"),
        Value::Bool(b) => out.extend_from_slice(if *b { b"true" } else { b"false" }),
        Value::Int(_) => v.push_text(out),
        Value::Num(s) if s.as_bytes().first().is_some_and(|c| c.is_ascii_digit() || *c == b'-' && s.len() > 1) => {
            if s.as_str().ends_with("nfinity") { quoted(out, s.as_str()) } else { v.push_text(out) }
        }
        Value::Float(f) if f.is_finite() => v.push_text(out),
        Value::Ts(_) | Value::TsTz(_) => {
            // `2024-01-01T10:00:00+00:00`
            let mut s = v.to_text().replacen(' ', "T", 1);
            if matches!(v, Value::TsTz(us) if crate::zone::offset_at(*us) % 3600 == 0) && !s.ends_with("infinity") {
                // The distance to UTC always has its minutes, in front of a `BC`.
                let end = s.strip_suffix(" BC").map_or(s.len(), str::len);
                s.insert_str(end, ":00");
            }
            quoted(out, &s);
        }
        Value::Text(s) => match (oid, array_elem_oid(oid)) {
            (114 | 3802, _) => out.extend_from_slice(s.as_bytes()),
            (_, 0) => quoted(out, s.as_str()),
            (_, elem) => {
                let Some(all) = array_elems(s.as_str()) else {
                    // Several dimensions: the braces become brackets.
                    return push_nested(out, s.as_str(), elem);
                };
                out.push(b'[');
                for (i, x) in all.into_iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    push_element(out, x, elem)?;
                }
                out.push(b']');
            }
        },
        v => quoted(out, &v.to_text()),
    }
    Ok(())
}

fn push_element(out: &mut Vec<u8>, x: Option<Str>, elem: u32) -> Res<()> {
    let Some(x) = x else {
        out.extend_from_slice(b"null");
        return Ok(());
    };
    let v = match crate::schema::TypeId::from_oid(elem) {
        crate::schema::TypeId::Text => Value::Text(x),
        ty => crate::value::coerce(Value::Text(x), ty)?,
    };
    push_json(out, &v, elem)
}

/// `{{1,2},{3,4}}` -> `[[1,2],[3,4]]`
fn push_nested(out: &mut Vec<u8>, raw: &str, elem: u32) -> Res<()> {
    let inner = raw.trim_ascii();
    let Some(inner) = inner.strip_prefix('{').and_then(|s| s.strip_suffix('}')) else {
        fail!("22P02", "malformed array literal: \"{raw}\"");
    };
    let (mut depth, mut quoted, mut escaped, mut from) = (0, false, false, 0);
    let mut parts = Vec::new();
    for (i, c) in inner.bytes().enumerate() {
        match c {
            _ if escaped => escaped = false,
            b'\\' => escaped = true,
            b'"' => quoted = !quoted,
            b'{' if !quoted => depth += 1,
            b'}' if !quoted => depth -= 1,
            b',' if !quoted && depth == 0 => {
                parts.push(&inner[from..i]);
                from = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&inner[from..]);
    out.push(b'[');
    for (i, p) in parts.into_iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        push_json(out, &Value::text(p), crate::schema::array_oid(elem))?;
    }
    out.push(b']');
    Ok(())
}

fn text_of(out: Vec<u8>) -> Value {
    Value::Text(Str::from_stored(&out))
}

/// A row as JSON: `v` has the names, the types, and then the values.
fn row_json(v: &[Value]) -> Res<Value> {
    let (names, types) = (texts(&v[0])?, texts(&v[1])?);
    let mut out = vec![b'{'];
    for (i, x) in v[2..].iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        push_string(&mut out, names.get(i).and_then(Option::as_ref).map_or("", Str::as_str));
        out.push(b':');
        let oid = types.get(i).and_then(Option::as_ref).and_then(|t| t.as_str().parse().ok()).unwrap_or(25);
        push_json(&mut out, x, oid)?;
    }
    out.push(b'}');
    Ok(text_of(out))
}

/// The document as `json` or, if `name` begins like that, as `jsonb`.
fn result(name: &str, text: Vec<u8>) -> Res<Value> {
    if name.starts_with("jsonb") || name == "to_jsonb" {
        let text = String::from_utf8_lossy(&text);
        return Ok(Value::text(json::canon(&text)?));
    }
    Ok(text_of(text))
}

/// Call a function about JSON; `None` if it is none.
/// A `json` value without the members that are null. The rest stays in its order and gets no spaces.
fn strip_raw(raw: &str, out: &mut Vec<u8>) -> Res<()> {
    let mut all: Vec<(Option<String>, &str)> = Vec::new();
    let shape = json::parts(raw, &mut |name, x| all.push((name.map(str::to_owned), x)))?;
    let (open, close) = match shape {
        json::Shape::Scalar => {
            out.extend_from_slice(raw.trim_ascii().as_bytes());
            return Ok(());
        }
        json::Shape::Object => (b'{', b'}'),
        json::Shape::Array => (b'[', b']'),
    };
    out.push(open);
    let mut first = true;
    for (name, x) in all.iter().filter(|(name, x)| name.is_none() || *x != "null") {
        if !std::mem::take(&mut first) {
            out.push(b',');
        }
        if let Some(name) = name {
            push_string(out, name);
            out.push(b':');
        }
        strip_raw(x, out)?;
    }
    out.push(close);
    Ok(())
}

pub fn call(func: Func, name: &str, v: &[Value]) -> Res<Option<Value>> {
    let doc = |i: usize| Json::parse(v[i].to_str().as_str());
    let path = |i: usize| -> Res<Vec<Str>> {
        // Names one by one, or as an array.
        if matches!(func, Func::JsonPath | Func::JsonPathText)
            && (v.len() != 2 || !v[1].to_str().as_str().starts_with('{'))
        {
            return Ok(v[i..].iter().map(Value::to_str).collect());
        }
        Ok(texts(&v[i])?.into_iter().flatten().collect())
    };
    let done = |j: &Json| Value::text(j.to_text());
    Ok(Some(match func {
        Func::ToJson if v.len() >= 2 && name == "row" => row_json(v)?,
        Func::ToJson => {
            let oid = v.get(1).and_then(Value::as_i64).unwrap_or(25) as u32;
            if name == "key" {
                if v[0].is_null() {
                    fail!("22004", "null value not allowed for object key");
                }
                let mut out = Vec::new();
                push_string(&mut out, v[0].to_str().as_str());
                return Ok(Some(text_of(out)));
            }
            let mut out = Vec::new();
            push_json(&mut out, &v[0], oid)?;
            text_of(out)
        }
        // Their arguments are JSON already.
        Func::JsonValue => match &v[0] {
            Value::Null => Value::Null,
            x if x.to_str().as_str() == "null" => Value::Null,
            x => result(name, x.to_str().as_bytes().to_vec())?,
        },
        Func::JsonBuildArray => {
            let mut out = vec![b'['];
            for (i, x) in v.iter().enumerate() {
                if i > 0 {
                    out.extend_from_slice(b", ");
                }
                out.extend_from_slice(x.to_str().as_bytes());
            }
            out.push(b']');
            result(name, out)?
        }
        Func::JsonBuildObject => {
            if v.len() % 2 != 0 {
                fail!("22023", "argument list must have even number of elements");
            }
            let mut out = vec![b'{'];
            for (i, pair) in v.chunks(2).enumerate() {
                if i > 0 {
                    out.extend_from_slice(b", ");
                }
                out.extend_from_slice(pair[0].to_str().as_bytes());
                out.extend_from_slice(b" : ");
                out.extend_from_slice(pair[1].to_str().as_bytes());
            }
            out.push(b'}');
            result(name, out)?
        }
        Func::JsonObject => {
            let keys = texts(&v[0])?;
            let pairs: Vec<(Option<Str>, Option<Str>)> = match v.get(1) {
                Some(vals) => {
                    let vals = texts(vals)?;
                    if vals.len() != keys.len() {
                        fail!("2202E", "mismatched array dimensions");
                    }
                    keys.into_iter().zip(vals).collect()
                }
                None if keys.len() % 2 != 0 => fail!("2202E", "array must have even number of elements"),
                None => keys.chunks(2).map(|c| (c[0].clone(), c[1].clone())).collect(),
            };
            let mut out = vec![b'{'];
            for (i, (k, x)) in pairs.into_iter().enumerate() {
                let Some(k) = k else { fail!("22004", "null value not allowed for object key") };
                if i > 0 {
                    out.extend_from_slice(b", ");
                }
                push_string(&mut out, k.as_str());
                out.extend_from_slice(b" : ");
                match x {
                    Some(x) => push_string(&mut out, x.as_str()),
                    None => out.extend_from_slice(b"null"),
                }
            }
            out.push(b'}');
            result(name, out)?
        }
        Func::JsonPath | Func::JsonPathText => {
            let d = doc(0)?;
            let mut at = Some(&d);
            for p in path(1)? {
                at = at.and_then(|x| x.step(p.as_str()));
            }
            match at {
                None => Value::Null,
                Some(x) if func == Func::JsonPathText => x.as_value(),
                Some(x) => done(x),
            }
        }
        Func::JsonHasKey | Func::JsonHasAny | Func::JsonHasAll => {
            let d = doc(0)?;
            let has = |k: &str| match &d {
                Json::Object(all) => all.iter().any(|x| x.0 == k),
                Json::Array(all) => all.iter().any(|x| matches!(x, Json::Str(s) if s == k)),
                Json::Str(s) => s == k,
                _ => false,
            };
            Value::Bool(match func {
                Func::JsonHasKey => has(v[1].to_str().as_str()),
                Func::JsonHasAny => texts(&v[1])?.iter().flatten().any(|k| has(k.as_str())),
                _ => texts(&v[1])?.iter().flatten().all(|k| has(k.as_str())),
            })
        }
        Func::JsonContains => Value::Bool(doc(0)?.contains(&doc(1)?, true)),
        Func::JsonCat => match (doc(0)?, doc(1)?) {
            (Json::Object(mut a), Json::Object(b)) => {
                b.into_iter().for_each(|(k, x)| Json::set_member(&mut a, &k, x));
                done(&Json::Object(a))
            }
            (a, b) => {
                let list = |x: Json| if let Json::Array(all) = x { all } else { vec![x] };
                let mut all = list(a);
                all.extend(list(b));
                done(&Json::Array(all))
            }
        },
        Func::JsonRemove => {
            let mut d = doc(0)?;
            let many = v.get(2).and_then(Value::as_bool) == Some(true);
            match (&mut d, &v[1]) {
                (Json::Object(_) | Json::Array(_), _) => {}
                _ => fail!("22023", "cannot delete from scalar"),
            }
            match (&mut d, &v[1]) {
                (Json::Object(_), Value::Int(_)) => {
                    fail!("22023", "cannot delete from object using integer index")
                }
                (Json::Array(all), Value::Int(n)) => {
                    if let Some(i) = place(&n.to_string(), all.len()) {
                        all.remove(i);
                    }
                }
                (d, keys) => {
                    let keys: Vec<Str> =
                        if many { texts(keys)?.into_iter().flatten().collect() } else { vec![keys.to_str()] };
                    let hit = |k: &str| keys.iter().any(|x| x.as_str() == k);
                    match d {
                        Json::Object(all) => all.retain(|x| !hit(&x.0)),
                        Json::Array(all) => all.retain(|x| !matches!(x, Json::Str(s) if hit(s))),
                        _ => {}
                    }
                }
            }
            done(&d)
        }
        Func::JsonRemovePath => {
            let mut d = doc(0)?;
            if !matches!(d, Json::Object(_) | Json::Array(_)) {
                fail!("22023", "cannot delete path in scalar");
            }
            d.remove(&path(1)?)?;
            done(&d)
        }
        Func::JsonbSet | Func::JsonbInsert => {
            let mut d = doc(0)?;
            if !matches!(d, Json::Object(_) | Json::Array(_)) {
                fail!("22023", "cannot set path in scalar");
            }
            let flag = v.get(3).and_then(Value::as_bool);
            let insert = (func == Func::JsonbInsert).then(|| flag.unwrap_or(false));
            d.set(&path(1)?, &doc(2)?, insert.is_some() || flag.unwrap_or(true), insert)?;
            done(&d)
        }
        Func::JsonArrayLength => {
            Value::Int(doc(0)?.elements(&name.replace("array_length", "array length"))?.len() as i64)
        }
        Func::JsonStripNulls if name.starts_with("json_") => {
            let mut out = Vec::new();
            strip_raw(v[0].to_str().as_str(), &mut out)?;
            text_of(out)
        }
        Func::JsonStripNulls => {
            let mut d = doc(0)?;
            d.strip_nulls();
            done(&d)
        }
        Func::JsonbPretty => {
            let mut out = Vec::new();
            doc(0)?.pretty(0, &mut out);
            text_of(out)
        }
        _ => return Ok(None),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(func: Func, args: &[&str]) -> Result<String, &'static str> {
        let v: Vec<Value> = args.iter().map(|a| a.parse::<i64>().map_or(Value::text(*a), Value::Int)).collect();
        match call(func, "jsonb_x", &v) {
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
            (JsonPath, vec![r#"{"a":{"b":[1,{"c":2}]}}"#, "{a,b,1,c}"], "2"),
            (JsonPath, vec![r#"{"a":[1,2]}"#, "{a,-1}"], "2"),
            (JsonPathText, vec![r#"{"a":"x"}"#, "{a}"], "x"),
            (JsonPathText, vec![r#"{"a":null}"#, "{a}"], "NULL"),
            (JsonHasKey, vec![r#"["a","b"]"#, "b"], "t"),
            (JsonHasKey, vec![r#"{"a":1}"#, "b"], "f"),
            (JsonHasAny, vec![r#"{"a":1}"#, "{b,a}"], "t"),
            (JsonHasAll, vec![r#"{"a":1}"#, "{b,a}"], "f"),
            (JsonContains, vec![r#"{"a":1,"b":{"c":[1,2,3]}}"#, r#"{"b":{"c":[3,1]}}"#], "t"),
            (JsonContains, vec![r#"[1,2,3]"#, "3"], "t"),
            (JsonContains, vec![r#"{"a":1.0}"#, r#"{"a":1}"#], "t"),
            (JsonContains, vec![r#"[[1,2]]"#, "[1]"], "f"),
            (JsonCat, vec![r#"{"a":1,"b":2}"#, r#"{"b":3,"c":4}"#], r#"{"a": 1, "b": 3, "c": 4}"#),
            (JsonCat, vec!["[1]", "2"], "[1, 2]"),
            (JsonRemove, vec![r#"{"a":1,"b":2}"#, "a"], r#"{"b": 2}"#),
            (JsonRemove, vec!["[1,2,3]", "-1"], "[1, 2]"),
            (JsonRemovePath, vec![r#"{"a":{"b":1,"c":2}}"#, "{a,b}"], r#"{"a": {"c": 2}}"#),
            (JsonbSet, vec![r#"{"a":1}"#, "{b}", "[2]"], r#"{"a": 1, "b": [2]}"#),
            (JsonbSet, vec![r#"{"a":[1,2]}"#, "{a,0}", "9"], r#"{"a": [9, 2]}"#),
            (JsonbInsert, vec!["[1,2]", "{1}", "9"], "[1, 9, 2]"),
            (JsonArrayLength, vec!["[1,2,[3]]"], "3"),
            (JsonStripNulls, vec![r#"{"a":null,"b":[null,{"c":null}]}"#], r#"{"b": [null, {}]}"#),
            (JsonObject, vec!["{a,1,b,NULL}"], r#"{"a": "1", "b": null}"#),
            (JsonbPretty, vec![r#"{"a":[1,{}]}"#], "{\n    \"a\": [\n        1,\n        {\n        }\n    ]\n}"),
        ] {
            assert_eq!(f(func, &args).as_deref(), Ok(want), "{func:?} {args:?}");
        }
        assert_eq!(f(JsonArrayLength, &["{}"]), Err("22023"));
        assert_eq!(f(JsonbInsert, &[r#"{"a":1}"#, "{a}", "2"]), Err("22023"));
    }

    #[test]
    fn values_as_json() {
        let show = |v: Value, oid| {
            let mut out = Vec::new();
            push_json(&mut out, &v, oid).unwrap();
            String::from_utf8(out).unwrap()
        };
        assert_eq!(show(Value::text("a\"b"), 25), r#""a\"b""#);
        assert_eq!(show(Value::text(r#"{"x": 1}"#), 3802), r#"{"x": 1}"#);
        assert_eq!(show(Value::text("{1,NULL,3}"), 1007), "[1,null,3]");
        assert_eq!(show(Value::text("{a,\"b c\"}"), 1009), r#"["a","b c"]"#);
        assert_eq!(show(Value::text("{{1,2},{3,4}}"), 1007), "[[1,2],[3,4]]");
        assert_eq!(show(Value::TsTz(0), 1184), r#""1970-01-01T00:00:00+00:00""#);
        assert_eq!(show(Value::Num("1.50".into()), 1700), "1.50");
        assert_eq!(show(Value::Float(f64::NAN), 701), r#""NaN""#);
    }
}
