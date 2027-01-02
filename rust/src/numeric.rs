//! Decimal numbers with the rules of PostgreSQL's `numeric`: exact, with a scale of their own.
//!
//! Most numbers have at most 18 digits. [`small_decimal`] and its companions calculate those in 64 bits;
//! [`Dec`] is for the rest.

use std::cmp::Ordering;

use crate::bytes::push_u64;

const MAX_SCALE: usize = 16383;
const MAX_INT_DIGITS: usize = 131_072;

/// Not every `numeric` is a number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Special {
    Finite,
    NaN,
    /// The sign is in [`Dec::neg`].
    Infinity,
}

/// A decimal number of any size. `digits` holds 0 to 9, most significant first and without leading zeros (empty for
/// zero); the last `scale` digits are the fraction.
#[derive(Clone, Debug)]
pub struct Dec {
    pub neg: bool,
    pub digits: Vec<u8>,
    pub scale: usize,
    pub special: Special,
}

impl Dec {
    pub const ZERO: Dec = Dec::finite(false, Vec::new(), 0);
    pub const NAN: Dec = Dec { neg: false, digits: Vec::new(), scale: 0, special: Special::NaN };

    const fn finite(neg: bool, digits: Vec<u8>, scale: usize) -> Dec {
        Dec { neg, digits, scale, special: Special::Finite }
    }

    const fn infinity(neg: bool) -> Dec {
        Dec { neg, digits: Vec::new(), scale: 0, special: Special::Infinity }
    }

    pub fn is_nan(&self) -> bool {
        self.special == Special::NaN
    }

    pub fn is_finite(&self) -> bool {
        self.special == Special::Finite
    }

    /// Read a number as PostgreSQL does: sign, digits, fraction, exponent, `NaN`, `Infinity`.
    pub fn parse(raw: &[u8]) -> Option<Dec> {
        let space = |b: &u8| matches!(b, b' ' | b'\t' | b'\n' | b'\r');
        let from = raw.iter().position(|b| !space(b))?;
        let to = raw.iter().rposition(|b| !space(b))? + 1;
        let (neg, mut rest) = match &raw[from..to] {
            [b'-', r @ ..] => (true, r),
            [b'+', r @ ..] => (false, r),
            r => (false, r),
        };
        if rest.eq_ignore_ascii_case(b"nan") {
            return if neg { None } else { Some(Dec::NAN) };
        }
        if rest.eq_ignore_ascii_case(b"infinity") || rest.eq_ignore_ascii_case(b"inf") {
            return Some(Dec::infinity(neg));
        }
        let mut digits = Vec::with_capacity(rest.len());
        let mut scale = 0;
        let mut any = false;
        let mut frac = false;
        while let [c, r @ ..] = rest {
            match c {
                b'0'..=b'9' => {
                    any = true;
                    if !digits.is_empty() || *c != b'0' {
                        digits.push(c - b'0');
                    }
                    scale += usize::from(frac);
                }
                b'.' if !frac => frac = true,
                _ => break,
            }
            rest = r;
        }
        if !any {
            return None;
        }
        if let [b'e' | b'E', r @ ..] = rest {
            let (down, exp) = match r {
                [b'-', e @ ..] => (true, e),
                [b'+', e @ ..] => (false, e),
                e => (false, e),
            };
            if exp.is_empty() {
                return None;
            }
            let mut e = 0usize;
            for c in exp {
                if !c.is_ascii_digit() {
                    return None;
                }
                e = e * 10 + usize::from(c - b'0');
                if e > 200_000 {
                    return None;
                }
            }
            if down {
                scale += e;
            } else if e <= scale {
                scale -= e;
            } else {
                if !digits.is_empty() {
                    digits.resize(digits.len() + e - scale, 0);
                }
                scale = 0;
            }
        } else if !rest.is_empty() {
            return None;
        }
        if scale > MAX_SCALE || digits.len().saturating_sub(scale) > MAX_INT_DIGITS {
            return None;
        }
        Some(Dec::finite(neg, digits, scale).normalized())
    }

    /// Without leading zeros and without the sign of zero: `numeric` has no negative zero.
    fn normalized(mut self) -> Dec {
        let lead = self.digits.iter().take_while(|d| **d == 0).count();
        if lead > 0 {
            self.digits.drain(..lead);
        }
        if self.digits.is_empty() {
            self.neg = false;
        }
        self
    }

    pub fn is_zero(&self) -> bool {
        self.is_finite() && self.digits.is_empty()
    }

