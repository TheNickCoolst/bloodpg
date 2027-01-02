//! Regular expressions for `~` and the `regexp_` functions: the syntax of POSIX with `\d \w \s`, without back
//! references.
//!
//! A pattern becomes a machine whose states are followed all at once, so that every pattern takes time in proportion
//! to the text. Sets of states that were seen before are remembered together with what each byte does to them.

use std::cell::RefCell;
use std::sync::Arc;

use crate::error::{Res, pg_err};
use crate::hash::Map;
use crate::text::lower;

/// Largest number of repetitions and of states.
const MOST_TIMES: u32 = 1000;
const MOST_STATES: usize = 50_000;
/// Remembered sets of states; with more the memory starts afresh.
const MOST_SETS: usize = 2000;

/// Does a character belong to a class?
type Class = fn(u32) -> bool;

/// Characters that a step accepts.
#[derive(Clone, Debug, Default)]
struct Chars {
    ranges: Vec<(u32, u32)>,
    classes: Vec<(Class, bool)>,
    negated: bool,
}

impl Chars {
    fn has(&self, c: u32) -> bool {
        let hit =
            self.ranges.iter().any(|(a, b)| *a <= c && c <= *b) || self.classes.iter().any(|(f, want)| f(c) == *want);
        hit != self.negated
    }
}

#[derive(Clone, Debug)]
enum Node {
    Chars(Chars),
    Begin,
    End,
    /// A word begins or ends here, or with `false` it does not.
    WordEdge(bool),
    All(Vec<Node>),
    Any(Vec<Node>),
    /// At least, and at most; `None` is any number. At last: as few as possible.
    Repeat(Box<Node>, u32, Option<u32>, bool),
    /// Parentheses, with their number.
    Group(usize, Box<Node>),
}

#[derive(Debug)]
enum Step {
    Chars(Chars),
    Begin,
    End,
    WordEdge(bool),
    /// Go on at both places; the first one is preferred.
    Split(usize, usize),
    /// A group begins or ends here.
    Save(usize),
    Goto(usize),
    Match,
}

/// Letters, digits and `_`. Outside of ASCII everything counts except for symbols and punctuation.
pub fn is_word_char(c: u32) -> bool {
    match c {
        0..128 => (c as u8).is_ascii_alphanumeric() || c == 95,
        128..0xC0 => matches!(c, 0xAA | 0xB5 | 0xBA),
        _ => !matches!(
            c,
            0xD7 | 0xF7
                | 0x2000..0x2070
                | 0x20A0..0x20D0
                | 0x2190..0x2C00
                | 0x3000..0x3005
                | 0x3008..0x3021
                | 0xFE10..0xFE70
                | 0xFF00..0xFF10
                | 0x1F000..0x20000
        ),
    }
}

fn ascii(c: u32, f: fn(&u8) -> bool) -> bool {
    u8::try_from(c).is_ok_and(|b| b < 128 && f(&b))
}

fn is_digit(c: u32) -> bool {
    ascii(c, u8::is_ascii_digit)
}

fn is_space(c: u32) -> bool {
    ascii(c, u8::is_ascii_whitespace) || c == 11
}

fn is_letter(c: u32) -> bool {
    ascii(c, u8::is_ascii_alphabetic) || c >= 128 && is_word_char(c)
}

fn is_alnum(c: u32) -> bool {
    is_letter(c) || is_digit(c)
}

/// `[:name:]`
fn named_class(name: &str) -> Option<Class> {
    Some(match name {
        "alpha" => is_letter,
        "digit" => is_digit,
        "alnum" => is_alnum,
        "space" => is_space,
        "upper" => |c| char::from_u32(c).is_some_and(char::is_uppercase),
        "lower" => |c| char::from_u32(c).is_some_and(char::is_lowercase),
        "punct" => |c| ascii(c, u8::is_ascii_punctuation),
        "xdigit" => |c| ascii(c, u8::is_ascii_hexdigit),
        "blank" => |c| c == 32 || c == 9,
        "cntrl" => |c| ascii(c, u8::is_ascii_control),
        "print" | "graph" => |c| !ascii(c, u8::is_ascii_control) && c != 32,
        _ => return None,
    })
}

