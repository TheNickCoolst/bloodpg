//! SQL text into tokens, and into templates for finding the plan of a statement again.

use crate::error::{Res, pg_err};
use crate::fail;
use crate::text::Str;
use crate::value::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tok {
    Ident,
    QuotedIdent,
    Int,
    /// A number with a fraction or an exponent, or too large for 64 bits.
    Num,
    Str,
    /// `E'..'`
    EscStr,
    Param,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Comma,
    Dot,
    Semi,
    Star,
    Plus,
    Minus,
    Slash,
    Percent,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    ColonColon,
    Concat,
    /// `->` and `->>`
    Arrow,
    ArrowText,
    /// `#>` and `#>>`
    PathArrow,
    PathArrowText,
    /// `#-`
    PathMinus,
    /// `?`, `?|` and `?&`
    HasKey,
    HasAny,
    HasAll,
    /// `@>` and `<@`
    Contains,
    ContainedBy,
    /// `&&`
    Overlaps,
    /// `^`, `&`, `|`, `#`, `<<` and `>>`
    Caret,
    And,
    Pipe,
    Hash,
    ShiftLeft,
    ShiftRight,
    /// `~~`, `~~*`, `!~~` and `!~~*`: LIKE as an operator
    Like,
    LikeStar,
    NotLike,
    NotLikeStar,
    /// `^@`
    StartsWith,
    /// `|/`, `||/` and `@`
    Root,
    CubeRoot,
    At,
    /// `:=` and `=>`
    Assign,
    Colon,
    Tilde,
    TildeStar,
    NotTilde,
    NotTildeStar,
    Eof,
}

/// A token. For texts and quoted names the range is what stands between the quotes.
#[derive(Clone, Copy, Debug)]
pub struct Token {
    pub kind: Tok,
    pub start: usize,
    pub end: usize,
    /// Value of an integer or number of a parameter.
    pub num: i64,
}

#[inline]
fn is_ident_start(c: u8) -> bool {
    KINDS[c as usize] & 1 != 0
}

#[inline]
fn is_ident(c: u8) -> bool {
    KINDS[c as usize] & 2 != 0
}

/// Bit 0: a name can begin with this character. Bit 1: it can go on with it.
static KINDS: [u8; 256] = {
    let (mut all, mut i) = ([0; 256], 0);
    while i < 256 {
        let c = i as u8;
        if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 {
            all[i] = 3;
        } else if c.is_ascii_digit() || c == b'$' {
            all[i] = 2;
        }
        i += 1;
    }
    all
};

#[inline]
fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0c)
}

/// What no operator begins with.
const PUNCTUATION: [(u8, Tok); 7] = [
    (b',', Tok::Comma),
    (b'(', Tok::LParen),
    (b')', Tok::RParen),
    (b'.', Tok::Dot),
    (b';', Tok::Semi),
    (b'[', Tok::LBracket),
    (b']', Tok::RBracket),
];

/// What operators of several characters are made of.
const SYMBOL: &[u8] = b"<>=!~*|&-#?^@:/+%";

/// What a character means most of the time, if none of these follows.
#[inline]
fn simple(c: u8) -> Option<Tok> {
    Some(match c {
        b',' => Tok::Comma,
        b'.' => Tok::Dot,
        b'(' => Tok::LParen,
        b')' => Tok::RParen,
        b'=' => Tok::Eq,
        b'*' => Tok::Star,
        b'<' => Tok::Lt,
        b'>' => Tok::Gt,
        b'+' => Tok::Plus,
        b'-' => Tok::Minus,
        _ => return None,
    })
}