    pub fn from_i64(v: i64) -> Dec {
        Dec::finite(v < 0, digits_of(v.unsigned_abs()), 0)
    }

    /// m / 10^scale
    pub fn from_parts(m: i128, scale: usize) -> Dec {
        let mut digits = Vec::with_capacity(40);
        let mut rest = m.unsigned_abs();
        while rest > 0 {
            digits.push((rest % 10) as u8);
            rest /= 10;
        }
        digits.reverse();
        Dec::finite(m < 0, digits, scale)
    }

    /// 15 significant digits, like PostgreSQL's cast.
    pub fn from_f64(f: f64) -> Dec {
        if f.is_nan() {
            return Dec::NAN;
        }
        if f.is_infinite() {
            return Dec::infinity(f < 0.0);
        }
        let mut d = Dec::parse(format!("{f:e}").as_bytes()).unwrap_or(Dec::ZERO);
        if d.digits.len() > 15 {
            d = d.round(d.scale as i64 - (d.digits.len() as i64 - 15));
        }
        // "1000000.0" is 1000000.
        while d.scale > 0 && d.digits.last().is_none_or(|x| *x == 0) {
            d.digits.pop();
            d.scale -= 1;
        }
        d
    }

    /// Append the number as text with all digits of its scale.
    pub fn push_text(&self, out: &mut Vec<u8>) {
        if self.is_nan() {
            out.extend_from_slice(b"NaN");
            return;
        }
        if self.neg {
            out.push(b'-');
        }
        if !self.is_finite() {
            out.extend_from_slice(b"Infinity");
            return;
        }
        let int = self.digits.len().saturating_sub(self.scale);
        if int == 0 {
            out.push(b'0');
        }
        out.extend(self.digits[..int].iter().map(|d| b'0' + d));
        if self.scale > 0 {
            out.push(b'.');
            out.resize(out.len() + self.scale.saturating_sub(self.digits.len()), b'0');
            out.extend(self.digits[int..].iter().map(|d| b'0' + d));
        }
    }

    pub fn to_text(&self) -> String {
        let mut b = Vec::with_capacity(self.digits.len() + 8);
        self.push_text(&mut b);
        String::from_utf8(b).unwrap_or_default()
    }

    pub fn to_f64(&self) -> f64 {
        self.to_text().parse().unwrap_or(0.0)
    }

    /// Rounded to an integer, a half away from zero; `None` for what does not fit.
    pub fn to_i64(&self) -> Option<i64> {
        if !self.is_finite() {
            return None;
        }
        self.round(0).to_text().parse().ok()
    }

    /// The digits for a larger scale.
    fn aligned(&self, scale: usize) -> Vec<u8> {
        let mut out = self.digits.clone();
        if !out.is_empty() && scale > self.scale {
            out.resize(out.len() + scale - self.scale, 0);
        }
        out
    }

    /// As PostgreSQL sorts: `NaN` is equal to itself and above everything else.
    pub fn compare(&self, other: &Dec) -> Ordering {
        if self.is_nan() || other.is_nan() {
            return self.is_nan().cmp(&other.is_nan());
        }
        let end = |d: &Dec| match (d.special, d.neg) {
            (Special::Infinity, true) => -1,
            (Special::Infinity, false) => 1,
            _ => 0,
        };
        if !self.is_finite() || !other.is_finite() {
            return end(self).cmp(&end(other));
        }
        if self.neg != other.neg {
            return other.neg.cmp(&self.neg);
        }
        let s = self.scale.max(other.scale);
        let c = mag_cmp(&self.aligned(s), &other.aligned(s));
        if self.neg { c.reverse() } else { c }
    }

    pub fn negate(&self) -> Dec {
        Dec { neg: !self.neg && !self.is_zero() && !self.is_nan(), ..self.clone() }
    }

    pub fn add(&self, b: &Dec) -> Dec {
        if self.is_nan() || b.is_nan() {
            return Dec::NAN;
        }
        match (self.is_finite(), b.is_finite()) {
            (false, false) if self.neg != b.neg => return Dec::NAN,
            (false, _) => return Dec::infinity(self.neg),
            (_, false) => return Dec::infinity(b.neg),
            _ => {}
        }
        let s = self.scale.max(b.scale);
        let (x, y) = (self.aligned(s), b.aligned(s));
        let (neg, digits) = if self.neg == b.neg {
            (self.neg, mag_add(&x, &y))
        } else if mag_cmp(&x, &y).is_lt() {
            (b.neg, mag_sub(&y, &x))
        } else {
            (self.neg, mag_sub(&x, &y))
        };
        Dec::finite(neg, digits, s).normalized()
    }

