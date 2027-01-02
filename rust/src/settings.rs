//! Which settings there are and what values they can have, as PostgreSQL says it in `pg_settings`.

use crate::catalog::setting_field;
use crate::error::{Res, pg_err};
use crate::fail;
use crate::value::array_elems;

/// Units of memory in bytes and of time in µs, the largest first.
const MEMORY: [(&str, f64); 5] =
    [("TB", 1_099_511_627_776.0), ("GB", 1_073_741_824.0), ("MB", 1_048_576.0), ("kB", 1024.0), ("B", 1.0)];
const TIME: [(&str, f64); 6] = [("d", 86_400e6), ("h", 3600e6), ("min", 60e6), ("s", 1e6), ("ms", 1000.0), ("us", 1.0)];

/// Names that can be set although `pg_settings` does not have them.
const OTHERS: [&str; 4] = ["role", "session_authorization", "seed", "transaction_deferrable"];

/// The units that go with the one of a setting, and how much that is.
fn units(unit: &str) -> Option<(&'static [(&'static str, f64)], f64)> {
    let of = |all: &'static [(&'static str, f64)]| all.iter().find(|u| u.0 == unit).map(|u| (all, u.1));
    match unit {
        "8kB" => Some((&MEMORY, 8192.0)),
        _ => of(&MEMORY).or_else(|| of(&TIME)),
    }
}

/// `on`, `off` and everything else that PostgreSQL takes for that, also shortened.
pub fn boolean(v: &str) -> Option<bool> {
    let v = v.trim_ascii().to_ascii_lowercase();
    let short = |word: &str, least: usize| v.len() >= least && word.starts_with(v.as_str());
    if short("on", 2) || short("true", 1) || short("yes", 1) || v == "1" {
        return Some(true);
    }
    (short("off", 2) || short("false", 1) || short("no", 1) || v == "0").then_some(false)
}

/// The value of a setting of PostgreSQL if nobody sets it, as it is shown.
pub fn usual(name: &str) -> Option<String> {
    let v = setting_field(name, "setting")?;
    let unit = setting_field(name, "unit").unwrap_or_default();
    Some(match v.parse() {
        Ok(n) if !unit.is_empty() => shown(n, &unit),
        _ => v,
    })
}

/// Is there such a setting, or can there be one that somebody makes up?
pub fn exists(name: &str) -> Res<bool> {
    if setting_field(name, "name").is_some() || OTHERS.contains(&name) {
        return Ok(true);
    }
    if !name.contains('.') {
        return Ok(false);
    }
    let plain = |p: &str| {
        let mut all = p.bytes();
        all.next().is_some_and(|b| b.is_ascii_alphabetic() || b == b'_' || b >= 0x80)
            && all.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'$') || b >= 0x80)
    };
    if !name.split('.').all(plain) {
        return Err(pg_err("42602", format!("invalid configuration parameter name \"{name}\""))
            .detail("Custom parameter names must be two or more simple identifiers separated by dots."));
    }
    Ok(true)
}

/// May a session change it at all? `admin`: it is one of an administrator.
pub fn may_change(name: &str, admin: bool) -> Res<()> {
    match setting_field(name, "context").as_deref() {
        Some("internal") => fail!("55P02", "parameter \"{name}\" cannot be changed"),
        Some("postmaster") => {
            fail!("55P02", "parameter \"{name}\" cannot be changed without restarting the server")
        }
        Some("sighup") => fail!("55P02", "parameter \"{name}\" cannot be changed now"),
        Some("backend" | "superuser-backend") => {
            fail!("55P02", "parameter \"{name}\" cannot be set after connection start")
        }
        Some("superuser") if !admin => fail!("42501", "permission denied to set parameter \"{name}\""),
        _ => Ok(()),
    }
}

/// The value as PostgreSQL shows it, if the setting can have it.
pub fn checked(name: &str, v: &str) -> Res<String> {
    let invalid = || pg_err("22023", format!("invalid value for parameter \"{name}\": \"{v}\""));
    match setting_field(name, "vartype").as_deref() {
        Some("bool") => match boolean(v) {
            Some(b) => Ok(if b { "on" } else { "off" }.into()),
            None => fail!("22023", "parameter \"{name}\" requires a Boolean value"),
        },
        Some("enum") => {
            let all = setting_field(name, "enumvals").unwrap_or_default();
            let all: Vec<String> =
                array_elems(&all).unwrap_or_default().into_iter().flatten().map(|s| s.as_str().to_owned()).collect();
            if let Some(hit) = all.iter().find(|a| a.eq_ignore_ascii_case(v.trim_ascii())) {
                return Ok(hit.clone());
            }
            // Settings that were only on or off once still take other words for that.
            let word = boolean(v).map(|b| if b { "on" } else { "off" });
            match word.filter(|w| all.iter().any(|a| a == w)) {
                Some(w) => Ok(w.to_owned()),
                None => Err(invalid().hint(format!("Available values: {}.", all.join(", ")))),
            }
        }
        Some(kind @ ("integer" | "real")) => {
            let unit = setting_field(name, "unit").unwrap_or_default();
            let n = match number(v, &unit) {
                Ok(n) => n,
                Err(true) if !unit.is_empty() => {
                    let memory = units(&unit).is_some_and(|u| u.0.len() == MEMORY.len());
                    let all = if memory {
                        "\"B\", \"kB\", \"MB\", \"GB\", and \"TB\""
                    } else {
                        "\"us\", \"ms\", \"s\", \"min\", \"h\", and \"d\""
                    };
                    return Err(invalid().hint(format!("Valid units for this parameter are {all}.")));
                }
                Err(_) => return Err(invalid()),
            };
            let n = if kind == "integer" { n.round_ties_even() } else { n };
            let limit = |f: &str| setting_field(name, f);
            let (least, most) = (limit("min_val"), limit("max_val"));
            let of = |l: &Option<String>, usual: f64| l.as_deref().and_then(|l| l.parse().ok()).unwrap_or(usual);
            if n < of(&least, f64::NEG_INFINITY) || n > of(&most, f64::INFINITY) {
                let with = |s: String| if unit.is_empty() { s } else { format!("{s} {unit}") };
                let (least, most) = (with(least.unwrap_or_default()), with(most.unwrap_or_default()));
                fail!(
                    "22023",
                    "{} is outside the valid range for parameter \"{name}\" ({least} .. {most})",
                    with(n.to_string())
                );
            }
            Ok(shown(n, &unit))
        }
        _ => Ok(v.to_owned()),
    }
}

