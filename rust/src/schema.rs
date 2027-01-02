//! Types, columns, tables and indexes: what the catalog knows.

use std::sync::Arc;

use crate::ast::Expr;
use crate::numeric::f64_text;
use crate::objects::{EnumType, own_array, own_elem};
use crate::value::Value;

/// Types with a storage form of their own. Every other type is stored as text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TypeId {
    Bool,
    Int2,
    Int4,
    Int8,
    Float4,
    Float8,
    Text,
    Bytea,
    Date,
    Timestamp,
    Numeric,
    Timestamptz,
}

/// Type, OID in `pg_type`, length there (-1: varies), short name, name in SQL, tag in files.
const TYPES: [(TypeId, u32, i16, &str, &str, u8); 12] = [
    (TypeId::Bool, 16, 1, "bool", "boolean", 1),
    (TypeId::Int2, 21, 2, "int2", "smallint", 2),
    (TypeId::Int4, 23, 4, "int4", "integer", 3),
    (TypeId::Int8, 20, 8, "int8", "bigint", 4),
    (TypeId::Float4, 700, 4, "float4", "real", 5),
    (TypeId::Float8, 701, 8, "float8", "double precision", 6),
    (TypeId::Text, 25, -1, "text", "text", 7),
    (TypeId::Bytea, 17, -1, "bytea", "bytea", 8),
    (TypeId::Date, 1082, 4, "date", "date", 9),
    (TypeId::Timestamp, 1114, 8, "timestamp", "timestamp without time zone", 10),
    (TypeId::Numeric, 1700, -1, "numeric", "numeric", 11),
    (TypeId::Timestamptz, 1184, 8, "timestamptz", "timestamp with time zone", 12),
];

impl TypeId {
    #[inline]
    fn entry(self) -> &'static (TypeId, u32, i16, &'static str, &'static str, u8) {
        &TYPES[self as usize]
    }

    #[inline]
    pub fn oid(self) -> u32 {
        self.entry().1
    }

    /// `typlen` of `pg_type`.
    pub fn typlen(self) -> i16 {
        self.entry().2
    }

    pub fn name(self) -> &'static str {
        self.entry().3
    }

    pub fn sql_name(self) -> &'static str {
        self.entry().4
    }

    /// Number of the type in the WAL and in checkpoints.
    pub fn tag(self) -> u8 {
        self.entry().5
    }

    pub fn from_tag(tag: u8) -> Option<TypeId> {
        TYPES.iter().find(|t| t.5 == tag).map(|t| t.0)
    }

    /// The storage type behind an OID; text for everything unknown.
    pub fn from_oid(oid: u32) -> TypeId {
        TYPES.iter().find(|t| t.1 == oid).map_or(TypeId::Text, |t| t.0)
    }

    #[inline]
    pub fn is_int(self) -> bool {
        matches!(self, TypeId::Int2 | TypeId::Int4 | TypeId::Int8)
    }

    #[inline]
    pub fn is_float(self) -> bool {
        matches!(self, TypeId::Float4 | TypeId::Float8)
    }
}

/// A type of PostgreSQL. Those without a storage form of their own are kept as text.
#[derive(Clone, Copy, Debug)]
pub struct SqlType {
    pub oid: u32,
    /// `typname`, and the name in SQL.
    pub name: &'static str,
    pub sql: &'static str,
    /// OID of the array type.
    pub array: u32,
    /// `typlen`, `typbyval`, `typcategory` and `typcollation`.
    pub len: i16,
    pub by_value: bool,
    pub category: &'static str,
    pub collation: u32,
}

macro_rules! types {
    ($($oid:literal $name:literal $sql:literal $array:literal $len:literal $by_value:literal $category:literal $collation:literal;)*) => {
        pub const SQL_TYPES: &[SqlType] = &[$(SqlType {
            oid: $oid, name: $name, sql: $sql, array: $array, len: $len,
            by_value: $by_value, category: $category, collation: $collation,
        }),*];
    };
}

