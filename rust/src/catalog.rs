//! The system catalog, `pg_catalog` and `information_schema`, as drivers, tools and frameworks ask for it. It is
//! calculated from the definitions.
//!
//! Tables and columns are those of PostgreSQL 17.2, so that every query for it finds its names. What is the same in every
//! database comes from there as well (`catalog/rows.txt`).

mod postgres;
mod standard;
mod text;

use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

pub use postgres::role_name;
pub use text::{
    For, Sequence, arguments_sql, column_comment, comment_on, constraint_def, foreign_text, function_oid, function_sql,
    in_schema, index_def, inside_name, is_seen, name_of, name_parts, oid_of, owner_of_sequence, result_sql,
    schema_oid as schema_number, sequence, serial_column, shown_name, trigger_sql, type_name, type_oid, view_def,
};

use crate::database::Database;
use crate::hash::Map;
use crate::names::{Name, Names};
use crate::session::Session;
use crate::sync::lock;
use crate::value::{Row, Value};

/// Numbers in the catalog. What has a number of its own inside gets a range, so that no two things have the same one;
/// those of [`crate::objects`] begin at 1,000,000,000.
pub mod number {
    pub const TABLE: u32 = 20_000;
    pub const INDEX: u32 = 200_000_000;
    /// The index and the constraint of a key that divides the rows.
    pub const PKEY_INDEX: u32 = 300_000_000;
    pub const PKEY: u32 = 400_000_000;
    pub const UNIQUE: u32 = 500_000_000;
    /// The type of the rows of a table.
    pub const ROW: u32 = 600_000_000;
    pub const ROWS: u32 = 700_000_000;
    /// The sequence of a serial column.
    pub const SERIAL: u32 = 800_000_000;
    pub const RULE: u32 = 900_000_000;
    /// Schemas of temporary tables, and others that nobody has made.
    pub const SCHEMA: u32 = 950_000_000;
    pub const DEFAULT: u32 = 2_000_000_000;
    /// What stands behind a number of one of the ranges.
    pub const RANGE: u32 = 100_000_000;

    pub const PG_CATALOG: u32 = 11;
    pub const PUBLIC: u32 = 2200;
    pub const INFORMATION_SCHEMA: u32 = 13_222;
    pub const OWNER: u32 = 10;
    pub const DATABASE: u32 = 16_384;

    pub const PG_TYPE: u32 = 1247;
    pub const PG_PROC: u32 = 1255;
    pub const PG_CLASS: u32 = 1259;
    pub const PG_ATTRDEF: u32 = 2604;
    pub const PG_CONSTRAINT: u32 = 2606;
    pub const PG_NAMESPACE: u32 = 2615;
    pub const PG_REWRITE: u32 = 2618;
    pub const PG_TRIGGER: u32 = 2620;

    /// The number behind the beginning of a range.
    pub fn behind(oid: i64, base: u32) -> Option<u32> {
        u32::try_from(oid.checked_sub(base.into())?).ok().filter(|n| *n < RANGE)
    }

    pub fn table(oid: i64) -> Option<u32> {
        behind(oid, TABLE)
    }
}

/// A column of a table of the catalog.
#[derive(Debug)]
struct Col {
    name: &'static str,
    oid: u32,
    not_null: bool,
}

/// A table or view of the catalog. Those of `information_schema` have their schema in the name.
#[derive(Debug)]
struct Def {
    name: &'static str,
    oid: u32,
    view: bool,
    cols: Vec<Col>,
}

impl Def {
    fn at(&self, name: &str) -> usize {
        let found = self.cols.iter().position(|c| c.name == name);
        debug_assert!(found.is_some(), "{} has no column {name}", self.name);
        found.unwrap_or(0)
    }

    /// A row in which nothing is known yet.
    fn blank(&self) -> Row {
        let of = |c: &Col| match c.oid {
            _ if !c.not_null => Value::Null,
            16 => Value::Bool(false),
            20 | 21 | 23 | 24 | 26 | 28 | 2205 | 2206 => Value::Int(0),
            700 | 701 => Value::Float(0.0),
            _ => Value::text(""),
        };
        self.cols.iter().map(of).collect()
    }
}

