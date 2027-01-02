//! Evaluation with access to the session: subqueries, and functions that read or change more than their arguments.

use std::borrow::Cow;
use std::cell::RefCell;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aws_lc_rs::rand::{SecureRandom, SystemRandom};

use crate::ast::{Call, SelectStmt};
use crate::bytes::push_hex;
use crate::catalog::{self, Sequence, number};
use crate::error::{Res, pg_err};
use crate::eval::Host;
use crate::fail;
use crate::func::Func;
use crate::locks::LockKey;
use crate::names::{Names, Outer, Scope};
use crate::objects::Kind;
use crate::schema::Rule;
use crate::select::{Cx, all_names, for_row};
use crate::session::now_us;
use crate::table::Table;
use crate::value::{Row, Value, apply_rule};

/// Unpredictable bytes. They are fetched many at a time, because asking the system for every single UUID takes long.
pub fn random_bytes<const N: usize>() -> Res<[u8; N]> {
    thread_local! {
        static POOL: RefCell<(Vec<u8>, usize)> = const { RefCell::new((Vec::new(), 0)) };
    }
    POOL.with_borrow_mut(|(buf, used)| {
        if *used + N > buf.len() {
            buf.resize(1024.max(N), 0);
            SystemRandom::new().fill(buf).map_err(|_| pg_err("58000", "the system gives no random numbers"))?;
            *used = 0;
        }
        let mut out = [0; N];
        out.copy_from_slice(&buf[*used..*used + N]);
        // Nobody can find them in memory later.
        buf[*used..*used + N].fill(0);
        *used += N;
        Ok(out)
    })
}

/// Evaluates for one query.
pub struct Live<'a, 'c> {
    cx: &'a mut Cx<'c>,
    scope: &'a Scope<'a>,
    /// Names for subqueries.
    names: Option<Arc<Names>>,
}

impl<'a, 'c> Live<'a, 'c> {
    pub fn new(cx: &'a mut Cx<'c>, scope: &'a Scope<'a>) -> Live<'a, 'c> {
        Live { cx, scope, names: None }
    }

    fn setting(&self, args: &[Value]) -> Res<Value> {
        let Some(name) = args.first() else { fail!("42883", "current_setting needs the name of a setting") };
        let name = name.to_str();
        match self.cx.s.setting(name.as_str()) {
            Some(v) => Ok(Value::text(v)),
            None if args.get(1).and_then(Value::as_bool) == Some(true) => Ok(Value::Null),
            None => fail!("42704", "unrecognized configuration parameter \"{name}\""),
        }
    }

    /// A lock key of one or two numbers.
    fn key(c: &Call, args: &[Value]) -> Res<LockKey> {
        let keys: Option<Vec<i64>> = args.iter().map(Value::as_i64).collect();
        Ok(match keys.as_deref() {
            Some([k]) => LockKey::One(*k),
            Some([a, b]) => LockKey::Two(a << 32 | b & 0xffff_ffff),
            None => fail!("22P02", "advisory lock keys must be integers"),
            _ => fail!("42883", "function {} with {} arguments does not exist", c.name, args.len()),
        })
    }

    /// `pg_advisory_lock` and its relatives; what they do is in their names.
    fn advisory(&mut self, c: &Call, args: &[Value]) -> Res<Value> {
        if args.iter().any(Value::is_null) {
            return Ok(Value::Null);
        }
        let key = Self::key(c, args)?;
        let (wait, session) = (!c.name.contains("_try_"), !c.name.contains("_xact_"));
        let free = self.cx.s.take_lock(key, wait, session, c.name.ends_with("_shared"))?;
        if wait {
            // What was locked until now has to be visible.
            self.cx.s.renew_snapshot();
            return Ok(Value::text(""));
        }
        Ok(Value::Bool(free))
    }

    /// The next number of a sequence.
    fn next(&mut self, v: &Value) -> Res<i64> {
        let s = &mut *self.cx.s;
        s.may_write()?;
        s.check_halted()?;
        let q = catalog::sequence(s, v)?;
        let g = s.gate();
        let (oid, n) = match &q {
            Sequence::Serial(t) => (t.id, s.db.next_serial(t)),
            Sequence::Own(o) => {
                let Kind::Sequence(q) = &o.kind else { fail!("42809", "this is not a sequence") };
                (o.oid(), s.db.next_value(o, q))
            }
        };
        s.ungate(g);
        let n = n?;
        s.drew(oid, n);
        Ok(n)
    }

