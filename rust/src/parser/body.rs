//! Bodies of functions in PL/pgSQL.

use super::*;
use crate::plpgsql::*;

/// A body of a function or of DO.
pub fn parse_body(text: &str) -> Res<Code> {
    let mut p = Parser { named: true, ..Parser::new(text.as_bytes())? };
    let mut b = Body { size: 0, cursors: Vec::new(), vars: Vec::new() };
    let mut variables_first = false;
    while p.eat(Tok::Hash) {
        let option = p.name()?;
        let value = p.name()?;
        variables_first |= option == "variable_conflict" && value == "use_variable";
    }
    let label = b.label(&mut p)?;
    let block = b.block(&mut p, label)?;
    p.eat(Tok::Semi);
    if !p.at(Tok::Eof) {
        return Err(p.unexpected());
    }
    Ok(Code { block, size: b.size, variables_first })
}

/// Statements of a function in SQL, where `$1` is a name.
pub fn parse_sql_body(text: &str) -> Res<Vec<Stmt>> {
    statements(text, true)
}

fn statements(text: &str, named: bool) -> Res<Vec<Stmt>> {
    Parser { named, ..Parser::new(text.as_bytes())? }.statements()
}

struct Body {
    size: usize,
    /// Names of the cursors that have been declared.
    cursors: Vec<String>,
    /// The variables that can be seen, and if they are constant.
    vars: Vec<(String, bool)>,
}

type P<'a> = Parser<'a>;

impl Body {
    fn id(&mut self) -> usize {
        self.size += 1;
        self.size - 1
    }

    /// `<<name>>`
    fn label(&mut self, p: &mut P) -> Res<String> {
        if !p.eat(Tok::ShiftLeft) {
            return Ok(String::new());
        }
        let name = p.name()?;
        p.expect(Tok::ShiftRight)?;
        Ok(name)
    }

    /// How many tokens there are up to one of these words or kinds, outside of parentheses and CASE.
    fn distance(p: &P, words: &[&str], kinds: &[Tok]) -> Res<usize> {
        let (mut n, mut deep, mut cases) = (0, 0usize, 0usize);
        loop {
            let t = p.peek(n);
            match t.kind {
                Tok::Eof => return Err(pg_err("42601", "syntax error at end of input")),
                k if deep == 0 && cases == 0 && kinds.contains(&k) => return Ok(n),
                Tok::Ident if deep == 0 && cases == 0 && words.iter().any(|w| p.is_word(n, w)) => return Ok(n),
                // Nothing goes beyond the end of a statement.
                Tok::Semi => {
                    p_error(p, n)?;
                }
                Tok::LParen | Tok::LBracket => deep += 1,
                Tok::RParen | Tok::RBracket => deep = deep.saturating_sub(1),
                Tok::Ident if p.is_word(n, "CASE") => cases += 1,
                Tok::Ident if p.is_word(n, "END") && cases > 0 => cases -= 1,
                _ => {}
            }
            n += 1;
        }
    }

    /// An expression, up to one of these words or kinds of tokens, which stay.
    fn formula(&mut self, p: &mut P, words: &[&str], kinds: &[Tok]) -> Res<Formula> {
        let n = Self::distance(p, words, kinds)?;
        if n == 0 {
            return Err(p.unexpected());
        }
        let (from, to) = (p.pos, p.pos + n);
        let id = self.id();
        if let Ok(e) = p.expr()
            && p.pos == to
        {
            return Ok(Formula { id, what: What::Expr(e) });
        }
        // It may go on like a query.
        p.pos = to;
        let sql = format!("SELECT {}", p.source_since(from));
        match statements(&sql, true)?.pop() {
            Some(stmt) => Ok(Formula { id, what: What::Query(Box::new(stmt)) }),
            None => Err(p.unexpected()),
        }
    }

    fn formulas(&mut self, p: &mut P, words: &[&str], kinds: &[Tok]) -> Res<Vec<Formula>> {
        let mut all = vec![];
        let ends: Vec<Tok> = kinds.iter().copied().chain([Tok::Comma]).collect();
        loop {
            all.push(self.formula(p, words, &ends)?);
            if !p.eat(Tok::Comma) {
                return Ok(all);
            }
        }
    }