// In the order of their numbers.
types! {
    16 "bool" "boolean" 1000 1 true "B" 0;
    17 "bytea" "bytea" 1001 -1 false "U" 0;
    18 "char" "\"char\"" 1002 1 true "Z" 0;
    19 "name" "name" 1003 64 false "S" 950;
    20 "int8" "bigint" 1016 8 true "N" 0;
    21 "int2" "smallint" 1005 2 true "N" 0;
    22 "int2vector" "int2vector" 1006 -1 false "A" 0;
    23 "int4" "integer" 1007 4 true "N" 0;
    24 "regproc" "regproc" 1008 4 true "N" 0;
    25 "text" "text" 1009 -1 false "S" 100;
    26 "oid" "oid" 1028 4 true "N" 0;
    28 "xid" "xid" 1011 4 true "U" 0;
    30 "oidvector" "oidvector" 1013 -1 false "A" 0;
    114 "json" "json" 199 -1 false "U" 0;
    142 "xml" "xml" 143 -1 false "U" 0;
    600 "point" "point" 1017 16 false "G" 0;
    601 "lseg" "lseg" 1018 32 false "G" 0;
    602 "path" "path" 1019 -1 false "G" 0;
    603 "box" "box" 1020 32 false "G" 0;
    604 "polygon" "polygon" 1027 -1 false "G" 0;
    628 "line" "line" 629 24 false "G" 0;
    650 "cidr" "cidr" 651 -1 false "I" 0;
    700 "float4" "real" 1021 4 true "N" 0;
    701 "float8" "double precision" 1022 8 true "N" 0;
    718 "circle" "circle" 719 24 false "G" 0;
    774 "macaddr8" "macaddr8" 775 8 false "U" 0;
    790 "money" "money" 791 8 true "N" 0;
    829 "macaddr" "macaddr" 1040 6 false "U" 0;
    869 "inet" "inet" 1041 -1 false "I" 0;
    1033 "aclitem" "aclitem" 1034 16 false "U" 0;
    1042 "bpchar" "character" 1014 -1 false "S" 100;
    1043 "varchar" "character varying" 1015 -1 false "S" 100;
    1082 "date" "date" 1182 4 true "D" 0;
    1083 "time" "time without time zone" 1183 8 true "D" 0;
    1114 "timestamp" "timestamp without time zone" 1115 8 true "D" 0;
    1184 "timestamptz" "timestamp with time zone" 1185 8 true "D" 0;
    1186 "interval" "interval" 1187 16 false "T" 0;
    1266 "timetz" "time with time zone" 1270 12 false "D" 0;
    1560 "bit" "bit" 1561 -1 false "V" 0;
    1562 "varbit" "bit varying" 1563 -1 false "V" 0;
    1700 "numeric" "numeric" 1231 -1 false "N" 0;
    2202 "regprocedure" "regprocedure" 2207 4 true "N" 0;
    2203 "regoper" "regoper" 2208 4 true "N" 0;
    2204 "regoperator" "regoperator" 2209 4 true "N" 0;
    2205 "regclass" "regclass" 2210 4 true "N" 0;
    2206 "regtype" "regtype" 2211 4 true "N" 0;
    2249 "record" "record" 2287 -1 false "P" 0;
    2278 "void" "void" 0 4 true "P" 0;
    2950 "uuid" "uuid" 2951 16 false "U" 0;
    3220 "pg_lsn" "pg_lsn" 3221 8 true "U" 0;
    3614 "tsvector" "tsvector" 3643 -1 false "U" 0;
    3615 "tsquery" "tsquery" 3645 -1 false "U" 0;
    3802 "jsonb" "jsonb" 3807 -1 false "U" 0;
    3904 "int4range" "int4range" 3905 -1 false "R" 0;
    3906 "numrange" "numrange" 3907 -1 false "R" 0;
    3908 "tsrange" "tsrange" 3909 -1 false "R" 0;
    3910 "tstzrange" "tstzrange" 3911 -1 false "R" 0;
    3912 "daterange" "daterange" 3913 -1 false "R" 0;
    3926 "int8range" "int8range" 3927 -1 false "R" 0;
    4072 "jsonpath" "jsonpath" 4073 -1 false "U" 0;
    4089 "regnamespace" "regnamespace" 4090 4 true "N" 0;
    4096 "regrole" "regrole" 4097 4 true "N" 0;
}

/// The type with this OID.
#[inline]
pub fn sql_type(oid: u32) -> Option<&'static SqlType> {
    SQL_TYPES.binary_search_by_key(&oid, |t| t.oid).ok().map(|i| &SQL_TYPES[i])
}

