//! `to_char(number, format)`, step by step as PostgreSQL does it, because its rules for blanks, signs and zeros only
//! follow from the steps.

use crate::error::Res;
use crate::fail;
use crate::numeric::{Dec, pow10};
use crate::value::Value;

/// What the format says at one place.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Nine,
    Zero,
    Point,
    Group,
    Currency,
    Sign,
    Minus,
    Plus,
    Both,
    Ordinal(bool),
    Roman(bool),
    Text(char),
    /// Something that only changes the rest: FM, PR, V, B, EEEE.
    Nothing,
}

/// Where `S` stands.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Anchor {
    None,
    Before,
    Behind,
}

/// What the whole format demands.
struct Shape {
    parts: Vec<Part>,
    /// Places in front of the point and behind it, and zeros to multiply with.
    pre: usize,
    post: usize,
    shift: usize,
    point: bool,
    /// FM: no blanks.
    tight: bool,
    blank: bool,
    angle: bool,
    minus: bool,
    plus: bool,
    science: bool,
    roman: Option<bool>,
    sign: Anchor,
    sign_at: usize,
    /// The first place with a 0, counted from 1, and the last one.
    zero_from: Option<usize>,
    zero_to: usize,
}

fn read(format: &str) -> Res<Shape> {
    let mut s = Shape {
        parts: Vec::new(),
        pre: 0,
        post: 0,
        shift: 0,
        point: false,
        tight: false,
        blank: false,
        angle: false,
        minus: false,
        plus: false,
        science: false,
        roman: None,
        sign: Anchor::None,
        sign_at: 0,
        zero_from: None,
        zero_to: 0,
    };
    let chars: Vec<char> = format.chars().collect();
    let is = |i: usize, w: &str| {
        w.chars().enumerate().all(|(k, c)| chars.get(i + k).is_some_and(|x| x.eq_ignore_ascii_case(&c)))
    };
    let (mut i, mut multiplies) = (0, false);
    while i < chars.len() {
        let words = ["FM", "PR", "MI", "PL", "SG", "TH", "RN", "EEEE"];
        if let Some(w) = words.into_iter().find(|w| is(i, w)) {
            let upper = chars[i].is_ascii_uppercase();
            i += w.len();
            s.parts.push(match w {
                "FM" => {
                    s.tight = true;
                    Part::Nothing
                }
                "PR" => {
                    s.angle = true;
                    Part::Nothing
                }
                "MI" => {
                    s.minus = true;
                    Part::Minus
                }
                "PL" => {
                    s.plus = true;
                    Part::Plus
                }
                "SG" => {
                    (s.minus, s.plus) = (true, true);
                    Part::Both
                }
                "TH" => Part::Ordinal(upper),
                "RN" => {
                    s.roman = Some(upper);
                    Part::Roman(upper)
                }
                _ => {
                    s.science = true;
                    Part::Nothing
                }
            });
            continue;
        }
        let c = chars[i];
        i += 1;
        let part = match c {
            '9' | '0' => {
                if s.angle {
                    fail!("42601", "\"{c}\" must be ahead of \"PR\"");
                }
                if c == '0' && !s.point {
                    s.zero_from.get_or_insert(s.pre + 1);
                }
                match (multiplies && c == '9', s.point) {
                    (true, _) => s.shift += 1,
                    (_, true) => s.post += 1,
                    _ => s.pre += 1,
                }
                if c == '0' {
                    s.zero_to = s.pre + s.post;
                }
                if c == '0' { Part::Zero } else { Part::Nine }
            }
            '.' | 'D' | 'd' => {
                if s.point {
                    fail!("42601", "multiple decimal points");
                }
                if multiplies {
                    fail!("42601", "cannot use \"V\" and decimal point together");
                }
                s.point = true;
                Part::Point
            }
            ',' | 'G' | 'g' => Part::Group,
            'L' | 'l' => Part::Currency,
            'S' | 's' => {
                if s.sign != Anchor::None {
                    fail!("42601", "cannot use \"S\" twice");
                }
                if s.minus || s.plus || s.angle {
                    fail!("42601", "cannot use \"S\" and \"PL\"/\"MI\"/\"SG\"/\"PR\" together");
                }
                (s.sign, s.sign_at) = (if s.point { Anchor::Behind } else { Anchor::Before }, s.pre);
                Part::Sign
            }
            'V' | 'v' => {
                multiplies = true;
                Part::Nothing
            }
            'B' | 'b' => {
                s.blank = s.pre == 0 && s.post == 0;
                Part::Nothing
            }
            '"' => {
                while i < chars.len() && chars[i] != '"' {
                    if chars[i] == '\\' && i + 1 < chars.len() {
                        i += 1;
                    }
                    s.parts.push(Part::Text(chars[i]));
                    i += 1;
                }
                i += 1;
                Part::Nothing
            }
            '\\' if chars.get(i) == Some(&'"') => {
                i += 1;
                Part::Text('"')
            }
            c => Part::Text(c),
        };
        s.parts.push(part);
    }
    Ok(s)
}

