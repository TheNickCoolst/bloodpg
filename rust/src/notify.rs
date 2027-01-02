//! LISTEN and NOTIFY: messages from one session to others, once its transaction is committed.

use std::sync::{Arc, Mutex, Weak};

use crate::hash::{Map, Set};
use crate::net::Link;
use crate::sync::lock;

/// A message: who sent it, where, and what it says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    pub pid: i32,
    pub channel: String,
    pub payload: String,
}

/// So many messages can wait for a session that does not read them. PostgreSQL has a limit of 8 GB for all.
const MOST: usize = 1 << 16;

/// Messages for one session.
#[derive(Debug, Default)]
pub struct Inbox {
    channels: Mutex<Set<String>>,
    notes: Mutex<Vec<Note>>,
    /// The connection of the session, which may be waiting for its client.
    pub link: Option<Arc<Link>>,
}

impl Inbox {
    pub fn new(link: Option<Arc<Link>>) -> Arc<Inbox> {
        Arc::new(Inbox { link, ..Inbox::default() })
    }

    /// Everything that has come since the last call.
    pub fn take(&self) -> Vec<Note> {
        std::mem::take(&mut lock(&self.notes))
    }

    pub fn is_listening(&self) -> bool {
        !lock(&self.channels).is_empty()
    }

    pub fn channels(&self) -> Vec<String> {
        let mut all: Vec<String> = lock(&self.channels).iter().cloned().collect();
        all.sort_unstable();
        all
    }
}

/// Who listens to what.
#[derive(Default)]
pub struct Notes {
    listeners: Mutex<Map<String, Vec<Weak<Inbox>>>>,
}

impl Notes {
    /// Begin or end to listen. Without a channel it is about all of them.
    pub fn listen(&self, inbox: &Arc<Inbox>, channel: Option<String>, on: bool) {
        let mut all = lock(&self.listeners);
        let me = Arc::downgrade(inbox);
        let leave = |all: &mut Map<String, Vec<Weak<Inbox>>>, c: &str| {
            if let Some(l) = all.get_mut(c) {
                l.retain(|w| !w.ptr_eq(&me) && w.strong_count() > 0);
                if l.is_empty() {
                    all.remove(c);
                }
            }
        };
        match channel {
            Some(c) if on => {
                if lock(&inbox.channels).insert(c.clone()) {
                    all.entry(c).or_default().push(me);
                }
            }
            Some(c) => {
                lock(&inbox.channels).remove(&c);
                leave(&mut all, &c);
            }
            None => {
                for c in std::mem::take(&mut *lock(&inbox.channels)) {
                    leave(&mut all, &c);
                }
            }
        }
        // Without a way to be woken, messages arrive with the next statement.
        if let Some(link) = &inbox.link {
            let _ = link.listen(inbox.is_listening());
        }
    }

    /// The session is over.
    pub fn forget(&self, inbox: &Arc<Inbox>) {
        if inbox.is_listening() {
            self.listen(inbox, None, false);
        }
    }

    /// Deliver the messages of a transaction. The same message twice arrives once, as in PostgreSQL.
    pub fn send(&self, pid: i32, notes: Vec<(String, String)>) {
        let all = lock(&self.listeners);
        let mut reached: Vec<Arc<Inbox>> = Vec::new();
        let mut seen: Set<(String, String)> = Set::default();
        for (channel, payload) in notes {
            if !seen.insert((channel.clone(), payload.clone())) {
                continue;
            }
            for inbox in all.get(&channel).into_iter().flatten().filter_map(Weak::upgrade) {
                let mut waiting = lock(&inbox.notes);
                if waiting.len() < MOST {
                    waiting.push(Note { pid, channel: channel.clone(), payload: payload.clone() });
                }
                drop(waiting);
                if !reached.iter().any(|r| Arc::ptr_eq(r, &inbox)) {
                    reached.push(inbox);
                }
            }
        }
        drop(all);
        reached.iter().filter_map(|i| i.link.as_ref()).for_each(|l| l.wake());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_reach_those_who_listen() {
        let n = Notes::default();
        let (a, b) = (Inbox::new(None), Inbox::new(None));
        n.listen(&a, Some("x".into()), true);
        n.listen(&a, Some("x".into()), true);
        n.listen(&b, Some("x".into()), true);
        n.listen(&b, Some("y".into()), true);
        let s = |c: &str, p: &str| (c.to_owned(), p.to_owned());
        n.send(7, vec![s("x", "1"), s("x", "1"), s("y", ""), s("z", "2")]);
        assert_eq!(a.take(), [Note { pid: 7, channel: "x".into(), payload: "1".into() }]);
        assert_eq!((b.take().len(), b.take().len()), (2, 0));
        n.listen(&b, Some("x".into()), false);
        assert_eq!(b.channels(), ["y"]);
        n.send(7, vec![s("x", "3")]);
        assert_eq!((a.take().len(), b.take().len()), (1, 0));
        n.forget(&b);
        drop(a);
        n.send(7, vec![s("x", "4"), s("y", "5")]);
        assert_eq!(b.take().len(), 0);
    }
}
