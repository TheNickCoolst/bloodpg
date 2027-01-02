//! GROUP BY and aggregate functions.

use std::sync::Arc;

use crate::ast::{Call, Expr};
use crate::error::{Res, pg_err};
use crate::eval::{holds, leaf, value};
use crate::fail;
use crate::func::Func;
use crate::hash::{Keyed, Set};
use crate::json;
use crate::keymap::{ByteMap, KeyMap};
use crate::keyset::{push_key, whole};
use crate::names::{Names, expr_type};
use crate::numeric::small_decimal;
use crate::pool;
use crate::scanplan::mark;
use crate::schema::array_elem_oid;
use crate::sort::{SortKey, compare_rows, thread_count};
use crate::stats::{Pairs, Spread, Total, percentile};
use crate::text::Str;
use crate::value::{Row, Value, array_text, compare, compare_for_sort};

pub use crate::stats::sum_value;

/// A call of an aggregate function.
#[derive(Clone, Debug)]
pub struct AggSpec {
    pub func: Func,
    pub arg: Expr,
    /// The second argument: what `string_agg` puts between two texts, the value behind a key, or the share of a
    /// percentile.
    pub sep: Expr,
    pub distinct: bool,
    /// The sum of a `bigint` is a `numeric`. For others: what they collect are arrays or rows.
    pub wide: bool,
    /// FILTER
    pub filter: Option<Expr>,
    /// ORDER BY among the arguments: what, downwards, and if NULL comes first.
    pub order: Vec<(Expr, bool, bool)>,
}

impl AggSpec {
    /// Only one value for each row matters.
    pub fn is_plain(&self) -> bool {
        !self.distinct && self.filter.is_none() && self.order.is_empty()
    }

    /// Everything that is calculated for each row.
    pub fn each<'a>(&'a self, f: &mut dyn FnMut(&'a Expr)) {
        f(&self.arg);
        f(&self.sep);
        self.filter.iter().for_each(&mut *f);
        self.order.iter().for_each(|o| f(&o.0));
    }

    pub fn each_mut(&mut self, f: &mut dyn FnMut(&mut Expr)) {
        f(&mut self.arg);
        f(&mut self.sep);
        self.filter.iter_mut().for_each(&mut *f);
        self.order.iter_mut().for_each(|o| f(&mut o.0));
    }
}

/// What to group by and what to calculate for each group.
#[derive(Clone, Debug, Default)]
pub struct AggPlan {
    pub group: Vec<Expr>,
    pub specs: Vec<AggSpec>,
    /// Slots that are read once the rows are grouped: from the first row of each group.
    pub after: Vec<usize>,
    /// These, and those that aggregates need for their results.
    pub kept: Vec<usize>,
    /// Which groups matter. `None`: all of them.
    pub sieve: Option<Sieve>,
}

impl AggPlan {
    /// Call this once `after` and `specs` are known.
    pub fn settle(&mut self) {
        let mut all = self.after.clone();
        self.specs.iter().for_each(|s| {
            s.sep.walk(&mut |x| all.extend(if let Expr::Slot(i) = x { Some(*i) } else { None }));
        });
        all.sort_unstable();
        all.dedup();
        self.kept = all;
    }

    /// Do the results of several threads take effort to combine?
    pub fn has_groups(&self) -> bool {
        !self.group.is_empty() || self.specs.iter().any(|s| s.distinct)
    }
}

/// Replace the aggregates in `e` by slots from `width` on and enter them in `specs`.
pub fn extract(e: &mut Expr, width: usize, specs: &mut Vec<AggSpec>, names: &Names) -> Res<()> {
    e.replace(&mut |x| {
        let Expr::Call(c) = x else { return Ok(None) };
        if !c.is_aggregate() {
            return Ok(None);
        }
        specs.push(spec_of(c, names)?);
        Ok(Some(Expr::Slot(width + specs.len() - 1)))
    })
}

