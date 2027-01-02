//! What the catalog has beside tables and indexes: schemas, types, views, sequences, functions, triggers and comments.

use std::sync::{Arc, Mutex, OnceLock};

use crate::ast::SelectStmt;
use crate::codec::{Reader, put_bytes, put_u32, put_u64};
use crate::error::{Res, pg_err};
use crate::fail;
use crate::sync::lock;
use crate::value::Value;

/// Names in one space do not meet those in another.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Space {
    Schema,
    Type,
    /// Views and sequences, which share their names with tables and indexes.
    Relation,
    /// `name(types of the arguments)`
    Function,
    /// `<number of the table>.<name>`
    Trigger,
    /// `<class>:<number>:<column>`
    Comment,
}

/// What a function is written in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Language {
    #[default]
    Sql,
    Plpgsql,
}

/// What an argument of a function is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    In,
    Out,
    InOut,
    Variadic,
    /// A column of RETURNS TABLE
    Table,
}

impl Mode {
    /// Does whoever calls the function give a value for it?
    pub fn is_input(self) -> bool {
        matches!(self, Mode::In | Mode::InOut | Mode::Variadic)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Arg {
    pub mode: Mode,
    pub name: String,
    /// The type and the default as SQL.
    pub ty: String,
    pub default: String,
}

/// When a function may be called less often than a statement says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Volatility {
    Immutable,
    Stable,
    #[default]
    Volatile,
}

/// A function or procedure.
#[derive(Clone, Debug, Default)]
pub struct Function {
    pub procedure: bool,
    pub language: Language,
    pub args: Vec<Arg>,
    /// The type of the result as SQL; `void`, `trigger` and `record` are possible, too.
    pub returns: String,
    /// It returns any number of rows.
    pub set: bool,
    pub volatility: Volatility,
    /// With NULL among the arguments, the result is NULL.
    pub strict: bool,
    /// Options without a meaning here, as SQL.
    pub options: String,
    /// Settings that hold while it runs.
    pub settings: Vec<(String, String)>,
    pub body: String,
    /// What the body says, once somebody has asked.
    pub code: OnceLock<Arc<crate::routine::Body>>,
}

impl Function {
    /// Its name in the catalog, which has the types of the arguments in it.
    pub fn full_name(&self, name: &str) -> String {
        let types: Vec<&str> = self.inputs().map(|a| a.ty.as_str()).collect();
        format!("{name}({})", types.join(", "))
    }

    pub fn inputs(&self) -> impl Iterator<Item = &Arg> {
        self.args.iter().filter(|a| a.mode.is_input())
    }

    pub fn outputs(&self) -> impl Iterator<Item = &Arg> {
        self.args.iter().filter(|a| !matches!(a.mode, Mode::In | Mode::Variadic))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Timing {
    #[default]
    Before,
    After,
    Instead,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Insert,
    Update,
    Delete,
    Truncate,
}

/// What a function is called for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Trigger {
    pub table: u32,
    pub name: String,
    pub timing: Timing,
    pub events: Vec<Event>,
    /// UPDATE OF: only if one of these columns gets a value.
    pub columns: Vec<String>,
    pub each_row: bool,
    /// A condition as SQL, or empty.
    pub when: String,
    /// The object of the function.
    pub function: u32,
    pub args: Vec<String>,
    /// Names for all old and all new rows of the statement, or empty.
    pub old_rows: String,
    pub new_rows: String,
    pub enabled: bool,
}

/// A type made of labels. Their order is that of the values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnumType {
    pub oid: u32,
    pub name: String,
    pub labels: Vec<String>,
}

impl EnumType {
    pub fn place(&self, label: &str) -> Option<usize> {
        self.labels.iter().position(|l| l == label)
    }

    /// The value as it is stored, if it is one of this type.
    pub fn check(&self, v: Value) -> Res<Value> {
        if v.is_null() {
            return Ok(v);
        }
        let s = v.to_str();
        if self.place(s.as_str()).is_none() {
            fail!("22P02", "invalid input value for enum {}: \"{s}\"", self.name);
        }
        Ok(Value::Text(s))
    }
}

/// A type with conditions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Domain {
    /// The type behind it, as SQL.
    pub base: String,
    pub not_null: bool,
    /// DEFAULT as SQL, empty if there is none.
    pub default: String,
    /// Names and conditions about `VALUE`.
    pub checks: Vec<(String, String)>,
}

