//! SQL text into statements.

mod body;
mod copy;
mod ddl;
mod routine;

pub use body::{parse_body, parse_sql_body};
pub use ddl::largest;
pub use routine::Options;

use std::sync::Arc;

use crate::ast::*;
use crate::error::{PgError, Res, pg_err};
use crate::fail;
use crate::func::Func;
use crate::hash::Set;
use crate::lexer::{Tok, Token, lex, unescape, unescape_c};
use crate::numeric::{Dec, canonical_numeric};
use crate::schema::{ColDef, IndexKind, IsolationLevel, Rule, TypeId};
use crate::shard::is_key_type;
use crate::stack;
use crate::text::Str;
use crate::value::{Value, apply_rule, coerce};

struct Parser<'a> {
    src: &'a [u8],
    tokens: Vec<Token>,
    pos: usize,
    /// Operators on the longest path through what was parsed at this level. Nested calls are limited by the stack
    /// while parsing, but `1+1+1+..` is read in a loop and still becomes a deep tree.
    deep: usize,
    /// SELECT .. INTO: the new table, and if it is a temporary one.
    into: Option<(String, bool)>,
    /// `$1` is the name of a variable: in the body of a function.
    named: bool,
    /// Names whose meaning depends on the search path, if somebody wants to know them, and the WITH queries that hide
    /// some of them at the current place.
    mentions: Option<Vec<Mention>>,
    hidden: Vec<String>,
    /// Parentheses in FROM that turned out to hold joins and no query. Who reads such a place again, because something
    /// around it was tried in another way, must not try both once more: with every level that would take twice as long.
    joins: Set<usize>,
}

/// The words that [`Parser::keyword`] knows.
const SPECIAL: [&str; 43] = [
    "ARRAY",
    "BIGINT",
    "BOOL",
    "BOOLEAN",
    "BYTEA",
    "CASE",
    "CAST",
    "CIDR",
    "DATE",
    "DECIMAL",
    "DEFAULT",
    "EXISTS",
    "EXTRACT",
    "FALSE",
    "FLOAT4",
    "FLOAT8",
    "INET",
    "INT",
    "INT2",
    "INT4",
    "INT8",
    "INTEGER",
    "INTERVAL",
    "JSON",
    "JSONB",
    "MACADDR",
    "NULL",
    "NUMERIC",
    "OVERLAY",
    "POSITION",
    "REAL",
    "ROW",
    "SMALLINT",
    "SUBSTRING",
    "TEXT",
    "TIME",
    "TIMESTAMP",
    "TIMESTAMPTZ",
    "TIMETZ",
    "TRIM",
    "TRUE",
    "UUID",
    "VARCHAR",
];

/// The letters with which they begin, for each length.
const SPECIAL_FIRST: [u32; 16] = {
    let (mut all, mut i) = ([0; 16], 0);
    while i < SPECIAL.len() {
        let w = SPECIAL[i].as_bytes();
        all[w.len()] |= 1 << (w[0] - b'A');
        i += 1;
    }
    all
};

/// Most names of columns and functions are none of these, which this finds out without comparing.
#[inline]
fn may_be_special(word: &[u8]) -> bool {
    let first = word.first().map_or(0, |c| c.to_ascii_uppercase().wrapping_sub(b'A'));
    first < 26 && SPECIAL_FIRST.get(word.len()).is_some_and(|f| f >> first & 1 == 1)
}

/// What a name in a text stands for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Naming {
    Relation,
    Function,
    Type,
    /// A relation in a literal: `nextval('s')` or `'t'::regclass`.
    InLiteral,
}

/// A name in a text whose meaning depends on the search path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mention {
    pub of: Naming,
    /// Without quotes, and with its schema if there is one: `app.t`.
    pub name: String,
    /// A literal without `::regclass` behind it.
    pub bare: bool,
    /// A relation in FROM with another name behind it, so that nothing else in the query uses its own.
    pub aliased: bool,
    from: usize,
    to: usize,
}

/// Longest chain of operators.
const MOST_CHAIN: usize = 4000;

/// Can a type with this name be so long?
fn length(name: &str, mods: &[String]) -> Res<()> {
    match mods.first().map(|n| n.parse::<i64>()) {
        Some(Ok(..1)) => fail!("22023", "length for type {name} must be at least 1"),
        Some(Ok(10_485_761..) | Err(_)) => fail!("22023", "length for type {name} cannot exceed 10485760"),
        _ => Ok(()),
    }
}

/// The statements in `src`.
pub fn parse(src: &[u8]) -> Res<Vec<Stmt>> {
    Parser::new(src)?.statements()
}

/// The text with other names in place of some. `query`: it is a query, and not an expression.
pub fn rename(sql: &str, query: bool, mut f: impl FnMut(&Mention) -> Option<String>) -> String {
    let all = || -> Res<Vec<Mention>> {
        let mut p = Parser::new(sql.as_bytes())?;
        p.mentions = Some(Vec::new());
        if query {
            p.statements().map(drop)?
        } else {
            p.expr().map(drop)?
        }
        Ok(p.mentions.unwrap_or_default())
    };
    let Ok(mut all) = all() else { return sql.to_owned() };
    all.sort_by_key(|m| m.from);
    let (mut out, mut from) = (String::with_capacity(sql.len() + 16), 0);
    for m in all {
        // A place that was read twice counts once.
        if m.from < from {
            continue;
        }
        if let Some(new) = f(&m) {
            out.push_str(&sql[from..m.from]);
            out.push_str(&new);
            from = m.to;
        }
    }
    out.push_str(&sql[from..]);
    out
}

impl<'a> Parser<'a> {
    fn new(src: &'a [u8]) -> Res<Parser<'a>> {
        Ok(Parser {
            src,
            tokens: lex(src)?,
            pos: 0,
            deep: 0,
            into: None,
            named: false,
            mentions: None,
            hidden: Vec::new(),
            joins: Set::default(),
        })
    }

    /// Remember the name that begins with token `from` and ends in front of token `to`.
    fn mention(&mut self, of: Naming, from: usize, to: usize, name: &str) {
        let Some(all) = &mut self.mentions else { return };
        if of == Naming::Relation && self.hidden.iter().any(|h| h == name) {
            return;
        }
        let (a, b) = (self.tokens[from], self.tokens[to.max(1) - 1]);
        let before = match a.kind {
            Tok::EscStr => 2,
            Tok::Str | Tok::QuotedIdent => 1,
            _ => 0,
        };
        let behind = usize::from(matches!(b.kind, Tok::Str | Tok::EscStr | Tok::QuotedIdent));
        let (from, to) = (a.start - before, b.end + behind);
        all.push(Mention { of, name: name.to_owned(), bare: false, aliased: false, from, to });
    }

    /// The same for a literal that is the token `at`.
    fn mention_in(&mut self, at: usize, e: &Expr) {
        if self.mentions.is_some()
            && let Expr::Lit(Value::Text(name)) = e
            && matches!(self.tokens[at].kind, Tok::Str | Tok::EscStr)
        {
            let name = crate::catalog::inside_name(name.as_str());
            self.mention(Naming::InLiteral, at, at + 1, &name);
        }
    }

    fn statements(&mut self) -> Res<Vec<Stmt>> {
        let p = self;
        let mut out = Vec::new();
        while !p.at(Tok::Eof) {
            if p.eat(Tok::Semi) {
                continue;
            }
            out.push(p.statement()?);
            if !p.at(Tok::Eof) && !p.eat(Tok::Semi) {
                return Err(p.unexpected());
            }
        }
        Ok(out)
    }
}

/// An expression that stands alone, such as the DEFAULT of a column.
pub fn parse_expr(text: &str) -> Res<Expr> {
    let mut p = Parser::new(text.as_bytes())?;
    let e = p.expr()?;
    if p.at(Tok::Eof) { Ok(e) } else { Err(p.unexpected()) }
}

/// A query that stands alone, such as that of a view.
pub fn parse_query(text: &str) -> Res<SelectStmt> {
    match parse(text.as_bytes())?.pop() {
        Some(Stmt::Select(q)) => Ok(*q),
        Some(Stmt::Values(rows)) => {
            let from = Some(TableRef::Values { rows: Arc::new(rows) });
            Ok(SelectStmt { items: vec![SelectItem::Star], from, ..SelectStmt::default() })
        }
        _ => Err(pg_err("42601", "a query was expected")),
    }
}

/// A type as SQL names it: how it is stored, its declaration, and whether it is not built in.
pub fn parse_type(text: &str) -> Res<(TypeId, String, bool)> {
    let mut p = Parser::new(text.as_bytes())?;
    let t = p.type_name()?;
    if p.at(Tok::Eof) { Ok((t.ty, t.decl, t.named)) } else { Err(p.unexpected()) }
}

/// A cast to a built-in type.
pub fn cast_to(e: Expr, ty: TypeId, decl: &str) -> Expr {
    cast(e, &SqlType { ty, serial: false, decl: decl.to_owned(), named: false })
}

/// Is there a literal in a text that `f` is looking for?
pub fn has_literal(sql: &str, f: impl Fn(&str) -> bool) -> bool {
    let text = |t: &Token| f(&sql[t.start..t.end].replace("''", "'"));
    lex(sql.as_bytes()).is_ok_and(|all| all.iter().any(|t| matches!(t.kind, Tok::Str | Tok::EscStr) && text(t)))
}

/// The same SQL with another name for a column. Functions, types and parts of other names stay.
pub fn rename_in(sql: &str, old: &str, new: &str) -> String {
    let src = sql.as_bytes();
    let Ok(tokens) = lex(src) else { return sql.to_owned() };
    let (mut out, mut from) = (String::with_capacity(sql.len() + 8), 0);
    for (i, t) in tokens.iter().enumerate() {
        let hit = match t.kind {
            Tok::Ident => src[t.start..t.end].eq_ignore_ascii_case(old.as_bytes()) && old.to_ascii_lowercase() == old,
            Tok::QuotedIdent => sql[t.start..t.end].replace("\"\"", "\"") == old,
            _ => false,
        };
        let before = i.checked_sub(1).map(|i| tokens[i].kind);
        let behind = tokens.get(i + 1).map(|t| t.kind);
        if !hit || before == Some(Tok::ColonColon) || matches!(behind, Some(Tok::LParen | Tok::Dot)) {
            continue;
        }
        let quoted = usize::from(t.kind == Tok::QuotedIdent);
        out.push_str(&sql[from..t.start - quoted]);
        out.push_str(&crate::scalar::quote_name(new));
        from = t.end + quoted;
    }
    out.push_str(&sql[from..]);
    out
}

/// The query with `*` replaced by the columns that it stands for now, so that later ones do not join them. `cols` gets
/// the number of the query in a set operation and the table in front of the star.
pub fn expand_stars(sql: &str, mut cols: impl FnMut(usize, Option<&str>) -> Vec<String>) -> String {
    let src = sql.as_bytes();
    let Ok(tokens) = lex(src) else { return sql.to_owned() };
    let (mut out, mut from, mut depth, mut items) = (String::with_capacity(sql.len()), 0, 0, false);
    let mut query = 0;
    let word = |t: &Token, w: &str| t.kind == Tok::Ident && src[t.start..t.end].eq_ignore_ascii_case(w.as_bytes());
    for (i, t) in tokens.iter().enumerate() {
        match t.kind {
            Tok::LParen => depth += 1,
            Tok::RParen => depth -= 1,
            Tok::Ident if depth == 0 && word(t, "select") => {
                items = true;
                query += 1;
            }
            Tok::Ident if depth == 0 && word(t, "from") => items = false,
            Tok::Star if depth == 0 && items => {
                let Some(before) = i.checked_sub(1).map(|i| &tokens[i]) else { continue };
                let (start, list) = if before.kind == Tok::Dot && i >= 2 {
                    let name = &tokens[i - 2];
                    let quoted = usize::from(name.kind == Tok::QuotedIdent);
                    let raw = &sql[name.start..name.end];
                    let plain = if quoted == 1 { raw.replace("\"\"", "\"") } else { raw.to_ascii_lowercase() };
                    (name.start - quoted, cols(query - 1, Some(&plain)))
                } else if before.kind == Tok::Comma || ["select", "distinct", "all"].iter().any(|w| word(before, w)) {
                    (t.start, cols(query - 1, None))
                } else {
                    continue;
                };
                out.push_str(&sql[from..start]);
                out.push_str(&list.join(", "));
                from = t.end;
            }
            _ => {}
        }
    }
    out.push_str(&sql[from..]);
    out
}

/// The sequence in `nextval('name'::regclass)`.
pub fn sequence_in_default(e: &Expr) -> Option<String> {
    let Expr::Call(c) = e else { return None };
    let arg = c.args.first().filter(|_| c.func == Func::Nextval)?;
    let Some(Value::Text(s)) = (match arg {
        Expr::Call(r) if r.func == Func::Regclass => r.args.first().and_then(constant),
        a => constant(a),
    }) else {
        return None;
    };
    Some(crate::catalog::inside_name(s.as_str()))
}

/// Number of parameters that a statement has: the highest `$n` in it.
pub fn count_params(src: &[u8]) -> Res<usize> {
    if !src.contains(&b'$') {
        return Ok(0);
    }
    Ok(lex(src)?.iter().filter(|t| t.kind == Tok::Param).map(|t| t.num as usize).max().unwrap_or(0))
}

/// A type as SQL names it.
struct SqlType {
    ty: TypeId,
    serial: bool,
    /// The declared type if it says more than `ty`.
    decl: String,
    /// It is not built in.
    named: bool,
}

/// Something that only makes sense beside a comparison.
enum Operand {
    Plain(Expr),
    /// `ANY (..)` and `ALL (..)`
    Any(Expr),
    All(Expr),
}

/// Operators that go on with a comparison.
fn comparison(t: Tok) -> Option<BinOp> {
    Some(match t {
        Tok::Eq => BinOp::Eq,
        Tok::Ne => BinOp::Ne,
        Tok::Lt => BinOp::Lt,
        Tok::Le => BinOp::Le,
        Tok::Gt => BinOp::Gt,
        Tok::Ge => BinOp::Ge,
        Tok::Tilde => BinOp::Match,
        Tok::TildeStar => BinOp::MatchNoCase,
        Tok::NotTilde => BinOp::NoMatch,
        Tok::NotTildeStar => BinOp::NoMatchNoCase,
        Tok::Like => BinOp::Like,
        Tok::LikeStar => BinOp::LikeNoCase,
        Tok::NotLike => BinOp::NotLike,
        Tok::NotLikeStar => BinOp::NotLikeNoCase,
        _ => return None,
    })
}

/// A chain of AND or OR as a balanced tree: thousands of conditions, as some clients write them, stay flat. The order
/// in which they are looked at stays the same.
pub fn balanced(op: BinOp, mut items: Vec<Expr>) -> Expr {
    if items.len() <= 1 {
        return items.pop().unwrap_or(Expr::Lit(Value::Bool(op == BinOp::And)));
    }
    let right = items.split_off(items.len() / 2);
    Expr::bin(op, balanced(op, items), balanced(op, right))
}

fn negate_if(negated: bool, e: Expr) -> Expr {
    if negated { Expr::Not(Box::new(e)) } else { e }
}

/// `IS TRUE` and its relatives never give NULL.
fn or_false(e: Expr) -> Expr {
    Expr::call(Func::Coalesce, "coalesce", vec![e, Expr::Lit(Value::Bool(false))])
}

/// The comparison that is true where `op` is false.
fn opposite(op: BinOp) -> BinOp {
    match op {
        BinOp::Eq => BinOp::Ne,
        BinOp::Ne => BinOp::Eq,
        BinOp::Lt => BinOp::Ge,
        BinOp::Ge => BinOp::Lt,
        BinOp::Gt => BinOp::Le,
        BinOp::Le => BinOp::Gt,
        BinOp::Match => BinOp::NoMatch,
        BinOp::NoMatch => BinOp::Match,
        BinOp::MatchNoCase => BinOp::NoMatchNoCase,
        BinOp::NoMatchNoCase => BinOp::MatchNoCase,
        BinOp::Like => BinOp::NotLike,
        BinOp::NotLike => BinOp::Like,
        BinOp::LikeNoCase => BinOp::NotLikeNoCase,
        BinOp::NotLikeNoCase => BinOp::LikeNoCase,
        other => other,
    }
}

/// Rows are compared value by value, from the first one on.
fn compare_rows(op: BinOp, left: &[Expr], right: &[Expr]) -> Res<Expr> {
    if left.len() != right.len() || left.is_empty() {
        fail!("42601", "unequal number of entries in row expressions");
    }
    let each = |op| left.iter().zip(right).map(|(l, r)| Expr::bin(op, l.clone(), r.clone())).collect::<Vec<_>>();
    match op {
        BinOp::Eq => return Ok(balanced(BinOp::And, each(BinOp::Eq))),
        BinOp::Ne => return Ok(balanced(BinOp::Or, each(BinOp::Ne))),
        BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {}
        _ => fail!("0A000", "rows can only be compared with =, <>, <, <=, > and >="),
    }
    // a < c OR (a = c AND (b < d OR ..)); only the last pair may be equal.
    let strict = if matches!(op, BinOp::Lt | BinOp::Le) { BinOp::Lt } else { BinOp::Gt };
    let mut pairs = left.iter().zip(right).rev();
    let Some((l, r)) = pairs.next() else { return Ok(Expr::Lit(Value::Null)) };
    let last = Expr::bin(op, l.clone(), r.clone());
    Ok(pairs.fold(last, |rest, (l, r)| {
        let same = Expr::bin(BinOp::And, Expr::bin(BinOp::Eq, l.clone(), r.clone()), rest);
        Expr::bin(BinOp::Or, Expr::bin(strict, l.clone(), r.clone()), same)
    }))
}

fn compare(op: BinOp, left: Expr, right: Operand) -> Res<Expr> {
    // The values of a query with one column, as an array.
    let array = |q| Expr::call(Func::ArraySubquery, "array", vec![Expr::Subquery(q)]);
    let any = |op, left, array| Expr::CmpAny { op, expr: Box::new(left), array: Box::new(array) };
    Ok(match (left, right) {
        (Expr::Row(l), Operand::Plain(Expr::Row(r))) => compare_rows(op, &l, &r)?,
        (Expr::Row(l), Operand::Plain(Expr::Subquery(query))) if op == BinOp::Eq => {
            Expr::InSubquery { expr: Box::new(Expr::Row(l)), query, negated: false }
        }
        (left, Operand::Plain(right)) => match op {
            BinOp::Like | BinOp::LikeNoCase | BinOp::NotLike | BinOp::NotLikeNoCase => Expr::Like {
                expr: Box::new(left),
                pat: Box::new(right),
                no_case: matches!(op, BinOp::LikeNoCase | BinOp::NotLikeNoCase),
                negated: matches!(op, BinOp::NotLike | BinOp::NotLikeNoCase),
            },
            _ => Expr::bin(op, left, right),
        },
        // `= ANY` is IN, and `<> ALL` is NOT IN.
        (left, Operand::Any(Expr::Subquery(query))) if op == BinOp::Eq => {
            Expr::InSubquery { expr: Box::new(left), query, negated: false }
        }
        (left, Operand::All(Expr::Subquery(query))) if op == BinOp::Ne => {
            Expr::InSubquery { expr: Box::new(left), query, negated: true }
        }
        (left, Operand::Any(Expr::Subquery(q))) => any(op, left, array(q)),
        (left, Operand::All(Expr::Subquery(q))) => negate_if(true, any(opposite(op), left, array(q))),
        (left, Operand::Any(array)) => any(op, left, array),
        (left, Operand::All(array)) => negate_if(true, any(opposite(op), left, array)),
    })
}

/// `expr::type` with its length and precision, as in `'1.005'::numeric(4,2)`.
fn cast(e: Expr, t: &SqlType) -> Expr {
    if t.named {
        return Expr::Named { expr: Box::new(e), decl: t.decl.clone() };
    }
    let mut c = ColDef::new("", t.ty);
    c.set_decl(&t.decl);
    let base = Expr::Cast { expr: Box::new(e), ty: t.ty };
    if c.rule() != Rule::None {
        return Expr::Declare { expr: Box::new(base), rule: c.rule() };
    }
    // Arrays, `varchar`, `inet` and the like: only the type tells them from a text.
    let oid = c.wire_oid();
    if oid == t.ty.oid() { base } else { Expr::AsArray { expr: Box::new(base), oid } }
}

/// The value of a literal behind casts and signs, such as `'0'::numeric(10,2)`.
fn constant(e: &Expr) -> Option<Value> {
    match e {
        Expr::Lit(v) => Some(v.clone()),
        Expr::Cast { expr, ty } => coerce(constant(expr)?, *ty).ok(),
        Expr::Declare { expr, rule } => apply_rule(constant(expr)?, *rule, true).ok(),
        Expr::AsArray { expr, .. } => constant(expr),
        // The type of the column says the same.
        Expr::Named { expr, .. } => constant(expr),
        _ => None,
    }
}

/// Enter a DEFAULT: literals by their value, and everything else as SQL.
fn set_default(col: &mut ColDef, e: &Expr, text: String) {
    match constant(e) {
        Some(v @ (Value::Null | Value::Int(_) | Value::Float(_) | Value::Bool(_))) => col.default = v,
        Some(Value::Interval(iv)) => col.default = Value::text(iv.to_text()),
        Some(v) => col.default = Value::Text(v.to_str()),
        None => col.default_expr = text,
    }
}

/// Words that cannot be a name without AS in front of them.
const NO_ALIAS: &[&str] = &[
    "WITH",
    "FROM",
    "WHERE",
    "GROUP",
    "HAVING",
    "ORDER",
    "LIMIT",
    "OFFSET",
    "JOIN",
    "INNER",
    "LEFT",
    "RIGHT",
    "CROSS",
    "FULL",
    "INTERSECT",
    "EXCEPT",
    "ON",
    "UNION",
    "INTO",
    "SET",
    "VALUES",
    "RETURNING",
    "FETCH",
    "FOR",
    "COLLATE",
    "OPERATOR",
    "USING",
    "NATURAL",
    "WINDOW",
    "TABLESAMPLE",
];

impl Parser<'_> {
    // ---- tokens