fn bad(what: &str) -> crate::error::PgError {
    pg_err("2201B", format!("invalid regular expression: {what}"))
}

struct Parser<'a> {
    rest: std::iter::Peekable<std::str::Chars<'a>>,
    depth: u32,
    groups: usize,
    /// Is the first repetition one that takes as little as possible? That decides for the whole pattern.
    lazy: Option<bool>,
}

impl Parser<'_> {
    fn alternatives(&mut self) -> Res<Node> {
        self.depth += 1;
        if self.depth > 200 {
            return Err(bad("nested too deeply"));
        }
        let mut all = vec![self.sequence()?];
        while self.rest.next_if_eq(&'|').is_some() {
            all.push(self.sequence()?);
        }
        self.depth -= 1;
        Ok(if all.len() == 1 { all.remove(0) } else { Node::Any(all) })
    }

    fn sequence(&mut self) -> Res<Node> {
        let mut all = Vec::new();
        while let Some(c) = self.rest.peek().copied() {
            if c == '|' || c == ')' && self.depth > 1 {
                break;
            }
            self.rest.next();
            let atom = self.atom(c)?;
            all.push(self.times(atom)?);
        }
        Ok(Node::All(all))
    }

    fn atom(&mut self, c: char) -> Res<Node> {
        Ok(match c {
            '.' => Node::Chars(Chars { negated: true, ..Chars::default() }),
            '^' => Node::Begin,
            '$' => Node::End,
            '(' => {
                let plain = self.rest.next_if_eq(&'?').is_some();
                if plain && self.rest.next_if_eq(&':').is_none() {
                    return Err(pg_err(
                        "0A000",
                        "lookahead and options in regular expressions are not supported by bloodpg",
                    ));
                }
                self.groups += usize::from(!plain);
                let number = self.groups;
                let inner = self.alternatives()?;
                self.rest.next_if_eq(&')').ok_or_else(|| bad("parentheses () not balanced"))?;
                if plain { inner } else { Node::Group(number, Box::new(inner)) }
            }
            '[' => Node::Chars(self.brackets()?),
            '\\' => match self.rest.next().ok_or_else(|| bad("invalid escape \\ sequence"))? {
                'm' | 'M' | 'y' | 'b' => Node::WordEdge(true),
                'Y' | 'B' => Node::WordEdge(false),
                'A' => Node::Begin,
                'Z' => Node::End,
                e @ '1'..='9' => {
                    return Err(pg_err(
                        "0A000",
                        format!("back reference \\{e} in regular expressions is not supported by bloodpg"),
                    ));
                }
                e => Node::Chars(escape(e)),
            },
            '*' | '+' | '?' => return Err(bad("quantifier operand invalid")),
            c => Node::Chars(one(c)),
        })
    }

    fn times(&mut self, mut atom: Node) -> Res<Node> {
        loop {
            let (lo, hi) = match self.rest.peek().copied() {
                Some('*') => (0, None),
                Some('+') => (1, None),
                Some('?') => (0, Some(1)),
                // A brace without a number behind it is a character like any other.
                Some('{') if self.rest.clone().nth(1).is_some_and(|c| c.is_ascii_digit()) => {
                    self.rest.next();
                    let lo = self.number()?;
                    let hi = match self.rest.next_if_eq(&',') {
                        None => Some(lo),
                        Some(_) if self.rest.peek() == Some(&'}') => None,
                        Some(_) => Some(self.number()?),
                    };
                    if self.rest.peek() != Some(&'}') || hi.is_some_and(|h| h < lo) {
                        return Err(bad("invalid repetition count(s)"));
                    }
                    (lo, hi)
                }
                _ => return Ok(atom),
            };
            self.rest.next();
            let lazy = self.rest.next_if_eq(&'?').is_some();
            self.lazy.get_or_insert(lazy);
            atom = Node::Repeat(Box::new(atom), lo, hi, lazy);
        }
    }

    fn number(&mut self) -> Res<u32> {
        let mut n = 0;
        let mut any = false;
        while let Some(d) = self.rest.peek().and_then(|c| c.to_digit(10)) {
            n = n * 10 + d;
            any = true;
            self.rest.next();
            if n > MOST_TIMES {
                return Err(bad("invalid repetition count(s)"));
            }
        }
        if any { Ok(n) } else { Err(bad("invalid repetition count(s)")) }
    }

    fn brackets(&mut self) -> Res<Chars> {
        let mut set = Chars { negated: self.rest.next_if_eq(&'^').is_some(), ..Chars::default() };
        let mut first = true;
        loop {
            let c = self.rest.next().ok_or_else(|| bad("brackets [] not balanced"))?;
            if c == ']' && !first {
                return Ok(set);
            }
            first = false;
            if c == '[' && self.rest.next_if_eq(&':').is_some() {
                let name: String = std::iter::from_fn(|| self.rest.next_if(|c| *c != ':')).collect();
                let f = named_class(&name).filter(|_| self.rest.next() == Some(':') && self.rest.next() == Some(']'));
                set.classes.push((f.ok_or_else(|| bad("invalid character class"))?, true));
                continue;
            }
            let lo = if c == '\\' {
                let e = escape(self.rest.next().ok_or_else(|| bad("invalid escape \\ sequence"))?);
                match e.ranges.first() {
                    Some((x, _)) if e.classes.is_empty() => *x,
                    _ => {
                        set.classes.extend(e.classes);
                        continue;
                    }
                }
            } else {
                u32::from(c)
            };
            let mut ahead = self.rest.clone();
            if ahead.next() == Some('-') && ahead.next().is_some_and(|c| c != ']') {
                self.rest.next();
                let mut hi = self.rest.next();
                if hi == Some('\\') {
                    hi = self.rest.next();
                }
                let hi = hi.map_or(0, u32::from);
                if hi < lo {
                    return Err(bad("invalid character range"));
                }
                set.ranges.push((lo, hi));
            } else {
                set.ranges.push((lo, lo));
            }
        }
    }
}

