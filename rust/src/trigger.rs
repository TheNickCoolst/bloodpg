//! Calls the functions of triggers when a statement changes a table.

use std::sync::Arc;

use crate::error::{Res, pg_err};
use crate::eval::value;
use crate::fail;
use crate::interpret::{self, Fired, fields_of};
use crate::names::{Name, Names, Outer, Params, Scope, needs_session};
use crate::objects::{Event, Timing, Trigger};
use crate::routine::{Body, Routine, with_settings};
use crate::schema::{TableSchema, short_name};
use crate::select::{Cx, eval_live};
use crate::session::{Cte, Session};
use crate::value::{Row, Value};

/// A row before and after a change.
pub type Change = (Option<Row>, Option<Row>);

/// A trigger with what is needed to call it.
struct Ready {
    trigger: Arc<Trigger>,
    routine: Arc<Routine>,
    body: Arc<Body>,
}

/// The triggers that a statement has to do with.
pub struct Firing {
    event: Event,
    all: Vec<Ready>,
    schema: Arc<TableSchema>,
    fields: Arc<Vec<interpret::Field>>,
}

impl Firing {
    /// `None` if there are none. `changed`: columns that get a value, if it is an UPDATE.
    pub fn of(s: &Session, schema: &Arc<TableSchema>, event: Event, changed: Option<&[usize]>) -> Res<Option<Firing>> {
        let Some(list) = s.db.triggers_of(schema.id) else { return Ok(None) };
        if s.settings.replica {
            return Ok(None);
        }
        let meant = |t: &&Arc<Trigger>| {
            let touched = |n: &String| changed.is_none_or(|ch| ch.iter().any(|c| schema.cols[*c].name == *n));
            t.enabled
                && t.events.contains(&event)
                && (event != Event::Update || t.columns.is_empty() || t.columns.iter().any(touched))
        };
        let routines = s.db.routines();
        let mut all = Vec::new();
        for t in list.iter().filter(meant) {
            let Some(r) = routines.by_id(t.function) else {
                fail!("42883", "the function of trigger \"{}\" is gone", t.name)
            };
            all.push(Ready { trigger: Arc::clone(t), routine: Arc::clone(r), body: r.def.read()? });
        }
        if all.is_empty() {
            return Ok(None);
        }
        Ok(Some(Firing { event, all, schema: Arc::clone(schema), fields: fields_of(schema) }))
    }

    fn some(&self, timing: Timing, each_row: bool) -> bool {
        self.all.iter().any(|r| r.trigger.timing == timing && r.trigger.each_row == each_row)
    }

    /// Does anybody want to see rows before they are changed?
    pub fn before_rows(&self) -> bool {
        self.some(Timing::Before, true)
    }

    /// Does anybody want to know about rows once they are changed?
    pub fn after_rows(&self) -> bool {
        let tables = |r: &Ready| !r.trigger.old_rows.is_empty() || !r.trigger.new_rows.is_empty();
        self.some(Timing::After, true) || self.all.iter().any(tables)
    }

    /// WHEN
    fn applies(&self, cx: &mut Cx, r: &Ready, old: Option<&Row>, new: Option<&Row>) -> Res<bool> {
        if r.trigger.when.is_empty() {
            return Ok(true);
        }
        let (mut cols, mut row) = (Vec::new(), Row::new());
        for (name, vals) in [("old", old), ("new", new)] {
            for (i, c) in self.schema.cols.iter().enumerate() {
                cols.push(Name { table: name.to_owned(), name: c.name.clone(), oid: c.wire_oid() });
                row.push(vals.map_or(Value::Null, |v| v[i].clone()));
            }
        }
        let names = Names { cols, tables: vec!["old".to_owned(), "new".to_owned()], ..Names::default() };
        let params = Params { now: cx.params.now, ..Params::of(cx.s) };
        let none = Outer::default();
        let scope = Scope { names, lenient: false, outer: &none, params: &params };
        let mut e = crate::parser::parse_expr(&r.trigger.when)?;
        crate::expand::expr(&cx.s.db, &mut e)?;
        let e = scope.bind(&e)?;
        let v = if needs_session(&e) {
            eval_live(&mut Cx { s: cx.s, params: &params }, &scope, &e, &row)?
        } else {
            value(&e, &row)?
        };
        Ok(v.as_bool() == Some(true))
    }

