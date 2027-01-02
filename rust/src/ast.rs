//! Statements and expressions as the parser reads them.

use std::sync::Arc;

use crate::error::Res;
use crate::func::Func;
use crate::keyset::KeySet;
use crate::objects::Counting;
use crate::schema::{Action, ColDef, IndexKind, IsolationLevel, Rule, TypeId};
use crate::value::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Concat,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
    Match,
    MatchNoCase,
    NoMatch,
    NoMatchNoCase,
    /// LIKE and ILIKE, where they are not an [`Expr::Like`].
    Like,
    LikeNoCase,
    NotLike,
    NotLikeNoCase,
}

impl BinOp {
    pub fn is_arithmetic(self) -> bool {
        matches!(self, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod)
    }

    /// The comparison with its sides swapped.
    pub fn flipped(self) -> BinOp {
        match self {
            BinOp::Lt => BinOp::Gt,
            BinOp::Le => BinOp::Ge,
            BinOp::Gt => BinOp::Lt,
            BinOp::Ge => BinOp::Le,
            other => other,
        }
    }
}

/// A function call.
#[derive(Clone, Debug)]
pub struct Call {
    pub func: Func,
    /// The name as written, in lower case.
    pub name: String,
    pub args: Vec<Expr>,
    pub distinct: bool,
    /// `f(*)`
    pub star: bool,
    /// What only aggregates and window functions have.
    pub more: Option<Box<More>>,
}

/// What can stand behind the arguments of a function.
#[derive(Clone, Debug, Default)]
pub struct More {
    /// ORDER BY among the arguments, or that of WITHIN GROUP.
    pub order: Vec<OrderItem>,
    pub within: bool,
    /// FILTER (WHERE ..)
    pub filter: Option<Expr>,
    pub over: Option<Window>,
}

/// OVER (..)
#[derive(Clone, Debug, Default)]
pub struct Window {
    /// A window of the WINDOW clause that this one is, or begins with.
    pub base: Option<String>,
    pub partition: Vec<Expr>,
    pub order: Vec<OrderItem>,
    pub frame: Option<Frame>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    Rows,
    Range,
    Groups,
}