struct Fixed {
    defs: Vec<Def>,
    by_name: Map<&'static str, usize>,
    rows: Map<&'static str, Vec<Row>>,
}

/// What does not depend on the database.
static FIXED: LazyLock<Fixed> = LazyLock::new(|| {
    let of = |line: &'static str| {
        let mut words = line.split(' ');
        let (name, oid, kind) = (words.next()?, words.next()?.parse().ok()?, words.next()?);
        let col = |w: &'static str| {
            let (name, ty) = w.split_once(':')?;
            let oid = ty.trim_end_matches('!').parse().ok()?;
            Some(Col { name, oid, not_null: ty.ends_with('!') })
        };
        Some(Def { name, oid, view: kind == "v", cols: words.filter_map(col).collect() })
    };
    let all = include_str!("catalog/tables.txt").lines().filter(|l| !l.starts_with('#'));
    let defs: Vec<Def> = all.filter_map(of).collect();
    let by_name: Map<&'static str, usize> = defs.iter().enumerate().map(|(i, d)| (d.name, i)).collect();
    let mut rows: Map<&'static str, Vec<Row>> = Map::default();
    let mut now: Option<(&Def, Vec<usize>)> = None;
    for line in include_str!("catalog/rows.txt").lines().filter(|l| !l.starts_with("//")) {
        if let Some(head) = line.strip_prefix('#') {
            let mut words = head.split(' ');
            let def = words.next().and_then(|t| by_name.get(t)).map(|i| &defs[*i]);
            now = def.map(|d| (d, words.map(|w| d.at(w)).collect()));
            continue;
        }
        let Some((def, at)) = &now else { continue };
        let mut row = def.blank();
        for (raw, c) in line.split('\t').zip(at) {
            row[*c] = match def.cols[*c].oid {
                _ if raw == "\\N" => Value::Null,
                16 => Value::Bool(raw == "t"),
                20 | 21 | 23 | 24 | 26 | 28 | 2205 | 2206 => raw.parse().map_or(Value::Null, Value::Int),
                700 | 701 => raw.parse().map_or(Value::Null, Value::Float),
                _ => Value::text(raw),
            };
        }
        rows.entry(def.name).or_default().push(row);
    }
    Fixed { defs, by_name, rows }
});

/// The name of a table of the catalog as [`Def`] has it.
fn base(name: &str) -> &str {
    name.strip_prefix("pg_catalog.").unwrap_or(name)
}

fn def(name: &str) -> Option<&'static Def> {
    let name = base(name);
    if !name.starts_with("pg_") && !name.starts_with("information_schema.") {
        return None;
    }
    FIXED.by_name.get(name).map(|i| &FIXED.defs[*i])
}

/// Is this a table of the catalog?
pub fn is_virtual(name: &str) -> bool {
    def(name).is_some()
}

/// PostgreSQL's notation of a position in the WAL.
pub fn lsn_text(n: u64) -> String {
    format!("{:X}/{:X}", n >> 32, n & 0xffff_ffff)
}

/// Collects the rows of one table.
struct Out {
    def: &'static Def,
    blank: Row,
    rows: Vec<Row>,
}

impl Out {
    fn new(def: &'static Def) -> Out {
        Out { def, blank: def.blank(), rows: Vec::new() }
    }

    /// Numbers that are not measured are 0, as in a PostgreSQL that is told not to measure them.
    fn fill_zeros(&mut self, except: &[&str]) {
        for (i, c) in self.def.cols.iter().enumerate().filter(|(_, c)| !except.contains(&c.name)) {
            let zero = match c.oid {
                20 | 23 | 1700 => Value::Int(0),
                701 => Value::Float(0.0),
                _ => continue,
            };
            self.rows.iter_mut().filter(|r| r[i].is_null()).for_each(|r| r[i] = zero.clone());
        }
    }
}