fn one(c: char) -> Chars {
    Chars { ranges: vec![(u32::from(c), u32::from(c))], ..Chars::default() }
}

/// What stands behind a backslash.
fn escape(c: char) -> Chars {
    let class = |f, want| Chars { classes: vec![(f, want)], ..Chars::default() };
    match c {
        'd' => class(is_digit, true),
        'D' => class(is_digit, false),
        'w' => class(is_word_char, true),
        'W' => class(is_word_char, false),
        's' => class(is_space, true),
        'S' => class(is_space, false),
        'n' => one('\n'),
        't' => one('\t'),
        'r' => one('\r'),
        'f' => one('\u{c}'),
        'v' => one('\u{b}'),
        'a' => one('\u{7}'),
        'e' => one('\u{1b}'),
        c => one(c),
    }
}

/// The character behind a place in a text.
#[derive(Clone, Copy)]
enum After {
    Known(Option<char>),
    Unknown,
}

/// A pattern that is ready to use.
#[derive(Debug)]
pub struct Regex {
    steps: Vec<Step>,
    /// Compare in lower case.
    no_case: bool,
    /// A match can only begin at the beginning of the text.
    anchored: bool,
    /// Number of groups.
    pub groups: usize,
    /// The shortest match counts, and not the longest.
    lazy: bool,
}

/// Where something was found, in bytes, and its groups.
pub type Found = (std::ops::Range<usize>, Vec<Option<std::ops::Range<usize>>>);

