//! Dates, timestamps and intervals. Days and microseconds count from 1970-01-01, in the proleptic Gregorian calendar.

use crate::bytes::push_u64;
use crate::numeric::{Dec, scaled_text};
use crate::zone;

pub const DAY_US: i64 = 86_400_000_000;
/// `infinity` as a date; as a timestamp it is the largest `i64`.
pub const DATE_INF: i64 = 2_147_483_647;
pub const DATE_NEG_INF: i64 = -2_147_483_648;
/// Dates further away do not fit into a timestamp.
pub const MAX_TS_DAYS: i64 = 106_751_990;

/// Year, month and day. The year 0 is 1 BC.
pub fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, doy - (153 * mp + 2) / 5 + 1)
}

pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = y - i64::from(m <= 2);
    let (era, yoe) = (y.div_euclid(400), y.rem_euclid(400));
    let mp = if m > 2 { m - 3 } else { m + 9 };
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + (153 * mp + 2) / 5 + d - 1 - 719_468
}

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        4 | 6 | 9 | 11 => 30,
        2 if y % 4 == 0 && y % 100 != 0 || y % 400 == 0 => 29,
        2 => 28,
        _ => 31,
    }
}

#[inline]
fn push_two(out: &mut Vec<u8>, v: i64) {
    out.extend_from_slice(&[b'0' + (v / 10 % 10) as u8, b'0' + (v % 10) as u8]);
}

fn push_ymd(days: i64, out: &mut Vec<u8>) -> i64 {
    let (y, m, d) = civil_from_days(days);
    let shown = if y <= 0 { 1 - y } else { y };
    if shown >= 10_000 {
        push_u64(out, shown.unsigned_abs());
    } else {
        push_two(out, shown / 100);
        push_two(out, shown % 100);
    }
    out.push(b'-');
    push_two(out, m);
    out.push(b'-');
    push_two(out, d);
    y
}

/// Append `YYYY-MM-DD[ BC]` or `infinity`.
pub fn push_date(days: i64, out: &mut Vec<u8>) {
    if days >= DATE_INF {
        out.extend_from_slice(b"infinity");
    } else if days <= DATE_NEG_INF {
        out.extend_from_slice(b"-infinity");
    } else if push_ymd(days, out) <= 0 {
        out.extend_from_slice(b" BC");
    }
}

/// Append `HH:MM:SS[.ffffff]` for microseconds of a day.
fn push_time(us: i64, out: &mut Vec<u8>) {
    push_two(out, us / 3_600_000_000);
    out.push(b':');
    push_two(out, us / 60_000_000 % 60);
    out.push(b':');
    push_two(out, us / 1_000_000 % 60);
    let mut frac = us % 1_000_000;
    if frac > 0 {
        out.push(b'.');
        let mut unit = 100_000;
        while frac > 0 {
            out.push(b'0' + (frac / unit) as u8);
            frac %= unit;
            unit /= 10;
        }
    }
}

/// Append `YYYY-MM-DD HH:MM:SS[.ffffff][+00][ BC]` or `infinity`; `zoned`: as the clocks of the session show it.
pub fn push_timestamp(us: i64, zoned: bool, out: &mut Vec<u8>) {
    if us == i64::MAX || us == i64::MIN {
        out.extend_from_slice(if us > 0 { b"infinity" } else { b"-infinity" });
        return;
    }
    let offset = zoned.then(|| zone::offset_at(us));
    let us = us + offset.unwrap_or(0) * 1_000_000;
    let y = push_ymd(us.div_euclid(DAY_US), out);
    out.push(b' ');
    push_time(us.rem_euclid(DAY_US), out);
    if let Some(offset) = offset {
        push_offset(offset, out);
    }
    if y <= 0 {
        out.extend_from_slice(b" BC");
    }
}

/// `+00`, `-03:30` and, for times of long ago, `+00:53:28`.
fn push_offset(offset: i64, out: &mut Vec<u8>) {
    out.push(if offset < 0 { b'-' } else { b'+' });
    let a = offset.abs();
    push_two(out, a / 3600);
    if a % 3600 != 0 {
        out.push(b':');
        push_two(out, a / 60 % 60);
        if a % 60 != 0 {
            out.push(b':');
            push_two(out, a % 60);
        }
    }
}

/// What an ISO date or time says.
enum Moment {
    Infinity,
    NegInfinity,
    /// Days, microseconds of the day, and the distance to UTC in seconds if it says one.
    At(i64, i64, Option<i64>),
}

struct Scan<'a>(&'a [u8]);