    /// The token `n` behind the current one.
    #[inline]
    fn peek(&self, n: usize) -> Token {
        let last = self.tokens.len() - 1;
        self.tokens[(self.pos + n).min(last)]
    }

    #[inline]
    fn at(&self, kind: Tok) -> bool {
        self.peek(0).kind == kind
    }

    fn eat(&mut self, kind: Tok) -> bool {
        let hit = self.at(kind);
        self.pos += usize::from(hit);
        hit
    }

    fn expect(&mut self, kind: Tok) -> Res<()> {
        if self.eat(kind) { Ok(()) } else { Err(self.unexpected()) }
    }

    fn unexpected(&self) -> PgError {
        let t = self.peek(0);
        // Characters, not bytes.
        let at = self.src[..t.start].iter().filter(|b| *b & 0xc0 != 0x80).count() + 1;
        if t.kind == Tok::Eof {
            return pg_err("42601", "syntax error at end of input").at(at);
        }
        let near = String::from_utf8_lossy(&self.src[t.start..t.end]);
        pg_err("42601", format!("syntax error at or near \"{near}\"")).at(at)
    }

    #[inline]
    fn is_word(&self, n: usize, word: &str) -> bool {
        let t = self.peek(n);
        t.kind == Tok::Ident && self.src[t.start..t.end].eq_ignore_ascii_case(word.as_bytes())
    }

    /// Is the token at a position this word?
    fn is_word_at(&self, at: usize, word: &str) -> bool {
        let t = &self.tokens[at];
        t.kind == Tok::Ident && self.src[t.start..t.end].eq_ignore_ascii_case(word.as_bytes())
    }

    #[inline]
    fn at_word(&self, word: &str) -> bool {
        self.is_word(0, word)
    }

