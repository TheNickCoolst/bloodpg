//! Sums, averages, spreads and percentiles: what aggregates calculate.

use crate::datetime::Interval;
use crate::error::{Res, pg_err};
use crate::fail;
use crate::func::Func;
use crate::numeric::{Dec, small_decimal};
use crate::value::{Value, compare_for_sort};

/// A sum: `mant / 10^scale`, what does not fit in there, and the floats.
#[derive(Clone, Debug, Default)]
pub struct Total {
    count: u64,
    mant: i128,
    scale: usize,
    /// There was a `numeric`.
    exact: bool,
    float: Option<f64>,
    rest: Option<Box<Dec>>,
    span: Option<Box<Interval>>,
}

impl Total {
    fn add_small(&mut self, m: i64, scale: usize) {
        let m = i128::from(m);
        let sum = if scale <= self.scale {
            m.checked_mul(10i128.pow((self.scale - scale) as u32)).and_then(|m| self.mant.checked_add(m))
        } else {
            let up = self.mant.checked_mul(10i128.pow((scale - self.scale) as u32));
            let sum = up.and_then(|x| x.checked_add(m));
            if sum.is_some() {
                self.scale = scale;
            }
            sum
        };
        match sum {
            Some(s) => self.mant = s,
            None => {
                self.spill();
                (self.mant, self.scale) = (m, scale);
            }
        }
    }

    fn add_large(&mut self, d: &Dec) {
        let sum = self.rest.as_ref().map_or_else(|| d.clone(), |r| r.add(d));
        self.rest = Some(Box::new(sum));
    }

    /// Move what is in `mant` to `rest`.
    fn spill(&mut self) {
        let d = Dec::from_parts(self.mant, self.scale);
        self.add_large(&d);
        self.mant = 0;
    }

    #[inline]
    pub fn add(&mut self, v: &Value) -> Res<()> {
        match v {
            Value::Int(n) => self.add_small(*n, 0),
            Value::Float(f) => self.float = Some(self.float.unwrap_or(0.0) + f),
            Value::Interval(iv) => self.add_span(*iv)?,
            _ => {
                self.exact = true;
                if let Value::Num(s) = v
                    && let Some((m, scale)) = small_decimal(s.as_bytes())
                {
                    self.add_small(m, scale);
                } else {
                    let d = v
                        .as_dec()
                        .ok_or_else(|| pg_err("42883", format!("cannot add up the value \"{}\"", v.to_str())))?;
                    self.add_large(&d);
                }
            }
        }
        self.count += 1;
        Ok(())
    }

    fn add_span(&mut self, iv: Interval) -> Res<()> {
        let sum = match &self.span {
            Some(old) => old.plus(iv).ok_or_else(|| pg_err("22008", "interval out of range"))?,
            None => iv,
        };
        self.span = Some(Box::new(sum));
        Ok(())
    }

    pub fn merge(&mut self, o: &Total) {
        self.count += o.count;
        self.exact |= o.exact;
        if let Some(f) = o.float {
            self.float = Some(self.float.unwrap_or(0.0) + f);
        }
        if let Some(iv) = &o.span {
            // Out of range here means out of range for everybody.
            let sum = self.span.as_ref().map_or(Some(**iv), |s| s.plus(**iv));
            self.span = Some(Box::new(sum.unwrap_or(Interval { months: i32::MAX, days: i32::MAX, us: i64::MAX })));
        }
        let mut o = o.clone();
        if o.scale == self.scale
            && let Some(m) = self.mant.checked_add(o.mant)
        {
            self.mant = m;
        } else {
            o.spill();
        }
        if let Some(d) = &o.rest {
            self.add_large(d);
        }
    }

    fn exact_sum(&self) -> Dec {
        let d = Dec::from_parts(self.mant, self.scale);
        self.rest.as_ref().map_or(d.clone(), |r| r.add(&d))
    }

