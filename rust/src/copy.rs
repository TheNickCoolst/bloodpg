//! COPY in PostgreSQL's text format and as CSV.
//!
//! Rows for a table without keys and indexes go in by the block: threads read the lines into columns, and finished blocks
//! only have to be handed over. All other tables take the way of INSERT, row by row.

use std::borrow::Cow;
use std::io::Read;
use std::ops::Range;
use std::sync::Arc;

use crate::ast::{Copy, Expr, Format as Form, Header, Stmt};
use crate::bytes::{invalid_utf8, parse_i64, push_i64};
use crate::codec::{put_u32, put_u64};
use crate::column::Column;
use crate::dml::{Default, Inserted, default_value, defaults, insert_row, named_columns, not_null};
use crate::error::{PgError, Res, pg_err};
use crate::eval::value;
use crate::exec::Notice;
use crate::fail;
use crate::names::{Names, OutCol, Outer, Params, Scope, expr_type};
use crate::numeric::push_f32;
use crate::objects::{Event, Timing};
use crate::persist::join_place;
use crate::pool;
use crate::rules::{self, Effects, Watch};
use crate::schema::{ColDef, Rule, TableSchema, TypeId, short_name};
use crate::select::{Cx, prepare};
use crate::session::Session;
use crate::shard::{BLOCK_SIZE, MOST_IN_TAIL, Shard, Sight, View};
use crate::sort::thread_count;
use crate::table::{SHARDS, TableUse};
use crate::text::Str;
use crate::trigger::Firing;
use crate::txn::TouchedRange;
use crate::value::{Row, Value, char_count, coerce_col};
use crate::wal::{Op, push_record};

/// Data is collected up to this size, so that there is work for all threads.
const BATCH: usize = 8 << 20;
/// Records go to the WAL ahead of the commit once there are so many bytes of them.
const WAL_BATCH: usize = 1 << 20;

// ---- reading

/// Take the backslashes out of a field.
fn unescape(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let c = raw[i];
        if c != b'\\' {
            out.push(c);
            i += 1;
            continue;
        }
        // At the end it stands for nothing.
        let Some(n) = raw.get(i + 1).copied() else { break };
        i += 2;
        let digits = |from: usize, most: usize, radix: u32| {
            raw[from..].iter().take(most).map_while(|b| char::from(*b).to_digit(radix)).collect::<Vec<_>>()
        };
        match n {
            b'b' => out.push(8),
            b'f' => out.push(12),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'v' => out.push(11),
            b'x' | b'X' => {
                let d = digits(i, 2, 16);
                i += d.len();
                out.push(if d.is_empty() { n } else { d.iter().fold(0, |a, x| a * 16 + x) as u8 });
            }
            b'0'..=b'7' => {
                let d = digits(i - 1, 3, 8);
                i += d.len() - 1;
                out.push(d.iter().fold(0, |a, x| a * 8 + x) as u8);
            }
            _ => out.push(n),
        }
    }
    out
}

/// A field of a line.
#[derive(Clone, Copy)]
struct Raw<'a> {
    text: &'a [u8],
    null: bool,
    /// Backslashes stand for themselves.
    plain: bool,
    /// Some of it was in quotes.
    quoted: bool,
}

impl Raw<'_> {
    /// The text that is meant.
    fn meant(&self) -> Cow<'_, [u8]> {
        if self.plain { Cow::Borrowed(self.text) } else { Cow::Owned(unescape(self.text)) }
    }
}

fn is_text(raw: &[u8]) -> bool {
    std::str::from_utf8(raw).is_ok() && !raw.contains(&0)
}

/// A field as a value of its column.
fn field(raw: Raw, c: &ColDef) -> Res<Value> {
    if raw.null {
        return Ok(Value::Null);
    }
    if c.ty.is_int()
        && let Some(n) = parse_i64(raw.text)
    {
        return coerce_col(Value::Int(n), c);
    }
    let meant = raw.meant();
    match Str::from_utf8(&meant).filter(|_| !meant.contains(&0)) {
        Some(s) => coerce_col(Value::Text(s), c),
        None => Err(invalid_utf8(&meant)),
    }
}

/// At most 100 bytes of something, for a message.
fn clipped(raw: &[u8]) -> String {
    const MOST: usize = 100;
    if raw.len() <= MOST {
        return String::from_utf8_lossy(raw).into_owned();
    }
    let end = (0..=MOST).rev().find(|i| raw[*i] & 0xc0 != 0x80).unwrap_or(0);
    String::from_utf8_lossy(&raw[..end]).into_owned() + "..."
}

/// Where the record that begins at `at` ends, and where the next one begins. `None`: a quoted field is open at the end.
fn record(data: &[u8], at: usize, f: &Form) -> Option<(usize, usize)> {
    let mut i = at;
    if !f.csv {
        // A newline behind a backslash belongs to the line.
        while i < data.len() && data[i] != b'\n' {
            i += if data[i] == b'\\' { 2 } else { 1 };
        }
        let end = i.min(data.len());
        return Some((end, end + 1));
    }
    let mut quoted = false;
    while i < data.len() {
        let b = data[i];
        if quoted {
            if b == f.escape && f.escape != f.quote {
                i += 1;
            } else if b == f.quote {
                quoted = false;
            }
        } else if b == f.quote {
            quoted = true;
        } else if b == b'\n' {
            return Some((i, i + 1));
        }
        i += 1;
    }
    if quoted { None } else { Some((data.len(), data.len() + 1)) }
}

/// The lines of some data, without their ends.
struct Lines<'a> {
    data: &'a [u8],
    at: usize,
    form: &'a Form,
}

impl<'a> Iterator for Lines<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        let start = self.at;
        if start >= self.data.len() {
            return None;
        }
        let (end, next) = record(self.data, start, self.form).unwrap_or((self.data.len(), self.data.len()));
        self.at = next;
        let line = &self.data[start..end];
        Some(line.strip_suffix(b"\r").unwrap_or(line))
    }
}