    fn target(&mut self, p: &mut P) -> Res<Target> {
        let mut t = Target { path: Vec::new(), index: Vec::new() };
        if p.at(Tok::Param) {
            t.path.push(p.raw(p.peek(0))?.to_owned());
            p.pos += 1;
        } else {
            t.path.push(p.name()?);
        }
        while p.eat(Tok::Dot) {
            t.path.push(p.name()?);
        }
        while p.eat(Tok::LBracket) {
            t.index.push(self.formula(p, &[], &[Tok::RBracket])?);
            p.expect(Tok::RBracket)?;
        }
        if let [name] = t.path.as_slice()
            && self.vars.iter().rev().find(|v| v.0 == *name).is_some_and(|v| v.1)
        {
            fail!("22005", "variable \"{name}\" is declared CONSTANT");
        }
        Ok(t)
    }

    fn targets(&mut self, p: &mut P) -> Res<Vec<Target>> {
        let mut all = vec![self.target(p)?];
        while p.eat(Tok::Comma) {
            all.push(self.target(p)?);
        }
        Ok(all)
    }

    /// Behind INTO
    fn into(&mut self, p: &mut P) -> Res<Into> {
        let strict = p.eat_word("STRICT");
        Ok(Into { strict, targets: self.targets(p)? })
    }

    /// A statement up to `n` tokens from here, without an INTO that means variables.
    fn sql(&mut self, p: &mut P, n: usize, prefix: &str) -> Res<(Sql, Option<Into>)> {
        let (from, to) = (p.pos, p.pos + n);
        let (mut deep, mut at) = (0usize, None);
        let changes = p.at_any(&["INSERT", "MERGE"]).is_some();
        for k in 0..n {
            match p.peek(k).kind {
                Tok::LParen => deep += 1,
                Tok::RParen => deep = deep.saturating_sub(1),
                Tok::Ident if deep == 0 && p.is_word(k, "INTO") && !(changes && k == 1) => {
                    // That of a WITH .. INSERT is not ours either.
                    if k > 0 && p.is_word(k - 1, "INSERT") {
                        continue;
                    }
                    at = Some(from + k);
                    break;
                }
                _ => {}
            }
        }
        let (mut text, mut into) = (String::from(prefix), None);
        if let Some(at) = at {
            p.pos = at;
            text += &p.source_since(from);
            p.pos += 1;
            into = Some(self.into(p)?);
            let rest = p.pos;
            p.pos = to;
            text.push(' ');
            text += &p.source_since(rest);
        } else {
            p.pos = to;
            text += &p.source_since(from);
        }
        let id = self.id();
        let mut all = statements(&text, true)?;
        match (all.pop(), all.is_empty()) {
            (Some(stmt), true) => Ok((Sql { id, stmt: Box::new(stmt) }, into)),
            _ => Err(pg_err("42601", "a single statement was expected")),
        }
    }

    fn block(&mut self, p: &mut P, label: String) -> Res<Block> {
        stack::check()?;
        let mut vars = Vec::new();
        let mark = self.vars.len();
        while p.eat_word("DECLARE") {
            while !p.at_word("BEGIN") && !p.at_word("DECLARE") {
                let v = self.var(p)?;
                self.vars.push((v.name.clone(), v.constant));
                vars.push(v);
            }
        }
        p.expect_word("BEGIN")?;
        let body = self.lines(p, &["EXCEPTION", "END"])?;
        let mut handlers = Vec::new();
        if p.eat_word("EXCEPTION") {
            while p.eat_word("WHEN") {
                let mut codes = Vec::new();
                loop {
                    let name = p.name()?;
                    codes.push(match name.as_str() {
                        "others" => String::new(),
                        "sqlstate" => code(p.text()?.as_str())?,
                        n => match code_of(n) {
                            Some(c) => c.to_owned(),
                            None => fail!("42704", "unrecognized exception condition \"{n}\""),
                        },
                    });
                    if !p.eat_word("OR") {
                        break;
                    }
                }
                p.expect_word("THEN")?;
                handlers.push(Handler { codes, body: self.lines(p, &["WHEN", "END"])? });
            }
        }
        p.expect_word("END")?;
        self.end_label(p, &label)?;
        self.vars.truncate(mark);
        Ok(Block { label, vars, body, handlers })
    }

