//! Time zones by their names, from the files of the system (RFC 9636), and how a session reads and shows times.

use std::cell::RefCell;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};

use crate::datetime::{civil_from_days, days_from_civil};
use crate::error::{PgError, Res, pg_err};
use crate::hash::Map;
use crate::sync::lock;

const FILES: &str = "/usr/share/zoneinfo";
const DAY: i64 = 86_400;

/// When summer time begins or ends each year: month, week (5 is the last one), day of the week, second of the day.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Turn {
    Weekday(i64, i64, i64, i64),
    /// Day of the year, with or without counting February 29, and second of the day.
    Day(i64, bool, i64),
}

/// What holds behind the last change in the file: the distance to UTC in seconds, and the same in summer.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Rule {
    normal: i64,
    summer: Option<(i64, Turn, Turn)>,
    /// The abbreviations for both, such as `CET` and `CEST`.
    names: [String; 2],
}

/// From the second `from` on, the distance to UTC is this many seconds. `name` is the place of the abbreviation in
/// [`Zone::names`].
#[derive(Clone, Copy, Debug)]
struct Change {
    from: i64,
    offset: i64,
    name: usize,
    summer: bool,
}

/// A time zone.
#[derive(Clone, Debug)]
pub struct Zone {
    changes: Vec<Change>,
    /// What held before the first change.
    first: Change,
    /// Abbreviations, each with a zero behind it.
    names: Vec<u8>,
    rule: Rule,
}

/// What the numbers in `01/02/2024` mean.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Order {
    #[default]
    Mdy,
    Dmy,
    Ymd,
}

/// How a session reads and shows times: its settings `TimeZone`, `DateStyle` and `IntervalStyle`.
#[derive(Clone, Debug)]
pub struct Local {
    /// `None` is UTC.
    pub zone: Option<Arc<Zone>>,
    pub order: Order,
    /// Intervals look like `P1DT2H`.
    pub iso_spans: bool,
}

impl Local {
    pub const PLAIN: Local = Local { zone: None, order: Order::Mdy, iso_spans: false };

    fn is_plain(&self) -> bool {
        self.zone.is_none() && self.order == Order::Mdy && !self.iso_spans
    }
}

thread_local! {
    /// That of the session for which this thread works.
    static LOCAL: RefCell<Local> = const { RefCell::new(Local::PLAIN) };
}

/// That of the session for which this thread works.
pub fn current() -> Local {
    LOCAL.with_borrow(Clone::clone)
}

/// From now on, this thread works for such a session. Returns what was there before.
pub fn enter(l: Local) -> Local {
    LOCAL.replace(l)
}

/// Does the session use UTC?
pub fn is_utc() -> bool {
    LOCAL.with_borrow(|l| l.zone.is_none())
}

pub fn order() -> Order {
    LOCAL.with_borrow(|l| l.order)
}

pub fn iso_spans() -> bool {
    LOCAL.with_borrow(|l| l.iso_spans)
}

fn with_zone<T>(none: T, f: impl FnOnce(&Zone) -> T) -> T {
    LOCAL.with_borrow(|l| if let Some(z) = &l.zone { f(z) } else { none })
}

/// Seconds between UTC and the clocks of the session at a moment, which is in microseconds.
pub fn offset_at(us: i64) -> i64 {
    with_zone(0, |z| z.offset(us.div_euclid(1_000_000)))
}

fn is_endless(us: i64) -> bool {
    us == i64::MAX || us == i64::MIN
}

/// What the clocks of the session show at a moment.
pub fn to_local(us: i64) -> i64 {
    if is_endless(us) { us } else { us.saturating_add(offset_at(us) * 1_000_000) }
}

/// The moment at which the clocks of the session show this.
pub fn from_local(us: i64) -> i64 {
    if is_endless(us) {
        return us;
    }
    us.saturating_sub(with_zone(0, |z| z.offset_of_local(us.div_euclid(1_000_000))) * 1_000_000)
}

/// The abbreviation of the zone of the session at a moment.
pub fn abbreviation(us: i64) -> String {
    with_zone(None, |z| Some(z.name_at(us.div_euclid(1_000_000)))).unwrap_or_else(|| "UTC".to_owned())
}