    pub fn result(&self, avg: bool, wide: bool) -> Res<Value> {
        if let Some(iv) = self.span.as_deref().filter(|_| self.count > 0) {
            let out = if avg { iv.over(self.count as f64) } else { Some(*iv) };
            return out.map(Value::Interval).ok_or_else(|| pg_err("22008", "interval out of range"));
        }
        Ok(self.number(avg, wide))
    }

    fn number(&self, avg: bool, wide: bool) -> Value {
        if self.count == 0 {
            return Value::Null;
        }
        if let Some(f) = self.float {
            let f = if self.mant != 0 || self.rest.is_some() { f + self.exact_sum().to_f64() } else { f };
            return Value::Float(if avg { f / self.count as f64 } else { f });
        }
        if avg {
            let n = Dec::from_parts(i128::from(self.count), 0);
            return self.exact_sum().div(&n).map_or(Value::Null, |d| Value::num(&d));
        }
        match i64::try_from(self.mant) {
            Ok(n) if !self.exact && !wide && self.rest.is_none() => Value::Int(n),
            _ => Value::num(&self.exact_sum()),
        }
    }
}

/// The sum or average of integers, or of decimals with this scale.
pub fn sum_value(count: u64, sum: i128, scale: Option<usize>, avg: bool, wide: bool) -> Value {
    Total { count, mant: sum, scale: scale.unwrap_or(0), exact: scale.is_some(), ..Total::default() }.number(avg, wide)
}

/// For variance and standard deviation: exact for exact numbers, and for floats as Youngs and Cramer do it.
#[derive(Clone, Debug, Default)]
pub struct Spread {
    count: u64,
    /// Sums of the numbers and of their squares.
    sum: Option<Dec>,
    squares: Option<Dec>,
    float: Option<(f64, f64)>,
}

impl Spread {
    pub fn add(&mut self, v: &Value) -> Res<()> {
        self.count += 1;
        if let Value::Float(x) = v {
            let (sum, spread) = self.float.unwrap_or_default();
            let (n, sum) = (self.count as f64, sum + x);
            let t = x * n - sum;
            // The first value only matters if it is not finite: the spread is NaN then.
            let more = if n > 1.0 { t * t / (n * (n - 1.0)) } else { x * 0.0 };
            self.float = Some((sum, spread + more));
            return Ok(());
        }
        let Some(d) = v.as_dec() else { fail!("42883", "cannot calculate with the value \"{}\"", v.to_str()) };
        let plus = |a: &Option<Dec>, b: Dec| Some(a.as_ref().map_or_else(|| b.clone(), |a| a.add(&b)));
        self.squares = plus(&self.squares, d.mul(&d));
        self.sum = plus(&self.sum, d);
        Ok(())
    }

    pub fn merge(&mut self, o: &Spread) {
        if o.count == 0 {
            return;
        }
        if self.count == 0 {
            *self = o.clone();
            return;
        }
        if let (Some((s1, x1)), Some((s2, x2))) = (self.float, o.float) {
            let (n1, n2) = (self.count as f64, o.count as f64);
            let t = s1 / n1 - s2 / n2;
            self.float = Some((s1 + s2, x1 + x2 + n1 * n2 * t * t / (n1 + n2)));
        }
        let plus = |a: &Option<Dec>, b: &Option<Dec>| match (a, b) {
            (Some(a), Some(b)) => Some(a.add(b)),
            (a, b) => a.clone().or_else(|| b.clone()),
        };
        self.sum = plus(&self.sum, &o.sum);
        self.squares = plus(&self.squares, &o.squares);
        self.count += o.count;
    }

