//! Dumps, exports, and checks of a whole database.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use crate::ast::{Copy, Stmt};
use crate::copy::{self, Loader};
use crate::database::Database;
use crate::disk::AtomicFile;
use crate::error::{Res, pg_err};
use crate::json::push_string;
use crate::objects::{Counting, Kind, Object, Sequence, Space};
use crate::parser;
use crate::schema::{Identity, IndexKind, IndexSchema, TableSchema, short_name};
use crate::session::Session;
use crate::table::Table;
use crate::value::Value;
use crate::zone::{self, Local};

fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn text(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// `public."t"`. Tables of other schemas are stored as `schema.table`.
fn table_name(name: &str) -> String {
    match name.split_once('.') {
        Some((schema, table)) => format!("{}.{}", ident(schema), ident(table)),
        None => format!("public.{}", ident(name)),
    }
}

fn ident_list<S: AsRef<str>>(names: &[S]) -> String {
    names.iter().map(|n| ident(n.as_ref())).collect::<Vec<_>>().join(", ")
}

fn create_table(s: &TableSchema) -> String {
    let col = |(at, c): (usize, &crate::schema::ColDef)| {
        let mut line = format!("    {} {}", ident(&c.name), c.type_text());
        // The default of a serial column follows once its sequence is there.
        if let Some(g) = &c.generated {
            let _ = write!(line, " GENERATED ALWAYS AS ({}) STORED", g.sql);
        } else if c.has_default() && !c.is_serial && c.identity.is_none() {
            let _ = write!(line, " DEFAULT {}", s.default_text(at));
        }
        if !c.nullable {
            line.push_str(" NOT NULL");
        }
        line
    };
    let mut lines: Vec<String> = s.cols.iter().enumerate().map(col).collect();
    let valid = s.checks.iter().filter(|c| c.valid);
    lines.extend(valid.map(|c| format!("    CONSTRAINT {} CHECK ({})", ident(&c.name), c.sql)));
    format!("CREATE TABLE {} (\n{}\n);\n\n", table_name(&s.name), lines.join(",\n"))
}

fn keys_and_indexes(s: &TableSchema, indexes: &[IndexSchema]) -> String {
    let (mut out, table) = (String::new(), table_name(&s.name));
    let mut key = |name: &str, cols: &str| {
        let name = ident(short_name(name));
        let _ = writeln!(out, "ALTER TABLE ONLY {table} ADD CONSTRAINT {name} PRIMARY KEY ({cols});");
    };
    if let Some(c) = s.pk_col {
        key(&s.pkey_name(), &ident(&s.cols[c].name));
    }
    let own = || indexes.iter().filter(|ix| ix.table_id == s.id);
    let parts = |ix: &IndexSchema| {
        let one = |(i, c): (usize, &usize)| {
            let order = crate::schema::direction(ix.order.get(i).copied().unwrap_or(0));
            match c.checked_sub(crate::schema::EXPR) {
                Some(e) => format!("({}){order}", ix.exprs[e]),
                None => ident(&s.cols[*c].name) + order,
            }
        };
        ix.cols.iter().enumerate().map(one).collect::<Vec<_>>().join(", ")
    };
    own().filter(|ix| ix.primary).for_each(|ix| key(&ix.name, &parts(ix)));
    for ix in own().filter(|ix| !ix.primary) {
        if ix.is_constraint() {
            let (name, cols) = (ident(short_name(&ix.name)), parts(ix));
            let _ = writeln!(out, "ALTER TABLE ONLY {table} ADD CONSTRAINT {name} UNIQUE ({cols});");
            continue;
        }
        let unique = if ix.unique { "UNIQUE " } else { "" };
        let kind = if ix.kind == IndexKind::Hash && !ix.unique { "hash" } else { "btree" };
        let pred = if ix.pred.is_empty() { String::new() } else { format!(" WHERE {}", ix.pred) };
        let (name, cols) = (ident(short_name(&ix.name)), parts(ix));
        let _ = writeln!(out, "CREATE {unique}INDEX {name} ON {table} USING {kind} ({cols}){pred};");
    }
    for c in s.checks.iter().filter(|c| !c.valid) {
        let _ = writeln!(out, "ALTER TABLE {table} ADD CONSTRAINT {} CHECK ({}) NOT VALID;", ident(&c.name), c.sql);
    }
    out
}

fn identity(c: &crate::schema::ColDef) -> Option<&'static str> {
    c.identity.map(|i| if i == Identity::Always { "ALWAYS" } else { "BY DEFAULT" })
}