fn roman(mut n: i64) -> String {
    const ALL: [(i64, &str); 13] = [
        (1000, "M"),
        (900, "CM"),
        (500, "D"),
        (400, "CD"),
        (100, "C"),
        (90, "XC"),
        (50, "L"),
        (40, "XL"),
        (10, "X"),
        (9, "IX"),
        (5, "V"),
        (4, "IV"),
        (1, "I"),
    ];
    let mut out = String::new();
    for (v, s) in ALL {
        while n >= v {
            out.push_str(s);
            n -= v;
        }
    }
    out
}

/// `1.23e+04` with so many digits behind the point.
fn scientific(d: &Dec, post: usize) -> String {
    if d.is_zero() {
        let zeros = "0".repeat(post);
        return if post > 0 { format!("0.{zeros}e+00") } else { "0e+00".into() };
    }
    let mut e = d.digits.len() as i64 - d.scale as i64 - 1;
    let mut one = Dec { scale: d.digits.len() - 1, ..d.clone() }.round(post as i64);
    // 9.99 becomes 10.0.
    if one.digits.len() > post + 1 {
        e += 1;
        one = Dec { scale: d.digits.len(), ..d.clone() }.round(post as i64 + 1);
        one = Dec { scale: one.scale - 1, ..one }.round(post as i64);
    }
    format!("{}e{}{:02}", one.to_text(), if e < 0 { '-' } else { '+' }, e.abs())
}

fn ordinal(digits: &[char]) -> &'static str {
    let last = digits.last().copied().unwrap_or('0');
    let teen = digits.len() > 1 && digits[digits.len() - 2] == '1';
    match last {
        _ if teen => "th",
        '1' => "st",
        '2' => "nd",
        '3' => "rd",
        _ => "th",
    }
}

/// Writes one number.
struct Writer<'a> {
    s: &'a Shape,
    /// The number without its sign, and where in it the writer is.
    number: Vec<char>,
    at: usize,
    negative: bool,
    /// So many places in front have no digit.
    spare: usize,
    /// The last character that matters with FM.
    last: Option<usize>,
    /// Places so far, and how many there are.
    place: usize,
    count: usize,
    signed: bool,
    anchor: Anchor,
    angle: bool,
    /// A digit was written.
    inside: bool,
    out: String,
}

impl Writer<'_> {
    /// `0.1` with `9.9`: no zero in front of the point.
    fn hides_zero(&self) -> bool {
        self.s.zero_from.is_none() && self.at == 0 && self.number.first() == Some(&'0') && self.s.post != 0
    }

    fn ends_with_point(&self) -> bool {
        self.last.is_some_and(|l| self.number.get(l) == Some(&'.'))
    }

    fn digit(&mut self, part: Part) {
        let s = self.s;
        let zero = s.zero_from.map(|z| z - 1);
        if !self.signed
            && (self.place >= self.spare || zero == Some(self.place))
            && (!self.hides_zero() || self.ends_with_point())
        {
            let sign = if self.negative { '-' } else { '+' };
            if s.sign != Anchor::None {
                if self.anchor == Anchor::Before {
                    self.out.push(sign);
                    self.signed = true;
                }
            } else if self.angle {
                self.out.push(if self.negative { '<' } else { ' ' });
                self.signed = true;
            } else {
                if self.negative {
                    self.out.push('-');
                } else if !s.tight {
                    self.out.push(' ');
                }
                self.signed = true;
            }
        }
        if self.place < self.spare && zero.is_none_or(|z| z > self.place) {
            if !s.tight {
                self.out.push(' ');
            }
        } else if self.place < self.spare {
            self.out.push('0');
            self.inside = true;
        } else {
            match self.number.get(self.at).copied() {
                Some('.') => self.out.push('.'),
                _ if self.last.is_some_and(|l| self.at > l) && part != Part::Zero => {}
                _ if self.hides_zero() => {
                    if !s.tight {
                        self.out.push(' ');
                    } else if self.ends_with_point() {
                        self.out.push('0');
                    }
                }
                Some(c) => {
                    self.out.push(c);
                    self.inside = true;
                }
                None => {}
            }
            if self.at < self.number.len() {
                self.at += 1;
            }
        }
        let mut end = self.count + usize::from(self.spare > 0) + usize::from(s.point);
        if self.last == Some(self.at) {
            end = self.place;
        }
        if self.place + 1 == end {
            if self.signed && self.angle {
                self.out.push(if self.negative { '>' } else { ' ' });
            } else if self.anchor == Anchor::Behind {
                self.out.push(if self.negative { '-' } else { '+' });
            }
        }
        self.place += 1;
    }

    fn run(mut self) -> String {
        for p in &self.s.parts {
            let tight = self.s.tight;
            let blank = |w: &mut Writer, c: Option<char>| match c {
                Some(c) => w.out.push(c),
                None if tight => {}
                None => w.out.push(' '),
            };
            match *p {
                Part::Nine | Part::Zero | Part::Point => self.digit(*p),
                Part::Group => {
                    let c = self.inside.then_some(',');
                    blank(&mut self, c);
                }
                Part::Currency => self.out.push(' '),
                Part::Minus => {
                    let c = self.negative.then_some('-');
                    blank(&mut self, c);
                }
                Part::Plus => {
                    let c = (!self.negative).then_some('+');
                    blank(&mut self, c);
                }
                Part::Both => self.out.push(if self.negative { '-' } else { '+' }),
                Part::Ordinal(upper) => {
                    if self.number.first() != Some(&'#') && !self.negative && !self.s.point {
                        let th = ordinal(&self.number);
                        self.out.push_str(&if upper { th.to_uppercase() } else { th.to_owned() });
                    }
                }
                Part::Text(c) => self.out.push(c),
                Part::Sign | Part::Roman(_) | Part::Nothing => {}
            }
        }
        self.out
    }
}

