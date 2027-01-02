//! Functions about dates, times and intervals beside `extract` and `date_trunc`, and the formats of `to_char` and its
//! relatives.

use std::sync::Arc;

use crate::datetime::{
    DAY_US, Interval, MAX_TS_DAYS, add_interval, add_to_moment, age, civil_from_days, days_from_civil, time_parts,
    time_text,
};
use crate::error::{PgError, Res, pg_err};
use crate::fail;
use crate::func::Func;
use crate::scalar::{clock, date_trunc, instant, iso_week, moment};
use crate::schema::{Rule, TypeId};
use crate::value::{Value, apply_rule, coerce};
use crate::zone;

fn out_of_range(what: &str) -> PgError {
    pg_err("22008", format!("{what} out of range"))
}

fn interval(v: &Value) -> Res<Interval> {
    match apply_rule(v.clone(), Rule::Interval, true)? {
        Value::Interval(iv) => Ok(iv),
        _ => fail!("42883", "an interval was expected"),
    }
}

fn is_infinite(us: i64) -> bool {
    us == i64::MAX || us == i64::MIN
}

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
const ROMAN: [&str; 12] = ["I", "II", "III", "IV", "V", "VI", "VII", "VIII", "IX", "X", "XI", "XII"];

/// A moment taken apart for a format.
struct Parts {
    y: i64,
    m: i64,
    d: i64,
    days: i64,
    /// As the clocks show it.
    us: i64,
    /// The moment itself if it has a zone.
    at: Option<i64>,
    /// It is an interval: hours can be more than 24, and there is no calendar.
    span: bool,
}

/// A piece of a format: a pattern with what stands around it, or text.
enum Piece {
    Pattern { name: &'static str, as_is: bool, th: Option<bool> },
    Text(String),
}

/// Patterns for dates, longer ones first.
const PATTERNS: &[&str] = &[
    "Y,YYY", "SSSSS", "MONTH", "Month", "month", "IYYY", "YYYY", "HH24", "HH12", "SSSS", "A.M.", "P.M.", "a.m.",
    "p.m.", "B.C.", "A.D.", "b.c.", "a.d.", "IDDD", "DDD", "DAY", "Day", "day", "MON", "Mon", "mon", "IYY", "YYY",
    "TZH", "TZM", "FF1", "FF2", "FF3", "FF4", "FF5", "FF6", "HH", "MI", "SS", "MS", "US", "AM", "PM", "am", "pm", "IY",
    "YY", "BC", "AD", "bc", "ad", "MM", "DY", "Dy", "dy", "DD", "ID", "WW", "IW", "CC", "RM", "rm", "TZ", "tz", "OF",
    "I", "Y", "D", "W", "J", "Q",
];

fn pieces(format: &str) -> Vec<Piece> {
    let mut out = Vec::new();
    let mut rest = format;
    let mut text = String::new();
    let mut as_is = false;
    while let Some(c) = rest.chars().next() {
        if c == '"' {
            // Text in quotes stands for itself.
            rest = &rest[1..];
            while let Some(c) = rest.chars().next() {
                rest = &rest[c.len_utf8()..];
                match c {
                    '"' => break,
                    '\\' => {
                        if let Some(n) = rest.chars().next() {
                            text.push(n);
                            rest = &rest[n.len_utf8()..];
                        }
                    }
                    c => text.push(c),
                }
            }
            continue;
        }
        if let Some(r) = rest.strip_prefix("FM").or(rest.strip_prefix("fm")) {
            (rest, as_is) = (r, true);
            continue;
        }
        if let Some(r) = rest.strip_prefix("TM").or(rest.strip_prefix("FX")) {
            rest = r;
            continue;
        }
        // Names are written as the pattern is, everything else can be in lower case as well.
        let hit = PATTERNS.iter().find(|p| rest.starts_with(**p)).or_else(|| {
            let exact =
                |p: &str| p.chars().any(|c| c.is_ascii_lowercase()) || matches!(p, "MONTH" | "MON" | "DAY" | "DY");
            PATTERNS.iter().find(|p| !exact(p) && rest.get(..p.len()).is_some_and(|r| r.eq_ignore_ascii_case(p)))
        });
        let Some(name) = hit else {
            text.push(c);
            rest = &rest[c.len_utf8()..];
            continue;
        };
        if !text.is_empty() {
            out.push(Piece::Text(std::mem::take(&mut text)));
        }
        rest = &rest[name.len()..];
        let th = [("TH", true), ("th", false)].into_iter().find(|t| rest.starts_with(t.0));
        if th.is_some() {
            rest = &rest[2..];
        }
        out.push(Piece::Pattern { name, as_is, th: th.map(|t| t.1) });
        as_is = false;
    }
    if !text.is_empty() {
        out.push(Piece::Text(text));
    }
    out
}

fn ordinal(n: i64, upper: bool) -> &'static str {
    let s = match (n % 100, n % 10) {
        (11..=13, _) => 3,
        (_, 1) => 0,
        (_, 2) => 1,
        (_, 3) => 2,
        _ => 3,
    };
    if upper { ["ST", "ND", "RD", "TH"][s] } else { ["st", "nd", "rd", "th"][s] }
}