/// Serial and identity columns, and where they go on.
fn sequences(s: &TableSchema, next: i64) -> String {
    let (mut out, table) = (String::new(), table_name(&s.name));
    if let Some(i) = s.serial_col() {
        let c = &s.cols[i];
        let seq = table_name(&s.serial_name(i));
        let col = ident(&c.name);
        let quoted = text(&seq);
        let value = if next <= 1 { "1, false".to_owned() } else { format!("{}, true", next - 1) };
        if let Some(kind) = identity(c) {
            let _ = write!(
                out,
                "ALTER TABLE {table} ALTER COLUMN {col} ADD GENERATED {kind} AS IDENTITY (SEQUENCE NAME {seq});\n\
                 SELECT pg_catalog.setval({quoted}, {value});\n"
            );
            return out;
        }
        let _ = write!(
            out,
            "CREATE SEQUENCE IF NOT EXISTS {seq};\nALTER SEQUENCE {seq} OWNED BY {table}.{col};\n\
             ALTER TABLE ONLY {table} ALTER COLUMN {col} SET DEFAULT nextval({quoted}::regclass);\n\
             SELECT pg_catalog.setval({quoted}, {value});\n"
        );
    }
    out
}

fn options(c: &Counting) -> String {
    let cycle = if c.cycle { " CYCLE" } else { "" };
    format!("START WITH {} INCREMENT BY {} MINVALUE {} MAXVALUE {}{cycle}", c.start, c.step, c.min, c.max)
}

/// What tables need before they can be made: schemas, types, and sequences of their own.
fn before_tables(db: &Database, all: &[(Arc<Table>, Arc<TableSchema>)]) -> String {
    let mut out = String::new();
    let mut schemas: Vec<String> = all.iter().filter_map(|(_, d)| d.name.split_once('.')).map(|n| n.0.into()).collect();
    for o in db.objects() {
        match &o.kind {
            Kind::Schema => schemas.push(o.name.clone()),
            Kind::Comment(_) => {}
            _ => schemas.extend(o.name.split_once('.').map(|n| n.0.to_owned())),
        }
    }
    schemas.sort_unstable();
    schemas.dedup();
    schemas.retain(|n| !n.starts_with("pg_temp_"));
    for n in schemas {
        let _ = writeln!(out, "CREATE SCHEMA IF NOT EXISTS {};", ident(&n));
    }
    for o in db.objects().iter().filter(|o| !o.name.starts_with("pg_temp_")) {
        let name = table_name(&o.name);
        match &o.kind {
            Kind::Enum(e) => {
                let labels: Vec<String> = e.labels.iter().map(|l| text(l)).collect();
                let _ = writeln!(out, "CREATE TYPE {name} AS ENUM ({});", labels.join(", "));
            }
            Kind::Domain(d) => {
                let _ = write!(out, "CREATE DOMAIN {name} AS {}", d.base);
                if !d.default.is_empty() {
                    let _ = write!(out, " DEFAULT {}", d.default);
                }
                if d.not_null {
                    out.push_str(" NOT NULL");
                }
                for (check, sql) in &d.checks {
                    let _ = write!(out, " CONSTRAINT {} CHECK ({sql})", ident(check));
                }
                out.push_str(";\n");
            }
            Kind::Sequence(q) if !is_identity(db, q) => {
                let _ = writeln!(out, "CREATE SEQUENCE {name} {};", options(&q.counting));
            }
            _ => {}
        }
    }
    out
}

/// The column with which a sequence goes away.
fn owner(db: &Database, q: &Sequence) -> Option<(Arc<TableSchema>, usize)> {
    let (id, col) = q.owner.as_ref()?;
    let d = db.table_by_id(*id)?.schema();
    let i = d.cols.iter().position(|c| c.name == *col)?;
    Some((d, i))
}

fn is_identity(db: &Database, q: &Sequence) -> bool {
    owner(db, q).is_some_and(|(d, i)| d.cols[i].identity.is_some())
}