/// Operators, longer ones first.
const SYMBOLS: &[(&[u8], Tok)] = &[
    (b"!~~*", Tok::NotLikeStar),
    (b"->>", Tok::ArrowText),
    (b"#>>", Tok::PathArrowText),
    (b"!~~", Tok::NotLike),
    (b"~~*", Tok::LikeStar),
    (b"!~*", Tok::NotTildeStar),
    (b"||/", Tok::CubeRoot),
    (b"#>", Tok::PathArrow),
    (b"#-", Tok::PathMinus),
    (b"?|", Tok::HasAny),
    (b"?&", Tok::HasAll),
    (b"&&", Tok::Overlaps),
    (b"<<", Tok::ShiftLeft),
    (b">>", Tok::ShiftRight),
    (b"~~", Tok::Like),
    (b"^@", Tok::StartsWith),
    (b"|/", Tok::Root),
    (b":=", Tok::Assign),
    (b"=>", Tok::Assign),
    (b"->", Tok::Arrow),
    (b"@>", Tok::Contains),
    (b"<@", Tok::ContainedBy),
    (b"<=", Tok::Le),
    (b"<>", Tok::Ne),
    (b">=", Tok::Ge),
    (b"!=", Tok::Ne),
    (b"!~", Tok::NotTilde),
    (b"~*", Tok::TildeStar),
    (b"::", Tok::ColonColon),
    (b"||", Tok::Concat),
    (b"*", Tok::Star),
    (b"+", Tok::Plus),
    (b"-", Tok::Minus),
    (b"/", Tok::Slash),
    (b"%", Tok::Percent),
    (b"=", Tok::Eq),
    (b"<", Tok::Lt),
    (b">", Tok::Gt),
    (b"~", Tok::Tilde),
    (b"?", Tok::HasKey),
    (b"^", Tok::Caret),
    (b"&", Tok::And),
    (b"|", Tok::Pipe),
    (b"#", Tok::Hash),
    (b"@", Tok::At),
    (b":", Tok::Colon),
];

/// Position of the closing quote of something that begins at `from`. Two quotes stand for one, and with `escapes`
/// a backslash takes the next character along.
fn closing(src: &[u8], from: usize, quote: u8, escapes: bool) -> Option<usize> {
    let mut i = from;
    loop {
        match src.get(i)? {
            b'\\' if escapes => i += 2,
            c if *c == quote && src.get(i + 1) == Some(&quote) => i += 2,
            c if *c == quote => return Some(i),
            _ => i += 1,
        }
    }
}

/// Position behind a comment that begins at `i`, `None` if there is none.
fn comment(src: &[u8], i: usize) -> Res<Option<usize>> {
    if src[i..].starts_with(b"--") {
        return Ok(Some(src[i..].iter().position(|c| *c == b'\n').map_or(src.len(), |n| i + n)));
    }
    if !src[i..].starts_with(b"/*") {
        return Ok(None);
    }
    let (mut depth, mut at) = (1, i + 2);
    while depth > 0 {
        match src.get(at..at + 2) {
            Some(b"/*") => (depth, at) = (depth + 1, at + 2),
            Some(b"*/") => (depth, at) = (depth - 1, at + 2),
            Some(_) => at += 1,
            None => fail!("42601", "unterminated /* comment"),
        }
    }
    Ok(Some(at))
}

fn digits(src: &[u8], from: usize) -> usize {
    from + src[from..].iter().take_while(|c| c.is_ascii_digit()).count()
}

/// `0x1F`, `0o17`, `0b101` and `1_000`: integers in another form. `None` if it is none of these.
fn other_integer(src: &[u8], i: usize) -> Option<(usize, i64)> {
    let radix = match (src[i], src.get(i + 1)) {
        (b'0', Some(b'x' | b'X')) => 16,
        (b'0', Some(b'o' | b'O')) => 8,
        (b'0', Some(b'b' | b'B')) => 2,
        _ if src.get(digits(src, i)) != Some(&b'_') => return None,
        _ => 10,
    };
    let from = if radix == 10 { i } else { i + 2 };
    let end = from + src[from..].iter().take_while(|c| is_ident(**c)).count();
    let word = std::str::from_utf8(&src[from..end]).ok()?;
    // An underscore has a digit on both sides; one may follow the prefix.
    let fine = !word.ends_with('_') && !word.contains("__") && (radix != 10 || word.contains('_'));
    let num = i64::from_str_radix(&word.replace('_', ""), radix).ok()?;
    (fine && !matches!(src.get(end), Some(b'.'))).then_some((end, num))
}