fn format_time(p: &Parts, format: &str) -> Res<String> {
    let mut out = String::new();
    let tod = if p.span { p.us } else { p.us.rem_euclid(DAY_US) };
    let (h, mi, s) = (tod / 3_600_000_000, (tod / 60_000_000 % 60).abs(), (tod / 1_000_000 % 60).abs());
    let frac = (tod % 1_000_000).abs();
    let shown = if p.y > 0 { p.y } else { 1 - p.y };
    let weekday = (p.days + 4).rem_euclid(7);
    for piece in pieces(format) {
        let (name, as_is, th) = match piece {
            Piece::Text(t) => {
                out.push_str(&t);
                continue;
            }
            Piece::Pattern { name, as_is, th } => (name, as_is, th),
        };
        // A number with so many digits, or a word with so many letters.
        let mut number = |n: i64, width: usize| {
            out += &if as_is { n.to_string() } else { format!("{n:0width$}") };
            if let Some(upper) = th {
                out += ordinal(n, upper);
            }
        };
        let case = |w: &str, name: &str| {
            if name.chars().all(|c| !c.is_ascii_lowercase()) {
                w.to_uppercase()
            } else if name.starts_with(|c: char| c.is_ascii_uppercase()) {
                w.to_owned()
            } else {
                w.to_lowercase()
            }
        };
        let calendar = || {
            if p.span {
                return Err(pg_err("22007", "invalid format specification for an interval value")
                    .hint("Intervals are not tied to specific calendar dates."));
            }
            Ok(())
        };
        match name {
            "HH24" => number(h, 2),
            "HH" | "HH12" => number(if h % 12 == 0 { 12 } else { (h % 12).abs() }, 2),
            "MI" => number(mi, 2),
            "SS" => number(s, 2),
            "MS" | "FF3" => number(frac / 1000, 3),
            "US" | "FF6" => number(frac, 6),
            "FF1" => number(frac / 100_000, 1),
            "FF2" => number(frac / 10_000, 2),
            "FF4" => number(frac / 100, 4),
            "FF5" => number(frac / 10, 5),
            "SSSS" | "SSSSS" => number(tod / 1_000_000, 0),
            "AM" | "PM" | "am" | "pm" | "A.M." | "P.M." | "a.m." | "p.m." => {
                let w = if h % 24 >= 12 { "PM" } else { "AM" };
                let w = if name.contains('.') { format!("{}.{}.", &w[..1], &w[1..]) } else { w.to_owned() };
                out += &if name.starts_with(|c: char| c.is_ascii_lowercase()) { w.to_lowercase() } else { w };
            }
            "BC" | "AD" | "bc" | "ad" | "B.C." | "A.D." | "b.c." | "a.d." => {
                calendar()?;
                let w = if p.y > 0 { "AD" } else { "BC" };
                let w = if name.contains('.') { format!("{}.{}.", &w[..1], &w[1..]) } else { w.to_owned() };
                out += &if name.starts_with(|c: char| c.is_ascii_lowercase()) { w.to_lowercase() } else { w };
            }
            "Y,YYY" => {
                let text = format!("{},{:03}", shown / 1000, shown % 1000);
                out += &text;
            }
            "YYYY" => number(if p.span { p.y } else { shown }, 4),
            "YYY" => number(shown % 1000, 3),
            "YY" => number(shown % 100, 2),
            "Y" => number(shown % 10, 1),
            "IYYY" => number(iso_week(p.days).0, 4),
            "IYY" => number(iso_week(p.days).0 % 1000, 3),
            "IY" => number(iso_week(p.days).0 % 100, 2),
            "I" => number(iso_week(p.days).0 % 10, 1),
            "MONTH" | "Month" | "month" | "MON" | "Mon" | "mon" => {
                calendar()?;
                let w = MONTHS[(p.m - 1) as usize];
                let short = name.len() == 3;
                let w = case(if short { &w[..3] } else { w }, name);
                out += &if as_is || short { w } else { format!("{w:<9}") };
            }
            "DAY" | "Day" | "day" | "DY" | "Dy" | "dy" => {
                calendar()?;
                let w = DAYS[weekday as usize];
                let short = name.len() == 2;
                let w = case(if short { &w[..3] } else { w }, name);
                out += &if as_is || short { w } else { format!("{w:<9}") };
            }
            "MM" => number(p.m, 2),
            "DD" => number(p.d, 2),
            "DDD" => number(if p.span { p.d } else { p.days - days_from_civil(p.y, 1, 1) + 1 }, 3),
            "IDDD" => {
                let (y, w) = iso_week(p.days);
                let _ = y;
                number((w - 1) * 7 + (weekday + 6) % 7 + 1, 3);
            }
            "D" => number(weekday + 1, 1),
            "ID" => number((weekday + 6) % 7 + 1, 1),
            "W" => number((p.d - 1) / 7 + 1, 1),
            "WW" => number((p.days - days_from_civil(p.y, 1, 1)) / 7 + 1, 2),
            "IW" => number(iso_week(p.days).1, 2),
            "CC" => number(if p.y > 0 { (p.y + 99) / 100 } else { (1 - p.y + 99) / 100 }, 2),
            "J" => number(p.days + 2_440_588, 0),
            "Q" => number((p.m - 1) / 3 + 1, 1),
            "RM" | "rm" => {
                let w = case(ROMAN[(p.m - 1).clamp(0, 11) as usize], name);
                out += &if as_is { w } else { format!("{w:<4}") };
            }
            "TZ" if let Some(at) = p.at => out += &zone::abbreviation(at),
            "tz" if let Some(at) = p.at => out += &zone::abbreviation(at).to_lowercase(),
            "TZH" | "TZM" | "OF" if let Some(at) = p.at => {
                let offset = zone::offset_at(at);
                let (sign, minutes) = (if offset < 0 { '-' } else { '+' }, offset.abs() / 60);
                out += &match name {
                    "TZH" => format!("{sign}{:02}", minutes / 60),
                    "TZM" => format!("{:02}", minutes % 60),
                    _ if minutes % 60 != 0 => format!("{sign}{:02}:{:02}", minutes / 60, minutes % 60),
                    _ => format!("{sign}{:02}", minutes / 60),
                };
            }
            _ => {}
        }
    }
    Ok(out)
}