/// The type that a declared type without its length names: `character varying`, `int4`, `time with time zone`.
pub fn named_type(name: &str) -> Option<&'static SqlType> {
    SQL_TYPES.iter().find(|t| t.sql == name || t.name == name)
}

/// The array type of an element type.
pub fn array_oid(elem: u32) -> u32 {
    own_array(elem).or(sql_type(elem).map(|t| t.array).filter(|a| *a != 0)).unwrap_or(1009)
}

/// The element type of an array type, 0 if it is none.
pub fn array_elem_oid(array: u32) -> u32 {
    // Most types are none: their numbers are small, or they are in the table themselves.
    if array < 143 || sql_type(array).is_some() {
        return 0;
    }
    own_elem(array).or(SQL_TYPES.iter().find(|t| t.array == array).map(|t| t.oid)).unwrap_or(0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IsolationLevel {
    ReadCommitted,
    RepeatableRead,
    Serializable,
}

/// What a declared type demands beyond its storage type.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Rule {
    #[default]
    None,
    /// At most so many characters.
    Varchar(i64),
    /// The same, and blanks at the end do not count.
    Bpchar(i64),
    /// Precision and scale.
    Numeric(i64, i64),
    Uuid,
    /// Valid JSON, kept as written.
    Json,
    /// JSON in its canonical form.
    Jsonb,
    /// Fraction digits of a timestamp.
    Precision(i64),
    Interval,
    /// A time of day, without or with its zone.
    Time,
    TimeTz,
}

/// A type that somebody made, as far as a column needs it.
#[derive(Clone, Debug)]
pub enum UserType {
    Enum(Arc<EnumType>),
    /// An array of them.
    Enums(Arc<EnumType>),
    Domain(Arc<DomainType>),
}

/// A domain with everything resolved.
#[derive(Clone, Debug)]
pub struct DomainType {
    pub oid: u32,
    pub name: String,
    pub not_null: bool,
    /// DEFAULT as SQL, or empty.
    pub default: String,
    /// Names and conditions about a row with one value.
    pub checks: Vec<(String, Expr)>,
}

/// How values of an identity column come about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Identity {
    ByDefault,
    Always,
}

/// GENERATED ALWAYS AS (..) STORED
#[derive(Clone, Debug)]
pub struct Generated {
    pub sql: String,
    /// What that means for the columns as they are, and which of them it reads.
    pub expr: Arc<Expr>,
    pub cols: Vec<usize>,
}

/// A column of a table.
#[derive(Clone, Debug)]
pub struct ColDef {
    pub name: String,
    pub ty: TypeId,
    pub nullable: bool,
    pub is_pk: bool,
    pub is_unique: bool,
    pub is_serial: bool,
    /// A literal as DEFAULT: integer, text, float or boolean. NULL if there is none.
    pub default: Value,
    /// Any other DEFAULT as SQL text, calculated for every new row; empty if there is none.
    pub default_expr: String,
    /// The type as declared if it says more than `ty`, such as `character varying(20)` or `uuid`.
    decl: String,
    rule: Rule,
    /// What `decl` names if somebody made that type.
    pub user: Option<UserType>,
    pub identity: Option<Identity>,
    pub generated: Option<Generated>,
}

impl ColDef {
    pub fn new(name: impl Into<String>, ty: TypeId) -> ColDef {
        ColDef {
            name: name.into(),
            ty,
            nullable: true,
            is_pk: false,
            is_unique: false,
            is_serial: false,
            default: Value::Null,
            default_expr: String::new(),
            decl: String::new(),
            rule: Rule::None,
            user: None,
            identity: None,
            generated: None,
        }
    }

    pub fn decl(&self) -> &str {
        &self.decl
    }

    #[inline]
    pub fn rule(&self) -> Rule {
        self.rule
    }

    /// Digits behind the point of a `numeric` if that is declared and the digits fit into 64 bits.
    pub fn scale(&self) -> Option<usize> {
        if let Rule::Numeric(_, s) = self.rule { usize::try_from(s).ok().filter(|s| *s <= 18) } else { None }
    }

