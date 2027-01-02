//! Expressions that are calculated for the rows of a whole block at once: integers, dates, times and decimals with a
//! fixed number of digits behind the point, all of them as 64-bit integers.
//!
//! Whatever does not fit ends with `false`. The statement then runs row by row, which also reports the error if there is
//! one.

use crate::ast::{BinOp, Case, Expr};
use crate::datetime::{DAY_US, civil_from_days, days_from_civil};
use crate::func::Func;
use crate::numeric::{Dec, pow10, scaled, small_decimal};
use crate::scalar::{iso_week, weekday};
use crate::scanplan::{Test, is_int_backed, test_of, typed_int};
use crate::schema::{ColDef, TableSchema, TypeId};
use crate::shard::{Shard, View};
use crate::value::Value;
use crate::with_ints;

/// Rows of a block that count.
#[derive(Debug, Default)]
pub struct Picked {
    pub block: usize,
    pub len: usize,
    /// Empty if all rows of the block count.
    pub slots: Vec<u16>,
    /// Some of them are not as stored: the undo log has their values.
    pub older: bool,
}

impl Picked {
    #[inline]
    pub fn slot(&self, i: usize) -> usize {
        if self.slots.is_empty() { i } else { usize::from(self.slots[i]) }
    }

    /// Keep only the rows at these places.
    pub fn keep(&mut self, places: &[u16]) {
        if self.slots.is_empty() {
            self.slots.extend_from_slice(places);
        } else {
            squeeze(&mut self.slots, places);
        }
        self.len = places.len();
    }
}

/// Keep only what is at these places, which are in order.
pub fn squeeze<T: Copy>(all: &mut Vec<T>, places: &[u16]) {
    if !all.is_empty() {
        places.iter().enumerate().for_each(|(to, from)| all[to] = all[usize::from(*from)]);
        all.truncate(places.len());
    }
}

/// Where values are read.
#[derive(Clone, Copy)]
pub struct Rows<'a> {
    pub sh: &'a Shard,
    pub p: &'a Picked,
    pub view: View,
}

/// What the integers mean.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Int(TypeId),
    /// A `numeric` with so many digits behind the point.
    Scaled(usize),
    /// Only whether it is NULL.
    Presence,
}

impl Kind {
    pub fn of(c: &ColDef) -> Option<Kind> {
        if c.ty == TypeId::Numeric {
            c.scale().map(Kind::Scaled)
        } else {
            is_int_backed(c.ty).then_some(Kind::Int(c.ty))
        }
    }

    pub fn value(self, n: i64) -> Value {
        match self {
            Kind::Int(ty) => typed_int(n, ty),
            Kind::Scaled(s) => Value::num(&Dec::from_parts(i128::from(n), s)),
            Kind::Presence => Value::Null,
        }
    }

    pub fn scale(self) -> Option<usize> {
        if let Kind::Scaled(s) = self { Some(s) } else { None }
    }

    /// Digits behind the point of a number. `None`: it is no number.
    fn digits(self) -> Option<usize> {
        match self {
            Kind::Int(ty) if ty.is_int() => Some(0),
            Kind::Scaled(s) => Some(s),
            _ => None,
        }
    }
}

/// Integers for the rows that were picked.
#[derive(Debug, Default)]
pub struct Vector {
    /// 0 for NULL.
    pub ints: Vec<i64>,
    /// Empty if there is no NULL.
    pub nulls: Vec<bool>,
}

impl Vector {
    fn push(&mut self, v: Option<i64>) {
        if v.is_none() && self.nulls.is_empty() {
            self.nulls.resize(self.ints.len(), false);
        }
        if v.is_none() || !self.nulls.is_empty() {
            self.nulls.push(v.is_none());
        }
        self.ints.push(v.unwrap_or(0));
    }

    fn clear(&mut self) {
        self.ints.clear();
        self.nulls.clear();
    }

    /// The same value for all rows.
    fn fill(&mut self, n: usize, v: Option<i64>) {
        self.clear();
        self.ints.resize(n, v.unwrap_or(0));
        if v.is_none() {
            self.nulls.resize(n, true);
        }
    }