/// Something that becomes a value.
trait Cell {
    fn cell(self) -> Value;
}

impl Cell for Value {
    fn cell(self) -> Value {
        self
    }
}

impl Cell for &str {
    fn cell(self) -> Value {
        Value::text(self)
    }
}

impl Cell for &String {
    fn cell(self) -> Value {
        Value::text(self.as_str())
    }
}

impl Cell for String {
    fn cell(self) -> Value {
        Value::text(self)
    }
}

macro_rules! cells {
    ($($ty:ty => $of:expr),*) => { $(impl Cell for $ty {
        fn cell(self) -> Value {
            #[allow(clippy::redundant_closure_call)]
            $of(self)
        }
    })* };
}

cells! {
    i64 => Value::Int, i32 => |n| Value::Int(i64::from(n)), u32 => |n| Value::Int(i64::from(n)),
    i16 => |n| Value::Int(i64::from(n)), usize => |n| Value::Int(n as i64), u64 => |n| Value::Int(n as i64),
    bool => Value::Bool, f64 => Value::Float
}

impl<T: Cell> Cell for Option<T> {
    fn cell(self) -> Value {
        self.map_or(Value::Null, Cell::cell)
    }
}

/// Add a row: `put!(out, "oid" => 1, ..)`. The positions of the columns are looked up once.
macro_rules! put {
    ($out:expr, $($name:literal => $v:expr),* $(,)?) => {{
        static AT: std::sync::OnceLock<Vec<usize>> = std::sync::OnceLock::new();
        let def = $out.def;
        let mut at = AT.get_or_init(|| vec![$(def.at($name)),*]).iter();
        let mut row = $out.blank.clone();
        $(if let Some(i) = at.next() {
            row[*i] = $crate::catalog::Cell::cell($v);
        })*
        $out.rows.push(row);
    }};
}
use put;

/// Rows of tables that only change with the definitions. They are kept, because tools ask for them again and again.
#[derive(Default)]
pub struct Kept {
    version: u64,
    /// By table and search path, which decides how names are written.
    tables: Map<(&'static str, String), (Instant, Rows)>,
}

type Rows = Arc<Vec<Row>>;

/// So many of them at most.
const MOST_KEPT: usize = 1000;

/// Estimates of sizes may be this old.
const FRESH: Duration = Duration::from_secs(2);

/// What changes without the definitions.
fn is_moving(name: &str) -> bool {
    name.starts_with("pg_stat") && name != "pg_statistic" && name != "pg_statistic_ext"
        || matches!(name, "pg_settings" | "pg_locks" | "pg_cursors" | "pg_sequences" | "pg_prepared_statements")
}

/// Names and rows of a table of the catalog. `dry`: only the names matter.
pub fn table(s: &mut Session, name: &str, alias: &str, dry: bool) -> (Names, Arc<Vec<Row>>) {
    let Some(d) = def(name) else { return (Names::default(), Arc::default()) };
    let cols = d.cols.iter().map(|c| Name { table: alias.to_owned(), name: c.name.to_owned(), oid: c.oid }).collect();
    let origins = vec![(alias.to_owned(), d.oid)];
    let names = Names { cols, tables: vec![alias.to_owned()], origins, ..Names::default() };
    if dry {
        return (names, Arc::default());
    }
    if is_moving(d.name) {
        return (names, Arc::new(rows_of(s, d)));
    }
    let db = Arc::clone(&s.db);
    let version = db.version();
    let key = (d.name, s.path_text());
    {
        let mut kept = lock(&db.virtuals);
        if kept.version != version {
            *kept = Kept { version, tables: Map::default() };
        }
        if let Some((_, rows)) = kept.tables.get(&key).filter(|t| t.0.elapsed() < FRESH) {
            return (names, Arc::clone(rows));
        }
    }
    let rows = Arc::new(rows_of(s, d));
    let mut kept = lock(&db.virtuals);
    if kept.version == version {
        if kept.tables.len() >= MOST_KEPT {
            kept.tables.clear();
        }
        kept.tables.insert(key, (Instant::now(), Arc::clone(&rows)));
    }
    (names, rows)
}

/// What PostgreSQL says about one of its settings: a column of `pg_settings`. `None`: nothing, or there is no such
/// setting. The name is in lower case.
pub fn setting_field(name: &str, col: &str) -> Option<String> {
    static BY_NAME: LazyLock<Map<String, usize>> = LazyLock::new(|| {
        let rows = FIXED.rows.get("pg_settings").into_iter().flatten();
        rows.enumerate().map(|(i, r)| (r[0].to_text().to_ascii_lowercase(), i)).collect()
    });
    let row = FIXED.rows.get("pg_settings")?.get(*BY_NAME.get(name)?)?;
    fixed_cell("pg_settings", row, col).filter(|v| !v.is_null()).map(Value::to_text)
}

fn rows_of(s: &mut Session, d: &'static Def) -> Vec<Row> {
    let mut out = Out::new(d);
    if d.name.starts_with("information_schema.") {
        standard::fill(s, &mut out);
    } else {
        if let Some(rows) = FIXED.rows.get(d.name) {
            out.rows.clone_from(rows);
        }
        postgres::fill(s, &mut out);
    }
    out.rows
}

/// A constant row of the catalog by the value of its first column.
fn fixed_row(table: &str, oid: i64) -> Option<&'static Row> {
    FIXED.rows.get(table)?.iter().find(|r| r[0].as_i64() == Some(oid))
}