fn number(src: &[u8], i: usize) -> Token {
    if let Some((end, num)) = other_integer(src, i) {
        return Token { kind: Tok::Int, start: i, end, num };
    }
    let mut end = digits(src, i);
    let mut kind = Tok::Int;
    if src.get(end) == Some(&b'.') && src.get(end + 1) != Some(&b'.') {
        kind = Tok::Num;
        end = digits(src, end + 1);
    }
    if matches!(src.get(end), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(src.get(end + 1), Some(b'+' | b'-')));
        if src.get(end + 1 + sign).is_some_and(u8::is_ascii_digit) {
            kind = Tok::Num;
            end = digits(src, end + 1 + sign);
        }
    }
    // What sticks to a number makes it invalid, instead of becoming a name of its own.
    while src.get(end).is_some_and(|c| is_ident(*c)) {
        kind = Tok::Num;
        end += 1;
    }
    let num = if kind == Tok::Int { crate::bytes::parse_i64(&src[i..end]) } else { None };
    Token { kind: if num.is_some() { Tok::Int } else { Tok::Num }, start: i, end, num: num.unwrap_or(0) }
}

/// The tokens of `src`, with [`Tok::Eof`] at the end.
pub fn lex(src: &[u8]) -> Res<Vec<Token>> {
    let mut out: Vec<Token> = Vec::with_capacity(src.len() / 4 + 4);
    let mut i = 0;
    while let Some(&c) = src.get(i) {
        if is_space(c) {
            i += 1;
            continue;
        }
        if let Some(end) = comment(src, i)? {
            i = end;
            continue;
        }
        let mut push = |kind, start, end, num| out.push(Token { kind, start, end, num });
        if matches!(c, b'e' | b'E') && src.get(i + 1) == Some(&b'\'') {
            let end = closing(src, i + 2, b'\'', true).ok_or_else(|| pg_err("42601", "unterminated quoted string"))?;
            push(Tok::EscStr, i + 2, end, 0);
            i = end + 1;
        } else if is_ident_start(c) {
            let end = i + src[i..].iter().take_while(|c| is_ident(**c)).count();
            push(Tok::Ident, i, end, 0);
            i = end;
        } else if c == b'"' {
            let end =
                closing(src, i + 1, b'"', false).ok_or_else(|| pg_err("42601", "unterminated quoted identifier"))?;
            push(Tok::QuotedIdent, i + 1, end, 0);
            i = end + 1;
        } else if c == b'\'' {
            let end = closing(src, i + 1, b'\'', false).ok_or_else(|| pg_err("42601", "unterminated quoted string"))?;
            push(Tok::Str, i + 1, end, 0);
            i = end + 1;
        } else if c.is_ascii_digit()
            || c == b'.'
                && src.get(i + 1).is_some_and(u8::is_ascii_digit)
                && !after_name(src, i)
                && !src[..i].ends_with(b".")
        {
            let t = number(src, i);
            i = t.end;
            out.push(t);
        } else if c == b'$' && src.get(i + 1).is_some_and(u8::is_ascii_digit) {
            let end = digits(src, i + 1);
            let n = crate::bytes::parse_i64(&src[i + 1..end]).filter(|n| *n <= 65535);
            let n = n.ok_or_else(|| pg_err("42601", "parameter number too large"))?;
            push(Tok::Param, i, end, n);
            i = end;
        } else if c == b'$'
            && let Some((from, to, behind)) = dollar_quoted(src, i)?
        {
            push(Tok::Str, from, to, -1);
            i = behind;
        } else if let Some(kind) = simple(c).filter(|_| !src.get(i + 1).is_some_and(|n| SYMBOL.contains(n))) {
            push(kind, i, i + 1, 0);
            i += 1;
        } else if let Some((_, kind)) = PUNCTUATION.iter().find(|p| p.0 == c) {
            push(*kind, i, i + 1, 0);
            i += 1;
        } else {
            let Some((text, kind)) = SYMBOLS.iter().find(|s| src[i..].starts_with(s.0)) else {
                fail!("42601", "syntax error at or near \"{}\"", String::from_utf8_lossy(&src[i..i + 1]));
            };
            push(*kind, i, i + text.len(), 0);
            i += text.len();
        }
    }
    out.push(Token { kind: Tok::Eof, start: src.len(), end: src.len(), num: 0 });
    Ok(out)
}

/// Does `.` at `i` continue a name, as in `t.a`?
fn after_name(src: &[u8], i: usize) -> bool {
    i > 0 && (is_ident(src[i - 1]) || matches!(src[i - 1], b'"' | b')' | b']'))
}