/// Everything that can only follow once all tables have their rows and keys.
fn after_tables(db: &Database, all: &[(Arc<Table>, Arc<TableSchema>)], indexes: &[IndexSchema]) -> String {
    let mut out = String::new();
    let objects = db.objects();
    let lasting = || objects.iter().filter(|o| !o.name.starts_with("pg_temp_"));
    for o in lasting() {
        let Kind::Sequence(q) = &o.kind else { continue };
        let (seq, (last, called)) = (table_name(&o.name), q.at());
        if let Some((d, i)) = owner(db, q) {
            let (table, col) = (table_name(&d.name), ident(&d.cols[i].name));
            let _ = match identity(&d.cols[i]) {
                Some(kind) => writeln!(
                    out,
                    "ALTER TABLE {table} ALTER COLUMN {col} ADD GENERATED {kind} AS IDENTITY (SEQUENCE NAME {seq} {});",
                    options(&q.counting)
                ),
                None => writeln!(out, "ALTER SEQUENCE {seq} OWNED BY {table}.{col};"),
            };
        }
        let _ = writeln!(out, "SELECT pg_catalog.setval({}, {last}, {called});", text(&seq));
    }
    for (_, d) in all {
        for f in &d.foreign {
            let (table, name) = (table_name(&d.name), ident(&f.name));
            let def = crate::catalog::foreign_text(None, db, d, f);
            let _ = writeln!(out, "ALTER TABLE ONLY {table} ADD CONSTRAINT {name} {def};");
        }
    }
    // A view follows those that it reads.
    let mut views: Vec<&Arc<Object>> = lasting().filter(|o| matches!(o.kind, Kind::View(_))).collect();
    while !views.is_empty() {
        let waits = |o: &Object| {
            let Kind::View(v) = &o.kind else { return false };
            v.uses.iter().any(|u| *u != o.name && views.iter().any(|w| w.name == *u))
        };
        let next = views.iter().position(|o| !waits(o)).unwrap_or(0);
        let o = views.remove(next);
        let Kind::View(v) = &o.kind else { continue };
        let kind = if v.materialized { "MATERIALIZED VIEW" } else { "VIEW" };
        let end = if v.filled { "" } else { " WITH NO DATA" };
        let _ = writeln!(out, "CREATE {kind} {} ({}) AS {}{end};", table_name(&o.name), ident_list(&v.cols), v.sql);
        if let Some(t) = db.table(&o.name).filter(|_| v.materialized) {
            out.push_str(&keys_and_indexes(&t.schema(), indexes));
        }
    }
    for o in lasting() {
        if let Kind::Trigger(t) = &o.kind
            && let Some(sql) = crate::catalog::trigger_sql(None, db, t)
        {
            let _ = writeln!(out, "{sql};");
            if !t.enabled {
                let table = db.table_by_id(t.table).map(|t| t.schema().name.clone()).unwrap_or_default();
                let _ = writeln!(out, "ALTER TABLE {} DISABLE TRIGGER {};", table_name(&table), ident(&t.name));
            }
        }
    }
    for o in lasting() {
        if let Kind::Comment(c) = &o.kind
            && let Some(about) = commented(db, &o.name, indexes)
        {
            let _ = writeln!(out, "COMMENT ON {about} IS {};", text(c));
        }
    }
    out
}

/// What a comment is about, by its place in the catalog.
fn commented(db: &Database, place: &str, indexes: &[IndexSchema]) -> Option<String> {
    let mut parts = place.splitn(3, ':');
    let (kind, id, part) = (parts.next()?, parts.next()?, parts.next()?);
    let table = |id: &str| db.table_by_id(id.parse().ok()?).filter(|t| !t.is_temp).map(|t| t.schema());
    Some(match kind {
        "t" if part.is_empty() => format!("TABLE {}", table_name(&table(id)?.name)),
        "t" => format!("COLUMN {}.{}", table_name(&table(id)?.name), ident(part)),
        "c" => format!("CONSTRAINT {} ON {}", ident(part), table_name(&table(id)?.name)),
        "i" => format!("INDEX {}", table_name(&indexes.iter().find(|ix| ix.id.to_string() == id)?.name)),
        "s" => format!("SCHEMA {}", ident(id)),
        "o" => {
            let o = db.object_by_id(id.parse().ok()?)?;
            let name = table_name(&o.name);
            match &o.kind {
                Kind::View(_) if !part.is_empty() => format!("COLUMN {name}.{}", ident(part)),
                Kind::View(v) if v.materialized => format!("MATERIALIZED VIEW {name}"),
                Kind::View(_) => format!("VIEW {name}"),
                Kind::Sequence(_) => format!("SEQUENCE {name}"),
                Kind::Enum(_) => format!("TYPE {name}"),
                Kind::Domain(_) => format!("DOMAIN {name}"),
                Kind::Schema => format!("SCHEMA {}", ident(&o.name)),
                Kind::Function(f) => {
                    let bare = o.name.split('(').next().unwrap_or_default();
                    let what = if f.procedure { "PROCEDURE" } else { "FUNCTION" };
                    format!("{what} {}({})", table_name(bare), crate::catalog::arguments_sql(None, f, false))
                }
                Kind::Trigger(t) => {
                    format!("TRIGGER {} ON {}", ident(&t.name), table_name(&db.table_by_id(t.table)?.schema().name))
                }
                Kind::Comment(_) => return None,
            }
        }
        _ => return None,
    })
}

