//! CREATE, ALTER, DROP and COMMENT.

use super::*;
use crate::objects::{Counting, Domain};
use crate::schema::{Action, DESC, Identity, NULLS_FIRST};

/// What can stand behind a constraint.
#[derive(Default)]
struct Ends {
    deferrable: bool,
    deferred: bool,
    /// NOT VALID
    trusted: bool,
}

impl SequenceOptions {
    /// What a new sequence with these options does.
    pub fn counting(&self) -> Res<Counting> {
        self.change(Counting { max: self.largest.unwrap_or(i64::MAX), ..Counting::default() }, true)
    }

    /// The same for one that is there already.
    pub fn change(&self, old: Counting, new: bool) -> Res<Counting> {
        let mut c = old;
        let largest = self.largest.unwrap_or(i64::MAX);
        let up = self.step.unwrap_or(old.step) > 0;
        c.step = self.step.unwrap_or(old.step);
        if c.step == 0 {
            fail!("22023", "INCREMENT must not be zero");
        }
        let (least, most) = if up { (1, largest) } else { (-largest - 1, -1) };
        match self.min {
            Some(m) => c.min = m.unwrap_or(least),
            None if new => c.min = least,
            None => {}
        }
        match self.max {
            Some(m) => c.max = m.unwrap_or(most),
            None if new => c.max = most,
            None => {}
        }
        if c.min >= c.max {
            fail!("22023", "MINVALUE ({}) must be less than MAXVALUE ({})", c.min, c.max);
        }
        match self.start {
            Some(s) => c.start = s,
            None if new => c.start = if up { c.min } else { c.max },
            None => {}
        }
        if c.start < c.min {
            fail!("22023", "START value ({}) cannot be less than MINVALUE ({})", c.start, c.min);
        }
        if c.start > c.max {
            fail!("22023", "START value ({}) cannot be greater than MAXVALUE ({})", c.start, c.max);
        }
        c.cycle = self.cycle.unwrap_or(old.cycle);
        Ok(c)
    }
}