/// `$tag$ .. $tag$`: beginning and end of the text, and where to go on.
fn dollar_quoted(src: &[u8], i: usize) -> Res<Option<(usize, usize, usize)>> {
    let tag = src[i + 1..].iter().take_while(|c| is_ident(**c) && **c != b'$').count() + 2;
    if src.get(i + tag - 1) != Some(&b'$') {
        return Ok(None);
    }
    let (mark, body) = (&src[i..i + tag], i + tag);
    match src[body..].windows(tag).position(|w| w == mark) {
        Some(n) => Ok(Some((body, body + n, body + n + tag))),
        None => Err(pg_err("42601", "unterminated dollar-quoted string")),
    }
}

fn utf8(raw: Vec<u8>) -> Res<Str> {
    String::from_utf8(raw).map(Str::from).map_err(|_| pg_err("22021", "invalid byte sequence for encoding \"UTF8\""))
}

/// The text of a literal, in which two quotes stand for one.
pub fn unescape(raw: &[u8]) -> Res<Str> {
    if !raw.contains(&b'\'') {
        return Str::from_utf8(raw).ok_or_else(|| pg_err("22021", "invalid byte sequence for encoding \"UTF8\""));
    }
    let mut out = Vec::with_capacity(raw.len());
    let mut skip = false;
    for c in raw {
        // The second quote of a pair.
        skip = *c == b'\'' && !skip;
        if *c != b'\'' || skip {
            out.push(*c);
        }
    }
    utf8(out)
}

/// The text of an `E'..'` literal with the escapes of C.
pub fn unescape_c(raw: &[u8]) -> Res<Str> {
    let mut out = Vec::with_capacity(raw.len());
    let mut rest = raw.iter().copied().peekable();
    while let Some(c) = rest.next() {
        if c == b'\'' {
            rest.next();
        }
        if c != b'\\' {
            out.push(c);
            continue;
        }
        let Some(e) = rest.next() else {
            out.push(c);
            break;
        };
        let mut number = |radix, most, first: u32| {
            let (mut v, mut n) = (first, 0);
            while n < most
                && let Some(d) = rest.peek().and_then(|c| (*c as char).to_digit(radix))
            {
                v = v.wrapping_mul(radix).wrapping_add(d);
                n += 1;
                rest.next();
            }
            (v, n)
        };
        match e {
            b'b' => out.push(8),
            b'f' => out.push(12),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'v' => out.push(0x0b),
            b'x' => match number(16, 2, 0) {
                (_, 0) => out.push(b'x'),
                (v, _) => out.push(v as u8),
            },
            b'u' | b'U' => {
                let want = if e == b'u' { 4 } else { 8 };
                let c = match number(16, want, 0) {
                    (v, n) if n == want && v != 0 => char::from_u32(v),
                    _ => None,
                };
                let Some(c) = c else { fail!("22025", "invalid Unicode escape") };
                out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
            }
            b'0'..=b'7' => out.push(number(8, 2, u32::from(e - b'0')).0 as u8),
            _ => out.push(e),
        }
    }
    utf8(out)
}

/// Where a literal was in a template.
const INT_MARK: u8 = 1;
const TEXT_MARK: u8 = 2;