impl Scan<'_> {
    /// Between `least` and `most` digits.
    fn number(&mut self, least: usize, most: usize) -> Option<i64> {
        let n = self.0.iter().take(most).take_while(|c| c.is_ascii_digit()).count();
        if n < least {
            return None;
        }
        let v = self.0[..n].iter().fold(0, |v, c| v * 10 + i64::from(c - b'0'));
        self.0 = &self.0[n..];
        Some(v)
    }

    fn eat(&mut self, c: u8) -> bool {
        let hit = self.0.first() == Some(&c);
        if hit {
            self.0 = &self.0[1..];
        }
        hit
    }
}

/// Read ISO 8601 as PostgreSQL writes it. Anything else is `None`, never a guess.
fn parse_iso(raw: &[u8]) -> Option<Moment> {
    let blank = |b: &u8| matches!(b, b' ' | b'\t');
    let from = raw.iter().position(|b| !blank(b))?;
    let to = raw.iter().rposition(|b| !blank(b))? + 1;
    let mut b = &raw[from..to];
    if b.eq_ignore_ascii_case(b"infinity") || b.eq_ignore_ascii_case(b"+infinity") {
        return Some(Moment::Infinity);
    }
    if b.eq_ignore_ascii_case(b"-infinity") {
        return Some(Moment::NegInfinity);
    }
    if b.eq_ignore_ascii_case(b"epoch") {
        return Some(Moment::At(0, 0, Some(0)));
    }
    let bc = b.len() > 3 && b[b.len() - 3..].eq_ignore_ascii_case(b" bc");
    if bc {
        b = &b[..b.len() - 3];
    }
    let mut s = Scan(b);
    let y = s.number(4, 7)?;
    let m = s.eat(b'-').then(|| s.number(1, 2))??;
    let d = s.eat(b'-').then(|| s.number(1, 2))??;
    if y < 1 {
        return None;
    }
    let y = if bc { 1 - y } else { y };
    if !(1..=12).contains(&m) || d < 1 || d > days_in_month(y, m) {
        return None;
    }
    let days = days_from_civil(y, m, d);
    if s.0.is_empty() {
        return Some(Moment::At(days, 0, None));
    }
    if !(s.eat(b' ') || s.eat(b'T') || s.eat(b't')) {
        return None;
    }
    let us = parse_clock(&mut s)?;
    if s.0.len() > 1 {
        s.eat(b' ');
    }
    Some(Moment::At(days, us, parse_zone(&mut s, days * 86_400 + us.div_euclid(1_000_000))?))
}