    /// Set the declared type and the rule that follows from it.
    pub fn set_decl(&mut self, decl: &str) {
        self.decl = decl.to_owned();
        self.rule = Rule::None;
        if decl.ends_with(']') {
            return;
        }
        // `numeric(10,2)` -> 10, 2
        let inside = decl.split_once('(').and_then(|(_, r)| r.split_once(')')).map_or("", |(mods, _)| mods);
        let mut mods = inside.split(',').map(|n| n.trim_ascii().parse().unwrap_or(0));
        let (a, b) = (mods.next().unwrap_or(0), mods.next().unwrap_or(0));
        self.rule = match decl {
            "uuid" => Rule::Uuid,
            "json" => Rule::Json,
            "jsonb" => Rule::Jsonb,
            _ if decl.starts_with("interval") => Rule::Interval,
            _ if decl.starts_with("time") && !decl.starts_with("timestamp") => {
                if decl.ends_with("with time zone") {
                    Rule::TimeTz
                } else {
                    Rule::Time
                }
            }
            _ if decl.starts_with("character varying(") => Rule::Varchar(a),
            _ if decl.starts_with("character(") => Rule::Bpchar(a),
            _ if decl.starts_with("numeric(") => Rule::Numeric(a, b),
            _ if decl.starts_with("timestamp(") => Rule::Precision(a),
            _ => Rule::None,
        };
    }

    /// The type as SQL.
    pub fn type_text(&self) -> &str {
        if self.decl.is_empty() { self.ty.sql_name() } else { &self.decl }
    }

    /// The rule of the type behind a domain. Its name stays the declared type.
    pub fn take_rule(&mut self, of: &ColDef) {
        self.rule = of.rule;
    }

    /// The built-in type that `decl` names, without its length.
    fn declared(&self) -> Option<(&'static SqlType, bool)> {
        let (base, array) = match self.decl.strip_suffix("[]") {
            Some(b) => (b.trim_end_matches("[]"), true),
            None => (self.decl.as_str(), false),
        };
        // `numeric(10,2)`, `time(3) without time zone`
        let plain = match base.split_once('(') {
            Some((a, rest)) => format!("{}{}", a.trim_end(), rest.split_once(')').map_or("", |r| r.1)),
            None => base.to_owned(),
        };
        let plain = if plain.starts_with("interval") { "interval" } else { plain.as_str() };
        named_type(plain).map(|t| (t, array))
    }

    /// Is the declared type one that PostgreSQL has itself?
    pub fn is_built_in(&self) -> bool {
        self.decl.is_empty() || self.declared().is_some()
    }

    /// OID in `pg_attribute`.
    pub fn catalog_oid(&self) -> u32 {
        if let Some(UserType::Domain(d)) = &self.user {
            return d.oid;
        }
        self.wire_oid()
    }

    /// The type clients are told.
    pub fn wire_oid(&self) -> u32 {
        match (&self.user, self.rule) {
            (Some(UserType::Enum(e)), _) => return e.oid,
            (Some(UserType::Enums(e)), _) => return array_oid(e.oid),
            (_, Rule::None | Rule::Precision(_) | Rule::Numeric(..)) => {}
            (_, Rule::Varchar(_)) => return 1043,
            (_, Rule::Bpchar(_)) => return 1042,
            (_, Rule::Uuid) => return 2950,
            (_, Rule::Json) => return 114,
            (_, Rule::Jsonb) => return 3802,
            (_, Rule::Interval) => return 1186,
            (_, Rule::Time) => return 1083,
            (_, Rule::TimeTz) => return 1266,
        }
        if self.ty != TypeId::Text && !self.decl.ends_with(']') || self.decl.is_empty() {
            return self.ty.oid();
        }
        match self.declared() {
            Some((t, true)) => t.array,
            Some((t, false)) => t.oid,
            None => self.ty.oid(),
        }
    }

    /// `atttypmod` of `pg_attribute`.
    pub fn typmod(&self) -> i64 {
        match self.rule {
            Rule::Varchar(n) | Rule::Bpchar(n) => n + 4,
            Rule::Numeric(p, s) => (p << 16 | s & 0x7ff) + 4,
            Rule::Precision(n) => n,
            _ => -1,
        }
    }

    pub fn has_default(&self) -> bool {
        self.is_serial || !self.default.is_null() || !self.default_expr.is_empty()
    }

    /// What has to be calculated for a new row if it has no value: the DEFAULT of the column as SQL, or that of its
    /// domain. Empty if there is nothing to calculate.
    pub fn live_default(&self) -> &str {
        match &self.user {
            Some(UserType::Domain(d)) if self.default_expr.is_empty() && self.default.is_null() => &d.default,
            _ => &self.default_expr,
        }
    }