/// Replace the literals of a statement by marks: statements that only differ in their literals have the same template.
/// Integers and texts have different marks, and their values go to `params`. False if the statement has something
/// that makes this unsafe, such as a comment or parameters.
pub fn template(src: &[u8], out: &mut Vec<u8>, params: &mut Vec<Value>) -> bool {
    out.clear();
    params.clear();
    let mut i = src.iter().take_while(|c| is_space(**c)).count();
    if !matches!(src.get(i), Some(b's' | b'S' | b'u' | b'U' | b'd' | b'D' | b'i' | b'I')) {
        return false;
    }
    // May a minus sign here belong to a number?
    let mut unary = true;
    while let Some(&c) = src.get(i) {
        let next = src.get(i + 1).copied().unwrap_or(0);
        if is_ident_start(c) {
            let end = i + src[i..].iter().take_while(|c| is_ident(**c)).count();
            // `E'..'` and the like change the meaning of the text.
            if src.get(end) == Some(&b'\'') || src[i..end].contains(&b'$') {
                return false;
            }
            out.extend(src[i..end].iter().map(u8::to_ascii_lowercase));
            i = end;
            unary = false;
            continue;
        }
        match c {
            b'$' | INT_MARK | TEXT_MARK => return false,
            b'-' if next == b'-' => return false,
            b'/' if next == b'*' => return false,
            b'"' => {
                let Some(end) = closing(src, i + 1, b'"', false) else { return false };
                out.extend_from_slice(&src[i..=end]);
                i = end + 1;
                unary = false;
            }
            b'\'' => {
                let Some(end) = closing(src, i + 1, b'\'', false) else { return false };
                let Ok(s) = unescape(&src[i + 1..end]) else { return false };
                params.push(Value::Text(s));
                out.push(TEXT_MARK);
                i = end + 1;
                unary = false;
            }
            b'-' if unary && !next.is_ascii_digit() => return false,
            b'0'..=b'9' | b'-' if c != b'-' || unary => {
                let end = digits(src, i + usize::from(c == b'-'));
                if matches!(src.get(end), Some(b'.' | b'e' | b'E')) {
                    return false;
                }
                let Some(n) = crate::bytes::parse_i64(&src[i..end]) else { return false };
                params.push(Value::Int(n));
                out.push(INT_MARK);
                i = end;
                unary = false;
            }
            b';' => {
                i += 1;
                if src[i..].iter().any(|c| !is_space(*c)) {
                    return false;
                }
                break;
            }
            _ if is_space(c) => {
                if out.last() != Some(&b' ') {
                    out.push(b' ');
                }
                i += 1;
            }
            _ => {
                unary = matches!(c, b'(' | b',' | b'=' | b'+' | b'-' | b'*' | b'/' | b'<' | b'>' | b'!' | b'%');
                out.push(c);
                i += 1;
            }
        }
    }
    if out.last() == Some(&b' ') {
        out.pop();
    }
    !out.is_empty()
}

/// A part of a statement, as far as its shape goes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    /// Comments as well.
    Space,
    Word,
    Constant,
    Param,
    /// The semicolon.
    End,
    Other,
}

/// Call `f` with the parts of a statement and where they begin and end. Nothing is an error here: what is not finished
/// goes on to the end.
fn parts(src: &[u8], mut f: impl FnMut(Part, usize, usize)) {
    let (mut i, mut unary) = (0, true);
    while let Some(&c) = src.get(i) {
        let next = src.get(i + 1).copied().unwrap_or(0);
        let (part, end) = if is_space(c) {
            (Part::Space, i + 1)
        } else if matches!(c, b'-' | b'/')
            && let Some(end) = comment(src, i).unwrap_or(Some(src.len()))
        {
            (Part::Space, end)
        } else if is_ident_start(c) {
            let end = i + src[i..].iter().take_while(|c| is_ident(**c)).count();
            if src.get(end) == Some(&b'\'') && end == i + 1 {
                // `E'..'`, `B'..'` and the like.
                let escapes = matches!(c, b'e' | b'E');
                (Part::Constant, closing(src, end + 1, b'\'', escapes).map_or(src.len(), |e| e + 1))
            } else {
                (Part::Word, end)
            }
        } else if c == b'"' {
            (Part::Other, closing(src, i + 1, b'"', false).map_or(src.len(), |e| e + 1))
        } else if c == b'\'' {
            (Part::Constant, closing(src, i + 1, b'\'', false).map_or(src.len(), |e| e + 1))
        } else if c.is_ascii_digit() || c == b'.' && next.is_ascii_digit() && !after_name(src, i) {
            (Part::Constant, number(src, i).end)
        } else if c == b'-' && unary && next.is_ascii_digit() {
            (Part::Constant, number(src, i + 1).end)
        } else if c == b'$' && next.is_ascii_digit() {
            (Part::Param, digits(src, i + 1))
        } else if c == b'$'
            && let Some((_, _, end)) = dollar_quoted(src, i).unwrap_or(Some((0, 0, src.len())))
        {
            (Part::Constant, end)
        } else {
            (if c == b';' { Part::End } else { Part::Other }, i + 1)
        };
        f(part, i, end);
        if part != Part::Space {
            unary = part == Part::Other
                && matches!(c, b'(' | b',' | b'=' | b'+' | b'-' | b'*' | b'/' | b'<' | b'>' | b'!' | b'%');
        }
        i = end;
    }
}

