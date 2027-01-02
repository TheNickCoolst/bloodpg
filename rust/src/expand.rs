//! Before a statement runs: views become their queries, and types that somebody made get their meaning.

use std::sync::Arc;

use crate::ast::{
    BinOp, Call, Change, ConflictTarget, Expr, Functions, Insert, InsertSource, Join, OnConflict, SelectItem,
    SelectStmt, Stmt, TableRef, With,
};
use crate::database::Database;
use crate::error::Res;
use crate::fail;
use crate::func::Func;
use crate::objects::{Kind, Space};
use crate::parser::{cast_to, parse_type};
use crate::schema::{UserType, short_name};
use crate::session::Session;
use crate::stack;
use crate::value::Value;

/// Views inside of views. Nobody writes so many.
const MOST_NESTED: u32 = 60;

struct Expander<'a> {
    db: &'a Database,
    /// Who runs the statement: that decides what a name without a schema means.
    session: Option<&'a Session>,
    /// What the view around the current place reads, by the names inside.
    uses: Option<Vec<String>>,
    /// Names of WITH queries around the current place: they hide views.
    ctes: Vec<String>,
    depth: u32,
}

/// An expression that stands alone, such as a condition.
pub fn expr(db: &Database, e: &mut Expr) -> Res<()> {
    Expander { db, session: None, uses: None, ctes: Vec::new(), depth: 0 }.expr(e)
}

/// The statement with everything replaced, or `None` if there is nothing to replace.
pub fn stmt(session: &Session, s: &Stmt) -> Res<Option<Stmt>> {
    let db = &*session.db;
    if !db.has_meanings() || !matters(session, s) && !changes_view(session, s) {
        return Ok(None);
    }
    let mut s = s.clone();
    Expander { db, session: Some(session), uses: None, ctes: Vec::new(), depth: 0 }.stmt(&mut s)?;
    Ok(Some(s))
}

/// The same for a query.
pub fn query(session: &Session, q: &SelectStmt) -> Res<SelectStmt> {
    let mut q = q.clone();
    Expander { db: &session.db, session: Some(session), uses: None, ctes: Vec::new(), depth: 0 }.select(&mut q)?;
    Ok(q)
}

/// What a view says, with everything replaced.
pub fn view_query(session: &Session, v: &crate::objects::View) -> Res<SelectStmt> {
    let mut q = SelectStmt::clone(&v.query);
    let uses = Some(v.uses.clone());
    Expander { db: &session.db, session: Some(session), uses, ctes: Vec::new(), depth: 1 }.select(&mut q)?;
    Ok(q)
}

/// The type behind a cast to something that is not built in, by the declared type.
pub fn cast(db: &Database, inner: Expr, decl: &str) -> Res<Expr> {
    match db.user_type(decl)? {
        Some((ty, base)) => {
            let inner = match &ty {
                UserType::Domain(_) => cast_to(inner, base.ty, base.decl()),
                _ => inner,
            };
            Ok(Expr::User { expr: Box::new(inner), ty: Arc::new(ty) })
        }
        None => {
            // `"text"` in quotes is built in all the same.
            let plain = decl.replace('"', "");
            let (ty, decl2, named) = parse_type(&plain)?;
            if named {
                fail!("42704", "type \"{}\" does not exist", short_name(&plain));
            }
            Ok(cast_to(inner, ty, &decl2))
        }
    }
}

/// Names in definitions mean the same with every search path: without a schema they are in `public`.
fn pin(c: &mut Call) {
    match c.func {
        Func::Unknown if !c.name.contains('.') => c.name.insert_str(0, "public."),
        Func::Nextval | Func::Currval | Func::Setval | Func::Regclass => {
            if let Some(Expr::Lit(Value::Text(t))) = c.args.first_mut() {
                let name = crate::catalog::inside_name(t.as_str());
                if !name.contains('.') && !crate::catalog::is_virtual(&name) {
                    *t = format!("public.{}", crate::scalar::quote_name(&name)).into();
                }
            }
        }
        _ => {}
    }
}