/// A query with a name.
#[derive(Clone, Debug)]
pub struct View {
    pub sql: String,
    /// What `sql` says.
    pub query: Arc<SelectStmt>,
    /// Names of its columns.
    pub cols: Vec<String>,
    /// Tables and views that it reads.
    pub uses: Vec<String>,
    /// The result is kept in a table with the same name.
    pub materialized: bool,
    /// That table has been filled.
    pub filled: bool,
}

/// How a sequence counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Counting {
    pub start: i64,
    pub step: i64,
    pub min: i64,
    pub max: i64,
    pub cycle: bool,
}

impl Default for Counting {
    fn default() -> Counting {
        Counting { start: 1, step: 1, min: 1, max: i64::MAX, cycle: false }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Place {
    /// The last number, or the one to begin with.
    pub last: i64,
    /// `last` was given out.
    pub called: bool,
    /// So many more numbers can be given out without a record in the WAL.
    pub free: u32,
}

#[derive(Debug)]
pub struct Sequence {
    pub counting: Counting,
    /// Table and column with which it goes away.
    pub owner: Option<(u32, String)>,
    pub place: Mutex<Place>,
}

/// So many numbers are logged at once. After a crash, the rest of them is lost.
const AHEAD: u32 = 32;

impl Counting {
    fn after(&self, n: i64, name: &str) -> Res<i64> {
        let next = n.checked_add(self.step).filter(|n| (self.min..=self.max).contains(n));
        match next {
            Some(n) => Ok(n),
            None if self.cycle => Ok(if self.step > 0 { self.min } else { self.max }),
            None => {
                let (what, limit) = if self.step > 0 { ("maximum", self.max) } else { ("minimum", self.min) };
                fail!("2200H", "nextval: reached {what} value of sequence \"{name}\" ({limit})")
            }
        }
    }
}

impl Sequence {
    pub fn new(counting: Counting, owner: Option<(u32, String)>) -> Sequence {
        let place = Place { last: counting.start, called: false, free: 0 };
        Sequence { counting, owner, place: Mutex::new(place) }
    }

    /// The next number. `log` gets a place from which to go on after a crash if the WAL has none yet.
    pub fn next<T>(&self, name: &str, log: impl FnOnce(i64) -> T) -> Res<(i64, Option<T>)> {
        let mut p = lock(&self.place);
        let n = if p.called { self.counting.after(p.last, name)? } else { p.last };
        (p.last, p.called) = (n, true);
        if p.free > 0 {
            p.free -= 1;
            return Ok((n, None));
        }
        // The last of the numbers that are free now, unless the end or the beginning comes before it.
        let mut far = n;
        for _ in 0..AHEAD {
            match self.counting.after(far, name) {
                Ok(x) if (x > far) == (self.counting.step > 0) => far = x,
                _ => break,
            }
            p.free += 1;
        }
        Ok((n, Some(log(far))))
    }

    pub fn set(&self, last: i64, called: bool) {
        *lock(&self.place) = Place { last, called, free: 0 };
    }

    /// Forget the numbers that were set aside but not given out. Returns where the sequence stands if there were any.
    pub fn give_back(&self) -> Option<(i64, bool)> {
        let mut p = lock(&self.place);
        (std::mem::take(&mut p.free) > 0).then_some((p.last, p.called))
    }

    /// Last number and if it was given out.
    pub fn at(&self) -> (i64, bool) {
        let p = lock(&self.place);
        (p.last, p.called)
    }

    /// Where to go on after a restart.
    pub fn saved(&self) -> (i64, bool) {
        let p = *lock(&self.place);
        let mut last = p.last;
        for _ in 0..p.free {
            last = self.counting.after(last, "").unwrap_or(last);
        }
        (last, p.called)
    }
}

#[derive(Clone, Debug)]
pub enum Kind {
    Schema,
    Enum(Arc<EnumType>),
    Domain(Domain),
    View(View),
    Sequence(Arc<Sequence>),
    Function(Arc<Function>),
    Trigger(Arc<Trigger>),
    Comment(String),
}

#[derive(Clone, Debug)]
pub struct Object {
    pub id: u32,
    pub name: String,
    pub kind: Kind,
}

/// Numbers in the catalog of PostgreSQL: of the object itself, and of the array type of a type.
const OID: u32 = 1_000_000_000;
const ARRAY_OID: u32 = 1_500_000_000;

/// The OID of an object with this number.
pub fn oid_of(id: u32) -> u32 {
    OID + id
}

/// The array type of a type that somebody made, and the other way round.
pub fn own_array(oid: u32) -> Option<u32> {
    (OID..ARRAY_OID).contains(&oid).then(|| oid - OID + ARRAY_OID)
}

pub fn own_elem(array: u32) -> Option<u32> {
    (ARRAY_OID..ARRAY_OID + (ARRAY_OID - OID)).contains(&array).then(|| array - ARRAY_OID + OID)
}

/// The number of the object behind an OID.
pub fn id_of(oid: i64) -> Option<u32> {
    u32::try_from(oid).ok().filter(|o| (OID..ARRAY_OID).contains(o)).map(|o| o - OID)
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    put_bytes(out, s.as_bytes());
}

fn put_list(out: &mut Vec<u8>, all: &[String]) {
    put_u32(out, all.len() as u32);
    all.iter().for_each(|s| put_str(out, s));
}

fn list(r: &mut Reader) -> Res<Vec<String>> {
    (0..r.u32()?).map(|_| Ok(r.str()?.to_owned())).collect()
}

impl Object {
    pub fn space(&self) -> Space {
        match self.kind {
            Kind::Schema => Space::Schema,
            Kind::Enum(_) | Kind::Domain(_) => Space::Type,
            Kind::View(_) | Kind::Sequence(_) => Space::Relation,
            Kind::Function(_) => Space::Function,
            Kind::Trigger(_) => Space::Trigger,
            Kind::Comment(_) => Space::Comment,
        }
    }

    pub fn oid(&self) -> u32 {
        oid_of(self.id)
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        put_u32(out, self.id);
        out.push(match self.kind {
            Kind::Schema => 1,
            Kind::Enum(_) => 2,
            Kind::Domain(_) => 3,
            Kind::View(_) => 4,
            Kind::Sequence(_) => 5,
            Kind::Comment(_) => 6,
            Kind::Function(_) => 7,
            Kind::Trigger(_) => 8,
        });
        put_str(out, &self.name);
        match &self.kind {
            Kind::Schema => {}
            Kind::Enum(e) => put_list(out, &e.labels),
            Kind::Domain(d) => {
                put_str(out, &d.base);
                out.push(u8::from(d.not_null));
                put_str(out, &d.default);
                put_u32(out, d.checks.len() as u32);
                for (name, sql) in &d.checks {
                    put_str(out, name);
                    put_str(out, sql);
                }
            }
            Kind::View(v) => {
                out.push(u8::from(v.materialized) | u8::from(!v.filled) << 1);
                put_str(out, &v.sql);
                put_list(out, &v.cols);
                put_list(out, &v.uses);
            }
            Kind::Sequence(s) => {
                let (c, (last, called)) = (&s.counting, s.saved());
                [c.start, c.step, c.min, c.max, last].iter().for_each(|n| put_u64(out, *n as u64));
                out.push(u8::from(c.cycle) | u8::from(called) << 1 | u8::from(s.owner.is_some()) << 2);
                if let Some((table, col)) = &s.owner {
                    put_u32(out, *table);
                    put_str(out, col);
                }
            }
            Kind::Comment(text) => put_str(out, text),
            Kind::Function(f) => {
                out.push(u8::from(f.procedure) | u8::from(f.set) << 1 | u8::from(f.strict) << 2);
                out.push(f.language as u8);
                out.push(f.volatility as u8);
                put_u32(out, f.args.len() as u32);
                for a in &f.args {
                    out.push(a.mode as u8);
                    [&a.name, &a.ty, &a.default].into_iter().for_each(|s| put_str(out, s));
                }
                [&f.returns, &f.options, &f.body].into_iter().for_each(|s| put_str(out, s));
                put_u32(out, f.settings.len() as u32);
                f.settings.iter().flat_map(|(n, v)| [n, v]).for_each(|s| put_str(out, s));
            }
            Kind::Trigger(t) => {
                [t.table, t.function].iter().for_each(|n| put_u32(out, *n));
                out.push(t.timing as u8);
                out.push(t.events.iter().fold(0, |b, e| b | 1 << *e as u8));
                out.push(u8::from(t.each_row) | u8::from(t.enabled) << 1);
                [&t.name, &t.when, &t.old_rows, &t.new_rows].into_iter().for_each(|s| put_str(out, s));
                put_list(out, &t.columns);
                put_list(out, &t.args);
            }
        }
    }

    pub fn decode(r: &mut Reader) -> Res<Object> {
        let (id, tag) = (r.u32()?, r.u8()?);
        let name = r.str()?.to_owned();
        let kind = match tag {
            1 => Kind::Schema,
            2 => Kind::Enum(Arc::new(EnumType { oid: oid_of(id), name: name.clone(), labels: list(r)? })),
            3 => Kind::Domain(Domain {
                base: r.str()?.to_owned(),
                not_null: r.u8()? != 0,
                default: r.str()?.to_owned(),
                checks: (0..r.u32()?)
                    .map(|_| Ok((r.str()?.to_owned(), r.str()?.to_owned())))
                    .collect::<Res<Vec<_>>>()?,
            }),
            4 => {
                let flags = r.u8()?;
                let sql = r.str()?.to_owned();
                let query = Arc::new(crate::parser::parse_query(&sql)?);
                let (materialized, filled) = (flags & 1 != 0, flags & 2 == 0);
                Kind::View(View { sql, query, cols: list(r)?, uses: list(r)?, materialized, filled })
            }
            5 => {
                let (start, step, min, max, last) = (r.i64()?, r.i64()?, r.i64()?, r.i64()?, r.i64()?);
                let flags = r.u8()?;
                let owner = if flags & 4 != 0 { Some((r.u32()?, r.str()?.to_owned())) } else { None };
                let s = Sequence::new(Counting { start, step, min, max, cycle: flags & 1 != 0 }, owner);
                s.set(last, flags & 2 != 0);
                Kind::Sequence(Arc::new(s))
            }
            6 => Kind::Comment(r.str()?.to_owned()),
            7 => {
                let later = || pg_err("XX001", "the definition was written by a later version of bloodpg");
                let flags = r.u8()?;
                let language = match r.u8()? {
                    0 => Language::Sql,
                    1 => Language::Plpgsql,
                    _ => return Err(later()),
                };
                let volatility = match r.u8()? {
                    0 => Volatility::Immutable,
                    1 => Volatility::Stable,
                    _ => Volatility::Volatile,
                };
                let text = |r: &mut Reader| -> Res<String> { Ok(r.str()?.to_owned()) };
                let mut args = Vec::new();
                for _ in 0..r.u32()? {
                    let mode = match r.u8()? {
                        0 => Mode::In,
                        1 => Mode::Out,
                        2 => Mode::InOut,
                        3 => Mode::Variadic,
                        4 => Mode::Table,
                        _ => return Err(later()),
                    };
                    args.push(Arg { mode, name: text(r)?, ty: text(r)?, default: text(r)? });
                }
                let (returns, options, body) = (text(r)?, text(r)?, text(r)?);
                let settings = (0..r.u32()?).map(|_| Ok((text(r)?, text(r)?))).collect::<Res<_>>()?;
                let (procedure, set, strict) = (flags & 1 != 0, flags & 2 != 0, flags & 4 != 0);
                Kind::Function(Arc::new(Function {
                    procedure,
                    language,
                    args,
                    returns,
                    set,
                    volatility,
                    strict,
                    options,
                    settings,
                    body,
                    code: OnceLock::new(),
                }))
            }
            8 => {
                let (table, function) = (r.u32()?, r.u32()?);
                let timing = match r.u8()? {
                    0 => Timing::Before,
                    1 => Timing::After,
                    _ => Timing::Instead,
                };
                let (events, flags) = (r.u8()?, r.u8()?);
                let all = [Event::Insert, Event::Update, Event::Delete, Event::Truncate];
                let (name, when) = (r.str()?.to_owned(), r.str()?.to_owned());
                Kind::Trigger(Arc::new(Trigger {
                    table,
                    name,
                    timing,
                    events: all.into_iter().filter(|e| events & 1 << *e as u8 != 0).collect(),
                    each_row: flags & 1 != 0,
                    when,
                    function,
                    old_rows: r.str()?.to_owned(),
                    new_rows: r.str()?.to_owned(),
                    enabled: flags & 2 != 0,
                    columns: list(r)?,
                    args: list(r)?,
                }))
            }
            _ => return Err(pg_err("XX001", "the definition was written by a later version of bloodpg")),
        };
        Ok(Object { id, name, kind })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all() -> Vec<Object> {
        let text = str::to_owned;
        let domain = Domain {
            base: text("integer"),
            not_null: true,
            default: text("7"),
            checks: vec![(text("d_check"), text("value > 0"))],
        };
        let sql = text("select 1 as a");
        let query = Arc::new(crate::parser::parse_query(&sql).unwrap());
        let view = View { sql, query, cols: vec![text("a")], uses: vec![text("t")], materialized: false, filled: true };
        let counting = Counting { start: 5, step: -2, min: -9, max: 5, cycle: true };
        let seq = Sequence::new(counting, Some((3, text("id"))));
        [
            Kind::Schema,
            Kind::Enum(Arc::new(EnumType { oid: oid_of(2), name: text("o2"), labels: vec![text("b"), text("a")] })),
            Kind::Domain(domain),
            Kind::View(view),
            Kind::Sequence(Arc::new(seq)),
            Kind::Comment(text("ä")),
        ]
        .into_iter()
        .zip(1..)
        .map(|(kind, id)| Object { id, name: format!("o{id}"), kind })
        .collect()
    }

    #[test]
    fn definitions_survive_a_round_trip() {
        for o in all() {
            let mut raw = Vec::new();
            o.encode(&mut raw);
            assert_eq!(format!("{:?}", Object::decode(&mut Reader::new(&raw)).unwrap()), format!("{o:?}"));
            for cut in 0..raw.len() {
                assert!(Object::decode(&mut Reader::new(&raw[..cut])).is_err());
            }
        }
    }

    #[test]
    fn sequences_count() {
        let s = Sequence::new(Counting { start: 1, step: 2, min: 1, max: 5, cycle: false }, None);
        let mut logged = Vec::new();
        let n: Vec<i64> = (0..3).map(|_| s.next("s", |far| logged.push(far)).unwrap().0).collect();
        assert_eq!((n, logged), (vec![1, 3, 5], vec![5]));
        assert_eq!(s.next("s", |_| ()).unwrap_err().code, "2200H");
        let s = Sequence::new(Counting { start: 5, step: -2, min: 1, max: 5, cycle: true }, None);
        assert_eq!((0..5).map(|_| s.next("s", |_| ()).unwrap().0).collect::<Vec<_>>(), [5, 3, 1, 5, 3]);
        // After a crash no number comes twice.
        let s = Sequence::new(Counting::default(), None);
        let mut far = 0;
        for i in 1..=100 {
            let (n, log) = s.next("s", |far| far).unwrap();
            far = log.unwrap_or(far);
            assert_eq!(n, i);
            assert!(far >= n && s.saved() == (far, true));
        }
        s.set(40, false);
        assert_eq!(s.next("s", |_| ()).unwrap().0, 40);
    }

    #[test]
    fn labels_are_checked() {
        let e = EnumType { oid: 1, name: "mood".into(), labels: vec!["sad".into(), "ok".into()] };
        assert!(e.check(Value::text("ok")).is_ok() && e.check(Value::Null).is_ok());
        assert_eq!(e.check(Value::text("OK")).unwrap_err().code, "22P02");
        assert_eq!(own_elem(own_array(oid_of(7)).unwrap()), Some(oid_of(7)));
    }
}
