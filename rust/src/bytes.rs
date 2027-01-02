//! Bytes in and out: decimal and hexadecimal text, and the patterns of `LIKE`.

use crate::error::{PgError, Res, pg_err};
use crate::text::lower;

const DIGIT_PAIRS: &[u8; 200] =
    b"0001020304050607080910111213141516171819202122232425262728293031323334353637383940414243444546474849\
5051525354555657585960616263646566676869707172737475767778798081828384858687888990919293949596979899";

/// Append a decimal number.
#[inline]
pub fn push_u64(out: &mut Vec<u8>, x: u64) {
    if x < 10 {
        out.push(b'0' + x as u8);
        return;
    }
    let mut tmp = [0u8; 20];
    let mut pos = 20;
    let mut v = x;
    while v >= 10 {
        let pair = (v % 100) as usize * 2;
        v /= 100;
        pos -= 2;
        tmp[pos] = DIGIT_PAIRS[pair];
        tmp[pos + 1] = DIGIT_PAIRS[pair + 1];
    }
    if v > 0 {
        pos -= 1;
        tmp[pos] = b'0' + v as u8;
    }
    out.extend_from_slice(&tmp[pos..]);
}

/// Append a decimal number with its sign.
#[inline]
pub fn push_i64(out: &mut Vec<u8>, x: i64) {
    if x < 0 {
        out.push(b'-');
    }
    push_u64(out, x.unsigned_abs());
}

/// Append `data` as lower case hexadecimal digits.
pub fn push_hex(out: &mut Vec<u8>, data: &[u8]) {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    out.reserve(data.len() * 2);
    for b in data {
        out.extend_from_slice(&[DIGITS[usize::from(b >> 4)], DIGITS[usize::from(b & 15)]]);
    }
}

/// Bytes of a text of hexadecimal digits.
pub fn decode_hex(s: &[u8]) -> Res<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return Err(pg_err("22023", "invalid hexadecimal data: odd number of digits"));
    }
    let digit = |i: usize| match (s[i] as char).to_digit(16) {
        Some(d) => Ok(d),
        None => {
            let c = s[i..].utf8_chunks().next().and_then(|c| c.valid().chars().next()).unwrap_or('?');
            Err(pg_err("22023", format!("invalid hexadecimal digit: \"{c}\"")))
        }
    };
    (0..s.len()).step_by(2).map(|i| Ok((digit(i)? << 4 | digit(i + 1)?) as u8)).collect()
}

#[inline]
pub fn read_u16_be(src: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([src[at], src[at + 1]])
}

#[inline]
pub fn read_u32_be(src: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([src[at], src[at + 1], src[at + 2], src[at + 3]])
}

#[inline]
pub fn read_u64_be(src: &[u8], at: usize) -> u64 {
    u64::from(read_u32_be(src, at)) << 32 | u64::from(read_u32_be(src, at + 4))
}

/// The error for a text that is not UTF-8 or has a zero byte, with the bytes at which that is so.
pub fn invalid_utf8(raw: &[u8]) -> PgError {
    let zero = raw.iter().position(|b| *b == 0).unwrap_or(raw.len());
    let at = std::str::from_utf8(raw).err().map_or(zero, |e| e.valid_up_to().min(zero));
    let n = match raw.get(at) {
        Some(0xc0..=0xdf) => 2,
        Some(0xe0..=0xef) => 3,
        Some(0xf0..=0xf7) => 4,
        _ => 1,
    };
    let bytes: Vec<String> = raw[at..].iter().take(n).map(|b| format!("0x{b:02x}")).collect();
    pg_err("22021", format!("invalid byte sequence for encoding \"UTF8\": {}", bytes.join(" ")))
}

/// An integer with an optional sign and nothing around it.
#[inline]
pub fn parse_i64(raw: &[u8]) -> Option<i64> {
    let (neg, digits) = match raw {
        [b'-', rest @ ..] => (true, rest),
        [b'+', rest @ ..] => (false, rest),
        _ => (false, raw),
    };
    if digits.is_empty() {
        return None;
    }
    let mut acc: i64 = 0;
    for c in digits {
        let d = i64::from(c.wrapping_sub(b'0'));
        if d > 9 {
            return None;
        }
        // Downwards, because there is one more negative number than positive ones.
        acc = acc.checked_mul(10)?.checked_sub(d)?;
    }
    if neg { Some(acc) } else { acc.checked_neg() }
}