impl Regex {
    pub fn new(pattern: &str, no_case: bool) -> Res<Regex> {
        let pattern = if no_case { fold_pattern(pattern) } else { pattern.to_owned() };
        let mut p = Parser { rest: pattern.chars().peekable(), depth: 0, groups: 0, lazy: None };
        let node = p.alternatives()?;
        let anchored = matches!(&node, Node::All(all) if matches!(all.first(), Some(Node::Begin)));
        let (groups, lazy) = (p.groups, p.lazy == Some(true));
        let mut re = Regex { steps: Vec::new(), no_case, anchored, groups, lazy };
        re.add(&node)?;
        re.steps.push(Step::Match);
        Ok(re)
    }

    fn add(&mut self, node: &Node) -> Res<()> {
        if self.steps.len() > MOST_STATES {
            return Err(pg_err("2201B", "regular expression is too complex"));
        }
        match node {
            Node::Chars(c) => self.steps.push(Step::Chars(c.clone())),
            Node::Begin => self.steps.push(Step::Begin),
            Node::End => self.steps.push(Step::End),
            Node::WordEdge(e) => self.steps.push(Step::WordEdge(*e)),
            Node::Group(n, inner) => {
                self.steps.push(Step::Save(n * 2));
                self.add(inner)?;
                self.steps.push(Step::Save(n * 2 + 1));
            }
            Node::All(all) => all.iter().try_for_each(|n| self.add(n))?,
            Node::Any(all) => {
                let mut ends = Vec::new();
                for (i, n) in all.iter().enumerate() {
                    let split = self.steps.len();
                    if i + 1 < all.len() {
                        self.steps.push(Step::Split(split + 1, 0));
                    }
                    self.add(n)?;
                    if i + 1 < all.len() {
                        ends.push(self.steps.len());
                        self.steps.push(Step::Goto(0));
                        self.steps[split] = Step::Split(split + 1, self.steps.len());
                    }
                }
                let end = self.steps.len();
                ends.into_iter().for_each(|e| self.steps[e] = Step::Goto(end));
            }
            Node::Repeat(n, lo, hi, lazy) => {
                for _ in 0..*lo {
                    self.add(n)?;
                }
                let split = |on, out| if *lazy { Step::Split(out, on) } else { Step::Split(on, out) };
                match hi {
                    None => {
                        let at = self.steps.len();
                        self.steps.push(Step::Split(at + 1, 0));
                        self.add(n)?;
                        self.steps.push(Step::Goto(at));
                        self.steps[at] = split(at + 1, self.steps.len());
                    }
                    Some(hi) => {
                        let mut splits = Vec::new();
                        for _ in *lo..*hi {
                            splits.push(self.steps.len());
                            self.steps.push(Step::Split(self.steps.len() + 1, 0));
                            self.add(n)?;
                        }
                        let end = self.steps.len();
                        splits.into_iter().for_each(|s| self.steps[s] = split(s + 1, end));
                    }
                }
            }
        }
        Ok(())
    }

    /// Follow everything that takes no character from `at`. `before` and `after` are the characters around this place.
    /// If what comes `after` is not known, `$` stays in the set.
    fn follow(&self, at: usize, before: Option<char>, after: After, set: &mut Vec<u32>, seen: &mut [bool]) {
        let mut todo = vec![at];
        while let Some(at) = todo.pop() {
            if std::mem::replace(&mut seen[at], true) {
                continue;
            }
            let word = |c: Option<char>| c.is_some_and(|c| is_word_char(u32::from(c)));
            match &self.steps[at] {
                Step::Split(a, b) => todo.extend([*b, *a]),
                Step::Goto(a) => todo.push(*a),
                Step::Save(_) => todo.push(at + 1),
                Step::Begin if before.is_none() => todo.push(at + 1),
                Step::End if matches!(after, After::Known(None)) => todo.push(at + 1),
                Step::End if matches!(after, After::Unknown) => set.push(at as u32),
                Step::WordEdge(want) if matches!(after, After::Known(c) if (word(before) != word(c)) == *want) => {
                    todo.push(at + 1);
                }
                Step::Chars(_) | Step::Match => set.push(at as u32),
                _ => {}
            }
        }
    }