/// How a call of an aggregate is calculated.
pub fn spec_of(c: &Call, names: &Names) -> Res<AggSpec> {
    let mut nested = false;
    Expr::Call(Box::new(c.clone())).each_child(&mut |x| nested |= x.has_aggregate());
    if nested {
        fail!("42803", "aggregate function calls cannot be nested");
    }
    let no = || pg_err("42883", format!("function {} does not exist with these arguments", c.name));
    let order: Vec<(Expr, bool, bool)> = match &c.more {
        Some(m) => m.order.iter().map(|o| (o.expr.clone(), o.desc, o.nulls_first.unwrap_or(o.desc))).collect(),
        None => Vec::new(),
    };
    let filter = c.more.as_ref().and_then(|m| m.filter.clone());
    let within = c.more.as_ref().is_some_and(|m| m.within);
    let empty = Expr::Lit(Value::text(""));
    if matches!(c.func, Func::PercentileCont | Func::PercentileDisc | Func::Mode) {
        // What is collected stands in ORDER BY, and the argument is the same for all rows.
        let share = if c.func == Func::Mode { 0 } else { 1 };
        if !within || order.len() != 1 || c.args.len() != share {
            fail!("42883", "WITHIN GROUP (ORDER BY ..) is required for ordered-set aggregate {}", c.name);
        }
        let sep = c.args.first().cloned().unwrap_or(empty);
        let arg = order[0].0.clone();
        return Ok(AggSpec { func: c.func, arg, sep, distinct: false, wide: false, filter, order });
    }
    if within {
        fail!("42809", "{} is not an ordered-set aggregate, so it cannot have WITHIN GROUP", c.name);
    }
    let pair = matches!(c.func, Func::StringAgg | Func::JsonObjectAgg | Func::JsonbObjectAgg)
        || matches!(c.func, Func::Corr | Func::CovarPop | Func::CovarSamp);
    if c.args.len() > if pair { 2 } else { 1 }
        || c.args.is_empty() && !(c.star && c.func == Func::Count)
        || pair && c.args.len() != 2
    {
        return Err(no());
    }
    let arg = c.args.first().cloned().unwrap_or(Expr::int(1));
    let wide = match c.func {
        Func::Sum => expr_type(&arg, names) == 20,
        Func::ArrayAgg => array_elem_oid(expr_type(&arg, names)) != 0,
        Func::JsonAgg => is_structure(&arg),
        _ => false,
    };
    let sep = c.args.get(1).cloned().unwrap_or(empty);
    Ok(AggSpec { func: c.func, arg, sep, distinct: c.distinct, wide, filter, order })
}

/// Is this the JSON of an array or a row?
fn is_structure(e: &Expr) -> bool {
    match e {
        Expr::AsArray { expr, .. } => is_structure(expr),
        Expr::Call(c) if c.func == Func::ToJson => {
            let array = |e: &Expr| matches!(e, Expr::Lit(Value::Int(oid)) if array_elem_oid(*oid as u32) != 0);
            c.name == "row" || c.args.get(1).is_some_and(array)
        }
        _ => false,
    }
}

/// Different values.
#[derive(Debug, Default)]
struct Distinct {
    ints: KeyMap,
    others: Set<Box<[u8]>>,
    vals: Vec<Value>,
}

impl Distinct {
    fn add(&mut self, v: &Value) {
        let new = if let Value::Int(n) = v {
            self.ints.insert(*n, 0).is_none()
        } else {
            let mut key = Vec::with_capacity(24);
            push_key(&mut key, v);
            self.others.insert(key.into_boxed_slice())
        };
        if new {
            self.vals.push(v.clone());
        }
    }
}

/// What one row brings to an aggregate with ORDER BY: what to sort by, and the arguments.
type Ordered = (Row, Value, Value);

/// An aggregate of one group so far.
#[derive(Debug)]
enum Acc {
    Count(u64),
    Total(Total),
    /// Smallest, largest or any value, or NULL.
    Best(Value),
    /// A truth value, once there was one.
    Flag(Option<bool>),
    Bits(Option<i64>),
    Texts(Option<Vec<u8>>, bool),
    List(Vec<Option<Str>>),
    /// Names and values of a JSON object.
    Members(Vec<(Str, Str)>),
    Spread(Box<Spread>),
    Pairs(Box<Pairs>),
    Distinct(Box<Distinct>),
    Ordered(Vec<Ordered>),
}

impl Acc {
    fn new(s: &AggSpec) -> Acc {
        if !s.order.is_empty() {
            return Acc::Ordered(Vec::new());
        }
        if s.distinct {
            return Acc::Distinct(Box::default());
        }
        Acc::plain(s.func)
    }

    fn plain(func: Func) -> Acc {
        match func {
            Func::Sum | Func::Avg => Acc::Total(Total::default()),
            Func::Min | Func::Max | Func::AnyValue => Acc::Best(Value::Null),
            Func::BoolAnd | Func::BoolOr => Acc::Flag(None),
            Func::BitAndAgg | Func::BitOrAgg | Func::BitXorAgg => Acc::Bits(None),
            Func::StringAgg => Acc::Texts(None, false),
            Func::ArrayAgg | Func::JsonAgg | Func::JsonbAgg => Acc::List(Vec::new()),
            Func::JsonObjectAgg | Func::JsonbObjectAgg => Acc::Members(Vec::new()),
            Func::StddevSamp | Func::StddevPop | Func::VarSamp | Func::VarPop => Acc::Spread(Box::default()),
            Func::Corr | Func::CovarPop | Func::CovarSamp => Acc::Pairs(Box::default()),
            _ => Acc::Count(0),
        }
    }

    /// Take in the row if it counts.
    #[inline]
    fn feed(&mut self, s: &AggSpec, row: &[Value]) -> Res<()> {
        if let Some(f) = &s.filter
            && !holds(f, row)?
        {
            return Ok(());
        }
        match leaf(&s.arg, row) {
            Some(v) => self.add(s, v, row),
            None => self.add(s, &value(&s.arg, row)?, row),
        }
    }