/// Is there a view or such a type in the statement?
fn matters(session: &Session, s: &Stmt) -> bool {
    let mut hit = false;
    let view = |name: &str| {
        let o = session.db.object(Space::Relation, &session.inside(name));
        matches!(o.as_ref().map(|o| &o.kind), Some(Kind::View(_)))
    };
    visit_stmt(s, &mut |x| {
        hit |= match x {
            Part::Expr(Expr::Named { .. }) => true,
            Part::Table(name) => view(name),
            _ => false,
        }
    });
    hit
}

/// The view with this name, if it is one that is only a query.
fn view_named(session: &Session, name: &str) -> Option<crate::objects::View> {
    let o = session.db.object(Space::Relation, &session.inside(name))?;
    match &o.kind {
        Kind::View(v) if !v.materialized => Some(v.clone()),
        _ => None,
    }
}

/// Does a statement change rows through a view, also inside of WITH?
fn changes_view(session: &Session, s: &Stmt) -> bool {
    let inside = |w: &With| w.write.as_ref().is_some_and(|s| changes_view(session, s));
    match s {
        Stmt::Insert(q) => view_named(session, &q.table).is_some(),
        Stmt::Change(q) => view_named(session, &q.table).is_some(),
        Stmt::With { ctes, stmt, .. } => ctes.iter().any(inside) || changes_view(session, stmt),
        Stmt::Select(q) => q.ctes.iter().any(inside),
        Stmt::Explain { inner, .. } => changes_view(session, inner),
        _ => false,
    }
}

/// A view that shows rows of a single table one by one: changing it means changing the table.
struct Window {
    table: String,
    /// The name by which its query knows the table.
    alias: String,
    /// Its columns, and what they are made of.
    cols: Vec<(String, Expr)>,
    filter: Option<Expr>,
}

impl Window {
    fn of(name: &str, v: &crate::objects::View) -> Res<Window> {
        let q = &*v.query;
        let refuse = |why: &str| {
            let name = short_name(name);
            Err(crate::error::pg_err("55000", format!("cannot change view \"{name}\""))
                .detail(format!("{why} are not automatically updatable.")))
        };
        let (Some(TableRef::Name { name: table, alias }), []) = (&q.from, q.joins.as_slice()) else {
            return refuse("Views that do not select from a single table or view");
        };
        if !q.ctes.is_empty() || q.next.is_some() {
            return refuse("Views containing WITH, UNION, INTERSECT or EXCEPT");
        }
        if q.distinct || !q.distinct_on.is_empty() {
            return refuse("Views containing DISTINCT");
        }
        if !q.group_by.is_empty() || !q.sets.is_empty() || q.having.is_some() {
            return refuse("Views containing GROUP BY or HAVING");
        }
        if q.limit.is_some() || q.offset.is_some() {
            return refuse("Views containing LIMIT or OFFSET");
        }
        let mut cols = Vec::new();
        for (i, name) in q.items.iter().zip(&v.cols) {
            let SelectItem::Expr { expr, .. } = i else { return refuse("Views with a star") };
            if expr.has_aggregate() || expr.has_window() || crate::select::spreads(expr) {
                return refuse("Views that return aggregate, window or set-returning functions");
            }
            cols.push((name.clone(), expr.clone()));
        }
        // Names mean what they meant when the view was made.
        let inside = v.uses.iter().find(|u| short_name(u) == short_name(table)).unwrap_or(table);
        let table = if inside.contains('.') { inside.clone() } else { format!("public.{inside}") };
        let alias = alias.clone().unwrap_or_else(|| short_name(&table).to_owned());
        Ok(Window { table, alias, cols, filter: q.filter.clone() })
    }

    /// An expression of the view's query, with the table under another name.
    fn moved(&self, e: &Expr, alias: &str) -> Expr {
        let mut e = e.clone();
        let _ = e.replace(&mut |x| {
            Ok(match x {
                Expr::Col { table, name } if table.as_ref().is_none_or(|t| *t == self.alias) => {
                    let special = name.starts_with("current_") || name.starts_with("local");
                    (!special).then(|| Expr::col(Some(alias.to_owned()), name))
                }
                _ => None,
            })
        });
        e
    }

    /// Columns of the view become what they are made of.
    fn translate(&self, e: &mut Expr, view: &str, alias: &str) -> Res<()> {
        e.replace(&mut |x| {
            let Expr::Col { table, name } = x else { return Ok(None) };
            if table.as_ref().is_some_and(|t| t != view) {
                return Ok(None);
            }
            Ok(self.cols.iter().find(|c| c.0 == *name).map(|c| self.moved(&c.1, alias)))
        })
    }