/// The other ways to write a date that PostgreSQL reads with its usual settings (`ISO, MDY`): `Jan 5 2024`,
/// `5-Jan-2024`, `01/05/2024`, `20240105`, each possibly with a time and a zone, and `today` and its relatives.
fn parse_loose(raw: &[u8]) -> Option<Moment> {
    const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
    const LONG: [&str; 12] = [
        "january",
        "february",
        "march",
        "april",
        "may",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
    ];
    const DAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];
    let mut text = std::str::from_utf8(raw).ok()?.trim_ascii().to_ascii_lowercase();
    // `20240105T103000`
    if text.as_bytes().get(8) == Some(&b't') && text.as_bytes()[..8].iter().all(u8::is_ascii_digit) {
        text.replace_range(8..9, " ");
    }
    let now = || crate::session::now_us();
    let now = || zone::to_local(now());
    let today = || now().div_euclid(DAY_US);
    match text.as_str() {
        "now" => return Some(Moment::At(today(), now().rem_euclid(DAY_US), None)),
        "today" => return Some(Moment::At(today(), 0, None)),
        "tomorrow" => return Some(Moment::At(today() + 1, 0, None)),
        "yesterday" => return Some(Moment::At(today() - 1, 0, None)),
        _ => {}
    }
    let (mut month, mut numbers, mut clock, mut offset) = (None, Vec::<(i64, usize)>::new(), None, None);
    let (mut slashes, mut region) = (false, None);
    for w in text.split([' ', ',']).filter(|w| !w.is_empty()) {
        if w.contains(':') {
            let mut s = Scan(w.as_bytes());
            clock = Some(parse_clock(&mut s)?);
            if !s.0.is_empty() {
                offset = Some(parse_offset(&mut s)?);
            }
            continue;
        }
        if clock.is_some() && w.starts_with(['+', '-']) {
            offset = Some(parse_offset(&mut Scan(w.as_bytes()))?);
            continue;
        }
        if let Some(own) = zone::abbreviated(w) {
            offset = Some(own);
            continue;
        }
        if w.contains('/') && w.starts_with(|c: char| c.is_ascii_alphabetic()) {
            region = Some(zone::find(w).ok()?);
            continue;
        }
        if clock.is_none()
            && matches!(numbers.as_slice(), [(_, 8)])
            && matches!(w.len(), 4 | 6)
            && let Ok(n) = w.parse::<i64>()
        {
            // `20240105 103000`
            let n = if w.len() == 4 { n * 100 } else { n };
            let (h, mi, s) = (n / 10_000, n / 100 % 100, n % 100);
            if h > 23 || mi > 59 || s > 59 {
                return None;
            }
            clock = Some((h * 3600 + mi * 60 + s) * 1_000_000);
            continue;
        }
        if matches!(w, "am" | "pm") {
            let us = clock?;
            let hour = us / 3_600_000_000;
            if !(1..=12).contains(&hour) {
                return None;
            }
            clock = Some(us - hour * 3_600_000_000 + (hour % 12 + if w == "pm" { 12 } else { 0 }) * 3_600_000_000);
            continue;
        }
        let parts: Vec<&str> = w.split(['-', '/', '.']).collect();
        slashes |= parts.len() == 3 && !w.contains('-');
        for p in parts {
            if let Some(m) = MONTHS.iter().position(|m| *m == p).or_else(|| LONG.iter().position(|m| *m == p)) {
                month = Some(m as i64 + 1);
            } else if p.len() >= 3 && DAYS.iter().any(|d| p.starts_with(d)) && p.bytes().all(|b| b.is_ascii_lowercase())
            {
                // The day of the week says nothing new.
            } else {
                let p = ["st", "nd", "rd", "th"].iter().find_map(|e| p.strip_suffix(e)).unwrap_or(p);
                if p.is_empty() || p.len() > 8 || !p.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                numbers.push((p.parse().ok()?, p.len()));
            }
        }
    }
    let year = |(n, len): (i64, usize)| match len {
        // Two digits are a year between 1970 and 2069.
        1 | 2 => Some(if n < 70 { 2000 + n } else { 1900 + n }),
        3 | 4 => Some(n),
        _ => None,
    };
    let (y, m, d) = match (month, numbers.as_slice()) {
        (None, [(n, 8)]) => (n / 10_000, n / 100 % 100, n % 100),
        (None, [(n, 6)]) => (year((n / 10_000, 2))?, n / 100 % 100, n % 100),
        // The year stands in front if it is written in full, and otherwise behind month and day.
        (None, [a, b, c]) if a.1 > 2 => (a.0, b.0, c.0),
        (None, [a, b, c]) if slashes || c.1 > 2 => match zone::order() {
            zone::Order::Mdy => (year(*c)?, a.0, b.0),
            zone::Order::Dmy => (year(*c)?, b.0, a.0),
            zone::Order::Ymd => (year(*a)?, b.0, c.0),
        },
        (Some(m), [a, b]) if a.1 > 2 => (a.0, m, b.0),
        (Some(m), [a, b]) => (year(*b)?, m, a.0),
        _ => return None,
    };
    if y < 1 || !(1..=12).contains(&m) || d < 1 || d > days_in_month(y, m) {
        return None;
    }
    let (days, us) = (days_from_civil(y, m, d), clock.unwrap_or(0));
    let named = region.map(|z| z.offset_of_local(days * 86_400 + us.div_euclid(1_000_000)));
    Some(Moment::At(days, us, offset.or(named)))
}

/// `HH:MM[:SS[.fraction]]` in microseconds.
fn parse_clock(s: &mut Scan) -> Option<i64> {
    let hh = s.number(1, 2)?;
    let mi = s.eat(b':').then(|| s.number(2, 2))??;
    let (mut ss, mut frac) = (0, 0);
    if s.eat(b':') {
        ss = s.number(2, 2)?;
        if s.eat(b'.') {
            let n = s.0.iter().take_while(|c| c.is_ascii_digit()).count();
            let mut unit = 100_000;
            for (i, c) in s.0[..n].iter().enumerate() {
                let d = i64::from(c - b'0');
                // The seventh digit rounds.
                frac += if i < 6 { d * unit } else { i64::from(i == 6 && d >= 5) };
                unit /= 10;
            }
            s.0 = &s.0[n..];
        }
    }
    if hh > 24 || mi > 59 || ss > 60 || hh == 24 && (mi > 0 || ss > 0 || frac > 0) {
        return None;
    }
    Some((hh * 3600 + mi * 60 + ss) * 1_000_000 + frac)
}

/// The rest of a timestamp: nothing, the name of a zone, or a distance to UTC. `local` are its seconds without that.
fn parse_zone(s: &mut Scan, local: i64) -> Option<Option<i64>> {
    if s.0.is_empty() {
        return Some(None);
    }
    if s.0[0].is_ascii_alphabetic() && s.0.len() > 1 {
        let name = std::str::from_utf8(s.0).ok()?;
        return Some(Some(zone::find(name).ok()?.offset_of_local(local)));
    }
    parse_offset(s).map(Some)
}