    #[inline]
    fn add(&mut self, s: &AggSpec, v: &Value, row: &[Value]) -> Res<()> {
        match self {
            Acc::Ordered(all) => {
                let keys = s.order.iter().map(|o| value(&o.0, row)).collect::<Res<Row>>()?;
                all.push((keys, v.clone(), value(&s.sep, row)?));
                Ok(())
            }
            Acc::Texts(..) | Acc::Members(_) | Acc::Pairs(_) if !v.is_null() => match leaf(&s.sep, row) {
                Some(w) => self.take(s, v, w),
                None => self.take(s, v, &value(&s.sep, row)?),
            },
            _ => self.take(s, v, &Value::Null),
        }
    }

    /// Take the arguments in; `w` is the second one.
    #[inline]
    fn take(&mut self, s: &AggSpec, v: &Value, w: &Value) -> Res<()> {
        if v.is_null() {
            match self {
                // Only lists have a place for NULL.
                Acc::List(l) => l.push(None),
                Acc::Members(_) => fail!("22004", "null value not allowed for object key"),
                _ => {}
            }
            return Ok(());
        }
        match self {
            Acc::Count(n) => *n += 1,
            Acc::Total(t) => t.add(v)?,
            Acc::Best(best) => {
                let wanted = match s.func {
                    Func::Min => std::cmp::Ordering::Less,
                    _ => std::cmp::Ordering::Greater,
                };
                if best.is_null() || s.func != Func::AnyValue && compare(v, best) == Some(wanted) {
                    *best = v.clone();
                }
            }
            Acc::Flag(f) => {
                let b = v.as_bool().unwrap_or(false);
                *f = Some(f.map_or(b, |f| if s.func == Func::BoolAnd { f && b } else { f || b }));
            }
            Acc::Bits(b) => {
                let n = v.as_i64().ok_or_else(|| pg_err("42883", "bit operations need integers"))?;
                *b = Some(b.map_or(n, |b| match s.func {
                    Func::BitAndAgg => b & n,
                    Func::BitOrAgg => b | n,
                    _ => b ^ n,
                }));
            }
            Acc::Texts(t, binary) => {
                let old = t.is_some();
                let t = t.get_or_insert_default();
                let parts = [if old { w } else { &Value::Null }, v];
                for x in parts.into_iter().filter(|x| !x.is_null()) {
                    if let Value::Bytes(b) = x {
                        *binary = true;
                        t.extend_from_slice(b);
                    } else {
                        x.push_text(t);
                    }
                }
            }
            Acc::List(l) => l.push(Some(v.to_str())),
            Acc::Members(all) => all.push((v.to_str(), w.to_str())),
            Acc::Spread(x) => x.add(v)?,
            Acc::Pairs(p) => p.add(v, w),
            Acc::Distinct(d) => d.add(v),
            Acc::Ordered(_) => {}
        }
        Ok(())
    }

    /// Take in what another thread has. `row` is one of its rows.
    fn merge(&mut self, o: &Acc, s: &AggSpec, row: &[Value]) -> Res<()> {
        match (self, o) {
            (Acc::Count(a), Acc::Count(b)) => *a += b,
            (Acc::Total(a), Acc::Total(b)) => a.merge(b),
            (Acc::Distinct(a), Acc::Distinct(b)) => b.vals.iter().for_each(|v| a.add(v)),
            (Acc::List(a), Acc::List(b)) => a.extend_from_slice(b),
            (Acc::Members(a), Acc::Members(b)) => a.extend_from_slice(b),
            (Acc::Ordered(a), Acc::Ordered(b)) => a.extend_from_slice(b),
            (Acc::Spread(a), Acc::Spread(b)) => a.merge(b),
            (Acc::Pairs(a), Acc::Pairs(b)) => a.merge(b),
            (Acc::Texts(a, x), Acc::Texts(Some(b), y)) => {
                *x |= y;
                match a {
                    None => *a = Some(b.clone()),
                    Some(a) => {
                        match value(&s.sep, row)? {
                            Value::Null => {}
                            Value::Bytes(w) => a.extend_from_slice(&w),
                            w => w.push_text(a),
                        }
                        a.extend_from_slice(b);
                    }
                }
            }
            (a @ Acc::Best(_), Acc::Best(v)) => a.take(s, v, &Value::Null)?,
            (a @ Acc::Flag(_), Acc::Flag(Some(b))) => a.take(s, &Value::Bool(*b), &Value::Null)?,
            (a @ Acc::Bits(_), Acc::Bits(Some(b))) => a.take(s, &Value::Int(*b), &Value::Null)?,
            _ => {}
        }
        Ok(())
    }