/// A number for a text, one byte after the other.
struct Fold(u64);

impl Fold {
    const BEGIN: Fold = Fold(0xcbf2_9ce4_8422_2325);

    #[inline]
    fn push(&mut self, b: u8) {
        self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
    }

    fn end(self) -> u64 {
        // 0 stands for no statement.
        crate::hash::hash_u64(self.0).max(1)
    }
}

/// The number of a statement, by what is left of it without its constants, parameters and comments.
pub fn shape_id(src: &[u8]) -> u64 {
    let (mut h, mut gap, mut first) = (Fold::BEGIN, false, true);
    parts(src, |part, from, to| {
        if matches!(part, Part::Space | Part::End) {
            gap = !first;
            return;
        }
        if std::mem::take(&mut gap) {
            h.push(b' ');
        }
        first = false;
        match part {
            Part::Word => src[from..to].iter().for_each(|b| h.push(b.to_ascii_lowercase())),
            Part::Constant | Part::Param => h.push(INT_MARK),
            _ => src[from..to].iter().for_each(|b| h.push(*b)),
        }
    });
    h.end()
}

/// The same for what [`template`] has made of it.
pub fn template_id(template: &[u8]) -> u64 {
    let mut h = Fold::BEGIN;
    template.iter().for_each(|b| h.push(if *b == TEXT_MARK { INT_MARK } else { *b }));
    h.end()
}

/// So much of a statement is kept for the statistics.
const SHAPE_SHOWN: usize = 4096;

