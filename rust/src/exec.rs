//! Running statements.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering::*;
use std::time::Instant;

use crate::ast::{Call, Copy, Expr, InsertSource, SelectStmt, Stmt, TableRef, Way};
use crate::copy;
use crate::define;
use crate::dml;
use crate::error::{PgError, Res, pg_err};
use crate::expand;
use crate::fail;
use crate::names::{Names, OutCol, Outer, Params, Scope, expr_type};
use crate::parser;
use crate::rules;
use crate::schema::IsolationLevel;
use crate::select::{self, Ask, Cx, eval_live, prepare};
use crate::session::{Cursor, PreparedSql, SETTINGS, Session, now_us};
use crate::value::{Row, Value};

/// Data that goes over the connection beside the results.
#[derive(Clone, Debug)]
pub enum Stream {
    /// The client sends the rows of COPY .. FROM STDIN.
    In(Copy),
    /// The client gets the rows of COPY .. TO STDOUT.
    Out(Copy),
}

/// What a statement returns.
#[derive(Debug, Default)]
pub struct QueryResult {
    pub cols: Vec<OutCol>,
    pub rows: Vec<Row>,
    /// What was done, as PostgreSQL says it.
    pub tag: String,
    /// Messages for the client.
    pub notices: Vec<Notice>,
    pub stream: Option<Stream>,
}

/// A message beside the result of a statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    /// SQLSTATE: everything but the classes 00 and 42 is a warning.
    pub code: &'static str,
    pub text: String,
    /// What a function has raised, and how severe it is.
    pub raised: Option<Box<(&'static str, PgError)>>,
}

impl Notice {
    pub fn new(code: &'static str, text: String) -> Notice {
        Notice { code, text, raised: None }
    }

    pub fn warning(text: String) -> Notice {
        Notice::new("01000", text)
    }

    pub fn raised(severity: &'static str, e: PgError) -> Notice {
        Notice { code: e.code, text: e.message.to_string(), raised: Some(Box::new((severity, e))) }
    }

    pub fn is_warning(&self) -> bool {
        !self.code.starts_with("00") && !self.code.starts_with("42")
    }

    /// Does a client with this value of `client_min_messages` get it?
    pub fn is_wanted(&self, least: &str) -> bool {
        match (self.raised.as_ref().map(|r| r.0), least) {
            (Some("INFO"), _) => true,
            (_, "error") => false,
            (Some(s), "warning") => s == "WARNING",
            (None, "warning") => self.is_warning(),
            _ => true,
        }
    }
}

impl QueryResult {
    /// Numbers of tables, types and the like become their names, where the client gets texts.
    pub fn show_names(&mut self, s: &Session, formats: &[i16]) {
        for (i, c) in self.cols.iter().enumerate() {
            if !crate::names::is_reg(c.oid) || crate::encode::is_binary(formats, i) {
                continue;
            }
            for r in &mut self.rows {
                if let Value::Int(n) = r[i] {
                    r[i] = Value::text(crate::catalog::shown_name(s, n, c.oid.into()));
                }
            }
        }
    }

    pub fn tag(tag: impl Into<String>) -> QueryResult {
        QueryResult { tag: tag.into(), ..QueryResult::default() }
    }

    fn table(cols: &[(&str, u32)], rows: Vec<Row>, tag: String) -> QueryResult {
        let cols = cols.iter().map(|(n, oid)| OutCol { name: (*n).to_owned(), oid: *oid }).collect();
        QueryResult { cols, rows, tag, ..QueryResult::default() }
    }
}

impl Session {
    /// Do something in which an internal error may end the statement, but never the server.
    pub fn guarded<T>(&mut self, f: impl FnOnce(&mut Session) -> Res<T>) -> Res<T> {
        match catch_unwind(AssertUnwindSafe(|| f(self))) {
            Ok(r) => r,
            Err(p) => {
                let what = p.downcast_ref::<String>().cloned().or(p.downcast_ref::<&str>().map(|s| (*s).to_owned()));
                let what = what.unwrap_or_else(|| "unknown".into());
                self.recover();
                Err(pg_err("XX000", format!("internal error, please report it: {what}")))
            }
        }
    }

    /// Run the statements of a message.
    pub fn exec_sql(&mut self, sql: &[u8]) -> Res<Vec<QueryResult>> {
        let stmts = parser::parse(sql)?;
        if parser::count_params(sql)? > 0 && !stmts.iter().any(|s| matches!(s, Stmt::Prepare { .. })) {
            fail!("42P02", "there is no parameter $1");
        }
        self.exec_all(&stmts)
    }

    /// Run several statements: see [`Session::between`].
    pub fn exec_all(&mut self, stmts: &[Stmt]) -> Res<Vec<QueryResult>> {
        let mut out = Vec::with_capacity(stmts.len());
        self.use_times();
        for stmt in stmts {
            let r = self.between(stmt, stmts.len() > 1).and_then(|()| self.exec(stmt, Vec::new()));
            match r {
                Ok(r) => out.push(r),
                Err(e) if self.tx.active && self.tx.implicit => return self.end_implicit(true, Err(e)),
                Err(e) => {
                    self.tx.failed = self.tx.active;
                    return Err(e);
                }
            }
        }
        if self.tx.active && self.tx.implicit { self.end_implicit(true, Ok(out)) } else { Ok(out) }
    }