    fn result(&self, s: &AggSpec, row: &[Value]) -> Res<Value> {
        Ok(match self {
            Acc::Count(n) => Value::Int(*n as i64),
            Acc::Total(t) => t.result(s.func == Func::Avg, s.wide)?,
            Acc::Best(v) => v.clone(),
            Acc::Flag(f) => f.map_or(Value::Null, Value::Bool),
            Acc::Bits(b) => b.map_or(Value::Null, Value::Int),
            Acc::Texts(None, _) => Value::Null,
            Acc::Texts(Some(t), true) => Value::Bytes(t.clone()),
            Acc::Texts(Some(t), false) => Value::text(String::from_utf8_lossy(t).as_ref()),
            Acc::List(l) if l.is_empty() => Value::Null,
            Acc::List(l) if s.func == Func::ArrayAgg => {
                if s.wide {
                    nested(l)?
                } else {
                    Value::text(array_text(l.iter().map(|x| x.as_ref().map(Str::as_str))))
                }
            }
            Acc::List(l) => {
                let each = l.iter().map(|x| x.as_ref().map_or("null", Str::as_str));
                let all = each.collect::<Vec<_>>().join(if s.wide { ", \n " } else { ", " });
                finished(s.func, format!("[{all}]"))?
            }
            Acc::Members(l) if l.is_empty() => Value::Null,
            Acc::Members(l) => {
                let mut out = Vec::from(*b"{ ");
                for (i, (k, v)) in l.iter().enumerate() {
                    if i > 0 {
                        out.extend_from_slice(b", ");
                    }
                    json::push_string(&mut out, k.as_str());
                    out.extend_from_slice(b" : ");
                    out.extend_from_slice(v.as_bytes());
                }
                out.extend_from_slice(b" }");
                finished(s.func, String::from_utf8_lossy(&out).into_owned())?
            }
            Acc::Spread(x) => x.result(s.func),
            Acc::Pairs(p) => p.result(s.func),
            Acc::Distinct(d) => {
                let mut all = Acc::plain(s.func);
                let mut vals: Vec<&Value> = d.vals.iter().collect();
                // PostgreSQL finds different values by sorting, which shows where the order matters.
                if matches!(all, Acc::Texts(..) | Acc::List(_) | Acc::Members(_)) {
                    vals.sort_by(|a, b| compare_for_sort(a, b, false));
                }
                let w = value(&s.sep, row)?;
                for v in vals {
                    all.take(s, v, &w)?;
                }
                return all.result(s, row);
            }
            Acc::Ordered(all) => return ordered(s, all, row),
        })
    }
}

/// The result of an aggregate with ORDER BY.
fn ordered(s: &AggSpec, all: &[Ordered], row: &[Value]) -> Res<Value> {
    let mut sorted: Vec<&Ordered> = all.iter().collect();
    sorted.sort_by(|a, b| {
        let each = s.order.iter().zip(a.0.iter().zip(&b.0)).map(|((_, desc, nulls_first), (x, y))| {
            let c = compare_for_sort(x, y, nulls_first != desc);
            if *desc { c.reverse() } else { c }
        });
        each.fold(std::cmp::Ordering::Equal, std::cmp::Ordering::then)
    });
    if matches!(s.func, Func::PercentileCont | Func::PercentileDisc | Func::Mode) {
        let vals: Vec<&Value> = sorted.iter().map(|o| &o.1).filter(|v| !v.is_null()).collect();
        // The share is the same for every row.
        let share = all.first().map_or_else(|| value(&s.sep, row), |o| Ok(o.2.clone()))?;
        return percentile(s.func, &vals, &share);
    }
    let mut acc = Acc::plain(s.func);
    let (mut seen, mut key) = (Set::<Box<[u8]>>::default(), Vec::new());
    for (_, v, w) in sorted {
        if s.distinct {
            key.clear();
            push_key(&mut key, v);
            if !seen.insert(key.as_slice().into()) {
                continue;
            }
        }
        acc.take(s, v, w)?;
    }
    acc.result(s, row)
}

/// Arrays as the elements of another one.
fn nested(all: &[Option<Str>]) -> Res<Value> {
    let mut out = String::from("{");
    let parts = |s: &Str| crate::rows::flat(&Value::Text(s.clone())).map(|all| all.len());
    let first = all.iter().flatten().next().map(parts).transpose()?;
    for (i, a) in all.iter().enumerate() {
        let Some(a) = a else { fail!("22004", "cannot accumulate null arrays") };
        if a.as_str() == "{}" {
            fail!("2202E", "cannot accumulate empty arrays");
        }
        if Some(parts(a)?) != first {
            fail!("2202E", "cannot accumulate arrays of different dimensionality");
        }
        if i > 0 {
            out.push(',');
        }
        out.push_str(a.as_str());
    }
    out.push('}');
    Ok(Value::text(out))
}

/// JSON as it was put together, or for `jsonb` in its own form.
fn finished(func: Func, text: String) -> Res<Value> {
    if matches!(func, Func::JsonbAgg | Func::JsonbObjectAgg) {
        return json::canon(&text).map(Value::text);
    }
    Ok(Value::text(text))
}