    pub fn result(&self, func: Func) -> Value {
        let sample = matches!(func, Func::StddevSamp | Func::VarSamp);
        let root = matches!(func, Func::StddevSamp | Func::StddevPop);
        let less = u64::from(sample);
        if self.count <= less {
            return Value::Null;
        }
        if let Some((_, x)) = self.float {
            let v = x / (self.count - less) as f64;
            return Value::Float(if root { v.sqrt() } else { v });
        }
        let (Some(sum), Some(squares)) = (&self.sum, &self.squares) else { return Value::Null };
        let n = Dec::from_i64(self.count as i64);
        let top = n.mul(squares).sub(&sum.mul(sum));
        if !top.is_finite() {
            return Value::num(&Dec::NAN);
        }
        if top.is_zero() || top.neg {
            return Value::Int(0).as_dec().map_or(Value::Null, |d| Value::num(&d));
        }
        let v = top.div(&n.mul(&Dec::from_i64((self.count - less) as i64)));
        v.map_or(Value::Null, |v| Value::num(&if root { v.sqrt() } else { v }))
    }
}

/// For correlation and covariance, all in floats.
#[derive(Clone, Debug, Default)]
pub struct Pairs {
    count: f64,
    sx: f64,
    sxx: f64,
    sy: f64,
    syy: f64,
    sxy: f64,
}

impl Pairs {
    /// The first argument is the one that depends on the second one.
    pub fn add(&mut self, y: &Value, x: &Value) {
        let (Some(y), Some(x)) = (y.as_f64(), x.as_f64().filter(|_| !x.is_null())) else { return };
        self.count += 1.0;
        let n = self.count;
        (self.sx, self.sy) = (self.sx + x, self.sy + y);
        if n > 1.0 {
            let (tx, ty, scale) = (x * n - self.sx, y * n - self.sy, 1.0 / (n * (n - 1.0)));
            self.sxx += tx * tx * scale;
            self.syy += ty * ty * scale;
            self.sxy += tx * ty * scale;
        }
    }

    pub fn merge(&mut self, o: &Pairs) {
        if o.count == 0.0 {
            return;
        }
        if self.count == 0.0 {
            *self = o.clone();
            return;
        }
        let (n1, n2) = (self.count, o.count);
        let n = n1 + n2;
        let (tx, ty) = (self.sx / n1 - o.sx / n2, self.sy / n1 - o.sy / n2);
        self.sxx += o.sxx + n1 * n2 * tx * tx / n;
        self.syy += o.syy + n1 * n2 * ty * ty / n;
        self.sxy += o.sxy + n1 * n2 * tx * ty / n;
        (self.sx, self.sy, self.count) = (self.sx + o.sx, self.sy + o.sy, n);
    }

    pub fn result(&self, func: Func) -> Value {
        let v = match func {
            Func::CovarPop if self.count >= 1.0 => self.sxy / self.count,
            Func::CovarSamp if self.count >= 2.0 => self.sxy / (self.count - 1.0),
            Func::Corr if self.count >= 1.0 && self.sxx != 0.0 && self.syy != 0.0 => {
                self.sxy / (self.sxx * self.syy).sqrt()
            }
            _ => return Value::Null,
        };
        Value::Float(v)
    }
}

/// `percentile_cont`, `percentile_disc` and `mode` of values in their order. Several shares give an array.
pub fn percentile(func: Func, vals: &[&Value], share: &Value) -> Res<Value> {
    if func == Func::Mode {
        let same = |a: &&Value, b: &&Value| compare_for_sort(a, b, false).is_eq();
        let mut best: &[&Value] = &[];
        for run in vals.chunk_by(same) {
            if run.len() > best.len() {
                best = run;
            }
        }
        return Ok(best.first().map_or(Value::Null, |v| (*v).clone()));
    }
    if let Value::Text(s) = share
        && s.as_str().starts_with('{')
    {
        if vals.is_empty() {
            return Ok(Value::Null);
        }
        let mut all = Vec::new();
        for p in crate::scalar::elems(share)? {
            all.push(match p {
                None => None,
                Some(p) => Some(one_percentile(func, vals, &Value::Text(p))?).filter(|v| !v.is_null()),
            });
        }
        let texts: Vec<Option<String>> = all.iter().map(|v| v.as_ref().map(Value::to_text)).collect();
        return Ok(Value::text(crate::value::array_text(texts.iter().map(Option::as_deref))));
    }
    one_percentile(func, vals, share)
}