/// Read a text by a format.
fn parse_time(text: &str, format: &str) -> Res<Value> {
    let bad = |what: &str| pg_err("22007", format!("invalid value \"{text}\" for \"{what}\""));
    let (mut y, mut m, mut d, mut h, mut mi, mut s, mut us) = (1i64, 1i64, 1i64, 0i64, 0i64, 0i64, 0i64);
    let (mut pm, mut bc, mut twelve, mut doy, mut offset) = (None, false, false, None, None::<i64>);
    let mut rest = text;
    let all = pieces(format);
    for (i, piece) in all.iter().enumerate() {
        let name = match piece {
            Piece::Text(t) => {
                // Separators match each other, and blanks any number of them.
                for c in t.chars() {
                    if c.is_alphanumeric() {
                        rest = rest.strip_prefix(c).unwrap_or_else(|| rest.get(1..).unwrap_or(""));
                    } else {
                        rest = rest.trim_start_matches(' ');
                        if rest.starts_with(|x: char| !x.is_alphanumeric() && !(x == '-' || x == '+') || x == c) {
                            rest = &rest[rest.chars().next().map_or(0, char::len_utf8)..];
                        }
                    }
                }
                continue;
            }
            Piece::Pattern { name, .. } => *name,
        };
        rest = rest.trim_start_matches(' ');
        if rest.is_empty() {
            break;
        }
        // Digits stop at the width of the pattern if another number follows at once.
        let packed = matches!(all.get(i + 1), Some(Piece::Pattern { .. }));
        let digits = |rest: &mut &str, width: usize| -> Res<i64> {
            let most = if packed || width < 4 { width } else { rest.len() };
            let n = rest.bytes().take(most).take_while(u8::is_ascii_digit).count();
            let (a, b) = rest.split_at(n);
            *rest = b;
            a.parse().map_err(|_| bad(name))
        };
        let word = |rest: &mut &str, list: &[&str], short: bool| -> Res<i64> {
            for (i, w) in list.iter().enumerate() {
                let w = if short { &w[..3] } else { w };
                if rest.get(..w.len()).is_some_and(|r| r.eq_ignore_ascii_case(w)) {
                    *rest = &rest[w.len()..];
                    return Ok(i as i64);
                }
            }
            Err(bad(name))
        };
        match name {
            "YYYY" | "IYYY" => y = digits(&mut rest, 4)?,
            "Y,YYY" => {
                let a = digits(&mut rest, 1)?;
                rest = rest.strip_prefix(',').unwrap_or(rest);
                y = a * 1000 + digits(&mut rest, 3)?;
            }
            "YYY" | "YY" | "Y" => {
                let n = digits(&mut rest, name.len())?;
                // The year nearest to 2020.
                y = match n {
                    0..70 => 2000 + n,
                    70..100 => 1900 + n,
                    100..520 => 2000 + n,
                    n => 1000 + n,
                };
            }
            "MM" => m = digits(&mut rest, 2)?,
            "DD" => d = digits(&mut rest, 2)?,
            "DDD" => doy = Some(digits(&mut rest, 3)?),
            "MONTH" | "Month" | "month" => m = word(&mut rest, &MONTHS, false)? + 1,
            "MON" | "Mon" | "mon" => m = word(&mut rest, &MONTHS, true)? + 1,
            "DAY" | "Day" | "day" => drop(word(&mut rest, &DAYS, false)?),
            "DY" | "Dy" | "dy" => drop(word(&mut rest, &DAYS, true)?),
            "HH24" => h = digits(&mut rest, 2)?,
            "HH" | "HH12" => {
                h = digits(&mut rest, 2)?;
                twelve = true;
            }
            "MI" => mi = digits(&mut rest, 2)?,
            "SS" => s = digits(&mut rest, 2)?,
            "MS" | "US" | "FF1" | "FF2" | "FF3" | "FF4" | "FF5" | "FF6" => {
                let width = match name {
                    "MS" => 3,
                    "US" => 6,
                    n => n[2..].parse().unwrap_or(6),
                };
                let before = rest.len();
                let n = digits(&mut rest, width)?;
                us = n * crate::numeric::pow10(6usize.saturating_sub(before - rest.len()));
            }
            "SSSS" | "SSSSS" => {
                let n = digits(&mut rest, 5)?;
                (h, mi, s) = (n / 3600, n / 60 % 60, n % 60);
            }
            "AM" | "PM" | "am" | "pm" | "A.M." | "P.M." | "a.m." | "p.m." => {
                let low = rest.to_ascii_lowercase();
                pm = Some(low.starts_with('p'));
                let n = if low[1..].starts_with('.') { 4 } else { 2 };
                rest = rest.get(n..).unwrap_or("");
            }
            "BC" | "AD" | "bc" | "ad" | "B.C." | "A.D." | "b.c." | "a.d." => {
                bc = rest.to_ascii_lowercase().starts_with('b');
                rest = rest.get(name.len()..).unwrap_or("");
            }
            "TZH" => {
                let sign = if rest.starts_with('-') { -1 } else { 1 };
                rest = rest.trim_start_matches(['+', '-']);
                offset = Some(sign * digits(&mut rest, 2)? * 3600);
            }
            "TZM" => {
                let hours = offset.unwrap_or(0);
                offset = Some(hours + if hours < 0 { -60 } else { 60 } * digits(&mut rest, 2)?);
            }
            other => fail!("0A000", "the pattern \"{other}\" is not supported by bloodpg for reading dates"),
        }
    }
    if twelve {
        if !(1..=12).contains(&h) {
            return Err(pg_err("22007", format!("hour \"{h}\" is invalid for the 12-hour clock")));
        }
        h = h % 12 + if pm == Some(true) { 12 } else { 0 };
    }
    if bc {
        y = 1 - y;
    }
    let range = || pg_err("22008", format!("date/time field value out of range: \"{text}\""));
    if !(-5000..=300_000).contains(&y) || !(1..=12).contains(&m) || h > 24 || mi > 59 || s > 59 || d < 1 {
        return Err(range());
    }
    let mut days = days_from_civil(y, m, 1);
    days += d - 1;
    if civil_from_days(days) != (y, m, d) || days.abs() > MAX_TS_DAYS {
        return Err(range());
    }
    if let Some(n) = doy {
        days = days_from_civil(y, 1, 1) + n - 1;
    }
    let shown = days * DAY_US + (h * 3600 + mi * 60 + s) * 1_000_000 + us;
    Ok(Value::TsTz(offset.map_or_else(|| zone::from_local(shown), |o| shown - o * 1_000_000)))
}