/// The key of a group, see [`key_of`].
#[derive(Clone, Copy, Debug)]
enum GroupKey {
    Int(i64),
    Dec(i64),
    /// Its number in [`Groups::others`].
    Bytes(u32),
}

/// What decides which groups are needed at all, for a statement that sorts them and only wants the first ones.
#[derive(Clone, Debug, Default)]
pub struct Sieve {
    pub having: Option<Expr>,
    /// Sort keys, which refer to the finished row of a group, and how they are sorted.
    pub keys: Vec<Expr>,
    pub order: Vec<SortKey>,
    pub want: usize,
}

/// Groups of rows with their aggregates.
#[derive(Debug, Default)]
pub struct Groups {
    ints: KeyMap,
    decimals: KeyMap,
    others: ByteMap,
    keys: Vec<GroupKey>,
    /// The slots that are needed later, from the first row of each group: as many as [`AggPlan::kept`] has.
    first: Vec<Value>,
    /// As many for each group as there are aggregates.
    accs: Vec<Acc>,
    count: usize,
    buf: Vec<u8>,
    /// Number of rows that came in.
    pub fed: usize,
}

/// The key of a row: a number, or bytes in `out`.
fn key_of(p: &AggPlan, row: &[Value], out: &mut Vec<u8>) -> Res<GroupKey> {
    out.clear();
    for e in &p.group {
        let keep;
        let v = match leaf(e, row) {
            Some(v) => v,
            None => {
                keep = value(e, row)?;
                &keep
            }
        };
        if p.group.len() == 1 {
            if let Some(n) = whole(v) {
                return Ok(GroupKey::Int(n));
            }
            if let Value::Num(s) = v
                && let Some(n) = small_decimal(s.as_bytes()).and_then(packed)
            {
                return Ok(GroupKey::Dec(n));
            }
        }
        push_key(out, v);
    }
    Ok(GroupKey::Bytes(0))
}

/// A number with a short fraction as an integer: the same for 1.5 and 1.50.
#[inline]
fn packed((mut m, mut scale): (i64, usize)) -> Option<i64> {
    while scale > 0 && m % 10 == 0 {
        (m, scale) = (m / 10, scale - 1);
    }
    (scale < 8).then(|| m.checked_mul(8)).flatten().map(|m| m | scale as i64)
}

/// A hash of the key of a row, for dividing rows among threads.
pub fn key_hash(p: &AggPlan, row: &[Value], buf: &mut Vec<u8>) -> Res<u64> {
    Ok(match key_of(p, row, buf)? {
        GroupKey::Int(n) | GroupKey::Dec(n) => Keyed::default().mix(n as u64),
        GroupKey::Bytes(_) => Keyed::default().bytes(buf),
    })
}

/// The best rows of some groups so far.
struct Best<'a> {
    sieve: &'a Sieve,
    /// Sort keys and rows; behind the first `want` of them, they are in no order.
    rows: Vec<(Row, Row)>,
    cut: bool,
}

impl Best<'_> {
    fn is_beaten(&self, keys: &Row) -> bool {
        self.cut && compare_rows(keys, &self.rows[self.sieve.want - 1].0, &self.sieve.order).is_ge()
    }

    fn trim(&mut self) {
        self.rows.sort_by(|a, b| compare_rows(&a.0, &b.0, &self.sieve.order));
        self.rows.truncate(self.sieve.want);
        self.cut = self.rows.len() == self.sieve.want;
    }

    fn add(&mut self, keys: Row, row: Row) {
        self.rows.push((keys, row));
        if self.rows.len() >= self.sieve.want.saturating_mul(2).saturating_add(16) {
            self.trim();
        }
    }
}

impl Groups {
    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Number of different values that DISTINCT has collected.
    pub fn distinct_len(&self) -> usize {
        self.accs.iter().map(|a| if let Acc::Distinct(d) = a { d.vals.len() } else { 0 }).sum()
    }

    /// Nearly every row had a new key.
    pub fn many(&self) -> bool {
        self.fed >= 16 && self.len() * 8 >= self.fed * 7
    }

    /// Position of the group with this key; one of bytes is in `buf`. True if it is new: its first row is missing then.
    #[inline]
    fn find(&mut self, key: GroupKey, p: &AggPlan) -> (usize, bool) {
        let new = self.count;
        let key = match key {
            GroupKey::Int(n) => match self.ints.get_or_insert(n, new) {
                Some(at) => return (at, false),
                None => key,
            },
            GroupKey::Dec(n) => match self.decimals.get_or_insert(n, new) {
                Some(at) => return (at, false),
                None => key,
            },
            GroupKey::Bytes(_) => match self.others.get_or_insert(&self.buf, new as u32) {
                (_, Some(at)) => return (at as usize, false),
                (n, None) => GroupKey::Bytes(n),
            },
        };
        self.keys.push(key);
        self.accs.extend(p.specs.iter().map(Acc::new));
        self.count += 1;
        (new, true)
    }