    fn fire(&self, cx: &mut Cx, r: &Ready, old: Option<&Row>, new: Option<&Row>) -> Res<Option<Row>> {
        let Body::Pl(code) = &*r.body else {
            fail!("0A000", "trigger functions in SQL are not supported");
        };
        let f = Fired { trigger: &r.trigger, event: self.event, schema: &self.schema, fields: &self.fields, old, new };
        let now = cx.params.now;
        cx.s.triggers += 1;
        let done = with_settings(cx.s, &r.routine, |s| interpret::fire(s, &r.routine, now, code, &f));
        cx.s.triggers -= 1;
        done
    }

    /// Before or after all rows. `changes` are for triggers that want to see them as tables.
    pub fn statement(&self, cx: &mut Cx, timing: Timing, changes: &[Change]) -> Res<()> {
        for r in self.all.iter().filter(|r| r.trigger.timing == timing && !r.trigger.each_row) {
            self.with_tables(cx, r, changes, |cx| {
                if self.applies(cx, r, None, None)? {
                    self.fire(cx, r, None, None)?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    /// The rows of the statement under the names that REFERENCING gives them.
    fn with_tables(&self, cx: &mut Cx, r: &Ready, changes: &[Change], f: impl FnOnce(&mut Cx) -> Res<()>) -> Res<()> {
        let mark = cx.s.transitions.len();
        for (name, old) in [(&r.trigger.old_rows, true), (&r.trigger.new_rows, false)] {
            if name.is_empty() {
                continue;
            }
            let side = |c: &Change| if old { c.0.clone() } else { c.1.clone() };
            let rows: Vec<Row> = changes.iter().filter_map(side).collect();
            let names = Names::of_table(&self.schema, name);
            cx.s.transitions.push(Cte { name: name.clone(), names, rows: Arc::new(rows) });
        }
        let done = f(cx);
        cx.s.transitions.truncate(mark);
        done
    }

    /// Before a row is changed. Returns what the row becomes; `None`: nothing happens to it.
    pub fn before(&self, cx: &mut Cx, old: Option<&Row>, new: Option<Row>) -> Res<Option<Row>> {
        let mut new = new;
        for r in self.all.iter().filter(|r| r.trigger.timing == Timing::Before && r.trigger.each_row) {
            if !self.applies(cx, r, old, new.as_ref())? {
                continue;
            }
            match self.fire(cx, r, old, new.as_ref())? {
                None => return Ok(None),
                // What the function returns does not matter for DELETE.
                Some(row) if new.is_some() => new = Some(row),
                Some(_) => {}
            }
        }
        Ok(Some(new.or_else(|| old.cloned()).unwrap_or_default()))
    }

    /// After a statement: for every row, and then for the statement itself.
    pub fn after(&self, cx: &mut Cx, changes: &[Change]) -> Res<()> {
        for (old, new) in changes {
            cx.s.cell.check()?;
            for r in self.all.iter().filter(|r| r.trigger.timing == Timing::After && r.trigger.each_row) {
                self.with_tables(cx, r, changes, |cx| {
                    if self.applies(cx, r, old.as_ref(), new.as_ref())? {
                        self.fire(cx, r, old.as_ref(), new.as_ref())?;
                    }
                    Ok(())
                })?;
            }
        }
        self.statement(cx, Timing::After, changes)
    }
}

/// Can this function be that of a trigger?
pub fn check(r: &Routine) -> Res<()> {
    if matches!(r.shape, crate::routine::Shape::Trigger) {
        return Ok(());
    }
    Err(pg_err("42P17", format!("function {} must return type trigger", short_name(&r.name))))
}