    pub fn sub(&self, b: &Dec) -> Dec {
        self.add(&b.negate())
    }

    pub fn mul(&self, b: &Dec) -> Dec {
        if self.is_nan() || b.is_nan() {
            return Dec::NAN;
        }
        if !self.is_finite() || !b.is_finite() {
            return if self.is_zero() || b.is_zero() { Dec::NAN } else { Dec::infinity(self.neg != b.neg) };
        }
        let scale = self.scale + b.scale;
        let r = Dec::finite(self.neg != b.neg, mag_mul(&self.digits, &b.digits), scale).normalized();
        if scale > MAX_SCALE { r.round(MAX_SCALE as i64) } else { r }
    }

    /// Exponent to the base 10000 and the leading digit to that base, which is how PostgreSQL stores numbers.
    fn lead(&self) -> (i64, u32) {
        if self.digits.is_empty() {
            return (0, 0);
        }
        let e = self.digits.len() as i64 - self.scale as i64 - 1;
        let w = e.div_euclid(4);
        let take = (e - w * 4) as usize + 1;
        (w, (0..take).fold(0, |v, i| v * 10 + u32::from(self.digits.get(i).copied().unwrap_or(0))))
    }

    /// Quotient with as many digits as PostgreSQL gives it; `None` when dividing by zero.
    pub fn div(&self, b: &Dec) -> Option<Dec> {
        if self.is_nan() || b.is_nan() {
            return Some(Dec::NAN);
        }
        if !self.is_finite() {
            if !b.is_finite() {
                return Some(Dec::NAN);
            }
            return if b.is_zero() { None } else { Some(Dec::infinity(self.neg != b.neg)) };
        }
        if !b.is_finite() {
            return Some(Dec::ZERO);
        }
        if b.is_zero() {
            return None;
        }
        let ((wa, fa), (wb, fb)) = (self.lead(), b.lead());
        let weight = wa - wb - i64::from(fa <= fb);
        let scale = (16 - weight * 4).max(self.scale as i64).max(b.scale as i64).clamp(0, 1000) as usize;
        // self * 10^(scale + b.scale) / (b * 10^self.scale)
        let (mut num, mut den) = (self.digits.clone(), b.digits.clone());
        let up = scale + b.scale;
        if up >= self.scale {
            if !num.is_empty() {
                num.resize(num.len() + up - self.scale, 0);
            }
        } else {
            den.resize(den.len() + self.scale - up, 0);
        }
        let (mut q, rem) = mag_divmod(&num, &den);
        let twice = mag_add(&rem, &rem);
        let lead = twice.iter().take_while(|d| **d == 0).count();
        if mag_cmp(&twice[lead..], &den).is_ge() {
            q = mag_add(&q, &[1]);
        }
        Some(Dec::finite(self.neg != b.neg, q, scale).normalized())
    }

    /// The square root with as many fraction digits as this number has, for what is not negative.
    pub fn sqrt(&self) -> Dec {
        if !self.is_finite() || self.is_zero() {
            return self.clone();
        }
        // The root of self * 100^scale / 10^scale is a whole number with `scale` digits behind the point.
        let mut all = self.digits.clone();
        all.resize(all.len() + self.scale, 0);
        if all.len() % 2 != 0 {
            all.insert(0, 0);
        }
        let (mut root, mut rest): (Vec<u8>, Vec<u8>) = (Vec::new(), Vec::new());
        for pair in all.chunks(2) {
            rest.extend_from_slice(pair);
            rest = bare(rest);
            // The largest d with (20 * root + d) * d <= rest.
            let mut base = bare(mag_add(&root, &root));
            base.push(0);
            let (mut d, mut part) = (0, Vec::new());
            while d < 9 {
                let next = bare(mag_mul(&mag_add(&base, &[d + 1]), &[d + 1]));
                if mag_cmp(&next, &rest).is_gt() {
                    break;
                }
                (d, part) = (d + 1, next);
            }
            rest = bare(mag_sub(&rest, &part));
            if d > 0 || !root.is_empty() {
                root.push(d);
            }
        }
        // More than half a unit is left: round up.
        if mag_cmp(&rest, &root).is_gt() {
            root = mag_add(&root, &[1]);
        }
        Dec::finite(false, root, self.scale).normalized()
    }