fn one_percentile(func: Func, vals: &[&Value], share: &Value) -> Res<Value> {
    let p = match share {
        Value::Null => return Ok(Value::Null),
        Value::Text(s) => crate::numeric::parse_float(s.as_bytes()),
        v => v.as_f64(),
    };
    let Some(p) = p.filter(|p| (0.0..=1.0).contains(p)) else {
        fail!("22003", "percentile value {} is not between 0 and 1", share.to_str());
    };
    let n = vals.len();
    if n == 0 {
        return Ok(Value::Null);
    }
    if func == Func::PercentileDisc {
        let at = (p * n as f64).ceil().max(1.0) as usize - 1;
        return Ok(vals[at.min(n - 1)].clone());
    }
    let at = p * (n - 1) as f64;
    let (lo, hi) = (vals[at.floor() as usize], vals[(at.ceil() as usize).min(n - 1)]);
    let part = at - at.floor();
    if let (Value::Interval(a), Value::Interval(b)) = (lo, hi) {
        let between = || a.plus(b.plus(a.negate()?)?.times(part)?);
        return between().map(Value::Interval).ok_or_else(|| pg_err("22008", "interval out of range"));
    }
    match (lo.as_f64(), hi.as_f64()) {
        (Some(a), Some(b)) => Ok(Value::Float(if part == 0.0 { a } else { a + part * (b - a) })),
        _ => fail!("42883", "percentile_cont needs numbers or intervals"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spread(func: Func, all: &[&str]) -> String {
        let mut s = Spread::default();
        for x in all {
            s.add(&Value::Num((*x).into())).unwrap();
        }
        s.result(func).to_text()
    }

    #[test]
    fn as_postgres_calculates_them() {
        // From PostgreSQL 17.2.
        assert_eq!(spread(Func::VarSamp, &["1", "2", "3", "4"]), "1.6666666666666667");
        assert_eq!(spread(Func::StddevSamp, &["1", "2", "3", "4"]), "1.2909944487358056");
        assert_eq!(spread(Func::StddevPop, &["1", "2", "3", "4"]), "1.1180339887498948");
        assert_eq!(spread(Func::VarPop, &["5", "5"]), "0");
        let mut a = Pairs::default();
        let (mut b, mut all) = (a.clone(), a.clone());
        for i in 0..10 {
            let (y, x) = (Value::Int(i * i), Value::Int(i));
            if i < 4 {
                a.add(&y, &x)
            } else {
                b.add(&y, &x)
            }
            all.add(&y, &x);
        }
        a.merge(&b);
        let near = |f| (a.result(f).as_f64().unwrap() - all.result(f).as_f64().unwrap()).abs() < 1e-9;
        assert!(near(Func::Corr) && near(Func::CovarPop) && near(Func::CovarSamp));
    }

    #[test]
    fn percentiles() {
        let v: Vec<Value> = [1, 2, 3, 4].map(Value::Int).to_vec();
        let all: Vec<&Value> = v.iter().collect();
        let p = |f, s: &str| percentile(f, &all, &Value::text(s)).map(|v| v.to_text()).map_err(|e| e.code);
        assert_eq!(p(Func::PercentileCont, "0.5").as_deref(), Ok("2.5"));
        assert_eq!(p(Func::PercentileDisc, "0.5").as_deref(), Ok("2"));
        assert_eq!(p(Func::PercentileDisc, "{0,0.5,1}").as_deref(), Ok("{1,2,4}"));
        assert_eq!(p(Func::PercentileCont, "1.5"), Err("22003"));
        let twice = [&v[0], &v[1], &v[1], &v[2]];
        assert_eq!(percentile(Func::Mode, &twice, &Value::Null).unwrap().as_i64(), Some(2));
    }
}