    /// Get ready for the next statement. `many`: several statements in one message form one transaction, as in
    /// PostgreSQL.
    pub fn between(&mut self, stmt: &Stmt, many: bool) -> Res<()> {
        // BEGIN takes over what was done so far; COMMIT and ROLLBACK end it.
        let ends = matches!(stmt, Stmt::Begin { .. } | Stmt::Commit | Stmt::Rollback);
        // These have to be alone.
        let alone = matches!(stmt, Stmt::Vacuum(_) | Stmt::Checkpoint | Stmt::Backup | Stmt::Discard);
        if alone && self.tx.active && self.tx.implicit {
            self.commit()?;
        } else if many && !ends && !alone && !self.tx.active && !matches!(stmt, Stmt::Empty) {
            self.begin_implicit()?;
        }
        Ok(())
    }

    /// Run one statement.
    pub fn exec(&mut self, stmt: &Stmt, values: Vec<Value>) -> Res<QueryResult> {
        if self.tx.failed {
            match stmt {
                Stmt::Rollback | Stmt::RollbackTo(_) => {}
                // COMMIT ends a failed transaction as well, by rolling it back.
                Stmt::Commit => {
                    self.rollback();
                    return Ok(QueryResult::tag("ROLLBACK"));
                }
                _ => fail!("25P02", "current transaction is aborted, commands ignored until end of transaction block"),
            }
        }
        if self.db.as_fork().is_some() {
            self.db.refresh();
        }
        self.notices.clear();
        let now = if self.tx.active { self.tx.start_us } else { now_us() };
        let params = Params { values, now, ..Params::of(self) };
        // Taking a snapshot can mean waiting for the disk. Whoever only ends a transaction must not do that while it
        // still locks rows.
        let reads = !matches!(stmt, Stmt::Begin { .. } | Stmt::Commit | Stmt::Rollback | Stmt::Savepoint(_))
            && !matches!(stmt, Stmt::Release(_) | Stmt::RollbackTo(_) | Stmt::Set { .. } | Stmt::Show(_) | Stmt::Empty);
        let pin = reads && self.pin();
        self.fresh = pin;
        self.memo = Default::default();
        self.began = (self.tx.touched.len(), self.tx.ranges.len());
        let r = run_full(&mut Cx { s: self, params: &params }, stmt);
        self.memo = Default::default();
        self.fresh = false;
        self.blind.clear();
        self.unpin(pin);
        let mut r = r?;
        if !r.notices.is_empty() || !self.notices.is_empty() {
            let least = self.setting("client_min_messages").unwrap_or_default();
            r.notices.retain(|n| n.is_wanted(&least));
            r.notices.splice(0..0, std::mem::take(&mut self.notices));
        }
        Ok(r)
    }

    /// Run a statement inside of a function. With `again` it sees what others have committed meanwhile.
    pub fn exec_inside(&mut self, stmt: &Stmt, params: &Params, again: bool) -> Res<QueryResult> {
        crate::stack::check()?;
        self.cell.check()?;
        // What belongs to the statement around it comes back at the end.
        let snap = self.look_again(again);
        let memo = std::mem::take(&mut self.memo);
        let ctes = std::mem::replace(&mut self.ctes, self.transitions.clone());
        let blind = std::mem::take(&mut self.blind);
        let fresh = std::mem::take(&mut self.fresh);
        let began = std::mem::replace(&mut self.began, (self.tx.touched.len(), self.tx.ranges.len()));
        if self.db.as_fork().is_some() {
            self.db.refresh();
        }
        let r = run_full(&mut Cx { s: self, params }, stmt);
        (self.memo, self.ctes, self.blind, self.fresh, self.began) = (memo, ctes, blind, fresh, began);
        self.go_back(snap);
        r
    }

    /// Columns of the result of a statement; `None` if it has none. `types` are those of its parameters.
    pub fn describe(&mut self, stmt: &Stmt, types: Vec<u32>) -> Res<Option<Vec<OutCol>>> {
        let params = Params { types, ..Params::of(self) };
        self.memo = Default::default();
        columns(&mut Cx { s: self, params: &params }, stmt)
    }

    /// The same for a statement of a function, which can use its arguments.
    pub fn describe_inside(&mut self, stmt: &Stmt, vars: Arc<Outer>) -> Res<Option<Vec<OutCol>>> {
        let params = Params { vars: Some(vars), ..Params::of(self) };
        let memo = std::mem::take(&mut self.memo);
        let r = columns(&mut Cx { s: self, params: &params }, stmt);
        self.memo = memo;
        r
    }
}