/// Bytes of the character that begins at `at`; 1 inside of one.
#[inline]
pub fn char_len_at(s: &[u8], at: usize) -> usize {
    let n = match s[at] {
        0..0xC0 => 1,
        0xC0..0xE0 => 2,
        0xE0..0xF0 => 3,
        _ => 4,
    };
    n.min(s.len() - at)
}

/// The character at `at` and the number of its bytes.
pub fn code_point(s: &[u8], at: usize) -> (u32, usize) {
    let n = char_len_at(s, at);
    let b = u32::from(s[at]);
    let first = match n {
        1 => b,
        2 => b & 0x1F,
        3 => b & 0x0F,
        _ => b & 0x07,
    };
    (s[at + 1..at + n].iter().fold(first, |c, b| c << 6 | u32::from(b & 0x3F)), n)
}

/// `LIKE` and `ILIKE`: `%` is any text, `_` one character, and `\` takes the next character literally.
pub fn sql_like(text: &[u8], pat: &[u8], ignore_case: bool) -> bool {
    if ignore_case && !(text.is_ascii() && pat.is_ascii()) {
        let low = |b: &[u8]| lower(std::str::from_utf8(b).unwrap_or_default());
        return like_bytes(low(text).as_bytes(), low(pat).as_bytes(), false);
    }
    like_bytes(text, pat, ignore_case)
}

fn like_bytes(text: &[u8], pat: &[u8], ignore_case: bool) -> bool {
    let (mut ti, mut pi) = (0, 0);
    // Where to go on after the last `%`: in the pattern, and in the text.
    let mut star: Option<(usize, usize)> = None;
    while ti < text.len() {
        if let Some(&p) = pat.get(pi) {
            if p == b'%' {
                star = Some((pi, ti));
                pi += 1;
                continue;
            }
            if p == b'_' {
                ti += char_len_at(text, ti);
                pi += 1;
                continue;
            }
            let escaped = if p == b'\\' { pat.get(pi + 1).copied() } else { None };
            let want = escaped.unwrap_or(p);
            if text[ti] == want || ignore_case && text[ti].eq_ignore_ascii_case(&want) {
                ti += 1;
                pi += if escaped.is_some() { 2 } else { 1 };
                continue;
            }
        }
        let Some((star_p, star_t)) = star else { return false };
        ti = star_t + char_len_at(text, star_t);
        star = Some((star_p, ti));
        pi = star_p + 1;
    }
    pat[pi..].iter().all(|c| *c == b'%')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decimal_text_matches_std() {
        let mut cases = vec![0, 1, -1, 9, 10, 11, 99, 100, 101, 109, 110, 999, 1000, 1001, 12345, i64::MAX, i64::MIN];
        cases.extend((0..18).flat_map(|p| [10i64.pow(p), 10i64.pow(p) - 1, 7 * 10i64.pow(p)]));
        for n in cases {
            let mut out = Vec::new();
            push_i64(&mut out, n);
            assert_eq!(out, n.to_string().as_bytes());
            assert_eq!(parse_i64(&out), Some(n));
        }
        for bad in ["", "-", "+", "1x", " 1", "9223372036854775808", "-9223372036854775809", "1_0"] {
            assert_eq!(parse_i64(bad.as_bytes()), None, "{bad}");
        }
    }

    #[test]
    fn like_patterns() {
        let like = |t: &str, p: &str| sql_like(t.as_bytes(), p.as_bytes(), false);
        assert!(like("hello", "h%o") && like("hello", "_ello") && like("", "%") && like("a%b", "a\\%b"));
        assert!(!like("hello", "h_o") && !like("axb", "a\\%b") && !like("", "_") && !like("abc", "ab"));
        assert!(like("zoé", "zo_") && like("mississippi", "%iss%ppi") && !like("mississippi", "%iss%ppx"));
        assert!(sql_like("ÄPFEL".as_bytes(), "äp%".as_bytes(), true) && sql_like(b"ABC", b"a_c", true));
    }

    #[test]
    fn hex_round_trip() {
        let mut out = Vec::new();
        push_hex(&mut out, &[0, 15, 16, 255]);
        assert_eq!(out, b"000f10ff");
        assert_eq!(decode_hex(b"000F10ff").unwrap(), [0, 15, 16, 255]);
        assert!(decode_hex(b"0").is_err() && decode_hex(b"0g").is_err());
    }
}