    /// The first of these words that is here.
    fn at_any<'w>(&self, words: &[&'w str]) -> Option<&'w str> {
        words.iter().find(|w| self.at_word(w)).copied()
    }

    fn eat_word(&mut self, word: &str) -> bool {
        let hit = self.at_word(word);
        self.pos += usize::from(hit);
        hit
    }

    /// Skip one of these words if it is here.
    fn skip_any(&mut self, words: &[&str]) -> bool {
        words.iter().any(|w| self.eat_word(w))
    }

    fn expect_word(&mut self, word: &str) -> Res<()> {
        if self.eat_word(word) { Ok(()) } else { Err(self.unexpected()) }
    }

    /// Several words in a row.
    fn expect_words(&mut self, words: &[&str]) -> Res<()> {
        words.iter().try_for_each(|w| self.expect_word(w))
    }

    fn at_end(&self) -> bool {
        self.at(Tok::Semi) || self.at(Tok::Eof)
    }

    fn at_text(&self) -> bool {
        self.at(Tok::Str) || self.at(Tok::EscStr)
    }

    fn raw(&self, t: Token) -> Res<&str> {
        std::str::from_utf8(&self.src[t.start..t.end]).map_err(|_| pg_err("22021", "invalid UTF-8 in SQL token"))
    }

    fn text(&mut self) -> Res<Str> {
        let t = self.peek(0);
        let raw = &self.src[t.start..t.end];
        let s = match t.kind {
            Tok::EscStr => unescape_c(raw)?,
            // Between dollar signs everything is as it is written.
            Tok::Str if t.num < 0 => Str::from(self.raw(t)?),
            Tok::Str => unescape(raw)?,
            _ => return Err(self.unexpected()),
        };
        self.pos += 1;
        Ok(s)
    }

    fn skip_statement(&mut self) {
        while !self.at_end() {
            self.pos += 1;
        }
    }

    /// Skip something in parentheses.
    fn skip_parens(&mut self) -> Res<()> {
        self.expect(Tok::LParen)?;
        let mut depth = 1;
        while depth > 0 {
            depth += match self.peek(0).kind {
                Tok::Eof => return Err(self.unexpected()),
                Tok::LParen => 1,
                Tok::RParen => -1,
                _ => 0,
            };
            self.pos += 1;
        }
        Ok(())
    }

    /// The text from the token at `from` to the current one.
    fn source_since(&self, from: usize) -> String {
        let quoted = |t: &Token| matches!(t.kind, Tok::Str | Tok::QuotedIdent | Tok::EscStr);
        let lo = match from.checked_sub(1).map(|i| &self.tokens[i]) {
            Some(t) => t.end + usize::from(quoted(t)),
            None => 0,
        };
        let t = self.peek(0);
        let hi = t.start - usize::from(quoted(&t)) - usize::from(t.kind == Tok::EscStr);
        String::from_utf8_lossy(&self.src[lo..hi]).trim().to_owned()
    }

    /// The same for a condition or another expression, without parentheses around all of it.
    fn bare_since(&self, mut from: usize) -> String {
        let mut to = self.pos;
        while to > from + 2 && self.tokens[from].kind == Tok::LParen && self.tokens[to - 1].kind == Tok::RParen {
            let mut open = 0;
            let closes = self.tokens[from..to].iter().position(|t| {
                match t.kind {
                    Tok::LParen => open += 1,
                    Tok::RParen => open -= 1,
                    _ => {}
                }
                open == 0
            });
            if closes != Some(to - from - 1) {
                break;
            }
            (from, to) = (from + 1, to - 1);
        }
        let quoted = |t: &Token| match t.kind {
            Tok::EscStr => 2,
            Tok::Str | Tok::QuotedIdent => 1,
            _ => 0,
        };
        let (a, b) = (&self.tokens[from], &self.tokens[to.max(1) - 1]);
        let (lo, hi) = (a.start - quoted(a), b.end + quoted(b).min(1));
        String::from_utf8_lossy(&self.src[lo..hi.max(lo)]).trim().to_owned()
    }

    fn name(&mut self) -> Res<String> {
        let t = self.peek(0);
        let s = match t.kind {
            Tok::Ident => self.raw(t)?.to_ascii_lowercase(),
            Tok::QuotedIdent => self.raw(t)?.replace("\"\"", "\""),
            _ => return Err(self.unexpected()),
        };
        self.pos += 1;
        Ok(s)
    }

    /// A name that may have a schema in front of it. `public` is left out.
    fn table_name(&mut self) -> Res<String> {
        let mut first = self.name()?;
        if !self.eat(Tok::Dot) {
            return Ok(first);
        }
        let mut second = self.name()?;
        // `database.schema.table`
        if self.eat(Tok::Dot) {
            (first, second) = (second, self.name()?);
        }
        Ok(format!("{first}.{second}"))
    }

    /// One or more things with commas between them.
    fn list<T>(&mut self, mut one: impl FnMut(&mut Self) -> Res<T>) -> Res<Vec<T>> {
        let mut out = vec![one(self)?];
        while self.eat(Tok::Comma) {
            out.push(one(self)?);
        }
        Ok(out)
    }

    /// The same in parentheses, and possibly empty.
    fn in_parens<T>(&mut self, one: impl FnMut(&mut Self) -> Res<T>) -> Res<Vec<T>> {
        self.expect(Tok::LParen)?;
        if self.eat(Tok::RParen) {
            return Ok(Vec::new());
        }
        let out = self.list(one)?;
        self.expect(Tok::RParen)?;
        Ok(out)
    }

    fn if_exists(&mut self) -> Res<bool> {
        let hit = self.eat_word("IF");
        if hit {
            self.expect_word("EXISTS")?;
        }
        Ok(hit)
    }

    fn if_not_exists(&mut self) -> Res<bool> {
        let hit = self.eat_word("IF");
        if hit {
            self.expect_words(&["NOT", "EXISTS"])?;
        }
        Ok(hit)
    }

    // ---- statements

    fn statement(&mut self) -> Res<Stmt> {
        stack::check()?;
        let t = self.peek(0);
        if t.kind == Tok::LParen {
            return Ok(Stmt::Select(Box::new(self.select()?)));
        }
        if t.kind != Tok::Ident {
            return Err(self.unexpected());
        }
        let word = self.raw(t)?.to_ascii_uppercase();
        if word == "WITH" {
            return self.with_statement();
        }
        if matches!(word.as_str(), "SELECT" | "TABLE") {
            let q = self.select()?;
            return Ok(match self.into.take() {
                Some((name, is_temp)) => {
                    let query = Some((Arc::new(q), Vec::new(), true));
                    Stmt::CreateTable(Box::new(NewTable { name, is_temp, query, ..NewTable::default() }))
                }
                None => Stmt::Select(Box::new(q)),
            });
        }
        self.pos += 1;
        Ok(match word.as_str() {
            "VALUES" => {
                let rows = self.list(|p| p.in_parens(Self::expr))?;
                if !self.at_end() && !self.at(Tok::RParen) {
                    // It goes on like a query.
                    self.pos = self.tokens.iter().position(|x| x.start == t.start).unwrap_or(0);
                    return Ok(Stmt::Select(Box::new(self.select()?)));
                }
                Stmt::Values(rows)
            }
            "INSERT" => self.insert()?,
            "UPDATE" => self.update()?,
            "DELETE" => self.delete()?,
            "CREATE" => self.create()?,
            "DROP" => self.drop()?,
            "TRUNCATE" => {
                self.eat_word("TABLE");
                self.eat_word("ONLY");
                let names = self.list(Self::table_name)?;
                let restart = self.eat_word("RESTART");
                self.eat_word("CONTINUE");
                self.eat_word("IDENTITY");
                let cascade = self.eat_word("CASCADE");
                self.eat_word("RESTRICT");
                Stmt::Truncate { names, restart, cascade }
            }
            "ALTER" => self.alter()?,
            "COPY" => self.copy()?,
            "BEGIN" | "START" => {
                self.skip_any(&["TRANSACTION", "WORK"]);
                let (isolation, read_only) = self.transaction_modes()?;
                Stmt::Begin { isolation, read_only }
            }
            "COMMIT" | "END" => {
                self.skip_any(&["TRANSACTION", "WORK"]);
                Stmt::Commit
            }
            "ROLLBACK" | "ABORT" => {
                self.skip_any(&["TRANSACTION", "WORK"]);
                if self.eat_word("TO") {
                    self.eat_word("SAVEPOINT");
                    Stmt::RollbackTo(self.name()?)
                } else {
                    Stmt::Rollback
                }
            }
            "SAVEPOINT" => Stmt::Savepoint(self.name()?),
            "RELEASE" => {
                self.eat_word("SAVEPOINT");
                Stmt::Release(self.name()?)
            }
            "SET" => self.set()?,
            "SHOW" => Stmt::Show(self.setting_name()?),
            "RESET" => Stmt::Reset(self.setting_name()?),
            "VACUUM" => {
                if self.at(Tok::LParen) {
                    self.skip_parens()?;
                }
                while self.skip_any(&["ANALYZE", "FULL", "VERBOSE", "FREEZE"]) {}
                Stmt::Vacuum(self.tables_to_look_at()?)
            }
            "CHECKPOINT" => Stmt::Checkpoint,
            "ANALYZE" | "ANALYSE" => {
                if self.at(Tok::LParen) {
                    self.skip_parens()?;
                }
                self.eat_word("VERBOSE");
                Stmt::Analyze(self.tables_to_look_at()?)
            }
            "DISCARD" => {
                self.skip_statement();
                Stmt::Discard
            }
            "SHUTDOWN" => Stmt::Shutdown,
            "BACKUP" => Stmt::Backup,
            "EXPLAIN" => self.explain()?,
            "COMMENT" => self.comment()?,
            "LOCK" => self.lock_table()?,
            "PREPARE" => self.prepare()?,
            "EXECUTE" => {
                let name = self.name()?;
                let args = if self.at(Tok::LParen) { self.in_parens(Self::expr)? } else { Vec::new() };
                Stmt::Execute { name, args }
            }
            "DEALLOCATE" => {
                self.eat_word("PREPARE");
                Stmt::Deallocate(if self.eat_word("ALL") { None } else { Some(self.name()?) })
            }
            "DECLARE" => self.declare()?,
            "FETCH" | "MOVE" => self.fetch(word == "MOVE")?,
            "CLOSE" => Stmt::Close(if self.eat_word("ALL") { None } else { Some(self.name()?) }),
            "LISTEN" => Stmt::Listen(self.name()?),
            "UNLISTEN" => Stmt::Unlisten(if self.eat(Tok::Star) { None } else { Some(self.name()?) }),
            "NOTIFY" => {
                let channel = self.name()?;
                let payload = if self.eat(Tok::Comma) { self.text()?.as_str().to_owned() } else { String::new() };
                Stmt::Notify { channel, payload }
            }
            "REFRESH" => {
                self.expect_words(&["MATERIALIZED", "VIEW"])?;
                self.eat_word("CONCURRENTLY");
                let name = self.table_name()?;
                let mut with_data = true;
                if self.eat_word("WITH") {
                    with_data = !self.eat_word("NO");
                    self.expect_word("DATA")?;
                }
                Stmt::RefreshView { name, with_data }
            }
            // These would lose protection, messages or results if they did nothing.
            "CALL" => self.call_procedure()?,
            "DO" => self.do_block()?,
            "MERGE" => {
                self.skip_statement();
                Stmt::Unsupported { what: word }
            }
            "GRANT" | "REVOKE" | "SECURITY" => {
                self.skip_statement();
                Stmt::Ignored { tag: word.clone(), what: word }
            }
            // Indexes are always in order, and the order of rows does not matter.
            "REINDEX" | "CLUSTER" => {
                self.skip_statement();
                Stmt::Ignored { tag: word, what: String::new() }
            }
            _ => {
                self.pos -= 1;
                return Err(self.unexpected());
            }
        })
    }

    /// `a, b (x, y)` or nothing, as VACUUM and ANALYZE have it.
    fn tables_to_look_at(&mut self) -> Res<Vec<String>> {
        if self.at_end() {
            return Ok(Vec::new());
        }
        self.list(|p| {
            let t = p.table_name()?;
            if p.at(Tok::LParen) {
                p.in_parens(Self::name)?;
            }
            Ok(t)
        })
    }

    /// WITH in front of a query or of a change.
    fn with_statement(&mut self) -> Res<Stmt> {
        let mark = self.hidden.len();
        let done = self.with_and_more();
        self.hidden.truncate(mark);
        done
    }

    fn with_and_more(&mut self) -> Res<Stmt> {
        let (ctes, recursive) = self.with()?;
        if self.at_any(&["INSERT", "UPDATE", "DELETE"]).is_some() {
            let stmt = Box::new(self.statement()?);
            return Ok(Stmt::With { ctes, recursive, stmt });
        }
        let mut q = self.select()?;
        // `WITH a AS (..) (SELECT ..)` has the same meaning as without the parentheses.
        (q.ctes, q.recursive) = if q.ctes.is_empty() {
            (ctes, recursive)
        } else {
            let all = ctes.into_iter().chain(std::mem::take(&mut q.ctes)).collect();
            (all, recursive || q.recursive)
        };
        Ok(Stmt::Select(Box::new(q)))
    }

    /// WITH itself.
    fn with(&mut self) -> Res<(Vec<With>, bool)> {
        self.expect_word("WITH")?;
        let recursive = self.eat_word("RECURSIVE");
        let ctes = self.list(|p| {
            let name = p.name()?;
            if recursive && p.mentions.is_some() {
                p.hidden.push(name.clone());
            }
            let names = p.column_names()?;
            p.expect_word("AS")?;
            p.eat_word("NOT");
            p.eat_word("MATERIALIZED");
            p.expect(Tok::LParen)?;
            let change = p.at_any(&["INSERT", "UPDATE", "DELETE"]).is_some();
            let (query, write) = if change {
                (SelectStmt { names, ..SelectStmt::default() }, Some(Arc::new(p.statement()?)))
            } else {
                (SelectStmt { names, ..p.select()? }, None)
            };
            p.expect(Tok::RParen)?;
            if p.at_word("SEARCH") || p.at_word("CYCLE") {
                fail!("0A000", "SEARCH and CYCLE are not supported by bloodpg");
            }
            if p.mentions.is_some() {
                p.hidden.push(name.clone());
            }
            Ok(With { name, query: Arc::new(query), write })
        })?;
        for (i, w) in ctes.iter().enumerate() {
            if ctes[..i].iter().any(|x| x.name == w.name) {
                fail!("42712", "WITH query name \"{}\" specified more than once", w.name);
            }
        }
        Ok((ctes, recursive))
    }

    fn lock_table(&mut self) -> Res<Stmt> {
        self.eat_word("TABLE");
        let names = self.list(|p| {
            p.eat_word("ONLY");
            p.table_name()
        })?;
        let mut mode = String::from("ACCESS EXCLUSIVE");
        if self.eat_word("IN") {
            let mut words = Vec::new();
            while !self.eat_word("MODE") {
                words.push(self.name()?.to_uppercase());
            }
            mode = words.join(" ");
        }
        let exclusive = match mode.as_str() {
            "ACCESS SHARE" | "ROW SHARE" | "ROW EXCLUSIVE" => false,
            "SHARE UPDATE EXCLUSIVE" | "SHARE" | "SHARE ROW EXCLUSIVE" | "EXCLUSIVE" | "ACCESS EXCLUSIVE" => true,
            _ => fail!("42601", "syntax error: unknown lock mode {mode}"),
        };
        Ok(Stmt::LockTable { names, exclusive, nowait: self.eat_word("NOWAIT") })
    }

    fn prepare(&mut self) -> Res<Stmt> {
        if self.at_word("TRANSACTION") && self.peek(1).kind == Tok::Str {
            self.skip_statement();
            return Ok(Stmt::Unsupported { what: "PREPARE TRANSACTION".to_owned() });
        }
        let name = self.name()?;
        let types = if self.at(Tok::LParen) {
            self.in_parens(|p| {
                let t = p.type_name()?;
                let mut c = ColDef::new("", t.ty);
                c.set_decl(&t.decl);
                Ok(c.wire_oid())
            })?
        } else {
            Vec::new()
        };
        self.expect_word("AS")?;
        let stmt = Arc::new(self.statement()?);
        Ok(Stmt::Prepare { name, types, stmt })
    }

    fn declare(&mut self) -> Res<Stmt> {
        let name = self.name()?;
        while self.skip_any(&["BINARY", "INSENSITIVE", "ASENSITIVE", "NO", "SCROLL"]) {}
        self.expect_word("CURSOR")?;
        let mut hold = false;
        if self.at_word("WITH") || self.at_word("WITHOUT") {
            hold = self.eat_word("WITH");
            self.eat_word("WITHOUT");
            self.expect_word("HOLD")?;
        }
        self.expect_word("FOR")?;
        let query = Arc::new(self.statement()?);
        if !matches!(*query, Stmt::Select(_) | Stmt::Values(_)) {
            fail!("42601", "a cursor can only be declared for a query");
        }
        Ok(Stmt::Declare { name, hold, query })
    }

    fn fetch(&mut self, silent: bool) -> Res<Stmt> {
        let number = |p: &mut Self| match p.unary()? {
            Expr::Lit(Value::Int(n)) => Ok(n),
            _ => Err(p.unexpected()),
        };
        let counted = |p: &Self| matches!(p.peek(0).kind, Tok::Int | Tok::Minus);
        let way = if self.eat_word("NEXT") {
            Way::Step(1)
        } else if self.eat_word("PRIOR") {
            Way::Step(-1)
        } else if self.eat_word("FIRST") {
            Way::Absolute(1)
        } else if self.eat_word("LAST") {
            Way::Absolute(-1)
        } else if self.eat_word("ABSOLUTE") {
            Way::Absolute(number(self)?)
        } else if self.eat_word("RELATIVE") {
            Way::Relative(number(self)?)
        } else if self.eat_word("ALL") {
            Way::Step(i64::MAX)
        } else if self.at_word("FORWARD") || self.at_word("BACKWARD") {
            let back = self.at_word("BACKWARD");
            self.pos += 1;
            let n = if self.eat_word("ALL") {
                i64::MAX
            } else if counted(self) {
                number(self)?
            } else {
                1
            };
            Way::Step(if back { n.saturating_neg() } else { n })
        } else if counted(self) {
            Way::Step(number(self)?)
        } else {
            Way::Step(1)
        };
        self.skip_any(&["FROM", "IN"]);
        Ok(Stmt::Fetch { name: self.name()?, way, silent })
    }

    fn set_constraints(&mut self) -> Res<Stmt> {
        let names = if self.eat_word("ALL") { Vec::new() } else { self.list(Self::table_name)? };
        let deferred = self.eat_word("DEFERRED");
        if !deferred {
            self.expect_word("IMMEDIATE")?;
        }
        Ok(Stmt::SetConstraints { names, deferred })
    }

    fn explain(&mut self) -> Res<Stmt> {
        let mut analyze = false;
        if self.eat(Tok::LParen) {
            while !self.at(Tok::RParen) && !self.at(Tok::Eof) {
                if self.eat_word("ANALYZE") {
                    analyze = !self.skip_any(&["FALSE", "OFF"]);
                } else {
                    self.pos += 1;
                }
            }
            self.expect(Tok::RParen)?;
        } else {
            analyze = self.eat_word("ANALYZE");
            self.eat_word("VERBOSE");
        }
        Ok(Stmt::Explain { analyze, inner: Box::new(self.statement()?) })
    }

    /// Isolation level and right to write. Nothing may be skipped here, because the client relies on it.
    fn transaction_modes(&mut self) -> Res<(Option<IsolationLevel>, Option<bool>)> {
        let (mut isolation, mut read_only) = (None, None);
        while !self.at_end() {
            if self.eat(Tok::Comma) {
                continue;
            }
            if self.eat_word("ISOLATION") {
                self.expect_word("LEVEL")?;
                isolation = Some(if self.eat_word("SERIALIZABLE") {
                    IsolationLevel::Serializable
                } else if self.eat_word("REPEATABLE") {
                    self.expect_word("READ")?;
                    IsolationLevel::RepeatableRead
                } else {
                    self.expect_word("READ")?;
                    if !self.eat_word("UNCOMMITTED") {
                        self.expect_word("COMMITTED")?;
                    }
                    IsolationLevel::ReadCommitted
                });
            } else if self.eat_word("READ") {
                read_only = Some(self.eat_word("ONLY"));
                if read_only == Some(false) {
                    self.expect_word("WRITE")?;
                }
            } else {
                self.eat_word("NOT");
                self.expect_word("DEFERRABLE")?;
            }
        }
        Ok((isolation, read_only))
    }

    /// The name of a setting. `TIME ZONE` and the isolation level can be written as several words.
    fn setting_name(&mut self) -> Res<String> {
        if self.at_word("TIME") && self.is_word(1, "ZONE") {
            self.pos += 2;
            return Ok("timezone".to_owned());
        }
        if self.at_word("TRANSACTION") && self.is_word(1, "ISOLATION") {
            self.pos += 2;
            self.expect_word("LEVEL")?;
            return Ok("transaction_isolation".to_owned());
        }
        let mut name = self.name()?;
        while self.eat(Tok::Dot) {
            name = format!("{name}.{}", self.name()?);
        }
        Ok(name)
    }

    fn set(&mut self) -> Res<Stmt> {
        let local = self.eat_word("LOCAL");
        if !local && self.eat_word("SESSION") && self.eat_word("CHARACTERISTICS") {
            self.expect_words(&["AS", "TRANSACTION"])?;
            let (isolation, read_only) = self.transaction_modes()?;
            return Ok(Stmt::SetTransaction { isolation, read_only, session: true });
        }
        if self.eat_word("TRANSACTION") {
            if self.at_word("SNAPSHOT") {
                self.skip_statement();
                return Ok(Stmt::Unsupported { what: "SET TRANSACTION SNAPSHOT".to_owned() });
            }
            let (isolation, read_only) = self.transaction_modes()?;
            return Ok(Stmt::SetTransaction { isolation, read_only, session: false });
        }
        if self.eat_word("CONSTRAINTS") {
            return self.set_constraints();
        }
        let name =
            if self.eat_word("AUTHORIZATION") { "session_authorization".to_owned() } else { self.setting_name()? };
        if !self.eat_word("TO") {
            self.eat(Tok::Eq);
        }
        if name == "search_path" && !(self.at_word("DEFAULT") && self.peek(1).kind != Tok::Comma) {
            // Names stay names, also those with spaces or capitals.
            let all = self.list(|p| {
                let one = if p.at_text() { p.text()?.as_str().to_owned() } else { p.name()? };
                Ok(if one == "$user" { "\"$user\"".to_owned() } else { crate::scalar::quote_name(&one) })
            })?;
            return Ok(Stmt::Set { name, value: all.join(", "), local });
        }
        let mut value = String::new();
        while !self.at_end() {
            let t = self.peek(0);
            if t.kind != Tok::Comma && t.kind != Tok::Minus && !value.is_empty() && !value.ends_with('-') {
                value.push(' ');
            }
            if self.at_text() {
                value.push_str(self.text()?.as_str());
            } else {
                value.push_str(self.raw(t)?);
                self.pos += 1;
            }
        }
        Ok(Stmt::Set { name, value, local })
    }

    // ---- types and columns

    /// `(a[, b])` behind the name of a type.
    fn type_mods(&mut self) -> Res<Vec<String>> {
        let mut mods = Vec::new();
        if !self.eat(Tok::LParen) {
            return Ok(mods);
        }
        loop {
            let minus = if self.eat(Tok::Minus) { "-" } else { "" };
            if !self.at(Tok::Int) && !self.at(Tok::Ident) {
                return Err(self.unexpected());
            }
            mods.push(format!("{minus}{}", self.raw(self.peek(0))?));
            self.pos += 1;
            if self.eat(Tok::RParen) {
                return Ok(mods);
            }
            self.expect(Tok::Comma)?;
        }
    }

    fn type_name(&mut self) -> Res<SqlType> {
        let from = self.pos;
        let mut quoted = self.at(Tok::QuotedIdent);
        let mut name = self.name()?;
        let mut schema = String::new();
        if self.eat(Tok::Dot) {
            quoted = self.at(Tok::QuotedIdent);
            schema = std::mem::replace(&mut name, self.name()?);
        }
        let to = self.pos;
        let whole = self.mentions.as_ref().map(|_| match schema.as_str() {
            "" => name.clone(),
            s => format!("{s}.{name}"),
        });
        let mut t = if quoted || !schema.is_empty() && schema != "pg_catalog" {
            let mut decl = if quoted { format!("\"{}\"", name.replace('"', "\"\"")) } else { name };
            if !schema.is_empty() && schema != "pg_catalog" {
                decl = format!("{schema}.{decl}");
            }
            let mods = self.type_mods()?;
            if !mods.is_empty() {
                decl += &format!("({})", mods.join(","));
            }
            SqlType { ty: TypeId::Text, serial: false, decl, named: true }
        } else {
            self.known_type(&name)?
        };
        if let Some(whole) = whole.filter(|_| t.named) {
            self.mention(Naming::Type, from, to, &whole);
        }
        // Arrays are kept as the text that PostgreSQL shows.
        let mut dims = String::new();
        while self.eat(Tok::LBracket) {
            self.eat(Tok::Int);
            self.expect(Tok::RBracket)?;
            dims += "[]";
        }
        if self.eat_word("ARRAY") {
            dims += "[]";
        }
        if !dims.is_empty() {
            let base = if t.decl.is_empty() { t.ty.sql_name() } else { &t.decl };
            t = SqlType { ty: TypeId::Text, serial: false, decl: format!("{base}{dims}"), named: t.named };
        }
        Ok(t)
    }

    fn known_type(&mut self, name: &str) -> Res<SqlType> {
        let plain = |ty| SqlType { ty, serial: false, decl: String::new(), named: false };
        let serial = |ty| SqlType { ty, serial: true, decl: String::new(), named: false };
        let declared = |ty, decl: String| SqlType { ty, serial: false, decl, named: false };
        Ok(match name {
            "int" | "integer" | "int4" => plain(TypeId::Int4),
            "regtype" | "regclass" | "regproc" | "regprocedure" | "regnamespace" | "regoper" | "regoperator" => {
                plain(TypeId::Int4)
            }
            "oid" => declared(TypeId::Int8, "oid".to_owned()),
            "bigint" | "int8" => plain(TypeId::Int8),
            "smallint" | "int2" => plain(TypeId::Int2),
            "serial" | "serial4" => serial(TypeId::Int4),
            "bigserial" | "serial8" => serial(TypeId::Int8),
            "smallserial" | "serial2" => serial(TypeId::Int2),
            "text" | "date" | "bytea" | "bool" | "boolean" | "uuid" | "json" | "jsonb" if self.at(Tok::LParen) => {
                fail!("42601", "type modifier is not allowed for type \"{name}\"")
            }
            "text" => plain(TypeId::Text),
            "varchar" | "char" | "character" | "bpchar" | "nchar" => {
                let varying = name == "varchar" || self.eat_word("VARYING");
                let mods = self.type_mods()?;
                length(if varying { "varchar" } else { "char" }, &mods)?;
                declared(
                    TypeId::Text,
                    match (varying, mods.first()) {
                        (true, Some(n)) => format!("character varying({n})"),
                        (true, None) => "character varying".to_owned(),
                        (false, Some(n)) => format!("character({n})"),
                        (false, None) if name == "bpchar" => "bpchar".to_owned(),
                        (false, None) => "character(1)".to_owned(),
                    },
                )
            }
            "bool" | "boolean" => plain(TypeId::Bool),
            "real" | "float4" => plain(TypeId::Float4),
            "float8" => plain(TypeId::Float8),
            "double" => {
                self.eat_word("PRECISION");
                plain(TypeId::Float8)
            }
            "float" => {
                let bits: i64 = self.type_mods()?.first().and_then(|n| n.parse().ok()).unwrap_or(53);
                match bits {
                    ..1 => fail!("22023", "precision for type float must be at least 1 bit"),
                    54.. => fail!("22023", "precision for type float must be less than 54 bits"),
                    _ => {}
                }
                plain(if bits < 25 { TypeId::Float4 } else { TypeId::Float8 })
            }
            "numeric" | "decimal" | "dec" => {
                let mods = self.type_mods()?;
                let of = |i: usize| mods.get(i).map_or(Some(0), |n: &String| n.parse::<i64>().ok());
                match (mods.as_slice(), of(0), of(1)) {
                    ([], ..) => plain(TypeId::Numeric),
                    ([_] | [_, _], Some(p), _) if !(1..=1000).contains(&p) => {
                        fail!("22023", "NUMERIC precision {p} must be between 1 and 1000")
                    }
                    ([_, _], _, Some(s)) if !(-1000..=1000).contains(&s) => {
                        fail!("22023", "NUMERIC scale {s} must be between -1000 and 1000")
                    }
                    ([_] | [_, _], Some(p), Some(s)) => declared(TypeId::Numeric, format!("numeric({p},{s})")),
                    _ => fail!("22023", "invalid NUMERIC type modifier"),
                }
            }
            "bytea" => plain(TypeId::Bytea),
            "date" => plain(TypeId::Date),
            "timestamp" | "timestamptz" | "time" | "timetz" => {
                let mods = self.type_mods()?;
                let mut zoned = name.ends_with("tz");
                if self.at_word("WITH") || self.at_word("WITHOUT") {
                    zoned = self.at_word("WITH");
                    self.pos += 1;
                    self.expect_words(&["TIME", "ZONE"])?;
                }
                let is_timestamp = name.starts_with("timestamp");
                let precision = mods.first().map_or(String::new(), |n| format!("({n})"));
                let word = if is_timestamp { "timestamp" } else { "time" };
                let decl = format!("{word}{precision} {} time zone", if zoned { "with" } else { "without" });
                match (is_timestamp, zoned) {
                    (false, _) => declared(TypeId::Text, decl),
                    (true, zoned) => {
                        let ty = if zoned { TypeId::Timestamptz } else { TypeId::Timestamp };
                        declared(ty, if precision.is_empty() { String::new() } else { decl })
                    }
                }
            }
            "interval" => {
                let mut decl = "interval".to_owned();
                while let Some(w) = self.at_any(&["YEAR", "MONTH", "DAY", "HOUR", "MINUTE", "SECOND", "TO"]) {
                    decl += &format!(" {}", w.to_ascii_lowercase());
                    self.pos += 1;
                }
                if let Some(n) = self.type_mods()?.first() {
                    decl += &format!("({n})");
                }
                declared(TypeId::Text, decl)
            }
            _ => {
                let mut decl = name.to_owned();
                if name == "bit" && self.eat_word("VARYING") {
                    decl += " varying";
                }
                let mods = self.type_mods()?;
                if !mods.is_empty() {
                    if name == "bit" {
                        length(if decl == "bit" { "bit" } else { "varbit" }, &mods)?;
                    }
                    decl += &format!("({})", mods.join(","));
                }
                // `varbit` is `bit varying`.
                let known = crate::schema::named_type(decl.split('(').next().unwrap_or(name).trim_ascii_end());
                if known.is_some_and(|t| t.sql != t.name && !decl.contains('(')) {
                    decl = known.map_or(decl, |t| t.sql.to_owned());
                }
                SqlType { ty: TypeId::Text, serial: false, decl, named: known.is_none() }
            }
        })
    }

    // ---- rows

    fn returning(&mut self) -> Res<Vec<SelectItem>> {
        if self.eat_word("RETURNING") { self.select_items() } else { Ok(Vec::new()) }
    }

    fn where_clause(&mut self) -> Res<Option<Expr>> {
        if self.eat_word("WHERE") { self.expr().map(Some) } else { Ok(None) }
    }

    fn insert(&mut self) -> Res<Stmt> {
        self.expect_word("INTO")?;
        let table = self.table_name()?;
        let alias = if self.eat_word("AS") { self.name()? } else { crate::schema::short_name(&table).to_owned() };
        let query_next = self.at(Tok::LParen) && (self.is_word(1, "SELECT") || self.is_word(1, "WITH"));
        let cols = if self.at(Tok::LParen) && !query_next { Some(self.in_parens(Self::name)?) } else { None };
        let mut overriding = false;
        if self.eat_word("OVERRIDING") {
            overriding = self.eat_word("SYSTEM");
            self.eat_word("USER");
            self.expect_word("VALUE")?;
        }
        let source = if self.eat_word("DEFAULT") {
            self.expect_word("VALUES")?;
            InsertSource::Values(vec![Vec::new()])
        } else if self.eat_word("VALUES") {
            InsertSource::Values(self.list(|p| p.in_parens(Self::expr))?)
        } else {
            InsertSource::Query(Box::new(self.select()?))
        };
        let on_conflict = self.on_conflict()?;
        let returning = self.returning()?;
        Ok(Stmt::Insert(Box::new(Insert { table, alias, cols, source, overriding, on_conflict, returning })))
    }

    fn on_conflict(&mut self) -> Res<OnConflict> {
        if !self.eat_word("ON") {
            return Ok(OnConflict::Fail);
        }
        self.expect_word("CONFLICT")?;
        let target = if self.at(Tok::LParen) {
            let mut parts = Vec::new();
            self.in_parens(|p| {
                let e = p.postfix()?;
                // Operator classes and collations do not matter.
                while !p.at(Tok::Comma) && !p.at(Tok::RParen) && !p.at(Tok::Eof) {
                    p.pos += 1;
                }
                parts.push(e);
                Ok(())
            })?;
            let pred = self.where_clause()?;
            ConflictTarget::Parts { parts, pred }
        } else if self.eat_word("ON") {
            self.expect_word("CONSTRAINT")?;
            ConflictTarget::Constraint(self.name()?)
        } else {
            ConflictTarget::Any
        };
        self.expect_word("DO")?;
        if self.eat_word("NOTHING") {
            return Ok(OnConflict::Nothing(target));
        }
        self.expect_words(&["UPDATE", "SET"])?;
        let sets = self.assignments()?;
        Ok(OnConflict::Update { target, sets, filter: self.where_clause()? })
    }

    fn assignments(&mut self) -> Res<Vec<(String, Expr)>> {
        let sets = self.list(|p| {
            if p.at(Tok::LParen) {
                let cols = p.in_parens(Self::name)?;
                p.expect(Tok::Eq)?;
                let other = || pg_err("42601", "number of columns does not match number of values");
                if p.at_subquery() {
                    // One subquery for each column, with only its value.
                    let q = p.subquery()?;
                    if q.items.len() != cols.len() {
                        return Err(other());
                    }
                    let only = |i: usize| SelectStmt { items: vec![q.items[i].clone()], ..SelectStmt::clone(&q) };
                    let sets = cols.into_iter().enumerate();
                    return Ok(sets.map(|(i, c)| (c, Expr::Subquery(Arc::new(only(i))))).collect());
                }
                p.eat_word("ROW");
                let vals = p.in_parens(Self::expr)?;
                if cols.len() != vals.len() {
                    return Err(other());
                }
                return Ok(cols.into_iter().zip(vals).collect());
            }
            let col = p.name()?;
            if p.at(Tok::Dot) {
                fail!("0A000", "changing a field of a composite column is not supported by bloodpg");
            }
            let mut path = Vec::new();
            while p.eat(Tok::LBracket) {
                path.push(p.expr()?);
                if p.at(Tok::Colon) {
                    fail!("0A000", "changing a slice of an array is not supported by bloodpg");
                }
                p.expect(Tok::RBracket)?;
            }
            p.expect(Tok::Eq)?;
            let value = p.expr()?;
            if path.is_empty() {
                return Ok(vec![(col, value)]);
            }
            let mut args = vec![Expr::col(None, &col), value];
            args.append(&mut path);
            Ok(vec![(col, Expr::call(Func::SetElem, "", args))])
        })?;
        // Several parts of one column change one after the other.
        let mut out: Vec<(String, Expr)> = Vec::new();
        for (col, mut e) in sets.into_iter().flatten() {
            if let Expr::Call(c) = &mut e
                && c.func == Func::SetElem
                && let Some(old) = out.iter_mut().find(|o| o.0 == col)
            {
                c.args[0] = std::mem::replace(&mut old.1, Expr::Star);
                old.1 = e;
                continue;
            }
            out.push((col, e));
        }
        Ok(out)
    }

    /// The name of the table to change and the one by which the statement knows it.
    fn target(&mut self, ends: &[&str]) -> Res<(String, String)> {
        self.eat_word("ONLY");
        let table = self.table_name()?;
        self.eat(Tok::Star);
        let named = self.eat_word("AS");
        if named || matches!(self.peek(0).kind, Tok::Ident | Tok::QuotedIdent) && self.at_any(ends).is_none() {
            return Ok((table, self.name()?));
        }
        let alias = crate::schema::short_name(&table).to_owned();
        Ok((table, alias))
    }

    fn update(&mut self) -> Res<Stmt> {
        let (table, alias) = self.target(&["SET"])?;
        self.expect_word("SET")?;
        let sets = Some(self.assignments()?);
        let (from, joins) = self.sources("FROM")?;
        self.change(table, alias, sets, from, joins)
    }

    fn delete(&mut self) -> Res<Stmt> {
        self.expect_word("FROM")?;
        let (table, alias) = self.target(&["WHERE", "RETURNING", "USING"])?;
        let (from, joins) = self.sources("USING")?;
        self.change(table, alias, None, from, joins)
    }

    /// The rest of UPDATE and DELETE.
    fn change(
        &mut self,
        table: String,
        alias: String,
        sets: Option<Vec<(String, Expr)>>,
        from: Option<TableRef>,
        joins: Vec<Join>,
    ) -> Res<Stmt> {
        if from.iter().chain(joins.iter().map(|j| &j.right)).any(|r| r.alias().eq_ignore_ascii_case(&alias)) {
            fail!("42712", "table name \"{alias}\" specified more than once");
        }
        if self.at_word("WHERE") && self.is_word(1, "CURRENT") && self.is_word(2, "OF") {
            fail!("0A000", "WHERE CURRENT OF is not supported by bloodpg");
        }
        let filter = self.where_clause()?;
        let returning = self.returning()?;
        Ok(Stmt::Change(Box::new(Change { table, alias, sets, from, joins, filter, returning })))
    }

    // ---- SELECT

    /// FROM with its joins, or USING of a DELETE.
    fn sources(&mut self, word: &str) -> Res<(Option<TableRef>, Vec<Join>)> {
        if !self.eat_word(word) {
            return Ok((None, Vec::new()));
        }
        let (from, joins) = self.joined_tables()?;
        Ok((Some(from), joins))
    }

    fn joined_tables(&mut self) -> Res<(TableRef, Vec<Join>)> {
        let from = self.table_ref()?;
        let mut joins: Vec<Join> = Vec::new();
        loop {
            if self.eat(Tok::Comma) {
                let right = self.table_ref()?;
                joins.push(Join { kind: JoinKind::Cross, right, on: None, using: Vec::new(), natural: false });
                continue;
            }
            let Some(j) = self.join()? else { return Ok((from, joins)) };
            joins.push(j);
        }
    }

    /// One more JOIN, if there is one.
    fn join(&mut self) -> Res<Option<Join>> {
        let natural = self.eat_word("NATURAL");
        let kind = if self.eat_word("JOIN") {
            JoinKind::Inner
        } else if let Some(w) = self.at_any(&["CROSS", "INNER", "LEFT", "RIGHT", "FULL"]) {
            self.pos += 1;
            self.eat_word("OUTER");
            self.expect_word("JOIN")?;
            match w {
                "CROSS" => JoinKind::Cross,
                "INNER" => JoinKind::Inner,
                "LEFT" => JoinKind::Left,
                "RIGHT" => JoinKind::Right,
                _ => JoinKind::Full,
            }
        } else if natural {
            return Err(self.unexpected());
        } else {
            return Ok(None);
        };
        let right = self.table_ref()?;
        let mut join = Join { kind, right, on: None, using: Vec::new(), natural };
        if kind == JoinKind::Cross || natural {
        } else if self.eat_word("ON") {
            join.on = Some(self.expr()?);
        } else if self.eat_word("USING") {
            join.using = self.in_parens(Self::name)?;
            if self.at_word("AS") {
                fail!("0A000", "USING (..) AS is not supported by bloodpg");
            }
        } else if self.at_any(&["JOIN", "INNER", "LEFT", "RIGHT", "FULL", "CROSS", "NATURAL"]).is_some() {
            // `a JOIN b JOIN c ON .. ON ..`: what is joined first stands further to the right.
            let mut joins = Vec::new();
            while !self.at_word("ON") && !self.at_word("USING") {
                let Some(j) = self.join()? else { return Err(self.unexpected()) };
                joins.push(j);
            }
            join.right = TableRef::Joined(Arc::new((join.right, joins)));
            self.expect_word("ON")?;
            join.on = Some(self.expr()?);
        } else {
            return Err(self.unexpected());
        }
        Ok(Some(join))
    }

    fn table_ref(&mut self) -> Res<TableRef> {
        let lateral = self.eat_word("LATERAL");
        if self.at(Tok::LParen) {
            return self.parenthesized_ref(lateral);
        }
        if self.at_any(NO_ALIAS).is_some_and(|w| !matches!(w, "VALUES" | "SET" | "OFFSET")) {
            return Err(self.unexpected());
        }
        if self.at_word("ROWS") && self.is_word(1, "FROM") && self.peek(2).kind == Tok::LParen {
            self.pos += 2;
            let calls = self.in_parens(Self::row_function)?;
            return self.functions(calls);
        }
        // Words with the syntax of a function that are none.
        let special = self.at_any(&["CURRENT_DATE", "CURRENT_TIMESTAMP", "CURRENT_USER", "CURRENT_SCHEMA"]).is_some();
        let call = {
            let dots = if self.peek(1).kind == Tok::Dot { 2 } else { 0 };
            self.peek(dots + 1).kind == Tok::LParen
        };
        if call || special && self.peek(1).kind != Tok::Dot {
            let f = self.row_function()?;
            let plain = f.func == Func::GenerateSeries && !self.at_word("WITH") && f.args.len() >= 2;
            if plain && f.args.iter().all(|a| matches!(a, Expr::Lit(Value::Int(_)) | Expr::Param(_))) {
                let alias = self.alias()?.unwrap_or_else(|| "generate_series".to_owned());
                let mut col = alias.clone();
                if self.at(Tok::LParen) {
                    let names = self.column_names()?;
                    if names.len() > 1 {
                        let n = names.len();
                        fail!("42P10", "table \"{alias}\" has 1 columns available but {n} columns specified");
                    }
                    col = names.into_iter().next().unwrap_or(col);
                }
                return Ok(TableRef::Series { args: f.args, alias, col });
            }
            return self.functions(vec![f]);
        }
        self.eat_word("ONLY");
        let from = self.pos;
        let name = self.table_name()?;
        self.mention(Naming::Relation, from, self.pos, &name);
        self.eat(Tok::Star);
        let alias = self.alias()?;
        if let Some(last) = self.mentions.as_mut().and_then(|all| all.last_mut()) {
            last.aliased = alias.is_some();
        }
        if self.at_word("TABLESAMPLE") {
            fail!("0A000", "TABLESAMPLE is not supported by bloodpg");
        }
        let names = if alias.is_some() { self.column_names()? } else { Vec::new() };
        if names.is_empty() {
            return Ok(TableRef::Name { name, alias });
        }
        // `t AS x(a, b)` is a query that names its columns.
        let from = Some(TableRef::Name { name, alias: None });
        let query = SelectStmt { items: vec![SelectItem::Star], from, names, ..SelectStmt::default() };
        Ok(TableRef::Subquery { query: Arc::new(query), alias: alias.unwrap_or_default() })
    }

    /// A query in parentheses, or joins.
    fn parenthesized_ref(&mut self, lateral: bool) -> Res<TableRef> {
        stack::check()?;
        let start = self.pos;
        let first = (0..).map(|i| self.peek(i)).take_while(|t| t.kind == Tok::LParen).count();
        let query = ["SELECT", "WITH", "VALUES", "TABLE"].iter().any(|w| self.is_word(first, w));
        let query = query && !self.joins.contains(&start);
        self.pos += 1;
        if query {
            match self.select() {
                Ok(query) if self.at(Tok::RParen) => {
                    self.pos += 1;
                    let alias = self.alias()?.unwrap_or_default();
                    let names = self.column_names()?;
                    let names = if names.is_empty() { query.names.clone() } else { names };
                    let query = Arc::new(SelectStmt { names, ..query });
                    return Ok(if lateral {
                        TableRef::Lateral { query, alias }
                    } else {
                        TableRef::Subquery { query, alias }
                    });
                }
                // `((SELECT ..) a JOIN ..)`
                _ if first > 1 => {
                    self.joins.insert(start);
                    self.pos = start + 1;
                }
                Ok(_) => return Err(self.unexpected()),
                Err(e) => return Err(e),
            }
        }
        let (from, joins) = self.joined_tables()?;
        self.expect(Tok::RParen)?;
        if joins.is_empty() {
            return Ok(from);
        }
        if let Some(alias) = self.alias()? {
            let query = SelectStmt { items: vec![SelectItem::Star], from: Some(from), joins, ..SelectStmt::default() };
            return Ok(TableRef::Subquery { query: Arc::new(query), alias });
        }
        Ok(TableRef::Joined(Arc::new((from, joins))))
    }

    /// A function in FROM.
    fn row_function(&mut self) -> Res<Call> {
        let bare = !matches!(self.peek(1).kind, Tok::LParen | Tok::Dot);
        match self.primary()? {
            Expr::Call(c) => Ok(*c),
            Expr::Col { name, .. } if bare => Ok(Call {
                func: Func::named(&name),
                args: vec![Expr::col(None, &name)],
                name,
                distinct: false,
                star: false,
                more: None,
            }),
            // Calls that are read as something else, such as `current_date` or `coalesce(..)`: their value is the row.
            e => Ok(Call {
                func: Func::Coalesce,
                name: "coalesce".to_owned(),
                args: vec![e],
                distinct: false,
                star: false,
                more: None,
            }),
        }
    }

    /// What stands behind functions in FROM.
    fn functions(&mut self, calls: Vec<Call>) -> Res<TableRef> {
        let ordinality = self.at_word("WITH") && self.is_word(1, "ORDINALITY");
        self.pos += if ordinality { 2 } else { 0 };
        let name = calls.first().map(|c| c.name.clone()).unwrap_or_default();
        let typed = self.at_word("AS") && self.peek(1).kind == Tok::LParen;
        let alias = if typed {
            self.pos += 1;
            None
        } else {
            self.alias()?
        };
        let mut cols = Vec::new();
        if self.at(Tok::LParen) {
            cols = self.in_parens(|p| {
                let name = p.name()?;
                if p.at(Tok::Comma) || p.at(Tok::RParen) {
                    return Ok((name, None));
                }
                let t = p.type_name()?;
                let mut c = ColDef::new("", t.ty);
                c.set_decl(&t.decl);
                Ok((name, Some(c.wire_oid())))
            })?;
        } else if let (Some(a), [c]) = (&alias, calls.as_slice())
            && !matches!(c.func, Func::JsonEach | Func::JsonEachText | Func::PgGetKeywords | Func::PgExpandArray)
            && !matches!(c.func, Func::JsonArrayElements | Func::JsonArrayElementsText | Func::Unknown)
        {
            // The only column of a function has the name of its alias.
            cols.push((a.clone(), None));
        }
        Ok(TableRef::Function(Arc::new(Functions { calls, alias: alias.unwrap_or(name), cols, ordinality })))
    }

    /// `(a, b)` behind the name of a query.
    fn column_names(&mut self) -> Res<Vec<String>> {
        if self.at(Tok::LParen) { self.in_parens(Self::name) } else { Ok(Vec::new()) }
    }

    fn alias(&mut self) -> Res<Option<String>> {
        if self.eat_word("AS") {
            return self.name().map(Some);
        }
        match self.peek(0).kind {
            Tok::QuotedIdent => self.name().map(Some),
            Tok::Ident if self.at_any(NO_ALIAS).is_none() => self.name().map(Some),
            _ => Ok(None),
        }
    }

    fn select_items(&mut self) -> Res<Vec<SelectItem>> {
        self.list(|p| {
            if p.eat(Tok::Star) {
                return Ok(SelectItem::Star);
            }
            let name = |n: usize| matches!(p.peek(n).kind, Tok::Ident | Tok::QuotedIdent);
            if name(0) && p.peek(1).kind == Tok::Dot {
                // With a schema in front, too.
                let more = name(2) && p.peek(3).kind == Tok::Dot && p.peek(4).kind == Tok::Star;
                if more || p.peek(2).kind == Tok::Star {
                    p.pos += if more { 2 } else { 0 };
                    let table = p.name()?;
                    p.pos += 2;
                    return Ok(SelectItem::TableStar(table));
                }
            }
            let expr = p.expr()?;
            Ok(SelectItem::Expr { expr, alias: p.alias()? })
        })
    }

    fn select(&mut self) -> Res<SelectStmt> {
        let mark = self.hidden.len();
        let done = self.select_here();
        self.hidden.truncate(mark);
        done
    }

    fn select_here(&mut self) -> Res<SelectStmt> {
        stack::check()?;
        if self.at(Tok::LParen) {
            return self.set_operand();
        }
        let mut s = SelectStmt::default();
        if self.at_word("WITH") {
            (s.ctes, s.recursive) = self.with()?;
            if self.at(Tok::LParen) {
                let q = self.set_operand()?;
                return Ok(SelectStmt { ctes: s.ctes, recursive: s.recursive, ..q });
            }
        }
        if s.ctes.is_empty() && self.at_word("TABLE") {
            self.expect_word("TABLE")?;
            s.items.push(SelectItem::Star);
            let from = self.pos;
            let name = self.table_name()?;
            self.mention(Naming::Relation, from, self.pos, &name);
            s.from = Some(TableRef::Name { name, alias: None });
            self.select_end(&mut s)?;
            return Ok(s);
        }
        if self.eat_word("VALUES") {
            s.items.push(SelectItem::Star);
            s.from = Some(TableRef::Values { rows: Arc::new(self.list(|p| p.in_parens(Self::expr))?) });
            self.select_end(&mut s)?;
            return Ok(s);
        }
        self.expect_word("SELECT")?;
        s.distinct = self.eat_word("DISTINCT");
        if s.distinct && self.eat_word("ON") {
            s.distinct_on = self.in_parens(Self::expr)?;
        }
        self.eat_word("ALL");
        if !self.at_end() && !self.at(Tok::RParen) && !self.at_word("FROM") {
            s.items = self.select_items()?;
        }
        if self.eat_word("INTO") {
            let is_temp = self.skip_any(&["TEMP", "TEMPORARY"]);
            self.eat_word("UNLOGGED");
            self.eat_word("TABLE");
            self.into = Some((self.table_name()?, is_temp));
        }
        (s.from, s.joins) = self.sources("FROM")?;
        s.filter = self.where_clause()?;
        if self.eat_word("GROUP") {
            self.expect_word("BY")?;
            self.group_by(&mut s)?;
        }
        if self.eat_word("HAVING") {
            s.having = Some(self.expr()?);
        }
        if self.eat_word("WINDOW") {
            s.windows = self.list(|p| {
                let name = p.name()?;
                p.expect_word("AS")?;
                Ok((name, p.window()?))
            })?;
        }
        self.select_end(&mut s)?;
        Ok(s)
    }

    /// Expressions, GROUPING SETS, ROLLUP and CUBE.
    fn group_by(&mut self, s: &mut SelectStmt) -> Res<()> {
        // For every entry the sets that it stands for, as positions in the list of all expressions.
        let mut entries: Vec<Vec<Vec<usize>>> = Vec::new();
        let mut plain = true;
        loop {
            let sets = self.grouping(&mut s.group_by, &mut plain)?;
            entries.push(sets);
            if !self.eat(Tok::Comma) {
                break;
            }
        }
        if plain {
            return Ok(());
        }
        // Several entries: every set of one with every set of the other.
        let mut all: Vec<Vec<usize>> = vec![Vec::new()];
        for sets in entries {
            if all.len() * sets.len() > 4096 {
                fail!("54001", "too many grouping sets present (maximum 4096)");
            }
            all = all.iter().flat_map(|a| sets.iter().map(move |b| [a.as_slice(), b].concat())).collect();
        }
        s.sets = all;
        Ok(())
    }

    fn grouping(&mut self, exprs: &mut Vec<Expr>, plain: &mut bool) -> Res<Vec<Vec<usize>>> {
        stack::check()?;
        // An expression, or several in parentheses.
        let element = |p: &mut Self, exprs: &mut Vec<Expr>| -> Res<Vec<usize>> {
            let list = if p.at(Tok::LParen) && p.peek(1).kind == Tok::RParen {
                p.pos += 2;
                Vec::new()
            } else {
                match p.expr()? {
                    Expr::Row(items) => items,
                    e => vec![e],
                }
            };
            Ok(list
                .into_iter()
                .map(|e| {
                    exprs.push(e);
                    exprs.len() - 1
                })
                .collect())
        };
        if self.at_word("GROUPING") && self.is_word(1, "SETS") {
            *plain = false;
            self.pos += 2;
            let sets = self.in_parens(|p| p.grouping(exprs, plain))?;
            return Ok(sets.into_iter().flatten().collect());
        }
        let cube = self.at_word("CUBE");
        if (cube || self.at_word("ROLLUP")) && self.peek(1).kind == Tok::LParen {
            *plain = false;
            self.pos += 1;
            let parts = self.in_parens(|p| element(p, exprs))?;
            let n = parts.len();
            if cube {
                if n > 12 {
                    fail!("54001", "CUBE is limited to 12 elements");
                }
                let of = |bits: usize| {
                    let on = (0..n).filter(move |i| bits >> (n - 1 - i) & 1 == 1);
                    on.flat_map(|i| parts[i].clone())
                };
                return Ok((0..1usize << n).rev().map(|bits| of(bits).collect()).collect());
            }
            return Ok((0..=n).rev().map(|k| parts[..k].concat()).collect());
        }
        let one = element(self, exprs)?;
        if one.is_empty() {
            *plain = false;
        }
        Ok(vec![one])
    }

    /// `(PARTITION BY .. ORDER BY .. ROWS ..)`, or the name of a window.
    fn window(&mut self) -> Res<Window> {
        if !self.at(Tok::LParen) {
            return Ok(Window { base: Some(self.name()?), ..Window::default() });
        }
        self.pos += 1;
        let mut w = Window::default();
        let words = ["PARTITION", "ORDER", "ROWS", "RANGE", "GROUPS"];
        if !self.at(Tok::RParen) && self.at_any(&words).is_none() {
            w.base = Some(self.name()?);
        }
        if self.eat_word("PARTITION") {
            self.expect_word("BY")?;
            w.partition = self.list(Self::expr)?;
        }
        w.order = self.order_by()?;
        let unit = match self.at_any(&["ROWS", "RANGE", "GROUPS"]) {
            Some("ROWS") => Some(Unit::Rows),
            Some("RANGE") => Some(Unit::Range),
            Some(_) => Some(Unit::Groups),
            None => None,
        };
        if let Some(unit) = unit {
            self.pos += 1;
            let between = self.eat_word("BETWEEN");
            let from = self.frame_bound(true)?;
            let to = if between {
                self.expect_word("AND")?;
                self.frame_bound(false)?
            } else {
                Bound::Current
            };
            if matches!(from, Bound::After(_)) && !between {
                fail!("42P20", "frame starting from following row cannot end with current row");
            }
            match (&from, &to) {
                (Bound::Current, Bound::Before(_)) => {
                    fail!("42P20", "frame starting from current row cannot have preceding rows")
                }
                (Bound::After(_), Bound::Before(_) | Bound::Current) => {
                    fail!("42P20", "frame starting from following row cannot have preceding rows")
                }
                _ => {}
            }
            let mut exclude = Exclude::Nothing;
            if self.eat_word("EXCLUDE") {
                exclude = if self.eat_word("CURRENT") {
                    self.expect_word("ROW")?;
                    Exclude::Current
                } else if self.eat_word("GROUP") {
                    Exclude::Group
                } else if self.eat_word("TIES") {
                    Exclude::Ties
                } else {
                    self.expect_words(&["NO", "OTHERS"])?;
                    Exclude::Nothing
                };
            }
            w.frame = Some(Frame { unit, from, to, exclude });
        }
        self.expect(Tok::RParen)?;
        Ok(w)
    }

    fn frame_bound(&mut self, start: bool) -> Res<Bound> {
        if self.eat_word("UNBOUNDED") {
            let after = self.eat_word("FOLLOWING");
            if !after {
                self.expect_word("PRECEDING")?;
            }
            if after == start {
                let what =
                    if start { "start cannot be UNBOUNDED FOLLOWING" } else { "end cannot be UNBOUNDED PRECEDING" };
                fail!("42P20", "frame {what}");
            }
            return Ok(Bound::Unbounded);
        }
        if self.eat_word("CURRENT") {
            self.expect_word("ROW")?;
            return Ok(Bound::Current);
        }
        let n = Box::new(self.sum()?);
        if self.eat_word("PRECEDING") {
            return Ok(Bound::Before(n));
        }
        self.expect_word("FOLLOWING")?;
        Ok(Bound::After(n))
    }

    /// ORDER BY, if it is here.
    fn order_by(&mut self) -> Res<Vec<OrderItem>> {
        if !self.eat_word("ORDER") {
            return Ok(Vec::new());
        }
        self.expect_word("BY")?;
        self.list(|p| {
            let expr = p.expr()?;
            let mut desc = p.eat_word("DESC");
            p.eat_word("ASC");
            if p.eat_word("USING") {
                desc = p.at(Tok::Gt);
                if !p.eat(Tok::Gt) {
                    p.expect(Tok::Lt)?;
                }
            }
            let mut nulls_first = None;
            if p.eat_word("NULLS") {
                nulls_first = Some(p.eat_word("FIRST"));
                if nulls_first == Some(false) {
                    p.expect_word("LAST")?;
                }
            }
            Ok(OrderItem { expr, desc, nulls_first })
        })
    }

    /// Set operations, order, limits and locks: what follows a query.
    fn select_end(&mut self, s: &mut SelectStmt) -> Res<()> {
        if let Some(op) = self.set_op() {
            let next = self.set_operand()?;
            self.chain(s, op, next);
        }
        if self.at_word("ORDER") {
            s.order_by = self.order_by()?;
        }
        // In either order, as PostgreSQL allows it.
        for _ in 0..2 {
            if self.eat_word("LIMIT") && !self.skip_any(&["ALL", "NULL"]) {
                s.limit = Some(self.expr()?);
            }
            if self.eat_word("OFFSET") {
                s.offset = Some(self.expr()?);
                self.skip_any(&["ROWS", "ROW"]);
            }
        }
        if self.eat_word("FETCH") {
            self.skip_any(&["FIRST", "NEXT"]);
            s.limit = Some(if self.at_word("ROW") || self.at_word("ROWS") { Expr::int(1) } else { self.expr()? });
            self.skip_any(&["ROWS", "ROW"]);
            s.ties = self.eat_word("WITH");
            self.expect_word(if s.ties { "TIES" } else { "ONLY" })?;
            if s.ties && s.order_by.is_empty() {
                fail!("42601", "WITH TIES cannot be specified without ORDER BY clause");
            }
        }
        while self.at_word("FOR") && !self.is_word(1, "READ") {
            self.pos += 1;
            self.eat_word("NO");
            self.eat_word("KEY");
            let share = !self.eat_word("UPDATE");
            if share {
                self.expect_word("SHARE")?;
            }
            let mut l = Locking { share, ..Locking::default() };
            if self.eat_word("OF") {
                l.of = self.list(|p| p.table_name().map(|n| crate::schema::short_name(&n).to_owned()))?;
            }
            if self.eat_word("NOWAIT") {
                l.wait = Wait::Nowait;
            } else if self.eat_word("SKIP") {
                self.expect_word("LOCKED")?;
                l.wait = Wait::Skip;
            }
            // Of several, the strongest counts for all tables.
            match &mut s.locking {
                None => s.locking = Some(Box::new(l)),
                Some(old) => {
                    old.share &= l.share;
                    if old.wait == Wait::Block {
                        old.wait = l.wait;
                    }
                    let all = old.of.is_empty() || l.of.is_empty();
                    old.of.append(&mut l.of);
                    if all {
                        old.of.clear();
                    }
                }
            }
        }
        if self.at_word("FOR") {
            // FOR READ ONLY says nothing that matters.
            self.pos += 1;
            self.expect_words(&["READ", "ONLY"])?;
        }
        Ok(())
    }

    fn set_op(&mut self) -> Option<SetOp> {
        let op = match self.at_any(&["UNION", "INTERSECT", "EXCEPT"])? {
            "UNION" if self.is_word(1, "ALL") => SetOp::UnionAll,
            "UNION" => SetOp::Union,
            "INTERSECT" if self.is_word(1, "ALL") => SetOp::IntersectAll,
            "INTERSECT" => SetOp::Intersect,
            _ if self.is_word(1, "ALL") => SetOp::ExceptAll,
            _ => SetOp::Except,
        };
        self.pos += 1;
        self.skip_any(&["ALL", "DISTINCT"]);
        Some(op)
    }

    /// Put `next` behind `s`. What stands at the end of the last query belongs to the whole statement.
    fn chain(&self, s: &mut SelectStmt, op: SetOp, mut next: SelectStmt) {
        s.order_by = std::mem::take(&mut next.order_by);
        s.limit = next.limit.take();
        s.ties = std::mem::take(&mut next.ties);
        s.offset = next.offset.take();
        s.next = Some((op, Arc::new(next)));
    }

    /// A query beside UNION and the like. In parentheses it has an order and a limit of its own.
    fn set_operand(&mut self) -> Res<SelectStmt> {
        if !self.eat(Tok::LParen) {
            return self.select();
        }
        stack::check()?;
        let query = Arc::new(self.select()?);
        self.expect(Tok::RParen)?;
        let mut s = self.parenthesized(query);
        self.select_end(&mut s)?;
        Ok(s)
    }

    fn parenthesized(&self, query: Arc<SelectStmt>) -> SelectStmt {
        let from = Some(TableRef::Subquery { query, alias: String::new() });
        SelectStmt { items: vec![SelectItem::Star], from, ..SelectStmt::default() }
    }

    // ---- expressions, from the operators that bind least to those that bind most

    fn expr(&mut self) -> Res<Expr> {
        stack::check()?;
        let first = self.and()?;
        if !self.at_word("OR") {
            return Ok(first);
        }
        let mut items = vec![first];
        while self.eat_word("OR") {
            items.push(self.and()?);
        }
        Ok(balanced(BinOp::Or, items))
    }

    fn and(&mut self) -> Res<Expr> {
        let first = self.not()?;
        if !self.at_word("AND") {
            return Ok(first);
        }
        let mut items = vec![first];
        while self.eat_word("AND") {
            items.push(self.not()?);
        }
        Ok(balanced(BinOp::And, items))
    }

    fn not(&mut self) -> Res<Expr> {
        let mut n = 0;
        while self.at_word("NOT") && !self.is_word(1, "EXISTS") {
            self.pos += 1;
            n += 1;
        }
        let e = if self.eat_word("NOT") {
            self.pos += 1;
            Expr::Exists { query: self.subquery()?, negated: true }
        } else {
            self.comparison()?
        };
        // NOT NOT x is x as a truth value: one or two of them say it all.
        let n = if n > 2 { 2 - n % 2 } else { n };
        Ok((0..n).fold(e, |e, _| negate_if(true, e)))
    }

    /// `(SELECT ..)`
    fn subquery(&mut self) -> Res<Arc<SelectStmt>> {
        self.expect(Tok::LParen)?;
        let q = self.select()?;
        self.expect(Tok::RParen)?;
        Ok(Arc::new(q))
    }

    /// Does a query in parentheses begin here?
    fn at_subquery(&self) -> bool {
        self.at(Tok::LParen) && ["SELECT", "WITH", "VALUES"].iter().any(|w| self.is_word(1, w))
    }

    /// Read one level with `one`; afterwards `deep` is that of the deepest thing at this level.
    fn level(&mut self, one: impl FnOnce(&mut Self) -> Res<Expr>) -> Res<Expr> {
        let beside = std::mem::take(&mut self.deep);
        let e = one(self)?;
        self.deep = self.deep.max(beside);
        Ok(e)
    }

    /// One more operator above what was read so far.
    fn link(&mut self) -> Res<()> {
        self.deep += 1;
        if self.deep > MOST_CHAIN {
            fail!("54001", "stack depth limit exceeded: too many operators in a row");
        }
        Ok(())
    }

    fn comparison(&mut self) -> Res<Expr> {
        self.level(Self::comparison_level)
    }

    fn comparison_level(&mut self) -> Res<Expr> {
        let mut left = self.other()?;
        loop {
            self.link()?;
            if let Some(op) = comparison(self.peek(0).kind) {
                self.pos += 1;
                let right = self.operand()?;
                left = compare(op, left, right)?;
                continue;
            }
            if self.eat(Tok::ColonColon) {
                // `a IS NULL::int` is about all of it, and so is `a IN (1, 2)::text`.
                left = self.cast_here(left)?;
                continue;
            }
            if !self.at(Tok::Ident) {
                return Ok(left);
            }
            if self.eat_word("OPERATOR") {
                self.expect(Tok::LParen)?;
                if self.at(Tok::Ident) {
                    self.name()?;
                    self.expect(Tok::Dot)?;
                }
                let kind = self.peek(0).kind;
                self.pos += 1;
                self.expect(Tok::RParen)?;
                if let Some(op) = comparison(kind) {
                    let right = self.operand()?;
                    left = compare(op, left, right)?;
                    continue;
                }
                let right = self.other()?;
                left = match kind {
                    Tok::Plus => Expr::bin(BinOp::Add, left, right),
                    Tok::Minus => Expr::bin(BinOp::Sub, left, right),
                    Tok::Star => Expr::bin(BinOp::Mul, left, right),
                    Tok::Slash => Expr::bin(BinOp::Div, left, right),
                    Tok::Percent => Expr::bin(BinOp::Mod, left, right),
                    kind => operator(kind, left, right).ok_or_else(|| self.unexpected())?,
                };
            } else if self.eat_word("COLLATE") {
                self.table_name()?;
            } else if self.eat_word("OVERLAPS") {
                left = self.overlaps(left)?;
            } else if self.eat_word("IS") {
                left = self.is(left)?;
            } else if self.eat_word("ISNULL") {
                left = Expr::IsNull { expr: Box::new(left), negated: false };
            } else if self.eat_word("NOTNULL") {
                left = Expr::IsNull { expr: Box::new(left), negated: true };
            } else {
                let negated = self.at_word("NOT");
                let n = usize::from(negated);
                let words = ["BETWEEN", "LIKE", "ILIKE", "IN", "SIMILAR"];
                let Some(word) = words.into_iter().find(|w| self.is_word(n, w)) else {
                    return Ok(left);
                };
                self.pos += n + 1;
                left = self.membership(left, word, negated)?;
            }
        }
    }

    /// The right side of a comparison.
    fn operand(&mut self) -> Res<Operand> {
        if self.peek(1).kind == Tok::LParen
            && let Some(word) = self.at_any(&["ANY", "SOME", "ALL"])
        {
            self.pos += 1;
            let e = if self.at_subquery() {
                Expr::Subquery(self.subquery()?)
            } else {
                self.expect(Tok::LParen)?;
                let e = self.expr()?;
                self.expect(Tok::RParen)?;
                e
            };
            return Ok(if word == "ALL" { Operand::All(e) } else { Operand::Any(e) });
        }
        self.other().map(Operand::Plain)
    }

    /// Behind IS.
    fn is(&mut self, left: Expr) -> Res<Expr> {
        let negated = self.eat_word("NOT");
        if self.eat_word("NULL") || self.eat_word("UNKNOWN") {
            return Ok(Expr::IsNull { expr: Box::new(left), negated });
        }
        if let Some(word) = self.at_any(&["TRUE", "FALSE"]) {
            self.pos += 1;
            let same = Expr::bin(BinOp::Eq, left, Expr::Lit(Value::Bool(word == "TRUE")));
            return Ok(negate_if(negated, or_false(same)));
        }
        if self.eat_word("NORMALIZED") {
            return Ok(Expr::call(Func::IsNormalized, "is_normalized", vec![left]));
        }
        self.expect_words(&["DISTINCT", "FROM"])?;
        let right = self.other()?;
        // Equal, or both NULL.
        let same = |left: Expr, right: Expr| {
            let null = |e: &Expr| Expr::IsNull { expr: Box::new(e.clone()), negated: false };
            let both = Expr::bin(BinOp::And, null(&left), null(&right));
            Expr::call(Func::Coalesce, "coalesce", vec![Expr::bin(BinOp::Eq, left, right), both])
        };
        let all = match (left, right) {
            (Expr::Row(l), Expr::Row(r)) => {
                if l.len() != r.len() {
                    fail!("42601", "unequal number of entries in row expressions");
                }
                balanced(BinOp::And, l.into_iter().zip(r).map(|(l, r)| same(l, r)).collect())
            }
            (left, right) => same(left, right),
        };
        Ok(negate_if(!negated, all))
    }

    /// `(from, to) OVERLAPS (from, to)`
    fn overlaps(&mut self, left: Expr) -> Res<Expr> {
        let (Expr::Row(mut a), Expr::Row(b)) = (left, self.other()?) else { return Err(self.unexpected()) };
        if (a.len(), b.len()) != (2, 2) {
            fail!("42601", "wrong number of parameters on a side of OVERLAPS expression");
        }
        a.extend(b);
        Ok(Expr::call(Func::Periods, "overlaps", a))
    }

    fn membership(&mut self, left: Expr, word: &str, negated: bool) -> Res<Expr> {
        let expr = Box::new(left);
        Ok(match word {
            "BETWEEN" => {
                let symmetric = self.eat_word("SYMMETRIC");
                self.eat_word("ASYMMETRIC");
                let mut lo = self.other()?;
                self.expect_word("AND")?;
                let mut hi = self.other()?;
                if symmetric {
                    let both = vec![lo, hi];
                    lo = Expr::call(Func::Least, "least", both.clone());
                    hi = Expr::call(Func::Greatest, "greatest", both);
                }
                Expr::Between { parts: Box::new([*expr, lo, hi]), negated }
            }
            "SIMILAR" => {
                self.expect_word("TO")?;
                let mut args = vec![*expr, self.other()?];
                if self.eat_word("ESCAPE") {
                    args.push(self.other()?);
                }
                negate_if(negated, Expr::call(Func::SimilarTo, "similar_to", args))
            }
            "LIKE" | "ILIKE" => {
                let no_case = word == "ILIKE";
                if self.peek(1).kind == Tok::LParen && self.at_any(&["ANY", "SOME", "ALL"]).is_some() {
                    let op = match (no_case, negated) {
                        (false, false) => BinOp::Like,
                        (false, true) => BinOp::NotLike,
                        (true, false) => BinOp::LikeNoCase,
                        (true, true) => BinOp::NotLikeNoCase,
                    };
                    let right = self.operand()?;
                    return compare(op, *expr, right);
                }
                let mut pat = self.other()?;
                if self.eat_word("ESCAPE") {
                    let escape = self.other()?;
                    pat = Expr::call(Func::LikeEscape, "like_escape", vec![pat, escape]);
                }
                Expr::Like { expr, pat: Box::new(pat), no_case, negated }
            }
            _ if self.at_subquery() => Expr::InSubquery { expr, query: self.subquery()?, negated },
            _ => {
                let mut items = self.in_parens(Self::expr)?;
                match items.pop() {
                    // `IN ((SELECT ..))`
                    Some(Expr::Subquery(query)) if items.is_empty() => Expr::InSubquery { expr, query, negated },
                    last => {
                        items.extend(last);
                        Expr::InList { expr, items, negated }
                    }
                }
            }
        })
    }

    /// Operators without a place of their own: `||`, `->`, `@>` and the like.
    fn other(&mut self) -> Res<Expr> {
        self.level(Self::other_level)
    }

    fn other_level(&mut self) -> Res<Expr> {
        // `|/ 4`, `||/ 27` and `@ -5` stand in front of their operand, as does `~`.
        let before = match self.peek(0).kind {
            Tok::Root => Some((Func::Sqrt, "sqrt")),
            Tok::CubeRoot => Some((Func::Cbrt, "cbrt")),
            Tok::At => Some((Func::Abs, "abs")),
            Tok::Tilde => Some((Func::BitNot, "?column?")),
            _ => None,
        };
        let mut left = match before {
            Some((func, name)) => {
                self.pos += 1;
                Expr::call(func, name, vec![self.sum()?])
            }
            None => self.sum()?,
        };
        loop {
            self.link()?;
            let op = self.peek(0).kind;
            if !is_operator(op) {
                return Ok(left);
            }
            self.pos += 1;
            let right = self.sum()?;
            left = operator(op, left, right).ok_or_else(|| self.unexpected())?;
        }
    }

    fn sum(&mut self) -> Res<Expr> {
        self.level(Self::sum_level)
    }

    fn sum_level(&mut self) -> Res<Expr> {
        let mut left = self.product()?;
        loop {
            self.link()?;
            let op = match self.peek(0).kind {
                Tok::Plus => BinOp::Add,
                Tok::Minus => BinOp::Sub,
                _ => return Ok(left),
            };
            self.pos += 1;
            left = Expr::bin(op, left, self.product()?);
        }
    }

    fn product(&mut self) -> Res<Expr> {
        self.level(Self::product_level)
    }

    fn product_level(&mut self) -> Res<Expr> {
        let mut left = self.power()?;
        loop {
            self.link()?;
            let op = match self.peek(0).kind {
                Tok::Star => BinOp::Mul,
                Tok::Slash => BinOp::Div,
                Tok::Percent => BinOp::Mod,
                _ => return Ok(left),
            };
            self.pos += 1;
            left = Expr::bin(op, left, self.power()?);
        }
    }

    /// `a ^ b`, and behind a time the zone in which it is meant.
    fn power(&mut self) -> Res<Expr> {
        let mut left = self.unary()?;
        loop {
            self.link()?;
            if self.eat(Tok::Caret) {
                left = Expr::call(Func::Power, "?column?", vec![left, self.unary()?]);
            } else if self.at_word("AT") && self.is_word(1, "TIME") && self.is_word(2, "ZONE") {
                self.pos += 3;
                left = Expr::call(Func::Timezone, "timezone", vec![self.unary()?, left]);
            } else if self.at_word("AT") && self.is_word(1, "LOCAL") {
                self.pos += 2;
                left = Expr::call(Func::Timezone, "timezone", vec![Expr::Lit(Value::text("UTC")), left]);
            } else if self.at_word("COLLATE") {
                self.pos += 1;
                self.table_name()?;
            } else {
                return Ok(left);
            }
        }
    }

    fn unary(&mut self) -> Res<Expr> {
        let mut negative = false;
        while self.at(Tok::Minus) || self.at(Tok::Plus) {
            negative ^= self.at(Tok::Minus);
            self.pos += 1;
        }
        let e = self.postfix()?;
        if !negative {
            return Ok(e);
        }
        Ok(match e {
            Expr::Lit(Value::Int(n)) if n != i64::MIN => Expr::int(-n),
            Expr::Lit(Value::Num(s)) => {
                let d = Dec::parse(s.as_bytes()).unwrap_or(Dec::ZERO).negate();
                // -9223372036854775808 only fits with its sign.
                match d.to_i64() {
                    Some(n) if d.scale == 0 => Expr::int(n),
                    _ => Expr::Lit(Value::num(&d)),
                }
            }
            e => Expr::Neg(Box::new(e)),
        })
    }

    /// Behind `ARRAY`: `[1, 2]`, or `[[1, 2], [3, 4]]`.
    fn array_items(&mut self) -> Res<Expr> {
        stack::check()?;
        self.expect(Tok::LBracket)?;
        let one = |p: &mut Self| if p.at(Tok::LBracket) { p.array_items() } else { p.expr() };
        let items = if self.at(Tok::RBracket) { Vec::new() } else { self.list(one)? };
        self.expect(Tok::RBracket)?;
        Ok(Expr::call(Func::ArrayLit, "array", items))
    }

    /// A cast to the type that stands here.
    fn cast_here(&mut self, e: Expr) -> Res<Expr> {
        let qualified = self.is_word(0, "pg_catalog") && self.peek(1).kind == Tok::Dot;
        let word = if qualified { 2 } else { 0 };
        let regs = [
            ("regclass", Func::Regclass),
            ("regtype", Func::Regtype),
            ("regprocedure", Func::Regproc),
            ("regproc", Func::Regproc),
            ("regnamespace", Func::Regnamespace),
            ("regoperator", Func::Regoper),
            ("regoper", Func::Regoper),
        ];
        // `"regclass"` in quotes is the same.
        let quoted = |t: Token, name: &str| {
            t.kind == Tok::QuotedIdent && self.src[t.start..t.end].eq_ignore_ascii_case(name.as_bytes())
        };
        let reg = regs.into_iter().find(|r| self.is_word(word, r.0) || quoted(self.peek(word), r.0));
        if reg.is_some_and(|r| r.1 == Func::Regclass) {
            // In front of the type stands `::` or AS.
            self.mention_in(self.pos.saturating_sub(2), &e);
        }
        let t = self.type_name()?;
        Ok(match reg.filter(|r| t.decl.trim_matches('"').is_empty() || t.decl.trim_matches('"') == r.0) {
            Some((name, f)) => Expr::call(f, name, vec![e]),
            None => cast(e, &t),
        })
    }

    fn postfix(&mut self) -> Res<Expr> {
        let in_parens = self.at(Tok::LParen);
        let mut e = self.primary()?;
        loop {
            self.link()?;
            if self.eat(Tok::ColonColon) {
                e = self.cast_here(e)?;
            } else if self.eat(Tok::LBracket) {
                let open = Expr::Lit(Value::Null);
                let from = if self.at(Tok::Colon) { open.clone() } else { self.expr()? };
                if self.eat(Tok::Colon) {
                    let to = if self.at(Tok::RBracket) { open } else { self.expr()? };
                    self.expect(Tok::RBracket)?;
                    e = Expr::call(Func::ArraySlice, "array_slice", vec![e, from, to]);
                    continue;
                }
                self.expect(Tok::RBracket)?;
                e = Expr::call(Func::ArrayElem, "array_elem", vec![e, from]);
            } else if in_parens && self.at(Tok::Dot) && self.peek(1).kind != Tok::Dot {
                self.pos += 1;
                let name = if self.eat(Tok::Star) { "*".to_owned() } else { self.name()? };
                e = match e {
                    // `(t).name` and `($1).name`, where that is a name
                    Expr::Col { table: None, name: table } => Expr::Col { table: Some(table), name },
                    e => Expr::call(Func::Field, &name, vec![e]),
                };
            } else {
                return Ok(e);
            }
        }
    }

    fn primary(&mut self) -> Res<Expr> {
        let t = self.peek(0);
        match t.kind {
            Tok::Int => {
                self.pos += 1;
                Ok(Expr::int(t.num))
            }
            Tok::Num => {
                self.pos += 1;
                let Some(n) = canonical_numeric(&self.src[t.start..t.end]) else {
                    fail!("42601", "trailing junk after numeric literal at or near \"{}\"", self.raw(t)?);
                };
                Ok(Expr::Lit(Value::Num(n.into())))
            }
            Tok::Str | Tok::EscStr => Ok(Expr::Lit(Value::Text(self.text()?))),
            Tok::Param => {
                self.pos += 1;
                match usize::try_from(t.num - 1) {
                    Ok(_) if self.named => Ok(Expr::col(None, &format!("${}", t.num))),
                    Ok(n) => Ok(Expr::Param(n)),
                    Err(_) => Err(pg_err("42P02", "there is no parameter $0")),
                }
            }
            Tok::Star => {
                self.pos += 1;
                Ok(Expr::Star)
            }
            Tok::LParen if self.at_subquery() => Ok(Expr::Subquery(self.subquery()?)),
            Tok::LParen => {
                self.pos += 1;
                let mut e = self.expr()?;
                if self.at(Tok::Comma) {
                    let mut items = vec![e];
                    while self.eat(Tok::Comma) {
                        items.push(self.expr()?);
                    }
                    self.expect(Tok::RParen)?;
                    return Ok(Expr::Row(items));
                }
                // `((SELECT ..) UNION SELECT ..)`
                if self.at_any(&["UNION", "INTERSECT", "EXCEPT"]).is_some()
                    && let Expr::Subquery(query) = e
                {
                    let mut s = self.parenthesized(query);
                    self.select_end(&mut s)?;
                    e = Expr::Subquery(Arc::new(s));
                }
                self.expect(Tok::RParen)?;
                Ok(e)
            }
            Tok::Ident => match self.keyword()? {
                Some(e) => Ok(e),
                None => self.named(),
            },
            Tok::QuotedIdent => self.named(),
            _ => Err(self.unexpected()),
        }
    }

    /// Expressions that begin with a word and have a syntax of their own.
    fn keyword(&mut self) -> Res<Option<Expr>> {
        let t = self.peek(0);
        if !may_be_special(&self.src[t.start..t.end]) {
            return Ok(None);
        }
        let word = self.raw(t)?.to_ascii_uppercase();
        let next = self.peek(1).kind;
        let text_next = matches!(next, Tok::Str | Tok::EscStr);
        // `date '2024-01-01'`, `timestamp with time zone '..'`, `numeric '1.5'`
        let zoned =
            matches!(word.as_str(), "TIMESTAMP" | "TIME") && (self.is_word(1, "WITH") || self.is_word(1, "WITHOUT"));
        let typed = text_next
            && matches!(
                word.as_str(),
                "DATE"
                    | "TIMESTAMP"
                    | "TIMESTAMPTZ"
                    | "TIME"
                    | "TIMETZ"
                    | "NUMERIC"
                    | "DECIMAL"
                    | "INTEGER"
                    | "INT"
                    | "BIGINT"
                    | "SMALLINT"
                    | "FLOAT8"
                    | "REAL"
                    | "BOOLEAN"
                    | "BOOL"
                    | "TEXT"
                    | "UUID"
                    | "JSON"
                    | "JSONB"
                    | "INET"
                    | "CIDR"
                    | "BYTEA"
                    | "INT4"
                    | "INT8"
                    | "INT2"
                    | "FLOAT4"
                    | "VARCHAR"
                    | "MACADDR"
            );
        if typed || zoned {
            let t = self.type_name()?;
            let value = Expr::Lit(Value::Text(self.text()?));
            let e = cast(value, &t);
            // The value is the same for every row.
            return Ok(Some(match (&e, constant(&e)) {
                (Expr::Cast { .. }, Some(v)) => Expr::Lit(v),
                (Expr::Cast { expr, ty }, None) if let Expr::Lit(v) = &**expr => Expr::Lit(coerce(v.clone(), *ty)?),
                _ => e,
            }));
        }
        let call = |func, name: &str, args| Ok(Some(Expr::call(func, name, args)));
        self.pos += 1;
        match word.as_str() {
            "NULL" => return Ok(Some(Expr::Lit(Value::Null))),
            "TRUE" => return Ok(Some(Expr::Lit(Value::Bool(true)))),
            "FALSE" => return Ok(Some(Expr::Lit(Value::Bool(false)))),
            "DEFAULT" => return Ok(Some(Expr::Default)),
            "INTERVAL" if text_next => {
                let text = self.text()?;
                let bare = |t: &str| t.bytes().all(|c| c.is_ascii_digit() || b"+-.".contains(&c));
                let mut full = None;
                // `interval '3' day`: the unit stands behind the number.
                if let Some(unit) = self.at_any(&["YEAR", "MONTH", "DAY", "HOUR", "MINUTE", "SECOND"]) {
                    self.pos += 1;
                    let raw = text.as_str().trim_ascii();
                    if self.eat_word("TO") {
                        self.pos += 1;
                    } else if !raw.is_empty() && bare(raw) && !raw[1..].contains('-') {
                        full = Some(format!("{raw} {unit}"));
                    }
                    if self.at(Tok::LParen) {
                        self.skip_parens()?;
                    }
                }
                let text = full.map_or(Value::Text(text), Value::text);
                return Ok(Some(Expr::Lit(apply_rule(text, Rule::Interval, true)?)));
            }
            "ROW" if next == Tok::LParen => return Ok(Some(Expr::Row(self.in_parens(Self::expr)?))),
            "OVERLAY" if next == Tok::LParen => {
                self.pos += 1;
                let mut args = vec![self.expr()?];
                for word in ["PLACING", "FROM", "FOR"] {
                    if args.is_empty() || self.eat_word(word) || word != "FOR" && self.eat(Tok::Comma) {
                        args.push(self.expr()?);
                    }
                }
                self.expect(Tok::RParen)?;
                return call(Func::Overlay, "overlay", args);
            }
            "CASE" => return self.case().map(Some),
            "ARRAY" if next == Tok::LBracket => {
                return self.array_items().map(Some);
            }
            "ARRAY" if next == Tok::LParen => {
                return call(Func::ArraySubquery, "array", vec![Expr::Subquery(self.subquery()?)]);
            }
            "EXISTS" if next == Tok::LParen => {
                return Ok(Some(Expr::Exists { query: self.subquery()?, negated: false }));
            }
            _ if next != Tok::LParen => {
                self.pos -= 1;
                return Ok(None);
            }
            "CAST" => {
                self.pos += 1;
                let e = self.expr()?;
                self.expect_word("AS")?;
                let e = self.cast_here(e)?;
                self.expect(Tok::RParen)?;
                return Ok(Some(e));
            }
            "EXTRACT" => {
                self.pos += 1;
                let field = if self.at_text() { self.text()? } else { self.name()?.into() };
                self.expect_word("FROM")?;
                let from = self.expr()?;
                self.expect(Tok::RParen)?;
                return call(Func::Extract, "extract", vec![Expr::Lit(Value::Text(field)), from]);
            }
            "POSITION" => {
                self.pos += 1;
                let part = self.sum()?;
                self.expect_word("IN")?;
                let whole = self.expr()?;
                self.expect(Tok::RParen)?;
                return call(Func::Strpos, "position", vec![whole, part]);
            }
            "SUBSTRING" => {
                self.pos += 1;
                let mut args = vec![self.other()?];
                if self.eat_word("FROM") {
                    args.push(self.expr()?);
                    if self.eat_word("FOR") {
                        args.push(self.expr()?);
                    }
                } else if self.eat_word("FOR") {
                    args.extend([Expr::int(1), self.expr()?]);
                } else {
                    while self.eat(Tok::Comma) {
                        args.push(self.expr()?);
                    }
                }
                if self.eat_word("SIMILAR") {
                    args.push(self.expr()?);
                    self.expect_word("ESCAPE")?;
                    args.push(self.expr()?);
                    self.expect(Tok::RParen)?;
                    return call(Func::SubstringSimilar, "substring", args);
                }
                self.expect(Tok::RParen)?;
                return call(Func::Substring, "substring", args);
            }
            "TRIM" => {
                self.pos += 1;
                let (func, name) = if self.eat_word("LEADING") {
                    (Func::Ltrim, "ltrim")
                } else if self.eat_word("TRAILING") {
                    (Func::Rtrim, "rtrim")
                } else {
                    self.eat_word("BOTH");
                    (Func::Btrim, "btrim")
                };
                let mut args = if self.at_word("FROM") { Vec::new() } else { self.list(Self::expr)? };
                if self.eat_word("FROM") {
                    args.insert(0, self.expr()?);
                }
                self.expect(Tok::RParen)?;
                return call(func, name, args);
            }
            _ => {}
        }
        self.pos -= 1;
        Ok(None)
    }

    fn case(&mut self) -> Res<Expr> {
        let operand = if self.at_word("WHEN") { None } else { Some(self.expr()?) };
        let mut whens = Vec::new();
        while self.eat_word("WHEN") {
            let when = self.expr()?;
            self.expect_word("THEN")?;
            whens.push((when, self.expr()?));
        }
        if whens.is_empty() {
            return Err(self.unexpected());
        }
        let other = if self.eat_word("ELSE") { Some(self.expr()?) } else { None };
        self.expect_word("END")?;
        Ok(Expr::Case(Box::new(Case { operand, whens, other })))
    }

    /// A column or a function call.
    fn named(&mut self) -> Res<Expr> {
        let from = self.pos;
        let quoted = self.at(Tok::QuotedIdent);
        let mut name = self.name()?;
        let mut table = None;
        // `a..b` is a range in PL/pgSQL.
        while self.at(Tok::Dot) && self.peek(1).kind != Tok::Dot {
            self.pos += 1;
            if self.eat(Tok::Star) {
                // `NEW.*` as a value
                return Ok(Expr::Col { table: Some(name), name: "*".to_owned() });
            }
            // `schema.table.column`
            table = Some(std::mem::replace(&mut name, self.name()?));
        }
        if self.at(Tok::LParen) {
            if self.mentions.is_some() {
                let full = table.as_ref().map_or(name.clone(), |s| format!("{s}.{name}"));
                self.mention(Naming::Function, from, self.pos, &full);
            }
            return self.function(table, name);
        }
        // Functions that are called without parentheses.
        if table.is_none() && !quoted {
            let func = match name.as_str() {
                "current_user" | "session_user" | "user" | "current_role" => Some(Func::CurrentUser),
                "current_catalog" => Some(Func::CurrentDatabase),
                "current_schema" => Some(Func::CurrentSchema),
                _ => None,
            };
            if let Some(f) = func {
                return Ok(Expr::call(f, if name == "current_role" { "current_user" } else { &name }, Vec::new()));
            }
        }
        Ok(Expr::Col { table, name })
    }

    /// The arguments of a function and what can stand behind them.
    fn function(&mut self, schema: Option<String>, name: String) -> Res<Expr> {
        self.expect(Tok::LParen)?;
        let begin = self.pos;
        let distinct = self.eat_word("DISTINCT");
        self.eat_word("ALL");
        let star = self.eat(Tok::Star);
        let (mut args, mut names) = (Vec::new(), Vec::new());
        if !star && !self.at(Tok::RParen) && !self.at_word("ORDER") {
            args = self.list(|p| {
                if p.eat_word("VARIADIC") {
                    let array = p.expr()?;
                    return Ok(Expr::call(Func::Variadic, "variadic", vec![array]));
                }
                if matches!(p.peek(0).kind, Tok::Ident | Tok::QuotedIdent) && p.peek(1).kind == Tok::Assign {
                    names.push(p.name()?);
                    p.pos += 1;
                }
                p.expr()
            })?;
        }
        let mut more = More { order: self.order_by()?, ..More::default() };
        self.expect(Tok::RParen)?;
        // Extensions of PostgreSQL have their functions in `public`; here they are built in.
        let built_in = schema.as_deref().is_none_or(|s| matches!(s, "pg_catalog" | "public" | "information_schema"));
        let func = if built_in { Func::named(&name) } else { Func::Unknown };
        // Functions that somebody made are looked up by their full name.
        let name = match schema {
            Some(s) if func == Func::Unknown => format!("{s}.{name}"),
            _ => name,
        };
        if matches!(func, Func::Nextval | Func::Currval | Func::Setval)
            && let Some(first) = args.first()
        {
            self.mention_in(begin, first);
            if let Some(last) = self.mentions.as_mut().and_then(|all| all.last_mut())
                && last.from + 1 >= self.tokens[begin].start
            {
                last.bare = last.of == Naming::InLiteral && matches!(first, Expr::Lit(_));
            }
        }
        if func == Func::Unknown && !names.is_empty() {
            let first = args.len() - names.len();
            let named = |(i, a): (usize, Expr)| match i.checked_sub(first) {
                Some(k) => Expr::call(Func::NamedArg, &names[k], vec![a]),
                None => a,
            };
            args = args.into_iter().enumerate().map(named).collect();
        } else if !names.is_empty() {
            args = named_arguments(func, &name, args, &names)?;
        }
        if self.at_word("WITHIN") && self.is_word(1, "GROUP") {
            self.pos += 2;
            self.expect(Tok::LParen)?;
            more.order = self.order_by()?;
            more.within = true;
            self.expect(Tok::RParen)?;
        }
        if self.at_word("FILTER") && self.peek(1).kind == Tok::LParen {
            self.pos += 2;
            self.expect_word("WHERE")?;
            more.filter = Some(self.expr()?);
            self.expect(Tok::RParen)?;
        }
        if self.at_word("IGNORE") && self.is_word(1, "NULLS") {
            fail!("0A000", "IGNORE NULLS is not supported");
        }
        if self.at_word("OVER") && matches!(self.peek(1).kind, Tok::LParen | Tok::Ident | Tok::QuotedIdent) {
            self.pos += 1;
            more.over = Some(self.window()?);
        }
        let plain = more.order.is_empty() && more.filter.is_none() && more.over.is_none() && !more.within;
        let more = (!plain).then(|| Box::new(more));
        Ok(Expr::Call(Box::new(Call { func, name, args, distinct, star, more })))
    }
}