/// `to_char(number, format)`
pub fn to_char(v: &Value, format: &str) -> Res<String> {
    let Some(d) = v.as_dec() else { fail!("42883", "function to_char does not exist with these arguments") };
    let s = read(format)?;
    if let Some(upper) = s.roman {
        let text = match d.round(0).to_i64() {
            Some(n) if (1..4000).contains(&n) => roman(n),
            _ => "#".repeat(15),
        };
        let text = if upper { text } else { text.to_lowercase() };
        return Ok(if s.tight { text } else { format!("{text:>15}") });
    }
    if s.science {
        if !d.is_finite() {
            let (a, b) = ("#".repeat(s.pre + 1), "#".repeat(s.post + 4));
            return Ok(format!(" {a}.{b}"));
        }
        let text = scientific(&d, s.post);
        return Ok(if text.starts_with('-') { text } else { format!(" {text}") });
    }
    let d = if s.shift > 0 { d.mul(&Dec::from_i64(pow10(s.shift.min(18)))) } else { d };
    let pre = s.pre + s.shift;
    let text = d.round(s.post as i64).to_text();
    let (negative, text) = text.strip_prefix('-').map_or((false, text.as_str()), |t| (true, t));
    let whole = text.split('.').next().unwrap_or("").len();
    let (spare, number) = if whole <= pre && d.is_finite() {
        (pre - whole, text.to_owned())
    } else {
        // There is no room for the number.
        (0, format!("{}.{}", "#".repeat(pre), "#".repeat(s.post)))
    };
    let number: Vec<char> = number.chars().collect();
    let mut last = None;
    if s.tight && s.point {
        last = number.iter().position(|c| *c == '.').map(|p| {
            number
                .iter()
                .enumerate()
                .skip(p)
                .filter(|(_, c)| !matches!(c, '0' | '.'))
                .map(|x| x.0)
                .next_back()
                .unwrap_or(p)
        });
        if let Some(l) = &mut last
            && s.zero_to > spare
        {
            // Zeros that the format asks for stay.
            *l = (*l).max((number.len() - 1).min(s.zero_to - spare));
        }
    }
    let angle = s.angle && (negative || !s.tight);
    let signed = if s.minus || s.plus { !s.plus || s.minus } else { !negative && s.tight && s.sign == Anchor::None };
    let anchor = if s.sign == Anchor::Before && s.pre == s.sign_at { Anchor::Behind } else { s.sign };
    let w = Writer {
        s: &s,
        number,
        at: 0,
        negative,
        spare,
        last,
        place: 0,
        count: (s.post + pre).saturating_sub(1) + usize::from(!signed && spare == 0),
        signed,
        anchor,
        angle,
        inside: false,
        out: String::new(),
    };
    Ok(w.run())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Everything here comes from PostgreSQL 17.2.
    #[test]
    fn as_postgres_writes_them() {
        for line in include_str!("../tests/to_char.txt").lines() {
            let mut parts = line.split('\t');
            let (Some(n), Some(f), Some(want)) = (parts.next(), parts.next(), parts.next()) else { continue };
            let got = to_char(&Value::Num(n.into()), f).unwrap_or_else(|e| e.code.to_owned());
            assert_eq!(format!("[{got}]"), want, "{n} {f}");
        }
    }
}