/// Calculate something that has to be the same for every session: the keys of indexes, conditions, and generated
/// columns.
pub fn in_utc<T>(f: impl FnOnce() -> T) -> T {
    struct Back(Local);
    impl Drop for Back {
        fn drop(&mut self) {
            enter(std::mem::replace(&mut self.0, Local::PLAIN));
        }
    }
    if LOCAL.with_borrow(Local::is_plain) {
        return f();
    }
    let _back = Back(enter(Local::PLAIN));
    f()
}

fn number(s: &mut &str) -> Option<i64> {
    let n = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (a, b) = s.split_at(n);
    *s = b;
    a.parse().ok()
}

/// `[+-]hh[:mm[:ss]]` in seconds.
fn clock(s: &mut &str) -> Option<i64> {
    let sign = match s.as_bytes().first()? {
        b'-' => -1,
        _ => 1,
    };
    *s = s.trim_start_matches(['+', '-']);
    // POSIX has hours up to a week.
    let mut all = number(s).filter(|h| *h <= 167)? * 3600;
    for unit in [60, 1] {
        if let Some(rest) = s.strip_prefix(':') {
            *s = rest;
            all += number(s).filter(|n| *n < 60)? * unit;
        }
    }
    Some(sign * all)
}

fn name(s: &mut &str) -> Option<String> {
    let n = if s.starts_with('<') {
        s.find('>')? + 1
    } else {
        s.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(s.len())
    };
    let (own, rest) = s.split_at(n);
    *s = rest;
    (n > 0).then(|| own.trim_start_matches('<').trim_end_matches('>').to_owned())
}

fn turn(s: &mut &str) -> Option<Turn> {
    let rest = s.strip_prefix(',')?;
    *s = rest;
    let at = |s: &mut &str| {
        let Some(rest) = s.strip_prefix('/') else { return Some(7200) };
        *s = rest;
        clock(s)
    };
    if let Some(rest) = s.strip_prefix('M') {
        *s = rest;
        let m = number(s)?;
        *s = s.strip_prefix('.')?;
        let w = number(s)?;
        *s = s.strip_prefix('.')?;
        let d = number(s)?;
        return Some(Turn::Weekday(m, w, d, at(s)?));
    }
    let julian = s.starts_with('J');
    *s = s.trim_start_matches('J');
    let d = number(s)?;
    Some(Turn::Day(d, julian, at(s)?))
}

impl Rule {
    /// `CET-1CEST,M3.5.0,M10.5.0/3`
    fn parse(text: &str) -> Option<Rule> {
        let mut s = text;
        let first = name(&mut s)?;
        // West of Greenwich is positive here.
        let normal = -clock(&mut s)?;
        if s.is_empty() {
            return Some(Rule { normal, summer: None, names: [first, String::new()] });
        }
        let second = name(&mut s)?;
        let summer = if s.is_empty() || s.starts_with(',') { normal + 3600 } else { -clock(&mut s)? };
        // Without rules, those of the USA apply.
        s = if s.is_empty() { ",M3.2.0,M11.1.0" } else { s };
        let (from, to) = (turn(&mut s)?, turn(&mut s)?);
        s.is_empty().then_some(Rule { normal, summer: Some((summer, from, to)), names: [first, second] })
    }

    /// Distance to UTC at a second since 1970, and if that is summer time.
    fn at(&self, t: i64) -> (i64, bool) {
        let Some((summer, from, to)) = self.summer else { return (self.normal, false) };
        let (y, ..) = civil_from_days((t + self.normal).div_euclid(DAY));
        let (from, to) = (second_of(y, from) - self.normal, second_of(y, to) - summer);
        let inside = if from < to { from <= t && t < to } else { t >= from || t < to };
        if inside { (summer, true) } else { (self.normal, false) }
    }
}