    /// The first match from `from` on: of those that begin first, the longest one, or the shortest if the pattern begins
    /// with a repetition that takes as little as possible.
    fn find(&self, text: &str, from: usize) -> Option<Found> {
        type Thread = (usize, Vec<Option<usize>>);
        let places = (self.groups + 1) * 2;
        let word = |c: Option<char>| c.is_some_and(|c| is_word_char(u32::from(c)));
        // Follow everything that takes no character, in the order of preference.
        let enter = |list: &mut Vec<Thread>, seen: &mut [bool], at: usize, saved: Vec<Option<usize>>, pos: usize| {
            let (before, after) = (text[..pos].chars().next_back(), text[pos..].chars().next());
            let mut todo = vec![(at, saved)];
            while let Some((at, mut saved)) = todo.pop() {
                if std::mem::replace(&mut seen[at], true) {
                    continue;
                }
                match &self.steps[at] {
                    Step::Split(a, b) => {
                        todo.push((*b, saved.clone()));
                        todo.push((*a, saved));
                    }
                    Step::Goto(a) => todo.push((*a, saved)),
                    Step::Save(n) => {
                        saved[*n] = Some(pos);
                        todo.push((at + 1, saved));
                    }
                    Step::Begin if before.is_none() => todo.push((at + 1, saved)),
                    Step::End if after.is_none() => todo.push((at + 1, saved)),
                    Step::WordEdge(want) if (word(before) != word(after)) == *want => todo.push((at + 1, saved)),
                    Step::Chars(_) | Step::Match => list.push((at, saved)),
                    _ => {}
                }
            }
        };
        let (mut now, mut next): (Vec<Thread>, Vec<Thread>) = (Vec::new(), Vec::new());
        let mut seen = vec![false; self.steps.len()];
        let mut best: Option<Vec<Option<usize>>> = None;
        let mut pos = from;
        loop {
            if best.is_none() && !(self.anchored && pos > 0) {
                let mut saved = vec![None; places];
                saved[0] = Some(pos);
                enter(&mut now, &mut seen, 0, saved, pos);
            }
            seen.fill(false);
            let c = text[pos..].chars().next();
            let end = pos + c.map_or(0, char::len_utf8);
            for (at, saved) in now.drain(..) {
                // Whoever began later than the best match so far does not count any more, and if the shortest one is
                // wanted, neither does anybody who began there.
                if best.as_ref().is_some_and(|b| saved[0] > b[0] || self.lazy && saved[0] == b[0]) {
                    continue;
                }
                match &self.steps[at] {
                    Step::Match => {
                        let longer = best.as_ref().is_none_or(|b| saved[0] < b[0] || b[1] < Some(pos));
                        if longer {
                            let mut saved = saved;
                            saved[1] = Some(pos);
                            best = Some(saved);
                        }
                    }
                    Step::Chars(x) => {
                        let c = c.map(|c| if self.no_case { crate::text::lower_char(c) } else { c });
                        if c.is_some_and(|c| x.has(u32::from(c))) {
                            enter(&mut next, &mut seen, at + 1, saved, end);
                        }
                    }
                    _ => {}
                }
            }
            seen.fill(false);
            // Those who go on have marked their places for nobody: the next ones begin afresh.
            std::mem::swap(&mut now, &mut next);
            now.iter().for_each(|t| seen[t.0] = true);
            if c.is_none() || now.is_empty() && best.is_some() {
                break;
            }
            pos = end;
        }
        let saved = best?;
        let part = |n: usize| Some(saved[n * 2]?..saved[n * 2 + 1]?);
        Some((part(0)?, (1..=self.groups).map(part).collect()))
    }

    /// All matches, one behind the other; at most `most`.
    pub fn find_all(&self, text: &str, from: usize, most: usize) -> Vec<Found> {
        let (mut out, mut at) = (Vec::new(), from);
        while out.len() < most && at <= text.len() {
            let Some(f) = self.find(text, at) else { break };
            // Nothing was found at a place: go on behind the next character.
            at = if f.0.is_empty() {
                f.0.end + text[f.0.end..].chars().next().map_or(1, char::len_utf8)
            } else {
                f.0.end
            };
            out.push(f);
        }
        out
    }