/// A number with a unit, in the unit of the setting. The error says if something is there that could be a unit.
fn number(v: &str, unit: &str) -> Result<f64, bool> {
    let v = v.trim_ascii();
    let digits = v.strip_prefix(['-', '+']).unwrap_or(v);
    let (n, rest) = if let Some(hex) = digits.strip_prefix("0x").or(digits.strip_prefix("0X")) {
        let end = hex.find(|c: char| !c.is_ascii_hexdigit()).unwrap_or(hex.len());
        (i64::from_str_radix(&hex[..end], 16).map_err(|_| false)? as f64, &hex[end..])
    } else {
        let mut end = digits.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(digits.len());
        // An exponent, unless the letter begins a unit.
        if let Some(e) = digits[end..].strip_prefix(['e', 'E']) {
            let sign = usize::from(e.starts_with(['-', '+']));
            let n = e[sign..].bytes().take_while(u8::is_ascii_digit).count();
            if n > 0 {
                end += 1 + sign + n;
            }
        }
        (digits[..end].parse::<f64>().map_err(|_| false)?, &digits[end..])
    };
    let n = if v.starts_with('-') { -n } else { n };
    let given = rest.trim_ascii();
    if given.is_empty() {
        return Ok(n);
    }
    let (all, base) = units(unit).ok_or(true)?;
    let (_, size) = all.iter().find(|u| u.0 == given).ok_or(true)?;
    Ok(n * size / base)
}

/// A number in the largest unit that fits.
fn shown(n: f64, unit: &str) -> String {
    let Some((all, base)) = units(unit).filter(|_| n > 0.0) else { return n.to_string() };
    let n = n * base;
    let fits = |u: &&(&str, f64)| n >= u.1 && ((n / u.1).round() - n / u.1).abs() <= 1e-8;
    match all.iter().find(fits) {
        Some((unit, size)) => format!("{}{unit}", (n / size).round()),
        None => n.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// All of these are answers of PostgreSQL 17.
    #[test]
    fn values_as_postgresql_takes_them() {
        for (name, given, want) in [
            ("work_mem", "8192kB", "8MB"),
            ("work_mem", "1.5MB", "1536kB"),
            ("work_mem", "0x100", "256kB"),
            ("maintenance_work_mem", "1TB", "1TB"),
            ("temp_buffers", "100", "800kB"),
            ("enable_seqscan", "of", "off"),
            ("random_page_cost", "1.50", "1.5"),
            ("jit_above_cost", "1e3", "1000"),
            ("default_statistics_target", "1.7", "2"),
            ("statement_timeout", "1.5h", "90min"),
            ("lock_timeout", "10 s", "10s"),
            ("statement_timeout", "0", "0"),
            ("vacuum_cost_delay", "0.5", "500us"),
            ("synchronous_commit", "true", "on"),
            ("default_transaction_isolation", "Repeatable Read", "repeatable read"),
            ("search_path", "a, b", "a, b"),
        ] {
            assert_eq!(checked(name, given).unwrap(), want, "{name} = {given}");
        }
        for (name, given, want) in [
            ("work_mem", "x", "invalid value for parameter \"work_mem\": \"x\""),
            ("work_mem", "5", "5 kB is outside the valid range for parameter \"work_mem\" (64 kB .. 2147483647 kB)"),
            ("work_mem", "5 foo", "invalid value for parameter \"work_mem\": \"5 foo\""),
            ("enable_seqscan", "o", "parameter \"enable_seqscan\" requires a Boolean value"),
            (
                "random_page_cost",
                "-1",
                "-1 is outside the valid range for parameter \"random_page_cost\" (0 .. 1.79769e+308)",
            ),
            (
                "extra_float_digits",
                "99",
                "99 is outside the valid range for parameter \"extra_float_digits\" (-15 .. 3)",
            ),
            ("log_statement", "foo", "invalid value for parameter \"log_statement\": \"foo\""),
        ] {
            assert_eq!(checked(name, given).unwrap_err().message, want);
        }
        assert!(exists("work_mem").unwrap() && exists("my.own").unwrap() && !exists("nope").unwrap());
        assert!(exists("a b.c").is_err());
        for (name, code) in [("block_size", "55P02"), ("max_connections", "55P02"), ("log_statement", "42501")] {
            assert_eq!(may_change(name, false).unwrap_err().code, code);
        }
        assert!(may_change("log_statement", true).is_ok() && may_change("work_mem", false).is_ok());
    }
}