    /// The DEFAULT as SQL, empty if there is none.
    fn default_text(&self) -> String {
        if !self.default_expr.is_empty() {
            return self.default_expr.clone();
        }
        let is_number = matches!(self.ty, TypeId::Numeric | TypeId::Float4 | TypeId::Float8) && self.user.is_none();
        match &self.default {
            Value::Null => String::new(),
            // As PostgreSQL shows a number that was written as one.
            Value::Text(t) if is_number && t.as_str().bytes().all(|b| b.is_ascii_digit() || b == b'.') => {
                t.as_str().to_owned()
            }
            Value::Text(t) => format!("'{}'::{}", t.as_str().replace('\'', "''"), self.type_text()),
            Value::Float(f) => f64_text(*f),
            Value::Bool(b) => b.to_string(),
            other => other.to_text(),
        }
    }
}

/// A condition for every row.
#[derive(Clone, Debug)]
pub struct Check {
    pub id: u32,
    pub name: String,
    pub sql: String,
    /// The rows that were there before have been checked.
    pub valid: bool,
    /// What `sql` means for the columns as they are, and which of them it reads.
    pub expr: Arc<Expr>,
    pub cols: Vec<usize>,
}

/// What happens to rows when the one they refer to goes away or gets another key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Action {
    /// An error, unless another change of the statement or transaction has put things right by its end.
    #[default]
    Nothing,
    /// An error at once.
    Restrict,
    Cascade,
    SetNull,
    SetDefault,
}

impl Action {
    /// As `pg_constraint` and the files of bloodpg have it.
    pub fn letter(self) -> u8 {
        match self {
            Action::Nothing => b'a',
            Action::Restrict => b'r',
            Action::Cascade => b'c',
            Action::SetNull => b'n',
            Action::SetDefault => b'd',
        }
    }

    pub fn of_letter(c: u8) -> Option<Action> {
        use Action::*;
        [Nothing, Restrict, Cascade, SetNull, SetDefault].into_iter().find(|a| a.letter() == c)
    }

    pub fn sql(self) -> &'static str {
        match self {
            Action::Nothing => "NO ACTION",
            Action::Restrict => "RESTRICT",
            Action::Cascade => "CASCADE",
            Action::SetNull => "SET NULL",
            Action::SetDefault => "SET DEFAULT",
        }
    }
}

/// A foreign key: the values of `cols` have to be in a row of another table.
#[derive(Clone, Debug)]
pub struct Foreign {
    pub id: u32,
    pub name: String,
    pub cols: Vec<usize>,
    /// The other table, and the columns there in the order of `cols`.
    pub parent: u32,
    pub to: Vec<usize>,
    pub on_delete: Action,
    pub on_update: Action,
    /// MATCH FULL: all columns are NULL, or none.
    pub full: bool,
    pub deferrable: bool,
    /// Checked at the end of the transaction unless SET CONSTRAINTS says otherwise.
    pub deferred: bool,
    /// The rows that were there before have been checked.
    pub valid: bool,
}

/// Definition of a table.
#[derive(Clone, Debug, Default)]
pub struct TableSchema {
    pub id: u32,
    pub name: String,
    pub cols: Vec<ColDef>,
    /// Integer or text column whose values decide the shard of a row.
    pub pk_col: Option<usize>,
    pub is_temp: bool,
    pub checks: Vec<Check>,
    pub foreign: Vec<Foreign>,
    /// Names inside of the key that divides the rows and of the sequence of the serial column, where they are not the
    /// usual ones: see [`TableSchema::pkey_name`].
    pub pkey: String,
    pub serial: String,
    /// The table of a materialized view that nobody has filled yet. It follows from the view.
    pub unfilled: bool,
    /// Why the table can only be read: a condition, generated column or index cannot be understood any more. That is found
    /// out when the definitions are read.
    pub broken: Option<Arc<str>>,
}

impl TableSchema {
    pub fn new(id: u32, name: impl Into<String>, cols: Vec<ColDef>, pk_col: Option<usize>) -> TableSchema {
        TableSchema { id, name: name.into(), cols, pk_col, ..TableSchema::default() }
    }