/// Columns of the result of a statement, without running it.
fn columns(cx: &mut Cx, stmt: &Stmt) -> Res<Option<Vec<OutCol>>> {
    let full = expand::stmt(cx.s, stmt)?;
    let stmt = full.as_ref().unwrap_or(stmt);
    let col = |name: &str, oid| OutCol { name: name.to_owned(), oid };
    Ok(Some(match stmt {
        Stmt::Select(q) => select::describe(cx, q)?,
        Stmt::Values(rows) => {
            let none = Outer::default();
            let scope = Scope { names: Names::default(), lenient: false, outer: &none, params: cx.params };
            let width = rows.first().map_or(0, Vec::len);
            let mut cols = Vec::with_capacity(width);
            for i in 0..width {
                let mut oid = 0;
                for e in rows.iter().filter_map(|r| r.get(i)) {
                    oid = select::common_type(oid, expr_type(&scope.resolve(e, false)?, &scope.names));
                }
                cols.push(col(&format!("column{}", i + 1), if oid == 0 { 25 } else { oid }));
            }
            cols
        }
        Stmt::Show(n) if n.eq_ignore_ascii_case("all") => {
            vec![col("name", 25), col("setting", 25), col("description", 25)]
        }
        Stmt::Show(n) => vec![col(&n.to_ascii_lowercase(), 25)],
        Stmt::Explain { .. } => vec![col("QUERY PLAN", 25)],
        Stmt::Insert(_) | Stmt::Change(_) | Stmt::With { .. } => return columns_of_write(cx, stmt),
        Stmt::Execute { name, .. } => {
            let p = prepared(cx.s, name)?;
            return columns(cx, &p.stmt);
        }
        Stmt::Fetch { name, silent: false, .. } => cursor(cx.s, name)?.cols.clone(),
        _ => return Ok(None),
    }))
}

/// Columns of RETURNING; `None` without one.
pub fn columns_of_write(cx: &mut Cx, stmt: &Stmt) -> Res<Option<Vec<OutCol>>> {
    Ok(match stmt {
        Stmt::Insert(q) if !q.returning.is_empty() => {
            Some(dml::describe_returning(cx, &q.returning, &q.table, &q.alias, None)?)
        }
        Stmt::Change(q) if !q.returning.is_empty() => {
            let from = q.from.as_ref().map(|f| (f, q.joins.as_slice()));
            Some(dml::describe_returning(cx, &q.returning, &q.table, &q.alias, from)?)
        }
        // The names in it are checked all the same.
        Stmt::Insert(q) => cx.s.find_table(&q.table).map(|_| None)?,
        Stmt::Change(q) => cx.s.find_table(&q.table).map(|_| None)?,
        Stmt::With { ctes, recursive, stmt } => {
            let mark = cx.s.ctes.len();
            let none = Outer::default();
            let all = ctes.iter().try_for_each(|w| select::with_query(cx, w, *recursive, &none, Ask::DRY, None));
            let r = all.and_then(|()| columns_of_write(cx, stmt));
            cx.s.ctes.truncate(mark);
            r?
        }
        _ => None,
    })
}

/// Views and types get their meaning before a statement runs.
fn run_full(cx: &mut Cx, stmt: &Stmt) -> Res<QueryResult> {
    let full = expand::stmt(cx.s, stmt)?;
    run(cx, full.as_ref().unwrap_or(stmt))
}

/// Does a query lock or change rows? Then it needs a transaction.
fn needs_transaction(q: &SelectStmt) -> bool {
    let table = |r: &TableRef| match r {
        TableRef::Subquery { query, .. } | TableRef::Lateral { query, .. } => needs_transaction(query),
        _ => false,
    };
    q.locking.is_some()
        || q.ctes.iter().any(|w| w.write.is_some() || needs_transaction(&w.query))
        || q.from.iter().chain(q.joins.iter().map(|j| &j.right)).any(table)
}