/// Lasting tables by name, without those of materialized views.
fn tables(db: &Database) -> Vec<(Arc<Table>, Arc<TableSchema>)> {
    let own = |t: &Arc<Table>| !t.is_temp && db.object(Space::Relation, &t.schema().name).is_none();
    let mut all: Vec<_> = db.tables().into_iter().filter(own).map(|t| (Arc::clone(&t), t.schema())).collect();
    all.sort_by(|a, b| a.1.name.cmp(&b.1.name));
    all
}

fn whole(s: &TableSchema) -> Copy {
    Copy { table: s.name.clone(), ..Copy::default() }
}

/// The functions: with `rows` those whose arguments or results are rows of a table, which has to be there first.
fn functions(db: &Database, rows: bool) -> String {
    let mut out = String::new();
    for o in db.objects() {
        let Kind::Function(f) = &o.kind else { continue };
        let of_table = |ty: &str| matches!(crate::routine::declared(db, "", ty), Ok(crate::routine::Declared::Row(_)));
        if (of_table(&f.returns) || f.args.iter().any(|a| of_table(&a.ty))) == rows {
            let _ = writeln!(out, "{};", crate::catalog::function_sql(None, &o).trim_end());
        }
    }
    out
}

/// Write everything as SQL for PostgreSQL, as of one moment.
pub fn write(s: &mut Session, sink: &mut dyn FnMut(&[u8]) -> Res<()>) -> Res<()> {
    let (pin, times) = (s.pin(), zone::enter(Local::PLAIN));
    let r = write_all(s, sink);
    zone::enter(times);
    s.unpin(pin);
    r
}

fn write_all(s: &mut Session, sink: &mut dyn FnMut(&[u8]) -> Res<()>) -> Res<()> {
    let (all, indexes) = (tables(&s.db), s.db.indexes());
    sink(
        b"-- bloodpg dump for PostgreSQL\nSET client_encoding = 'UTF8';\nSET standard_conforming_strings = on;\n\
          SET timezone = 'UTC';\nSET datestyle = 'ISO, MDY';\nSET row_security = off;\n\
          SET check_function_bodies = off;\n\nBEGIN;\n\n",
    )?;
    sink(before_tables(&s.db, &all).as_bytes())?;
    sink(functions(&s.db, false).as_bytes())?;
    all.iter().try_for_each(|(_, d)| sink(create_table(d).as_bytes()))?;
    sink(functions(&s.db, true).as_bytes())?;
    for (_, d) in &all {
        let given = d.cols.iter().filter(|c| c.generated.is_none());
        let names: Vec<&str> = given.map(|c| c.name.as_str()).collect();
        sink(format!("COPY {} ({}) FROM stdin;\n", table_name(&d.name), ident_list(&names)).as_bytes())?;
        copy::send(s, &whole(d), sink)?;
        sink(b"\\.\n\n")?;
    }
    for (t, d) in &all {
        sink(keys_and_indexes(d, &indexes).as_bytes())?;
        sink(sequences(d, t.serial()).as_bytes())?;
    }
    sink(after_tables(&s.db, &all, &indexes).as_bytes())?;
    sink(b"\nCOMMIT;\n")
}

/// Write `schema.json` and a COPY file for each table, for `scripts/pg_switch.py`.
pub fn export(s: &mut Session, dir: &Path) -> Res<()> {
    let (pin, times) = (s.pin(), zone::enter(Local::PLAIN));
    let r = export_all(s, dir);
    zone::enter(times);
    s.unpin(pin);
    r
}