/// The local second since 1970 at which something happens in a year.
fn second_of(y: i64, t: Turn) -> i64 {
    let first = days_from_civil(y, 1, 1);
    match t {
        Turn::Weekday(m, w, d, s) => {
            let begin = days_from_civil(y, m, 1);
            let next = if m == 12 { days_from_civil(y + 1, 1, 1) } else { days_from_civil(y, m + 1, 1) };
            let mut day = begin + (d - (begin + 4).rem_euclid(7)).rem_euclid(7) + (w - 1) * 7;
            while day >= next {
                day -= 7;
            }
            day * DAY + s
        }
        Turn::Day(d, julian, s) => {
            let leap = days_from_civil(y, 3, 1) - days_from_civil(y, 2, 28) == 2;
            let day = if julian { d - 1 + i64::from(leap && d > 59) } else { d };
            (first + day) * DAY + s
        }
    }
}

impl Zone {
    /// A zone with the same distance to UTC at all times.
    pub fn fixed(offset: i64, name: &str) -> Zone {
        Zone::of_rule(Rule { normal: offset, summer: None, names: [name.to_owned(), String::new()] })
    }

    fn of_rule(rule: Rule) -> Zone {
        let first = Change { from: 0, offset: rule.normal, name: 0, summer: false };
        Zone { changes: Vec::new(), first, names: Vec::new(), rule }
    }

    fn parse(raw: &[u8]) -> Option<Zone> {
        let word = |at: usize| raw.get(at..at + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize);
        let counts = |at: usize| -> Option<[usize; 6]> {
            let mut c = [0; 6];
            for (i, c) in c.iter_mut().enumerate() {
                *c = word(at + 20 + i * 4)?;
            }
            (raw.get(at..at + 4)? == b"TZif").then_some(c)
        };
        // The first part has 32-bit times and is skipped.
        let [isut, isstd, leap, times, types, chars] = counts(0)?;
        let at = 44 + times * 5 + types * 6 + chars + leap * 8 + isstd + isut;
        let [isut, isstd, leap, times, types, chars] = counts(at)?;
        let body = at + 44;
        let kinds = body + times * 8;
        let infos = kinds + times;
        let change = |from: i64, k: usize| {
            let offset = word(infos + k * 6).map(|w| i64::from(w as u32 as i32))?;
            let (summer, name) = (*raw.get(infos + k * 6 + 4)? != 0, usize::from(*raw.get(infos + k * 6 + 5)?));
            Some(Change { from, offset, name, summer })
        };
        let mut changes = Vec::with_capacity(times);
        for i in 0..times {
            let b: [u8; 8] = raw.get(body + i * 8..body + i * 8 + 8)?.try_into().ok()?;
            changes.push(change(i64::from_be_bytes(b), usize::from(*raw.get(kinds + i)?))?);
        }
        let names = raw.get(infos + types * 6..infos + types * 6 + chars)?.to_vec();
        let foot = infos + types * 6 + chars + leap * 12 + isstd + isut;
        let text = std::str::from_utf8(raw.get(foot..)?).ok()?.trim_matches('\n');
        let first = change(0, 0)?;
        let last = changes.last().copied().unwrap_or(first);
        let mut z = Zone { changes, first, names, rule: Rule { normal: 0, summer: None, names: Default::default() } };
        let plain = || Rule { normal: last.offset, summer: None, names: [z.name_of(last), String::new()] };
        z.rule = Rule::parse(text).unwrap_or_else(plain);
        Some(z)
    }

    fn name_of(&self, c: Change) -> String {
        let own = self.names.get(c.name..).unwrap_or_default();
        String::from_utf8_lossy(own.split(|b| *b == 0).next().unwrap_or_default()).into_owned()
    }

    /// The change that holds at a second since 1970. `None`: the rule does.
    fn change_at(&self, t: i64) -> Option<Change> {
        match self.changes.partition_point(|c| c.from <= t) {
            0 if !self.changes.is_empty() => Some(self.first),
            n if n == self.changes.len() => None,
            n => Some(self.changes[n - 1]),
        }
    }

    /// Seconds to add to UTC at a second since 1970.
    pub fn offset(&self, t: i64) -> i64 {
        self.change_at(t).map_or_else(|| self.rule.at(t).0, |c| c.offset)
    }

    /// The abbreviation at a second since 1970.
    pub fn name_at(&self, t: i64) -> String {
        match self.change_at(t) {
            Some(c) => self.name_of(c),
            None => self.rule.names[usize::from(self.rule.at(t).1)].clone(),
        }
    }

