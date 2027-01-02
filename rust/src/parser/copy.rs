//! COPY and its options.

use super::*;
use crate::ast::{Copy, Format, Header};

/// What follows the name of an option.
#[derive(Clone, Debug, PartialEq)]
enum Given {
    Nothing,
    /// A text, a number or a word.
    Text(String),
    Star,
    Names(Vec<String>),
}

fn is_line_end(s: &str) -> bool {
    s.contains(['\n', '\r'])
}

impl Parser<'_> {
    pub(super) fn copy(&mut self) -> Res<Stmt> {
        let mut c = Copy { table: String::new(), ..Copy::default() };
        if self.eat(Tok::LParen) {
            c.query = Some(Arc::new(self.statement()?));
            self.expect(Tok::RParen)?;
        } else {
            self.eat_word("BINARY");
            c.table = self.table_name()?;
            c.cols = if self.at(Tok::LParen) { Some(self.in_parens(Self::name)?) } else { None };
        }
        let from = c.query.is_none() && self.eat_word("FROM");
        if !from {
            self.expect_word("TO")?;
        }
        if self.at_word("PROGRAM") {
            fail!("0A000", "COPY ... PROGRAM is not supported by bloodpg");
        }
        if !self.eat_word(if from { "STDIN" } else { "STDOUT" }) {
            c.path = Some(self.text()?.as_str().to_owned());
        }
        let mut given = Vec::new();
        if self.at_word("DELIMITERS") || self.at_word("USING") {
            self.eat_word("USING");
            self.expect_word("DELIMITERS")?;
            given.push(("delimiter".to_owned(), Given::Text(self.text()?.as_str().to_owned())));
        }
        self.eat_word("WITH");
        if self.at(Tok::LParen) {
            self.pos += 1;
            given.extend(self.list(Self::copy_option)?);
            self.expect(Tok::RParen)?;
        } else {
            while !self.at_end() && !self.at_word("WHERE") {
                given.push(self.old_copy_option()?);
            }
        }
        (c.format, c.freeze) = copy_format(&given, from)?;
        if self.at_word("WHERE") {
            if !from {
                fail!("42601", "WHERE clause not allowed with COPY TO");
            }
            c.filter = self.where_clause()?;
        }
        Ok(if from { Stmt::CopyFrom(c) } else { Stmt::CopyTo(c) })
    }

    /// `name`, `name value`, `name *` or `name (a, b)`.
    fn copy_option(&mut self) -> Res<(String, Given)> {
        let name = self.name()?;
        let given = if self.at(Tok::Comma) || self.at(Tok::RParen) {
            Given::Nothing
        } else if self.eat(Tok::Star) {
            Given::Star
        } else if self.at(Tok::LParen) {
            Given::Names(self.in_parens(Self::name)?)
        } else if self.at_text() {
            Given::Text(self.text()?.as_str().to_owned())
        } else {
            let from = self.pos;
            self.eat(Tok::Minus);
            if self.eat(Tok::Int) || self.eat(Tok::Num) {
                Given::Text(self.source_since(from))
            } else {
                Given::Text(self.name()?)
            }
        };
        Ok((name, given))
    }

    /// The form without parentheses, from before PostgreSQL 9.0.
    fn old_copy_option(&mut self) -> Res<(String, Given)> {
        let word = |s: &str| Given::Text(s.to_owned());
        let all = ["CSV", "BINARY", "HEADER", "FREEZE", "DELIMITER", "NULL", "QUOTE", "ESCAPE", "ENCODING", "FORCE"];
        let Some(w) = self.at_any(&all) else { return Err(self.unexpected()) };
        self.pos += 1;
        Ok(match w {
            "CSV" | "BINARY" => ("format".into(), word(&w.to_lowercase())),
            "HEADER" | "FREEZE" => (w.to_lowercase(), word("true")),
            "ENCODING" => ("encoding".into(), word(self.text()?.as_str())),
            "FORCE" => {
                let name = if self.eat_word("QUOTE") {
                    "force_quote"
                } else if self.eat_word("NOT") {
                    self.expect_word("NULL")?;
                    "force_not_null"
                } else {
                    self.expect_word("NULL")?;
                    "force_null"
                };
                let given = if self.eat(Tok::Star) { Given::Star } else { Given::Names(self.list(Self::name)?) };
                (name.into(), given)
            }
            _ => {
                self.eat_word("AS");
                (w.to_lowercase(), word(self.text()?.as_str()))
            }
        })
    }
}