    fn set(&mut self, i: usize, v: Option<i64>) {
        if v.is_none() && self.nulls.is_empty() {
            self.nulls.resize(self.ints.len(), false);
        }
        if let Some(null) = self.nulls.get_mut(i) {
            *null = v.is_none();
        }
        self.ints[i] = v.unwrap_or(0);
    }

    #[inline]
    pub fn is_null(&self, i: usize) -> bool {
        !self.nulls.is_empty() && self.nulls[i]
    }

    /// Take the values of a column out of a block. False: one of them does not fit.
    pub fn gather(&mut self, r: Rows, col: usize, kind: Kind) -> bool {
        let Rows { sh, p, view } = r;
        self.clear();
        let c = &sh.blocks[p.block].cols[col];
        if p.older {
            for i in 0..p.len {
                let v = match (sh.read(p.block, p.slot(i), col, view), kind) {
                    (Value::Null, _) => None,
                    (_, Kind::Presence) => Some(0),
                    (Value::Num(s), Kind::Scaled(scale)) => match scaled(s.as_bytes(), scale) {
                        Some(n) => Some(n),
                        None => return false,
                    },
                    (v, _) => v.stored_int(),
                };
                self.push(v);
            }
            return true;
        }
        match (kind, c.ints()) {
            (Kind::Presence, _) => self.ints.resize(p.len, 0),
            (Kind::Int(_), Some(xs)) => with_ints!(xs, xs => {
                if p.slots.is_empty() {
                    self.ints.extend(xs[..p.len].iter().map(|x| i64::from(*x)));
                } else {
                    self.ints.extend(p.slots.iter().map(|s| i64::from(xs[usize::from(*s)])));
                }
            }),
            (Kind::Scaled(scale), None) => {
                for i in 0..p.len {
                    let raw = c.text(p.slot(i));
                    // NULL is stored as an empty text.
                    match scaled(raw, scale) {
                        Some(n) => self.ints.push(n),
                        None if raw.is_empty() => self.ints.push(0),
                        None => return false,
                    }
                }
            }
            _ => return false,
        }
        if c.nulls().is_some() {
            self.nulls.extend((0..p.len).map(|i| c.is_null(p.slot(i))));
            if !self.nulls.contains(&true) {
                self.nulls.clear();
            }
        }
        true
    }

    /// NULL wherever `o` is, and 0 in all of these places.
    fn take_nulls(&mut self, o: &[bool]) {
        if self.nulls.is_empty() {
            self.nulls.extend_from_slice(o);
        } else {
            self.nulls.iter_mut().zip(o).for_each(|(a, b)| *a |= *b);
        }
    }

    fn clean(&mut self) {
        self.ints.iter_mut().zip(&self.nulls).filter(|(_, null)| **null).for_each(|(x, _)| *x = 0);
    }

    /// Replace each value that is not NULL. False if `f` has no result for one of them.
    fn each(&mut self, mut f: impl FnMut(i64) -> Option<i64>) -> bool {
        if self.nulls.is_empty() {
            return self.ints.iter_mut().all(|x| f(*x).map(|y| *x = y).is_some());
        }
        self.ints.iter_mut().zip(&self.nulls).all(|(x, null)| *null || f(*x).map(|y| *x = y).is_some())
    }

    /// `self op b` for each row.
    fn combine(&mut self, op: BinOp, b: &Vector) -> bool {
        if !b.nulls.is_empty() {
            self.take_nulls(&b.nulls);
        }
        let mut bad = false;
        let pairs = self.ints.iter_mut().zip(&b.ints);
        match op {
            BinOp::Add => pairs.for_each(|(x, y)| {
                let (r, over) = x.overflowing_add(*y);
                (*x, bad) = (r, bad | over);
            }),
            BinOp::Sub => pairs.for_each(|(x, y)| {
                let (r, over) = x.overflowing_sub(*y);
                (*x, bad) = (r, bad | over);
            }),
            BinOp::Mul => pairs.for_each(|(x, y)| {
                let (r, over) = x.overflowing_mul(*y);
                (*x, bad) = (r, bad | over);
            }),
            _ => {
                let nulls = &self.nulls;
                for (i, (x, y)) in pairs.enumerate() {
                    if !nulls.is_empty() && nulls[i] {
                        continue;
                    }
                    let r = if op == BinOp::Div { x.checked_div(*y) } else { x.checked_rem(*y) };
                    match r {
                        Some(r) => *x = r,
                        None => return false,
                    }
                }
            }
        }
        if !self.nulls.is_empty() {
            self.clean();
        }
        !bad
    }