    fn set_place(&mut self, args: &[Value]) -> Res<Value> {
        let s = &mut *self.cx.s;
        s.may_write()?;
        s.check_halted()?;
        let [v, n, rest @ ..] = args else { fail!("42883", "setval needs two or three arguments") };
        let Some(n) = n.as_i64().filter(|_| !v.is_null()) else { return Ok(Value::Null) };
        let called = rest.first().and_then(Value::as_bool).unwrap_or(true);
        let q = catalog::sequence(s, v)?;
        let g = s.gate();
        let done = match &q {
            Sequence::Serial(_) if !(1..i64::MAX).contains(&n) => {
                Err(pg_err("22003", format!("setval: value {n} is out of bounds for sequence")))
            }
            Sequence::Serial(t) => s.db.set_serial(t, n + i64::from(called)),
            Sequence::Own(o) => match &o.kind {
                Kind::Sequence(q) => s.db.set_value(o, q, n, called),
                _ => Ok(()),
            },
        };
        s.ungate(g);
        done?;
        if called {
            let oid = if let Sequence::Serial(t) = &q {
                t.id
            } else if let Sequence::Own(o) = &q {
                o.oid()
            } else {
                0
            };
            s.drew(oid, n);
        }
        Ok(Value::Int(n))
    }

    /// The number of the table that an argument names.
    fn relation(&self, v: Option<&Value>) -> Option<i64> {
        match v? {
            Value::Int(n) => Some(*n),
            v if v.is_null() => None,
            v => catalog::oid_of(self.cx.s, v.to_str().as_str()),
        }
    }

    /// Bytes that a table takes, or all of them.
    fn size(&self, c: &Call, args: &[Value]) -> Res<Value> {
        let Some(v) = args.first().filter(|v| !v.is_null()) else { return Ok(Value::Null) };
        let Some(oid) = self.relation(Some(v)) else { fail!("42P01", "relation \"{}\" does not exist", v.to_str()) };
        let db = &self.cx.s.db;
        if let Some(t) = number::table(oid).and_then(|id| db.table_by_id(id)) {
            let indexes = t.indexes().len() + usize::from(t.schema().pk_col.is_some());
            let own = table_size(&t);
            return Ok(Value::Int(match c.name.as_str() {
                "pg_indexes_size" => (t.estimate() * 20 * indexes) as i64,
                "pg_total_relation_size" => own + (t.estimate() * 20 * indexes) as i64,
                _ => own,
            }));
        }
        Ok(match catalog::name_of(self.cx.s, oid) {
            Some(_) => Value::Int(8192),
            None => Value::Null,
        })
    }

    /// A name or number of a type as its number.
    fn type_of(&self, v: &Value) -> Option<i64> {
        match v {
            Value::Int(n) => Some(*n),
            v if v.is_null() => None,
            v => catalog::type_oid(self.cx.s, v.to_str().as_str()),
        }
    }

    fn sleep(&self, v: Option<&Value>) -> Res<Value> {
        let secs = match v {
            Some(Value::Interval(iv)) => iv.total() as f64 / 1e6,
            v => v.and_then(Value::as_f64).unwrap_or(0.0),
        };
        let start = Instant::now();
        let most = Duration::try_from_secs_f64(secs.max(0.0)).unwrap_or(Duration::MAX);
        while let Some(left) = most.checked_sub(start.elapsed()).filter(|d| !d.is_zero()) {
            self.cx.s.cell.check()?;
            std::thread::sleep(left.min(Duration::from_millis(10)));
        }
        Ok(Value::text(""))
    }
}

impl Host for Live<'_, '_> {
    fn param(&mut self, n: usize) -> Res<Value> {
        match self.cx.params.values.get(n) {
            Some(v) => Ok(v.clone()),
            None => fail!("42P02", "there is no parameter ${}", n + 1),
        }
    }

    fn column(&mut self, _: Option<&str>, name: &str) -> Res<Value> {
        fail!("42703", "column \"{name}\" does not exist")
    }