/// Call `each` with every field of a line.
#[inline]
fn fields(line: &[u8], f: &Form, buf: &mut Vec<u8>, each: &mut dyn FnMut(Raw) -> Res<()>) -> Res<()> {
    let null = f.null.as_bytes();
    let mut i = 0;
    if !f.csv {
        loop {
            let (start, mut slashes) = (i, false);
            while i < line.len() && line[i] != f.delimiter {
                let slash = line[i] == b'\\';
                slashes |= slash;
                i += 1 + usize::from(slash);
            }
            let end = i.min(line.len());
            let text = &line[start..end];
            each(Raw { text, null: text == null, plain: !slashes, quoted: false })?;
            if end == line.len() {
                return Ok(());
            }
            i = end + 1;
        }
    }
    loop {
        let start = i;
        while i < line.len() && line[i] != f.delimiter && line[i] != f.quote {
            i += 1;
        }
        if i == line.len() || line[i] == f.delimiter {
            let text = &line[start..i];
            each(Raw { text, null: text == null, plain: true, quoted: false })?;
        } else {
            // Parts in quotes and parts without them can follow each other.
            buf.clear();
            buf.extend_from_slice(&line[start..i]);
            let mut quoted = false;
            while i < line.len() {
                let b = line[i];
                let next = line.get(i + 1).copied();
                i += 1;
                if quoted {
                    if b == f.escape && next.is_some_and(|n| n == f.quote || n == f.escape) {
                        buf.extend(next);
                        i += 1;
                    } else if b == f.quote {
                        quoted = false;
                    } else {
                        buf.push(b);
                    }
                } else if b == f.quote {
                    quoted = true;
                } else if b == f.delimiter {
                    i -= 1;
                    break;
                } else {
                    buf.push(b);
                }
            }
            if quoted {
                fail!("22P04", "unterminated CSV quoted field");
            }
            each(Raw { text: buf, null: false, plain: true, quoted: true })?;
        }
        if i >= line.len() {
            return Ok(());
        }
        i += 1;
    }
}

/// The end of the last complete line in `data`, and of those before it every `most` lines.
fn cut(data: &[u8], most: usize, f: &Form) -> Vec<usize> {
    let mut out = Vec::new();
    if f.csv {
        // Only from the beginning on is it known what is inside of quotes.
        let (mut at, mut lines, mut last) = (0, 0, 0);
        while let Some((end, next)) = record(data, at, f).filter(|r| r.0 < data.len()) {
            debug_assert!(data[end] == b'\n');
            (at, last) = (next, next);
            lines += 1;
            if lines == most {
                out.push(at);
                lines = 0;
            }
        }
        if last > 0 && out.last() != Some(&last) {
            out.push(last);
        }
        return out;
    }
    let (mut lines, mut at) = (0, 0);
    let real = |i: usize| data[..i].iter().rev().take_while(|b| **b == b'\\').count() % 2 == 0;
    let mut last = 0;
    for chunk in data.chunks(4096) {
        let n = chunk.iter().filter(|b| **b == b'\n').count();
        if lines + n >= most {
            for (i, _) in chunk.iter().enumerate().filter(|(_, b)| **b == b'\n') {
                lines += 1;
                if lines >= most && real(at + i) {
                    last = at + i + 1;
                    out.push(last);
                    lines = 0;
                }
            }
        } else {
            lines += n;
        }
        at += chunk.len();
    }
    if let Some(i) = (last..data.len()).rev().find(|i| data[*i] == b'\n' && real(*i)) {
        out.push(i + 1);
    }
    out
}

/// Columns of a table that take part in COPY: those that are named, or all that are not calculated from others.
pub fn copy_columns(schema: &TableSchema, names: Option<&[String]>) -> Res<Vec<usize>> {
    if names.is_none() {
        return Ok((0..schema.cols.len()).filter(|c| schema.cols[*c].generated.is_none()).collect());
    }
    let cols = named_columns(schema, names)?;
    if let Some(c) = cols.iter().map(|c| &schema.cols[*c]).find(|c| c.generated.is_some()) {
        return Err(pg_err("42P10", format!("column \"{}\" is a generated column", c.name))
            .detail("Generated columns cannot be used in COPY."));
    }
    Ok(cols)
}

/// What a thread needs to know to read lines.
struct Format {
    schema: Arc<TableSchema>,
    form: Form,
    logs: bool,
    /// The columns of the data, and for which of them the mark for NULL counts also in quotes, or never.
    own: Vec<usize>,
    force_null: Vec<bool>,
    force_not_null: Vec<bool>,
    /// Which columns of the data have a default.
    has_default: Vec<bool>,
}

/// Some rows, column by column.
struct Piece {
    cols: Vec<Column>,
    rows: usize,
    lines: usize,
    /// Their values as the WAL has them, one row behind the other.
    log: Vec<u8>,
    /// The largest number in a serial column.
    serial: i64,
    /// There was the end mark `\.`.
    ended: bool,
}

/// A line as a row.
struct Given {
    number: usize,
    /// Where it is in the data.
    span: Range<usize>,
    row: Row,
    /// Columns of the data that get their default.
    defaults: Vec<usize>,
}

/// Lines as rows.
#[derive(Default)]
struct Lined {
    rows: Vec<Given>,
    lines: usize,
    /// There was a `\.`, which ends the data.
    ended: bool,
    /// Lines with values that do not fit, and what there is to say about them.
    skipped: usize,
    notes: Vec<String>,
}

/// What of a line an error is about.
enum About<'a> {
    Nothing,
    Line(&'a [u8]),
    Column(&'a ColDef, Option<&'a [u8]>),
}

/// How many lines the data has before and with this record, which ends with its newline: one more than the newlines in
/// quotes.
fn lines_in(line: &[u8], f: &Form) -> usize {
    1 + if f.csv { line.iter().filter(|b| **b == b'\n').count() } else { 0 }
}

impl Format {
    /// An error gets the place where it is, as PostgreSQL says it.
    fn problem(&self, e: PgError, line: usize, about: About) -> PgError {
        let table = short_name(&self.schema.name);
        let more = match about {
            _ if e.code == "22021" => String::new(),
            About::Nothing => String::new(),
            About::Line(l) => format!(": \"{}\"", clipped(l)),
            About::Column(c, None) => format!(", column {}: null input", c.name),
            About::Column(c, Some(v)) => format!(", column {}: \"{}\"", c.name, clipped(v)),
        };
        e.context(&format!("COPY {table}, line {line}{more}"))
    }

    /// The line has too few or too many fields: an error about that, if the number in `found` is not right.
    fn miscounted(&self, line: &[u8], number: usize, found: usize) -> Option<PgError> {
        let e = match self.own.get(found) {
            _ if found > self.own.len() => pg_err("22P04", "extra data after last expected column"),
            Some(c) => pg_err("22P04", format!("missing data for column \"{}\"", self.schema.cols[*c].name)),
            None => return None,
        };
        Some(self.problem(e, number, About::Line(line)))
    }

    /// A value does not fit. If the line has more fields than columns, that is the error.
    fn misfit(&self, line: &[u8], number: usize, at: usize, raw: Raw, e: PgError) -> PgError {
        let (mut n, mut buf) = (0, Vec::new());
        let counted = fields(line, &self.form, &mut buf, &mut |_| {
            n += 1;
            Ok(())
        });
        if counted.is_ok() && n > self.own.len() {
            return self.miscounted(line, number, n).unwrap_or(e);
        }
        let meant = raw.meant();
        let c = &self.schema.cols[self.own[at]];
        self.problem(e, number, About::Column(c, (!raw.null).then_some(&*meant)))
    }