    /// The label can stand behind END once more.
    fn end_label(&mut self, p: &mut P, label: &str) -> Res<()> {
        if matches!(p.peek(0).kind, Tok::Ident | Tok::QuotedIdent) {
            let own = p.name()?;
            if own != label {
                fail!("42601", "end label \"{own}\" differs from block's label \"{label}\"");
            }
        }
        Ok(())
    }

    fn var(&mut self, p: &mut P) -> Res<Var> {
        let name = p.name()?;
        let plain = |kind| Var { name: String::new(), kind, constant: false, not_null: false, default: None };
        if p.eat_word("ALIAS") {
            p.expect_word("FOR")?;
            let other = self.target(p)?;
            p.expect(Tok::Semi)?;
            return Ok(Var { name, ..plain(VarKind::Alias(other.path.join("."))) });
        }
        let from = p.pos;
        p.eat_word("NO");
        p.eat_word("SCROLL");
        if p.eat_word("CURSOR") {
            let args =
                if p.at(Tok::LParen) { p.in_parens(|p| Ok((p.name()?, p.routine_type()?)))? } else { Vec::new() };
            if !p.eat_word("FOR") {
                p.expect_word("IS")?;
            }
            let n = Self::distance(p, &[], &[Tok::Semi])?;
            let (sql, _) = self.sql(p, n, "")?;
            p.expect(Tok::Semi)?;
            self.cursors.push(name.clone());
            return Ok(Var { name, ..plain(VarKind::Cursor(args, Arc::new(sql))) });
        }
        p.pos = from;
        let constant = p.eat_word("CONSTANT");
        let ty = p.routine_type()?;
        if p.eat_word("COLLATE") {
            p.table_name()?;
        }
        let not_null = p.at_word("NOT") && p.is_word(1, "NULL");
        p.pos += if not_null { 2 } else { 0 };
        let mut default = None;
        if p.eat_word("DEFAULT") || p.eat(Tok::Assign) || p.eat(Tok::Eq) {
            default = Some(self.formula(p, &[], &[Tok::Semi])?);
        }
        p.expect(Tok::Semi)?;
        if not_null && default.is_none() {
            fail!("22004", "variable \"{name}\" must have a default value, since it's declared NOT NULL");
        }
        Ok(Var { name, kind: VarKind::Type(ty), constant, not_null, default })
    }

    /// Statements up to one of these words.
    fn lines(&mut self, p: &mut P, ends: &[&str]) -> Res<Vec<Line>> {
        let mut out = Vec::new();
        loop {
            if p.at(Tok::Eof) {
                return Err(p.unexpected());
            }
            if ends.iter().any(|w| p.at_word(w)) && !Self::assigns(p) {
                return Ok(out);
            }
            let at = p.peek(0).start;
            let number = 1 + p.src[..at].iter().filter(|c| **c == b'\n').count() as u32;
            out.push(Line { number, act: self.act(p)? });
        }
    }

    /// Does an assignment begin here?
    fn assigns(p: &P) -> bool {
        let name = |n: usize| matches!(p.peek(n).kind, Tok::Ident | Tok::QuotedIdent | Tok::Param);
        if !name(0) {
            return false;
        }
        let mut n = 1;
        while p.peek(n).kind == Tok::Dot && name(n + 1) {
            n += 2;
        }
        while p.peek(n).kind == Tok::LBracket {
            let mut deep = 0;
            loop {
                match p.peek(n).kind {
                    Tok::LBracket => deep += 1,
                    Tok::RBracket => deep -= 1,
                    Tok::Eof => return false,
                    _ => {}
                }
                n += 1;
                if deep == 0 {
                    break;
                }
            }
        }
        matches!(p.peek(n).kind, Tok::Assign | Tok::Eq)
    }