    /// The column of the table behind one of the view that gets a value.
    fn target(&self, name: &str, view: &str) -> Res<String> {
        match self.cols.iter().find(|c| c.0 == name).map(|c| &c.1) {
            Some(Expr::Col { name, .. }) => Ok(name.clone()),
            Some(_) => {
                Err(crate::error::pg_err("0A000", format!("cannot change column \"{name}\" of view \"{view}\""))
                    .detail("View columns that are not columns of their base relation are not updatable."))
            }
            None => fail!("42703", "column \"{name}\" of relation \"{view}\" does not exist"),
        }
    }

    fn items(&self, items: &mut Vec<SelectItem>, view: &str, alias: &str) -> Res<()> {
        let mut out = Vec::new();
        for i in items.drain(..) {
            match i {
                SelectItem::Star => out.extend(
                    self.cols
                        .iter()
                        .map(|(n, e)| SelectItem::Expr { expr: self.moved(e, alias), alias: Some(n.clone()) }),
                ),
                SelectItem::TableStar(t) if t == view => out.extend(
                    self.cols
                        .iter()
                        .map(|(n, e)| SelectItem::Expr { expr: self.moved(e, alias), alias: Some(n.clone()) }),
                ),
                SelectItem::Expr { mut expr, alias: name } => {
                    let name = name.or_else(|| Some(crate::names::label(&expr).to_owned()));
                    self.translate(&mut expr, view, alias)?;
                    out.push(SelectItem::Expr { expr, alias: name });
                }
                other => out.push(other),
            }
        }
        *items = out;
        Ok(())
    }
}

/// An INSERT into a view goes to the table behind it.
fn insert_through(q: &mut Insert, w: &Window) -> Res<()> {
    let (view, alias) = (q.alias.clone(), q.alias.clone());
    let width = match &q.source {
        InsertSource::Values(rows) => rows.first().map_or(0, Vec::len),
        InsertSource::Query(_) => w.cols.len(),
    };
    let cols = q.cols.clone().unwrap_or_else(|| w.cols.iter().take(width).map(|c| c.0.clone()).collect());
    q.cols = Some(cols.iter().map(|c| w.target(c, &view)).collect::<Res<_>>()?);
    q.table.clone_from(&w.table);
    if let OnConflict::Update { target, sets, filter } = &mut q.on_conflict {
        if let ConflictTarget::Parts { parts, .. } = target {
            for p in parts {
                if let Expr::Col { name, .. } = p {
                    *name = w.target(name, &view)?;
                }
            }
        }
        for (c, e) in sets {
            *c = w.target(c, &view)?;
            excluded(e, w, &view)?;
            w.translate(e, &view, &alias)?;
        }
        filter.iter_mut().try_for_each(|e| w.translate(e, &view, &alias))?;
    } else if let OnConflict::Nothing(ConflictTarget::Parts { parts, .. }) = &mut q.on_conflict {
        for p in parts {
            if let Expr::Col { name, .. } = p {
                *name = w.target(name, &view)?;
            }
        }
    }
    w.items(&mut q.returning, &view, &alias)
}

/// `excluded.x` has the names of the view as well.
fn excluded(e: &mut Expr, w: &Window, view: &str) -> Res<()> {
    e.replace(&mut |x| {
        let Expr::Col { table: Some(t), name } = x else { return Ok(None) };
        if t != "excluded" {
            return Ok(None);
        }
        Ok(Some(Expr::col(Some(t.clone()), &w.target(name, view)?)))
    })
}

/// The same for UPDATE and DELETE.
fn change_through(q: &mut Change, w: &Window) -> Res<()> {
    let (view, alias) = (q.alias.clone(), q.alias.clone());
    for (c, e) in q.sets.iter_mut().flatten() {
        *c = w.target(c, &view)?;
        w.translate(e, &view, &alias)?;
    }
    q.filter.iter_mut().try_for_each(|e| w.translate(e, &view, &alias))?;
    for j in &mut q.joins {
        j.on.iter_mut().try_for_each(|e| w.translate(e, &view, &alias))?;
    }
    if let Some(f) = &w.filter {
        let own = w.moved(f, &alias);
        q.filter = Some(match q.filter.take() {
            Some(f) => Expr::bin(BinOp::And, own, f),
            None => own,
        });
    }
    q.table.clone_from(&w.table);
    w.items(&mut q.returning, &view, &alias)
}