    /// Is this just UTC?
    fn is_plain(&self) -> bool {
        self.changes.is_empty() && self.rule.normal == 0 && self.rule.summer.is_none() && self.rule.names[0] == "UTC"
    }

    /// The distance to UTC of a local time. One that comes twice means the second time, and one that is left out counts
    /// from before the change, as in PostgreSQL.
    pub fn offset_of_local(&self, local: i64) -> i64 {
        let (a, b) = (self.offset(local - DAY), self.offset(local + DAY));
        if a == b {
            return a;
        }
        if self.offset(local - b) == b { b } else { a }
    }
}

/// The time zone with this name: of a region, an abbreviation of UTC, or a distance such as `+02:00`.
pub fn find(name: &str) -> Res<Arc<Zone>> {
    static KNOWN: LazyLock<Mutex<Map<String, Arc<Zone>>>> = LazyLock::new(Mutex::default);
    if let Some(z) = lock(&KNOWN).get(name) {
        return Ok(Arc::clone(z));
    }
    let unknown = || pg_err("22023", format!("time zone \"{name}\" not recognized"));
    let low = name.trim_ascii().to_ascii_lowercase();
    let zone = if matches!(low.as_str(), "utc" | "z" | "zulu" | "etc/utc" | "universal" | "ut" | "uct") {
        Zone::fixed(0, "UTC")
    } else if matches!(low.as_str(), "gmt" | "gmt0" | "etc/gmt" | "greenwich") {
        Zone::fixed(0, "GMT")
    } else if low.starts_with(['+', '-']) || low.starts_with(|c: char| c.is_ascii_digit()) {
        // A distance alone is meant as POSIX has it: to the west.
        let mut s = low.as_str();
        let n = clock(&mut s).filter(|n| s.is_empty() && n.abs() < 16 * 3600).ok_or_else(unknown)?;
        Zone::fixed(-n, "")
    } else if let Some(offset) = abbreviated(&low) {
        Zone::fixed(offset, name.trim_ascii())
    } else {
        region(name.trim_ascii()).map(|r| r.0).or_else(|| Rule::parse(name).map(Zone::of_rule)).ok_or_else(|| {
            match Path::new(FILES).is_dir() {
                true => unknown(),
                false => unknown().hint(format!("The directory {FILES} is missing: install the package tzdata.")),
            }
        })?
    };
    let zone = Arc::new(zone);
    let mut known = lock(&KNOWN);
    if known.len() > 1000 {
        known.clear();
    }
    known.insert(name.to_owned(), Arc::clone(&zone));
    Ok(zone)
}

/// The distance to UTC of the abbreviations that PostgreSQL knows without a region, as far as they are common.
pub fn abbreviated(low: &str) -> Option<i64> {
    let quarters = match low {
        "utc" | "gmt" | "z" | "zulu" | "ut" | "uct" | "wet" => 0,
        "bst" | "cet" | "met" | "mez" | "west" | "wat" => 4,
        "cest" | "cetdst" | "mest" | "mesz" | "eet" | "ist" | "sast" | "cat" => 8,
        "eest" | "eetdst" | "idt" | "msk" | "eat" => 12,
        "msd" => 16,
        "pkt" => 20,
        "ict" | "wib" => 28,
        "awst" | "hkt" | "sgt" | "pht" => 32,
        "jst" | "kst" => 36,
        "acst" => 38,
        "aest" => 40,
        "acdt" => 42,
        "aedt" => 44,
        "nzst" => 48,
        "nzdt" => 52,
        "brt" | "art" | "adt" => -12,
        "nst" => -14,
        "ndt" => -10,
        "ast" | "edt" | "clt" => -16,
        "est" | "cdt" => -20,
        "cst" | "mdt" => -24,
        "mst" | "pdt" => -28,
        "pst" | "akdt" => -32,
        "akst" => -36,
        "hst" => -40,
        "sst" => -44,
        _ => return None,
    };
    Some(quarters * 900)
}