    /// `self op n` for each row.
    fn combine_fixed(&mut self, op: BinOp, n: i64) -> bool {
        let mut bad = false;
        match op {
            BinOp::Add => self.ints.iter_mut().for_each(|x| {
                let (r, over) = x.overflowing_add(n);
                (*x, bad) = (r, bad | over);
            }),
            BinOp::Sub => self.ints.iter_mut().for_each(|x| {
                let (r, over) = x.overflowing_sub(n);
                (*x, bad) = (r, bad | over);
            }),
            BinOp::Mul => self.ints.iter_mut().for_each(|x| {
                let (r, over) = x.overflowing_mul(n);
                (*x, bad) = (r, bad | over);
            }),
            // Dividing 32 bits takes a fraction of the time.
            BinOp::Mod if (1..=i64::from(u32::MAX)).contains(&n) => {
                for x in &mut self.ints {
                    *x = match u32::try_from(*x) {
                        Ok(x) => i64::from(x % n as u32),
                        Err(_) => *x % n,
                    };
                }
            }
            BinOp::Div if (1..=i64::from(u32::MAX)).contains(&n) => {
                for x in &mut self.ints {
                    *x = match u32::try_from(*x) {
                        Ok(x) => i64::from(x / n as u32),
                        Err(_) => *x / n,
                    };
                }
            }
            BinOp::Div => return self.each(|x| x.checked_div(n)),
            _ => return self.each(|x| x.checked_rem(n)),
        }
        if !self.nulls.is_empty() {
            self.clean();
        }
        !bad
    }
}

/// A part of a date or time that `extract` returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Year,
    Quarter,
    Month,
    /// Months since the year 0: what `date_trunc('month', ..)` tells apart.
    MonthNumber,
    Week,
    Day,
    Dow,
    IsoDow,
    Doy,
    Hour,
    Minute,
}

impl Part {
    fn named(name: &str) -> Option<Part> {
        Some(match name {
            "year" | "years" => Part::Year,
            "quarter" => Part::Quarter,
            "month" | "months" => Part::Month,
            "week" => Part::Week,
            "day" | "days" => Part::Day,
            "dow" => Part::Dow,
            "isodow" => Part::IsoDow,
            "doy" => Part::Doy,
            "hour" | "hours" => Part::Hour,
            "minute" | "minutes" => Part::Minute,
            _ => return None,
        })
    }

    /// Of a day, which is counted from 1970.
    fn of(self, days: i64) -> i64 {
        let (y, m, d) = civil_from_days(days);
        match self {
            // There is no year 0: what comes before 1 is 1 BC.
            Part::Year => {
                if y <= 0 {
                    y - 1
                } else {
                    y
                }
            }
            Part::Quarter => (m - 1) / 3 + 1,
            Part::Month => m,
            Part::MonthNumber => y * 12 + m - 1,
            Part::Week => iso_week(days).1,
            Part::Day => d,
            Part::Dow => weekday(days),
            Part::IsoDow => (weekday(days) + 6) % 7 + 1,
            Part::Doy => days - days_from_civil(y, 1, 1) + 1,
            Part::Hour | Part::Minute => 0,
        }
    }

    fn range(self, days: (i64, i64)) -> (i64, i64) {
        match self {
            Part::Year | Part::MonthNumber => (self.of(days.0), self.of(days.1)),
            Part::Quarter => (1, 4),
            Part::Month => (1, 12),
            Part::Week => (1, 53),
            Part::Day => (1, 31),
            Part::Dow => (0, 6),
            Part::IsoDow => (1, 7),
            Part::Doy => (1, 366),
            Part::Hour => (0, 23),
            Part::Minute => (0, 59),
        }
    }
}