    /// Read the lines in this part of the data into rows with the columns of the data. `before`: number of lines in
    /// front of them, and `first`: nobody knows yet how lines end, so newlines in quotes do not count.
    fn lines(&self, data: &[u8], part: Range<usize>, before: usize, first: bool) -> Res<Lined> {
        let defs = &self.schema.cols;
        let (mut out, mut buf) = (Lined::default(), Vec::new());
        let default = self.form.default.as_deref().map(str::as_bytes);
        let mut lines = Lines { data: &data[part.clone()], at: 0, form: &self.form };
        loop {
            let start = part.start + lines.at;
            let Some(line) = lines.next() else { break };
            if line == b"\\." {
                out.ended = true;
                break;
            }
            out.lines += if first && out.lines == 0 { 1 } else { lines_in(line, &self.form) };
            let number = before + out.lines;
            let mut g = Given {
                number,
                span: start..start + line.len(),
                row: Row::with_capacity(self.own.len()),
                defaults: Vec::new(),
            };
            let mut skip = false;
            let mut n = 0;
            fields(line, &self.form, &mut buf, &mut |raw| {
                let at = n;
                n += 1;
                let Some(c) = self.own.get(at).filter(|_| !skip) else { return Ok(()) };
                let mut raw = raw;
                if default.is_some_and(|d| !raw.quoted && raw.text == d) {
                    if !self.has_default[at] {
                        let e = pg_err("22P04", "unexpected default marker in COPY data")
                            .detail(format!("Column \"{}\" has no default value.", defs[*c].name));
                        return Err(self.problem(e, number, About::Line(line)));
                    }
                    g.defaults.push(at);
                    g.row.push(Value::Null);
                    return Ok(());
                }
                if raw.null && self.force_not_null.get(at) == Some(&true) {
                    raw.null = false;
                } else if raw.text == self.form.null.as_bytes() && self.force_null.get(at) == Some(&true) {
                    raw.null = true;
                }
                match field(raw, &defs[*c]) {
                    Ok(v) => g.row.push(v),
                    Err(e) if self.form.skip_bad && e.code.starts_with("22") && e.code != "22021" => {
                        skip = true;
                        out.skipped += 1;
                        if self.form.verbose {
                            let v = if raw.null {
                                ": null input".into()
                            } else {
                                format!(": \"{}\"", clipped(&raw.meant()))
                            };
                            out.notes.push(format!(
                                "skipping row due to data type incompatibility at line {number} for column \"{}\"{v}",
                                defs[*c].name
                            ));
                        }
                    }
                    Err(e) => return Err(self.misfit(line, number, at, raw, e)),
                }
                Ok(())
            })
            .map_err(|e| {
                if e.code == "22P04" && e.more.is_none() { self.problem(e, number, About::Line(line)) } else { e }
            })?;
            if n > self.own.len() || n < self.own.len() && !skip {
                return Err(self
                    .miscounted(line, number, n)
                    .unwrap_or_else(|| pg_err("22P04", "wrong number of fields")));
            }
            if !skip {
                out.rows.push(g);
            }
        }
        Ok(out)
    }

    /// Read lines into columns. `before`: number of lines in front of them, and `first` as for [`Format::lines`].
    fn read(&self, data: &[u8], before: usize, first: bool) -> Res<Piece> {
        let defs = &self.schema.cols;
        let room = data.len().min(BLOCK_SIZE);
        let mut p = Piece {
            cols: defs.iter().map(|c| Column::new(c.ty, room)).collect(),
            rows: 0,
            lines: 0,
            log: Vec::new(),
            serial: 0,
            ended: false,
        };
        let mut buf = Vec::new();
        let strict: Vec<usize> = (0..defs.len()).filter(|c| !defs[*c].nullable).collect();
        for line in (Lines { data, at: 0, form: &self.form }) {
            if line == b"\\." {
                p.ended = true;
                break;
            }
            p.lines += if first && p.rows == 0 { 1 } else { lines_in(line, &self.form) };
            let number = before + p.lines;
            let mut n = 0;
            fields(line, &self.form, &mut buf, &mut |raw| {
                if let Some(c) = defs.get(n) {
                    push_field(&mut p.cols[n], raw, c, &mut p.serial)
                        .map_err(|e| self.misfit(line, number, n, raw, e))?;
                }
                n += 1;
                Ok(())
            })
            .map_err(|e| {
                if e.code == "22P04" && e.more.is_none() { self.problem(e, number, About::Line(line)) } else { e }
            })?;
            if let Some(e) = self.miscounted(line, number, n) {
                return Err(e);
            }
            if let Some(c) = strict.iter().find(|c| p.cols[**c].is_null(p.rows)) {
                let row: Row = p.cols.iter().map(|c| c.get(p.rows)).collect();
                return Err(self.problem(not_null(&self.schema, *c, &row), number, About::Line(line)));
            }
            p.rows += 1;
        }
        if self.logs {
            p.log.reserve(data.len());
            for slot in 0..p.rows {
                p.cols.iter().for_each(|c| c.encode(slot, &mut p.log));
            }
        }
        Ok(p)
    }