fn run(cx: &mut Cx, stmt: &Stmt) -> Res<QueryResult> {
    let block = cx.s.tx.active && !cx.s.tx.implicit;
    let need_block = |what: &str| -> Res<()> {
        if !block {
            fail!("25P01", "{what} can only be used in transaction blocks");
        }
        Ok(())
    };
    match stmt {
        Stmt::Empty => Ok(QueryResult::default()),
        Stmt::Select(q) => {
            let locks = needs_transaction(q);
            let r = if !cx.s.tx.active && (locks || crate::routine::may_change(&cx.params.routines, stmt)) {
                if locks {
                    cx.s.may_write()?;
                    cx.s.check_halted()?;
                }
                let own = cx.s.begin_implicit()?;
                let r = select::run(cx, q);
                cx.s.end_implicit(own, r)?
            } else {
                select::run(cx, q)?
            };
            let tag = format!("SELECT {}", r.rows.len());
            Ok(QueryResult { cols: r.cols, rows: r.rows, tag, ..QueryResult::default() })
        }
        Stmt::Insert(_) | Stmt::Change(_) | Stmt::With { .. } => write(cx, stmt),
        Stmt::Values(rows) => {
            if cx.s.tx.active || !crate::routine::may_change(&cx.params.routines, stmt) {
                return values(cx, rows);
            }
            let own = cx.s.begin_implicit()?;
            let r = values(cx, rows);
            cx.s.end_implicit(own, r)
        }
        Stmt::Begin { isolation, read_only } => begin(cx.s, *isolation, *read_only),
        Stmt::SetTransaction { isolation, read_only, session } => set_modes(cx.s, *isolation, *read_only, *session),
        Stmt::Commit => cx.s.commit().map(|()| QueryResult::tag("COMMIT")),
        Stmt::Rollback => {
            cx.s.rollback();
            Ok(QueryResult::tag("ROLLBACK"))
        }
        Stmt::Savepoint(name) => {
            need_block("SAVEPOINT")?;
            cx.s.savepoint(name);
            Ok(QueryResult::tag("SAVEPOINT"))
        }
        Stmt::RollbackTo(name) => {
            need_block("ROLLBACK TO SAVEPOINT")?;
            cx.s.rollback_to(name).map(|()| QueryResult::tag("ROLLBACK"))
        }
        Stmt::Release(name) => {
            need_block("RELEASE SAVEPOINT")?;
            cx.s.release_savepoint(name).map(|()| QueryResult::tag("RELEASE"))
        }
        // These are not settings but what the transaction is.
        Stmt::Set { name, value, .. } if name.eq_ignore_ascii_case("transaction_isolation") => {
            let level = crate::settings::checked("default_transaction_isolation", value)?;
            let level = match level.as_str() {
                "serializable" => IsolationLevel::Serializable,
                "repeatable read" => IsolationLevel::RepeatableRead,
                _ => IsolationLevel::ReadCommitted,
            };
            set_modes(cx.s, Some(level), None, false)
        }
        Stmt::Set { name, value, .. } if name.eq_ignore_ascii_case("transaction_read_only") => {
            let on = crate::settings::checked("default_transaction_read_only", value)? == "on";
            set_modes(cx.s, None, Some(on), false)
        }
        Stmt::Set { name, value, local } => {
            let warning = cx.s.change_setting(name, Some(value), *local)?;
            Ok(QueryResult { notices: warning.map(Notice::warning).into_iter().collect(), ..QueryResult::tag("SET") })
        }
        Stmt::Reset(name) => {
            if name.eq_ignore_ascii_case("all") {
                cx.s.reset_settings();
            } else {
                cx.s.change_setting(name, None, false)?;
            }
            Ok(QueryResult::tag("RESET"))
        }
        Stmt::Show(name) => show(cx.s, name),
        Stmt::Do(code) => {
            let (own, now) = (cx.s.begin_implicit()?, cx.params.now);
            let r = crate::interpret::run_block(cx.s, now, code, !own);
            cx.s.end_implicit(own, r)?;
            Ok(QueryResult::tag("DO"))
        }
        Stmt::Call(c) => {
            let own = cx.s.begin_implicit()?;
            let r = call_procedure(cx, c, own);
            cx.s.end_implicit(own, r)
        }
        s if s.is_ddl() => define::run(cx, s),
        Stmt::CopyFrom(c) => copy_from(cx, c),
        Stmt::CopyTo(c) => copy_to(cx, c),
        Stmt::LockTable { names, exclusive, nowait } => {
            need_block("LOCK TABLE")?;
            for n in names {
                let t = cx.s.find_table(n)?;
                if *exclusive {
                    cx.s.hold_table(&t, !nowait)?;
                }
            }
            Ok(QueryResult::tag("LOCK TABLE"))
        }
        Stmt::SetConstraints { names, deferred } => {
            let mut r = QueryResult::tag("SET CONSTRAINTS");
            if block {
                rules::set_constraints(cx.s, names, *deferred)?;
            } else {
                r.notices.push(Notice::warning("SET CONSTRAINTS can only be used in transaction blocks".into()));
            }
            Ok(r)
        }
        Stmt::Prepare { name, types, stmt } => {
            if cx.s.prepared.contains_key(name) {
                fail!("42P05", "prepared statement \"{name}\" already exists");
            }
            let p = PreparedSql { types: types.clone(), stmt: Arc::clone(stmt) };
            cx.s.prepared.insert(name.clone(), Arc::new(p));
            Ok(QueryResult::tag("PREPARE"))
        }
        Stmt::Execute { name, args } => execute(cx, name, args),
        Stmt::Deallocate(name) => {
            match name {
                Some(n) if cx.s.prepared.remove(n).is_none() => {
                    fail!("26000", "prepared statement \"{n}\" does not exist")
                }
                Some(_) => {}
                None => cx.s.prepared.clear(),
            }
            Ok(QueryResult::tag(if name.is_some() { "DEALLOCATE" } else { "DEALLOCATE ALL" }))
        }
        Stmt::Declare { name, hold, query } => {
            if !hold {
                need_block("DECLARE CURSOR")?;
            }
            if cx.s.cursors.contains_key(name) {
                fail!("42P03", "cursor \"{name}\" already exists");
            }
            let r = run(cx, query)?;
            let depth = cx.s.tx.savepoints.len();
            cx.s.cursors.insert(name.clone(), Cursor { cols: r.cols, rows: r.rows, at: 0, hold: *hold, depth });
            Ok(QueryResult::tag("DECLARE CURSOR"))
        }
        Stmt::Fetch { name, way, silent } => {
            let c = cursor(cx.s, name)?;
            let (rows, cols) = (c.go(*way), c.cols.clone());
            let n = rows.len();
            Ok(if *silent {
                QueryResult::tag(format!("MOVE {n}"))
            } else {
                QueryResult { cols, rows, ..QueryResult::tag(format!("FETCH {n}")) }
            })
        }
        Stmt::Close(name) => {
            match name {
                Some(n) => {
                    cursor(cx.s, n)?;
                    cx.s.cursors.remove(n);
                }
                None => cx.s.cursors.clear(),
            }
            Ok(QueryResult::tag(if name.is_some() { "CLOSE CURSOR" } else { "CLOSE CURSOR ALL" }))
        }
        Stmt::Listen(channel) => listen(cx.s, Some(channel.clone()), true),
        Stmt::Unlisten(channel) => listen(cx.s, channel.clone(), false),
        Stmt::Notify { channel, payload } => {
            notify(cx.s, channel, payload)?;
            Ok(QueryResult::tag("NOTIFY"))
        }
        Stmt::Vacuum(names) => {
            if block {
                fail!("25001", "VACUUM cannot run inside a transaction block");
            }
            let tables = names.iter().map(|n| cx.s.find_table(n)).collect::<Res<Vec<_>>>()?;
            let g = cx.s.gate();
            if tables.is_empty() {
                cx.s.db.clean_all();
            }
            tables.iter().for_each(|t| cx.s.db.clean_table(t, false));
            cx.s.ungate(g);
            Ok(QueryResult::tag("VACUUM"))
        }
        Stmt::Analyze(names) => {
            names.iter().try_for_each(|n| cx.s.find_table(n).map(drop))?;
            Ok(QueryResult::tag("ANALYZE"))
        }
        Stmt::Checkpoint => {
            cx.s.need_admin("CHECKPOINT")?;
            cx.s.db.main().checkpoint()?;
            Ok(QueryResult::tag("CHECKPOINT"))
        }
        Stmt::Backup => {
            cx.s.need_admin("BACKUP")?;
            if cx.s.db.options.backup_dir.is_none() {
                fail!("42501", "BACKUP needs a server started with --backup-dir");
            }
            if block {
                fail!("25001", "BACKUP cannot run inside a transaction block");
            }
            let (dir, size) = crate::backup::make(&cx.s.db)?;
            let row = vec![Value::text(dir.to_string_lossy().as_ref()), Value::Int(size as i64)];
            Ok(QueryResult::table(&[("directory", 25), ("bytes", 20)], vec![row], "BACKUP".into()))
        }
        Stmt::Discard => {
            if block {
                fail!("25001", "DISCARD ALL cannot run inside a transaction block");
            }
            cx.s.discard();
            Ok(QueryResult::tag("DISCARD ALL"))
        }
        Stmt::Shutdown => {
            cx.s.need_admin("SHUTDOWN")?;
            cx.s.db.stopping.store(true, Release);
            Ok(QueryResult::tag("SHUTDOWN"))
        }
        Stmt::Explain { analyze, inner } => explain(cx, *analyze, inner),
        Stmt::Ignored { tag, what } => {
            let mut r = QueryResult::tag(tag.clone());
            if !what.is_empty() {
                r.notices.push(Notice::warning(format!("{what} is accepted but has no effect in bloodpg")));
            }
            Ok(r)
        }
        Stmt::Unsupported { what } => fail!("0A000", "{what} is not supported by bloodpg"),
        _ => fail!("XX000", "this statement cannot be run"),
    }
}