/// A value of the setting `TimeZone` in the form in which PostgreSQL shows it, and the zone; `None` is UTC.
pub fn of_setting(value: &str) -> Res<(String, Option<Arc<Zone>>)> {
    let value = value.trim_ascii();
    let bad = || pg_err("22023", format!("invalid value for parameter \"TimeZone\": \"{value}\""));
    // `<+05:30>-05:30`: the name says what is added to UTC, and POSIX counts to the west.
    let distance = |seconds: i64| {
        let clock = |n: i64| {
            let (sign, n) = (if n < 0 { '-' } else { '+' }, n.abs());
            let minutes = if n % 3600 != 0 { format!(":{:02}", n / 60 % 60) } else { String::new() };
            format!("{sign}{:02}{minutes}", n / 3600)
        };
        format!("<{}>{}", clock(seconds), clock(-seconds))
    };
    let low = value.to_ascii_lowercase();
    let name = if let Ok(hours) = value.parse::<f64>() {
        // A number means hours to the east.
        if hours.abs() >= 168.0 {
            return Err(bad());
        }
        distance((hours * 3600.0) as i64)
    } else if let Some(span) = low.strip_prefix("interval ") {
        let span = span.split(" hour").next().unwrap_or(span).trim_matches(['\'', ' ']);
        let iv = crate::datetime::parse_interval(span).filter(|iv| iv.months == 0 && iv.days == 0).ok_or_else(bad)?;
        distance(iv.us / 1_000_000)
    } else if abbreviated(&low).is_some() && !matches!(low.as_str(), "utc" | "gmt" | "uct" | "zulu") {
        // Most abbreviations are regions as well, in files with the same name.
        region(value).map(|r| r.1).ok_or_else(bad)?
    } else if low == "utc" {
        "UTC".to_owned()
    } else {
        region(value).map_or_else(|| value.to_owned(), |r| r.1)
    };
    let zone = match region(&name) {
        Some((z, _)) => Arc::new(z),
        None => find(&name).map_err(|e| PgError { more: e.more, ..bad() })?,
    };
    Ok((name, if zone.is_plain() { None } else { Some(zone) }))
}

/// All regions that the system knows, by name: the abbreviation and distance to UTC in seconds at a moment, and whether it
/// is summer there.
pub fn all(t: i64) -> Vec<(String, String, i64, bool)> {
    let (mut out, mut dirs) = (Vec::new(), vec![Path::new(FILES).to_owned()]);
    while let Some(dir) = dirs.pop() {
        for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = e.path();
            let Some(name) = path.strip_prefix(FILES).ok().and_then(Path::to_str) else { continue };
            // The same zones once more, and the one that the system itself has.
            if matches!(name, "posix" | "right" | "posixrules" | "localtime") {
                continue;
            }
            if path.is_dir() {
                dirs.push(path);
            } else if let Some(z) = std::fs::read(&path).ok().and_then(|raw| Zone::parse(&raw)) {
                let summer = z.change_at(t).map_or_else(|| z.rule.at(t).1, |c| c.summer);
                out.push((name.to_owned(), z.name_at(t), z.offset(t), summer));
            }
        }
    }
    out.sort();
    out
}

/// The zone of a region, and its name as the files have it. Older names may only stand in a list of all of them.
fn region(name: &str) -> Option<(Zone, String)> {
    file_of(name).or_else(|| {
        let all = std::fs::read_to_string(Path::new(FILES).join("tzdata.zi")).ok()?;
        let mut links = all.lines().filter_map(|l| l.strip_prefix("L ")?.split_once(' '));
        let (target, own) = links.find(|l| l.1.eq_ignore_ascii_case(name))?;
        Some((file_of(target)?.0, own.to_owned()))
    })
}