/// Something that is calculated from the columns of a row.
#[derive(Clone, Debug)]
pub enum Calc {
    Column(usize, Kind),
    Fixed(i64),
    Null,
    Op(BinOp, Box<Calc>, Box<Calc>),
    /// How many whole units a time has; with `back`, the time at which the last of them has begun.
    Units {
        of: Box<Calc>,
        unit: i64,
        shift: i64,
        back: bool,
    },
    /// `days`: it is a date, not a time.
    Part {
        of: Box<Calc>,
        part: Part,
        days: bool,
    },
    Case(Vec<(Test, Calc)>, Box<Calc>),
}

/// The columns behind the slots of an expression.
#[derive(Clone, Copy)]
pub struct Source<'a> {
    pub schema: &'a TableSchema,
    pub cols: &'a [usize],
    pub base: usize,
}

impl Source<'_> {
    /// The column of the table behind an expression.
    pub fn column(&self, e: &Expr) -> Option<usize> {
        let Expr::Slot(i) = e else { return None };
        self.cols.get(i.checked_sub(self.base)?).copied().filter(|c| *c < self.schema.cols.len())
    }
}

/// Bring a number with `from` digits behind the point to `to` of them.
fn aligned(c: Calc, from: usize, to: usize) -> Option<Calc> {
    Some(match (c, to - from) {
        (c, 0) => c,
        (Calc::Fixed(n), more) => Calc::Fixed(n.checked_mul(pow10(more))?),
        (Calc::Null, _) => Calc::Null,
        (c, more) => Calc::Op(BinOp::Mul, Box::new(c), Box::new(Calc::Fixed(pow10(more)))),
    })
}

/// More digits than this do not fit.
const MOST_DIGITS: usize = 17;

/// Two numbers with the same number of digits behind the point.
fn both(a: (Calc, Kind), b: (Calc, Kind)) -> Option<(Calc, Calc, Kind)> {
    let (x, y) = (a.1.digits()?, b.1.digits()?);
    let to = x.max(y);
    let whole = matches!((a.1, b.1), (Kind::Int(_), Kind::Int(_)));
    let kind = if whole { Kind::Int(TypeId::Int8) } else { Kind::Scaled(to) };
    Some((aligned(a.0, x, to)?, aligned(b.0, y, to)?, kind))
}