/// `Z` or `+HH[[:]MM[:SS]]`; nothing is UTC.
fn parse_offset(s: &mut Scan) -> Option<i64> {
    if s.0.is_empty() || [b"z".as_slice(), b"utc", b"gmt"].iter().any(|n| s.0.eq_ignore_ascii_case(n)) {
        return Some(0);
    }
    let sign = if s.eat(b'+') { 1 } else { s.eat(b'-').then_some(-1)? };
    let zh = s.number(2, 2)?;
    let (mut zm, mut zs) = (0, 0);
    if !s.0.is_empty() {
        s.eat(b':');
        zm = s.number(2, 2)?;
        if s.eat(b':') {
            zs = s.number(2, 2)?;
        }
    }
    if !s.0.is_empty() || zh > 15 || zm > 59 || zs > 59 {
        return None;
    }
    Some(sign * (zh * 3600 + zm * 60 + zs))
}

/// Days of a date, which may have a time behind it.
pub fn parse_date(raw: &[u8]) -> Option<i64> {
    match parse_iso(raw).or_else(|| parse_loose(raw))? {
        Moment::Infinity => Some(DATE_INF),
        Moment::NegInfinity => Some(DATE_NEG_INF),
        Moment::At(days, ..) => (days > DATE_NEG_INF && days < DATE_INF).then_some(days),
    }
}

/// Microseconds of a timestamp. `timestamp` ignores a distance to UTC, `timestamptz` applies it; without one, the clocks
/// of the session are meant.
pub fn parse_timestamp(raw: &[u8], zoned: bool) -> Option<i64> {
    match parse_iso(raw).or_else(|| parse_loose(raw))? {
        Moment::Infinity => Some(i64::MAX),
        Moment::NegInfinity => Some(i64::MIN),
        Moment::At(days, ..) if days.abs() > MAX_TS_DAYS => None,
        Moment::At(days, us, _) if !zoned => Some(days * DAY_US + us),
        Moment::At(days, us, Some(offset)) => Some(days * DAY_US + us - offset * 1_000_000),
        Moment::At(days, us, None) => Some(zone::from_local(days * DAY_US + us)),
    }
}

/// An interval of PostgreSQL: months and days stay apart because their length varies.
#[derive(Clone, Copy, Debug, Default)]
pub struct Interval {
    pub months: i32,
    pub days: i32,
    pub us: i64,
}

/// Parts of an interval while it is put together; fractions of a month or day go to the next smaller unit.
#[derive(Default)]
struct Parts {
    months: f64,
    days: f64,
    us: f64,
    exact_us: i64,
}

impl Parts {
    /// Add `n` units of this many months, days or microseconds.
    fn add(&mut self, n: &Dec, (months, days, us): (i64, i64, i64)) -> Option<()> {
        if us != 0 {
            self.exact_us = self.exact_us.checked_add(n.mul(&Dec::from_i64(us)).round(0).to_i64()?)?;
            return Some(());
        }
        let x = n.to_f64();
        if x.abs() > 2e9 {
            return None;
        }
        if months != 0 {
            let m = x * months as f64;
            self.months += m.trunc();
            // Whole years have no fraction that could get lost: 1.5 years are 18 months.
            let rest = (m - m.trunc()) * 30.0;
            self.days += rest.trunc();
            self.us += ((rest - rest.trunc()) * DAY_US as f64).round();
        } else {
            let d = x * days as f64;
            self.days += d.trunc();
            self.us += ((d - d.trunc()) * DAY_US as f64).round();
        }
        Some(())
    }

    fn whole(&self) -> Option<Interval> {
        let small = |x: f64| (x.abs() < 2_147_483_648.0).then_some(x as i32);
        if self.us.abs() > 9e18 {
            return None;
        }
        Some(Interval {
            months: small(self.months)?,
            days: small(self.days)?,
            us: self.exact_us.checked_add(self.us as i64)?,
        })
    }
}

fn interval_unit(unit: &str) -> Option<(i64, i64, i64)> {
    Some(match unit {
        "millennium" | "millennia" | "millenniums" | "mil" | "mils" => (12_000, 0, 0),
        "century" | "centuries" | "c" | "cent" => (1200, 0, 0),
        "decade" | "decades" | "dec" | "decs" => (120, 0, 0),
        "year" | "years" | "y" | "yr" | "yrs" => (12, 0, 0),
        "mon" | "mons" | "month" | "months" => (1, 0, 0),
        "week" | "weeks" | "w" => (0, 7, 0),
        "day" | "days" | "d" => (0, 1, 0),
        "hour" | "hours" | "h" | "hr" | "hrs" => (0, 0, 3_600_000_000),
        "minute" | "minutes" | "m" | "min" | "mins" => (0, 0, 60_000_000),
        "second" | "seconds" | "s" | "sec" | "secs" => (0, 0, 1_000_000),
        "millisecond" | "milliseconds" | "ms" | "msec" | "msecs" => (0, 0, 1000),
        "microsecond" | "microseconds" | "us" | "usec" | "usecs" => (0, 0, 1),
        _ => return None,
    })
}