/// The value of a column in such a row.
fn fixed_cell<'a>(table: &str, row: &'a Row, col: &str) -> Option<&'a Value> {
    def(table).map(|d| &row[d.at(col)])
}

/// The schemas in which the names of a database are, with their numbers.
fn schemas(db: &Database) -> Vec<(String, u32)> {
    use number::*;
    let mut out = vec![
        ("pg_catalog".to_owned(), PG_CATALOG),
        ("public".to_owned(), PUBLIC),
        ("information_schema".to_owned(), INFORMATION_SCHEMA),
    ];
    for o in db.objects() {
        if matches!(o.kind, crate::objects::Kind::Schema) {
            out.push((o.name.clone(), o.oid()));
        }
    }
    let mut next = SCHEMA;
    for t in db.tables() {
        let s = t.schema();
        let schema = s.split().0;
        if !out.iter().any(|x| x.0 == schema) {
            let pid = schema.strip_prefix("pg_temp_").and_then(|p| p.parse::<u32>().ok());
            next += 1;
            out.push((schema.to_owned(), pid.map_or(next, |p| SCHEMA + 1_000_000 + p % 40_000_000)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everything_fixed_can_be_read() {
        assert_eq!(FIXED.defs.len(), 213);
        for d in &FIXED.defs {
            assert!(!d.cols.is_empty() && d.oid > 0, "{}", d.name);
        }
        let int4 = fixed_row("pg_type", 23).unwrap();
        assert_eq!(fixed_cell("pg_type", int4, "typname").unwrap().to_text(), "int4");
        assert_eq!(fixed_cell("pg_type", int4, "typarray").unwrap().as_i64(), Some(1007));
        // Every type that is known here is one of PostgreSQL.
        for t in crate::schema::SQL_TYPES {
            let row = fixed_row("pg_type", t.oid.into()).unwrap_or_else(|| panic!("{}", t.name));
            assert_eq!(fixed_cell("pg_type", row, "typname").unwrap().to_text(), t.name);
            assert_eq!(fixed_cell("pg_type", row, "typarray").unwrap().as_i64(), Some(t.array.into()), "{}", t.name);
            assert_eq!(fixed_cell("pg_type", row, "typlen").unwrap().as_i64(), Some(t.len.into()), "{}", t.name);
        }
        assert!(is_virtual("pg_class") && is_virtual("pg_catalog.pg_type") && !is_virtual("pg_nothing"));
        assert!(is_virtual("information_schema.tables") && !is_virtual("tables"));
    }
}
