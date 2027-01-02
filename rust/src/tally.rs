//! How often statements ran and how long they took (`pg_stat_statements`).
//!
//! Statements that only differ in their constants count as one. Every session counts for itself, under a lock that
//! hardly anybody else wants, and whoever looks adds up all of them.

use std::sync::Arc;

use crate::hash::Map;
use crate::session::now_us;

/// There are never more different statements than this. If there would be, those that ran least often go.
pub const MOST: usize = 5000;
/// A session hands over what it has counted once there are so many different statements.
const OWN: usize = 256;

/// What the runs of a statement have cost so far. Times are in ns.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Cost {
    pub calls: u64,
    pub rows: u64,
    pub total: u64,
    pub least: u64,
    pub most: u64,
    /// Sum of the squares of the times.
    pub squares: f64,
}

impl Cost {
    fn add(&mut self, other: &Cost) {
        if other.calls == 0 {
            return;
        }
        self.least = if self.calls == 0 { other.least } else { self.least.min(other.least) };
        self.most = self.most.max(other.most);
        // Whatever is counted here must not be able to end a statement.
        self.calls = self.calls.saturating_add(other.calls);
        self.rows = self.rows.saturating_add(other.rows);
        self.total = self.total.saturating_add(other.total);
        self.squares += other.squares;
    }

    pub fn mean(&self) -> f64 {
        if self.calls == 0 { 0.0 } else { self.total as f64 / self.calls as f64 }
    }

    /// Standard deviation of the times.
    pub fn deviation(&self) -> f64 {
        if self.calls < 2 { 0.0 } else { (self.squares / self.calls as f64 - self.mean().powi(2)).max(0.0).sqrt() }
    }
}

/// What a session has counted since somebody looked last, by the number of the statement.
#[derive(Debug, Default)]
pub struct Tally {
    own: Map<u64, (Arc<str>, Cost)>,
}

impl Tally {
    /// A statement has run. `text` is asked for its text the first time. True: it is time to hand everything over.
    pub fn count(&mut self, id: u64, ns: u64, rows: u64, text: impl FnOnce() -> String) -> bool {
        let one = Cost { calls: 1, rows, total: ns, least: ns, most: ns, squares: (ns as f64).powi(2) };
        self.own.entry(id).or_insert_with(|| (text().into(), Cost::default())).1.add(&one);
        self.own.len() > OWN
    }
}

/// A statement of a user in the view.
#[derive(Clone, Debug)]
pub struct Line {
    pub user: Arc<str>,
    pub id: u64,
    pub text: Arc<str>,
    pub cost: Cost,
    /// Since when it is counted.
    pub since: i64,
}

/// What all sessions have handed over.
#[derive(Debug, Default)]
pub struct Totals {
    all: Map<(Arc<str>, u64), Line>,
    /// How often rare statements had to go.
    pub dropped: u64,
    /// When all of this began, or was reset.
    pub since: i64,
}

impl Totals {
    /// Take over what a session has counted.
    pub fn collect(&mut self, user: &str, t: &mut Tally) {
        if t.own.values().all(|(_, c)| c.calls == 0) {
            return;
        }
        let (user, now): (Arc<str>, i64) = (user.into(), now_us());
        for (id, (text, cost)) in t.own.iter_mut().filter(|(_, e)| e.1.calls > 0) {
            let line = self.all.entry((Arc::clone(&user), *id)).or_insert_with(|| Line {
                user: Arc::clone(&user),
                id: *id,
                text: Arc::clone(text),
                cost: Cost::default(),
                since: now,
            });
            line.cost.add(cost);
            *cost = Cost::default();
        }
        if t.own.len() > OWN {
            t.own = Map::default();
        }
        if self.all.len() > MOST {
            let mut calls: Vec<u64> = self.all.values().map(|l| l.cost.calls).collect();
            let few = MOST / 20 + self.all.len() - MOST;
            let (_, limit, _) = calls.select_nth_unstable(few);
            let (limit, mut left) = (*limit, few);
            self.all.retain(|_, l| {
                let goes = l.cost.calls <= limit && left > 0;
                left -= usize::from(goes);
                !goes
            });
            self.dropped += 1;
        }
    }

    pub fn lines(&self) -> impl Iterator<Item = &Line> {
        self.all.values()
    }

    /// Begin again, for everything or only for one user or statement.
    pub fn reset(&mut self, user: Option<&str>, id: Option<u64>) {
        self.all.retain(|k, _| user.is_some_and(|u| *k.0 != *u) || id.is_some_and(|i| k.1 != i));
        if user.is_none() && id.is_none() {
            (self.dropped, self.since) = (0, now_us());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn costs_add_up() {
        let (mut all, mut a, mut b) = (Totals::default(), Tally::default(), Tally::default());
        for ns in [10, 30] {
            a.count(1, ns, 2, || "one".into());
        }
        b.count(1, 50, 0, || "one".into());
        b.count(2, 5, 0, || "two".into());
        all.collect("u", &mut a);
        all.collect("u", &mut b);
        all.collect("v", &mut b);
        let find = |all: &Totals, id| all.lines().find(|l| l.id == id).cloned();
        let one = find(&all, 1).unwrap();
        assert_eq!((one.cost.calls, one.cost.rows, one.cost.total, one.cost.least, one.cost.most), (3, 4, 90, 10, 50));
        assert!((one.cost.mean() - 30.0).abs() < 1e-9 && (one.cost.deviation() - 16.3299).abs() < 1e-3);
        // Handing over twice counts once, and the text stays known.
        a.count(1, 1, 0, || unreachable!());
        all.collect("u", &mut a);
        assert_eq!(find(&all, 1).unwrap().cost.calls, 4);
        all.reset(Some("v"), None);
        assert_eq!(all.lines().count(), 2);
        all.reset(None, Some(2));
        assert!(find(&all, 1).is_some() && find(&all, 2).is_none() && all.since == 0);
        all.reset(None, None);
        assert!(all.lines().count() == 0 && all.since > 0);
    }

    #[test]
    fn rare_statements_go_first() {
        let (mut all, mut t) = (Totals::default(), Tally::default());
        for id in 0..MOST as u64 + 300 {
            let often = 1 + u64::from(id < 100) * 5;
            if (0..often).any(|_| t.count(id, 1, 0, || id.to_string())) {
                all.collect("u", &mut t);
            }
        }
        all.collect("u", &mut t);
        assert!(all.lines().count() <= MOST && all.dropped > 0);
        assert_eq!(all.lines().filter(|l| l.id < 100).count(), 100);
    }
}