/// `P1Y2M3DT4H5M6.7S`, as ISO 8601 writes it.
fn iso_interval(s: &str) -> Option<Interval> {
    let mut rest = s.strip_prefix('p')?;
    let (mut out, mut time, mut any) = (Parts::default(), false, false);
    while !rest.is_empty() {
        if let Some(r) = rest.strip_prefix('t') {
            (rest, time) = (r, true);
            continue;
        }
        let at = rest.find(|c: char| c.is_ascii_lowercase())?;
        let n = Dec::parse(&rest.as_bytes()[..at]).filter(Dec::is_finite)?;
        let unit = match (&rest[at..=at], time) {
            ("y", false) => "year",
            ("m", false) => "month",
            ("w", false) => "week",
            ("d", false) => "day",
            ("h", true) => "hour",
            ("m", true) => "minute",
            ("s", true) => "second",
            _ => return None,
        };
        out.add(&n, interval_unit(unit)?)?;
        rest = &rest[at + 1..];
        any = true;
    }
    if any { out.whole() } else { None }
}

/// Read `1 year 2 mons -3 days 04:05:06.7 [ago]` and the form of ISO 8601; `None` for anything else.
pub fn parse_interval(s: &str) -> Option<Interval> {
    let low = s.to_ascii_lowercase();
    if low.trim_ascii().starts_with('p') {
        return iso_interval(low.trim_ascii());
    }
    let mut words = low.trim_ascii().split(' ').filter(|w| !w.is_empty()).peekable();
    words.next_if_eq(&"@");
    words.peek()?;
    let mut out = Parts::default();
    let mut any = false;
    while let Some(w) = words.next() {
        if w == "ago" {
            return if any && words.next().is_none() { out.whole()?.negate() } else { None };
        }
        any = true;
        if w.contains(':') {
            out.exact_us = out.exact_us.checked_add(interval_clock(w)?)?;
            continue;
        }
        // `1-2` are years and months.
        if let Some((y, m)) = w.trim_start_matches(['+', '-']).split_once('-')
            && let (Ok(y), Ok(m)) = (y.parse::<i64>(), m.parse::<i64>())
        {
            let sign = if w.starts_with('-') { -1 } else { 1 };
            out.add(&Dec::from_i64(sign * (y * 12 + m)), (1, 0, 0))?;
            continue;
        }
        // "7 days" or "7days"
        let (number, unit) = w.split_at(w.find(|c: char| c.is_ascii_lowercase()).unwrap_or(w.len()));
        let n = Dec::parse(number.as_bytes()).filter(Dec::is_finite)?;
        let unit = if !unit.is_empty() {
            unit
        } else if words.peek().is_none() {
            // A number alone means seconds.
            "s"
        } else if words.peek().is_some_and(|w| w.contains(':')) {
            // `3 04:05:06` are days and a time.
            "day"
        } else {
            words.next()?
        };
        out.add(&n, interval_unit(unit.trim_end_matches(','))?)?;
    }
    if any { out.whole() } else { None }
}

/// `[-]H:MM[:SS.f]` of an interval.
fn interval_clock(w: &str) -> Option<i64> {
    let (neg, t) = match w.as_bytes()[0] {
        b'-' => (true, &w[1..]),
        b'+' => (false, &w[1..]),
        _ => (false, w),
    };
    let mut parts = t.split(':');
    let h: i64 = parts.next()?.parse().ok()?;
    let m: i64 = parts.next()?.parse().ok()?;
    let sec = Dec::parse(parts.next().unwrap_or("0").as_bytes()).filter(Dec::is_finite)?;
    if parts.next().is_some() || !(0..=100_000_000).contains(&h) || !(0..=59).contains(&m) {
        return None;
    }
    let us = (h * 3600 + m * 60) * 1_000_000 + sec.mul(&Dec::from_i64(1_000_000)).to_i64().unwrap_or(0);
    Some(if neg { -us } else { us })
}

/// A timestamp some time later, or earlier with `negate`. The day is limited to the end of the month, as in
/// PostgreSQL. `None` if the result is out of range.
pub fn add_interval(us: i64, iv: Interval, negate: bool) -> Option<i64> {
    if us == i64::MAX || us == i64::MIN {
        return Some(us);
    }
    let sign = if negate { -1 } else { 1 };
    let mut days = us.div_euclid(DAY_US);
    if iv.months != 0 {
        let (y, m, d) = civil_from_days(days);
        let total = y * 12 + (m - 1) + sign * i64::from(iv.months);
        let (y, m) = (total.div_euclid(12), total.rem_euclid(12) + 1);
        days = days_from_civil(y, m, d.min(days_in_month(y, m)));
    }
    let tod = us.rem_euclid(DAY_US).checked_add(iv.us.checked_mul(sign)?)?;
    days += sign * i64::from(iv.days) + tod.div_euclid(DAY_US);
    if days.abs() > MAX_TS_DAYS { None } else { Some(days * DAY_US + tod.rem_euclid(DAY_US)) }
}