impl Calc {
    /// How an expression is calculated, and what its values are. `None` if this cannot do it.
    pub fn of(e: &Expr, s: Source) -> Option<(Calc, Kind)> {
        Some(match e {
            Expr::Slot(_) => {
                let col = s.column(e)?;
                let kind = Kind::of(&s.schema.cols[col])?;
                (Calc::Column(col, kind), kind)
            }
            Expr::Lit(Value::Int(n)) => (Calc::Fixed(*n), Kind::Int(TypeId::Int8)),
            Expr::Lit(Value::Num(t)) => {
                let (n, scale) = small_decimal(t.as_bytes())?;
                (Calc::Fixed(n), Kind::Scaled(scale))
            }
            Expr::Lit(Value::Null) => (Calc::Null, Kind::Int(TypeId::Int8)),
            Expr::Neg(x) => {
                let (c, kind) = Calc::of(x, s)?;
                kind.digits()?;
                (Calc::Op(BinOp::Sub, Box::new(Calc::Fixed(0)), Box::new(c)), kind)
            }
            Expr::AsArray { expr, oid: 20 | 21 | 23 } => {
                Calc::of(expr, s).filter(|c| matches!(c.1, Kind::Int(t) if t.is_int()))?
            }
            Expr::Cast { expr, ty } => {
                let (c, kind) = Calc::of(expr, s)?;
                match (kind, ty) {
                    (Kind::Int(t), TypeId::Int8) if t.is_int() => (c, Kind::Int(TypeId::Int8)),
                    (Kind::Int(t), ty) if t == *ty => (c, kind),
                    (Kind::Int(TypeId::Timestamp), TypeId::Date) => {
                        (units(c, DAY_US, 0, false), Kind::Int(TypeId::Date))
                    }
                    (Kind::Int(TypeId::Timestamptz), TypeId::Date) if crate::zone::is_utc() => {
                        (units(c, DAY_US, 0, false), Kind::Int(TypeId::Date))
                    }
                    _ => return None,
                }
            }
            Expr::Bin { op: op @ (BinOp::Add | BinOp::Sub), left, right } => {
                let (a, b, kind) = both(Calc::of(left, s)?, Calc::of(right, s)?)?;
                (Calc::Op(*op, Box::new(a), Box::new(b)), kind)
            }
            Expr::Bin { op: BinOp::Mul, left, right } => {
                let (a, b) = (Calc::of(left, s)?, Calc::of(right, s)?);
                let digits = a.1.digits()? + b.1.digits()?;
                let whole = matches!((a.1, b.1), (Kind::Int(_), Kind::Int(_)));
                if digits > MOST_DIGITS {
                    return None;
                }
                let kind = if whole { Kind::Int(TypeId::Int8) } else { Kind::Scaled(digits) };
                (Calc::Op(BinOp::Mul, Box::new(a.0), Box::new(b.0)), kind)
            }
            Expr::Bin { op: op @ (BinOp::Div | BinOp::Mod), left, right } => {
                let (a, b) = (Calc::of(left, s)?, Calc::of(right, s)?);
                let int = |k: Kind| matches!(k, Kind::Int(t) if t.is_int());
                // Dividing decimals gives more digits than there are here.
                if !int(a.1) || !int(b.1) {
                    return None;
                }
                (Calc::Op(*op, Box::new(a.0), Box::new(b.0)), Kind::Int(TypeId::Int8))
            }
            Expr::Case(c) => Calc::case(c, s)?,
            Expr::Call(c) if matches!(c.func, Func::DateTrunc | Func::Extract) && c.args.len() == 2 => {
                let Expr::Lit(Value::Text(unit)) = &c.args[0] else { return None };
                let (of, kind) = Calc::of(&c.args[1], s)?;
                let days = match kind {
                    Kind::Int(TypeId::Timestamp) => false,
                    Kind::Int(TypeId::Timestamptz) if crate::zone::is_utc() => false,
                    Kind::Int(TypeId::Date) if c.func == Func::Extract => true,
                    _ => return None,
                };
                let unit = unit.as_str().to_ascii_lowercase();
                if c.func == Func::Extract {
                    let part = Part::named(&unit)?;
                    if days && matches!(part, Part::Hour | Part::Minute) {
                        return None;
                    }
                    return Some((Calc::Part { of: Box::new(of), part, days }, Kind::Scaled(0)));
                }
                let (length, shift) = match unit.as_str() {
                    "second" => (1_000_000, 0),
                    "minute" => (60_000_000, 0),
                    "hour" => (3_600_000_000, 0),
                    "day" => (DAY_US, 0),
                    // 1970 has begun with a Thursday.
                    "week" => (7 * DAY_US, 3 * DAY_US),
                    _ => return None,
                };
                (units(of, length, shift, true), kind)
            }
            _ => return None,
        })
    }

    fn case(c: &Case, s: Source) -> Option<(Calc, Kind)> {
        if c.operand.is_some() {
            return None;
        }
        let mut all = Vec::new();
        for (_, e) in &c.whens {
            all.push(Calc::of(e, s)?);
        }
        all.push(c.other.as_ref().map_or(Some((Calc::Null, Kind::Int(TypeId::Int8))), |e| Calc::of(e, s))?);
        // All of them get the type of the first one that is not NULL, and as many digits as the longest has.
        let known = all.iter().filter(|x| !matches!(x.0, Calc::Null)).map(|x| x.1);
        let kind = known.clone().next()?;
        let kind = match known.map(Kind::digits).collect::<Option<Vec<_>>>() {
            Some(d) if all.iter().any(|x| matches!(x.1, Kind::Scaled(_))) => Kind::Scaled(d.into_iter().max()?),
            Some(_) => Kind::Int(TypeId::Int8),
            None if all.iter().all(|x| x.1 == kind || matches!(x.0, Calc::Null)) => kind,
            None => return None,
        };
        let mut parts = all.into_iter().map(|(x, k)| match (k.digits(), kind.digits()) {
            (Some(from), Some(to)) => aligned(x, from, to),
            _ => Some(x),
        });
        let mut whens = Vec::new();
        for (test, _) in &c.whens {
            let test = test_of(test, s.schema, s.cols, s.base);
            if matches!(test, Test::Other) {
                return None;
            }
            whens.push((test, parts.next()??));
        }
        Some((Calc::Case(whens, Box::new(parts.next()??)), kind))
    }