    /// Does the first line have the names of the columns?
    fn check_header(&self, line: &[u8]) -> Res<()> {
        let (mut found, mut buf) = (Vec::new(), Vec::new());
        fields(line, &self.form, &mut buf, &mut |raw| {
            found.push((!raw.null).then(|| String::from_utf8_lossy(&raw.meant()).into_owned()));
            Ok(())
        })?;
        let bad = |text: String| Err(self.problem(pg_err("22P04", text), 1, About::Line(line)));
        let (got, want) = (found.len(), self.own.len());
        if got != want {
            return bad(format!("wrong number of fields in header line: got {got}, expected {want}"));
        }
        for (i, (got, c)) in found.iter().zip(&self.own).enumerate() {
            let want = &self.schema.cols[*c].name;
            let n = i + 1;
            match got {
                None => {
                    let null = &self.form.null;
                    return bad(format!(
                        "column name mismatch in header line field {n}: got null value (\"{null}\"), expected \"{want}\""
                    ));
                }
                Some(got) if got != want => {
                    return bad(format!(
                        "column name mismatch in header line field {n}: got \"{got}\", expected \"{want}\""
                    ));
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// Append a field to a column, if possible without making a value of it first.
#[inline]
fn push_field(col: &mut Column, raw: Raw, c: &ColDef, serial: &mut i64) -> Res<()> {
    let plain = c.rule() == Rule::None && c.user.is_none() && c.is_built_in() && !raw.null;
    match c.ty {
        TypeId::Int4 | TypeId::Int8 if plain => {
            if let Some(n) = parse_i64(raw.text).filter(|n| c.ty == TypeId::Int8 || i32::try_from(*n).is_ok()) {
                if c.is_serial {
                    *serial = (*serial).max(n);
                }
                col.push_int(n);
                return Ok(());
            }
        }
        TypeId::Text if plain && raw.plain && !c.decl().ends_with(']') => {
            if !is_text(raw.text) {
                return Err(invalid_utf8(raw.text));
            }
            col.push_text(raw.text);
            return Ok(());
        }
        _ => {}
    }
    let v = field(raw, c)?;
    if let (true, Value::Int(n)) = (c.is_serial, &v) {
        *serial = (*serial).max(*n);
    }
    col.push(&v);
    Ok(())
}

/// COPY .. FROM for data that comes in pieces. It always runs inside of a transaction.
pub struct Loader {
    table: TableUse,
    format: Arc<Format>,
    cols: Vec<usize>,
    defaults: Vec<Default>,
    params: Params,
    /// The transaction was opened for this.
    own: bool,
    /// The table has neither keys nor indexes.
    fast: bool,
    /// Records may go to the WAL before the transaction ends. Not behind a savepoint: going back to it takes them out
    /// again.
    early: bool,
    data: Vec<u8>,
    lines: usize,
    count: u64,
    /// Blocks handed over so far: they go to one shard after the other.
    blocks: usize,
    log: Vec<u8>,
    ended: bool,
    /// The first line is still to come, and it only has names.
    header: Header,
    /// Only rows for which this is true, and whether it needs the session.
    filter: Option<Expr>,
    /// Rows with values that did not fit.
    skipped: usize,
    /// Foreign keys, and the rows that were not checked yet. With `late` all of them have to be there first.
    watch: Option<Watch>,
    firing: Option<Firing>,
    /// The data has all columns in their order.
    whole: bool,
    effects: Effects,
    late: bool,
}

impl Loader {
    pub fn new(s: &mut Session, c: &Copy) -> Res<Loader> {
        s.may_write()?;
        s.check_halted()?;
        if s.db.object(crate::objects::Space::Relation, &s.inside(&c.table)).is_some() {
            fail!("42809", "cannot copy to view \"{}\"", c.table);
        }
        let own = s.begin_implicit()?;
        match Loader::open(s, c, own) {
            Ok(l) => Ok(l),
            Err(e) => s.end_implicit(own, Err(e)),
        }
    }

    fn open(s: &mut Session, c: &Copy, own: bool) -> Res<Loader> {
        let table = s.write_table(&c.table)?;
        let schema = table.schema();
        let cols = copy_columns(&schema, c.cols.as_deref())?;
        let params = Params { now: s.tx.start_us, ..Params::of(s) };
        let defaults = defaults(&mut Cx { s, params: &params }, &schema)?;
        let whole = cols.iter().copied().eq(0..schema.cols.len());
        let f = &c.format;
        let forced = |names: &Option<Vec<String>>, what: &str| force(&schema, &cols, names.as_deref(), what);
        let (force_null, force_not_null) =
            (forced(&f.force_null, "FORCE_NULL")?, forced(&f.force_not_null, "FORCE_NOT_NULL")?);
        let simple = c.filter.is_none() && f.default.is_none() && !f.skip_bad;
        let simple = simple && force_null.is_empty() && force_not_null.is_empty();
        let filter = c.filter.as_ref().map(|e| condition(s, &params, &schema, e)).transpose()?;
        if c.freeze && !s.db.as_fork().is_some_and(|f| f.has_own_rows(table.id)) {
            fail!(
                "55000",
                "cannot perform COPY FREEZE because the table was not created or truncated in the current \
                 subtransaction"
            );
        }
        let logs = !schema.is_temp && s.db.dir.is_some();
        let watch = if s.settings.replica { None } else { Watch::of(&s.db, &table, &schema, None, false) };
        let firing = Firing::of(s, &schema, Event::Insert, None)?;
        if let Some(f) = &firing {
            f.statement(&mut Cx { s, params: &params }, Timing::Before, &[])?;
        }
        Ok(Loader {
            fast: simple
                && schema.pk_col.is_none()
                && !table.has_indexes()
                && whole
                && watch.is_none()
                && firing.is_none()
                && !schema.has_rules()
                && schema.cols.iter().all(|c| c.user.is_none()),
            late: schema.foreign.iter().any(|f| f.parent == table.id),
            format: Arc::new(Format {
                has_default: cols.iter().map(|c| schema.cols[*c].has_default()).collect(),
                own: cols.clone(),
                schema,
                form: c.format.clone(),
                logs,
                force_null,
                force_not_null,
            }),
            table,
            cols,
            defaults,
            params,
            own,
            early: s.tx.savepoints.is_empty(),
            data: Vec::new(),
            lines: 0,
            count: 0,
            blocks: s.db.tm.latest() as usize,
            log: Vec::new(),
            ended: false,
            header: c.format.header,
            filter,
            skipped: 0,
            watch,
            firing,
            effects: Effects::default(),
            whole,
        })
    }

    /// Number of columns in the data.
    pub fn width(&self) -> usize {
        self.cols.len()
    }

    /// Take the next piece of the data.
    pub fn feed(&mut self, s: &mut Session, data: &[u8]) -> Res<()> {
        if self.ended {
            return Ok(());
        }
        self.data.extend_from_slice(data);
        if self.data.len() >= BATCH { self.work(s, false) } else { Ok(()) }
    }

    /// Take over all complete lines, and at the `end` also the last one without a newline.
    fn work(&mut self, s: &mut Session, end: bool) -> Res<()> {
        s.cell.check()?;
        let mut data = std::mem::take(&mut self.data);
        let form = &self.format.form;
        if self.header != Header::Off {
            let first = record(&data, 0, form).filter(|r| r.0 < data.len() || end);
            let Some((to, next)) = first else {
                if end {
                    return Err(self.unterminated(&data, 0));
                }
                self.data = data;
                return Ok(());
            };
            if self.header == Header::Match {
                self.format.check_header(data[..to].strip_suffix(b"\r").unwrap_or(&data[..to]))?;
            }
            data.drain(..next.min(data.len()));
            (self.header, self.lines) = (Header::Off, self.lines + 1);
        }
        let mut cuts = cut(&data, BLOCK_SIZE, form);
        let mut used = cuts.last().copied().unwrap_or(0);
        if end && used < data.len() {
            // The last line has no end of its own.
            if record(&data, used, form).is_none() {
                return Err(self.unterminated(&data, used));
            }
            used = data.len();
            cuts.push(used);
        }
        // A single line can be longer than all that is there.
        self.data = data[used..].to_vec();
        let data = Arc::new(data);
        if self.fast {
            self.by_block(s, &data, &cuts)?
        } else {
            self.by_row(s, &data, &cuts)?;
            if !self.late {
                self.check_keys(s)?;
            }
        }
        if self.log.len() + s.tx.wal.len() >= WAL_BATCH && self.early {
            self.stream(s)?;
        }
        Ok(())
    }

    /// A quote has no end. What is behind `at` is a single line then.
    fn unterminated(&self, data: &[u8], at: usize) -> PgError {
        let before = self.lines + lines_before(data, at, &self.format.form, self.lines == 0);
        let more = if self.lines == 0 && at == 0 { 1 } else { lines_in(&data[at..], &self.format.form) };
        let e = pg_err("22P04", "unterminated CSV quoted field");
        self.format.problem(e, before + more, About::Line(&data[at..]))
    }

    /// The number of lines in front of every piece of the data, which end at the `cuts`.
    fn counted(&self, data: &[u8], cuts: &[usize]) -> Vec<usize> {
        let form = &self.format.form;
        if !form.csv {
            // Every piece but the last has as many as fit into a block.
            return (0..cuts.len()).map(|i| self.lines + i * BLOCK_SIZE).collect();
        }
        let (mut n, mut from) = (self.lines, 0);
        let first = self.lines == 0;
        let each = cuts.iter().map(|to| {
            let before = n;
            n += if from == 0 {
                lines_before(data, *to, form, first)
            } else {
                data[from..*to].iter().filter(|b| **b == b'\n').count()
            };
            from = *to;
            before
        });
        each.collect()
    }

    /// Do the rows refer to others that are there?
    fn check_keys(&mut self, s: &mut Session) -> Res<()> {
        let Some(w) = self.watch.as_ref().filter(|_| !self.effects.new.is_empty()) else { return Ok(()) };
        let effects = std::mem::take(&mut self.effects);
        rules::settle(&mut Cx { s, params: &self.params }, &self.table, &self.format.schema, w, effects)
    }

    /// All rows are there: the keys of those that are left are checked, and triggers called.
    fn settle(&mut self, s: &mut Session) -> Res<()> {
        let changes: Vec<_> = match &self.firing {
            Some(f) if f.after_rows() => self.effects.new.iter().map(|r| (None, Some(r.clone()))).collect(),
            _ => Vec::new(),
        };
        self.check_keys(s)?;
        match &self.firing {
            Some(f) => f.after(&mut Cx { s, params: &self.params }, &changes),
            None => Ok(()),
        }
    }

    fn by_block(&mut self, s: &mut Session, data: &Arc<Vec<u8>>, cuts: &[usize]) -> Res<()> {
        let (d, c, f) = (Arc::clone(data), cuts.to_vec(), Arc::clone(&self.format));
        let (before, first) = (self.counted(data, cuts), self.lines == 0);
        let ways = (data.len() / (1 << 16)).clamp(1, pool::width());
        let pieces = pool::map(cuts.len(), ways, move |i| {
            let from = if i == 0 { 0 } else { c[i - 1] };
            f.read(&d[from..c[i]], before[i], first && i == 0)
        });
        for p in pieces {
            let p = p?;
            if self.ended {
                break;
            }
            self.ended = p.ended;
            self.lines += p.lines;
            self.table.skip_serial(p.serial);
            self.hand_over(s, p);
        }
        Ok(())
    }

    /// Put rows into the table.
    fn hand_over(&mut self, s: &mut Session, p: Piece) {
        let (t, me) = (&self.table, s.tx.id);
        let schema = &self.format.schema;
        let si = self.blocks % SHARDS;
        self.blocks += 1;
        let g = s.gate();
        let mut done = 0;
        let (rows, log) = (p.rows, p.log);
        let mut at = 0;
        let mut whole = Some(p.cols);
        let mut sh = t.shard_mut(si);
        while done < rows {
            let (block, from, count) = match whole.take_if(|_| rows >= MOST_IN_TAIL) {
                Some(cols) => (sh.adopt_block(cols, rows, me), 0, rows),
                None => append(&mut sh, schema, whole.as_deref().unwrap_or_default(), done, rows, me),
            };
            if self.format.logs {
                let first = join_place(si, crate::shard::local_row(block, from));
                // The values of these rows: all, or those of `count` rows from `at` on.
                let end = if count == rows - done { log.len() } else { skip_rows(&log, at, count * schema.cols.len()) };
                push_record(&mut self.log, me, Op::InsertMany, |o| {
                    put_u32(o, t.id);
                    put_u64(o, first);
                    put_u32(o, schema.cols.len() as u32);
                    put_u32(o, count as u32);
                    o.extend_from_slice(&log[at..end]);
                });
                at = end;
            }
            s.touch_range(TouchedRange { table: t.id, shard: si, block, from, count });
            done += count;
        }
        drop(sh);
        t.count(rows as i64);
        self.count += rows as u64;
        s.ungate(g);
    }

    /// Rows with keys, conditions or triggers: several threads read them, and then they go in together.
    fn by_row(&mut self, s: &mut Session, data: &Arc<Vec<u8>>, cuts: &[usize]) -> Res<()> {
        let f = Arc::clone(&self.format);
        let (d, c, format) = (Arc::clone(data), cuts.to_vec(), Arc::clone(&f));
        let (before, first) = (self.counted(data, cuts), self.lines == 0);
        let end = cuts.last().copied().unwrap_or(0);
        let ways = thread_count(end * 15, s.db.tm.active());
        let pieces = pool::map(cuts.len(), ways, move |i| {
            let from = if i == 0 { 0 } else { c[i - 1] };
            format.lines(&d, from..c[i], before[i], first && i == 0)
        });
        let single = self.firing.as_ref().is_some_and(Firing::before_rows);
        for p in pieces {
            if self.ended {
                break;
            }
            let p = p?;
            (self.ended, self.lines) = (p.ended, self.lines + p.lines);
            self.skipped += p.skipped;
            p.notes.into_iter().for_each(|n| s.tell(Notice::new("00000", n)));
            let mut rows = Vec::with_capacity(p.rows.len());
            for given in p.rows {
                let number = given.number;
                if let Some(row) = self.complete(s, given, data)? {
                    rows.push((number, row));
                }
                if let Some((number, row)) = rows.pop_if(|_| single) {
                    self.one(s, row, number)?;
                }
            }
            if rows.len() < crate::bulk::FEW {
                // The message says in which line a key is that is there already.
                rows.into_iter().try_for_each(|(n, r)| self.one(s, r, n))?;
                continue;
            }
            s.cell.check()?;
            let g = s.gate();
            let all = rows.into_iter().map(|r| r.1).collect();
            let r = crate::bulk::insert_rows(s, &self.table, &f.schema, all);
            s.ungate(g);
            let rows = r?;
            self.count += rows.len() as u64;
            if self.keeps() {
                self.effects.new.extend(rows);
            }
        }
        Ok(())
    }

    /// Does anybody want to know about the new rows?
    fn keeps(&self) -> bool {
        self.watch.is_some() || self.firing.as_ref().is_some_and(Firing::after_rows)
    }

    /// Make a whole row from the values that the data has. `None`: WHERE or a trigger does not want it.
    fn complete(&self, s: &mut Session, given: Given, data: &[u8]) -> Res<Option<Row>> {
        let f = &self.format;
        let defs = &f.schema.cols;
        let about = |e| f.problem(e, given.number, About::Line(&data[given.span.clone()]));
        let mut row = given.row;
        if !self.whole || !given.defaults.is_empty() {
            let mut all: Vec<Option<Value>> = vec![None; defs.len()];
            self.cols.iter().zip(row).for_each(|(c, v)| all[*c] = Some(v));
            given.defaults.iter().for_each(|i| all[self.cols[*i]] = None);
            row = Row::with_capacity(defs.len());
            for (c, v) in all.into_iter().enumerate() {
                row.push(match v {
                    Some(v) => v,
                    None => {
                        let mut cx = Cx { s, params: &self.params };
                        default_value(&mut cx, &self.table, &f.schema, c, &self.defaults[c]).map_err(about)?
                    }
                });
            }
        }
        if let Some(e) = &self.filter
            && value(e, &row).map_err(about)?.as_bool() != Some(true)
        {
            return Ok(None);
        }
        if let Some(Value::Int(n)) = f.schema.serial_col().map(|c| &row[c]) {
            self.table.skip_serial(*n);
        }
        if let Some(t) = self.firing.as_ref().filter(|t| t.before_rows()) {
            match t.before(&mut Cx { s, params: &self.params }, None, Some(row))? {
                Some(new) => row = new,
                None => return Ok(None),
            }
        }
        if f.schema.has_rules() {
            rules::complete(&f.schema, &mut row, None).map_err(about)?;
        }
        if let Some(c) = (0..defs.len()).find(|c| row[*c].is_null() && !defs[*c].nullable) {
            return Err(about(not_null(&f.schema, c, &row)));
        }
        Ok(Some(row))
    }

    fn one(&mut self, s: &mut Session, row: Row, number: usize) -> Res<()> {
        let f = Arc::clone(&self.format);
        let g = s.gate();
        let r = insert_row(s, &self.table, &f.schema, &row);
        s.ungate(g);
        if let Inserted::Duplicate(_, clash) = r.map_err(|e| f.problem(e, number, About::Nothing))? {
            return Err(f.problem(clash.error(&self.table, &f.schema, &row), number, About::Nothing));
        }
        if self.keeps() {
            self.effects.new.push(row);
        }
        self.count += 1;
        Ok(())
    }

    /// Send the records to the WAL ahead of the commit.
    fn stream(&mut self, s: &mut Session) -> Res<()> {
        if self.log.is_empty() && s.tx.wal.is_empty() {
            return Ok(());
        }
        let g = s.gate();
        s.begin_streaming();
        // What the transaction did before comes first: it may have made the table.
        let mut all = std::mem::take(&mut s.tx.wal);
        all.append(&mut self.log);
        let lsn = s.db.wal.append(&mut all);
        s.ungate(g);
        s.db.wal.settle(lsn, Some(false), None)?;
        Ok(())
    }

    /// The data is complete. Returns the number of rows.
    pub fn finish(mut self, s: &mut Session) -> Res<u64> {
        let r = self.work(s, true).and_then(|()| self.settle(s)).and_then(|()| {
            if self.skipped > 0 {
                let (n, rows) = (self.skipped, if self.skipped == 1 { "row was" } else { "rows were" });
                s.tell(Notice::new("00000", format!("{n} {rows} skipped due to data type incompatibility")));
            }
            if s.tx.streamed && self.early {
                return self.stream(s);
            }
            s.tx.wal.append(&mut self.log);
            Ok(())
        });
        s.end_implicit(self.own, r)?;
        Ok(self.count)
    }

    /// Give up: the transaction fails.
    pub fn abort(self, s: &mut Session) {
        if self.own {
            s.rollback();
        } else {
            s.tx.failed |= s.tx.active;
        }
    }
}

/// For which of the columns that are read a FORCE option holds. Nothing if there is none.
fn force(schema: &TableSchema, cols: &[usize], names: Option<&[String]>, what: &str) -> Res<Vec<bool>> {
    let Some(names) = names else { return Ok(Vec::new()) };
    if names.is_empty() {
        return Ok(vec![true; cols.len()]);
    }
    let meant = named_columns(schema, Some(names))?;
    if let Some(c) = meant.iter().find(|c| !cols.contains(c)) {
        fail!("42P10", "{what} column \"{}\" not referenced by COPY", schema.cols[*c].name);
    }
    Ok(cols.iter().map(|c| meant.contains(c)).collect())
}

/// The condition of COPY .. FROM .. WHERE, for the columns of the table.
fn condition(s: &mut Session, params: &Params, schema: &TableSchema, e: &Expr) -> Res<Expr> {
    if e.has_aggregate() {
        fail!("42803", "aggregate functions are not allowed in COPY FROM WHERE conditions");
    }
    if e.has_window() {
        fail!("42P20", "window functions are not allowed in COPY FROM WHERE conditions");
    }
    if e.any(|x| matches!(x, Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. })) {
        fail!("0A000", "cannot use subquery in COPY FROM WHERE condition");
    }
    let none = Outer::default();
    let scope =
        Scope { names: Names::of_table(schema, short_name(&schema.name)), lenient: false, outer: &none, params };
    let oid = expr_type(&scope.resolve(e, false)?, &scope.names);
    if oid != 16 && oid != 0 {
        let ty = crate::scalar::format_type(i64::from(oid), -1);
        fail!("42804", "argument of WHERE must be type boolean, not type {ty}");
    }
    prepare(&mut Cx { s, params }, &scope, e, true)
}

/// The number of lines before position `to`, where a line begins. `first`: nobody knows yet how lines end, so newlines
/// in quotes of the first line do not count.
fn lines_before(data: &[u8], to: usize, f: &Form, first: bool) -> usize {
    let n = data[..to].iter().filter(|b| **b == b'\n').count();
    let quoted = || record(data, 0, f).map_or(0, |(end, _)| lines_in(&data[..end.min(to)], f) - 1);
    if f.csv && first && to > 0 { n - quoted() } else { n }
}

/// Append some rows to the last block of a shard. Returns where they are.
fn append(
    sh: &mut Shard,
    schema: &TableSchema,
    cols: &[Column],
    from: usize,
    to: usize,
    tx: u64,
) -> (usize, usize, usize) {
    let mut place = None;
    let mut sizes = vec![0; cols.len()];
    for slot in from..to {
        sizes.iter_mut().zip(cols).for_each(|(s, c)| *s = c.text(slot).len());
        // The next row can need a new block: that is another range.
        if let Some((b, first, n)) = place
            && !sh.fits_behind(b, first + n, &sizes)
        {
            break;
        }
        let row = sh.append_bulk(schema, tx, &sizes, |to| {
            to.iter_mut().zip(cols).for_each(|(t, c)| t.push_from(c, slot));
        });
        let (b, at) = crate::table::split_row(row);
        place = Some(place.map_or((b, at, 1), |(b, first, n)| (b, first, n + 1)));
    }
    place.unwrap_or_default()
}

/// Where `n` encoded values from `at` on end.
fn skip_rows(log: &[u8], at: usize, n: usize) -> usize {
    let mut r = crate::codec::Reader::new(&log[at..]);
    for _ in 0..n {
        if crate::codec::decode_value(&mut r).is_err() {
            break;
        }
    }
    at + r.pos()
}

/// Load a file.
pub fn load(s: &mut Session, c: &Copy, from: &mut dyn Read) -> Res<u64> {
    let mut l = Loader::new(s, c)?;
    let mut buf = vec![0; 1 << 20];
    let mut all = || -> Res<()> {
        loop {
            let n = from.read(&mut buf)?;
            if n == 0 {
                return Ok(());
            }
            l.feed(s, &buf[..n])?;
        }
    };
    if let Err(e) = all() {
        l.abort(s);
        return Err(e);
    }
    l.finish(s)
}

// ---- writing

fn escape(raw: &[u8], delimiter: u8, out: &mut Vec<u8>) {
    for b in raw {
        let c = match b {
            b'\\' => b'\\',
            b'\n' => b'n',
            b'\r' => b'r',
            b'\t' => b't',
            8 => b'b',
            11 => b'v',
            12 => b'f',
            d if *d == delimiter => *d,
            _ => {
                out.push(*b);
                continue;
            }
        };
        out.extend_from_slice(&[b'\\', c]);
    }
}

/// A field of CSV, in quotes if it needs them.
fn push_csv(raw: &[u8], f: &Form, force: bool, out: &mut Vec<u8>) {
    let special = |b: &u8| *b == f.delimiter || *b == f.quote || matches!(b, b'\n' | b'\r');
    // Alone in a line, this would be the end of the data.
    let ends = raw == b"\\." && out.last().is_none_or(|b| *b == b'\n');
    if !force && !raw.iter().any(special) && raw != f.null.as_bytes() && !ends {
        return out.extend_from_slice(raw);
    }
    out.push(f.quote);
    for b in raw {
        if *b == f.quote || *b == f.escape {
            out.push(f.escape);
        }
        out.push(*b);
    }
    out.push(f.quote);
}

/// A column as it is written.
struct Out {
    ty: TypeId,
    rule: Rule,
    /// FORCE_QUOTE
    quote: bool,
}

impl Out {
    fn of(c: &ColDef, f: &Form) -> Out {
        Out { ty: c.ty, rule: c.rule(), quote: forces(f, &c.name) }
    }

    fn of_result(c: &OutCol, f: &Form) -> Out {
        Out { ty: TypeId::from_oid(c.oid), rule: Rule::None, quote: forces(f, &c.name) }
    }
}

fn forces(f: &Form, name: &str) -> bool {
    // An empty list means all columns.
    f.force_quote.as_ref().is_some_and(|all| all.is_empty() || all.iter().any(|n| n == name))
}

fn push_raw(raw: &[u8], f: &Form, force: bool, out: &mut Vec<u8>) {
    if f.csv { push_csv(raw, f, force, out) } else { escape(raw, f.delimiter, out) }
}

/// A value as a field of COPY.
fn push_value(v: &Value, c: &Out, f: &Form, out: &mut Vec<u8>, buf: &mut Vec<u8>) {
    match v {
        Value::Null => return out.extend_from_slice(f.null.as_bytes()),
        Value::Int(n) if f.delimiter != b'-' && !c.quote => return push_i64(out, *n),
        _ => {}
    }
    buf.clear();
    match v {
        Value::Float(x) if c.ty == TypeId::Float4 => push_f32(*x, buf),
        v => v.push_text(buf),
    }
    // char(n) is stored without the spaces at its end.
    if let Rule::Bpchar(n) = c.rule {
        let n = (n as usize).saturating_sub(char_count(buf));
        buf.extend(std::iter::repeat_n(b' ', n));
    }
    push_raw(buf, f, c.quote, out);
}

/// What the threads that write lines share.
struct Writer {
    cols: Vec<usize>,
    outs: Vec<Out>,
    form: Form,
}

/// The visible rows of a block as lines. Returns how many there are.
fn block_lines(sh: &Shard, bi: usize, w: &Writer, view: View, out: &mut Vec<u8>) -> usize {
    let b = &sh.blocks[bi];
    let (mut n, mut buf) = (0, Vec::new());
    sh.each_visible(bi, view, |slot, sight| {
        n += 1;
        for (i, (c, def)) in w.cols.iter().zip(&w.outs).enumerate() {
            if i > 0 {
                out.push(w.form.delimiter);
            }
            let col = &b.cols[*c];
            if sight == Sight::Current && def.ty == TypeId::Text && def.rule == Rule::None && !col.is_null(slot) {
                push_raw(col.text(slot), &w.form, def.quote, out);
                continue;
            }
            let v = if sight == Sight::Current { col.get(slot) } else { sh.read(bi, slot, *c, view) };
            push_value(&v, def, &w.form, out, &mut buf);
        }
        out.push(b'\n');
    });
    n
}

/// The line with the names of the columns.
fn header<'a>(names: impl Iterator<Item = &'a str>, f: &Form) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, n) in names.enumerate() {
        if i > 0 {
            out.push(f.delimiter);
        }
        push_raw(n.as_bytes(), f, false, &mut out);
    }
    out.push(b'\n');
    out
}

/// Number of columns that COPY .. TO will send.
pub fn width(s: &mut Session, c: &Copy) -> Res<usize> {
    let forced = c.format.force_quote.as_deref().unwrap_or_default();
    match &c.query {
        Some(q) => {
            // This comes before the statement has changed anything.
            let Some(cols) = s.describe(q, Vec::new())? else {
                fail!("0A000", "COPY query must have a RETURNING clause");
            };
            if let Some(n) = forced.iter().find(|n| cols.iter().all(|c| c.name != **n)) {
                fail!("42703", "column \"{n}\" does not exist");
            }
            Ok(cols.len())
        }
        None => {
            let schema = s.find_table(&c.table)?.schema();
            let cols = copy_columns(&schema, c.cols.as_deref())?;
            force(&schema, &cols, c.format.force_quote.as_deref(), "FORCE_QUOTE")?;
            Ok(cols.len())
        }
    }
}

/// COPY .. TO: pass all visible rows to `sink`, piece by piece. Returns how many there were.
pub fn send(s: &mut Session, c: &Copy, sink: &mut dyn FnMut(&[u8]) -> Res<()>) -> Res<u64> {
    if let Some(q) = &c.query {
        return send_query(s, q, &c.format, sink);
    }
    let t = s.use_table(&c.table)?;
    let schema = t.schema();
    let cols = copy_columns(&schema, c.cols.as_deref())?;
    if c.format.header != Header::Off {
        sink(&header(cols.iter().map(|c| schema.cols[*c].name.as_str()), &c.format))?;
    }
    let outs = cols.iter().map(|i| Out::of(&schema.cols[*i], &c.format)).collect();
    let pin = s.pin();
    let r = send_rows(s, &t, &Arc::new(Writer { cols, outs, form: c.format.clone() }), sink);
    s.unpin(pin);
    r
}

/// COPY (SELECT ..) TO
fn send_query(s: &mut Session, q: &Stmt, f: &Form, sink: &mut dyn FnMut(&[u8]) -> Res<()>) -> Res<u64> {
    let mut r = s.exec(q, Vec::new())?;
    r.show_names(s, &[]);
    if f.header != Header::Off {
        sink(&header(r.cols.iter().map(|c| c.name.as_str()), f))?;
    }
    let outs: Vec<Out> = r.cols.iter().map(|c| Out::of_result(c, f)).collect();
    let (mut out, mut buf) = (Vec::new(), Vec::new());
    for row in &r.rows {
        for (i, (v, c)) in row.iter().zip(&outs).enumerate() {
            if i > 0 {
                out.push(f.delimiter);
            }
            push_value(v, c, f, &mut out, &mut buf);
        }
        out.push(b'\n');
        if out.len() >= WAL_BATCH {
            s.cell.check()?;
            sink(&out)?;
            out.clear();
        }
    }
    if !out.is_empty() {
        sink(&out)?;
    }
    Ok(r.rows.len() as u64)
}

fn send_rows(s: &Session, t: &TableUse, w: &Arc<Writer>, sink: &mut dyn FnMut(&[u8]) -> Res<()>) -> Res<u64> {
    let view = s.view();
    let places: Vec<(usize, usize)> =
        (0..SHARDS).flat_map(|si| (0..t.shard(si).blocks.len()).map(move |bi| (si, bi))).collect();
    let mut n = 0;
    // One lock for each block, so that writers are not held up for long.
    for group in places.chunks(pool::width().max(4)) {
        s.cell.check()?;
        let (table, w, group) = (Arc::clone(t), Arc::clone(w), group.to_vec());
        let ways = if t.estimate() < 16_384 { 1 } else { group.len() };
        let parts = pool::map(group.len(), ways, move |i| {
            let (si, bi) = group[i];
            let mut out = Vec::new();
            let n = block_lines(&table.shard(si), bi, &w, view, &mut out);
            (out, n)
        });
        for (part, rows) in parts.iter().filter(|p| p.1 > 0) {
            sink(part)?;
            n += *rows as u64;
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_there_and_back() {
        for raw in ["a\tb\\c\nd\re", "", "plain", "\u{b}\u{c}\u{8}", "ümlaut, \\N"] {
            for d in *b"\t,|" {
                let mut out = Vec::new();
                escape(raw.as_bytes(), d, &mut out);
                assert!(!out.contains(&b'\n') && (d != b'\t' || !out.contains(&b'\t')));
                assert_eq!(unescape(&out), raw.as_bytes());
            }
        }
        assert_eq!(unescape(br"\x41\101\x\8\1019"), b"AAx8A9");
    }

    fn split(line: &[u8], f: &Form) -> Vec<String> {
        let mut out = Vec::new();
        let add = &mut |r: Raw| {
            out.push(if r.null { "NULL".into() } else { String::from_utf8_lossy(r.text).into_owned() });
            Ok(())
        };
        fields(line, f, &mut Vec::new(), add).unwrap();
        out
    }

    #[test]
    fn csv_there_and_back() {
        let form = Form { csv: true, delimiter: b',', null: String::new(), ..Form::default() };
        let data = b"1,\"a,b\",\"say \"\"hi\"\"\"\r\n2,\"two\nlines\",\n3,\"\",x\"y\"z\n4,\"open";
        let cuts = cut(data, 1, &form);
        assert_eq!(cuts.len(), 3);
        let lines: Vec<&[u8]> = Lines { data: &data[..cuts[2]], at: 0, form: &form }.collect();
        assert_eq!(split(lines[0], &form), ["1", "a,b", "say \"hi\""]);
        assert_eq!(split(lines[1], &form), ["2", "two\nlines", "NULL"]);
        assert_eq!(split(lines[2], &form), ["3", "", "xyz"]);
        for raw in ["", "a,b", "\"", "x\ny", "plain", "\\."] {
            let mut out = Vec::new();
            push_csv(raw.as_bytes(), &form, false, &mut out);
            assert_eq!(split(&out, &form), [raw]);
        }
    }

    #[test]
    fn lines_and_fields() {
        let data = b"a\tb\r\n\n\\\n\tx\\\ty\nlast";
        let form = Form::default();
        let lines: Vec<&[u8]> = Lines { data, at: 0, form: &form }.collect();
        assert_eq!(lines, [&b"a\tb"[..], b"", b"\\\n\tx\\\ty", b"last"]);
        assert_eq!(split(lines[2], &form), ["\\\n", "x\\\ty"]);
        assert_eq!((split(b"", &form).len(), split(b"a\t", &form).len()), (1, 2));
        assert_eq!(split(b"\\N\tN", &form), ["NULL", "N"]);
    }

    #[test]
    fn pieces_end_with_a_line() {
        let mut data = Vec::new();
        for i in 0..10_000 {
            data.extend_from_slice(format!("{i}\\\nrest\n").as_bytes());
        }
        data.extend_from_slice(b"unfinished");
        let form = Form::default();
        let cuts = cut(&data, 1000, &form);
        let mut from = 0;
        let mut n = 0;
        for c in &cuts {
            let lines = Lines { data: &data[from..*c], at: 0, form: &form };
            n += lines.inspect(|l| assert!(l.ends_with(b"rest"))).count();
            from = *c;
        }
        assert_eq!((n, &data[from..]), (10_000, &b"unfinished"[..]));
        assert!(cut(b"no end", 10, &form).is_empty());
    }
}