/// Arguments that are given by their names, in the order of the function.
fn named_arguments(func: Func, name: &str, args: Vec<Expr>, names: &[String]) -> Res<Vec<Expr>> {
    let order: &[&str] = match func {
        Func::MakeInterval => &["years", "months", "weeks", "days", "hours", "mins", "secs"],
        _ => fail!("0A000", "named arguments of function {name} are not supported by bloodpg"),
    };
    let first = args.len() - names.len();
    let mut out = vec![Expr::int(0); order.len()];
    for (i, a) in args.into_iter().enumerate() {
        let at = match i.checked_sub(first) {
            None => Some(i),
            Some(k) => order.iter().position(|o| *o == names[k]),
        };
        match at.and_then(|at| out.get_mut(at)) {
            Some(x) => *x = a,
            None => fail!("42883", "function {name} does not exist with these arguments"),
        }
    }
    Ok(out)
}

fn is_operator(t: Tok) -> bool {
    use Tok::*;
    matches!(
        t,
        Concat
            | Arrow
            | ArrowText
            | Contains
            | ContainedBy
            | PathArrow
            | PathArrowText
            | PathMinus
            | HasKey
            | HasAny
            | HasAll
            | Overlaps
            | And
            | Pipe
            | Hash
            | ShiftLeft
            | ShiftRight
            | StartsWith
    )
}