    /// How to tell the groups of an expression apart: with numbers that are as close to each other as possible.
    pub fn for_key(e: &Expr, s: Source) -> Option<Calc> {
        if let Expr::Call(c) = e
            && let (Func::DateTrunc, [Expr::Lit(Value::Text(unit)), of]) = (c.func, c.args.as_slice())
            && let Some(months) = match unit.as_str().to_ascii_lowercase().as_str() {
                "month" => Some(1),
                "quarter" => Some(3),
                "year" => Some(12),
                _ => None,
            }
        {
            let (of, kind) = Calc::of(of, s)?;
            let fine =
                kind == Kind::Int(TypeId::Timestamp) || kind == Kind::Int(TypeId::Timestamptz) && crate::zone::is_utc();
            let number = Calc::Part { of: Box::new(of), part: Part::MonthNumber, days: false };
            return fine.then(|| if months == 1 { number } else { units(number, months, 0, false) });
        }
        Some(match Calc::of(e, s)?.0 {
            Calc::Units { of, unit, shift, .. } => Calc::Units { of, unit, shift, back: false },
            c => c,
        })
    }

    /// Is it no more than a column?
    pub fn as_column(&self) -> Option<(usize, Kind)> {
        if let Calc::Column(c, k) = self { Some((*c, *k)) } else { None }
    }

    /// About how many ns it takes for a row.
    pub fn cost(&self) -> usize {
        match self {
            Calc::Column(_, Kind::Scaled(_)) => 8,
            Calc::Column(..) => 2,
            Calc::Fixed(_) | Calc::Null => 1,
            Calc::Op(_, a, b) => 2 + a.cost() + b.cost(),
            Calc::Units { of, .. } | Calc::Part { of, .. } => 4 + of.cost(),
            Calc::Case(whens, other) => 5 + other.cost() + whens.iter().map(|w| 5 + w.1.cost()).sum::<usize>(),
        }
    }

    /// Bounds of its values, given those of the columns.
    pub fn range(&self, bounds: &dyn Fn(usize) -> Option<(i64, i64)>) -> Option<(i64, i64)> {
        let wider = |a: (i64, i64), b: (i64, i64)| (a.0.min(b.0), a.1.max(b.1));
        Some(match self {
            Calc::Column(c, Kind::Int(_)) => bounds(*c)?,
            Calc::Column(..) | Calc::Null => return None,
            Calc::Fixed(n) => (*n, *n),
            Calc::Op(op, a, b) => {
                let (x, y) = (a.range(bounds)?, b.range(bounds)?);
                match op {
                    BinOp::Add => (x.0.checked_add(y.0)?, x.1.checked_add(y.1)?),
                    BinOp::Sub => (x.0.checked_sub(y.1)?, x.1.checked_sub(y.0)?),
                    BinOp::Mul => {
                        let all = [
                            x.0.checked_mul(y.0)?,
                            x.0.checked_mul(y.1)?,
                            x.1.checked_mul(y.0)?,
                            x.1.checked_mul(y.1)?,
                        ];
                        (*all.iter().min()?, *all.iter().max()?)
                    }
                    BinOp::Mod if y.0 == y.1 && y.0 > 0 => {
                        let most = y.0 - 1;
                        (if x.0 < 0 { (-most).max(x.0) } else { 0 }, if x.1 > 0 { most.min(x.1) } else { 0 })
                    }
                    BinOp::Div if y.0 == y.1 && y.0 > 0 => (x.0 / y.0, x.1 / y.0),
                    _ => return None,
                }
            }
            Calc::Units { of, unit, shift, back } => {
                let (lo, hi) = of.range(bounds)?;
                let at = |x: i64| -> Option<i64> {
                    let n = x.checked_add(*shift)?.div_euclid(*unit);
                    if *back { n.checked_mul(*unit)?.checked_sub(*shift) } else { Some(n) }
                };
                (at(lo)?, at(hi)?)
            }
            Calc::Part { of, part, days } => {
                let (lo, hi) = of.range(bounds)?;
                let day = |x: i64| if *days { x } else { x.div_euclid(DAY_US) };
                let (lo, hi) = (day(lo), day(hi));
                // Dates beyond these are infinite.
                if lo < -3_000_000 || hi > 110_000_000 {
                    return None;
                }
                part.range((lo, hi))
            }
            Calc::Case(whens, other) => {
                let mut all: Option<(i64, i64)> = None;
                for c in whens.iter().map(|w| &w.1).chain([&**other]).filter(|c| !matches!(c, Calc::Null)) {
                    let r = c.range(bounds)?;
                    all = Some(all.map_or(r, |a| wider(a, r)));
                }
                all?
            }
        })
    }