// ---- CALL

/// The procedure that a CALL means.
pub fn procedure(s: &Session, c: &Call) -> Res<Arc<crate::routine::Routine>> {
    let params = Params::of(s);
    let e = params.routines.resolve(c, &params, &Names::default(), usize::MAX)?;
    match e.as_ref().and_then(|e| crate::routine::of_expr(s, e)) {
        Some((r, _)) if r.def.procedure => Ok(r),
        Some((r, _)) => {
            Err(pg_err("42809", format!("{} is not a procedure", r.shown())).hint("To call a function, use SELECT."))
        }
        None => Err(pg_err("42883", format!("procedure {} does not exist with these arguments", c.name)).hint(
            "No procedure matches the given name and argument types. You might need to add explicit type casts.",
        )),
    }
}

/// CALL. `top`: it is a statement of its own, so the procedure may commit.
fn call_procedure(cx: &mut Cx, c: &Call, top: bool) -> Res<QueryResult> {
    use crate::routine::{Out, Shape, run};
    let none = Outer::default();
    let scope = Scope { names: Names::default(), lenient: false, outer: &none, params: cx.params };
    let mut c = Call::clone(c);
    for a in &mut c.args {
        // Names and parameters get their meaning, so that the types can be seen.
        *a = scope.resolve(a, true)?;
    }
    let r = procedure(cx.s, &c)?;
    let params = Params::of(cx.s);
    let full = params.routines.resolve(&c, &params, &Names::default(), usize::MAX)?;
    let Some((_, args)) = full.as_ref().and_then(|e| crate::routine::of_expr(cx.s, e)) else {
        fail!("42883", "procedure {} does not exist", c.name);
    };
    let mut vals = Vec::with_capacity(args.len());
    for a in args {
        let e = prepare(cx, &scope, a, false)?;
        vals.push(eval_live(cx, &scope, &e, &[])?);
    }
    cx.s.may_commit = top;
    let out = run(cx.s, &r, cx.params.now, &vals);
    cx.s.may_commit = false;
    let row = match out? {
        Out::One(v) => vec![v],
        Out::Row(row) => row,
        _ => return Ok(QueryResult::tag("CALL")),
    };
    let cols = match &r.shape {
        Shape::Nothing => return Ok(QueryResult::tag("CALL")),
        Shape::One(c) => {
            vec![OutCol { name: r.def.outputs().next().map_or(String::new(), |a| a.name.clone()), oid: c.wire_oid() }]
        }
        _ => r.columns(&[], ""),
    };
    Ok(QueryResult { cols, rows: vec![row], ..QueryResult::tag("CALL") })
}