fn export_all(s: &mut Session, dir: &Path) -> Res<()> {
    let cannot = |e: std::io::Error| pg_err("58030", format!("could not write to \"{}\": {e}", dir.display()));
    fs::create_dir_all(dir).map_err(cannot)?;
    let (all, indexes) = (tables(&s.db), s.db.indexes());
    let mut js = b"{\"tables\":[".to_vec();
    for (n, (t, d)) in all.iter().enumerate() {
        let file = format!("t{n}.copy");
        let mut f = AtomicFile::create(&dir.join(&file)).map_err(cannot)?;
        let rows = copy::send(s, &whole(d), &mut |part| f.write(part).map_err(cannot))?;
        f.commit().map_err(cannot)?;
        let field = |js: &mut Vec<u8>, name: &str, v: &str| {
            js.extend_from_slice(format!("\"{name}\":").as_bytes());
            push_string(js, v);
            js.push(b',');
        };
        js.extend_from_slice(if n > 0 { b",{" } else { b"{" });
        field(&mut js, "name", &d.name);
        field(&mut js, "file", &file);
        field(&mut js, "create_sql", &create_table(d));
        field(&mut js, "keys_sql", &keys_and_indexes(d, &indexes));
        field(&mut js, "sequence_sql", &sequences(d, t.serial()));
        js.extend_from_slice(format!("\"rows\":{rows},\"next_serial\":{},\"columns\":[", t.serial()).as_bytes());
        for (i, c) in d.cols.iter().enumerate() {
            js.extend_from_slice(if i > 0 { b",{" } else { b"{" });
            field(&mut js, "name", &c.name);
            field(&mut js, "type", c.type_text());
            field(&mut js, "default", &if c.is_serial { String::new() } else { d.default_text(i) });
            js.extend_from_slice(format!("\"not_null\":{},\"serial\":{}}}", !c.nullable, c.is_serial).as_bytes());
        }
        js.extend_from_slice(b"]}");
    }
    js.extend_from_slice(b"],");
    // For those who know of them: what has to be there before the tables, and what follows them.
    let before = before_tables(&s.db, &all) + &functions(&s.db, false);
    let after = functions(&s.db, true) + &after_tables(&s.db, &all, &indexes);
    for (name, sql) in [("before_sql", before), ("after_sql", after)] {
        js.extend_from_slice(format!("\"{name}\":").as_bytes());
        push_string(&mut js, &sql);
        js.push(if name == "before_sql" { b',' } else { b'}' });
    }
    js.push(b'\n');
    crate::disk::write_durable(&dir.join("schema.json"), &js).map_err(cannot)
}

// ---- loading

/// Where the text of a dump is at the moment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum Mode {
    #[default]
    Plain,
    /// `'..'`, or with backslashes `E'..'`
    Quoted { escapes: bool },
    /// `".."`
    Name,
    /// `$tag$..$tag$`
    Dollar(Vec<u8>),
    /// `/* .. */`, which can be nested
    Comment(usize),
}

/// Takes a dump apart into statements and the data of COPY. It gets whole lines, so nothing is ever cut in half.
struct Splitter<'a> {
    s: &'a mut Session,
    stmt: Vec<u8>,
    mode: Mode,
    /// Data goes to this table.
    copy: Option<Loader>,
    rows: u64,
    notes: Vec<String>,
}

/// `$tag$` at the beginning.
fn dollar_tag(raw: &[u8]) -> Option<&[u8]> {
    let word = raw[1..].iter().take_while(|b| b.is_ascii_alphanumeric() || **b == b'_' || **b >= 128).count();
    let digit = raw.get(1).is_some_and(u8::is_ascii_digit);
    (!digit && raw.get(word + 1) == Some(&b'$')).then(|| &raw[..word + 2])
}