    /// Take a row in.
    pub fn feed(&mut self, row: &[Value], p: &AggPlan) -> Res<()> {
        self.fed += 1;
        let key = if p.group.is_empty() { GroupKey::Int(0) } else { key_of(p, row, &mut self.buf)? };
        let (at, new) = self.find(key, p);
        if new {
            self.first.extend(p.kept.iter().map(|s| row[*s].clone()));
        }
        p.specs.iter().zip(&mut self.accs[at * p.specs.len()..]).try_for_each(|(s, acc)| acc.feed(s, row))
    }

    /// The first row of a group as far as it was kept, if an aggregate needs it for its result.
    fn sample(&self, i: usize, p: &AggPlan) -> Row {
        if p.specs.iter().all(|s| matches!(s.sep, Expr::Lit(_))) {
            return Row::new();
        }
        let mut row = vec![Value::Null; p.kept.iter().max().map_or(0, |m| m + 1)];
        let own = &self.first[i * p.kept.len()..];
        p.kept.iter().zip(own).for_each(|(s, v)| row[*s] = v.clone());
        row
    }

    /// The result of the only aggregate for all rows that came in.
    pub fn only(&self, p: &AggPlan) -> Res<Value> {
        let Some(s) = p.specs.first() else { return Ok(Value::Null) };
        match self.accs.first() {
            Some(a) => a.result(s, &self.sample(0, p)),
            _ => Acc::new(s).result(s, &[]),
        }
    }

    /// Take in those groups of another thread whose key belongs to part `part` of `parts`.
    fn merge(&mut self, o: &Groups, p: &AggPlan, part: u64, parts: u64) -> Res<()> {
        let (n, k, keyed) = (p.specs.len(), p.kept.len(), Keyed::default());
        for (i, key) in o.keys.iter().enumerate() {
            if parts > 1 {
                let hash = match key {
                    GroupKey::Int(n) | GroupKey::Dec(n) => keyed.mix(*n as u64),
                    GroupKey::Bytes(b) => o.others.hash(*b),
                };
                if (hash >> 32) % parts != part {
                    continue;
                }
            }
            if let GroupKey::Bytes(b) = key {
                self.buf.clear();
                self.buf.extend_from_slice(o.others.key(*b));
            }
            let (at, new) = self.find(*key, p);
            if new {
                self.first.extend_from_slice(&o.first[i * k..(i + 1) * k]);
            }
            let row = o.sample(i, p);
            for ((s, a), b) in p.specs.iter().zip(&mut self.accs[at * n..]).zip(&o.accs[i * n..]) {
                a.merge(b, s, &row)?;
            }
        }
        Ok(())
    }

    /// Put groups with different keys together.
    pub fn append(&mut self, o: Groups) {
        self.first.extend(o.first);
        self.accs.extend(o.accs);
        self.count += o.count;
    }

    /// Finished rows of the groups in `range`: the slots that were kept, then the results of the aggregates. Groups that
    /// the statement does not need may be missing.
    fn rows(&self, range: std::ops::Range<usize>, p: &AggPlan, width: usize) -> Res<Vec<Row>> {
        let (n, k) = (p.specs.len(), p.kept.len());
        let blank = vec![Value::Null; width];
        let begin = |i: usize| {
            let mut row = Row::with_capacity(width + n);
            row.extend_from_slice(&blank);
            p.kept.iter().zip(&self.first[i * k..]).for_each(|(s, v)| row[*s] = v.clone());
            row
        };
        let result = |i: usize, j: usize, sample: &Row| self.accs[i * n + j].result(&p.specs[j], sample);
        let Some(sieve) = &p.sieve else {
            return range
                .map(|i| {
                    let (mut row, sample) = (begin(i), self.sample(i, p));
                    for j in 0..n {
                        row.push(result(i, j, &sample)?);
                    }
                    Ok(row)
                })
                .collect();
        };
        // First only those results that decide whether the group matters.
        let mut early = vec![false; width + n];
        sieve.keys.iter().chain(&sieve.having).for_each(|e| mark(e, &mut early));
        let mut best = Best { sieve, rows: Vec::new(), cut: false };
        let mut row: Row = vec![Value::Null; width + n];
        for i in range {
            let sample = self.sample(i, p);
            p.kept
                .iter()
                .zip(&self.first[i * k..])
                .filter(|(s, _)| early[**s])
                .for_each(|(s, v)| row[*s].clone_from(v));
            for j in (0..n).filter(|j| early[width + j]) {
                row[width + j] = result(i, j, &sample)?;
            }
            if let Some(h) = &sieve.having
                && !holds(h, &row)?
            {
                continue;
            }
            let keys = sieve.keys.iter().map(|e| value(e, &row)).collect::<Res<Row>>()?;
            if best.is_beaten(&keys) {
                continue;
            }
            let mut full = begin(i);
            for j in 0..n {
                full.push(if early[width + j] { row[width + j].clone() } else { result(i, j, &sample)? });
            }
            best.add(keys, full);
        }
        if best.rows.len() > sieve.want {
            best.trim();
        }
        Ok(best.rows.into_iter().map(|r| r.1).collect())
    }