/// A statement with `$1`, `$2` and so on in place of its constants, and without comments.
pub fn shape_text(src: &[u8]) -> String {
    let (mut n, mut gap) = (0, false);
    parts(src, |part, from, to| {
        if part == Part::Param {
            n = n.max(crate::bytes::parse_i64(&src[from + 1..to]).unwrap_or(0));
        }
    });
    let mut out = Vec::with_capacity(src.len().min(SHAPE_SHOWN));
    parts(src, |part, from, to| {
        if matches!(part, Part::Space | Part::End) {
            gap = !out.is_empty();
            return;
        }
        if out.len() > SHAPE_SHOWN {
            return;
        }
        if std::mem::take(&mut gap) {
            out.push(b' ');
        }
        if part == Part::Constant {
            n += 1;
            out.extend_from_slice(format!("${n}").as_bytes());
        } else {
            out.extend_from_slice(&src[from..to]);
        }
    });
    if out.len() > SHAPE_SHOWN {
        out.truncate(SHAPE_SHOWN);
        out.extend_from_slice(b"...");
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The statements of a message, without the semicolons between them and without those that are empty.
pub fn split(src: &[u8]) -> Vec<&[u8]> {
    // Mostly there is one of them, with a semicolon at its end or without.
    let whole = src.trim_ascii();
    let one = whole.strip_suffix(b";").unwrap_or(whole);
    if !one.contains(&b';') {
        let comment = [b"--", b"/*"].iter().any(|c| one.starts_with(*c));
        if !one.is_empty() && !comment {
            return vec![&src[..src.len() - src.trim_ascii_start().len() + one.len()]];
        }
    }
    let (mut out, mut from, mut empty) = (Vec::new(), 0, true);
    parts(src, |part, start, end| {
        if part == Part::End {
            if !std::mem::replace(&mut empty, true) {
                out.push(&src[from..start]);
            }
            from = end;
        } else if part != Part::Space {
            empty = false;
        }
    });
    if !empty {
        out.push(&src[from..]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shapes() {
        let text = |s: &str| shape_text(s.as_bytes());
        assert_eq!(text("  SELECT a,\n\t'x''y' FROM t -- all\nWHERE id=-5 ; "), "SELECT a, $1 FROM t WHERE id=$2");
        assert_eq!(text("select $2, 1.5, E'a\\'b', $$x;y$$, a-1"), "select $2, $3, $4, $5, a-$6");
        assert_eq!(text("select \"a 1\".b2 /* c */ + .5e3"), "select \"a 1\".b2 + $1");
        assert!(text(&"select a, ".repeat(1000)).len() < 5000);
        // Both ways to a number agree, and constants and parameters make no difference.
        let (mut t, mut p) = (Vec::new(), Vec::new());
        for s in [
            "SELECT a FROM t WHERE id = 5",
            "select  a\nfrom T where id = -7;",
            "update t set a = a + -3 where \"B\" = 'x''y' and c=1",
            "insert into t(a, b) values (1, 'x'), (-2, '')",
            "delete from t where a <= 5",
        ] {
            assert!(template(s.as_bytes(), &mut t, &mut p));
            assert_eq!(template_id(&t), shape_id(s.as_bytes()), "{s}");
        }
        let id = |s: &str| shape_id(s.as_bytes());
        assert_eq!(id("select a from t where id = $1"), id("SELECT a FROM t /* x */ WHERE id = 'abc' -- y"));
        assert_ne!(id("select a from t where id = $1"), id("select b from t where id = $1"));
        let all = split(b"begin; -- a;b\n select ';' ; ;commit");
        assert_eq!(all.len(), 3);
        assert_eq!(shape_text(all[1]), "select $1");
        assert!(split(b" ; -- x").is_empty());
        for broken in ["select 'a", "select /* a", "$$ a", "select \"a", "-", "$", "1e", "e'"] {
            shape_id(broken.as_bytes());
            shape_text(broken.as_bytes());
        }
    }

    fn kinds(s: &str) -> Vec<Tok> {
        lex(s.as_bytes()).unwrap().iter().map(|t| t.kind).collect()
    }

    #[test]
    fn tokens() {
        use Tok::*;
        assert_eq!(kinds("a.b->>'x' !~* $2 -- end"), [Ident, Dot, Ident, ArrowText, Str, NotTildeStar, Param, Eof]);
        assert_eq!(
            kinds("1 1.5 .5 1e3 2. 99999999999999999999 t.5"),
            [Int, Num, Num, Num, Num, Num, Ident, Dot, Int, Eof]
        );
        assert_eq!(kinds("/* a /* b */ c */ $tag$ it's $$ $tag$ <@ @>"), [Str, ContainedBy, Contains, Eof]);
        assert_eq!(kinds("\"a\"\"b\" E'\\'' ''''"), [QuotedIdent, EscStr, Str, Eof]);
        assert_eq!(kinds("größe"), [Ident, Eof]);
        for bad in ["'a", "\"a", "/* /* */", "$$a", "`", "E'\\'", "$99999"] {
            assert!(lex(bad.as_bytes()).is_err(), "{bad}");
        }
    }

    #[test]
    fn literals() {
        assert_eq!(unescape(b"it''s ''''").unwrap().as_str(), "it's ''");
        assert_eq!(unescape_c(b"a\\n\\x41\\101\\u00e4''\\'\\q").unwrap().as_str(), "a\nAAä''q");
        assert_eq!(unescape_c(b"\\U0001F600").unwrap().as_str(), "😀");
        assert!(unescape_c(b"\\u12").is_err() && unescape_c(b"\\xff").is_err() && unescape_c(b"\\ud800").is_err());
    }

    #[test]
    fn templates() {
        let (mut t, mut p) = (Vec::new(), Vec::new());
        let mut same = |a: &str, b: &str| {
            assert!(template(a.as_bytes(), &mut t, &mut p), "{a}");
            let first = t.clone();
            assert!(template(b.as_bytes(), &mut t, &mut p), "{b}");
            first == t
        };
        assert!(same("SELECT a FROM t WHERE id = 5", "select  a\nfrom T where id = -7;"));
        assert!(!same("select a from t where id = 5", "select a from t where id = '5'"));
        assert!(!same("select col1", "select col2"));
        assert!(same("update t set a = a + -3 where b = 'x''y'", "update t set a = a + 4 where b = ''"));
        for bad in [
            "begin",
            "select $1",
            "select 1.5",
            "select 1 -- x",
            "select (-a)",
            "select E'x'",
            "select 1; select 2",
            "select 99999999999999999999",
            "select 'a",
        ] {
            assert!(!template(bad.as_bytes(), &mut t, &mut p), "{bad}");
        }
        assert!(template(b"select 'it''s', -5", &mut t, &mut p));
        assert_eq!(format!("{p:?}"), "[Text(\"it's\"), Int(-5)]");
    }
}