    /// Remainder with the sign of the dividend; `None` when dividing by zero.
    pub fn rem(&self, b: &Dec) -> Option<Dec> {
        if !self.is_finite() || b.is_nan() {
            return Some(Dec::NAN);
        }
        if !b.is_finite() {
            return Some(self.clone());
        }
        if b.is_zero() {
            return None;
        }
        let s = self.scale.max(b.scale);
        let (_, rem) = mag_divmod(&self.aligned(s), &b.aligned(s));
        Some(Dec::finite(self.neg, rem, s).normalized())
    }

    /// Round a half away from zero. `places` may be negative; the result has `max(places, 0)` fraction digits.
    pub fn round(&self, places: i64) -> Dec {
        self.adjust(places, true)
    }

    /// Cut off at `places` fraction digits.
    pub fn trunc(&self, places: i64) -> Dec {
        self.adjust(places, false)
    }

    fn adjust(&self, places: i64, half_up: bool) -> Dec {
        if !self.is_finite() {
            return self.clone();
        }
        let scale = places.max(0) as usize;
        if places >= self.scale as i64 {
            return Dec::finite(self.neg, self.aligned(scale), scale);
        }
        let drop = (self.scale as i64 - places) as usize;
        let n = self.digits.len();
        let mut keep = self.digits[..n.saturating_sub(drop)].to_vec();
        if half_up && drop <= n && self.digits[n - drop] >= 5 {
            keep = mag_add(&keep, &[1]);
        }
        if places < 0 && !keep.is_empty() {
            keep.resize(keep.len() + places.unsigned_abs() as usize, 0);
        }
        Dec::finite(self.neg, keep, scale).normalized()
    }

    pub fn floor(&self) -> Dec {
        let t = self.trunc(0);
        if self.neg && t.compare(self).is_ne() { t.sub(&Dec::from_i64(1)) } else { t }
    }

    pub fn ceil(&self) -> Dec {
        let t = self.trunc(0);
        if !self.neg && t.compare(self).is_ne() { t.add(&Dec::from_i64(1)) } else { t }
    }

    /// Binary format of the protocol: number of digits, weight, sign and scale, then the digits to the base 10000.
    pub fn push_pg_binary(&self, out: &mut Vec<u8>) {
        let mut put = |x: u16| out.extend_from_slice(&x.to_be_bytes());
        if !self.is_finite() {
            let sign = if self.is_nan() {
                0xC000
            } else if self.neg {
                0xF000
            } else {
                0xD000
            };
            for x in [0, 0, sign, 0] {
                put(x);
            }
            return;
        }
        // Zeros at both ends, so that groups of four digits meet at the decimal point.
        let int = self.digits.len().saturating_sub(self.scale);
        let front = (4 - int % 4) % 4 + self.scale.saturating_sub(self.digits.len());
        let mut ds = vec![0; front];
        ds.extend_from_slice(&self.digits);
        ds.resize(ds.len() + (4 - self.scale % 4) % 4, 0);
        let groups: Vec<u16> =
            ds.as_chunks::<4>().0.iter().map(|g| g.iter().fold(0, |v, d| v * 10 + u16::from(*d))).collect();
        let lo = groups.iter().take_while(|g| **g == 0).count();
        let hi = groups.iter().rposition(|g| *g != 0).map_or(lo, |i| i + 1);
        let weight = if lo == hi { 0 } else { int.div_ceil(4) as i64 - 1 - lo as i64 };
        put((hi - lo) as u16);
        put(weight as i16 as u16);
        put(if self.neg { 0x4000 } else { 0 });
        put(self.scale as u16);
        groups[lo..hi].iter().for_each(|g| put(*g));
    }

    /// Read the binary format of the protocol.
    pub fn from_pg_binary(raw: &[u8]) -> Option<Dec> {
        if raw.len() < 8 || !raw.len().is_multiple_of(2) {
            return None;
        }
        let words: Vec<u16> = raw.as_chunks::<2>().0.iter().map(|w| u16::from_be_bytes(*w)).collect();
        let (n, sign) = (usize::from(words[0]), words[2]);
        match sign {
            0xC000 => return Some(Dec::NAN),
            0xD000 | 0xF000 => return Some(Dec::infinity(sign == 0xF000)),
            0 | 0x4000 if words.len() == 4 + n => {}
            _ => return None,
        }
        let mut ds = Vec::with_capacity(n * 4);
        for g in &words[4..] {
            if *g > 9999 {
                return None;
            }
            ds.extend_from_slice(&[(g / 1000) as u8, (g / 100 % 10) as u8, (g / 10 % 10) as u8, (g % 10) as u8]);
        }
        // Digits behind the decimal point; if negative, zeros in front of it were left out.
        let frac = (n as i64 - 1 - i64::from(words[1] as i16)) * 4;
        if frac < 0 {
            ds.resize(ds.len() + frac.unsigned_abs() as usize, 0);
        }
        Some(Dec::finite(sign == 0x4000, ds, frac.max(0) as usize).normalized().trunc(i64::from(words[3])))
    }
}