/// `to_number('1,234.5', '9G999D9')`: digits, sign and point count, everything else is skipped.
fn parse_number(text: &str, format: &str) -> Res<Value> {
    let (mut out, mut minus) = (String::new(), text.contains('-') || text.contains('<'));
    let places = format.to_ascii_uppercase();
    let fraction =
        places.split(['.', 'D']).nth(1).map_or(0, |f| f.bytes().filter(|c| matches!(c, b'0' | b'9')).count());
    let mut seen = None;
    for c in text.chars() {
        match c {
            '0'..='9' if seen.is_none_or(|n| n < fraction) => {
                out.push(c);
                seen = seen.map(|n| n + 1);
            }
            '.' if seen.is_none() && places.contains(['.', 'D']) => {
                out.push('.');
                seen = Some(0);
            }
            _ => {}
        }
    }
    minus &= !out.is_empty();
    if out.trim_matches('.').is_empty() {
        fail!("22P02", "invalid input syntax for type numeric: \" \"");
    }
    let out = if minus { format!("-{out}") } else { out };
    coerce(Value::text(out), TypeId::Numeric)
}

/// Time of day plus or minus an interval, difference of two times, date plus time.
fn time_math(v: &[Value]) -> Res<Value> {
    let number = |i: usize| v[i].as_i64().unwrap_or(0);
    let (sign, tl, tr) = (number(2), number(3), number(4));
    let is_time = |t: i64| matches!(t, 1083 | 1266);
    let bad = || pg_err("42883", "operator does not exist for these types of times");
    let parts = |v: &Value| time_parts(v.to_str().as_str()).ok_or_else(bad);
    if is_time(tl) && is_time(tr) {
        if sign > 0 {
            return Err(bad());
        }
        let ((a, oa), (b, ob)) = (parts(&v[0])?, parts(&v[1])?);
        return Ok(Value::Interval(Interval { us: a - b - (oa - ob) * 1_000_000, ..Interval::default() }));
    }
    let (time, other, zoned) = if is_time(tl) { (&v[0], &v[1], tl == 1266) } else { (&v[1], &v[0], tr == 1266) };
    let (us, offset) = parts(time)?;
    if let Value::Date(d) = other {
        if sign < 0 {
            return Err(bad());
        }
        let Value::Ts(day) = coerce(Value::Date(*d), TypeId::Timestamp)? else { return Ok(Value::Null) };
        let sum = if is_infinite(day) { Some(day) } else { day.checked_add(us) };
        return sum.map(Value::Ts).ok_or_else(|| pg_err("22008", "timestamp out of range"));
    }
    let iv = interval(other)?;
    let us = (us + sign * iv.us.rem_euclid(DAY_US)).rem_euclid(DAY_US);
    Ok(Value::text(time_text(us, zoned.then_some(offset))))
}

