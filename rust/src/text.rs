//! Text values. Most texts in a database are short: up to [`HERE`] bytes are stored in the value itself, longer
//! ones are shared on the heap, so that copying a row does not copy its texts.

use std::borrow::Borrow;
use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

/// Longest text that needs no memory of its own.
const HERE: usize = 22;

/// UTF-8 text, 24 bytes large. Compares and sorts by bytes, like the collation `C`.
#[derive(Clone)]
pub struct Str(Repr);

#[derive(Clone)]
enum Repr {
    Here { len: u8, buf: [u8; HERE] },
    Heap(Arc<[u8]>),
}

impl Str {
    /// The empty text.
    pub const EMPTY: Str = Str(Repr::Here { len: 0, buf: [0; HERE] });

    /// Text from bytes that came out of a [`Str`], such as those a column stores. They are not checked again here;
    /// [`Str::as_str`] does, so wrong bytes could show up as an empty text, but never as undefined behaviour.
    #[inline]
    pub fn from_stored(b: &[u8]) -> Str {
        if b.len() <= HERE {
            let mut buf = [0; HERE];
            buf[..b.len()].copy_from_slice(b);
            Str(Repr::Here { len: b.len() as u8, buf })
        } else {
            Str(Repr::Heap(Arc::from(b)))
        }
    }

    /// Text from bytes of unknown origin; `None` unless they are UTF-8.
    pub fn from_utf8(b: &[u8]) -> Option<Str> {
        std::str::from_utf8(b).ok().map(Str::from)
    }

    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        match &self.0 {
            Repr::Here { len, buf } => &buf[..usize::from(*len).min(HERE)],
            Repr::Heap(b) => b,
        }
    }

    /// The text. Work on [`Str::as_bytes`] where possible: this checks the encoding.
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(self.as_bytes()).unwrap_or_default()
    }

    /// Length in bytes.
    #[inline]
    pub fn len(&self) -> usize {
        self.as_bytes().len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Default for Str {
    fn default() -> Self {
        Str::EMPTY
    }
}

impl From<&str> for Str {
    #[inline]
    fn from(s: &str) -> Self {
        Str::from_stored(s.as_bytes())
    }
}

impl From<String> for Str {
    fn from(s: String) -> Self {
        Str::from_stored(s.as_bytes())
    }
}

impl From<&String> for Str {
    fn from(s: &String) -> Self {
        Str::from_stored(s.as_bytes())
    }
}

impl PartialEq for Str {
    #[inline]
    fn eq(&self, other: &Str) -> bool {
        self.as_bytes() == other.as_bytes()
    }
}

impl Eq for Str {}

impl PartialOrd for Str {
    fn partial_cmp(&self, other: &Str) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Str {
    #[inline]
    fn cmp(&self, other: &Str) -> Ordering {
        self.as_bytes().cmp(other.as_bytes())
    }
}

impl Hash for Str {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_bytes().hash(state);
    }
}

/// Maps with `Str` keys can be searched with bytes.
impl Borrow<[u8]> for Str {
    fn borrow(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl fmt::Debug for Str {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl fmt::Display for Str {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `s` in lower case, one character for one: `İ` becomes `i`, as the C library of PostgreSQL does it.
pub fn lower(s: &str) -> String {
    s.chars().map(lower_char).collect()
}

/// `s` in upper case, one character for one: `ß` stays `ß`.
pub fn upper(s: &str) -> String {
    s.chars().map(upper_char).collect()
}

pub fn lower_char(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_lowercase();
    }
    // `İ` is the only character with more than one in lower case.
    c.to_lowercase().next().unwrap_or(c)
}

fn upper_char(c: char) -> char {
    if c.is_ascii() {
        return c.to_ascii_uppercase();
    }
    let mut up = c.to_uppercase();
    match (up.next(), up.next()) {
        (Some(u), None) => u,
        // Greek letters with iota below have a form of their own, other characters stay as they are.
        _ => match c {
            '\u{1F80}'..='\u{1F87}' | '\u{1F90}'..='\u{1F97}' | '\u{1FA0}'..='\u{1FA7}' => {
                char::from_u32(c as u32 + 8).unwrap_or(c)
            }
            '\u{1FB3}' | '\u{1FC3}' | '\u{1FF3}' => char::from_u32(c as u32 + 9).unwrap_or(c),
            _ => c,
        },
    }
}