    fn act(&mut self, p: &mut P) -> Res<Act> {
        stack::check()?;
        let semi = &[Tok::Semi];
        if Self::assigns(p) {
            let t = self.target(p)?;
            p.pos += 1;
            let f = self.formula(p, &[], semi)?;
            p.expect(Tok::Semi)?;
            return Ok(Act::Assign(t, f));
        }
        let label = self.label(p)?;
        const WORDS: [&str; 24] = [
            "IF", "CASE", "LOOP", "WHILE", "FOR", "FOREACH", "EXIT", "CONTINUE", "RETURN", "RAISE", "ASSERT",
            "PERFORM", "EXECUTE", "GET", "DECLARE", "BEGIN", "OPEN", "FETCH", "MOVE", "CLOSE", "NULL", "CALL",
            "COMMIT", "ROLLBACK",
        ];
        let Some(word) = p.at_any(&WORDS) else {
            let n = Self::distance(p, &[], semi)?;
            let (sql, into) = self.sql(p, n, "")?;
            p.expect(Tok::Semi)?;
            if matches!(*sql.stmt, Stmt::Begin { .. } | Stmt::Savepoint(_) | Stmt::Release(_) | Stmt::RollbackTo(_)) {
                return Err(pg_err("0A000", "unsupported transaction command in PL/pgSQL"));
            }
            return Ok(Act::Sql(sql, into));
        };
        if word != "DECLARE" && word != "BEGIN" {
            p.pos += 1;
        }
        let act = match word {
            "DECLARE" | "BEGIN" => Act::Block(self.block(p, label)?),
            "IF" => {
                let mut arms = Vec::new();
                loop {
                    let f = self.formula(p, &["THEN"], &[])?;
                    p.expect_word("THEN")?;
                    arms.push((f, self.lines(p, &["ELSIF", "ELSEIF", "ELSE", "END"])?));
                    if !p.skip_any(&["ELSIF", "ELSEIF"]) {
                        break;
                    }
                }
                let other = if p.eat_word("ELSE") { self.lines(p, &["END"])? } else { Vec::new() };
                p.expect_words(&["END", "IF"])?;
                Act::If(arms, other)
            }
            "CASE" => {
                let of = if p.at_word("WHEN") { None } else { Some(self.formula(p, &["WHEN"], &[])?) };
                let mut arms = Vec::new();
                while p.eat_word("WHEN") {
                    let all = self.formulas(p, &["THEN"], &[])?;
                    p.expect_word("THEN")?;
                    arms.push((all, self.lines(p, &["WHEN", "ELSE", "END"])?));
                }
                let other = if p.eat_word("ELSE") { Some(self.lines(p, &["END"])?) } else { None };
                p.expect_words(&["END", "CASE"])?;
                Act::Case(of, arms, other)
            }
            "LOOP" => Act::Loop(label.clone(), self.round(p, &label)?),
            "WHILE" => {
                let f = self.formula(p, &["LOOP"], &[])?;
                p.expect_word("LOOP")?;
                Act::While(label.clone(), f, self.round(p, &label)?)
            }
            "FOR" => self.for_loop(p, label)?,
            "FOREACH" => {
                let target = self.target(p)?;
                let slice = p.eat_word("SLICE");
                if slice {
                    p.expect(Tok::Int)?;
                }
                p.expect_words(&["IN", "ARRAY"])?;
                let array = self.formula(p, &["LOOP"], &[])?;
                p.expect_word("LOOP")?;
                let body = self.round(p, &label)?;
                Act::Each { label, target, slice, array, body }
            }
            "EXIT" | "CONTINUE" => {
                let to = if p.at(Tok::Semi) || p.at_word("WHEN") { String::new() } else { p.name()? };
                let when = if p.eat_word("WHEN") { Some(self.formula(p, &[], semi)?) } else { None };
                Act::Leave(to, when, word == "CONTINUE")
            }
            "RETURN" => {
                if p.eat_word("NEXT") {
                    Act::ReturnNext(if p.at(Tok::Semi) { None } else { Some(self.formula(p, &[], semi)?) })
                } else if p.eat_word("QUERY") {
                    Act::ReturnQuery(self.source(p, &[], semi)?)
                } else if p.at(Tok::Semi) {
                    Act::Return(None)
                } else {
                    Act::Return(Some(self.formula(p, &[], semi)?))
                }
            }
            "RAISE" => self.raise(p)?,
            "ASSERT" => {
                let f = self.formula(p, &[], &[Tok::Semi, Tok::Comma])?;
                let text = if p.eat(Tok::Comma) { Some(self.formula(p, &[], semi)?) } else { None };
                Act::Assert(f, text)
            }
            "PERFORM" => {
                let n = Self::distance(p, &[], semi)?;
                Act::Perform(self.sql(p, n, "SELECT ")?.0)
            }
            "EXECUTE" => {
                let text = self.formula(p, &["INTO", "USING"], semi)?;
                let (mut into, mut using) = (None, Vec::new());
                while !p.at(Tok::Semi) {
                    if p.eat_word("INTO") {
                        into = Some(self.into(p)?);
                    } else {
                        p.expect_word("USING")?;
                        using = self.formulas(p, &["INTO"], semi)?;
                    }
                }
                Act::Execute { text, into, using }
            }
            "GET" => {
                let stacked = p.eat_word("STACKED");
                p.eat_word("CURRENT");
                p.expect_word("DIAGNOSTICS")?;
                let mut all = Vec::new();
                loop {
                    let t = self.target(p)?;
                    if !p.eat(Tok::Eq) {
                        p.expect(Tok::Assign)?;
                    }
                    let item = p.name()?;
                    let known = match stacked {
                        false => matches!(item.as_str(), "row_count" | "pg_context" | "pg_routine_oid"),
                        true => matches!(
                            item.as_str(),
                            "returned_sqlstate"
                                | "message_text"
                                | "pg_exception_detail"
                                | "pg_exception_hint"
                                | "pg_exception_context"
                                | "column_name"
                                | "constraint_name"
                                | "pg_datatype_name"
                                | "table_name"
                                | "schema_name"
                        ),
                    };
                    if !known {
                        fail!("42601", "unrecognized GET DIAGNOSTICS item \"{item}\"");
                    }
                    all.push((t, item));
                    if !p.eat(Tok::Comma) {
                        break;
                    }
                }
                Act::Diagnose(all)
            }
            "OPEN" => {
                let cursor = p.name()?;
                p.eat_word("NO");
                p.eat_word("SCROLL");
                let source = if p.eat_word("FOR") {
                    self.source(p, &[], semi)?
                } else {
                    Source::Cursor(cursor.clone(), self.cursor_args(p)?)
                };
                Act::Open { cursor, source }
            }
            "FETCH" | "MOVE" => {
                p.pos -= 1;
                let (from, n) = (p.pos, Self::distance(p, &["INTO"], semi)?);
                p.pos += n;
                let text = p.source_since(from);
                let into = if p.eat_word("INTO") { Some(self.into(p)?) } else { None };
                match statements(&text, true)?.pop() {
                    Some(Stmt::Fetch { name, way, .. }) => Act::Fetch { cursor: name, way, into },
                    _ => return Err(p.unexpected()),
                }
            }
            "CLOSE" => Act::Close(p.name()?),
            "CALL" => {
                let from = p.pos;
                let Expr::Call(c) = p.expr()? else { return Err(p.unexpected()) };
                let end = p.pos;
                // Arguments that are variables can get a value back.
                p.pos = from;
                while !p.eat(Tok::LParen) {
                    p.pos += 1;
                }
                let mut back = Vec::new();
                for _ in &c.args {
                    let n = Self::distance_to_comma(p);
                    let mark = p.pos;
                    let t = if matches!(p.peek(0).kind, Tok::Ident | Tok::QuotedIdent | Tok::Param) {
                        self.target(p).ok().filter(|_| p.pos == mark + n)
                    } else {
                        None
                    };
                    back.push(t);
                    p.pos = mark + n + 1;
                }
                p.pos = end;
                let id = self.id();
                Act::Call(c, back, id)
            }
            "COMMIT" | "ROLLBACK" => {
                p.skip_any(&["WORK", "TRANSACTION"]);
                if p.eat_word("AND") {
                    p.eat_word("NO");
                    p.expect_word("CHAIN")?;
                }
                if word == "COMMIT" { Act::Commit } else { Act::Rollback }
            }
            _ => Act::Nothing,
        };
        p.expect(Tok::Semi)?;
        Ok(act)
    }