// ---- PREPARE

fn prepared(s: &Session, name: &str) -> Res<Arc<PreparedSql>> {
    match s.prepared.get(name) {
        Some(p) => Ok(Arc::clone(p)),
        None => fail!("26000", "prepared statement \"{name}\" does not exist"),
    }
}

fn execute(cx: &mut Cx, name: &str, args: &[Expr]) -> Res<QueryResult> {
    let p = prepared(cx.s, name)?;
    let wanted = p.types.len();
    if wanted > 0 && wanted != args.len() {
        return Err(pg_err("42601", format!("wrong number of parameters for prepared statement \"{name}\""))
            .detail(format!("Expected {wanted} parameters but got {}.", args.len())));
    }
    let none = Outer::default();
    let scope = Scope { names: Names::default(), lenient: false, outer: &none, params: cx.params };
    let mut vals = Vec::with_capacity(args.len());
    for (i, a) in args.iter().enumerate() {
        let e = prepare(cx, &scope, a, false)?;
        let v = eval_live(cx, &scope, &e, &[])?;
        vals.push(match p.types.get(i) {
            Some(oid) if *oid != 0 => crate::rows::typed(v, *oid)?,
            _ => v,
        });
    }
    let params = Params { values: vals, types: Vec::new(), ..cx.params.clone() };
    run_full(&mut Cx { s: cx.s, params: &params }, &p.stmt)
}

// ---- cursors

fn cursor<'a>(s: &'a mut Session, name: &str) -> Res<&'a mut Cursor> {
    match s.cursors.get_mut(name) {
        Some(c) => Ok(c),
        None => fail!("34000", "cursor \"{name}\" does not exist"),
    }
}

impl Cursor {
    /// Move, and return the rows on the way. `at` is the number of the current row; 0 is in front of the first one, and
    /// one more than there are rows is behind the last one.
    pub fn go(&mut self, way: Way) -> Vec<Row> {
        let n = self.rows.len();
        let one = |c: &mut Cursor, at: i64| {
            c.at = at.clamp(0, n as i64 + 1) as usize;
            c.at.checked_sub(1).and_then(|i| c.rows.get(i)).cloned().into_iter().collect()
        };
        match way {
            Way::Absolute(k) if k < 0 => one(self, (n as i64 + 1).saturating_add(k)),
            Way::Absolute(k) => one(self, k),
            Way::Step(0) => one(self, self.at as i64),
            Way::Relative(k) => one(self, (self.at as i64).saturating_add(k)),
            Way::Step(k) if k > 0 => {
                let from = self.at.min(n);
                let to = from.saturating_add(usize::try_from(k).unwrap_or(usize::MAX)).min(n);
                let all = self.rows[from..to].to_vec();
                // Whoever wanted more than there is stands behind the last row.
                self.at = if (to - from) as i64 == k { to } else { n + 1 };
                all
            }
            Way::Step(k) => {
                let from = self.at.saturating_sub(1).min(n);
                let count = usize::try_from(k.unsigned_abs()).unwrap_or(usize::MAX).min(from);
                let all = self.rows[from - count..from].iter().rev().cloned().collect();
                self.at = if count as u64 == k.unsigned_abs() { from - count + 1 } else { 0 };
                all
            }
        }
    }
}

// ---- LISTEN and NOTIFY

fn listen(s: &mut Session, channel: Option<String>, on: bool) -> Res<QueryResult> {
    let own = s.begin_implicit()?;
    s.tx.listens.push((channel, on));
    let tag = if on { "LISTEN" } else { "UNLISTEN" };
    s.end_implicit(own, Ok(QueryResult::tag(tag)))
}

/// A message for everybody who listens, once the transaction is committed.
pub fn notify(s: &mut Session, channel: &str, payload: &str) -> Res<()> {
    if channel.is_empty() {
        fail!("22023", "channel name cannot be empty");
    }
    if channel.len() > 63 {
        fail!("22023", "channel name too long");
    }
    if payload.len() >= 8000 {
        fail!("22023", "payload string too long");
    }
    let note = (channel.to_owned(), payload.to_owned());
    if s.tx.active {
        s.tx.notes.push(note);
    } else {
        s.db.notes.send(s.pid, vec![note]);
    }
    Ok(())
}

// ---- changes of rows

/// The table that a statement changes.
fn target(stmt: &Stmt) -> Option<&str> {
    match stmt {
        Stmt::Insert(q) => Some(&q.table),
        Stmt::Change(q) => Some(&q.table),
        Stmt::With { stmt, .. } => target(stmt),
        _ => None,
    }
}

/// The rest of a statement does not see what a change in one of its WITH queries did: it has the state from before.
pub fn hide_changes(cx: &mut Cx, stmt: &Stmt) -> Res<()> {
    let Some(t) = target(stmt).and_then(|n| cx.s.table(n)) else { return Ok(()) };
    let (touched, ranges) = cx.s.began;
    let tx = &cx.s.tx;
    // What the transaction did before this statement has to stay visible. Then the changes are, too.
    let earlier = tx.touched.iter().take(touched).any(|x| x.table == t.id)
        || tx.ranges.iter().take(ranges).any(|x| x.table == t.id);
    if !earlier && !cx.s.blind.contains(&t.id) {
        cx.s.blind.push(t.id);
    }
    Ok(())
}