    /// Calculate it for the rows that were picked. False if one of the values does not fit.
    pub fn run(&self, r: Rows, out: &mut Vector) -> bool {
        match self {
            Calc::Column(col, kind) => out.gather(r, *col, *kind),
            Calc::Fixed(n) => {
                out.fill(r.p.len, Some(*n));
                true
            }
            Calc::Null => {
                out.fill(r.p.len, None);
                true
            }
            Calc::Op(op, a, b) => {
                if !a.run(r, out) {
                    return false;
                }
                if let Calc::Fixed(n) = **b {
                    return out.combine_fixed(*op, n);
                }
                let mut other = Vector::default();
                b.run(r, &mut other) && out.combine(*op, &other)
            }
            Calc::Units { of, unit, shift, back } => {
                if !of.run(r, out) {
                    return false;
                }
                // Rows often follow each other in time: the unit of the last one is a good guess.
                let (mut from, mut value) = (0, 0);
                let mut known = false;
                out.each(|x| {
                    let x = x.checked_add(*shift).filter(|_| x != i64::MIN && x != i64::MAX)?;
                    if !known || x < from || x - from >= *unit {
                        let n = x.div_euclid(*unit);
                        from = n.checked_mul(*unit)?;
                        value = if *back { from - shift } else { n };
                        known = true;
                    }
                    Some(value)
                })
            }
            Calc::Part { of, part, days } => {
                if !of.run(r, out) {
                    return false;
                }
                match part {
                    Part::Hour => {
                        return out.each(|x| {
                            (x != i64::MAX && x != i64::MIN).then_some(x.rem_euclid(DAY_US) / 3_600_000_000)
                        });
                    }
                    Part::Minute => {
                        return out.each(|x| {
                            (x != i64::MAX && x != i64::MIN).then_some(x.rem_euclid(DAY_US) / 60_000_000 % 60)
                        });
                    }
                    _ => {}
                }
                let (mut day, mut value) = (i64::MIN, 0);
                out.each(|x| {
                    let d = if *days { x } else { x.div_euclid(DAY_US) };
                    if d != day {
                        if !(-3_000_000..=110_000_000).contains(&d) {
                            return None;
                        }
                        (day, value) = (d, part.of(d));
                    }
                    Some(value)
                })
            }
            Calc::Case(whens, other) => {
                if r.p.older || !other.run(r, out) {
                    return false;
                }
                let cols = &r.sh.blocks[r.p.block].cols;
                let mut open: Vec<u16> = (0..r.p.len as u16).collect();
                let mut value = Vector::default();
                for (test, then) in whens {
                    let mut hits = Vec::new();
                    let mut fine = true;
                    open.retain(|i| {
                        let hit = test.check(cols, r.p.slot(usize::from(*i)));
                        fine &= hit.is_some();
                        if hit == Some(true) {
                            hits.push(*i);
                        }
                        hit != Some(true)
                    });
                    if !fine {
                        return false;
                    }
                    if hits.is_empty() {
                        continue;
                    }
                    match then {
                        Calc::Fixed(n) => hits.iter().for_each(|i| out.set(usize::from(*i), Some(*n))),
                        Calc::Null => hits.iter().for_each(|i| out.set(usize::from(*i), None)),
                        then => {
                            if !then.run(r, &mut value) {
                                return false;
                            }
                            for i in hits.iter().map(|i| usize::from(*i)) {
                                out.set(i, (!value.is_null(i)).then(|| value.ints[i]));
                            }
                        }
                    }
                }
                true
            }
        }
    }
}

fn units(of: Calc, unit: i64, shift: i64, back: bool) -> Calc {
    Calc::Units { of: Box::new(of), unit, shift, back }
}