    fn distance_to_comma(p: &P) -> usize {
        let (mut n, mut deep) = (0, 0usize);
        loop {
            match p.peek(n).kind {
                Tok::Eof => return n,
                Tok::Comma | Tok::RParen if deep == 0 => return n,
                Tok::LParen | Tok::LBracket => deep += 1,
                Tok::RParen | Tok::RBracket => deep -= 1,
                _ => {}
            }
            n += 1;
        }
    }

    /// The body of a loop behind LOOP, with its end.
    fn round(&mut self, p: &mut P, label: &str) -> Res<Vec<Line>> {
        let body = self.lines(p, &["END"])?;
        p.expect_words(&["END", "LOOP"])?;
        self.end_label(p, label)?;
        Ok(body)
    }

    fn cursor_args(&mut self, p: &mut P) -> Res<Vec<Formula>> {
        if !p.eat(Tok::LParen) {
            return Ok(Vec::new());
        }
        let all = self.formulas(p, &[], &[Tok::RParen])?;
        p.expect(Tok::RParen)?;
        Ok(all)
    }

    /// A query, or EXECUTE with a text.
    fn source(&mut self, p: &mut P, words: &[&str], kinds: &[Tok]) -> Res<Source> {
        if p.eat_word("EXECUTE") {
            let ends: Vec<&str> = words.iter().copied().chain(["USING"]).collect();
            let f = self.formula(p, &ends, kinds)?;
            let using = if p.eat_word("USING") { self.formulas(p, words, kinds)? } else { Vec::new() };
            return Ok(Source::Dynamic(f, using));
        }
        let n = Self::distance(p, words, kinds)?;
        Ok(Source::Query(self.sql(p, n, "")?.0))
    }