    fn is_match_in(&self, text: &str) -> bool {
        // Patterns with edges depend on both neighbours of a place, so their sets cannot be remembered by one of them.
        let (mut set, mut next) = (Vec::new(), Vec::new());
        let mut seen = vec![false; self.steps.len()];
        let mut before = None;
        let mut chars = text.chars();
        loop {
            let after = After::Known(chars.clone().next());
            if before.is_none() || !self.anchored {
                self.follow(0, before, after, &mut set, &mut seen);
            }
            if set.iter().any(|s| matches!(self.steps[*s as usize], Step::Match)) {
                return true;
            }
            let Some(c) = chars.next() else { return false };
            if set.is_empty() && self.anchored {
                return false;
            }
            seen.fill(false);
            let after = After::Known(chars.clone().next());
            for s in set.drain(..) {
                if let Step::Chars(x) = &self.steps[s as usize]
                    && x.has(u32::from(c))
                {
                    self.follow(s as usize + 1, Some(c), after, &mut next, &mut seen);
                }
            }
            std::mem::swap(&mut set, &mut next);
            before = Some(c);
        }
    }
}

/// A pattern in lower case, except for what stands behind a backslash.
fn fold_pattern(p: &str) -> String {
    let mut out = String::with_capacity(p.len());
    let mut escaped = false;
    for c in p.chars() {
        if escaped {
            out.push(c);
        } else {
            out.push_str(&lower(c.encode_utf8(&mut [0; 4])));
        }
        escaped = c == '\\' && !escaped;
    }
    out
}

/// Sets of states that were seen, and for each what the ASCII characters lead to.
struct Memory {
    /// Each with whether it contains a match.
    sets: Vec<(Arc<[u32]>, bool)>,
    numbers: Map<Arc<[u32]>, u32>,
    next: Vec<[u32; 128]>,
}

const UNKNOWN: u32 = u32::MAX;

/// A pattern with its memory.
struct Ready {
    re: Regex,
    /// `None`: the pattern looks at its surroundings in a way that memory does not help with.
    memory: Option<Memory>,
}

impl Ready {
    fn new(re: Regex) -> Ready {
        // `^` at the beginning is no problem: only the first set has it behind itself.
        let plain = re.steps.iter().enumerate().all(|(i, s)| match s {
            Step::Begin => i == 0 && re.anchored,
            Step::End => matches!(re.steps.get(i + 1), Some(Step::Match)),
            Step::WordEdge(_) => false,
            _ => true,
        });
        let memory = plain.then(|| Memory { sets: Vec::new(), numbers: Map::default(), next: Vec::new() });
        Ready { re, memory }
    }

    fn is_match(&mut self, text: &str) -> bool {
        let Some(m) = &mut self.memory else { return self.re.is_match_in(text) };
        if m.sets.len() > MOST_SETS {
            *m = Memory { sets: Vec::new(), numbers: Map::default(), next: Vec::new() };
        }
        let re = &self.re;
        let more = After::Unknown;
        let mut seen = vec![false; re.steps.len()];
        let mut set = Vec::new();
        re.follow(0, None, more, &mut set, &mut seen);
        let mut at = m.number(re, set);
        for (i, c) in text.char_indices() {
            if m.sets[at].1 {
                return true;
            }
            let known = if c.is_ascii() { m.next[at][c as usize] } else { UNKNOWN };
            if known != UNKNOWN {
                at = known as usize;
                continue;
            }
            seen.fill(false);
            let mut set = Vec::new();
            for s in m.sets[at].0.iter().map(|s| *s as usize) {
                if matches!(&re.steps[s], Step::Chars(x) if x.has(u32::from(c))) {
                    re.follow(s + 1, Some(c), more, &mut set, &mut seen);
                }
            }
            if !re.anchored {
                re.follow(0, Some(c), more, &mut set, &mut seen);
            }
            if set.is_empty() && re.anchored {
                return false;
            }
            let to = m.number(re, set);
            if c.is_ascii() {
                m.next[at][c as usize] = to as u32;
            }
            at = to;
            if m.sets.len() > MOST_SETS * 2 {
                // A pattern that always finds new sets.
                return m.sets[at].1 || re.is_match_in(text) && i < text.len();
            }
        }
        m.sets[at].1 || self.ends_here(at)
    }

