//! CREATE FUNCTION, PROCEDURE and TRIGGER, and what goes with them.

use super::*;
use crate::objects::{Arg, Event, Function, Language, Mode, Timing, Trigger, Volatility};

/// What CREATE and ALTER say about a function beside its name and arguments.
#[derive(Clone, Debug, Default)]
pub struct Options {
    pub language: Option<Language>,
    pub volatility: Option<Volatility>,
    pub strict: Option<bool>,
    /// Options that are only kept to be shown, as SQL.
    pub others: Vec<String>,
    /// SET name = value, or `None` for RESET.
    pub settings: Vec<(String, Option<String>)>,
    pub body: Option<String>,
}

impl Parser<'_> {
    /// A type of an argument, a result or a variable, as SQL. `a%TYPE` and `t%ROWTYPE` stay as they are.
    pub(super) fn routine_type(&mut self) -> Res<String> {
        let from = self.pos;
        let mut n = 0;
        while matches!(self.peek(n).kind, Tok::Ident | Tok::QuotedIdent) && self.peek(n + 1).kind == Tok::Dot {
            n += 2;
        }
        if self.peek(n + 1).kind == Tok::Percent && (self.is_word(n + 2, "TYPE") || self.is_word(n + 2, "ROWTYPE")) {
            self.pos += n + 3;
            return Ok(self.source_since(from));
        }
        let t = self.type_name()?;
        if t.serial {
            fail!("42704", "type \"{}\" does not exist", self.source_since(from));
        }
        Ok(if t.decl.is_empty() { t.ty.sql_name().to_owned() } else { t.decl })
    }

    /// `(a int, OUT b text DEFAULT 'x', VARIADIC c int[])`; `named`: for DROP and the like, where defaults are missing.
    fn arguments(&mut self) -> Res<Vec<Arg>> {
        self.in_parens(|p| {
            let mut mode = None;
            let word = |p: &mut Self, mode: &mut Option<Mode>| {
                let hit = p.at_any(&["IN", "OUT", "INOUT", "VARIADIC"]);
                // `out` can also be the name of a type or an argument: then a comma or parenthesis follows.
                if let Some(w) = hit.filter(|_| !matches!(p.peek(1).kind, Tok::Comma | Tok::RParen)) {
                    p.pos += 1;
                    *mode = Some(match w {
                        "OUT" => Mode::Out,
                        "INOUT" => Mode::InOut,
                        "VARIADIC" => Mode::Variadic,
                        _ if p.eat_word("OUT") => Mode::InOut,
                        _ => Mode::In,
                    });
                }
            };
            word(p, &mut mode);
            // A name stands in front of the type if something follows that can begin a type.
            let mut name = String::new();
            let two_words = ["VARYING", "PRECISION", "WITH", "WITHOUT", "ARRAY"];
            if matches!(p.peek(0).kind, Tok::Ident | Tok::QuotedIdent)
                && matches!(p.peek(1).kind, Tok::Ident | Tok::QuotedIdent)
                && !two_words.iter().any(|w| p.is_word(1, w))
                && !p.is_word(1, "DEFAULT")
            {
                name = p.name()?;
            }
            word(p, &mut mode);
            let ty = p.routine_type()?;
            let mut default = String::new();
            if p.eat_word("DEFAULT") || p.eat(Tok::Eq) || p.eat(Tok::Assign) {
                let from = p.pos;
                p.expr()?;
                default = p.source_since(from);
            }
            Ok(Arg { mode: mode.unwrap_or(Mode::In), name, ty, default })
        })
    }

    /// The options of a function, in any order.
    fn options(&mut self) -> Res<Options> {
        let mut o = Options::default();
        loop {
            if self.eat_word("LANGUAGE") {
                let name = if self.at_text() { self.text()?.as_str().to_lowercase() } else { self.name()? };
                o.language = Some(match name.as_str() {
                    "sql" => Language::Sql,
                    "plpgsql" => Language::Plpgsql,
                    _ => {
                        return Err(pg_err("42704", format!("language \"{name}\" does not exist"))
                            .hint("bloodpg has the languages sql and plpgsql."));
                    }
                });
            } else if let Some(w) = self.at_any(&["IMMUTABLE", "STABLE", "VOLATILE"]) {
                self.pos += 1;
                o.volatility = Some(match w {
                    "IMMUTABLE" => Volatility::Immutable,
                    "STABLE" => Volatility::Stable,
                    _ => Volatility::Volatile,
                });
            } else if self.eat_word("STRICT") {
                o.strict = Some(true);
            } else if self.at_word("RETURNS") && self.is_word(1, "NULL") {
                self.pos += 2;
                self.expect_words(&["ON", "NULL", "INPUT"])?;
                o.strict = Some(true);
            } else if self.eat_word("CALLED") {
                self.expect_words(&["ON", "NULL", "INPUT"])?;
                o.strict = Some(false);
            } else if self
                .at_any(&["SECURITY", "EXTERNAL", "LEAKPROOF", "NOT", "PARALLEL", "COST", "ROWS", "WINDOW"])
                .is_some()
            {
                let from = self.pos;
                let word = self.raw(self.peek(0))?.to_ascii_uppercase();
                self.pos += 1;
                match word.as_str() {
                    "EXTERNAL" => {
                        self.expect_word("SECURITY")?;
                        self.pos += 1;
                    }
                    "SECURITY" | "NOT" | "PARALLEL" | "COST" | "ROWS" => self.pos += 1,
                    "WINDOW" => fail!("0A000", "window functions in SQL are not supported by bloodpg"),
                    _ => {}
                }
                let text = self.source_since(from);
                o.others.push(text);
            } else if self.eat_word("SET") {
                let name = self.setting_name()?;
                if self.eat_word("FROM") {
                    self.expect_word("CURRENT")?;
                    continue;
                }
                if !self.eat_word("TO") {
                    self.expect(Tok::Eq)?;
                }
                let one = |p: &mut Self| -> Res<String> {
                    if p.at_text() {
                        return Ok(p.text()?.as_str().to_owned());
                    }
                    let from = p.pos;
                    p.eat(Tok::Minus);
                    p.pos += 1;
                    Ok(p.source_since(from).trim_matches('"').to_owned())
                };
                let all = self.list(one)?;
                o.settings.push((name, Some(all.join(", "))));
            } else if self.eat_word("RESET") {
                let name = self.setting_name()?;
                o.settings.push((name, None));
            } else if self.eat_word("AS") {
                o.body = Some(self.text()?.as_str().to_owned());
                if self.eat(Tok::Comma) {
                    fail!("0A000", "functions in C are not supported by bloodpg");
                }
            } else if self.eat_word("RETURN") {
                // The body as an expression.
                let from = self.pos;
                self.expr()?;
                o.body = Some(format!("SELECT {}", self.source_since(from)));
                o.language.get_or_insert(Language::Sql);
            } else if self.at_word("BEGIN") && self.is_word(1, "ATOMIC") {
                self.pos += 2;
                let from = self.pos;
                while !self.at_word("END") {
                    if self.at(Tok::Eof) {
                        return Err(self.unexpected());
                    }
                    self.statement()?;
                    self.expect(Tok::Semi)?;
                }
                o.body = Some(self.source_since(from));
                self.pos += 1;
                o.language.get_or_insert(Language::Sql);
            } else if self.at_word("TRANSFORM") || self.at_word("SUPPORT") {
                fail!("0A000", "this option of CREATE FUNCTION is not supported by bloodpg");
            } else {
                return Ok(o);
            }
        }
    }

    /// Behind CREATE [OR REPLACE] FUNCTION or PROCEDURE.
    pub(super) fn create_function(&mut self, replace: bool, procedure: bool) -> Res<Stmt> {
        let name = self.table_name()?;
        let mut args = self.arguments()?;
        let (mut returns, mut set) = (String::new(), false);
        if !procedure && self.at_word("RETURNS") && !self.is_word(1, "NULL") {
            self.pos += 1;
            if self.eat_word("TABLE") {
                set = true;
                let cols = self.in_parens(|p| {
                    let name = p.name()?;
                    Ok(Arg { mode: Mode::Table, name, ty: p.routine_type()?, default: String::new() })
                })?;
                args.extend(cols);
            } else {
                set = self.eat_word("SETOF");
                returns = self.routine_type()?;
            }
        }
        let o = self.options()?;
        if !self.at_end() {
            return Err(self.unexpected());
        }
        let outs = args.iter().filter(|a| matches!(a.mode, Mode::Out | Mode::InOut | Mode::Table)).count();
        if returns.is_empty() {
            returns = match outs {
                0 if procedure => "void".into(),
                0 => fail!("42P13", "function result type must be specified"),
                1 => args
                    .iter()
                    .find(|a| !matches!(a.mode, Mode::In | Mode::Variadic))
                    .map_or(String::new(), |a| a.ty.clone()),
                _ => "record".into(),
            };
        }
        let mut optional = false;
        for a in args.iter().filter(|a| matches!(a.mode, Mode::In | Mode::InOut)) {
            if optional && a.default.is_empty() {
                fail!("42P13", "input parameters after one with a default value must also have defaults");
            }
            optional = !a.default.is_empty();
        }
        for (i, a) in args.iter().enumerate().filter(|(_, a)| !a.name.is_empty()) {
            let input = |m: Mode| matches!(m, Mode::In | Mode::InOut | Mode::Variadic);
            let output = |m: Mode| !matches!(m, Mode::In | Mode::Variadic);
            let meets =
                |b: &Arg| b.name == a.name && (input(a.mode) && input(b.mode) || output(a.mode) && output(b.mode));
            if args[..i].iter().any(meets) {
                fail!("42P13", "parameter name \"{}\" used more than once", a.name);
            }
        }
        let Some(language) = o.language else { fail!("42P13", "no language specified") };
        let Some(body) = o.body else { fail!("42P13", "no function body specified") };
        let function = Function {
            procedure,
            language,
            args,
            returns,
            set,
            volatility: o.volatility.unwrap_or(Volatility::Volatile),
            strict: o.strict.unwrap_or(false),
            options: o.others.join(" "),
            settings: o.settings.into_iter().filter_map(|(n, v)| Some((n, v?))).collect(),
            body,
            ..Function::default()
        };
        Ok(Stmt::CreateFunction { name, replace, function: Arc::new(function) })
    }

    /// The name of a function for DROP, ALTER and COMMENT, with the types of its arguments if they are there.
    pub(super) fn function_name(&mut self) -> Res<(String, Option<Vec<Arg>>)> {
        let name = self.table_name()?;
        let args = if self.at(Tok::LParen) { Some(self.arguments()?) } else { None };
        Ok((name, args))
    }

    /// Behind ALTER FUNCTION, PROCEDURE or ROUTINE.
    pub(super) fn alter_function(&mut self) -> Res<Stmt> {
        let (name, args) = self.function_name()?;
        let action = if self.eat_word("RENAME") {
            self.expect_word("TO")?;
            AlterFunction::Rename(self.name()?)
        } else if self.eat_word("OWNER") {
            self.skip_statement();
            return Ok(Stmt::Ignored { tag: "ALTER FUNCTION".into(), what: String::new() });
        } else if self.at_word("SET") && self.is_word(1, "SCHEMA") {
            self.pos += 2;
            AlterFunction::Schema(self.name()?)
        } else {
            let o = self.options()?;
            self.eat_word("RESTRICT");
            if !self.at_end() || o.body.is_some() || o.language.is_some() {
                return Err(self.unexpected());
            }
            AlterFunction::Options(Box::new(o))
        };
        Ok(Stmt::AlterFunction { name, args, action })
    }

    /// Behind CREATE [OR REPLACE] [CONSTRAINT] TRIGGER.
    pub(super) fn create_trigger(&mut self, replace: bool, constraint: bool) -> Res<Stmt> {
        let mut t = Trigger { name: self.name()?, enabled: true, ..Trigger::default() };
        t.timing = if self.eat_word("BEFORE") {
            Timing::Before
        } else if self.eat_word("AFTER") {
            Timing::After
        } else {
            self.expect_words(&["INSTEAD", "OF"])?;
            Timing::Instead
        };
        loop {
            let Some(w) = self.at_any(&["INSERT", "UPDATE", "DELETE", "TRUNCATE"]) else {
                return Err(self.unexpected());
            };
            self.pos += 1;
            t.events.push(match w {
                "INSERT" => Event::Insert,
                "UPDATE" => Event::Update,
                "DELETE" => Event::Delete,
                _ => Event::Truncate,
            });
            if w == "UPDATE" && self.eat_word("OF") {
                t.columns = self.list(Self::name)?;
            }
            if !self.eat_word("OR") {
                break;
            }
        }
        self.expect_word("ON")?;
        let table = self.table_name()?;
        if self.eat_word("FROM") {
            self.table_name()?;
        }
        loop {
            if self.at_word("DEFERRABLE") || self.at_word("INITIALLY") {
                let now = self.at_word("INITIALLY") && self.is_word(1, "IMMEDIATE");
                if self.at_word("INITIALLY") && !now {
                    fail!("0A000", "triggers that wait for the end of the transaction are not supported by bloodpg");
                }
                self.pos += if now { 2 } else { 1 };
            } else if self.at_word("NOT") && self.is_word(1, "DEFERRABLE") {
                self.pos += 2;
            } else {
                break;
            }
        }
        if self.eat_word("REFERENCING") {
            while let Some(w) = self.at_any(&["OLD", "NEW"]) {
                self.pos += 1;
                self.expect_word("TABLE")?;
                self.eat_word("AS");
                let name = self.name()?;
                if w == "OLD" { t.old_rows = name } else { t.new_rows = name }
            }
        }
        if self.eat_word("FOR") {
            self.eat_word("EACH");
            t.each_row = self.eat_word("ROW");
            if !t.each_row {
                self.expect_word("STATEMENT")?;
            }
        }
        if self.eat_word("WHEN") {
            self.expect(Tok::LParen)?;
            let from = self.pos;
            self.expr()?;
            t.when = self.source_since(from);
            self.expect(Tok::RParen)?;
        }
        self.expect_word("EXECUTE")?;
        if !self.eat_word("FUNCTION") {
            self.expect_word("PROCEDURE")?;
        }
        let function = self.table_name()?;
        t.args = self.in_parens(|p| {
            if p.at_text() {
                return Ok(p.text()?.as_str().to_owned());
            }
            let from = p.pos;
            p.pos += 1;
            Ok(p.source_since(from))
        })?;
        if constraint && (t.timing != Timing::After || !t.each_row) {
            fail!("42601", "constraint triggers are AFTER triggers FOR EACH ROW");
        }
        Ok(Stmt::CreateTrigger { table, function, replace, trigger: Box::new(t) })
    }

    /// Behind DROP TRIGGER.
    pub(super) fn drop_trigger(&mut self) -> Res<Stmt> {
        let if_exists = self.if_exists()?;
        let name = self.name()?;
        self.expect_word("ON")?;
        let table = self.table_name()?;
        self.skip_any(&["CASCADE", "RESTRICT"]);
        Ok(Stmt::DropTrigger { name, table, if_exists })
    }

    /// DO [LANGUAGE plpgsql] $$ .. $$
    pub(super) fn do_block(&mut self) -> Res<Stmt> {
        let mut body = None;
        loop {
            if self.eat_word("LANGUAGE") {
                let name = if self.at_text() { self.text()?.as_str().to_lowercase() } else { self.name()? };
                if name != "plpgsql" {
                    fail!("0A000", "language \"{name}\" does not support inline code execution");
                }
            } else if self.at_text() && body.is_none() {
                body = Some(self.text()?.as_str().to_owned());
            } else {
                break;
            }
        }
        match body {
            Some(body) => Ok(Stmt::Do(Arc::new(crate::plpgsql::parse(&body)?))),
            None => fail!("42601", "no inline code specified"),
        }
    }

    /// Behind CALL.
    pub(super) fn call_procedure(&mut self) -> Res<Stmt> {
        match self.expr()? {
            Expr::Call(c) => Ok(Stmt::Call(c)),
            _ => Err(self.unexpected()),
        }
    }
}