    fn rows(&mut self, query: &SelectStmt, row: &[Value], most: Option<usize>) -> Res<Vec<Row>> {
        let scope = self.scope;
        let names = Arc::clone(self.names.get_or_insert_with(|| Arc::new(all_names(scope))));
        let mut r: Row = row.iter().take(scope.names.len()).cloned().collect();
        r.resize(scope.names.len(), Value::Null);
        r.extend_from_slice(&scope.outer.row);
        for_row(self.cx, query, &Outer { names, row: r }, most)
    }

    fn call(&mut self, c: &Call, args: &[Value]) -> Res<Value> {
        let text = |s: &str| Ok(Value::text(s));
        match c.func {
            Func::User => crate::routine::call(self.cx, args),
            Func::PgTriggerDepth => Ok(Value::Int(self.cx.s.triggers.into())),
            Func::PgGetFunctiondef
            | Func::PgGetFunctionArguments
            | Func::PgGetFunctionIdentityArguments
            | Func::PgGetFunctionResult
            | Func::PgGetTriggerdef => {
                let id = args.first().and_then(Value::as_i64).and_then(crate::objects::id_of);
                let o = id.and_then(|id| self.cx.s.db.object_by_id(id));
                let w: catalog::For = Some(self.cx.s);
                let sql = o.and_then(|o| match (&o.kind, c.func) {
                    (Kind::Trigger(t), Func::PgGetTriggerdef) => catalog::trigger_sql(w, &self.cx.s.db, t),
                    (Kind::Function(_), Func::PgGetFunctiondef) => Some(catalog::function_sql(w, &o)),
                    (Kind::Function(f), Func::PgGetFunctionResult) => catalog::result_sql(w, f),
                    (Kind::Function(f), Func::PgGetFunctionArguments) => Some(catalog::arguments_sql(w, f, true)),
                    (Kind::Function(f), Func::PgGetFunctionIdentityArguments) => {
                        Some(catalog::arguments_sql(w, f, false))
                    }
                    _ => None,
                });
                Ok(sql.map_or(Value::Null, Value::text))
            }
            Func::CurrentDatabase => text(&self.cx.s.db.name),
            Func::CurrentUser => text(&self.cx.s.user),
            Func::PgBackendPid => Ok(Value::Int(i64::from(self.cx.s.pid))),
            Func::PgCurrentWalLsn => {
                let db = &self.cx.s.db;
                if db.follow.is_active() {
                    return Err(pg_err("55000", "recovery is in progress")
                        .hint("WAL control functions cannot be executed during recovery."));
                }
                let flushed = c.name.contains("flush");
                let at = if flushed { db.wal.written() } else { db.wal.position() };
                Ok(Value::text(catalog::lsn_text(at)))
            }
            Func::PgLastWalReceiveLsn => {
                let db = &self.cx.s.db;
                let s = db.follow.state();
                let at = if c.name.contains("receive") { s.stored } else { s.applied };
                Ok(if s.source.is_empty() { Value::Null } else { Value::text(catalog::lsn_text(at)) })
            }
            Func::PgLastXactReplayTimestamp => {
                let t = self.cx.s.db.follow.state().applied_time;
                Ok(if t == 0 { Value::Null } else { Value::TsTz(t) })
            }
            Func::CurrentSetting => self.setting(args),
            Func::SetConfig => {
                let [name, value, rest @ ..] = args else { fail!("42883", "set_config needs three arguments") };
                let (name, value) = (name.to_text(), value.to_text());
                let local = rest.first().and_then(Value::as_bool).unwrap_or(false);
                self.cx.s.change_setting(&name, Some(&value), local)?;
                Ok(Value::text(value))
            }
            Func::PgCancelBackend | Func::PgTerminateBackend => {
                let Some(pid) = args.first().and_then(Value::as_i64) else { return Ok(Value::Null) };
                if pid != i64::from(self.cx.s.pid) {
                    self.cx.s.need_admin(&c.name)?;
                }
                let Ok(pid) = i32::try_from(pid) else { return Ok(Value::Bool(false)) };
                let all = &self.cx.s.db.sessions;
                let end = c.func == Func::PgTerminateBackend;
                Ok(Value::Bool(if end { all.terminate(pid) } else { all.cancel(pid, None) }))
            }
            Func::PgAdvisoryXactLock | Func::PgTryAdvisoryXactLock | Func::PgAdvisoryLock | Func::PgTryAdvisoryLock => {
                self.advisory(c, args)
            }
            Func::PgAdvisoryUnlock => {
                if args.iter().any(Value::is_null) {
                    return Ok(Value::Null);
                }
                let key = Self::key(c, args)?;
                Ok(Value::Bool(self.cx.s.give_lock_back(key, c.name.ends_with("_shared"))))
            }
            Func::PgAdvisoryUnlockAll => {
                self.cx.s.give_all_back();
                text("")
            }
            Func::PgNotify => {
                let [channel, payload] = args else { fail!("42883", "pg_notify needs two arguments") };
                crate::exec::notify(self.cx.s, channel.to_str().as_str(), payload.to_str().as_str())?;
                text("")
            }
            Func::PgSleep => self.sleep(args.first()),
            Func::ClockTimestamp => Ok(Value::TsTz(now_us())),
            Func::StatementTimestamp => Ok(Value::TsTz(self.cx.s.cell.changed())),
            Func::TxidCurrent => {
                let s = &*self.cx.s;
                Ok(Value::Int(if s.tx.active { s.tx.id } else { s.db.tm.new_tx() } as i64))
            }
            Func::PgIsInRecovery => Ok(Value::Bool(self.cx.s.db.follow.is_active())),
            Func::PgPromote => {
                let s = &*self.cx.s;
                s.need_admin("pg_promote")?;
                if !s.db.follow.is_active() {
                    return Err(pg_err("55000", "recovery is not in progress")
                        .hint("Recovery control functions can only be executed during recovery."));
                }
                let waits = args.first().and_then(Value::as_bool).unwrap_or(true);
                let most = args.get(1).and_then(Value::as_i64).unwrap_or(60).clamp(1, 1 << 20) as u64;
                let done = s.db.follow.promote(Duration::from_secs(if waits { most } else { 0 }));
                Ok(Value::Bool(done || !waits))
            }
            Func::PgReloadConf => {
                self.cx.s.need_admin("pg_reload_conf")?;
                self.cx.s.db.reload.store(true, std::sync::atomic::Ordering::Release);
                Ok(Value::Bool(true))
            }
            Func::PgPostmasterStartTime => Ok(Value::TsTz(self.cx.s.db.started)),
            Func::PgStatStatementsReset => {
                let s = &*self.cx.s;
                s.need_admin("pg_stat_statements_reset")?;
                if args.get(3).and_then(Value::as_bool) == Some(true) {
                    fail!("0A000", "pg_stat_statements_reset cannot reset only the smallest and largest times");
                }
                let given = |i: usize| args.get(i).and_then(Value::as_i64).filter(|n| *n != 0);
                let user = given(0).map(|n| catalog::role_name(s, n).unwrap_or_default());
                s.db.sessions.statements(|t| t.reset(user.as_deref(), given(2).map(|n| n as u64)));
                Ok(Value::TsTz(crate::session::now_us()))
            }
            Func::PgBlockingPids => {
                let Some(pid) = args.first().and_then(Value::as_i64) else { return Ok(Value::Null) };
                let all = self.cx.s.db.sessions.transactions();
                let me = all.iter().find(|p| i64::from(p.0) == pid).map(|p| p.1);
                let waits = self.cx.s.db.locks.waiting();
                let on = waits.iter().filter(|w| Some(w.0) == me);
                let pids = on.filter_map(|w| all.iter().find(|p| p.1 == w.1)).map(|p| p.0.to_string());
                Ok(Value::text(format!("{{{}}}", pids.collect::<Vec<_>>().join(","))))
            }
            Func::GenRandomBytes => {
                let n = args.first().and_then(Value::as_i64).unwrap_or(0);
                if !(1..=1024).contains(&n) {
                    fail!("39000", "Length not in range");
                }
                let mut out = Vec::with_capacity(n as usize + 16);
                while out.len() < n as usize {
                    out.extend_from_slice(&random_bytes::<16>()?);
                }
                out.truncate(n as usize);
                Ok(Value::Bytes(out))
            }
            Func::GenRandomUuid => {
                let mut b = random_bytes::<16>()?;
                b[6] = b[6] & 0x0f | 0x40;
                b[8] = b[8] & 0x3f | 0x80;
                let mut hex = Vec::with_capacity(32);
                push_hex(&mut hex, &b);
                apply_rule(Value::text(String::from_utf8_lossy(&hex).as_ref()), Rule::Uuid, false)
            }
            Func::Random => {
                let n = u64::from_le_bytes(random_bytes()?) >> 11;
                Ok(Value::Float(n as f64 / (1u64 << 53) as f64))
            }
            Func::Nextval => match args.first() {
                None | Some(Value::Null) => Ok(Value::Null),
                Some(v) => self.next(v).map(Value::Int),
            },
            Func::Setval => self.set_place(args),
            Func::Currval => {
                let Some(v) = args.first().filter(|v| !v.is_null()) else { return Ok(Value::Null) };
                let oid = match catalog::sequence(self.cx.s, v)? {
                    Sequence::Serial(t) => t.id,
                    Sequence::Own(o) => o.oid(),
                };
                match self.cx.s.last_drawn(Some(oid)) {
                    Some(n) => Ok(Value::Int(n)),
                    None => {
                        let name = v.to_str();
                        fail!("55000", "currval of sequence \"{name}\" is not yet defined in this session")
                    }
                }
            }
            Func::PgGetUserbyid => {
                let Some(oid) = args.first().and_then(Value::as_i64) else { return Ok(Value::Null) };
                text(&catalog::role_name(self.cx.s, oid).unwrap_or_else(|| format!("unknown (OID={oid})")))
            }
            Func::CurrentSchema => Ok(self.cx.s.current_schema().map_or(Value::Null, Value::text)),
            Func::CurrentSchemas => {
                let s = &*self.cx.s;
                let mut all: Vec<&str> = s.places().filter(|p| *p != "pg_temp" && s.has_schema(p)).collect();
                if args.first().and_then(Value::as_bool) == Some(true) && !all.contains(&"pg_catalog") {
                    all.insert(0, "pg_catalog");
                }
                text(&crate::value::array_text(all.into_iter().map(Some)))
            }
            Func::PgIsVisible => {
                let Some(oid) = args.first().and_then(Value::as_i64) else { return Ok(Value::Null) };
                Ok(catalog::is_seen(self.cx.s, &c.name, oid).map_or(Value::Null, Value::Bool))
            }
            Func::Lastval => match self.cx.s.last_drawn(None) {
                Some(n) => Ok(Value::Int(n)),
                None => fail!("55000", "lastval is not yet defined in this session"),
            },
            Func::PgGetSerialSequence => {
                let [table, col] = args else { fail!("42883", "pg_get_serial_sequence needs two arguments") };
                if table.is_null() || col.is_null() {
                    return Ok(Value::Null);
                }
                let name = catalog::owner_of_sequence(self.cx.s, table.to_str().as_str(), col.to_str().as_str())?;
                Ok(name.map_or(Value::Null, Value::text))
            }
            Func::PgGetIndexdef | Func::PgGetConstraintdef => {
                let Some(oid) = args.first().and_then(Value::as_i64) else { return Ok(Value::Null) };
                if c.func == Func::PgGetConstraintdef {
                    return Ok(catalog::constraint_def(self.cx.s, oid).map_or(Value::Null, Value::text));
                }
                let def = catalog::index_def(self.cx.s, oid, args.get(1).and_then(Value::as_i64).unwrap_or(0));
                // The pretty form leaves out a schema that is in the search path.
                let pretty = args.get(2).and_then(Value::as_bool).unwrap_or(false) && self.cx.s.has_plain_names();
                let def = def.map(|d| if pretty { d.replacen(" ON public.", " ON ", 1) } else { d });
                Ok(def.map_or(Value::Null, Value::text))
            }
            Func::PgGetViewdef => {
                Ok(args.first().and_then(|v| catalog::view_def(self.cx.s, v)).map_or(Value::Null, Value::text))
            }
            Func::PgDatabaseSize => {
                let sizes = self.cx.s.db.tables().iter().map(|t| table_size(t)).sum();
                Ok(Value::Int(sizes))
            }
            Func::PgTableSize => self.size(c, args),
            Func::FormatType => {
                let Some(oid) = args.first().and_then(Value::as_i64) else { return Ok(Value::Null) };
                let typmod = args.get(1).and_then(Value::as_i64).unwrap_or(-1);
                text(&catalog::type_name(self.cx.s, oid, typmod))
            }
            Func::Regclass | Func::ToRegclass => match args.first() {
                None | Some(Value::Null) => Ok(Value::Null),
                Some(Value::Int(n)) => Ok(Value::Int(*n)),
                Some(v) => {
                    let name = v.to_str();
                    // `'1259'::regclass`
                    if let Ok(n) = name.as_str().trim_ascii().parse::<u32>() {
                        return Ok(Value::Int(n.into()));
                    }
                    match catalog::oid_of(self.cx.s, name.as_str()) {
                        Some(oid) => Ok(Value::Int(oid)),
                        None if c.func == Func::ToRegclass => Ok(Value::Null),
                        None => fail!("42P01", "relation \"{name}\" does not exist"),
                    }
                }
            },
            Func::Regtype | Func::ToRegtype => match args.first() {
                None | Some(Value::Null) => Ok(Value::Null),
                Some(v) => match self.type_of(v) {
                    Some(oid) => Ok(Value::Int(oid)),
                    None if c.func == Func::ToRegtype => Ok(Value::Null),
                    None => fail!("42704", "type \"{}\" does not exist", v.to_str()),
                },
            },
            Func::Regproc => match args.first() {
                None | Some(Value::Null) => Ok(Value::Null),
                Some(Value::Int(n)) => Ok(Value::Int(*n)),
                Some(v) => match catalog::function_oid(self.cx.s, v.to_str().as_str())? {
                    Some(oid) => Ok(Value::Int(oid)),
                    None if c.name == "to_regproc" => Ok(Value::Null),
                    None => fail!("42883", "function \"{}\" does not exist", v.to_str()),
                },
            },
            // The catalog has no operators.
            Func::Regoper => match args.first() {
                None | Some(Value::Null) => Ok(Value::Null),
                Some(v) => match v.to_str().as_str().trim_ascii().parse::<u32>() {
                    Ok(n) => Ok(Value::Int(n.into())),
                    Err(_) => fail!("42883", "operator does not exist: {}", v.to_str()),
                },
            },
            Func::ToRegnamespace | Func::Regnamespace => match args.first() {
                None | Some(Value::Null) => Ok(Value::Null),
                Some(Value::Int(n)) => Ok(Value::Int(*n)),
                Some(v) => {
                    let name = v.to_str();
                    match catalog::schema_number(&self.cx.s.db, name.as_str().trim_matches('"')) {
                        0 if c.func == Func::ToRegnamespace => Ok(Value::Null),
                        0 => fail!("3F000", "schema \"{name}\" does not exist"),
                        oid => Ok(Value::Int(oid.into())),
                    }
                }
            },
            Func::RegName => {
                let [v, kind] = args else { return Ok(Value::Null) };
                let Some(oid) = v.as_i64() else { return Ok(v.clone()) };
                text(&catalog::shown_name(self.cx.s, oid, kind.as_i64().unwrap_or(0)))
            }
            Func::ObjDescription => {
                let Some(oid) = args.first().and_then(Value::as_i64) else { return Ok(Value::Null) };
                let class = match args.get(1).map(Value::to_text).as_deref() {
                    None => 0,
                    Some("pg_class") => number::PG_CLASS,
                    Some("pg_namespace") => number::PG_NAMESPACE,
                    Some("pg_constraint") => number::PG_CONSTRAINT,
                    Some("pg_type") => number::PG_TYPE,
                    Some(_) => 1,
                };
                Ok(catalog::comment_on(&self.cx.s.db, oid, class).map_or(Value::Null, Value::text))
            }
            Func::ColDescription => {
                let (Some(oid), Some(n)) = (self.relation(args.first()), args.get(1).and_then(Value::as_i64)) else {
                    return Ok(Value::Null);
                };
                Ok(catalog::column_comment(&self.cx.s.db, oid, n).map_or(Value::Null, Value::text))
            }
            _ => {
                let name: Cow<str> = if c.name.is_empty() { "?".into() } else { c.name.as_str().into() };
                fail!("42883", "function {name} does not exist")
            }
        }
    }
}

/// About how much memory the rows of a table take.
fn table_size(t: &Table) -> i64 {
    t.estimate() as i64 * 64 + 8192
}