impl Splitter<'_> {
    fn run(&mut self) -> Res<()> {
        let sql = std::mem::take(&mut self.stmt);
        let mut all = || -> Res<()> {
            for stmt in parser::parse(&sql)? {
                match stmt {
                    Stmt::CopyFrom(c) if c.path.is_none() => self.copy = Some(Loader::new(self.s, &c)?),
                    // Every statement commits by itself: keys are built over rows that are committed already.
                    Stmt::Begin { .. } | Stmt::Commit => {}
                    Stmt::Ignored { what, .. } | Stmt::Unsupported { what } => {
                        if !what.is_empty() {
                            self.notes.push(what);
                        }
                    }
                    stmt => drop(self.s.exec(&stmt, Vec::new())?),
                }
            }
            Ok(())
        };
        all().map_err(|e| {
            let text = String::from_utf8_lossy(&sql);
            let excerpt: String = text.trim_ascii().chars().take(100).collect();
            pg_err(e.code, format!("{}\n  in: {}", e.message, excerpt.replace('\n', " ")))
        })
    }

    /// Hand lines to the table until the line `\.`. Returns where that line ends, or the end of the data.
    fn copy_data(&mut self, data: &[u8], from: usize) -> Res<usize> {
        let Some(mut l) = self.copy.take() else { return Ok(from) };
        let rest = &data[from..];
        let mark = |at: usize| matches!(&rest[at..], [b'\\', b'.', b'\n' | b'\r', ..] | [b'\\', b'.']);
        let end = if mark(0) {
            Some(0)
        } else {
            rest.windows(3).position(|w| w == b"\n\\.").map(|i| i + 1).filter(|i| mark(*i))
        };
        let taken = l.feed(self.s, &rest[..end.unwrap_or(rest.len())]);
        if let Err(e) = taken {
            l.abort(self.s);
            return Err(e);
        }
        let Some(end) = end else {
            self.copy = Some(l);
            return Ok(data.len());
        };
        self.rows += l.finish(self.s)?;
        Ok(line_end(data, from + end))
    }

    fn feed(&mut self, data: &[u8]) -> Res<()> {
        let mut i = 0;
        let mut line_start = true;
        while i < data.len() {
            if self.copy.is_some() {
                i = self.copy_data(data, i)?;
                line_start = true;
                continue;
            }
            let b = data[i];
            let next = data.get(i + 1).copied().unwrap_or(0);
            let mut take = 1;
            match &mut self.mode {
                Mode::Quoted { escapes: true } if b == b'\\' => take = 2,
                Mode::Quoted { .. } if b == b'\'' && next == b'\'' => take = 2,
                Mode::Quoted { .. } if b == b'\'' => self.mode = Mode::Plain,
                Mode::Name if b == b'"' => self.mode = Mode::Plain,
                Mode::Dollar(tag) if data[i..].starts_with(tag) => {
                    take = tag.len();
                    self.mode = Mode::Plain;
                }
                Mode::Comment(depth) => {
                    match (b, next) {
                        (b'/', b'*') => *depth += 1,
                        (b'*', b'/') => *depth -= 1,
                        _ => {
                            i += 1;
                            continue;
                        }
                    }
                    if *depth == 0 {
                        self.mode = Mode::Plain;
                        self.stmt.push(b' ');
                    }
                    i += 2;
                    continue;
                }
                Mode::Quoted { .. } | Mode::Name | Mode::Dollar(_) => {}
                Mode::Plain => {
                    let at_start = line_start;
                    line_start = b == b'\n' || line_start && b.is_ascii_whitespace();
                    match (b, next) {
                        // Comments, and commands of psql such as \restrict and \connect.
                        (b'-', b'-') | (b'\\', _) if b == b'-' || at_start => {
                            i = line_end(data, i);
                            line_start = true;
                            continue;
                        }
                        (b'/', b'*') => {
                            self.mode = Mode::Comment(1);
                            i += 2;
                            continue;
                        }
                        (b';', _) => {
                            self.run()?;
                            // The data of COPY begins on the next line.
                            i = if self.copy.is_some() { line_end(data, i) } else { i + 1 };
                            continue;
                        }
                        (b'\'', _) => {
                            let before =
                                self.stmt.iter().rev().take_while(|b| b.is_ascii_alphanumeric() || **b == b'_');
                            let word: Vec<u8> = before.copied().collect();
                            self.mode = Mode::Quoted { escapes: word.eq_ignore_ascii_case(b"e") };
                        }
                        (b'"', _) => self.mode = Mode::Name,
                        (b'$', _) => {
                            if let Some(tag) = dollar_tag(&data[i..]) {
                                take = tag.len();
                                self.mode = Mode::Dollar(tag.to_vec());
                            }
                        }
                        _ => {}
                    }
                }
            }
            let end = data.len().min(i + take);
            self.stmt.extend_from_slice(&data[i..end]);
            i = end;
        }
        Ok(())
    }

    fn finish(&mut self) -> Res<()> {
        let cut = |what: &str| pg_err("42601", format!("the dump ends inside {what}: the file is incomplete"));
        if let Some(l) = self.copy.take() {
            l.abort(self.s);
            return Err(cut("COPY data"));
        }
        if self.mode != Mode::Plain {
            return Err(cut("a statement"));
        }
        self.run()?;
        match self.copy.take() {
            Some(l) => {
                l.abort(self.s);
                Err(cut("COPY data"))
            }
            None => Ok(()),
        }
    }
}