fn operator(t: Tok, left: Expr, right: Expr) -> Option<Expr> {
    let (func, args) = match t {
        Tok::Concat => return Some(Expr::bin(BinOp::Concat, left, right)),
        Tok::ContainedBy => (Func::Contains, vec![right, left]),
        t => {
            let func = match t {
                Tok::Arrow => Func::JsonGet,
                Tok::ArrowText => Func::JsonText,
                Tok::Contains => Func::Contains,
                Tok::PathArrow => Func::JsonPath,
                Tok::PathArrowText => Func::JsonPathText,
                Tok::PathMinus => Func::JsonRemovePath,
                Tok::HasKey => Func::JsonHasKey,
                Tok::HasAny => Func::JsonHasAny,
                Tok::HasAll => Func::JsonHasAll,
                Tok::Overlaps => Func::Overlaps,
                Tok::And => Func::BitAnd,
                Tok::Pipe => Func::BitOr,
                Tok::Hash => Func::BitXor,
                Tok::ShiftLeft => Func::ShiftLeft,
                Tok::ShiftRight => Func::ShiftRight,
                Tok::StartsWith => Func::StartsWith,
                _ => return None,
            };
            (func, vec![left, right])
        }
    };
    Some(Expr::call(func, "?column?", args))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(sql: &str) -> Stmt {
        let mut all = parse(sql.as_bytes()).unwrap_or_else(|e| panic!("{sql}: {e}"));
        assert_eq!(all.len(), 1, "{sql}");
        all.remove(0)
    }

    fn show(e: &Expr) -> String {
        match e {
            Expr::Lit(v) => format!("{v:?}"),
            Expr::Col { table, name } => table.as_ref().map_or(name.clone(), |t| format!("{t}.{name}")),
            Expr::Bin { op, left, right } => format!("({} {op:?} {})", show(left), show(right)),
            Expr::Not(x) => format!("!{}", show(x)),
            Expr::Neg(x) => format!("-{}", show(x)),
            Expr::Call(c) => format!("{:?}({})", c.func, c.args.iter().map(show).collect::<Vec<_>>().join(", ")),
            Expr::Cast { expr, ty } => format!("{}::{ty:?}", show(expr)),
            other => format!("{other:?}"),
        }
    }

    fn e(s: &str) -> String {
        show(&parse_expr(s).unwrap_or_else(|e| panic!("{s}: {e}")))
    }

    #[test]
    fn precedence() {
        assert_eq!(e("1 + 2 * 3"), "(Int(1) Add (Int(2) Mul Int(3)))");
        assert_eq!(e("a or b and not c = 1"), "(a Or (b And !(c Eq Int(1))))");
        assert_eq!(e("-a + -5"), "(-a Add Int(-5))");
        assert_eq!(e("-9223372036854775808"), format!("Int({})", i64::MIN));
        assert_eq!(e("- -1.50"), "Num(\"1.50\")");
        assert_eq!(e("t.a || 'x'::text"), "(t.a Concat Text(\"x\")::Text)");
        assert_eq!(e("a is not true"), "!Coalesce((a Eq Bool(true)), Bool(false))");
        assert_eq!(e("position('a' in b)"), "Strpos(b, Text(\"a\"))");
        assert_eq!(e("trim(leading 'x' from b)"), "Ltrim(b, Text(\"x\"))");
        assert_eq!(e("pg_catalog.lower(a)"), "Lower(a)");
        assert_eq!(e("not not not a"), "!a");
        assert_eq!(e("$$it's$$"), "Text(\"it's\")");
    }

    #[test]
    fn membership() {
        for (sql, want) in [
            ("a = any($1)", "CmpAny"),
            ("a = any(select 1)", "InSubquery"),
            ("a <> all(select 1)", "InSubquery"),
            ("a in ((select 1))", "InSubquery"),
            ("a in (1, 2)", "InList"),
            ("a not between 1 and 2 and b", "Bin"),
            ("a not ilike 'x'", "Like"),
            ("exists (select 1)", "Exists"),
            ("not exists (select 1)", "Exists"),
            ("(select 1)", "Subquery"),
            ("((select 1) + 1)", "Bin"),
            ("((select 1) union (select 2))", "Subquery"),
            ("exists ((select 1))", "Exists"),
        ] {
            assert!(format!("{:?}", parse_expr(sql).unwrap()).starts_with(want), "{sql}");
        }
        assert!(parse_expr("a < all(select 1)").is_ok() && parse_expr("any(a)").is_ok());
    }

    /// A word that the list lacks would be read as a name.
    /// What is in parentheses in FROM can be a query or joins. Trying both at every level would never end.
    #[test]
    fn nested_parentheses_are_read_once() {
        let begin = std::time::Instant::now();
        let kinds =
            ["((select * from ", "lateral ((select * from ", "((select 1) a join ", "(select 1 union select * from (("];
        for open in kinds {
            for end in ["", "t", "t x) y"] {
                assert!(parse(format!("select * from {}{end}", open.repeat(60)).as_bytes()).is_err());
            }
        }
        let sql = format!("select * from {}t{}", "((select * from ".repeat(40), ") a join b on true)".repeat(40));
        assert!(parse(sql.as_bytes()).is_ok());
        assert!(begin.elapsed().as_secs() < 5, "{:?}", begin.elapsed());
    }

    #[test]
    fn all_special_words_are_listed() {
        let source = include_str!("parser.rs");
        let body = source.split_once("fn keyword(&mut self)").unwrap().1.split_once("fn case(&mut self)").unwrap().0;
        let inside = |l: &&str| {
            !["eat_word", "at_word", "expect_word", "is_word", "at_any", "for word in"].iter().any(|w| l.contains(w))
        };
        let words = body.lines().filter(inside).flat_map(|l| l.split('"').skip(1).step_by(2));
        let words: Vec<&str> =
            words.filter(|w| w.len() > 1 && w.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())).collect();
        assert!(words.len() >= SPECIAL.len());
        for w in words {
            assert!(SPECIAL.contains(&w), "{w}");
        }
        assert!(SPECIAL.iter().all(|w| may_be_special(w.to_lowercase().as_bytes())));
        assert!(
            !may_be_special(b"")
                && !may_be_special(b"o")
                && !may_be_special(b"line")
                && !may_be_special("ß".as_bytes())
        );
    }

    #[test]
    fn statements() {
        for sql in [
            "select",
            "select 1;",
            "with a as (select 1), b as (select 2) select * from a, b where a.x = b.y",
            "select distinct on (a) a, b c, t.* from t as u left join v using (a, b) where x group by 1 having y order by 1 desc nulls last, 2 limit 5 offset 2 rows",
            "select * from (select 1) s cross join lateral (select 2) q join generate_series(1, 3) g(n) on true for update of s",
            "(select 1 order by 1) union all select 2 except (select 3) order by 1 limit 1",
            "select a from t offset 5 limit 3",
            "insert into t default values returning *",
            "insert into t (a, b) values (1, default), (2, 3) on conflict (a) do update set b = excluded.b where t.b < 3 returning a as x",
            "insert into t select * from u on conflict do nothing",
            "insert into t (select 1)",
            "update only t as x set a = 1, b = o.b from o where o.id = x.id returning x.a",
            "delete from t x where a = 1",
            "create table if not exists public.t (id bigserial primary key, a varchar(10) not null default 'x', b numeric(8, 2) check (b > 0) references o (id) on delete set null match full, constraint u unique (a, b), foreign key (b) references o on update no action)",
            "create unique index concurrently on t using btree (a desc nulls last, b) where a > 3",
            "alter table t alter column a type varchar(20) using a::varchar(20)",
            "alter table only t add constraint t_pkey primary key (id)",
            "alter table t drop a",
            "copy t (a, b) from stdin with (format text, delimiter ',')",
            "set local time zone 'UTC'",
            "set session characteristics as transaction isolation level repeatable read, read only",
            "start transaction isolation level read uncommitted",
            "explain (analyze, costs off) select 1",
            "vacuum (full) t",
            "truncate t, u restart identity cascade",
            "release savepoint a",
            "with recursive a(n) as (select 1 union all select n + 1 from a) select n from a limit 3",
            "select count(*) filter (where a), rank() over (w rows 2 preceding) from t window w as (order by b)",
            "select * from t for update of t skip locked",
            "copy (select 1) to stdout (format csv, header, force_quote *)",
            "alter table t alter a type int using b::int, add constraint c foreign key (a) references u on delete cascade",
            "select extract(epoch from now()), cast(a as int), a::int[], b[1], case a when 1 then 2 else 3 end, interval '1 day', date '2024-01-01', array[1, 2], current_date from t",
        ] {
            one(sql);
        }
        for (sql, code) in [
            ("select from where", "42601"),
            ("select 1 2", "42601"),
            ("selec 1", "42601"),
            ("insert into t values (1", "42601"),
            ("create table t (a int primary key, b int primary key)", "42P16"),
            ("create table t (a int, a int)", "42701"),
            ("case when", "42601"),
            ("select case when", "42601"),
            ("select $0", "42P02"),
            ("create table t (a int) partition by range (a)", "0A000"),
        ] {
            assert_eq!(parse(sql.as_bytes()).map(|_| "no error").map_err(|e| e.code), Err(code), "{sql}");
        }
    }

    #[test]
    fn details_of_definitions() {
        let Stmt::CreateTable(t) = one(
            "create table t (a int, b text default 'it''s' || 'x', c timestamptz default now(), d numeric(5) default '1.5'::numeric(5,2), e int default nextval('s'::regclass), primary key (a, b))",
        ) else {
            panic!()
        };
        let (cols, keys) = (t.cols.iter().map(|c| &c.def).collect::<Vec<_>>(), &t.keys);
        assert_eq!((cols[1].default_expr.as_str(), cols[2].default_expr.as_str()), ("'it''s' || 'x'", "now()"));
        assert_eq!(
            (cols[3].decl(), cols[3].default.to_text().as_str(), cols[4].default_expr.as_str()),
            ("numeric(5,0)", "1.50", "nextval('s'::regclass)")
        );
        assert!(keys[0].primary && keys[0].cols == ["a", "b"]);
        let Stmt::CreateIndex { name, pred, .. } = one("create index on t (a) where b = 'x y' and \"c\" > 1;") else {
            panic!()
        };
        assert_eq!((name.as_str(), pred.as_str()), ("", "b = 'x y' and \"c\" > 1"));
        let Stmt::Set { name, value, .. } = one("set search_path = a, 'b c', \"d\"") else { panic!() };
        assert_eq!((name.as_str(), value.as_str()), ("search_path", "a, \"b c\", d"));
        let Stmt::Select(s) = one("select 1 union select 2 order by 1 limit 3") else { panic!() };
        assert!(s.limit.is_some() && s.order_by.len() == 1 && s.next.unwrap().1.limit.is_none());
        assert_eq!(count_params(b"select $3, $1, '$9'").unwrap(), 3);
    }

    #[test]
    fn nesting_has_a_limit_but_lists_do_not() {
        let deep = format!("select {}1{}", "(".repeat(200_000), ")".repeat(200_000));
        assert_eq!(parse(deep.as_bytes()).map(|_| ()).unwrap_err().code, "54001");
        let deep = "select ".to_owned() + &"- -(".repeat(100_000);
        assert!(parse(deep.as_bytes()).is_err());
        let long = format!("select 1 where {}", vec!["a = 1"; 50_000].join(" or "));
        assert!(parse(long.as_bytes()).is_ok());
        let sum = |n: usize| format!("select {}", vec!["1"; n].join(" + "));
        assert!(stack::with_large_stack(|| parse(sum(900).as_bytes()).is_ok()).unwrap());
        assert_eq!(parse(sum(100_000).as_bytes()).map(|_| ()).unwrap_err().code, "54001");
        let rows = format!("insert into t values {}", vec!["(1 + 1, 2 * 2)"; 20_000].join(", "));
        assert!(parse(rows.as_bytes()).is_ok());
        let unions = vec!["select 1"; 300].join(" union all ");
        assert!(stack::with_large_stack(|| parse(unions.as_bytes()).is_ok()).unwrap());
    }

    /// Cutting a statement anywhere gives an error or another statement, never a panic.
    #[test]
    fn cut_statements() {
        let sql = "create table t (a int references x (y) on delete set null match full, b text); alter table t add constraint c unique using index i; update t set a = (select max(x) from y where b like 'x%') where a in (1, 2) and not exists (select 1); copy t from stdin with (delimiter '|'); set transaction isolation level serializable";
        for n in 0..sql.len() {
            let _ = parse(&sql.as_bytes()[..n]);
            let _ = parse(&sql.as_bytes()[n..]);
        }
    }
}