/// A moment some time later or earlier. Months and days go by the clocks of the session, so that a day later is the same
/// time of day even if the clocks were changed; hours are just time.
pub fn add_to_moment(us: i64, iv: Interval, negate: bool) -> Option<i64> {
    if iv.months == 0 && iv.days == 0 || zone::is_utc() {
        return add_interval(us, iv, negate);
    }
    let mut us = us;
    for part in [Interval { days: 0, us: 0, ..iv }, Interval { months: 0, us: 0, ..iv }] {
        if part.months != 0 || part.days != 0 {
            us = zone::from_local(add_interval(zone::to_local(us), part, negate)?);
        }
    }
    add_interval(us, Interval { months: 0, days: 0, ..iv }, negate)
}

/// The time between two timestamps, as PostgreSQL divides it: `3 days 04:05:06`.
pub fn difference(us: i64) -> Option<Interval> {
    Some(Interval { months: 0, days: i32::try_from(us / DAY_US).ok()?, us: us % DAY_US })
}

/// `age(a, b)`: years, months and days from one timestamp to another.
pub fn age(a: i64, b: i64) -> Option<Interval> {
    let (neg, late, early) = if a < b { (true, b, a) } else { (false, a, b) };
    let split = |us: i64| (civil_from_days(us.div_euclid(DAY_US)), us.rem_euclid(DAY_US));
    let ((y1, m1, d1), t1) = split(late);
    let ((y2, m2, d2), t2) = split(early);
    let (mut months, mut days, mut us) = ((y1 - y2) * 12 + m1 - m2, d1 - d2, t1 - t2);
    if us < 0 {
        us += DAY_US;
        days -= 1;
    }
    if days < 0 {
        // The days of the month in which the earlier one is.
        days += days_in_month(y2, m2);
        months -= 1;
    }
    let iv = Interval { months: i32::try_from(months).ok()?, days: i32::try_from(days).ok()?, us };
    if neg { iv.negate() } else { Some(iv) }
}

/// Canonical `HH:MM:SS[.ffffff]` of a time of day, with `zoned` and its distance to UTC.
pub fn canonical_time(raw: &str, zoned: bool, digits: Option<i64>) -> Option<String> {
    let low = raw.trim_ascii().to_ascii_lowercase();
    let (text, pm) = match low.strip_suffix("am").or(low.strip_suffix("pm")) {
        Some(t) => (t.trim_ascii_end(), Some(low.ends_with("pm"))),
        None => (low.as_str(), None),
    };
    // A timestamp has a time, too.
    let text = match parse_iso(text.as_bytes()) {
        Some(Moment::At(..)) if text.len() > 10 => &text[11..],
        _ => text,
    };
    let mut s = Scan(text.as_bytes());
    let mut us = parse_clock(&mut s)?;
    if let Some(pm) = pm {
        let h = us / 3_600_000_000;
        if !(1..=12).contains(&h) {
            return None;
        }
        us += (h % 12 + if pm { 12 } else { 0 } - h) * 3_600_000_000;
    }
    if s.0.len() > 1 {
        s.eat(b' ');
    }
    let offset =
        if s.0.is_empty() && zoned { zone::offset_at(crate::session::now_us()) } else { parse_offset(&mut s)? };
    Some(time_text(rounded(us, digits), zoned.then_some(offset)))
}

/// Microseconds with only so many digits of the fraction.
fn rounded(us: i64, digits: Option<i64>) -> i64 {
    match digits.and_then(|d| usize::try_from(6 - d.clamp(0, 6)).ok()) {
        Some(n) if n > 0 => {
            let unit = crate::numeric::pow10(n);
            (us + unit / 2).div_euclid(unit) * unit
        }
        _ => us,
    }
}