    /// A row for each group: the values of its first row, then the results of the aggregates.
    pub fn finish(mut self, p: &Arc<AggPlan>, width: usize) -> Res<Vec<Row>> {
        if p.group.is_empty() && self.is_empty() {
            self.find(GroupKey::Int(0), p);
            self.first.resize(p.kept.len(), Value::Null);
        }
        let all = self.len();
        let ways = thread_count(all * p.specs.len().max(1) * 150, 0);
        if ways == 1 {
            return self.rows(0..all, p, width);
        }
        let (me, p, parts) = (Arc::new(self), Arc::clone(p), ways * 2);
        let done = pool::map(parts, ways, move |i| {
            me.rows(pool::share_start(all, parts, i)..pool::share_start(all, parts, i + 1), &p, width)
        });
        Ok(done.into_iter().collect::<Res<Vec<_>>>()?.into_iter().flatten().collect())
    }
}

/// Combine the groups of several threads. If there are many, that happens in parallel as well.
pub fn merge_all(mut all: Vec<Groups>, p: &Arc<AggPlan>, active: usize) -> Res<Groups> {
    if all.len() <= 1 {
        return Ok(all.pop().unwrap_or_default());
    }
    let total: usize = all.iter().map(|g| g.len() + g.distinct_len()).sum();
    // Every part looks at the keys of all groups, so more than 16 do not help.
    let parts = thread_count(total * 200, active).min(16);
    if parts == 1 {
        // The largest one takes the others in.
        all.sort_by_key(Groups::len);
        let mut out = all.pop().unwrap_or_default();
        for g in &all {
            out.merge(g, p, 0, 1)?;
        }
        return Ok(out);
    }
    let (all, plan) = (Arc::new(all), Arc::clone(p));
    let done = pool::map(parts, parts, move |k| {
        let mut g = Groups::default();
        all.iter().try_for_each(|o| g.merge(o, &plan, k as u64, parts as u64)).map(|()| g)
    });
    let mut out = Groups::default();
    for g in done {
        out.append(g?);
    }
    Ok(out)
}

/// Rows looked at to find out how many groups there are.
pub const SAMPLE: usize = 256;

/// Different keys among `rows` rows if `fed` of them had `found`.
pub fn estimate(rows: usize, fed: usize, found: usize) -> usize {
    if found >= fed { rows } else { rows.min(found * fed / (fed - found)) }
}