    /// Is there something that [`TableSchema::cols`] alone does not say?
    pub fn has_extras(&self) -> bool {
        !self.checks.is_empty()
            || !self.foreign.is_empty()
            || !self.pkey.is_empty()
            || !self.serial.is_empty()
            || self.cols.iter().any(|c| c.identity.is_some() || c.generated.is_some())
    }

    /// The name inside of the key that divides the rows: `<table>_pkey` unless somebody has renamed it or the table.
    pub fn pkey_name(&self) -> String {
        if self.pkey.is_empty() { format!("{}_pkey", self.name) } else { self.pkey.clone() }
    }

    /// The name inside of the sequence of a serial column: `<table>_<column>_seq`, as long as nobody has renamed it, the
    /// table or the column.
    pub fn serial_name(&self, col: usize) -> String {
        let usual = || format!("{}_{}_seq", self.name, self.cols.get(col).map_or("", |c| c.name.as_str()));
        if self.serial.is_empty() { usual() } else { self.serial.clone() }
    }

    /// Position of the serial column.
    pub fn serial_col(&self) -> Option<usize> {
        self.cols.iter().position(|c| c.is_serial)
    }

    /// Change the definition, but not the names of its key and its sequence.
    pub fn keeping_names(&mut self, f: impl FnOnce(&mut TableSchema)) {
        let (key, serial) = (self.pkey_name(), self.serial_col().map(|c| self.serial_name(c)));
        f(self);
        self.set_names(self.pk_col.map(|_| key), serial);
    }

    /// Give the key and the sequence these names inside. Usual ones are not written down.
    pub fn set_names(&mut self, key: Option<String>, serial: Option<String>) {
        (self.pkey, self.serial) = (String::new(), String::new());
        self.pkey = key.filter(|k| *k != self.pkey_name()).unwrap_or_default();
        let usual = self.serial_col().map(|c| self.serial_name(c));
        self.serial = serial.filter(|s| usual.as_ref().is_some_and(|u| u != s)).unwrap_or_default();
    }

    /// The DEFAULT of a column as SQL, empty if there is none.
    pub fn default_text(&self, col: usize) -> String {
        let c = &self.cols[col];
        if c.is_serial {
            let name = crate::define::sql_name(&self.serial_name(col));
            return format!("nextval('{}'::regclass)", name.replace('\'', "''"));
        }
        c.default_text()
    }

    /// Do rows have to meet conditions, or are there columns that follow from others?
    pub fn has_rules(&self) -> bool {
        !self.checks.is_empty() || !self.foreign.is_empty() || self.cols.iter().any(|c| c.generated.is_some())
    }

    /// The schema of a name as it is kept inside, and the name there.
    pub fn split(&self) -> (&str, &str) {
        split_name(&self.name)
    }

    /// Position of a column. The exact name wins over one that differs in case.
    pub fn find_col(&self, name: &str) -> Option<usize> {
        let exact = self.cols.iter().position(|c| c.name == name);
        exact.or_else(|| self.cols.iter().position(|c| c.name.eq_ignore_ascii_case(name)))
    }
}

/// `schema.name` -> schema and name. What has no schema is in `public`.
pub fn split_name(name: &str) -> (&str, &str) {
    name.split_once('.').unwrap_or(("public", name))
}

/// The name of a table or view as the definitions have it: what is in `public` has no schema.
pub fn plain_name(name: &str) -> &str {
    name.strip_prefix("public.").unwrap_or(name)
}

/// The same for showing it, as PostgreSQL does in its messages.
pub fn short_name(name: &str) -> &str {
    split_name(name).1
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexKind {
    BTree,
    Hash,
}

/// Definition of an index.
#[derive(Clone, Debug)]
pub struct IndexSchema {
    pub id: u32,
    pub name: String,
    pub table_id: u32,
    pub table_name: String,
    /// Positions of its columns in the table.
    pub cols: Vec<usize>,
    pub unique: bool,
    pub kind: IndexKind,
    /// PRIMARY KEY that [`TableSchema::pk_col`] cannot hold: several columns, or neither integer nor text.
    pub primary: bool,
    /// WHERE condition of a partial index. The index holds all rows; only those that meet it have to be unique.
    pub pred: String,
    /// Expressions as SQL. Number n stands in `cols` as [`EXPR`] + n.
    pub exprs: Vec<String>,
    /// CREATE UNIQUE INDEX made it, so that it is no constraint.
    pub plain: bool,
    /// The direction of each column as `pg_index.indoption` has it, or nothing if all are in the usual one. It is only
    /// there to be shown: an index is read in both directions.
    pub order: Vec<u8>,
}

/// Bits of [`IndexSchema::order`].
pub const DESC: u8 = 1;
pub const NULLS_FIRST: u8 = 2;

/// The direction of a column of an index as SQL, with a space in front of it.
pub fn direction(order: u8) -> &'static str {
    match (order & DESC != 0, order & NULLS_FIRST != 0) {
        (false, false) => "",
        (false, true) => " NULLS FIRST",
        (true, true) => " DESC",
        (true, false) => " DESC NULLS LAST",
    }
}