/// A time of day as text, with `offset` in seconds if it has a zone.
pub fn time_text(us: i64, offset: Option<i64>) -> String {
    let mut out = Vec::with_capacity(20);
    push_time(us, &mut out);
    if let Some(o) = offset {
        push_offset(o, &mut out);
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Microseconds of the day and distance to UTC of a canonical time.
pub fn time_parts(text: &str) -> Option<(i64, i64)> {
    let mut s = Scan(text.as_bytes());
    let us = parse_clock(&mut s)?;
    Some((us, parse_offset(&mut s)?))
}

impl PartialEq for Interval {
    fn eq(&self, other: &Interval) -> bool {
        self.total() == other.total()
    }
}

impl Eq for Interval {}

impl PartialOrd for Interval {
    fn partial_cmp(&self, other: &Interval) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Interval {
    fn cmp(&self, other: &Interval) -> std::cmp::Ordering {
        self.total().cmp(&other.total())
    }
}

impl Interval {
    /// For comparing: a month has 30 days, and a day 24 hours.
    pub fn total(&self) -> i128 {
        (i128::from(self.months) * 30 + i128::from(self.days)) * i128::from(DAY_US) + i128::from(self.us)
    }

    pub fn negate(self) -> Option<Interval> {
        Some(Interval {
            months: self.months.checked_neg()?,
            days: self.days.checked_neg()?,
            us: self.us.checked_neg()?,
        })
    }

    pub fn plus(self, o: Interval) -> Option<Interval> {
        Some(Interval {
            months: self.months.checked_add(o.months)?,
            days: self.days.checked_add(o.days)?,
            us: self.us.checked_add(o.us)?,
        })
    }

    /// Times a number. Fractions of months and days go to the next smaller unit.
    pub fn times(self, x: f64) -> Option<Interval> {
        self.scaled(|v| v * x)
    }

    /// Divided by a number.
    pub fn over(self, x: f64) -> Option<Interval> {
        self.scaled(|v| v / x)
    }

    fn scaled(self, of: impl Fn(f64) -> f64) -> Option<Interval> {
        let small = |x: f64| (x.abs() < 2_147_483_648.0).then_some(x as i32);
        let (m, d) = (of(f64::from(self.months)), of(f64::from(self.days)));
        // As PostgreSQL does it, rounded to microseconds.
        let round = |x: f64| (x * 1e6).round_ties_even() / 1e6;
        let rest = round((m - m.trunc()) * 30.0);
        let mut days = d.trunc() + rest.trunc();
        let mut secs = round((d - d.trunc() + rest - rest.trunc()) * 86_400.0);
        if secs.abs() >= 86_400.0 {
            days += (secs / 86_400.0).trunc();
            secs %= 86_400.0;
        }
        let us = (of(self.us as f64) + secs * 1e6).round_ties_even();
        Some(Interval { months: small(m)?, days: small(days)?, us: (us.abs() < 9.2e18).then_some(us as i64)? })
    }

    /// `justify_hours`, `justify_days` and both: 24 hours become a day, 30 days a month.
    pub fn justify(self, hours: bool, days: bool) -> Interval {
        let (mut m, mut d, mut us) = (i64::from(self.months), i64::from(self.days), self.us);
        if hours {
            d += us / DAY_US;
            us %= DAY_US;
        }
        if days {
            m += d / 30;
            d %= 30;
        }
        // All parts get the same sign.
        if hours && (d > 0 || d == 0 && m > 0 && days) && us < 0 {
            us += DAY_US;
            d -= 1;
        } else if hours && (d < 0 || d == 0 && m < 0 && days) && us > 0 {
            us -= DAY_US;
            d += 1;
        }
        if days && m > 0 && d < 0 {
            d += 30;
            m -= 1;
        } else if days && m < 0 && d > 0 {
            d -= 30;
            m += 1;
        }
        Interval { months: m as i32, days: d as i32, us }
    }

    /// As the session wants it: see [`Interval::to_text`] and [`Interval::to_iso`].
    pub fn shown(self) -> String {
        if zone::iso_spans() { self.to_iso() } else { self.to_text() }
    }

    /// `P1Y2M3DT4H5M6.7S`
    fn to_iso(self) -> String {
        let mut out = String::from("P");
        let part = |out: &mut String, n: i64, unit: char| {
            if n != 0 {
                out.push_str(&n.to_string());
                out.push(unit);
            }
        };
        part(&mut out, i64::from(self.months / 12), 'Y');
        part(&mut out, i64::from(self.months % 12), 'M');
        part(&mut out, i64::from(self.days), 'D');
        if self.us != 0 || out.len() == 1 {
            out.push('T');
        }
        part(&mut out, self.us / 3_600_000_000, 'H');
        part(&mut out, self.us / 60_000_000 % 60, 'M');
        let rest = self.us % 60_000_000;
        if rest != 0 || out.ends_with("PT") {
            let sign = if rest < 0 { "-" } else { "" };
            let text = scaled_text(rest.abs(), 6);
            out += &format!("{sign}{}S", text.trim_end_matches('0').trim_end_matches('.'));
        }
        out
    }

    /// PostgreSQL's notation: `1 year 2 mons 3 days 04:05:06.7`. Columns keep intervals like this.
    pub fn to_text(self) -> String {
        let mut out = String::new();
        // A positive part behind a negative one shows its sign.
        let mut minus = false;
        for (n, one) in [(self.months / 12, "year"), (self.months % 12, "mon"), (self.days, "day")] {
            if n == 0 {
                continue;
            }
            let space = if out.is_empty() { "" } else { " " };
            let plus = if minus && n > 0 { "+" } else { "" };
            let many = if n == 1 { "" } else { "s" };
            out += &format!("{space}{plus}{n} {one}{many}");
            minus = n < 0;
        }
        if self.us != 0 || out.is_empty() {
            if !out.is_empty() {
                out.push(' ');
            }
            out += if self.us < 0 {
                "-"
            } else if minus {
                "+"
            } else {
                ""
            };
            let a = self.us.unsigned_abs();
            out += &format!("{:02}:{:02}:{:02}", a / 3_600_000_000, a / 60_000_000 % 60, a / 1_000_000 % 60);
            let frac = scaled_text((a % 1_000_000) as i64, 6);
            out += frac[1..].trim_end_matches('0').trim_end_matches('.');
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(us: i64) -> String {
        let mut b = Vec::new();
        push_timestamp(us, false, &mut b);
        String::from_utf8(b).unwrap()
    }

    fn date(d: i64) -> String {
        let mut b = Vec::new();
        push_date(d, &mut b);
        String::from_utf8(b).unwrap()
    }

    #[test]
    fn dates_survive_a_round_trip() {
        for s in [
            "1970-01-01",
            "2000-02-29",
            "1999-12-31",
            "0001-01-01",
            "0044-03-15 BC",
            "9999-12-31",
            "12345-06-07",
            "infinity",
            "-infinity",
        ] {
            assert_eq!(date(parse_date(s.as_bytes()).unwrap()), s);
        }
        for d in (-800_000..800_000).step_by(37) {
            let (y, m, dd) = civil_from_days(d);
            assert_eq!(days_from_civil(y, m, dd), d);
        }
        for bad in [
            "",
            "2023-02-29",
            "2023-13-01",
            "2023-1",
            "0000-01-01",
            "2023010",
            "2023-01-01x",
            "2023-01-01 25:00",
            "2023-01-01 10",
        ] {
            assert_eq!(parse_date(bad.as_bytes()), None, "{bad}");
        }
    }

    #[test]
    fn timestamps() {
        for s in [
            "2024-01-02 03:04:05",
            "2024-01-02 03:04:05.000001",
            "1969-12-31 23:59:59.5",
            "0001-12-31 00:00:00 BC",
            "infinity",
        ] {
            assert_eq!(ts(parse_timestamp(s.as_bytes(), false).unwrap()), s);
        }
        let at = |s: &str| ts(parse_timestamp(s.as_bytes(), true).unwrap());
        assert_eq!(at("2024-01-02T03:04:05+02:30"), "2024-01-02 00:34:05");
        assert_eq!(at("2024-01-02 03:04 -0130"), "2024-01-02 04:34:00");
        assert_eq!(at("2024-01-02 03:04:05.1234567Z"), "2024-01-02 03:04:05.123457");
        assert_eq!(at(" 2024-01-02 24:00 UTC "), "2024-01-03 00:00:00");
        assert_eq!(at("epoch"), "1970-01-01 00:00:00");
        assert_eq!(parse_timestamp(b"2024-01-02 03:04:05+16", true), None);
        assert_eq!(parse_timestamp(b"2024-01-02 03:60", true), None);
    }

    #[test]
    fn intervals() {
        let show = |s: &str| parse_interval(s).map(Interval::to_text);
        assert_eq!(show("1 year 2 mons -3 days 04:05:06.7").as_deref(), Some("1 year 2 mons -3 days +04:05:06.7"));
        assert_eq!(show("90 minutes").as_deref(), Some("01:30:00"));
        assert_eq!(show("1.5 hours ago").as_deref(), Some("-01:30:00"));
        assert_eq!(show("2weeks").as_deref(), Some("14 days"));
        assert_eq!(show("@ 1 day").as_deref(), Some("1 day"));
        assert_eq!(show("0 days").as_deref(), Some("00:00:00"));
        assert_eq!(show("1").as_deref(), Some("00:00:01"));
        assert_eq!(show("1.5 days").as_deref(), Some("1 day 12:00:00"));
        for bad in ["", "@", "x", "1 day ago 2", "1:2:3:4", "5 parsecs", ":"] {
            assert_eq!(show(bad), None, "{bad}");
        }
        let jan31 = parse_timestamp(b"2024-01-31 12:00", false).unwrap();
        let month = parse_interval("1 month").unwrap();
        assert_eq!(ts(add_interval(jan31, month, false).unwrap()), "2024-02-29 12:00:00");
        assert_eq!(ts(add_interval(jan31, month, true).unwrap()), "2023-12-31 12:00:00");
        assert_eq!(difference(-DAY_US - 1_500_000).unwrap().to_text(), "-1 days -00:00:01.5");
        assert_eq!(difference(3 * DAY_US).unwrap().to_text(), "3 days");
    }
}