/// Threads for a grouping of `total` rows. Each of them collects groups of its own, and combining one takes about
/// 300 ns. `sample` has what `seen` rows brought in `ns` (`lean/Efficiency.lean`, section 6).
pub fn group_threads(sample: &Groups, seen: usize, ns: usize, total: usize, most: usize) -> usize {
    if sample.fed == 0 || seen == 0 || most <= 1 {
        return most;
    }
    let rows = total / seen * sample.fed;
    // So far only different keys say little about their number: too many threads cost less than too few.
    let groups = estimate(rows, sample.fed, sample.len());
    let sets = sample.distinct_len();
    let entries = if sets == 0 { 0 } else { estimate(rows, sample.fed, sets) };
    let work = ns * (total / seen + 1);
    let time = |p: usize| work / p + if p == 1 { 0 } else { 300 * rows.min(p * groups) + 120 * rows.min(p * entries) };
    (1..=most).min_by_key(|p| time(*p)).unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::hash_u64;
    use crate::names::{OutCol, Outer, Params, Scope};
    use crate::parser::parse_expr;

    fn plan(group: &[&str], aggs: &[&str]) -> Arc<AggPlan> {
        let cols =
            [("a", 23), ("b", 20), ("n", 1700), ("t", 25), ("f", 701)].map(|(n, oid)| OutCol { name: n.into(), oid });
        let (outer, params) = (Outer::default(), Params::default());
        let scope = Scope { names: Names::of_result(&cols, "t"), lenient: false, outer: &outer, params: &params };
        let bind = |s: &str| scope.bind(&parse_expr(s).unwrap()).unwrap();
        let mut p = AggPlan { group: group.iter().map(|g| bind(g)).collect(), ..AggPlan::default() };
        for a in aggs {
            extract(&mut bind(a), 5, &mut p.specs, &scope.names).unwrap();
        }
        p.after = (0..5).collect();
        p.settle();
        Arc::new(p)
    }

    fn rows(n: u64) -> Vec<Row> {
        (0..n)
            .map(|i| {
                let h = hash_u64(i);
                let num = Value::Num(crate::numeric::scaled_text((h >> 50) as i64 - 5000, (h % 4) as usize).into());
                vec![
                    if h % 9 == 0 { Value::Null } else { Value::Int((h >> 20) as i64 % 50) },
                    Value::Int((h >> 3) as i64),
                    num,
                    Value::text(format!("t{}", h >> 60)),
                    Value::Float((h >> 55) as f64 / 4.0),
                ]
            })
            .collect()
    }

    /// The results from slot `from` on, with the first column if the rows are grouped by it.
    fn show(mut rows: Vec<Row>, from: usize, key: bool) -> Vec<String> {
        rows.iter_mut().for_each(|r| drop(r.drain(usize::from(key)..from)));
        let mut out: Vec<String> =
            rows.iter().map(|r| r.iter().map(|v| format!("{v:?}")).collect::<Vec<_>>().join(" ")).collect();
        out.sort();
        out
    }

    #[test]
    fn results_of_postgres() {
        let r = |a: i64, b: i64, n: &str, t: &str| {
            vec![
                Value::Int(a),
                Value::Int(b),
                Value::Num(n.into()),
                if t.is_empty() { Value::Null } else { Value::text(t) },
                Value::Float(0.5),
            ]
        };
        let rows = [r(1, i64::MAX, "1.10", "b c"), r(1, 5, "2", "a"), r(1, 5, "-0.005", "")];
        for (agg, want) in [
            ("count(*)", "3"),
            ("count(t)", "2"),
            ("sum(a)", "3"),
            ("sum(b)", "9223372036854775817"),
            ("sum(n)", "3.095"),
            ("avg(a)", "1.00000000000000000000"),
            ("avg(n)", "1.03166666666666666667"),
            ("avg(f)", "0.5"),
            ("min(n)", "-0.005"),
            ("max(t)", "b c"),
            ("bool_and(a = 1)", "t"),
            ("bool_or(a = 2)", "f"),
            ("string_agg(t, '-')", "b c-a"),
            ("string_agg(distinct t, '-')", "a-b c"),
            ("array_agg(t)", "{\"b c\",a,NULL}"),
            ("count(distinct b)", "2"),
            ("sum(distinct b)", "9223372036854775812"),
            ("sum(a + 1)", "6"),
        ] {
            let p = plan(&[], &[agg]);
            let mut g = Groups::default();
            rows.iter().for_each(|r| g.feed(r, &p).unwrap());
            assert_eq!(g.finish(&p, 5).unwrap()[0][5].to_text(), want, "{agg}");
        }
        // Without rows there is still a result.
        let p = plan(&[], &["count(*)", "sum(a)", "array_agg(a)"]);
        assert_eq!(format!("{:?}", &Groups::default().finish(&p, 5).unwrap()[0][5..]), "[Int(0), Null, Null]");
        assert!(Groups::default().finish(&plan(&["a"], &["count(*)"]), 5).unwrap().is_empty());
    }

    #[test]
    fn parts_add_up_to_the_whole() {
        let rows = rows(6_000);
        for group in [vec!["a"], vec!["t", "a"], vec!["b"], vec!["n"], vec![]] {
            let p = plan(
                &group,
                &["count(*)", "sum(b)", "sum(n)", "min(f)", "max(t)", "count(distinct t)", "avg(n)", "sum(f)"],
            );
            let mut whole = Groups::default();
            rows.iter().for_each(|r| whole.feed(r, &p).unwrap());
            for n in [2, 7] {
                let parts: Vec<Groups> = rows
                    .chunks(rows.len() / n + 1)
                    .map(|c| {
                        let mut g = Groups::default();
                        c.iter().for_each(|r| g.feed(r, &p).unwrap());
                        g
                    })
                    .collect();
                let got = merge_all(parts, &p, 1).unwrap().finish(&p, 5).unwrap();
                let mut again = Groups::default();
                rows.iter().for_each(|r| again.feed(r, &p).unwrap());
                let want = again.finish(&p, 5).unwrap();
                assert_eq!(got.len(), want.len());
                let key = group.contains(&"a");
                assert_eq!(show(got, 5, key), show(want, 5, key), "{group:?} in {n} parts");
            }
            assert!(group != ["b"] && group != ["a"] || whole.many() == (group == ["b"]));
        }
    }

    #[test]
    fn sums_that_do_not_fit_into_128_bits() {
        let p = plan(&[], &["sum(n)", "avg(n)"]);
        let mut g = Groups::default();
        let row = |n: String| vec![Value::Null, Value::Null, Value::Num(n.into()), Value::Null, Value::Null];
        for n in ["9".repeat(60), "0.00000000000000001".into(), "1".into(), format!("-{}", "9".repeat(60))] {
            g.feed(&row(n), &p).unwrap();
        }
        let out = g.finish(&p, 5).unwrap();
        assert_eq!(out[0][5].to_text(), "1.00000000000000001");
    }
}