/// Run a statement that changes rows, in a transaction of its own if none is open.
pub fn write(cx: &mut Cx, stmt: &Stmt) -> Res<QueryResult> {
    cx.s.may_write()?;
    cx.s.check_halted()?;
    let own = cx.s.begin_implicit()?;
    let r = match stmt {
        Stmt::Insert(q) => dml::insert(cx, q),
        Stmt::Change(q) => dml::change(cx, q),
        Stmt::With { ctes, recursive, stmt } => {
            let mark = cx.s.ctes.len();
            let none = Outer::default();
            let all = ctes.iter().try_for_each(|w| select::with_query(cx, w, *recursive, &none, Ask::ALL, None));
            let r = all.and_then(|()| write(cx, stmt));
            cx.s.ctes.truncate(mark);
            r
        }
        _ => Err(pg_err("XX000", "this statement does not change rows")),
    };
    cx.s.end_implicit(own, r)
}

fn begin(s: &mut Session, isolation: Option<IsolationLevel>, read_only: Option<bool>) -> Res<QueryResult> {
    let mut r = QueryResult::tag("BEGIN");
    if s.tx.active && !s.tx.implicit {
        r.notices.push(Notice::new("25001", "there is already a transaction in progress".into()));
        return Ok(r);
    }
    if s.tx.active {
        // Earlier statements of the same message belong to the transaction.
        s.tx.implicit = false;
    } else {
        s.begin(false);
    }
    let level = isolation.unwrap_or(s.settings.isolation);
    let late = !s.tx.touched.is_empty() && level != IsolationLevel::ReadCommitted;
    let done = if late {
        Err(pg_err("25001", "a transaction isolation level must be set before any query"))
    } else {
        s.set_modes(level, read_only.unwrap_or(s.settings.read_only))
    };
    if let Err(e) = done {
        s.rollback();
        return Err(e);
    }
    Ok(r)
}

fn set_modes(
    s: &mut Session,
    isolation: Option<IsolationLevel>,
    read_only: Option<bool>,
    session: bool,
) -> Res<QueryResult> {
    let mut r = QueryResult::tag("SET");
    if session {
        if let Some(i) = isolation {
            let name = match i {
                IsolationLevel::ReadCommitted => "read committed",
                IsolationLevel::RepeatableRead => "repeatable read",
                IsolationLevel::Serializable => "serializable",
            };
            s.change_setting("default_transaction_isolation", Some(name), false)?;
        }
        if let Some(x) = read_only {
            s.change_setting("default_transaction_read_only", Some(if x { "on" } else { "off" }), false)?;
        }
        return Ok(r);
    }
    if !s.tx.active || s.tx.implicit {
        r.notices.push(Notice::warning("SET TRANSACTION can only be used in transaction blocks".into()));
        return Ok(r);
    }
    if !s.tx.touched.is_empty() || !s.tx.ranges.is_empty() {
        fail!("25001", "SET TRANSACTION must be called before any query");
    }
    s.set_modes(isolation.unwrap_or(s.tx.isolation), read_only.unwrap_or(s.tx.read_only))?;
    Ok(r)
}

fn show(s: &Session, name: &str) -> Res<QueryResult> {
    let key = name.to_ascii_lowercase();
    if key == "all" {
        let of = |(n, _): &(&str, &str)| {
            vec![Value::text(*n), Value::text(s.setting(n).unwrap_or_default()), Value::text("")]
        };
        let rows: Vec<Row> = SETTINGS.iter().map(of).collect();
        let tag = format!("SELECT {}", rows.len());
        return Ok(QueryResult::table(&[("name", 25), ("setting", 25), ("description", 25)], rows, tag));
    }
    match s.setting(&key) {
        Some(v) => Ok(QueryResult::table(&[(&key, 25)], vec![vec![Value::text(v)]], "SHOW".into())),
        None => fail!("42704", "unrecognized configuration parameter \"{key}\""),
    }
}

/// VALUES as a statement of its own.
fn values(cx: &mut Cx, list: &[Vec<Expr>]) -> Res<QueryResult> {
    let from = Some(TableRef::Values { rows: Arc::new(list.to_vec()) });
    let all = SelectStmt { items: vec![crate::ast::SelectItem::Star], from, ..SelectStmt::default() };
    let r = select::run(cx, &all)?;
    let tag = format!("SELECT {}", r.rows.len());
    Ok(QueryResult { cols: r.cols, rows: r.rows, tag, ..QueryResult::default() })
}

// ---- COPY

/// The file of a COPY, if the session may use files of the server.
fn server_file(s: &Session, path: &str) -> Res<PathBuf> {
    if s.remote && !(s.db.options.server_files && s.admin) {
        fail!(
            "42501",
            "COPY with a file of the server needs a server started with --allow-server-files, and an administrator; \
             use COPY FROM STDIN or COPY TO STDOUT"
        );
    }
    Ok(PathBuf::from(path))
}