fn timezone(zone: &Value, v: &Value) -> Res<Value> {
    let zone = match zone {
        Value::Interval(iv) => Arc::new(zone::Zone::fixed(iv.us / 1_000_000, "")),
        z => zone::find(z.to_str().as_str())?,
    };
    Ok(match v {
        Value::TsTz(us) if is_infinite(*us) => Value::Ts(*us),
        Value::Ts(us) if is_infinite(*us) => Value::TsTz(*us),
        Value::TsTz(us) => Value::Ts(us + zone.offset(us.div_euclid(1_000_000)) * 1_000_000),
        // A time without a zone is meant as one of this zone.
        Value::Ts(us) => Value::TsTz(us - zone.offset_of_local(us.div_euclid(1_000_000)) * 1_000_000),
        Value::Date(_) => return timezone_of_date(&zone, v),
        Value::Text(s) => {
            if let Some((us, offset)) = time_parts(s.as_str()) {
                let to = zone.offset(crate::session::now_us() / 1_000_000);
                let us = (us + (to - offset) * 1_000_000).rem_euclid(DAY_US);
                return Ok(Value::text(time_text(us, Some(to))));
            }
            let Value::TsTz(us) = coerce(v.clone(), TypeId::Timestamptz)? else { return Ok(Value::Null) };
            Value::Ts(us + zone.offset(us.div_euclid(1_000_000)) * 1_000_000)
        }
        _ => fail!("42883", "function timezone does not exist with these arguments"),
    })
}