/// Put the options together as PostgreSQL does it, and refuse what does not fit. Also returns whether FREEZE is on.
fn copy_format(given: &[(String, Given)], from: bool) -> Res<(Format, bool)> {
    let mut seen: Vec<&str> = Vec::new();
    let (mut f, mut freeze) = (Format::default(), false);
    let (mut delimiter, mut null, mut quote, mut escape): (Option<&str>, Option<&str>, Option<&str>, Option<&str>) =
        (None, None, None, None);
    let mut csv = false;
    for (name, value) in given {
        if seen.contains(&name.as_str()) {
            fail!("42601", "conflicting or redundant options");
        }
        seen.push(name);
        let text = || match value {
            Given::Text(s) => Ok(s.as_str()),
            _ => fail!("42601", "{name} requires a parameter"),
        };
        let boolean = || match value {
            Given::Nothing => Ok(true),
            Given::Text(s) => match s.to_ascii_lowercase().as_str() {
                "true" | "on" | "1" => Ok(true),
                "false" | "off" | "0" => Ok(false),
                _ => Err(()),
            },
            _ => Err(()),
        };
        let names = || match value {
            Given::Star => Ok(Vec::new()),
            Given::Names(n) => Ok(n.clone()),
            _ => fail!("22023", "argument to option \"{name}\" must be a list of column names"),
        };
        match name.as_str() {
            "format" => match text()? {
                "text" => csv = false,
                "csv" => csv = true,
                "binary" => fail!("0A000", "bloodpg supports COPY in the formats text and csv only"),
                other => fail!("22023", "COPY format \"{other}\" not recognized"),
            },
            "freeze" => {
                freeze = boolean().map_err(|()| pg_err("42601", "freeze requires a Boolean value"))?;
            }
            "delimiter" => delimiter = Some(text()?),
            "null" => null = Some(text()?),
            "default" => f.default = Some(text()?.to_owned()),
            "header" => {
                f.header = match (boolean(), value) {
                    (Ok(true), _) => Header::On,
                    (Ok(false), _) => Header::Off,
                    (_, Given::Text(s)) if s.eq_ignore_ascii_case("match") && from => Header::Match,
                    (_, Given::Text(s)) if s.eq_ignore_ascii_case("match") => {
                        fail!("0A000", "cannot use \"match\" with HEADER in COPY TO")
                    }
                    _ => fail!("42601", "header requires a Boolean value or \"match\""),
                }
            }
            "quote" => quote = Some(text()?),
            "escape" => escape = Some(text()?),
            "force_quote" => f.force_quote = Some(names()?),
            "force_not_null" => f.force_not_null = Some(names()?),
            "force_null" => f.force_null = Some(names()?),
            "encoding" => match text()?.to_ascii_lowercase().replace(['-', '_', ' '], "").as_str() {
                "utf8" | "unicode" => {}
                e if ["sqlascii", "latin", "iso8859", "win", "windows", "koi8", "euc", "sjis", "big5", "gb"]
                    .iter()
                    .any(|k| e.starts_with(k)) =>
                {
                    fail!("0A000", "bloodpg supports only UTF8")
                }
                _ => fail!("22023", "argument to option \"encoding\" must be a valid encoding name"),
            },
            "on_error" if !from => fail!("22023", "COPY ON_ERROR cannot be used with COPY TO"),
            "on_error" => {
                f.skip_bad = match text()?.to_ascii_lowercase().as_str() {
                    "stop" => false,
                    "ignore" => true,
                    _ => fail!("22023", "COPY ON_ERROR \"{}\" not recognized", text()?),
                };
            }
            "log_verbosity" => {
                f.verbose = match text()?.to_ascii_lowercase().as_str() {
                    "default" => false,
                    "verbose" => true,
                    _ => fail!("22023", "COPY LOG_VERBOSITY \"{}\" not recognized", text()?),
                };
            }
            _ => fail!("42601", "option \"{name}\" not recognized"),
        }
    }
    f.csv = csv;
    let null = null.unwrap_or(if csv { "" } else { "\\N" });
    let delimiter = delimiter.unwrap_or(if csv { "," } else { "\t" });
    let [d] = *delimiter.as_bytes() else {
        fail!("0A000", "COPY delimiter must be a single one-byte character");
    };
    if is_line_end(delimiter) {
        fail!("22023", "COPY delimiter cannot be newline or carriage return");
    }
    if is_line_end(null) {
        fail!("22023", "COPY null representation cannot use newline or carriage return");
    }
    if f.default.as_deref().is_some_and(is_line_end) {
        fail!("22023", "COPY default representation cannot use newline or carriage return");
    }
    if !csv && matches!(d, b'\\' | b'.' | b'a'..=b'z' | b'0'..=b'9') {
        fail!("22023", "COPY delimiter cannot be \"{delimiter}\"");
    }
    let single = |what: &str, v: Option<&str>, usual: u8| match v.map(str::as_bytes) {
        None => Ok(usual),
        Some(_) if !csv => fail!("0A000", "COPY {} requires CSV mode", what.to_uppercase()),
        Some([b]) => Ok(*b),
        Some(_) => fail!("0A000", "COPY {what} must be a single one-byte character"),
    };
    (f.delimiter, f.null) = (d, null.to_owned());
    f.quote = single("quote", quote, b'"')?;
    if csv && f.delimiter == f.quote {
        fail!("22023", "COPY delimiter and quote must be different");
    }
    f.escape = single("escape", escape, f.quote)?;
    for (name, set, reads) in [
        ("FORCE_QUOTE", f.force_quote.is_some(), false),
        ("FORCE_NOT_NULL", f.force_not_null.is_some(), true),
        ("FORCE_NULL", f.force_null.is_some(), true),
    ] {
        if set && !csv {
            fail!("0A000", "COPY {name} requires CSV mode");
        }
        if set && reads != from {
            let (code, to) = if from { ("0A000", "FROM") } else { ("22023", "TO") };
            return Err(pg_err(code, format!("COPY {name} cannot be used with COPY {to}")));
        }
    }
    let inside = |text: &str, b: u8| text.as_bytes().contains(&b);
    if inside(null, d) {
        fail!("22023", "COPY delimiter character must not appear in the NULL specification");
    }
    if csv && inside(null, f.quote) {
        fail!("22023", "CSV quote character must not appear in the NULL specification");
    }
    if freeze && !from {
        fail!("22023", "COPY FREEZE cannot be used with COPY TO");
    }
    if let Some(default) = &f.default {
        if !from {
            fail!("0A000", "COPY DEFAULT cannot be used with COPY TO");
        }
        if inside(default, d) {
            fail!("0A000", "COPY delimiter character must not appear in the DEFAULT specification");
        }
        if csv && inside(default, f.quote) {
            fail!("0A000", "CSV quote character must not appear in the DEFAULT specification");
        }
        if *default == null {
            fail!("0A000", "NULL specification and DEFAULT specification cannot be the same");
        }
    }
    Ok((f, freeze))
}