/// Stands for a column with the place of the row in its table (`ctid`).
pub const PLACE: usize = usize::MAX;

/// From here on, an entry of [`IndexSchema::cols`] is no column but an expression.
pub const EXPR: usize = 1 << 20;

impl IndexSchema {
    /// Is it there for a UNIQUE or PRIMARY KEY constraint?
    pub fn is_constraint(&self) -> bool {
        self.unique && !self.plain && self.pred.is_empty() && self.exprs.is_empty()
    }

    pub fn col_names(&self, table: &TableSchema) -> Vec<String> {
        self.cols.iter().filter_map(|c| table.cols.get(*c)).map(|c| c.name.clone()).collect()
    }

    /// The column or expression in each place, as SQL.
    pub fn parts(&self, table: &TableSchema) -> Vec<String> {
        let quote = crate::scalar::quote_name;
        let of = |c: &usize| match c.checked_sub(EXPR) {
            Some(e) => self.exprs.get(e).map_or(String::new(), |s| {
                // A function call needs no parentheses of its own.
                let call = s.ends_with(')')
                    && s.split('(')
                        .next()
                        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'));
                if call { s.clone() } else { format!("({s})") }
            }),
            None => table.cols.get(*c).map_or(String::new(), |c| quote(&c.name)),
        };
        self.cols.iter().map(of).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type_table_is_in_the_order_of_the_enum() {
        for (i, t) in TYPES.iter().enumerate() {
            assert_eq!(t.0 as usize, i);
            assert_eq!(TypeId::from_tag(t.0.tag()), Some(t.0));
            assert_eq!(TypeId::from_oid(t.0.oid()), t.0);
        }
    }

    #[test]
    fn declared_types() {
        let col = |decl: &str, ty| {
            let mut c = ColDef::new("c", ty);
            c.set_decl(decl);
            c
        };
        assert_eq!(col("numeric(10, 2)", TypeId::Numeric).rule(), Rule::Numeric(10, 2));
        assert_eq!(col("numeric(10, 2)", TypeId::Numeric).typmod(), 655_366);
        assert_eq!(col("character varying(20)", TypeId::Text).catalog_oid(), 1043);
        assert_eq!(col("character varying", TypeId::Text).rule(), Rule::None);
        assert_eq!(col("character varying", TypeId::Text).wire_oid(), 1043);
        for (decl, oid) in [
            ("uuid", 2950),
            ("uuid[]", 2951),
            ("time(3) without time zone", 1083),
            ("time with time zone", 1266),
            ("interval day to second(3)", 1186),
            ("timestamp with time zone[]", 1185),
            ("numeric(10,2)[]", 1231),
            ("inet", 869),
            ("bit varying(5)", 1562),
            ("bpchar", 1042),
            ("whatever", 25),
        ] {
            assert_eq!(col(decl, TypeId::Text).wire_oid(), oid, "{decl}");
        }
        assert!(SQL_TYPES.is_sorted_by_key(|t| t.oid));
        assert_eq!(
            (array_oid(2950), array_elem_oid(2951), array_elem_oid(25), array_elem_oid(3802)),
            (2951, 2950, 0, 0)
        );
        assert_eq!(col("character varying(5)[]", TypeId::Text).rule(), Rule::None);
        assert_eq!(col("character varying(5)[]", TypeId::Text).wire_oid(), 1015);
        assert_eq!(col("jsonb", TypeId::Text).wire_oid(), 3802);
        assert_eq!(col("", TypeId::Int4).type_text(), "integer");
    }
}