/// What [`visit_stmt`] comes across.
pub enum Part<'a> {
    Expr(&'a Expr),
    /// A relation that is read.
    Table(&'a str),
    /// A function in FROM.
    Call(&'a Call),
    /// `t.*`
    Star(&'a str),
}

/// Call `f` with all expressions and relations of a statement, also in its subqueries.
pub fn visit_stmt(s: &Stmt, f: &mut dyn FnMut(Part)) {
    match s {
        Stmt::Select(q) => visit(q, f),
        Stmt::Values(rows) => rows.iter().flatten().for_each(|e| visit_expr(e, f)),
        Stmt::Explain { inner, .. } => visit_stmt(inner, f),
        Stmt::With { ctes, stmt, .. } => {
            ctes.iter().for_each(|c| visit_with(c, f));
            visit_stmt(stmt, f);
        }
        Stmt::Insert(q) => {
            match &q.source {
                InsertSource::Values(rows) => rows.iter().flatten().for_each(|e| visit_expr(e, f)),
                InsertSource::Query(q) => visit(q, f),
            }
            if let OnConflict::Update { sets, filter, .. } = &q.on_conflict {
                sets.iter().map(|s| &s.1).chain(filter).for_each(|e| visit_expr(e, f));
            }
            visit_items(&q.returning, f);
        }
        Stmt::Change(q) => {
            q.sets.iter().flatten().map(|s| &s.1).chain(&q.filter).for_each(|e| visit_expr(e, f));
            q.from.iter().for_each(|r| visit_table(r, f));
            visit_joins(&q.joins, f);
            visit_items(&q.returning, f);
        }
        Stmt::Execute { args, .. } => args.iter().for_each(|e| visit_expr(e, f)),
        Stmt::Call(c) => c.args.iter().for_each(|e| visit_expr(e, f)),
        Stmt::Declare { query, .. } => visit_stmt(query, f),
        Stmt::CopyTo(c) => c.query.iter().for_each(|q| visit_stmt(q, f)),
        _ => {}
    }
}

fn visit_with(c: &With, f: &mut dyn FnMut(Part)) {
    match &c.write {
        Some(s) => visit_stmt(s, f),
        None => visit(&c.query, f),
    }
}

fn visit_items(items: &[SelectItem], f: &mut dyn FnMut(Part)) {
    for i in items {
        match i {
            SelectItem::Expr { expr, .. } => visit_expr(expr, f),
            SelectItem::TableStar(t) => f(Part::Star(t)),
            SelectItem::Star => {}
        }
    }
}

fn visit_joins(joins: &[Join], f: &mut dyn FnMut(Part)) {
    for j in joins {
        visit_table(&j.right, f);
        j.on.iter().for_each(|e| visit_expr(e, f));
    }
}

fn visit_table(r: &TableRef, f: &mut dyn FnMut(Part)) {
    match r {
        TableRef::Name { name, .. } => f(Part::Table(name)),
        TableRef::Subquery { query, .. } | TableRef::Lateral { query, .. } => visit(query, f),
        TableRef::Series { args, .. } => args.iter().for_each(|e| visit_expr(e, f)),
        TableRef::Function(x) => x.calls.iter().for_each(|c| {
            f(Part::Call(c));
            c.args.iter().for_each(|e| visit_expr(e, f));
        }),
        TableRef::Values { rows } => rows.iter().flatten().for_each(|e| visit_expr(e, f)),
        TableRef::Joined(j) => {
            visit_table(&j.0, f);
            visit_joins(&j.1, f);
        }
    }
}

/// The same for a query.
pub fn visit(q: &SelectStmt, f: &mut dyn FnMut(Part)) {
    q.ctes.iter().for_each(|c| visit_with(c, f));
    visit_items(&q.items, f);
    q.from.iter().for_each(|r| visit_table(r, f));
    visit_joins(&q.joins, f);
    let single = [&q.filter, &q.having, &q.limit, &q.offset].into_iter().flatten();
    single.chain(&q.distinct_on).chain(&q.group_by).for_each(|e| visit_expr(e, f));
    q.order_by.iter().for_each(|o| visit_expr(&o.expr, f));
    for (_, w) in &q.windows {
        w.partition.iter().chain(w.order.iter().map(|o| &o.expr)).for_each(|e| visit_expr(e, f));
    }
    if let Some((_, n)) = &q.next {
        visit(n, f);
    }
}

fn visit_expr(e: &Expr, f: &mut dyn FnMut(Part)) {
    f(Part::Expr(e));
    if let Expr::Subquery(q) | Expr::Exists { query: q, .. } | Expr::InSubquery { query: q, .. } = e {
        visit(q, f);
    }
    e.each_child(&mut |x| visit_expr(x, f));
}

impl Expander<'_> {
    fn stmt(&mut self, s: &mut Stmt) -> Res<()> {
        match s {
            Stmt::Select(q) => self.select(q),
            Stmt::Values(rows) => rows.iter_mut().flatten().try_for_each(|e| self.expr(e)),
            Stmt::Explain { inner, .. } => self.stmt(inner),
            Stmt::With { ctes, stmt, recursive } => {
                let mark = self.ctes.len();
                self.with(ctes, *recursive)?;
                let r = self.stmt(stmt);
                self.ctes.truncate(mark);
                r
            }
            Stmt::Insert(q) => {
                while let Some(v) = self.session.and_then(|s| view_named(s, &q.table)) {
                    let w = Window::of(&q.table, &v)?;
                    insert_through(q, &w)?;
                }
                match &mut q.source {
                    InsertSource::Values(rows) => rows.iter_mut().flatten().try_for_each(|e| self.expr(e))?,
                    InsertSource::Query(q) => self.select(q)?,
                }
                if let OnConflict::Update { sets, filter, .. } = &mut q.on_conflict {
                    sets.iter_mut().map(|s| &mut s.1).chain(filter).try_for_each(|e| self.expr(e))?;
                }
                self.items(&mut q.returning)
            }
            Stmt::Change(q) => {
                while let Some(v) = self.session.and_then(|s| view_named(s, &q.table)) {
                    let w = Window::of(&q.table, &v)?;
                    change_through(q, &w)?;
                }
                let sets = q.sets.iter_mut().flatten().map(|s| &mut s.1);
                sets.chain(&mut q.filter).try_for_each(|e| self.expr(e))?;
                q.from.iter_mut().try_for_each(|r| self.table(r))?;
                self.joins(&mut q.joins)?;
                self.items(&mut q.returning)
            }
            Stmt::Execute { args, .. } => args.iter_mut().try_for_each(|e| self.expr(e)),
            Stmt::Declare { query, .. } => self.stmt(Arc::make_mut(query)),
            Stmt::CopyTo(c) => c.query.iter_mut().try_for_each(|q| self.stmt(Arc::make_mut(q))),
            _ => Ok(()),
        }
    }

    fn with(&mut self, ctes: &mut [With], recursive: bool) -> Res<()> {
        for c in ctes {
            if recursive {
                self.ctes.push(c.name.clone());
            }
            match &mut c.write {
                Some(s) => self.stmt(Arc::make_mut(s))?,
                None => self.select(Arc::make_mut(&mut c.query))?,
            }
            self.ctes.push(c.name.clone());
        }
        Ok(())
    }

    fn items(&mut self, items: &mut [SelectItem]) -> Res<()> {
        for i in items {
            if let SelectItem::Expr { expr, alias } = i {
                // A column without an alias keeps the name that it had.
                if alias.is_none() && matches!(expr, Expr::Named { .. }) {
                    *alias = Some(crate::names::label(expr).to_owned());
                }
                self.expr(expr)?;
            }
        }
        Ok(())
    }

    fn joins(&mut self, joins: &mut [Join]) -> Res<()> {
        for j in joins {
            self.table(&mut j.right)?;
            j.on.iter_mut().try_for_each(|e| self.expr(e))?;
        }
        Ok(())
    }

    fn table(&mut self, r: &mut TableRef) -> Res<()> {
        match r {
            TableRef::Name { name, alias } => {
                if self.ctes.iter().any(|c| c == name) {
                    return Ok(());
                }
                let inside = match (&self.uses, self.session) {
                    // In a view, names mean what they meant when it was made.
                    (Some(uses), _) if !name.contains('.') => match uses.contains(name) {
                        true => name.clone(),
                        false => uses.iter().find(|u| short_name(u) == name).unwrap_or(name).clone(),
                    },
                    (None, Some(s)) => s.inside(name).into_owned(),
                    _ => name.clone(),
                };
                let view = self.db.object(Space::Relation, &inside);
                let view = view.as_ref().and_then(|o| if let Kind::View(v) = &o.kind { Some(v) } else { None });
                let Some(v) = view.filter(|v| !v.materialized) else {
                    if self.uses.is_some() {
                        // Whatever the search path of the session is.
                        alias.get_or_insert_with(|| short_name(name).to_owned());
                        *name = if inside.contains('.') { inside } else { format!("public.{inside}") };
                    }
                    return Ok(());
                };
                if self.depth >= MOST_NESTED {
                    fail!("54001", "views are nested too deeply");
                }
                let mut q = SelectStmt::clone(&v.query);
                q.names.clone_from(&v.cols);
                // The names around the view mean nothing in it.
                let outside = (std::mem::take(&mut self.ctes), self.uses.replace(v.uses.clone()));
                self.depth += 1;
                let done = self.select(&mut q);
                self.depth -= 1;
                (self.ctes, self.uses) = outside;
                done?;
                let alias = alias.clone().unwrap_or_else(|| short_name(name).to_owned());
                *r = TableRef::Subquery { query: Arc::new(q), alias };
                Ok(())
            }
            TableRef::Subquery { query, .. } | TableRef::Lateral { query, .. } => self.select(Arc::make_mut(query)),
            TableRef::Series { args, .. } => args.iter_mut().try_for_each(|e| self.expr(e)),
            TableRef::Function(f) => {
                let Functions { calls, .. } = Arc::make_mut(f);
                if self.is_stored() {
                    calls.iter_mut().for_each(pin);
                }
                calls.iter_mut().flat_map(|c: &mut Call| &mut c.args).try_for_each(|e| self.expr(e))
            }
            TableRef::Values { rows } => Arc::make_mut(rows).iter_mut().flatten().try_for_each(|e| self.expr(e)),
            TableRef::Joined(j) => {
                let (from, joins) = Arc::make_mut(j);
                self.table(from)?;
                self.joins(joins)
            }
        }
    }

    fn select(&mut self, q: &mut SelectStmt) -> Res<()> {
        stack::check()?;
        let mark = self.ctes.len();
        self.with(&mut q.ctes, q.recursive)?;
        self.items(&mut q.items)?;
        q.from.iter_mut().try_for_each(|r| self.table(r))?;
        self.joins(&mut q.joins)?;
        let single = [&mut q.filter, &mut q.having, &mut q.limit, &mut q.offset].into_iter().flatten();
        single.chain(&mut q.distinct_on).chain(&mut q.group_by).try_for_each(|e| self.expr(e))?;
        q.order_by.iter_mut().try_for_each(|o| self.expr(&mut o.expr))?;
        for (_, w) in &mut q.windows {
            let order = w.order.iter_mut().map(|o| &mut o.expr);
            w.partition.iter_mut().chain(order).try_for_each(|e| self.expr(e))?;
        }
        if let Some((_, n)) = &mut q.next {
            self.select(Arc::make_mut(n))?;
        }
        self.ctes.truncate(mark);
        Ok(())
    }

    fn expr(&mut self, e: &mut Expr) -> Res<()> {
        stack::check()?;
        if let Expr::Subquery(q) | Expr::Exists { query: q, .. } | Expr::InSubquery { query: q, .. } = e {
            self.select(Arc::make_mut(q))?;
        }
        e.each_child_mut(&mut |x| self.expr(x))?;
        match e {
            Expr::Named { expr, decl } => {
                let inner = std::mem::replace(&mut **expr, Expr::Star);
                let decl = match self.session.filter(|_| !self.is_stored()) {
                    Some(s) => s.type_in_path(decl)?,
                    None => decl.as_str().into(),
                };
                *e = cast(self.db, inner, &decl)?;
            }
            Expr::Call(c) if self.is_stored() => pin(c),
            _ => {}
        }
        Ok(())
    }

    /// Does the text around the current place come from a definition?
    fn is_stored(&self) -> bool {
        self.session.is_none() || self.uses.is_some()
    }
}