fn digits_of(mut m: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(20);
    while m > 0 {
        out.push((m % 10) as u8);
        m /= 10;
    }
    out.reverse();
    out
}

fn mag_cmp(a: &[u8], b: &[u8]) -> Ordering {
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

/// Without leading zeros.
fn bare(mut m: Vec<u8>) -> Vec<u8> {
    let lead = m.iter().take_while(|d| **d == 0).count();
    m.drain(..lead);
    m
}

fn mag_add(a: &[u8], b: &[u8]) -> Vec<u8> {
    let n = a.len().max(b.len());
    let mut out = vec![0u8; n + 1];
    let mut carry = 0;
    for k in 0..n {
        let digit = |m: &[u8]| if k < m.len() { m[m.len() - 1 - k] } else { 0 };
        let s = carry + digit(a) + digit(b);
        out[n - k] = s % 10;
        carry = s / 10;
    }
    out[0] = carry;
    out
}

/// a - b, where a is not smaller.
fn mag_sub(a: &[u8], b: &[u8]) -> Vec<u8> {
    let mut out = a.to_vec();
    let mut borrow = 0;
    for k in 0..a.len() {
        let y = borrow + if k < b.len() { b[b.len() - 1 - k] } else { 0 };
        let x = &mut out[a.len() - 1 - k];
        borrow = u8::from(*x < y);
        *x = *x + borrow * 10 - y;
    }
    out
}

/// Nine digits to a limb, least significant first.
fn limbs(m: &[u8]) -> Vec<u64> {
    m.rchunks(9).map(|c| c.iter().fold(0, |v, d| v * 10 + u64::from(*d))).collect()
}

fn mag_mul(a: &[u8], b: &[u8]) -> Vec<u8> {
    const LIMB: u64 = 1_000_000_000;
    let (x, y) = (limbs(a), limbs(b));
    let mut acc = vec![0u64; x.len() + y.len()];
    for (i, p) in x.iter().enumerate() {
        let mut carry = 0;
        for (j, q) in y.iter().enumerate() {
            let v = acc[i + j] + p * q + carry;
            acc[i + j] = v % LIMB;
            carry = v / LIMB;
        }
        acc[i + y.len()] += carry;
    }
    let mut out = Vec::with_capacity(acc.len() * 9);
    for limb in acc.iter().rev() {
        let mut p = LIMB / 10;
        while p > 0 {
            out.push((limb / p % 10) as u8);
            p /= 10;
        }
    }
    out
}

/// Quotient and remainder, both possibly with zeros in front of them.
fn mag_divmod(num: &[u8], den: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let den = &den[den.iter().take_while(|d| **d == 0).count()..];
    let mut q = Vec::with_capacity(num.len());
    if den.len() <= 17 {
        // The remainder stays below 10^17, so several digits fit into each step of 64 bits.
        let d = den.iter().fold(0, |v, x| v * 10 + u64::from(*x));
        let step = 18 - den.len();
        let mut r: u64 = 0;
        for part in num.chunks(step) {
            r = part.iter().fold(r, |v, x| v * 10 + u64::from(*x));
            let (now, left) = (r / d, r % d);
            r = left;
            let mut p = pow10(part.len()) as u64 / 10;
            while p > 0 {
                q.push((now / p % 10) as u8);
                p /= 10;
            }
        }
        return (q, digits_of(r));
    }
    let mut rem: Vec<u8> = Vec::with_capacity(den.len() + 1);
    for d in num {
        if !rem.is_empty() || *d != 0 {
            rem.push(*d);
        }
        let mut times = 0;
        while mag_cmp(&rem, den).is_ge() {
            rem = mag_sub(&rem, den);
            let lead = rem.iter().take_while(|d| **d == 0).count();
            rem.drain(..lead);
            times += 1;
        }
        q.push(times);
    }
    (q, rem)
}

const POW10: [i64; 19] = {
    let mut p = [1; 19];
    let mut i = 1;
    while i < 19 {
        p[i] = p[i - 1] * 10;
        i += 1;
    }
    p
};

/// 10^n for n up to 18.
#[inline]
pub fn pow10(n: usize) -> i64 {
    POW10[n]
}

/// A number with at most 18 digits as (m, s) for m / 10^s.
#[inline]
pub fn small_decimal(s: &[u8]) -> Option<(i64, usize)> {
    let (neg, body) = match s {
        [b'-', r @ ..] => (true, r),
        r => (false, r),
    };
    if body.is_empty() || body.len() > 19 {
        return None;
    }
    let mut m: i64 = 0;
    let mut point = None;
    for (i, c) in body.iter().enumerate() {
        let d = c.wrapping_sub(b'0');
        if d <= 9 {
            m = m.wrapping_mul(10).wrapping_add(i64::from(d));
        } else if *c == b'.' && point.is_none() {
            point = Some(i);
        } else {
            return None;
        }
    }
    let digits = body.len() - usize::from(point.is_some());
    if digits > 18 {
        return None;
    }
    Some((if neg { -m } else { m }, point.map_or(0, |p| body.len() - 1 - p)))
}

/// A decimal number times 10^`scale`. `None` if that is not an integer with 64 bits.
#[inline]
pub fn scaled(raw: &[u8], scale: usize) -> Option<i64> {
    let (m, s) = small_decimal(raw)?;
    if s == scale { Some(m) } else { m.checked_mul(pow10(scale.checked_sub(s)?)) }
}

/// Append m / 10^scale with exactly `scale` fraction digits.
pub fn push_scaled(out: &mut Vec<u8>, m: i64, scale: usize) {
    if m < 0 {
        out.push(b'-');
    }
    let u = m.unsigned_abs();
    if scale == 0 {
        push_u64(out, u);
        return;
    }
    let p = POW10[scale] as u64;
    push_u64(out, u / p);
    out.push(b'.');
    // The 1 in front keeps the zeros behind the point; then it becomes the point itself.
    let at = out.len() - 1;
    let mut f = u % p;
    out.resize(at + 1 + scale, b'0');
    for b in out[at + 1..].iter_mut().rev() {
        *b = b'0' + (f % 10) as u8;
        f /= 10;
    }
}

/// Text of m / 10^scale.
pub fn scaled_text(m: i64, scale: usize) -> String {
    let mut out = Vec::with_capacity(24);
    push_scaled(&mut out, m, scale);
    String::from_utf8(out).unwrap_or_default()
}

/// Both numbers with the same scale, if 64 bits are enough.
fn same_scale(a: (i64, usize), b: (i64, usize)) -> Option<(i64, i64, usize)> {
    let s = a.1.max(b.1);
    Some((a.0.checked_mul(POW10[s - a.1])?, b.0.checked_mul(POW10[s - b.1])?, s))
}

/// Compare two numbers as text; `None` if they are too long for that.
pub fn small_cmp(a: &[u8], b: &[u8]) -> Option<Ordering> {
    let (p, q, _) = same_scale(small_decimal(a)?, small_decimal(b)?)?;
    Some(p.cmp(&q))
}

/// What [`small_arith`] calculates.
#[derive(Clone, Copy, Debug)]
pub enum SmallOp {
    Add,
    Sub,
    Mul,
}

/// `None` if 64 bits are not enough.
pub fn small_arith(op: SmallOp, a: (i64, usize), b: (i64, usize)) -> Option<(i64, usize)> {
    let (m, s) = match op {
        SmallOp::Mul => (a.0.checked_mul(b.0)?, a.1 + b.1),
        SmallOp::Add => same_scale(a, b).and_then(|(p, q, s)| Some((p.checked_add(q)?, s)))?,
        SmallOp::Sub => same_scale(a, b).and_then(|(p, q, s)| Some((p.checked_sub(q)?, s)))?,
    };
    if s > 18 || m == i64::MIN { None } else { Some((m, s)) }
}

/// The text every `numeric` with this value and scale has; `None` if it is not a number.
pub fn canonical_numeric(raw: &[u8]) -> Option<String> {
    Dec::parse(raw).map(|d| d.to_text())
}

/// Lay out the shortest digits that identify a float like C's `%g`. `shown` is `d.ddde[-]dd`.
fn push_float(shown: &str, sci_from: i32, out: &mut Vec<u8>) {
    let (mantissa, exp) = shown.split_once('e').unwrap_or((shown, "0"));
    let e: i32 = exp.parse().unwrap_or(0);
    let mut ds = [0u8; 24];
    let mut n = 0;
    for c in mantissa.bytes() {
        match c {
            b'-' => out.push(b'-'),
            b'0'..=b'9' if n < ds.len() => {
                ds[n] = c;
                n += 1;
            }
            _ => {}
        }
    }
    let ds = &ds[..n];
    if e < -4 || e >= sci_from {
        out.push(ds[0]);
        if ds.len() > 1 {
            out.push(b'.');
            out.extend_from_slice(&ds[1..]);
        }
        out.extend_from_slice(if e < 0 { b"e-" } else { b"e+" });
        if e.abs() < 10 {
            out.push(b'0');
        }
        push_u64(out, u64::from(e.unsigned_abs()));
    } else if e < 0 {
        out.extend_from_slice(b"0.");
        out.resize(out.len() + e.unsigned_abs() as usize - 1, b'0');
        out.extend_from_slice(ds);
    } else {
        let int = e as usize + 1;
        out.extend_from_slice(&ds[..int.min(ds.len())]);
        out.resize(out.len() + int.saturating_sub(ds.len()), b'0');
        if ds.len() > int {
            out.push(b'.');
            out.extend_from_slice(&ds[int..]);
        }
    }
}

fn push_not_finite(f: f64, out: &mut Vec<u8>) {
    out.extend_from_slice(if f.is_nan() {
        b"NaN"
    } else if f < 0.0 {
        b"-Infinity"
    } else {
        b"Infinity"
    });
}

/// Append a `float8` as PostgreSQL shows it.
pub fn push_f64(f: f64, out: &mut Vec<u8>) {
    if f.is_finite() { push_float(&format!("{f:e}"), 15, out) } else { push_not_finite(f, out) }
}

/// Append a `float4` as PostgreSQL shows it.
pub fn push_f32(f: f64, out: &mut Vec<u8>) {
    if f.is_finite() { push_float(&format!("{:e}", f as f32), 6, out) } else { push_not_finite(f, out) }
}

/// Text of a `float8`.
pub fn f64_text(f: f64) -> String {
    let mut b = Vec::with_capacity(24);
    push_f64(f, &mut b);
    String::from_utf8(b).unwrap_or_default()
}

/// Read a float with all spellings of `NaN` and `Infinity`; `None` if it is malformed or too large.
pub fn parse_float(raw: &[u8]) -> Option<f64> {
    let s = std::str::from_utf8(raw).ok()?.trim_ascii();
    let f: f64 = s.parse().ok()?;
    if f.is_infinite() && s.bytes().any(|c| c.is_ascii_digit()) { None } else { Some(f) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dec(s: &str) -> Dec {
        Dec::parse(s.as_bytes()).unwrap()
    }

    fn num(s: &str) -> String {
        canonical_numeric(s.as_bytes()).unwrap_or("ERR".into())
    }

    fn div(a: &str, b: &str) -> String {
        dec(a).div(&dec(b)).map_or("DIV0".into(), |r| r.to_text())
    }

    #[test]
    fn reading_numbers() {
        for (raw, want) in [
            ("  -0012.3400 ", "-12.3400"),
            (".5", "0.5"),
            ("5.", "5"),
            ("-0.00", "0.00"),
            ("1.5e3", "1500"),
            ("12e-4", "0.0012"),
            ("1e-3", "0.001"),
            ("nan", "NaN"),
            ("-inf", "-Infinity"),
            ("1.2.3", "ERR"),
            ("", "ERR"),
            ("1e", "ERR"),
            ("abc", "ERR"),
            ("-nan", "ERR"),
            ("1e5x", "ERR"),
            ("1e999999", "ERR"),
        ] {
            assert_eq!(num(raw), want, "{raw}");
        }
    }

    #[test]
    fn exact_arithmetic() {
        assert_eq!(dec("0.1").add(&dec("0.2")).to_text(), "0.3");
        assert_eq!(dec("1.10").sub(&dec("1.1")).to_text(), "0.00");
        assert_eq!(dec("12345678901234567890.12345").add(&dec("0.00005")).to_text(), "12345678901234567890.12350");
        assert_eq!(dec("-1.5").mul(&dec("2.25")).to_text(), "-3.375");
        assert_eq!(dec("99999999999").mul(&dec("99999999999")).to_text(), "9999999999800000000001");
        let big = "9".repeat(200);
        let want = format!("{}8{}1", "9".repeat(199), "0".repeat(199));
        assert_eq!(dec(&big).mul(&dec(&big)).to_text(), want);
        assert_eq!(dec("0.000").mul(&dec("5.0")).to_text(), "0.0000");
        assert_eq!(dec("-7.5").rem(&dec("2")).unwrap().to_text(), "-1.5");
        for (a, b, want) in [
            ("15.31", "4", "3.8275000000000000"),
            ("1", "3", "0.33333333333333333333"),
            ("2", "3", "0.66666666666666666667"),
            ("100", "7", "14.2857142857142857"),
            ("1", "0", "DIV0"),
            ("344453", "1000000", "0.34445300000000000000"),
            ("1", "123456789012345678901234567890", "0.000000000000000000000000000008100000072900000663"),
        ] {
            assert_eq!(div(a, b), want, "{a} / {b}");
        }
    }

    #[test]
    fn rounding_and_order() {
        for (d, places, want) in [
            ("1.005", 2, "1.01"),
            ("-2.5", 0, "-3"),
            ("0.4", 0, "0"),
            ("1255", -1, "1260"),
            ("9.99", 1, "10.0"),
            ("0.05", 1, "0.1"),
            ("0.04", 1, "0.0"),
            ("7", -3, "0"),
        ] {
            assert_eq!(dec(d).round(places).to_text(), want, "{d}");
        }
        assert_eq!(dec("-1.5").floor().to_text(), "-2");
        assert_eq!(dec("-1.5").ceil().to_text(), "-1");
        assert_eq!(dec("1.5").ceil().to_text(), "2");
        assert!(dec("10").compare(&dec("9")).is_gt() && dec("-10").compare(&dec("9")).is_lt());
        assert!(dec("1.0").compare(&dec("1.00")).is_eq() && dec("nan").compare(&dec("inf")).is_gt());
        assert!(dec("-inf").compare(&dec("-5")).is_lt() && dec("-10").compare(&dec("-9")).is_lt());
    }

    #[test]
    fn floats_as_text() {
        for (f, want) in [
            (1.0e20, "1e+20"),
            (1.0e-7, "1e-07"),
            (1.0e15, "1e+15"),
            (1.0e14, "100000000000000"),
            (1.2345678901234568e17, "1.2345678901234568e+17"),
            (0.0001, "0.0001"),
            (-0.0, "-0"),
            (5.0e-324, "5e-324"),
            (123.25, "123.25"),
            (100.0, "100"),
            (0.0, "0"),
            (-1234.5, "-1234.5"),
            (f64::NEG_INFINITY, "-Infinity"),
        ] {
            assert_eq!(f64_text(f), want);
        }
        for (f, want) in [(0.1f32, "0.1"), (16777216.0, "1.6777216e+07"), (1.0e6, "1e+06"), (100000.0, "100000")] {
            let mut b = Vec::new();
            push_f32(f64::from(f), &mut b);
            assert_eq!(String::from_utf8(b).unwrap(), want);
        }
        assert_eq!(Dec::from_f64(0.1).to_text(), "0.1");
        assert_eq!(Dec::from_f64(1.0e6).to_text(), "1000000");
        assert_eq!(Dec::from_f64(1.0e22 / 3.0).to_text(), "3333333333333330000000");
        assert_eq!(parse_float(b" -inf "), Some(f64::NEG_INFINITY));
        assert_eq!(parse_float(b"1e400"), None);
    }

    #[test]
    fn binary_format_round_trip() {
        for t in ["0", "0.00", "1", "-12.340", "10000", "123456789.0001", "0.00001234", "99990000", "NaN", "-Infinity"]
        {
            let mut b = Vec::new();
            dec(t).push_pg_binary(&mut b);
            assert_eq!(Dec::from_pg_binary(&b).unwrap().to_text(), t);
        }
    }

    #[test]
    fn small_numbers_agree_with_large_ones() {
        let all = ["0", "-1", "12.50", "-0.005", "999999999999999999", "0.00000000000000001", "-123456789.987654321"];
        for a in all {
            let (m, s) = small_decimal(a.as_bytes()).unwrap();
            assert_eq!(scaled_text(m, s), a);
            for b in all {
                let y = small_decimal(b.as_bytes()).unwrap();
                if let Some(c) = small_cmp(a.as_bytes(), b.as_bytes()) {
                    assert_eq!(c, dec(a).compare(&dec(b)), "{a} {b}");
                }
                for (op, want) in [
                    (SmallOp::Add, dec(a).add(&dec(b))),
                    (SmallOp::Sub, dec(a).sub(&dec(b))),
                    (SmallOp::Mul, dec(a).mul(&dec(b))),
                ] {
                    if let Some((m, s)) = small_arith(op, (m, s), y) {
                        assert_eq!(scaled_text(m, s), want.to_text(), "{a} {op:?} {b}");
                    }
                }
            }
        }
        for bad in ["", "-", "1e5", "1234567890123456789", "1.2.3", "NaN", "--1"] {
            assert!(small_decimal(bad.as_bytes()).is_none(), "{bad}");
        }
    }
}