/// Where a frame begins or ends, seen from the current row.
#[derive(Clone, Debug)]
pub enum Bound {
    /// The beginning or the end of the partition.
    Unbounded,
    Before(Box<Expr>),
    Current,
    After(Box<Expr>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exclude {
    Nothing,
    Current,
    Group,
    Ties,
}

#[derive(Clone, Debug)]
pub struct Frame {
    pub unit: Unit,
    pub from: Bound,
    pub to: Bound,
    pub exclude: Exclude,
}

impl More {
    fn each<'a>(&'a self, f: &mut dyn FnMut(&'a Expr)) {
        self.order.iter().for_each(|o| f(&o.expr));
        self.filter.iter().for_each(&mut *f);
        if let Some(w) = &self.over {
            w.partition.iter().for_each(&mut *f);
            w.order.iter().for_each(|o| f(&o.expr));
        }
    }

    fn each_mut(&mut self, f: &mut dyn FnMut(&mut Expr) -> Res<()>) -> Res<()> {
        self.order.iter_mut().try_for_each(|o| f(&mut o.expr))?;
        self.filter.iter_mut().try_for_each(&mut *f)?;
        match &mut self.over {
            Some(w) => {
                w.partition.iter_mut().try_for_each(&mut *f)?;
                w.order.iter_mut().try_for_each(|o| f(&mut o.expr))
            }
            None => Ok(()),
        }
    }
}

impl Call {
    pub fn is_window(&self) -> bool {
        self.more.as_ref().is_some_and(|m| m.over.is_some())
    }

    /// An aggregate that adds up rows of a group, not of a window.
    pub fn is_aggregate(&self) -> bool {
        self.func.is_aggregate() && !self.is_window()
    }
}

/// Membership in a fixed set, such as `x IN (subquery)` after the subquery has run once.
#[derive(Clone, Debug)]
pub struct InSet {
    pub exprs: Vec<Expr>,
    pub set: Arc<KeySet>,
    /// There was a NULL among the values.
    pub has_null: bool,
    pub negated: bool,
    /// True or false even if a value is NULL (EXISTS).
    pub exact: bool,
}

#[derive(Clone, Debug)]
pub struct Case {
    pub operand: Option<Expr>,
    pub whens: Vec<(Expr, Expr)>,
    pub other: Option<Expr>,
}

/// Subqueries are shared and not copied, because expressions are copied often while names are resolved.
#[derive(Clone, Debug)]
pub enum Expr {
    Lit(Value),
    /// `$1` is number 0.
    Param(usize),
    /// The DEFAULT of a column in VALUES or SET.
    Default,
    Col {
        table: Option<String>,
        name: String,
    },
    Star,
    /// A column by its position in the row.
    Slot(usize),
    Bin {
        op: BinOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Neg(Box<Expr>),
    Not(Box<Expr>),
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
    Between {
        parts: Box<[Expr; 3]>,
        negated: bool,
    },
    InList {
        expr: Box<Expr>,
        items: Vec<Expr>,
        negated: bool,
    },
    InSet(Box<InSet>),
    InSubquery {
        expr: Box<Expr>,
        query: Arc<SelectStmt>,
        negated: bool,
    },
    Like {
        expr: Box<Expr>,
        pat: Box<Expr>,
        no_case: bool,
        negated: bool,
    },
    /// `expr op ANY (array)`
    CmpAny {
        op: BinOp,
        expr: Box<Expr>,
        array: Box<Expr>,
    },
    Cast {
        expr: Box<Expr>,
        ty: TypeId,
    },
    /// What a declared type demands beyond its storage type, in an explicit cast.
    Declare {
        expr: Box<Expr>,
        rule: Rule,
    },
    /// A cast to a type that somebody made. Before a statement runs, [`crate::expand`] puts its meaning here.
    Named {
        expr: Box<Expr>,
        decl: String,
    },
    /// A value of such a type.
    User {
        expr: Box<Expr>,
        ty: Arc<crate::schema::UserType>,
    },
    /// `(a, b)` and `ROW(a, b)`
    Row(Vec<Expr>),
    /// A cast to an array type, or just the type of something.
    AsArray {
        expr: Box<Expr>,
        oid: u32,
    },
    Case(Box<Case>),
    Call(Box<Call>),
    Subquery(Arc<SelectStmt>),
    Exists {
        query: Arc<SelectStmt>,
        negated: bool,
    },
}

impl Expr {
    pub fn int(n: i64) -> Expr {
        Expr::Lit(Value::Int(n))
    }

    pub fn bin(op: BinOp, left: Expr, right: Expr) -> Expr {
        Expr::Bin { op, left: Box::new(left), right: Box::new(right) }
    }

    pub fn call(func: Func, name: &str, args: Vec<Expr>) -> Expr {
        Expr::Call(Box::new(Call { func, name: name.to_owned(), args, distinct: false, star: false, more: None }))
    }

    pub fn col(table: Option<String>, name: &str) -> Expr {
        Expr::Col { table, name: name.to_owned() }
    }

    /// The expressions directly below this one. Subqueries are not among them.
    pub fn each_child<'a>(&'a self, f: &mut dyn FnMut(&'a Expr)) {
        match self {
            Expr::Lit(_) | Expr::Param(_) | Expr::Default | Expr::Col { .. } | Expr::Star | Expr::Slot(_) => {}
            Expr::Subquery(_) | Expr::Exists { .. } => {}
            Expr::Bin { left, right, .. } => {
                f(left);
                f(right);
            }
            Expr::Neg(x) | Expr::Not(x) => f(x),
            Expr::IsNull { expr, .. }
            | Expr::InSubquery { expr, .. }
            | Expr::Cast { expr, .. }
            | Expr::Declare { expr, .. }
            | Expr::Named { expr, .. }
            | Expr::User { expr, .. }
            | Expr::AsArray { expr, .. } => f(expr),
            Expr::Row(items) => items.iter().for_each(f),
            Expr::Between { parts, .. } => parts.iter().for_each(f),
            Expr::InList { expr, items, .. } => {
                f(expr);
                items.iter().for_each(f);
            }
            Expr::InSet(s) => s.exprs.iter().for_each(f),
            Expr::Like { expr, pat, .. } => {
                f(expr);
                f(pat);
            }
            Expr::CmpAny { expr, array, .. } => {
                f(expr);
                f(array);
            }
            Expr::Case(c) => {
                c.operand.iter().for_each(&mut *f);
                for (when, then) in &c.whens {
                    f(when);
                    f(then);
                }
                c.other.iter().for_each(f);
            }
            Expr::Call(c) => {
                c.args.iter().for_each(&mut *f);
                c.more.iter().for_each(|m| m.each(f));
            }
        }
    }

    /// The same for changing them.
    pub fn each_child_mut(&mut self, f: &mut dyn FnMut(&mut Expr) -> Res<()>) -> Res<()> {
        match self {
            Expr::Lit(_) | Expr::Param(_) | Expr::Default | Expr::Col { .. } | Expr::Star | Expr::Slot(_) => Ok(()),
            Expr::Subquery(_) | Expr::Exists { .. } => Ok(()),
            Expr::Bin { left, right, .. } => f(left).and_then(|()| f(right)),
            Expr::Neg(x) | Expr::Not(x) => f(x),
            Expr::IsNull { expr, .. }
            | Expr::InSubquery { expr, .. }
            | Expr::Cast { expr, .. }
            | Expr::Declare { expr, .. }
            | Expr::Named { expr, .. }
            | Expr::User { expr, .. }
            | Expr::AsArray { expr, .. } => f(expr),
            Expr::Row(items) => items.iter_mut().try_for_each(f),
            Expr::Between { parts, .. } => parts.iter_mut().try_for_each(f),
            Expr::InList { expr, items, .. } => {
                f(expr)?;
                items.iter_mut().try_for_each(f)
            }
            Expr::InSet(s) => s.exprs.iter_mut().try_for_each(f),
            Expr::Like { expr, pat, .. } => f(expr).and_then(|()| f(pat)),
            Expr::CmpAny { expr, array, .. } => f(expr).and_then(|()| f(array)),
            Expr::Case(c) => {
                c.operand.iter_mut().try_for_each(&mut *f)?;
                for (when, then) in &mut c.whens {
                    f(when)?;
                    f(then)?;
                }
                c.other.iter_mut().try_for_each(f)
            }
            Expr::Call(c) => {
                c.args.iter_mut().try_for_each(&mut *f)?;
                c.more.iter_mut().try_for_each(|m| m.each_mut(f))
            }
        }
    }

    /// Call `f` with this expression and everything below it, except for the inside of subqueries.
    pub fn walk<'a>(&'a self, f: &mut dyn FnMut(&'a Expr)) {
        f(self);
        self.each_child(&mut |x| x.walk(f));
    }

    /// Is there something for which `f` is true, here or below?
    pub fn any(&self, mut f: impl FnMut(&Expr) -> bool) -> bool {
        let mut hit = false;
        self.walk(&mut |x| hit = hit || f(x));
        hit
    }

    /// Replace everything for which `f` has a replacement, from the top down. Replacements are not looked into.
    pub fn replace(&mut self, f: &mut dyn FnMut(&Expr) -> Res<Option<Expr>>) -> Res<()> {
        if let Some(new) = f(self)? {
            *self = new;
            return Ok(());
        }
        self.each_child_mut(&mut |x| x.replace(f))
    }

    /// The same from the leaves up: `f` sees an expression after everything below it was replaced.
    pub fn replace_up(&mut self, f: &mut dyn FnMut(&Expr) -> Res<Option<Expr>>) -> Res<()> {
        self.each_child_mut(&mut |x| x.replace_up(f))?;
        if let Some(new) = f(self)? {
            *self = new;
        }
        Ok(())
    }

    /// Does it call an aggregate function?
    pub fn has_aggregate(&self) -> bool {
        self.any(|x| matches!(x, Expr::Call(c) if c.is_aggregate()))
    }

    pub fn has_window(&self) -> bool {
        self.any(|x| matches!(x, Expr::Call(c) if c.is_window()))
    }
}

#[derive(Clone, Debug)]
pub enum SelectItem {
    Star,
    TableStar(String),
    Expr { expr: Expr, alias: Option<String> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
    Cross,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetOp {
    Union,
    UnionAll,
    Intersect,
    IntersectAll,
    Except,
    ExceptAll,
}

#[derive(Clone, Debug)]
pub enum TableRef {
    Name {
        name: String,
        alias: Option<String>,
    },
    Subquery {
        query: Arc<SelectStmt>,
        alias: String,
    },
    /// `LATERAL (SELECT ..)` runs for every row of the FROM items before it.
    Lateral {
        query: Arc<SelectStmt>,
        alias: String,
    },
    /// `generate_series(..)` of integers
    Series {
        args: Vec<Expr>,
        alias: String,
        col: String,
    },
    /// Functions whose results are rows. Several stand side by side.
    Function(Arc<Functions>),
    /// `VALUES (..), (..)`
    Values {
        rows: Arc<Vec<Vec<Expr>>>,
    },
    /// `(a JOIN b ON ..)`: the tables keep their names.
    Joined(Arc<(TableRef, Vec<Join>)>),
}

/// `f(..) AS alias(names) WITH ORDINALITY`, or `ROWS FROM (f(..), g(..))`.
#[derive(Clone, Debug)]
pub struct Functions {
    pub calls: Vec<Call>,
    pub alias: String,
    /// Names of the columns, with their types if the statement gives them.
    pub cols: Vec<(String, Option<u32>)>,
    pub ordinality: bool,
}

impl TableRef {
    /// The name by which the statement knows it.
    pub fn alias(&self) -> &str {
        match self {
            TableRef::Name { name, alias } => match alias {
                Some(a) => a,
                None => crate::schema::short_name(name),
            },
            TableRef::Joined(_) => "",
            TableRef::Subquery { alias, .. } | TableRef::Lateral { alias, .. } | TableRef::Series { alias, .. } => {
                alias
            }
            TableRef::Function(f) => &f.alias,
            TableRef::Values { .. } => "*VALUES*",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Join {
    pub kind: JoinKind,
    pub right: TableRef,
    pub on: Option<Expr>,
    /// Columns of USING: `*` shows them once.
    pub using: Vec<String>,
    /// USING with all columns that both sides have.
    pub natural: bool,
}

#[derive(Clone, Debug)]
pub struct OrderItem {
    pub expr: Expr,
    pub desc: bool,
    pub nulls_first: Option<bool>,
}

/// What to do about rows that another transaction holds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Wait {
    #[default]
    Block,
    /// An error.
    Nowait,
    /// Leave them out.
    Skip,
}

/// FOR UPDATE, FOR SHARE and their relatives.
#[derive(Clone, Debug, Default)]
pub struct Locking {
    /// Tables by the names that the statement gives them; empty: all.
    pub of: Vec<String>,
    /// Others may take the same lock.
    pub share: bool,
    pub wait: Wait,
}

/// A query of WITH.
#[derive(Clone, Debug)]
pub struct With {
    pub name: String,
    pub query: Arc<SelectStmt>,
    /// INSERT, UPDATE or DELETE instead of a query, with the names of its columns.
    pub write: Option<Arc<Stmt>>,
}

#[derive(Clone, Debug, Default)]
pub struct SelectStmt {
    /// WITH
    pub ctes: Vec<With>,
    pub recursive: bool,
    pub distinct: bool,
    pub distinct_on: Vec<Expr>,
    pub items: Vec<SelectItem>,
    pub from: Option<TableRef>,
    pub joins: Vec<Join>,
    pub filter: Option<Expr>,
    pub group_by: Vec<Expr>,
    /// GROUPING SETS, ROLLUP and CUBE: which of `group_by` each of them groups by.
    pub sets: Vec<Vec<usize>>,
    pub having: Option<Expr>,
    /// WINDOW
    pub windows: Vec<(String, Window)>,
    pub order_by: Vec<OrderItem>,
    pub limit: Option<Expr>,
    pub offset: Option<Expr>,
    /// UNION and the like with the query that follows.
    pub next: Option<(SetOp, Arc<SelectStmt>)>,
    /// FETCH FIRST .. WITH TIES
    pub ties: bool,
    /// FOR UPDATE and FOR SHARE: the rows stay locked until the transaction ends.
    pub locking: Option<Box<Locking>>,
    /// Names for the first columns of the result: `(SELECT ..) q(a, b)`.
    pub names: Vec<String>,
}

#[derive(Clone, Debug)]
pub enum ConflictTarget {
    /// A duplicate in any unique index.
    Any,
    /// Columns or expressions, and the condition of a partial index.
    Parts {
        parts: Vec<Expr>,
        pred: Option<Expr>,
    },
    Constraint(String),
}

#[derive(Clone, Debug)]
pub enum OnConflict {
    Fail,
    Nothing(ConflictTarget),
    Update { target: ConflictTarget, sets: Vec<(String, Expr)>, filter: Option<Expr> },
}

#[derive(Clone, Debug)]
pub enum AlterCol {
    SetSerial,
    /// ADD GENERATED .. AS IDENTITY
    AddIdentity {
        always: bool,
        options: SequenceOptions,
    },
    /// SET GENERATED, RESTART
    SetIdentity {
        always: Option<bool>,
        options: SequenceOptions,
    },
    DropIdentity {
        if_exists: bool,
    },
    DropExpression,
    SetNotNull,
    DropNotNull,
    DropDefault,
    /// A literal.
    SetDefault(Value),
    SetDefaultExpr(String),
    SetType {
        ty: TypeId,
        decl: String,
        /// USING, as SQL; empty for a plain cast.
        using: String,
    },
}

/// PRIMARY KEY or UNIQUE.
#[derive(Clone, Debug, Default)]
pub struct KeyDef {
    /// Empty: the name that PostgreSQL would choose.
    pub name: String,
    pub cols: Vec<String>,
    pub primary: bool,
    /// USING INDEX: the unique index to take over.
    pub index: String,
}

/// What an index is over: a column, or an expression as SQL.
#[derive(Clone, Debug, Default)]
pub struct IndexPart {
    pub name: String,
    pub sql: String,
    /// See [`crate::schema::IndexSchema::order`].
    pub order: u8,
}

/// CHECK
#[derive(Clone, Debug, Default)]
pub struct CheckDef {
    /// Empty: the name that PostgreSQL would choose.
    pub name: String,
    pub sql: String,
    /// The column behind which it stands.
    pub col: String,
    /// NOT VALID: rows that are there already are not checked.
    pub trusted: bool,
}

/// FOREIGN KEY or REFERENCES
#[derive(Clone, Debug, Default)]
pub struct ForeignDef {
    pub name: String,
    pub cols: Vec<String>,
    pub table: String,
    /// Empty: the primary key of the table.
    pub to: Vec<String>,
    pub on_delete: Action,
    pub on_update: Action,
    pub full: bool,
    pub deferrable: bool,
    pub deferred: bool,
    pub trusted: bool,
}

/// A column with everything that its definition says.
#[derive(Clone, Debug)]
pub struct NewColumn {
    pub def: ColDef,
    /// Names of its keys; empty for those that PostgreSQL would choose.
    pub key_name: String,
    pub checks: Vec<CheckDef>,
    pub foreign: Vec<ForeignDef>,
    /// Options of an identity column, and the name of its sequence if it has been given one.
    pub counting: Option<Counting>,
    pub sequence: Option<String>,
    /// GENERATED ALWAYS AS (..) STORED
    pub generated: String,
}

/// What CREATE TABLE .. LIKE takes over beside names, types and NOT NULL.
#[derive(Clone, Copy, Debug, Default)]
pub struct Including {
    pub defaults: bool,
    pub indexes: bool,
    pub constraints: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OnCommit {
    #[default]
    Keep,
    Delete,
    Drop,
}

/// CREATE TABLE
#[derive(Clone, Debug, Default)]
pub struct NewTable {
    pub name: String,
    pub if_not_exists: bool,
    pub is_temp: bool,
    pub cols: Vec<NewColumn>,
    pub keys: Vec<KeyDef>,
    pub checks: Vec<CheckDef>,
    pub foreign: Vec<ForeignDef>,
    /// LIKE: a table, and in front of which column.
    pub like: Vec<(usize, String, Including)>,
    /// CREATE TABLE .. AS: the query, the names of the columns, and if the rows are wanted.
    pub query: Option<(Arc<SelectStmt>, Vec<String>, bool)>,
    pub on_commit: OnCommit,
}

/// What ALTER TABLE does.
#[derive(Clone, Debug)]
pub enum Alter {
    AddColumn {
        col: Box<NewColumn>,
        if_not_exists: bool,
    },
    AddKey(KeyDef),
    AddCheck(CheckDef),
    AddForeign(ForeignDef),
    DropConstraint {
        name: String,
        if_exists: bool,
        cascade: bool,
    },
    Validate(String),
    RenameConstraint {
        old: String,
        new: String,
    },
    DropColumn {
        col: String,
        if_exists: bool,
        cascade: bool,
    },
    RenameColumn {
        old: String,
        new: String,
    },
    Rename(String),
    SetSchema(String),
    Column {
        col: String,
        action: AlterCol,
    },
    /// ENABLE or DISABLE TRIGGER; without a name all of them.
    Triggers {
        name: Option<String>,
        on: bool,
    },
    /// Something that has no meaning here, such as OWNER TO.
    Nothing,
}

impl Alter {
    /// Does it move rows or change what is stored?
    pub fn rebuilds(&self) -> bool {
        match self {
            Alter::AddColumn { .. } | Alter::DropColumn { .. } => true,
            Alter::AddKey(k) => k.primary,
            Alter::DropConstraint { .. } => true,
            Alter::Column { action, .. } => matches!(action, AlterCol::SetType { .. } | AlterCol::AddIdentity { .. }),
            _ => false,
        }
    }
}

/// What COMMENT ON is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum About {
    Table,
    Column,
    Index,
    View,
    Sequence,
    Type,
    Schema,
    Constraint,
    Database,
    Function,
    Trigger,
    Other,
}

/// Kinds of things that DROP removes by their names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Thing {
    Schema,
    Type,
    Domain,
    View,
    MaterializedView,
    Sequence,
}

impl Thing {
    pub fn sql(self) -> &'static str {
        match self {
            Thing::Schema => "SCHEMA",
            Thing::Type => "TYPE",
            Thing::Domain => "DOMAIN",
            Thing::View => "VIEW",
            Thing::MaterializedView => "MATERIALIZED VIEW",
            Thing::Sequence => "SEQUENCE",
        }
    }
}

/// What ALTER FUNCTION does.
#[derive(Clone, Debug)]
pub enum AlterFunction {
    Rename(String),
    Schema(String),
    Options(Box<crate::parser::Options>),
}

/// What ALTER TYPE does.
#[derive(Clone, Debug)]
pub enum AlterType {
    /// A new label, and the one before or behind which it goes.
    Add {
        label: String,
        if_not_exists: bool,
        beside: Option<(String, bool)>,
    },
    RenameValue {
        old: String,
        new: String,
    },
    Rename(String),
    SetSchema(String),
    /// What ALTER DOMAIN does. An empty default is none.
    SetDefault(String),
    SetNotNull(bool),
    AddCheck(CheckDef),
    DropCheck {
        name: String,
        if_exists: bool,
    },
    RenameCheck {
        old: String,
        new: String,
    },
    ValidateCheck(String),
}

/// Options of CREATE SEQUENCE and ALTER SEQUENCE; `None`: as it is.
#[derive(Clone, Debug, Default)]
pub struct SequenceOptions {
    pub step: Option<i64>,
    /// `Some(None)`: NO MINVALUE
    pub min: Option<Option<i64>>,
    pub max: Option<Option<i64>>,
    pub start: Option<i64>,
    /// `Some(None)`: RESTART without a number
    pub restart: Option<Option<i64>>,
    pub cycle: Option<bool>,
    /// The largest number of its type.
    pub largest: Option<i64>,
    /// `Some(None)`: OWNED BY NONE
    pub owner: Option<Option<(String, String)>>,
    /// SEQUENCE NAME: that of an identity column.
    pub name: Option<String>,
}

/// Where the rows of an INSERT come from.
#[derive(Clone, Debug)]
pub enum InsertSource {
    Values(Vec<Vec<Expr>>),
    Query(Box<SelectStmt>),
}

#[derive(Clone, Debug)]
pub struct Insert {
    pub table: String,
    /// The name by which the statement knows the table.
    pub alias: String,
    pub cols: Option<Vec<String>>,
    pub source: InsertSource,
    /// OVERRIDING SYSTEM VALUE
    pub overriding: bool,
    pub on_conflict: OnConflict,
    pub returning: Vec<SelectItem>,
}

/// UPDATE, or DELETE if `sets` is `None`.
#[derive(Clone, Debug)]
pub struct Change {
    pub table: String,
    /// The name by which the statement knows the table.
    pub alias: String,
    pub sets: Option<Vec<(String, Expr)>>,
    /// UPDATE .. FROM and DELETE .. USING
    pub from: Option<TableRef>,
    pub joins: Vec<Join>,
    pub filter: Option<Expr>,
    pub returning: Vec<SelectItem>,
}

/// What the first line of COPY is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Header {
    /// A row like the others.
    #[default]
    Off,
    /// The names of the columns. Nobody looks at them when reading.
    On,
    /// They have to be those of the columns.
    Match,
}

/// How COPY reads and writes. An empty list of columns means all of them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Format {
    pub csv: bool,
    pub delimiter: u8,
    pub null: String,
    pub header: Header,
    pub quote: u8,
    pub escape: u8,
    /// Columns that are quoted whatever is in them.
    pub force_quote: Option<Vec<String>>,
    /// Columns in which the mark for NULL counts also in quotes, and those in which it is a text like any other.
    pub force_null: Option<Vec<String>>,
    pub force_not_null: Option<Vec<String>>,
    /// The mark for the default of a column.
    pub default: Option<String>,
    /// Leave out rows with values that their columns cannot have, and with `verbose` say which.
    pub skip_bad: bool,
    pub verbose: bool,
}

impl Default for Format {
    fn default() -> Format {
        Format {
            csv: false,
            delimiter: b'\t',
            null: "\\N".to_owned(),
            header: Header::Off,
            quote: b'"',
            escape: b'"',
            force_quote: None,
            force_null: None,
            force_not_null: None,
            default: None,
            skip_bad: false,
            verbose: false,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Copy {
    pub table: String,
    pub cols: Option<Vec<String>>,
    /// COPY (SELECT ..)
    pub query: Option<Arc<Stmt>>,
    /// A file of the server instead of the client.
    pub path: Option<String>,
    pub format: Format,
    pub freeze: bool,
    /// Only rows for which this is true.
    pub filter: Option<Expr>,
}

/// Where a cursor goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Way {
    /// So many rows on, or back if negative; `i64::MAX` and `i64::MIN` for all.
    Step(i64),
    /// To this row, counted from the end if negative.
    Absolute(i64),
    Relative(i64),
}

#[derive(Clone, Debug)]
pub enum Stmt {
    Select(Box<SelectStmt>),
    /// WITH in front of a change.
    With {
        ctes: Vec<With>,
        recursive: bool,
        stmt: Box<Stmt>,
    },
    Values(Vec<Vec<Expr>>),
    Insert(Box<Insert>),
    Change(Box<Change>),
    CopyFrom(Copy),
    CopyTo(Copy),
    CreateTable(Box<NewTable>),
    DropTable {
        names: Vec<String>,
        if_exists: bool,
        cascade: bool,
    },
    Truncate {
        names: Vec<String>,
        restart: bool,
        cascade: bool,
    },
    Alter {
        /// The word for it: `TABLE`, `VIEW`, ..
        what: &'static str,
        table: String,
        if_exists: bool,
        actions: Vec<Alter>,
    },
    CreateType {
        name: String,
        labels: Vec<String>,
    },
    AlterType {
        name: String,
        /// The word for it: `TYPE` or `DOMAIN`.
        what: &'static str,
        action: AlterType,
    },
    CreateDomain {
        name: String,
        domain: crate::objects::Domain,
    },
    RenameSchema {
        name: String,
        new: String,
    },
    CreateSchema {
        name: String,
        if_not_exists: bool,
    },
    CreateView {
        name: String,
        replace: bool,
        if_not_exists: bool,
        materialized: bool,
        /// Without it, a materialized view stays empty until REFRESH.
        with_data: bool,
        cols: Vec<String>,
        query: Arc<SelectStmt>,
        sql: String,
    },
    RefreshView {
        name: String,
        with_data: bool,
    },
    CreateSequence {
        name: String,
        if_not_exists: bool,
        options: SequenceOptions,
    },
    AlterSequence {
        name: String,
        if_exists: bool,
        options: SequenceOptions,
        rename: Option<String>,
    },
    Drop {
        thing: Thing,
        names: Vec<String>,
        if_exists: bool,
        cascade: bool,
    },
    Comment {
        about: About,
        name: String,
        /// A column, or the table of a constraint.
        part: String,
        text: Option<String>,
    },
    CreateFunction {
        name: String,
        replace: bool,
        function: Arc<crate::objects::Function>,
    },
    AlterFunction {
        name: String,
        args: Option<Vec<crate::objects::Arg>>,
        action: AlterFunction,
    },
    DropFunction {
        /// `None`: any kind.
        procedure: Option<bool>,
        names: Vec<(String, Option<Vec<crate::objects::Arg>>)>,
        if_exists: bool,
        cascade: bool,
    },
    CreateTrigger {
        table: String,
        function: String,
        replace: bool,
        trigger: Box<crate::objects::Trigger>,
    },
    DropTrigger {
        name: String,
        table: String,
        if_exists: bool,
    },
    RenameTrigger {
        name: String,
        table: String,
        new: String,
    },
    /// A block of PL/pgSQL.
    Do(Arc<crate::plpgsql::Code>),
    /// CALL procedure(..)
    Call(Box<Call>),
    CreateIndex {
        name: String,
        if_not_exists: bool,
        unique: bool,
        table: String,
        parts: Vec<IndexPart>,
        kind: IndexKind,
        pred: String,
    },
    DropIndex {
        names: Vec<String>,
        if_exists: bool,
        cascade: bool,
    },
    RenameIndex {
        name: String,
        new: String,
        if_exists: bool,
    },
    LockTable {
        names: Vec<String>,
        /// Others may not change rows.
        exclusive: bool,
        nowait: bool,
    },
    SetConstraints {
        /// Empty: all.
        names: Vec<String>,
        deferred: bool,
    },
    Prepare {
        name: String,
        types: Vec<u32>,
        stmt: Arc<Stmt>,
    },
    Execute {
        name: String,
        args: Vec<Expr>,
    },
    /// `None`: all.
    Deallocate(Option<String>),
    Declare {
        name: String,
        hold: bool,
        query: Arc<Stmt>,
    },
    Fetch {
        name: String,
        way: Way,
        /// MOVE: the rows are only counted.
        silent: bool,
    },
    Close(Option<String>),
    Listen(String),
    Unlisten(Option<String>),
    Notify {
        channel: String,
        payload: String,
    },
    Begin {
        isolation: Option<IsolationLevel>,
        read_only: Option<bool>,
    },
    /// SET TRANSACTION, or with `session` SET SESSION CHARACTERISTICS AS TRANSACTION.
    SetTransaction {
        isolation: Option<IsolationLevel>,
        read_only: Option<bool>,
        session: bool,
    },
    Commit,
    Rollback,
    Savepoint(String),
    RollbackTo(String),
    Release(String),
    Set {
        name: String,
        value: String,
        local: bool,
    },
    Show(String),
    Reset(String),
    /// Only these tables, if there are any.
    Vacuum(Vec<String>),
    Checkpoint,
    Backup,
    Explain {
        analyze: bool,
        inner: Box<Stmt>,
    },
    Analyze(Vec<String>),
    Discard,
    Shutdown,
    Empty,
    /// Accepted without effect. The client gets a warning, so that nothing disappears silently.
    Ignored {
        tag: String,
        what: String,
    },
    /// Refused, because pretending to support it would change results or lose protection.
    Unsupported {
        what: String,
    },
}

impl Stmt {
    /// Does it change definitions?
    pub fn is_ddl(&self) -> bool {
        matches!(
            self,
            Stmt::CreateTable(_)
                | Stmt::DropTable { .. }
                | Stmt::Truncate { .. }
                | Stmt::Alter { .. }
                | Stmt::CreateType { .. }
                | Stmt::AlterType { .. }
                | Stmt::RenameSchema { .. }
                | Stmt::CreateDomain { .. }
                | Stmt::CreateSchema { .. }
                | Stmt::CreateView { .. }
                | Stmt::RefreshView { .. }
                | Stmt::CreateSequence { .. }
                | Stmt::AlterSequence { .. }
                | Stmt::Drop { .. }
                | Stmt::Comment { .. }
                | Stmt::CreateFunction { .. }
                | Stmt::AlterFunction { .. }
                | Stmt::DropFunction { .. }
                | Stmt::CreateTrigger { .. }
                | Stmt::DropTrigger { .. }
                | Stmt::RenameTrigger { .. }
                | Stmt::CreateIndex { .. }
                | Stmt::DropIndex { .. }
                | Stmt::RenameIndex { .. }
        )
    }
}