    /// At the end of the text: does `$` lead from this set to a match?
    fn ends_here(&self, at: usize) -> bool {
        let Some(m) = &self.memory else { return false };
        m.sets[at].0.iter().any(|s| matches!(self.re.steps[*s as usize], Step::End))
    }
}

impl Memory {
    fn number(&mut self, re: &Regex, mut set: Vec<u32>) -> usize {
        set.sort_unstable();
        if let Some(n) = self.numbers.get(set.as_slice()) {
            return *n as usize;
        }
        let n = self.sets.len();
        let set: Arc<[u32]> = set.into();
        let hit = set.iter().any(|s| matches!(re.steps[*s as usize], Step::Match));
        self.sets.push((Arc::clone(&set), hit));
        self.numbers.insert(set, n as u32);
        self.next.push([UNKNOWN; 128]);
        n
    }
}

thread_local! {
    /// Patterns that this thread used last. Statements usually apply one pattern to many rows.
    static LAST: RefCell<Vec<(String, bool, Ready)>> = const { RefCell::new(Vec::new()) };
}

/// Does a part of `text` match `pattern`?
pub fn is_match(text: &str, pattern: &str, no_case: bool) -> Res<bool> {
    with_pattern(pattern, no_case, |r| if r.re.no_case { r.is_match(&lower(text)) } else { r.is_match(text) })
}

/// All matches, and the number of groups in the pattern.
pub fn find_all(text: &str, pattern: &str, no_case: bool, from: usize, most: usize) -> Res<(Vec<Found>, usize)> {
    with_pattern(pattern, no_case, |r| (r.re.find_all(text, from, most), r.re.groups))
}