    fn for_loop(&mut self, p: &mut P, label: String) -> Res<Act> {
        let targets = self.targets(p)?;
        p.expect_word("IN")?;
        let n = Self::distance(p, &["LOOP"], &[])?;
        let dots = (0..n).find(|k| p.peek(*k).kind == Tok::Dot && p.peek(k + 1).kind == Tok::Dot);
        if dots.is_some() {
            let [Target { path, .. }] = targets.as_slice() else {
                fail!("42601", "integer FOR loop must have only one target variable");
            };
            let var = path.join(".");
            let reverse = p.eat_word("REVERSE");
            let from = self.formula(p, &[], &[Tok::Dot])?;
            p.pos += 2;
            let to = self.formula(p, &["BY", "LOOP"], &[])?;
            let step = if p.eat_word("BY") { Some(self.formula(p, &["LOOP"], &[])?) } else { None };
            p.expect_word("LOOP")?;
            let body = self.round(p, &label)?;
            return Ok(Act::Count { label, var, reverse, from, to, step, body });
        }
        let cursor = matches!(p.peek(0).kind, Tok::Ident | Tok::QuotedIdent)
            && matches!(p.peek(1).kind, Tok::LParen | Tok::Ident)
            && p.raw(p.peek(0)).is_ok_and(|n| self.cursors.iter().any(|c| c.eq_ignore_ascii_case(n)));
        let source = if cursor {
            let name = p.name()?;
            Source::Cursor(name, self.cursor_args(p)?)
        } else {
            self.source(p, &["LOOP"], &[])?
        };
        p.expect_word("LOOP")?;
        let body = self.round(p, &label)?;
        Ok(Act::Rows { label, targets, source, body })
    }

    fn raise(&mut self, p: &mut P) -> Res<Act> {
        if p.at(Tok::Semi) {
            return Ok(Act::RaiseAgain);
        }
        let levels = [
            ("DEBUG", Level::Quiet),
            ("LOG", Level::Quiet),
            ("INFO", Level::Info),
            ("NOTICE", Level::Notice),
            ("WARNING", Level::Warning),
            ("EXCEPTION", Level::Error),
        ];
        let mut r = Raise { level: Level::Error, format: None, args: Vec::new(), code: None, using: Vec::new() };
        if let Some((_, l)) = levels.iter().find(|(w, _)| p.at_word(w)) {
            p.pos += 1;
            r.level = *l;
        }
        if p.at_text() {
            let text = p.text()?.as_str().to_owned();
            // `%` stands for an argument, and `%%` for itself.
            let wanted = text.replace("%%", "").matches('%').count();
            if p.eat(Tok::Comma) {
                r.args = self.formulas(p, &["USING"], &[Tok::Semi])?;
            }
            if r.args.len() != wanted {
                let what = if r.args.len() > wanted { "many" } else { "few" };
                fail!("42601", "too {what} parameters specified for RAISE");
            }
            r.format = Some(text);
        } else if p.eat_word("SQLSTATE") {
            r.code = Some(code(p.text()?.as_str())?);
        } else if !p.at_word("USING") && !p.at(Tok::Semi) {
            let name = p.name()?;
            let Some(c) = code_of(&name) else { fail!("42704", "unrecognized exception condition \"{name}\"") };
            r.code = Some(c.to_owned());
        }
        if p.eat_word("USING") {
            loop {
                let option = p.name()?;
                let known =
                    ["message", "detail", "hint", "errcode", "column", "constraint", "datatype", "table", "schema"];
                if !known.contains(&option.as_str()) {
                    fail!("42601", "unrecognized RAISE statement option \"{option}\"");
                }
                if !p.eat(Tok::Eq) {
                    p.expect(Tok::Assign)?;
                }
                r.using.push((option, self.formula(p, &[], &[Tok::Semi, Tok::Comma])?));
                if !p.eat(Tok::Comma) {
                    break;
                }
            }
        }
        Ok(Act::Raise(Box::new(r)))
    }
}