/// Read the file of a region. Names are looked up without regard to case, as in PostgreSQL, and never lead out of the
/// directory.
fn file_of(name: &str) -> Option<(Zone, String)> {
    let fine = |p: &str| !p.is_empty() && p.bytes().all(|c| c.is_ascii_alphanumeric() || b"_+-".contains(&c));
    if !name.split('/').all(fine) {
        return None;
    }
    let mut path = Path::new(FILES).to_owned();
    for part in name.split('/') {
        let exact = path.join(part);
        if exact.exists() {
            path = exact;
            continue;
        }
        let same = |e: &std::fs::DirEntry| e.file_name().to_string_lossy().eq_ignore_ascii_case(part);
        path = std::fs::read_dir(&path).ok()?.flatten().find(same)?.path();
    }
    let own = path.strip_prefix(FILES).ok()?.to_str()?.to_owned();
    Some((Zone::parse(&std::fs::read(path).ok()?)?, own))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(y: i64, m: i64, d: i64, h: i64) -> i64 {
        days_from_civil(y, m, d) * DAY + h * 3600
    }

    #[test]
    fn rules() {
        let r = Rule::parse("CET-1CEST,M3.5.0,M10.5.0/3").unwrap();
        // Summer time in 2024: March 31, 01:00 UTC to October 27, 01:00 UTC.
        let begin = at(2024, 3, 31, 1);
        let end = at(2024, 10, 27, 1);
        let of = |t: i64| r.at(t).0;
        assert_eq!((of(begin - 1), of(begin), of(end - 1), of(end)), (3600, 7200, 7200, 3600));
        let south = Rule::parse("AEST-10AEDT,M10.1.0,M4.1.0/3").unwrap();
        assert_eq!((south.at(at(2024, 1, 1, 0)), south.at(at(2024, 7, 1, 0))), ((39600, true), (36000, false)));
        let west = Rule::parse("<-03>3").unwrap();
        assert_eq!((west.normal, west.summer, west.names[0].as_str()), (-10800, None, "-03"));
        assert!(Rule::parse("nonsense here").is_none());
    }

    #[test]
    fn names() {
        assert_eq!(find("utc").unwrap().offset(0), 0);
        // As POSIX has it: so much to the west.
        assert_eq!(find("+02:30").unwrap().offset(0), -9000);
        assert_eq!(find("-5").unwrap().offset(0), 18000);
        for bad in ["Mars/Base", "../../etc/passwd", "", "+99"] {
            assert!(find(bad).is_err(), "{bad}");
        }
        // The files may be missing on a small system.
        if let Ok(z) = find("europe/berlin") {
            assert_eq!((z.offset(at(2024, 7, 1, 0)), z.offset(at(2024, 1, 1, 0))), (7200, 3600));
            assert_eq!(z.offset(at(2050, 7, 1, 0)), 7200);
            // 02:30 comes twice on October 27, and not at all on March 31.
            assert_eq!(z.offset_of_local(at(2024, 10, 27, 2) + 1800), 3600);
            assert_eq!(z.offset_of_local(at(2024, 3, 31, 2) + 1800), 3600);
            assert_eq!(z.offset_of_local(at(2024, 7, 1, 12)), 7200);
            assert_eq!((z.name_at(at(2024, 7, 1, 0)), z.name_at(at(2050, 1, 1, 0))), ("CEST".into(), "CET".into()));
        }
    }

    #[test]
    fn settings() {
        let name = |v: &str| of_setting(v).map(|s| s.0).unwrap_or_else(|e| e.code.into());
        for (v, want) in [
            ("UTC", "UTC"),
            ("-3", "<-03>+03"),
            ("2", "<+02>-02"),
            ("5.5", "<+05:30>-05:30"),
            ("INTERVAL +02:30 HOUR TO MINUTE", "<+02:30>-02:30"),
            ("+02:30", "+02:30"),
            ("UTC-3", "UTC-3"),
            ("Mars/Base", "22023"),
            ("", "22023"),
            ("EST5EDT", "EST5EDT"),
        ] {
            assert_eq!(name(v), want, "{v}");
        }
        assert!(of_setting("utc").unwrap().1.is_none());
        assert_eq!(of_setting("5.5").unwrap().1.unwrap().offset(0), 19800);
        // What is shown means the same when it is set again.
        assert_eq!(of_setting("<+05:30>-05:30").unwrap().1.unwrap().offset(0), 19800);
    }

    #[test]
    fn the_zone_of_a_thread() {
        assert!(is_utc());
        enter(Local { zone: of_setting("2").unwrap().1, ..Local::PLAIN });
        assert_eq!((to_local(0), from_local(0), to_local(i64::MAX)), (7_200_000_000, -7_200_000_000, i64::MAX));
        assert_eq!(in_utc(|| to_local(0)), 0);
        assert!(!is_utc() && abbreviation(0) == "+02");
        enter(Local::PLAIN);
    }
}