fn timezone_of_date(zone: &zone::Zone, v: &Value) -> Res<Value> {
    let us = moment(v)?;
    Ok(Value::Ts(if is_infinite(us) { us } else { us + zone.offset(us.div_euclid(1_000_000)) * 1_000_000 }))
}

fn make_days(y: i64, m: i64, d: i64) -> Res<i64> {
    let bad = || pg_err("22008", format!("date field value out of range: {y}-{m:02}-{d:02}"));
    if y == 0 || !(1..=12).contains(&m) || !(1..=31).contains(&d) || y.unsigned_abs() > 5_000_000 {
        return Err(bad());
    }
    let y = if y < 0 { y + 1 } else { y };
    let days = days_from_civil(y, m, d);
    if civil_from_days(days) == (y, m, d) { Ok(days) } else { Err(bad()) }
}

fn make_clock(h: i64, m: i64, s: f64) -> Res<i64> {
    let whole = (0..24).contains(&h) && (0..60).contains(&m) && (0.0..=60.0).contains(&s);
    if !whole && !(h == 24 && m == 0 && s == 0.0) {
        fail!("22008", "time field value out of range: {h}:{m:02}:{s:02}");
    }
    Ok((h * 3600 + m * 60) * 1_000_000 + (s * 1e6).round() as i64)
}