/// Behind the end of the line at `i`.
fn line_end(data: &[u8], i: usize) -> usize {
    data[i..].iter().position(|b| *b == b'\n').map_or(data.len(), |n| i + n + 1)
}

/// Load a dump of PostgreSQL or bloodpg, and write a checkpoint. Returns the number of rows that came by COPY, and what
/// was asked for but is not supported.
pub fn load(s: &mut Session, path: &Path) -> Res<(u64, Vec<String>)> {
    let cannot = |e: std::io::Error| pg_err("58030", format!("cannot read \"{}\": {e}", path.display()));
    let mut f = File::open(path).map_err(cannot)?;
    // The checkpoint at the end makes everything durable at once.
    let sync = std::mem::replace(&mut s.settings.sync_commit, false);
    let mut sp = Splitter { s, stmt: Vec::new(), mode: Mode::Plain, copy: None, rows: 0, notes: Vec::new() };
    let mut all = || -> Res<()> {
        let (mut buf, mut have) = (vec![0; 1 << 20], 0);
        loop {
            if have == buf.len() {
                // A line that is longer than that.
                buf.resize(have * 2, 0);
            }
            let n = f.read(&mut buf[have..]).map_err(cannot)?;
            have += n;
            if n == 0 {
                sp.feed(&buf[..have])?;
                return sp.finish();
            }
            if let Some(cut) = buf[..have].iter().rposition(|b| *b == b'\n') {
                sp.feed(&buf[..=cut])?;
                buf.copy_within(cut + 1..have, 0);
                have -= cut + 1;
            }
        }
    };
    let r = all();
    if let Some(l) = sp.copy.take() {
        l.abort(sp.s);
    }
    let (rows, notes) = (sp.rows, std::mem::take(&mut sp.notes));
    s.settings.sync_commit = sync;
    r?;
    s.db.checkpoint()?;
    Ok((rows, notes))
}

// ---- checking

/// Keys that occur more than once although a unique index forbids that, a line for each. This reads the tables and not
/// the indexes.
pub fn check(s: &mut Session) -> Res<Vec<String>> {
    // Table, constraint, columns and condition of everything that has to be unique.
    let mut keys: Vec<(String, String, Vec<String>, String)> = Vec::new();
    let all = s.db.tables();
    for t in &all {
        let d = t.schema();
        if let Some(c) = d.pk_col {
            keys.push((d.name.clone(), d.pkey_name(), vec![d.cols[c].name.clone()], String::new()));
        }
    }
    for ix in s.db.indexes().into_iter().filter(|ix| ix.unique) {
        if let Some(t) = s.db.table_by_id(ix.table_id) {
            let d = t.schema();
            keys.push((d.name.clone(), ix.name.clone(), ix.col_names(&d), ix.pred));
        }
    }
    let mut out = Vec::new();
    for (table, name, cols, pred) in keys {
        let list = ident_list(&cols);
        let there: Vec<String> = cols.iter().map(|c| format!("{} IS NOT NULL", ident(c))).collect();
        let pred = if pred.is_empty() { String::new() } else { format!(" AND ({pred})") };
        let sql = format!(
            "SELECT {list}, count(*) FROM {} WHERE {}{pred} GROUP BY {list} HAVING count(*) > 1 ORDER BY {list}",
            table_name(&table),
            there.join(" AND ")
        );
        for r in s.exec_sql(sql.as_bytes())?.into_iter().flat_map(|r| r.rows) {
            let Some((n, vals)) = r.split_last() else { continue };
            let vals: Vec<String> = vals.iter().map(Value::to_text).collect();
            out.push(format!("{table}: {name} ({}) = ({}): {} rows", cols.join(", "), vals.join(", "), n.to_text()));
        }
    }
    Ok(out)
}