/// An SQLSTATE that is written in the text.
fn code(s: &str) -> Res<String> {
    if s.len() != 5 || !s.bytes().all(|c| c.is_ascii_digit() || c.is_ascii_uppercase()) {
        fail!("42601", "invalid SQLSTATE code");
    }
    Ok(s.to_owned())
}

fn p_error(p: &P, n: usize) -> Res<()> {
    let t = p.peek(n);
    Err(pg_err("42601", format!("syntax error at or near \"{}\"", String::from_utf8_lossy(&p.src[t.start..t.end]))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bodies() {
        for body in [
            "begin end",
            "begin return 1; end;",
            "declare x int := 1; y text not null default 'a'; r record; t tab%rowtype; c tab.col%type; begin x := x + 1; y = 'b'; r.a := 3; x[1] := 2; end",
            "<<outer>> begin <<inner>> begin null; end inner; end outer",
            "begin if a then b := 1; elsif c then d := 2; else e := 3; end if; end",
            "begin if (case when a then b else c end) then null; end if; end",
            "begin case x when 1, 2 then null; else null; end case; case when a then null; end case; end",
            "begin loop exit when a > 1; continue; end loop; while a loop exit; end loop; end",
            "begin for i in 1..10 loop null; end loop; for i in reverse n..0 by 2 loop null; end loop; end",
            "begin for r in select * from t where a = b loop null; end loop; for a, b in execute 'x' using 1, 2 loop null; end loop; end",
            "begin foreach x in array a loop null; end loop; foreach x slice 1 in array a loop null; end loop; end",
            "begin select a, b into strict x, y from t; select into x a from t; insert into t values (1) returning id into x; end",
            "begin perform f(x); execute 'select 1' into x using a, b; execute format('%I', x) using a into x; end",
            "begin raise notice 'a % b %%', 1; raise exception using errcode = '22012', message = 'x'; raise unique_violation; raise; raise sqlstate 'U0001'; end",
            "begin x := 1; exception when unique_violation or division_by_zero then null; when others then get stacked diagnostics x = message_text; raise; end",
            "declare c cursor (a int) for select a; begin open c(1); fetch c into x; fetch next from c into x; close c; for r in c(2) loop null; end loop; end",
            "begin n := count(*) from t where a = b; return query select * from t; return next x; return query execute 'a'; get diagnostics n = row_count; assert n > 0, 'no'; end",
            "begin with a as (select 1) insert into t select * from a; update t set a = 1 where b = 2 returning a into x; end",
            "begin call p(a, b + 1); commit; rollback; end",
            "#variable_conflict use_variable\nbegin null; end",
        ] {
            parse_body(body).unwrap_or_else(|e| panic!("{body}: {e}"));
        }
        for (body, code) in [
            ("begin", "42601"),
            ("begin x := ; end", "42601"),
            ("begin raise notice 'a %'; end", "42601"),
            ("begin raise nonsense; end", "42704"),
            ("declare x int not null; begin end", "22004"),
            ("begin if a then end; end", "42601"),
            ("begin savepoint a; end", "0A000"),
            ("<<a>> begin end b", "42601"),
        ] {
            assert_eq!(parse_body(body).map(|_| ()).map_err(|e| e.code), Err(code), "{body}");
        }
    }
}