/// Call a function about times; `None` if it is none of these.
pub fn call(func: Func, name: &str, v: &[Value]) -> Res<Option<Value>> {
    let no = || pg_err("42883", format!("function {name} does not exist with these arguments"));
    let int = |i: usize| v.get(i).and_then(Value::as_i64).ok_or_else(no);
    let float = |i: usize| v.get(i).and_then(Value::as_f64).ok_or_else(no);
    let text = |i: usize| v[i].to_text();
    Ok(Some(match func {
        Func::ToChar => match &v[0] {
            Value::Int(_) | Value::Num(_) | Value::Float(_) => Value::text(crate::numfmt::to_char(&v[0], &text(1))?),
            Value::Interval(iv) => {
                let us = iv.us;
                let p = Parts {
                    y: i64::from(iv.months / 12),
                    m: i64::from(iv.months % 12),
                    d: i64::from(iv.days),
                    days: 0,
                    us,
                    at: None,
                    span: true,
                };
                Value::text(format_time(&p, &text(1))?)
            }
            x => {
                let us = clock(x)?;
                if is_infinite(us) {
                    return Ok(Some(Value::text(if us > 0 { "infinity" } else { "-infinity" })));
                }
                let days = us.div_euclid(DAY_US);
                let (y, m, d) = civil_from_days(days);
                let at = if matches!(x, Value::TsTz(_) | Value::Date(_)) { Some(moment(x)?) } else { None };
                Value::text(format_time(&Parts { y, m, d, days, us, at, span: false }, &text(1))?)
            }
        },
        Func::ToDate => coerce(parse_time(&text(0), &text(1))?, TypeId::Date)?,
        Func::ToTimestamp if v.len() == 2 => parse_time(&text(0), &text(1))?,
        Func::ToTimestamp => {
            let s = float(0)?;
            if s.is_infinite() {
                return Ok(Some(Value::TsTz(if s > 0.0 { i64::MAX } else { i64::MIN })));
            }
            if s.is_nan() || s.abs() > MAX_TS_DAYS as f64 * 86_400.0 {
                return Err(out_of_range("timestamp"));
            }
            Value::TsTz((s * 1e6).round_ties_even() as i64)
        }
        Func::ToNumber => parse_number(&text(0), &text(1))?,
        Func::Timezone => timezone(&v[0], &v[1])?,
        Func::Periods => {
            if v.iter().any(Value::is_null) {
                return Ok(Some(Value::Null));
            }
            // The end can be a length, and both ends can be in either order.
            let period = |a: &Value, b: &Value| -> Res<(i64, i64)> {
                let from = moment(a)?;
                let to = match (a, b) {
                    (Value::TsTz(us), Value::Interval(iv)) => shifted(*us, *iv, true)?,
                    (_, Value::Interval(iv)) => zone::from_local(shifted(instant(a)?, *iv, false)?),
                    _ => moment(b)?,
                };
                Ok((from.min(to), from.max(to)))
            };
            let ((a, b), (c, d)) = (period(&v[0], &v[1])?, period(&v[2], &v[3])?);
            Value::Bool(a == c || if a > c { a < d } else { c < b })
        }
        Func::DateTrunc if v.len() == 3 => {
            let zone = zone::find(&text(2))?;
            let local = timezone(&v[2], &coerce(v[1].clone(), TypeId::Timestamptz)?)?;
            let cut = instant(&date_trunc(&text(0), &local)?)?;
            Value::TsTz(if is_infinite(cut) {
                cut
            } else {
                cut - zone.offset_of_local(cut.div_euclid(1_000_000)) * 1_000_000
            })
        }
        Func::Age => {
            let (a, b) = if v.len() == 2 {
                (clock(&v[0])?, clock(&v[1])?)
            } else {
                let today = zone::to_local(crate::session::now_us()).div_euclid(DAY_US) * DAY_US;
                (today, clock(&v[0])?)
            };
            if is_infinite(a) || is_infinite(b) {
                return Err(pg_err("22008", "interval out of range: bloodpg has no infinite intervals"));
            }
            Value::Interval(age(a, b).ok_or_else(|| out_of_range("interval"))?)
        }
        Func::MakeDate => Value::Date(make_days(int(0)?, int(1)?, int(2)?)?),
        Func::MakeTime => Value::text(time_text(make_clock(int(0)?, int(1)?, float(2)?)?, None)),
        Func::MakeTimestamp | Func::MakeTimestamptz => {
            let days = i128::from(make_days(int(0)?, int(1)?, int(2)?)?);
            let us = days * i128::from(DAY_US) + i128::from(make_clock(int(3)?, int(4)?, float(5)?)?);
            let us = i64::try_from(us).ok().filter(|us| !is_infinite(*us)).ok_or_else(|| out_of_range("timestamp"))?;
            match (func, v.get(6)) {
                (Func::MakeTimestamptz, Some(z)) => timezone(z, &Value::Ts(us))?,
                (Func::MakeTimestamptz, None) => Value::TsTz(zone::from_local(us)),
                _ => Value::Ts(us),
            }
        }
        Func::MakeInterval => {
            let part = |i: usize| if i < v.len() { int(i).map(i128::from) } else { Ok(0) };
            let small = |n: i128| i32::try_from(n).map_err(|_| out_of_range("interval"));
            let secs = if v.len() > 6 { float(6)? } else { 0.0 };
            if !secs.is_finite() {
                return Err(out_of_range("interval"));
            }
            let us = (part(4)? * 3600 + part(5)? * 60) * 1_000_000 + (secs * 1e6).round() as i128;
            Value::Interval(Interval {
                months: small(part(0)? * 12 + part(1)?)?,
                days: small(part(2)? * 7 + part(3)?)?,
                us: i64::try_from(us).map_err(|_| out_of_range("interval"))?,
            })
        }
        Func::JustifyDays => Value::Interval(interval(&v[0])?.justify(false, true)),
        Func::JustifyHours => Value::Interval(interval(&v[0])?.justify(true, false)),
        Func::JustifyInterval => Value::Interval(interval(&v[0])?.justify(true, true)),
        Func::DateBin => {
            let iv = interval(&v[0])?;
            if iv.months != 0 {
                fail!("0A000", "timestamps cannot be binned into intervals containing months or years");
            }
            let step = i128::from(iv.days) * i128::from(DAY_US) + i128::from(iv.us);
            if step <= 0 {
                fail!("22008", "stride must be greater than zero");
            }
            let plain = matches!(v[1], Value::Ts(_));
            let (us, origin) = if plain { (instant(&v[1])?, clock(&v[2])?) } else { (moment(&v[1])?, moment(&v[2])?) };
            if is_infinite(us) {
                return Ok(Some(v[1].clone()));
            }
            let (us, origin) = (i128::from(us), i128::from(origin));
            let cut = origin + (us - origin).div_euclid(step) * step;
            let cut = i64::try_from(cut).map_err(|_| out_of_range("timestamp"))?;
            if plain { Value::Ts(cut) } else { Value::TsTz(cut) }
        }
        Func::IsFinite => Value::Bool(match &v[0] {
            Value::Interval(_) => true,
            x => !is_infinite(instant(x)?),
        }),
        Func::TimeMath => time_math(v)?,
        _ => return Ok(None),
    }))
}