fn copy_from(cx: &mut Cx, c: &Copy) -> Res<QueryResult> {
    let Some(path) = &c.path else {
        cx.s.may_write()?;
        cx.s.find_table(&c.table)?;
        return Ok(QueryResult { stream: Some(Stream::In(c.clone())), ..QueryResult::default() });
    };
    let path = server_file(cx.s, path)?;
    let Ok(mut f) = std::fs::File::open(&path) else {
        fail!("58P01", "could not open file \"{}\" for COPY", path.display());
    };
    let n = copy::load(cx.s, c, &mut f)?;
    Ok(QueryResult::tag(format!("COPY {n}")))
}

fn copy_to(cx: &mut Cx, c: &Copy) -> Res<QueryResult> {
    let Some(path) = &c.path else {
        if c.query.is_none() {
            cx.s.find_table(&c.table)?;
        }
        return Ok(QueryResult { stream: Some(Stream::Out(c.clone())), ..QueryResult::default() });
    };
    let path = server_file(cx.s, path)?;
    let bad = |_| pg_err("58P01", format!("could not write file \"{}\"", path.display()));
    let mut f = crate::disk::AtomicFile::create(&path).map_err(bad)?;
    let n = copy::send(cx.s, c, &mut |part| f.write(part).map_err(bad))?;
    f.commit().map_err(bad)?;
    Ok(QueryResult::tag(format!("COPY {n}")))
}

// ---- EXPLAIN

fn explain(cx: &mut Cx, analyze: bool, inner: &Stmt) -> Res<QueryResult> {
    let mut lines = Vec::new();
    match inner {
        Stmt::Select(q) => {
            match &q.from {
                Some(r @ TableRef::Name { name, .. }) => {
                    let filter = if q.filter.is_some() { " (filter, zone maps, indexes)" } else { "" };
                    let alias = if r.alias() == name { String::new() } else { format!(" {}", r.alias()) };
                    lines.push(format!("Parallel Column Scan on {name}{alias}{filter}"));
                }
                Some(r) => lines.push(format!("Subquery Scan on {}", r.alias())),
                None => lines.push("Result".into()),
            }
            if !q.joins.is_empty() {
                lines.push("  -> Hash Join".into());
            }
            if !q.group_by.is_empty() {
                lines.push("  -> Hash Aggregate".into());
            }
            if !q.order_by.is_empty() {
                lines.push("  -> Sort".into());
            }
            select::describe(cx, q)?;
        }
        Stmt::Insert(q) => {
            cx.s.find_table(&q.table)?;
            let rows = if let InsertSource::Values(r) = &q.source { r.len().to_string() } else { "a query".into() };
            lines.push(format!("Insert on {} ({rows})", q.table));
        }
        Stmt::Change(q) => {
            cx.s.find_table(&q.table)?;
            lines.push(format!("{} on {}", if q.sets.is_some() { "Update" } else { "Delete" }, q.table));
        }
        _ => lines.push("Utility Statement".into()),
    }
    if analyze {
        let start = Instant::now();
        let r = run(cx, inner)?;
        lines.push(format!("Execution Time: {:.3} ms ({})", start.elapsed().as_secs_f64() * 1000.0, r.tag));
    }
    let rows: Vec<Row> = lines.into_iter().map(|l| vec![Value::text(l)]).collect();
    let tag = format!("SELECT {}", rows.len());
    Ok(QueryResult::table(&[("QUERY PLAN", 25)], rows, tag))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::{Database, Options};
    use crate::pool;
    use crate::session::Settings;

    fn one(s: &mut Session, sql: &str) -> Option<i64> {
        s.exec_sql(sql.as_bytes()).unwrap().pop().unwrap().rows[0][0].as_i64()
    }

    /// In the Blood version, a bug in a statement ends the process.
    #[test]
    fn an_internal_error_ends_its_statement_and_nothing_else() {
        let db = Arc::new(Database::memory("postgres", Options::default()));
        let new = |pid| Session::new(Arc::clone(&db), Arc::default(), pid, Settings::new(false));
        let (mut a, mut b) = (new(1), new(2));
        a.exec_sql(b"create table t(id int primary key, v int); insert into t values (1, 10), (2, 20)").unwrap();
        // In the middle of a transaction that holds locks.
        a.exec_sql(b"begin; update t set v = 11 where id = 1").unwrap();
        let e = a.guarded(|s| -> Res<()> {
            s.exec_sql(b"insert into t values (3, 30)")?;
            panic!("a bug")
        });
        let e = e.unwrap_err();
        assert_eq!((e.code, e.message.ends_with("a bug")), ("XX000", true));
        assert_eq!(a.exec_sql(b"select 1").unwrap_err().code, "25P02");
        assert_eq!(one(&mut b, "select sum(v) from t"), Some(30));
        a.exec_sql(b"rollback").unwrap();
        b.exec_sql(b"set lock_timeout = '1s'; update t set v = v + 1").unwrap();
        // A statement of its own, and an error in a thread that helps.
        for _ in 0..3 {
            let e = a.guarded(|_| -> Res<Vec<usize>> { Ok(pool::map(64, 8, |i| 10 / (i - i / 64 - 5 * (i / 5)))) });
            assert_eq!(e.unwrap_err().code, "XX000");
        }
        assert_eq!(one(&mut a, "select sum(v) from t"), Some(32));
        a.exec_sql(b"insert into t values (3, 30); drop table t").unwrap();
    }
}