fn with_pattern<T>(pattern: &str, no_case: bool, f: impl FnOnce(&mut Ready) -> T) -> Res<T> {
    LAST.with_borrow_mut(|last| {
        let at = match last.iter().position(|(p, n, _)| *n == no_case && p == pattern) {
            Some(i) => i,
            None => {
                let re = Ready::new(Regex::new(pattern, no_case)?);
                if last.len() >= 8 {
                    last.remove(0);
                }
                last.push((pattern.to_owned(), no_case, re));
                last.len() - 1
            }
        };
        Ok(f(&mut last[at].2))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_and_their_groups() {
        let f = |t: &str, p: &str| {
            let (all, _) = find_all(t, p, false, 0, 10).unwrap();
            let show = |r: &Found| {
                let mut s = t[r.0.clone()].to_owned();
                r.1.iter().for_each(|g| s += &format!("|{}", g.clone().map_or("-", |g| &t[g])));
                s
            };
            all.iter().map(show).collect::<Vec<_>>().join(",")
        };
        assert_eq!(f("foobarbequebaz", "ba."), "bar,baz");
        assert_eq!(f("foobarbequebaz", "(bar)(beque)"), "barbeque|bar|beque");
        assert_eq!(f("foobar", "foo|foobar"), "foobar");
        assert_eq!(f("abab", "(a)|(b)"), "a|a|-,b|-|b,a|a|-,b|-|b");
        assert_eq!(f("XY1234Z", "Y*([0-9]{1,3})"), "Y123|123,4|4");
        assert_eq!(f("XY1234Z", "Y*?([0-9]{1,3})"), "Y1|1,2|2,3|3,4|4");
        assert_eq!(f("a,b;c", "[,;]"), ",,;");
        assert_eq!(f("äöü", "ö?"), ",ö,,");
        assert_eq!(f("aXbX", "^a|X$"), "a,X");
        assert_eq!(f("one two", r"\m\w"), "o,t");
        assert_eq!(find_all("ABab", "ab", true, 0, 9).unwrap().0.len(), 2);
    }

    fn m(t: &str, p: &str) -> bool {
        is_match(t, p, false).unwrap()
    }

    #[test]
    fn patterns_of_postgres() {
        for (text, pat, want) in [
            ("pg_toast_1", "^pg_toast", true),
            ("public", "^pg_toast", false),
            ("abc123", "^[a-z]+[0-9]{2,4}$", true),
            ("abc1", "^[a-z]+[0-9]{2,4}$", false),
            ("foo", "^(foo|bar)$", true),
            ("foobar", "^(foo|bar)$", false),
            ("ä", "^.$", true),
            ("日本", "^\\w+$", true),
            ("ö", "[^a-z]", true),
            ("a1", "^[[:alpha:]][[:digit:]]$", true),
            ("aaab", "^(a+)ab$", true),
            ("abcabc", "^(abc){2}$", true),
            ("", "", true),
            ("x", "", true),
            ("", "^$", true),
            ("a|b", "a\\|b", true),
            ("a]b", "[]]", true),
            ("a-b", "[a-]-", true),
            ("x{y", "x{y", true),
            ("the cat", "\\mcat\\M", true),
            ("concat", "\\mcat", false),
            ("cats", "\\ycat\\Y", true),
            ("ab", "a$|b$", true),
            ("ac", "a$|b$", false),
            ("a\nb", "a.b", true),
            ("foo.bar", "^foo\\.b(a|o)r$", true),
            ("2024-01-02", "^\\d{4}-\\d{2}-\\d{2}$", true),
            ("aXbXc", "^(?:[a-c]X?)*$", true),
            ("end", "(^|x)end($|y)", true),
        ] {
            assert_eq!(m(text, pat), want, "{text:?} ~ {pat:?}");
            assert_eq!(Regex::new(pat, false).unwrap().is_match_in(text), want, "slow: {text:?} ~ {pat:?}");
        }
        assert!(is_match("PG_TOAST", "^pg_TOAST", true).unwrap() && is_match("ÄÖ", "^äÖ$", true).unwrap());
        assert!(is_match("A1", "^\\D\\d$", true).unwrap() && is_match("Q", "[a-z]", true).unwrap());
        for bad in ["(", "[a", "*a", "a{2,1}", "a{5000}", "\\", "[[:foo:]]", "(a", "[z-a]", "(a)\\1", "(?=a)"] {
            assert!(is_match("x", bad, false).is_err(), "{bad}");
        }
        assert!(Regex::new("((a{900}){900}){900}", false).is_err());
        assert!(Regex::new(&"(".repeat(100_000), false).is_err());
    }

    /// Patterns that take exponential time when every way is tried one after the other.
    #[test]
    fn no_pattern_takes_forever() {
        let text = "a".repeat(20_000) + "b";
        assert!(!m(&text, "^(a*)*$") && !m(&text, "^(a|a|aa)+$") && m(&text, "(a*)*b$") && !m(&text, "(x+x+)+y"));
        let many = "ab".repeat(2000);
        assert!(m(&many, "^((a|b){200}){20}$|(a|b)*a(a|b){12}$") && !m(&many, "(a|b)*aa(a|b){12}$"));
    }

    #[test]
    fn memory_gives_the_same_answers() {
        let pats = ["a(b|c)*d", "^a.*c$", "(ab|ba)+$", "[^b]{3}", "c?a+b", "d$|^b"];
        for p in pats {
            let re = Regex::new(p, false).unwrap();
            for n in 0..4usize.pow(5) {
                let t: String = (0..5).map(|i| ['a', 'b', 'c', 'd'][n / 4usize.pow(i) % 4]).collect();
                assert_eq!(m(&t, p), re.is_match_in(&t), "{t} ~ {p}");
            }
        }
    }
}