impl Parser<'_> {
    // ---- columns and constraints

    fn ends(&mut self) -> Res<Ends> {
        let mut e = Ends::default();
        loop {
            if self.at_word("NOT") && self.is_word(1, "VALID") {
                self.pos += 2;
                e.trusted = true;
            } else if self.at_word("NOT") && self.is_word(1, "DEFERRABLE") {
                self.pos += 2;
            } else if self.at_word("NOT") && self.is_word(1, "ENFORCED") {
                fail!("0A000", "constraints that are not enforced are not supported by bloodpg");
            } else if self.at_word("NO") && self.is_word(1, "INHERIT") {
                self.pos += 2;
            } else if self.eat_word("DEFERRABLE") {
                e.deferrable = true;
            } else if self.eat_word("INITIALLY") {
                e.deferred = self.eat_word("DEFERRED");
                e.deferrable |= e.deferred;
                if !e.deferred {
                    self.expect_word("IMMEDIATE")?;
                }
            } else if !self.eat_word("ENFORCED") {
                return Ok(e);
            }
        }
    }

    /// `(condition)` as SQL.
    fn condition(&mut self) -> Res<String> {
        self.expect(Tok::LParen)?;
        let from = self.pos;
        self.expr()?;
        let sql = self.bare_since(from);
        self.expect(Tok::RParen)?;
        Ok(sql)
    }

    /// Behind REFERENCES.
    fn references(&mut self, name: String, cols: Vec<String>) -> Res<ForeignDef> {
        let mut f = ForeignDef { name, cols, table: self.table_name()?, ..ForeignDef::default() };
        if self.at(Tok::LParen) {
            f.to = self.in_parens(Self::name)?;
        }
        loop {
            if self.eat_word("MATCH") {
                f.full = self.eat_word("FULL");
                if self.at_word("PARTIAL") {
                    fail!("0A000", "MATCH PARTIAL not yet implemented");
                }
                self.eat_word("SIMPLE");
            } else if self.eat_word("ON") {
                let delete = self.eat_word("DELETE");
                if !delete {
                    self.expect_word("UPDATE")?;
                }
                let action = self.action()?;
                *(if delete { &mut f.on_delete } else { &mut f.on_update }) = action;
            } else {
                break;
            }
        }
        let e = self.ends()?;
        (f.deferrable, f.deferred, f.trusted) = (e.deferrable, e.deferred, e.trusted);
        Ok(f)
    }

    fn action(&mut self) -> Res<Action> {
        if self.eat_word("NO") {
            self.expect_word("ACTION")?;
            return Ok(Action::Nothing);
        }
        if self.eat_word("RESTRICT") {
            return Ok(Action::Restrict);
        }
        if self.eat_word("CASCADE") {
            return Ok(Action::Cascade);
        }
        self.expect_word("SET")?;
        let null = self.eat_word("NULL");
        if !null {
            self.expect_word("DEFAULT")?;
        }
        if self.at(Tok::LParen) {
            fail!("0A000", "SET NULL and SET DEFAULT for some of the columns are not supported by bloodpg");
        }
        Ok(if null { Action::SetNull } else { Action::SetDefault })
    }

    pub(super) fn column(&mut self) -> Res<NewColumn> {
        let name = self.name()?;
        let t = self.type_name()?;
        let mut def = ColDef::new(name, t.ty);
        def.nullable = !t.serial;
        def.is_serial = t.serial;
        def.set_decl(&t.decl);
        let mut c = NewColumn {
            def,
            key_name: String::new(),
            checks: Vec::new(),
            foreign: Vec::new(),
            counting: None,
            sequence: None,
            generated: String::new(),
        };
        let mut null = false;
        loop {
            let name = if self.eat_word("CONSTRAINT") { self.name()? } else { String::new() };
            if self.eat_word("PRIMARY") {
                self.expect_word("KEY")?;
                (c.def.is_pk, c.def.is_unique, c.def.nullable) = (true, true, false);
                c.key_name = name;
                self.ends()?;
            } else if self.at_word("NOT") && self.is_word(1, "NULL") {
                self.pos += 2;
                c.def.nullable = false;
                self.ends()?;
            } else if self.eat_word("NULL") {
                null = true;
            } else if self.eat_word("UNIQUE") {
                if self.eat_word("NULLS") {
                    self.nulls_distinct()?;
                }
                c.def.is_unique = true;
                c.key_name = name;
                self.ends()?;
            } else if self.eat_word("DEFAULT") {
                let from = self.pos;
                // Nothing that a default can have begins with the words of the next constraint.
                let e = self.other()?;
                set_default(&mut c.def, &e, self.source_since(from));
            } else if self.eat_word("GENERATED") {
                self.generated(&mut c)?;
            } else if self.eat_word("CHECK") {
                let sql = self.condition()?;
                let trusted = self.ends()?.trusted;
                c.checks.push(CheckDef { name, sql, col: c.def.name.clone(), trusted });
            } else if self.eat_word("COLLATE") {
                self.collation()?;
            } else if self.eat_word("REFERENCES") {
                let f = self.references(name, vec![c.def.name.clone()])?;
                c.foreign.push(f);
            } else if self.skip_any(&["STORAGE", "COMPRESSION"]) {
                self.name()?;
            } else if name.is_empty() {
                if null && !c.def.nullable {
                    fail!("42601", "conflicting NULL/NOT NULL declarations for column \"{}\"", c.def.name);
                }
                return Ok(c);
            } else {
                return Err(self.unexpected());
            }
        }
    }

    /// Texts are always in the order of their bytes, whatever the collation.
    fn collation(&mut self) -> Res<()> {
        self.table_name().map(drop)
    }

    fn generated(&mut self, c: &mut NewColumn) -> Res<()> {
        let always = self.eat_word("ALWAYS");
        if !always {
            self.expect_words(&["BY", "DEFAULT"])?;
        }
        self.expect_word("AS")?;
        if !self.at_word("IDENTITY") {
            c.generated = self.condition()?;
            if !self.eat_word("STORED") {
                fail!("0A000", "only generated columns that are STORED are supported");
            }
            return Ok(());
        }
        self.pos += 1;
        c.def.is_serial = true;
        c.def.nullable = false;
        c.def.identity = Some(if always { Identity::Always } else { Identity::ByDefault });
        if self.eat(Tok::LParen) {
            let o = self.sequence_options()?;
            self.expect(Tok::RParen)?;
            c.sequence.clone_from(&o.name);
            let counting = SequenceOptions { largest: largest(&c.def), ..o }.counting()?;
            c.counting = Some(counting);
        }
        Ok(())
    }

    fn nulls_distinct(&mut self) -> Res<()> {
        if self.eat_word("NOT") {
            fail!("0A000", "UNIQUE NULLS NOT DISTINCT is not supported by bloodpg");
        }
        self.expect_word("DISTINCT")
    }

    /// The columns of a key with what may stand behind them.
    fn key_columns(&mut self) -> Res<Vec<String>> {
        if self.eat_word("NULLS") {
            self.nulls_distinct()?;
        }
        let cols = self.in_parens(Self::name)?;
        while self.skip_any(&["INCLUDE", "WITH"]) {
            self.skip_parens()?;
        }
        self.ends()?;
        Ok(cols)
    }

    /// A constraint of a table, if one begins here. The name has been read.
    fn table_constraint(&mut self, name: String) -> Res<Option<Alter>> {
        if self.at_word("PRIMARY") && self.is_word(1, "KEY") {
            self.pos += 2;
            return self.key(name, true).map(Some);
        }
        if self.at_word("UNIQUE")
            && (self.peek(1).kind != Tok::Ident || self.is_word(1, "NULLS") || self.is_word(1, "USING"))
        {
            self.pos += 1;
            return self.key(name, false).map(Some);
        }
        if self.at_word("CHECK") && self.peek(1).kind == Tok::LParen {
            self.pos += 1;
            let sql = self.condition()?;
            let trusted = self.ends()?.trusted;
            return Ok(Some(Alter::AddCheck(CheckDef { name, sql, col: String::new(), trusted })));
        }
        if self.at_word("FOREIGN") && self.is_word(1, "KEY") {
            self.pos += 2;
            let cols = self.in_parens(Self::name)?;
            self.expect_word("REFERENCES")?;
            return Ok(Some(Alter::AddForeign(self.references(name, cols)?)));
        }
        if self.at_word("EXCLUDE") && matches!(self.peek(1).kind, Tok::LParen | Tok::Ident) {
            fail!("0A000", "EXCLUDE constraints are not supported by bloodpg");
        }
        if !name.is_empty() {
            return Err(self.unexpected());
        }
        Ok(None)
    }

    fn key(&mut self, name: String, primary: bool) -> Res<Alter> {
        if self.eat_word("USING") {
            self.expect_word("INDEX")?;
            let index = self.name()?;
            self.ends()?;
            return Ok(Alter::AddKey(KeyDef { name, cols: Vec::new(), primary, index }));
        }
        Ok(Alter::AddKey(KeyDef { name, cols: self.key_columns()?, primary, index: String::new() }))
    }

    // ---- CREATE

    pub(super) fn create(&mut self) -> Res<Stmt> {
        let replace = self.eat_word("OR");
        if replace {
            self.expect_word("REPLACE")?;
        }
        self.skip_any(&["GLOBAL", "LOCAL"]);
        let is_temp = self.skip_any(&["TEMP", "TEMPORARY"]);
        self.eat_word("UNLOGGED");
        let ignored = [
            ("PUBLICATION", "CREATE PUBLICATION"),
            ("ROLE", "CREATE ROLE"),
            ("USER", "CREATE ROLE"),
            ("STATISTICS", "CREATE STATISTICS"),
        ];
        if self.at_word("USER") && self.is_word(1, "MAPPING") || self.at_any(&["DATABASE", "TABLESPACE"]).is_some() {
            let word = self.raw(self.peek(0))?.to_ascii_uppercase();
            self.skip_statement();
            let more = if word == "USER" { " MAPPING" } else { "" };
            return Ok(Stmt::Unsupported { what: format!("CREATE {word}{more}") });
        }
        if self.at_word("EXTENSION") {
            return self.create_extension();
        }
        if let Some((_, tag)) = ignored.iter().find(|(w, _)| self.at_word(w)) {
            self.skip_statement();
            return Ok(Stmt::Ignored { tag: (*tag).to_owned(), what: (*tag).to_owned() });
        }
        if let Some(w) = self.at_any(&["FUNCTION", "PROCEDURE"]) {
            self.pos += 1;
            return self.create_function(replace, w == "PROCEDURE");
        }
        let constraint = self.at_word("CONSTRAINT") && self.is_word(1, "TRIGGER");
        self.pos += usize::from(constraint);
        if self.eat_word("TRIGGER") {
            return self.create_trigger(replace, constraint);
        }
        let refused = [
            "RECURSIVE",
            "AGGREGATE",
            "POLICY",
            "RULE",
            "FOREIGN",
            "SERVER",
            "SUBSCRIPTION",
            "EVENT",
            "OPERATOR",
            "CAST",
            "COLLATION",
            "TEXT",
        ];
        if let Some(word) = self.at_any(&refused) {
            self.skip_statement();
            return Ok(Stmt::Unsupported { what: format!("CREATE {word}") });
        }
        if self.eat_word("SCHEMA") {
            return self.create_schema();
        }
        if self.eat_word("TYPE") {
            return self.create_type();
        }
        if self.eat_word("DOMAIN") {
            return self.create_domain();
        }
        if self.eat_word("SEQUENCE") {
            let if_not_exists = self.if_not_exists()?;
            let mut name = self.table_name()?;
            if is_temp && !name.contains('.') {
                name = format!("pg_temp.{name}");
            }
            return Ok(Stmt::CreateSequence { name, if_not_exists, options: self.sequence_options()? });
        }
        let materialized = self.eat_word("MATERIALIZED");
        if materialized || self.at_word("VIEW") {
            self.expect_word("VIEW")?;
            return self.create_view(replace, materialized, is_temp);
        }
        let unique = self.eat_word("UNIQUE");
        if self.eat_word("INDEX") {
            return self.create_index(unique);
        }
        self.expect_word("TABLE")?;
        self.create_table(is_temp)
    }

    fn create_schema(&mut self) -> Res<Stmt> {
        let if_not_exists = self.if_not_exists()?;
        let mut name = if self.at_word("AUTHORIZATION") { String::new() } else { self.name()? };
        if self.eat_word("AUTHORIZATION") {
            let owner = self.name()?;
            if name.is_empty() {
                name = owner;
            }
        }
        if !self.at_end() {
            fail!("0A000", "CREATE SCHEMA with the things in it is not supported by bloodpg");
        }
        Ok(Stmt::CreateSchema { name, if_not_exists })
    }

    fn create_type(&mut self) -> Res<Stmt> {
        let name = self.table_name()?;
        if self.eat_word("AS") && self.eat_word("ENUM") {
            let labels = self.in_parens(|p| p.text().map(|s| s.as_str().to_owned()))?;
            for (i, l) in labels.iter().enumerate() {
                if labels[..i].contains(l) {
                    fail!("23505", "enum label \"{l}\" used more than once");
                }
                if l.is_empty() || l.len() > 63 {
                    fail!("42602", "invalid enum label \"{l}\"");
                }
            }
            return Ok(Stmt::CreateType { name, labels });
        }
        self.skip_statement();
        Ok(Stmt::Unsupported { what: "CREATE TYPE for anything but an ENUM".to_owned() })
    }

    fn create_domain(&mut self) -> Res<Stmt> {
        let name = self.table_name()?;
        self.eat_word("AS");
        let t = self.type_name()?;
        let base = if t.decl.is_empty() { t.ty.sql_name().to_owned() } else { t.decl };
        let mut d = Domain { base, not_null: false, default: String::new(), checks: Vec::new() };
        loop {
            let own = if self.eat_word("CONSTRAINT") { self.name()? } else { String::new() };
            if self.eat_word("NOT") {
                self.expect_word("NULL")?;
                d.not_null = true;
            } else if self.eat_word("NULL") {
            } else if self.eat_word("DEFAULT") {
                let from = self.pos;
                self.other()?;
                d.default = self.source_since(from);
            } else if self.eat_word("COLLATE") {
                self.collation()?;
            } else if self.eat_word("CHECK") {
                let sql = self.condition()?;
                let plain = crate::schema::short_name(&name);
                let n = d.checks.len();
                let next = if n == 0 { String::new() } else { n.to_string() };
                d.checks.push((if own.is_empty() { format!("{plain}_check{next}") } else { own }, sql));
                self.ends()?;
            } else {
                return Ok(Stmt::CreateDomain { name, domain: d });
            }
        }
    }

    pub(super) fn sequence_options(&mut self) -> Res<SequenceOptions> {
        let mut o = SequenceOptions::default();
        loop {
            if self.at_end() || self.at(Tok::RParen) {
                return Ok(o);
            }
            if self.eat_word("AS") {
                let t = self.type_name()?;
                o.largest = Some(match t.ty {
                    TypeId::Int2 => i64::from(i16::MAX),
                    TypeId::Int4 => i64::from(i32::MAX),
                    TypeId::Int8 => i64::MAX,
                    _ => fail!("22023", "sequence type must be smallint, integer, or bigint"),
                });
            } else if self.eat_word("INCREMENT") {
                self.eat_word("BY");
                o.step = Some(self.whole_number()?);
            } else if self.eat_word("MINVALUE") {
                o.min = Some(Some(self.whole_number()?));
            } else if self.eat_word("MAXVALUE") {
                o.max = Some(Some(self.whole_number()?));
            } else if self.eat_word("START") {
                self.eat_word("WITH");
                o.start = Some(self.whole_number()?);
            } else if self.eat_word("RESTART") {
                let with = self.eat_word("WITH");
                let number = with || matches!(self.peek(0).kind, Tok::Int | Tok::Minus | Tok::Num);
                o.restart = Some(if number { Some(self.whole_number()?) } else { None });
            } else if self.eat_word("CACHE") {
                self.whole_number()?;
            } else if self.eat_word("CYCLE") {
                o.cycle = Some(true);
            } else if self.eat_word("NO") {
                match self.name()?.as_str() {
                    "minvalue" => o.min = Some(None),
                    "maxvalue" => o.max = Some(None),
                    "cycle" => o.cycle = Some(false),
                    _ => return Err(self.unexpected()),
                }
            } else if self.eat_word("OWNED") {
                self.expect_word("BY")?;
                if self.eat_word("NONE") {
                    o.owner = Some(None);
                } else {
                    let mut parts = vec![self.name()?];
                    while self.eat(Tok::Dot) {
                        parts.push(self.name()?);
                    }
                    let col = parts.pop().unwrap_or_default();
                    o.owner = Some(Some((parts.join("."), col)));
                }
            } else if self.at_word("SEQUENCE") && self.is_word(1, "NAME") {
                // pg_dump and drizzle name the sequence of an identity column.
                self.pos += 2;
                o.name = Some(self.table_name()?);
            } else if !self.skip_any(&["LOGGED", "UNLOGGED"]) {
                return Err(self.unexpected());
            }
        }
    }

    fn whole_number(&mut self) -> Res<i64> {
        match self.unary()? {
            Expr::Lit(Value::Int(n)) => Ok(n),
            _ => Err(self.unexpected()),
        }
    }

    fn create_view(&mut self, replace: bool, materialized: bool, is_temp: bool) -> Res<Stmt> {
        let if_not_exists = self.if_not_exists()?;
        let mut name = self.table_name()?;
        if is_temp && !name.contains('.') {
            name = format!("pg_temp.{name}");
        }
        let cols = self.column_names()?;
        if self.eat_word("WITH") {
            self.skip_parens()?;
        }
        self.expect_word("AS")?;
        let from = self.pos;
        let query = Arc::new(self.select()?);
        let sql = self.source_since(from);
        let mut with_data = true;
        if self.eat_word("WITH") && !self.at_end() {
            with_data = !(materialized && self.eat_word("NO"));
            if !materialized {
                fail!("0A000", "WITH CHECK OPTION is not supported by bloodpg");
            }
            self.expect_word("DATA")?;
        }
        Ok(Stmt::CreateView { name, replace, if_not_exists, materialized, with_data, cols, query, sql })
    }

    fn create_table(&mut self, is_temp: bool) -> Res<Stmt> {
        let mut t = NewTable { is_temp, if_not_exists: self.if_not_exists()?, ..NewTable::default() };
        t.name = self.table_name()?;
        // `(a, b) AS SELECT ..` names columns without types.
        let named = self.at(Tok::LParen)
            && matches!(self.peek(1).kind, Tok::Ident | Tok::QuotedIdent)
            && matches!(self.peek(2).kind, Tok::Comma | Tok::RParen);
        let names = if named { self.in_parens(Self::name)? } else { Vec::new() };
        if !named && self.at(Tok::LParen) {
            self.in_parens(|p| p.table_element(&mut t))?;
        } else if !self.at_any(&["AS", "WITH", "ON", "TABLESPACE", "USING"]).is_some() {
            if self.at_word("PARTITION") || self.at_word("OF") {
                fail!("0A000", "table inheritance and partitioning are not supported by bloodpg");
            }
            return Err(self.unexpected());
        }
        loop {
            if self.at_word("INHERITS") || self.at_word("PARTITION") {
                fail!("0A000", "table inheritance and partitioning are not supported by bloodpg");
            }
            // How the table is stored has no meaning here.
            if self.eat_word("WITH") {
                self.skip_parens()?;
            } else if self.eat_word("WITHOUT") {
                self.expect_word("OIDS")?;
            } else if self.skip_any(&["USING", "TABLESPACE"]) {
                self.name()?;
            } else if self.eat_word("ON") {
                self.expect_word("COMMIT")?;
                t.on_commit = match self.at_any(&["PRESERVE", "DELETE", "DROP"]) {
                    Some("PRESERVE") => OnCommit::Keep,
                    Some("DELETE") => OnCommit::Delete,
                    Some(_) => OnCommit::Drop,
                    None => return Err(self.unexpected()),
                };
                self.pos += 1;
                self.eat_word("ROWS");
            } else {
                break;
            }
        }
        if self.eat_word("AS") {
            let query = Arc::new(self.select()?);
            let mut rows = true;
            if self.eat_word("WITH") {
                rows = !self.eat_word("NO");
                self.expect_word("DATA")?;
            }
            t.query = Some((query, names, rows));
            return Ok(Stmt::CreateTable(Box::new(t)));
        }
        if named {
            return Err(self.unexpected());
        }
        self.settle_keys(&mut t)?;
        Ok(Stmt::CreateTable(Box::new(t)))
    }

    /// A single integer or text key finds its rows through the shards, any other one becomes a unique index.
    fn settle_keys(&self, t: &mut NewTable) -> Res<()> {
        let (cols, keys, plain) = (&mut t.cols, &mut t.keys, crate::schema::short_name(&t.name).to_owned());
        // The key that divides the rows has no name of its own.
        let usual = |k: &KeyDef| k.name.is_empty() || k.name == format!("{plain}_pkey");
        keys.retain(|k| {
            let alone = k.primary && k.cols.len() == 1 && usual(k);
            let Some(c) =
                cols.iter_mut().map(|c| &mut c.def).find(|c| alone && c.name == k.cols[0] && is_key_type(c.ty))
            else {
                return true;
            };
            (c.is_pk, c.is_unique, c.nullable) = (true, true, false);
            false
        });
        for c in cols.iter_mut().filter(|c| c.def.is_pk) {
            let own = !c.key_name.is_empty() && c.key_name != format!("{plain}_pkey");
            if own || !is_key_type(c.def.ty) {
                (c.def.is_pk, c.def.is_unique) = (false, false);
                let name = std::mem::take(&mut c.key_name);
                keys.push(KeyDef { name, cols: vec![c.def.name.clone()], primary: true, ..KeyDef::default() });
            }
        }
        if cols.iter().filter(|c| c.def.is_pk).count() + keys.iter().filter(|k| k.primary).count() > 1 {
            fail!("42P16", "multiple primary keys for table \"{plain}\" are not allowed");
        }
        Ok(())
    }

    fn table_element(&mut self, t: &mut NewTable) -> Res<()> {
        let name = if self.eat_word("CONSTRAINT") { self.name()? } else { String::new() };
        match self.table_constraint(name)? {
            Some(Alter::AddKey(k)) => t.keys.push(k),
            Some(Alter::AddCheck(c)) => t.checks.push(c),
            Some(Alter::AddForeign(f)) => t.foreign.push(f),
            Some(_) => {}
            None if self.at_word("LIKE")
                && (self.peek(2).kind != Tok::Ident
                    || self.is_word(2, "INCLUDING")
                    || self.is_word(2, "EXCLUDING")) =>
            {
                self.pos += 1;
                let from = self.table_name()?;
                let mut with = Including::default();
                loop {
                    let on = self.eat_word("INCLUDING");
                    if !on && !self.eat_word("EXCLUDING") {
                        break;
                    }
                    match self.name()?.as_str() {
                        "all" => with = Including { defaults: on, indexes: on, constraints: on },
                        "defaults" => with.defaults = on,
                        "indexes" => with.indexes = on,
                        "constraints" => with.constraints = on,
                        "comments" | "compression" | "generated" | "identity" | "statistics" | "storage" => {}
                        _ => return Err(self.unexpected()),
                    }
                }
                t.like.push((t.cols.len(), from, with));
            }
            None => {
                let mut c = self.column()?;
                if t.cols.iter().any(|x| x.def.name == c.def.name) {
                    fail!("42701", "column \"{}\" specified more than once", c.def.name);
                }
                if c.def.is_unique && !c.def.is_pk {
                    let name = std::mem::take(&mut c.key_name);
                    t.keys.push(KeyDef { name, cols: vec![c.def.name.clone()], ..KeyDef::default() });
                }
                c.def.is_unique = c.def.is_pk;
                t.checks.append(&mut c.checks);
                t.foreign.append(&mut c.foreign);
                t.cols.push(c);
            }
        }
        Ok(())
    }

    fn create_index(&mut self, unique: bool) -> Res<Stmt> {
        self.eat_word("CONCURRENTLY");
        let if_not_exists = self.if_not_exists()?;
        let name = if self.at_word("ON") { String::new() } else { self.table_name()? };
        self.expect_word("ON")?;
        self.eat_word("ONLY");
        let table = self.table_name()?;
        let (mut kind, mut odd) = (IndexKind::BTree, None);
        if self.eat_word("USING") {
            match self.name()?.as_str() {
                "hash" => kind = IndexKind::Hash,
                "btree" => {}
                other => odd = Some(format!("{other} index")),
            }
        }
        let parts = self.in_parens(|p| {
            let name = matches!(p.peek(0).kind, Tok::Ident | Tok::QuotedIdent);
            let plain = name && !matches!(p.peek(1).kind, Tok::LParen | Tok::Dot);
            let mut part = if plain {
                IndexPart { name: p.name()?, ..IndexPart::default() }
            } else {
                let from = p.pos;
                let e = p.primary()?;
                let sql = p.bare_since(from);
                // `(a)` is a column, too.
                match e {
                    Expr::Col { table: None, name } => IndexPart { name, ..IndexPart::default() },
                    _ => IndexPart { sql, ..IndexPart::default() },
                }
            };
            // COLLATE, operator class, direction, place of NULL
            while !p.at(Tok::Comma) && !p.at(Tok::RParen) {
                match p.peek(0).kind {
                    Tok::Eof => return Err(p.unexpected()),
                    Tok::LParen => p.skip_parens()?,
                    _ if p.eat_word("DESC") => part.order = DESC | NULLS_FIRST,
                    _ if p.eat_word("NULLS") => match p.name()?.as_str() {
                        "first" => part.order |= NULLS_FIRST,
                        "last" => part.order &= !NULLS_FIRST,
                        _ => return Err(p.unexpected()),
                    },
                    _ => p.pos += 1,
                }
            }
            Ok(part)
        })?;
        let mut pred = String::new();
        while !self.at_end() {
            if self.eat_word("WHERE") {
                let from = self.pos;
                self.expr()?;
                pred = self.bare_since(from);
            } else if self.skip_any(&["INCLUDE", "WITH"]) {
                self.skip_parens()?;
            } else if self.eat_word("TABLESPACE") {
                self.name()?;
            } else if self.eat_word("NULLS") {
                if self.eat_word("NOT") {
                    odd = odd.or(Some("NULLS NOT DISTINCT index".to_owned()));
                }
                self.expect_word("DISTINCT")?;
            } else {
                return Err(self.unexpected());
            }
        }
        if let Some(odd) = odd {
            // Without uniqueness, an index only makes things faster: leaving it out changes no result.
            return Ok(if unique {
                Stmt::Unsupported { what: format!("unique {odd} \"{name}\"") }
            } else {
                Stmt::Ignored { tag: "CREATE INDEX".to_owned(), what: format!("{odd} \"{name}\"") }
            });
        }
        Ok(Stmt::CreateIndex { name, if_not_exists, unique, table, parts, kind, pred })
    }

    // ---- DROP

    /// CASCADE, or RESTRICT and nothing.
    fn cascade(&mut self) -> bool {
        let hit = self.eat_word("CASCADE");
        self.eat_word("RESTRICT");
        hit
    }

    /// Extensions whose functions are built in, and others that bloodpg can do without.
    fn create_extension(&mut self) -> Res<Stmt> {
        self.expect_word("EXTENSION")?;
        self.if_not_exists()?;
        let name = self.name()?;
        self.skip_statement();
        // Without these there are types or functions that what follows will need.
        let missing = [
            "postgis",
            "vector",
            "citext",
            "hstore",
            "ltree",
            "cube",
            "earthdistance",
            "isn",
            "seg",
            "pg_cron",
            "timescaledb",
            "postgres_fdw",
            "dblink",
            "file_fdw",
            "intarray",
            "tablefunc",
            "xml2",
            "pg_partman",
            "pgmq",
            "pg_net",
            "age",
        ];
        if missing.iter().any(|m| name.starts_with(m)) {
            fail!("0A000", "extension \"{name}\" is not available");
        }
        let there = ["plpgsql", "pg_stat_statements"].contains(&name.as_str());
        let what = if there { String::new() } else { format!("CREATE EXTENSION \"{name}\"") };
        Ok(Stmt::Ignored { tag: "CREATE EXTENSION".to_owned(), what })
    }

    pub(super) fn drop(&mut self) -> Res<Stmt> {
        if self.eat_word("TRIGGER") {
            return self.drop_trigger();
        }
        if let Some(w) = self.at_any(&["FUNCTION", "PROCEDURE", "ROUTINE"]) {
            self.pos += 1;
            let if_exists = self.if_exists()?;
            let names = self.list(Self::function_name)?;
            let procedure = if w == "ROUTINE" { None } else { Some(w == "PROCEDURE") };
            return Ok(Stmt::DropFunction { procedure, names, if_exists, cascade: self.cascade() });
        }
        let ignored = ["POLICY", "EXTENSION", "PUBLICATION", "ROLE", "USER", "STATISTICS"];
        if let Some(word) = self.at_any(&ignored) {
            self.skip_statement();
            return Ok(Stmt::Ignored { tag: format!("DROP {word}"), what: format!("DROP {word}") });
        }
        if self.eat_word("INDEX") {
            self.eat_word("CONCURRENTLY");
            let if_exists = self.if_exists()?;
            let names = self.list(Self::table_name)?;
            return Ok(Stmt::DropIndex { names, if_exists, cascade: self.cascade() });
        }
        if self.eat_word("TABLE") {
            let if_exists = self.if_exists()?;
            let names = self.list(Self::table_name)?;
            return Ok(Stmt::DropTable { names, if_exists, cascade: self.cascade() });
        }
        let thing = if self.eat_word("MATERIALIZED") {
            self.expect_word("VIEW")?;
            Thing::MaterializedView
        } else if let Some(w) = self.at_any(&["SCHEMA", "TYPE", "DOMAIN", "VIEW", "SEQUENCE"]) {
            self.pos += 1;
            match w {
                "SCHEMA" => Thing::Schema,
                "TYPE" => Thing::Type,
                "DOMAIN" => Thing::Domain,
                "VIEW" => Thing::View,
                _ => Thing::Sequence,
            }
        } else {
            let word = self.raw(self.peek(0))?.to_ascii_uppercase();
            if !matches!(self.peek(0).kind, Tok::Ident) {
                return Err(self.unexpected());
            }
            self.skip_statement();
            return Ok(Stmt::Unsupported { what: format!("DROP {word}") });
        };
        let if_exists = self.if_exists()?;
        let names = self.list(Self::table_name)?;
        Ok(Stmt::Drop { thing, names, if_exists, cascade: self.cascade() })
    }

    // ---- ALTER

    pub(super) fn alter(&mut self) -> Res<Stmt> {
        if self.eat_word("TABLE") {
            return self.alter_table();
        }
        let materialized = self.at_word("MATERIALIZED") && self.is_word(1, "VIEW");
        self.pos += usize::from(materialized);
        if let Some(word) = self.at_any(&["SEQUENCE", "INDEX", "TYPE", "VIEW", "DOMAIN"]) {
            self.pos += 1;
            let what = if materialized { "MATERIALIZED VIEW" } else { word };
            let if_exists = self.if_exists()?;
            let name = self.table_name()?;
            let nothing = |p: &mut Self| {
                p.skip_statement();
                Ok(Stmt::Ignored { tag: format!("ALTER {what}"), what: String::new() })
            };
            if self.at_any(&["OWNER", "DEPENDS", "ATTACH", "CLUSTER"]).is_some() {
                return nothing(self);
            }
            let alter = |table, action| Ok(Stmt::Alter { what, table, if_exists, actions: vec![action] });
            if self.at_word("SET") && self.is_word(1, "SCHEMA") {
                self.pos += 2;
                let schema = self.name()?;
                return match word {
                    "TYPE" | "DOMAIN" => Ok(Stmt::AlterType { name, what, action: AlterType::SetSchema(schema) }),
                    "INDEX" => Err(self.unexpected()),
                    _ => alter(name, Alter::SetSchema(schema)),
                };
            }
            let rename = if self.at_word("RENAME") && self.is_word(1, "TO") {
                self.pos += 2;
                Some(self.table_name()?)
            } else {
                None
            };
            return match (word, rename) {
                ("SEQUENCE", rename) => {
                    let options = if rename.is_some() { SequenceOptions::default() } else { self.sequence_options()? };
                    Ok(Stmt::AlterSequence { name, if_exists, options, rename })
                }
                ("INDEX", Some(new)) => Ok(Stmt::RenameIndex { name, new, if_exists }),
                ("TYPE" | "DOMAIN", Some(new)) => Ok(Stmt::AlterType { name, what, action: AlterType::Rename(new) }),
                ("TYPE", None) => self.alter_type(name),
                ("DOMAIN", None) => self.alter_domain(name),
                ("VIEW", Some(new)) => alter(name, Alter::Rename(new)),
                ("VIEW", None) if self.eat_word("RENAME") => {
                    self.eat_word("COLUMN");
                    let old = self.name()?;
                    self.expect_word("TO")?;
                    alter(name, Alter::RenameColumn { old, new: self.name()? })
                }
                ("VIEW", None) if self.at_word("ALTER") => {
                    self.skip_statement();
                    Ok(Stmt::Unsupported { what: format!("ALTER {what} ... ALTER COLUMN") })
                }
                _ => nothing(self),
            };
        }
        if self.eat_word("SCHEMA") {
            let name = self.name()?;
            if self.eat_word("RENAME") {
                self.expect_word("TO")?;
                return Ok(Stmt::RenameSchema { name, new: self.name()? });
            }
            self.skip_statement();
            return Ok(Stmt::Ignored { tag: "ALTER SCHEMA".to_owned(), what: String::new() });
        }
        if self.skip_any(&["FUNCTION", "PROCEDURE", "ROUTINE"]) {
            return self.alter_function();
        }
        if self.eat_word("TRIGGER") {
            let name = self.name()?;
            self.expect_word("ON")?;
            let table = self.table_name()?;
            self.expect_words(&["RENAME", "TO"])?;
            return Ok(Stmt::RenameTrigger { name, table, new: self.name()? });
        }
        let word = self.raw(self.peek(0))?.to_ascii_uppercase();
        let more = match (word.as_str(), self.peek(1).kind) {
            ("DEFAULT", Tok::Ident) => " PRIVILEGES",
            _ => "",
        };
        let what = format!("ALTER {word}{more}");
        let from = self.pos;
        self.skip_statement();
        let has = |w: &str| (from..self.pos).any(|i| self.is_word_at(i, w));
        if word == "SYSTEM" {
            return Ok(Stmt::Unsupported { what });
        }
        if matches!(word.as_str(), "ROLE" | "USER" | "GROUP") && has("PASSWORD") {
            // Nobody should believe that the old password is not valid any more.
            return Ok(Stmt::Unsupported {
                what: "changing passwords other than in the file of --password-file".into(),
            });
        }
        let what = if has("OWNER") { String::new() } else { what };
        Ok(Stmt::Ignored { tag: format!("ALTER {word}{more}"), what })
    }

    /// What stands behind the name in ALTER DOMAIN.
    fn alter_domain(&mut self, name: String) -> Res<Stmt> {
        let action = if self.eat_word("ADD") {
            let own = if self.eat_word("CONSTRAINT") { self.name()? } else { String::new() };
            if self.eat_word("NOT") {
                self.expect_word("NULL")?;
                AlterType::SetNotNull(true)
            } else {
                self.expect_word("CHECK")?;
                let sql = self.condition()?;
                let trusted = self.ends()?.trusted;
                AlterType::AddCheck(CheckDef { name: own, sql, trusted, ..CheckDef::default() })
            }
        } else if self.eat_word("DROP") {
            if self.eat_word("DEFAULT") {
                AlterType::SetDefault(String::new())
            } else if self.eat_word("NOT") {
                self.expect_word("NULL")?;
                AlterType::SetNotNull(false)
            } else {
                self.expect_word("CONSTRAINT")?;
                let if_exists = self.if_exists()?;
                let name = self.name()?;
                self.cascade();
                AlterType::DropCheck { name, if_exists }
            }
        } else if self.eat_word("SET") {
            if self.eat_word("DEFAULT") {
                let from = self.pos;
                self.expr()?;
                AlterType::SetDefault(self.source_since(from))
            } else {
                self.expect_words(&["NOT", "NULL"])?;
                AlterType::SetNotNull(true)
            }
        } else if self.eat_word("RENAME") {
            self.expect_word("CONSTRAINT")?;
            let old = self.name()?;
            self.expect_word("TO")?;
            AlterType::RenameCheck { old, new: self.name()? }
        } else {
            self.expect_words(&["VALIDATE", "CONSTRAINT"])?;
            AlterType::ValidateCheck(self.name()?)
        };
        Ok(Stmt::AlterType { name, what: "DOMAIN", action })
    }

    fn alter_type(&mut self, name: String) -> Res<Stmt> {
        if self.eat_word("ADD") {
            if !self.eat_word("VALUE") {
                self.skip_statement();
                return Ok(Stmt::Unsupported { what: "ALTER TYPE ... ADD ATTRIBUTE".to_owned() });
            }
            let if_not_exists = self.if_not_exists()?;
            let label = self.text()?.as_str().to_owned();
            let before = self.eat_word("BEFORE");
            let beside =
                if before || self.eat_word("AFTER") { Some((self.text()?.as_str().to_owned(), before)) } else { None };
            let action = AlterType::Add { label, if_not_exists, beside };
            return Ok(Stmt::AlterType { name, what: "TYPE", action });
        }
        self.expect_words(&["RENAME", "VALUE"])?;
        let old = self.text()?.as_str().to_owned();
        self.expect_word("TO")?;
        let new = self.text()?.as_str().to_owned();
        Ok(Stmt::AlterType { name, what: "TYPE", action: AlterType::RenameValue { old, new } })
    }

    fn alter_table(&mut self) -> Res<Stmt> {
        let if_exists = self.if_exists()?;
        self.eat_word("ONLY");
        let table = self.table_name()?;
        self.eat(Tok::Star);
        let actions = self.list(Self::alter_action)?;
        Ok(Stmt::Alter { what: "TABLE", table, if_exists, actions })
    }

    fn alter_action(&mut self) -> Res<Alter> {
        if self.eat_word("ADD") {
            if !self.at_word("COLUMN") {
                let name = if self.eat_word("CONSTRAINT") { self.name()? } else { String::new() };
                if let Some(a) = self.table_constraint(name)? {
                    return Ok(a);
                }
            }
            self.eat_word("COLUMN");
            let if_not_exists = self.if_not_exists()?;
            return Ok(Alter::AddColumn { col: Box::new(self.column()?), if_not_exists });
        }
        if self.eat_word("DROP") {
            let constraint = self.eat_word("CONSTRAINT");
            if !constraint {
                self.eat_word("COLUMN");
            }
            let if_exists = self.if_exists()?;
            let name = self.name()?;
            let cascade = self.cascade();
            return Ok(if constraint {
                Alter::DropConstraint { name, if_exists, cascade }
            } else {
                Alter::DropColumn { col: name, if_exists, cascade }
            });
        }
        if self.eat_word("RENAME") {
            if self.eat_word("TO") {
                return Ok(Alter::Rename(self.table_name()?));
            }
            let constraint = self.eat_word("CONSTRAINT");
            if !constraint {
                self.eat_word("COLUMN");
            }
            let old = self.name()?;
            self.expect_word("TO")?;
            let new = self.name()?;
            return Ok(if constraint {
                Alter::RenameConstraint { old, new }
            } else {
                Alter::RenameColumn { old, new }
            });
        }
        if self.eat_word("VALIDATE") {
            self.expect_word("CONSTRAINT")?;
            return Ok(Alter::Validate(self.name()?));
        }
        if self.at_word("SET") && self.is_word(1, "SCHEMA") {
            self.pos += 2;
            return Ok(Alter::SetSchema(self.name()?));
        }
        if self.eat_word("ALTER") {
            if self.eat_word("CONSTRAINT") {
                fail!("0A000", "ALTER CONSTRAINT is not supported by bloodpg");
            }
            self.eat_word("COLUMN");
            let col = self.name()?;
            return Ok(match self.alter_column()? {
                Some(action) => Alter::Column { col, action },
                None => Alter::Nothing,
            });
        }
        if self.at_any(&["OWNER", "SET", "RESET", "CLUSTER", "REPLICA"]).is_some() {
            self.skip_action()?;
            return Ok(Alter::Nothing);
        }
        if let Some(word) = self.at_any(&["ENABLE", "DISABLE"]) {
            self.pos += 1;
            let always = word == "ENABLE" && self.eat_word("ALWAYS");
            if !always && word == "ENABLE" && self.at_word("REPLICA") && self.is_word(1, "TRIGGER") {
                fail!("0A000", "triggers for replicas are not supported by bloodpg");
            }
            if self.eat_word("TRIGGER") {
                let name = if self.skip_any(&["ALL", "USER"]) { None } else { Some(self.name()?) };
                return Ok(Alter::Triggers { name, on: word == "ENABLE" });
            }
            if word == "DISABLE" && self.at_word("ROW") {
                self.skip_action()?;
                return Ok(Alter::Nothing);
            }
            fail!("0A000", "ALTER TABLE ... {word} for rules and policies is not supported by bloodpg");
        }
        let word = self.raw(self.peek(0))?.to_ascii_uppercase();
        if self.peek(0).kind != Tok::Ident {
            return Err(self.unexpected());
        }
        fail!("0A000", "ALTER TABLE ... {word} is not supported by bloodpg")
    }

    /// Everything up to the next action or the end.
    fn skip_action(&mut self) -> Res<()> {
        while !self.at_end() && !self.at(Tok::Comma) {
            if self.at(Tok::LParen) { self.skip_parens()? } else { self.pos += 1 }
        }
        Ok(())
    }

    /// `None`: nothing that matters here.
    fn alter_column(&mut self) -> Res<Option<AlterCol>> {
        if self.eat_word("DROP") {
            if self.eat_word("DEFAULT") {
                return Ok(Some(AlterCol::DropDefault));
            }
            if self.eat_word("IDENTITY") {
                return Ok(Some(AlterCol::DropIdentity { if_exists: self.if_exists()? }));
            }
            if self.eat_word("EXPRESSION") {
                self.if_exists()?;
                return Ok(Some(AlterCol::DropExpression));
            }
            self.expect_words(&["NOT", "NULL"])?;
            return Ok(Some(AlterCol::DropNotNull));
        }
        if self.eat_word("ADD") {
            self.expect_word("GENERATED")?;
            let always = self.eat_word("ALWAYS");
            if !always {
                self.expect_words(&["BY", "DEFAULT"])?;
            }
            self.expect_words(&["AS", "IDENTITY"])?;
            let mut options = SequenceOptions::default();
            if self.eat(Tok::LParen) {
                options = self.sequence_options()?;
                self.expect(Tok::RParen)?;
            }
            return Ok(Some(AlterCol::AddIdentity { always, options }));
        }
        if self.at_word("RESTART") || self.at_word("SET") && self.is_word(1, "GENERATED") {
            return self.set_identity().map(Some);
        }
        let set = self.eat_word("SET");
        if set && self.eat_word("DEFAULT") {
            let from = self.pos;
            let e = self.expr()?;
            let mut c = ColDef::new("", TypeId::Text);
            set_default(&mut c, &e, self.source_since(from));
            return Ok(Some(match c.default {
                _ if !c.default_expr.is_empty() => AlterCol::SetDefaultExpr(c.default_expr),
                Value::Null => AlterCol::DropDefault,
                v => AlterCol::SetDefault(v),
            }));
        }
        if set && self.eat_word("NOT") {
            self.expect_word("NULL")?;
            return Ok(Some(AlterCol::SetNotNull));
        }
        if set && self.at_any(&["STATISTICS", "STORAGE", "COMPRESSION"]).is_some() || self.at(Tok::LParen) {
            self.skip_action()?;
            return Ok(None);
        }
        if set {
            self.expect_word("DATA")?;
        }
        if !self.eat_word("TYPE") {
            return Err(self.unexpected());
        }
        let t = self.type_name()?;
        if self.eat_word("COLLATE") {
            self.collation()?;
        }
        let mut using = String::new();
        if self.eat_word("USING") {
            let from = self.pos;
            self.expr()?;
            using = self.source_since(from);
        }
        Ok(Some(AlterCol::SetType { ty: t.ty, decl: t.decl, using }))
    }

    fn set_identity(&mut self) -> Res<AlterCol> {
        let (mut always, mut options) = (None, SequenceOptions::default());
        loop {
            if self.at_word("SET") && self.is_word(1, "GENERATED") {
                self.pos += 2;
                always = Some(self.eat_word("ALWAYS"));
                if always == Some(false) {
                    self.expect_words(&["BY", "DEFAULT"])?;
                }
            } else if self.eat_word("RESTART") {
                let number = self.eat_word("WITH") || matches!(self.peek(0).kind, Tok::Int | Tok::Minus);
                options.restart = Some(if number { Some(self.whole_number()?) } else { None });
            } else if self.at_end() || self.at(Tok::Comma) {
                return Ok(AlterCol::SetIdentity { always, options });
            } else {
                fail!("0A000", "this option of an identity column is not supported by bloodpg");
            }
        }
    }

    // ---- COMMENT

    pub(super) fn comment(&mut self) -> Res<Stmt> {
        self.expect_word("ON")?;
        let word = self.name()?;
        let mut about = match word.as_str() {
            "table" => About::Table,
            "column" => About::Column,
            "index" => About::Index,
            "view" => About::View,
            "sequence" => About::Sequence,
            "type" | "domain" => About::Type,
            "schema" => About::Schema,
            "constraint" => About::Constraint,
            "database" => About::Database,
            "function" | "procedure" | "routine" => About::Function,
            "trigger" => About::Trigger,
            "materialized" => {
                self.expect_word("VIEW")?;
                About::View
            }
            _ => About::Other,
        };
        if about == About::Other {
            self.skip_statement();
            return Ok(Stmt::Ignored {
                tag: "COMMENT".to_owned(),
                what: format!("COMMENT ON {}", word.to_uppercase()),
            });
        }
        if about == About::Function {
            let (name, args) = self.function_name()?;
            self.expect_word("IS")?;
            let text = if self.eat_word("NULL") { None } else { Some(self.text()?.as_str().to_owned()) };
            let types = args.map(|a| a.into_iter().map(|a| a.ty).collect::<Vec<_>>().join(", "));
            return Ok(Stmt::Comment { about, name, part: types.unwrap_or_default(), text });
        }
        let (mut name, mut part) = (self.name()?, String::new());
        let mut parts = vec![name.clone()];
        while self.eat(Tok::Dot) {
            parts.push(self.name()?);
        }
        if about == About::Column {
            part = parts.pop().unwrap_or_default();
        }
        name = parts.join(".");
        if matches!(about, About::Constraint | About::Trigger) {
            self.expect_word("ON")?;
            part = self.table_name()?;
            // Those of domains have no place here.
            if part == "domain" && !self.at_word("IS") {
                about = About::Other;
                self.name()?;
            }
        }
        self.expect_word("IS")?;
        let text = if self.eat_word("NULL") { None } else { Some(self.text()?.as_str().to_owned()) };
        Ok(Stmt::Comment { about, name, part, text })
    }
}

/// The largest number that a column can hold.
pub fn largest(c: &ColDef) -> Option<i64> {
    match c.ty {
        TypeId::Int2 => Some(i64::from(i16::MAX)),
        TypeId::Int4 => Some(i64::from(i32::MAX)),
        _ => None,
    }
}