/// A timestamp shifted by an interval; `zoned`: a moment, for which the days are those of the session's clocks.
pub fn shifted(us: i64, iv: Interval, zoned: bool) -> Res<i64> {
    let to = if zoned { add_to_moment(us, iv, false) } else { add_interval(us, iv, false) };
    to.ok_or_else(|| out_of_range("timestamp"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> Value {
        coerce(Value::text(s), TypeId::Timestamp).unwrap()
    }

    fn show(r: Res<Option<Value>>) -> String {
        match r {
            Ok(Some(v)) => v.to_text(),
            Ok(None) => "none".into(),
            Err(e) => e.code.into(),
        }
    }

    #[test]
    fn dates_in_a_format() {
        let t = ts("2024-02-05 15:04:05.678");
        for (f, want) in [
            ("YYYY-MM-DD HH24:MI:SS", "2024-02-05 15:04:05"),
            ("DD Mon YYYY", "05 Feb 2024"),
            ("FMDay, FMDDth FMMonth", "Monday, 5th February"),
            ("Day|MONTH|dy", "Monday   |FEBRUARY |mon"),
            ("HH12:MI AM", "03:04 PM"),
            ("MS US", "678 678000"),
            ("IYYY-\"W\"IW-ID", "2024-W06-1"),
            ("Q DDD WW W D J", "1 036 06 1 2 2460346"),
            ("YY Y,YYY", "24 2,024"),
            ("yyyy-mm-dd", "2024-02-05"),
        ] {
            assert_eq!(show(call(Func::ToChar, "to_char", &[t.clone(), Value::text(f)])), want, "{f}");
        }
    }

    #[test]
    fn reading() {
        let f = |func, a: &str, b: &str| show(call(func, "f", &[Value::text(a), Value::text(b)]));
        assert_eq!(f(Func::ToDate, "05 Dec 2000", "DD Mon YYYY"), "2000-12-05");
        assert_eq!(f(Func::ToDate, "20240229", "YYYYMMDD"), "2024-02-29");
        assert_eq!(f(Func::ToDate, "2023-02-30", "YYYY-MM-DD"), "22008");
        assert_eq!(f(Func::ToTimestamp, "2024-01-02 03:04:05 PM", "YYYY-MM-DD HH:MI:SS AM"), "2024-01-02 15:04:05+00");
        assert_eq!(f(Func::ToNumber, "-12,345.67", "99G999D99"), "-12345.67");
        assert_eq!(f(Func::ToNumber, "abc", "999"), "22P02");
    }

    #[test]
    fn times_and_intervals() {
        let iv = |s: &str| Value::Interval(crate::datetime::parse_interval(s).unwrap());
        let n = Value::Int;
        assert_eq!(show(call(Func::Age, "age", &[ts("2001-04-10"), ts("1957-06-13")])), "43 years 9 mons 27 days");
        assert_eq!(show(call(Func::MakeDate, "f", &[n(2013), n(7), n(15)])), "2013-07-15");
        assert_eq!(show(call(Func::MakeTime, "f", &[n(8), n(15), Value::Float(23.5)])), "08:15:23.5");
        let parts = [n(0), n(0), n(0), n(10), n(2)];
        assert_eq!(show(call(Func::MakeInterval, "f", &parts)), "10 days 02:00:00");
        assert_eq!(show(call(Func::JustifyInterval, "f", &[iv("1 mon -1 hour")])), "29 days 23:00:00");
        assert_eq!(show(call(Func::JustifyHours, "f", &[iv("50 hours 10 minutes")])), "2 days 02:10:00");
        let bin = [iv("15 minutes"), ts("2020-02-11 15:44:17"), ts("2001-01-01")];
        assert_eq!(show(call(Func::DateBin, "f", &bin)), "2020-02-11 15:30:00");
        let add = [Value::text("23:30:00"), iv("1 hour"), n(1), n(1083), n(1186)];
        assert_eq!(show(call(Func::TimeMath, "f", &add)), "00:30:00");
        let less = [Value::text("03:00:00"), Value::text("04:30:00"), n(-1), n(1083), n(1083)];
        assert_eq!(show(call(Func::TimeMath, "f", &less)), "-01:30:00");
        let there = call(Func::Timezone, "f", &[Value::text("+02"), ts("2024-01-01 12:00")]);
        assert_eq!(show(there), "2024-01-01 14:00:00+00");
    }
}
