//! Which history the data of a server belongs to, and whether it is a copy that follows another server.
//!
//! Two servers can only go on from the same WAL if they have the same history up to there. Every history has a random
//! name. It is in the file `history` of the data directory as soon as another server follows this one:
//!
//! ```text
//! id 8f3c5a7e01b2d946
//! standby                           this is a copy of a server with this history
//! promoted 2027-01-02T03:04:05Z     it was one, and has its own history since then
//! from 1122334455667788 00000000000a3f10      .. which goes on where the one before was at this position
//! ```

use std::fs;
use std::io;
use std::path::Path;

use crate::disk::write_durable;
use crate::error::{Res, pg_err};
use crate::live::random_bytes;

const FILE: &str = "history";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct History {
    pub id: String,
    pub standby: bool,
    /// When it stopped following another server.
    pub promoted: Option<String>,
    /// The histories that it goes on from, newest first, and where they ended.
    pub from: Vec<(String, u64)>,
}

/// 16 digits in lower case.
fn is_id(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl History {
    /// A new one.
    pub fn begin() -> Res<History> {
        Ok(History { id: format!("{:016x}", u64::from_le_bytes(random_bytes()?)), ..History::default() })
    }

    pub fn to_text(&self) -> String {
        let mut out = format!("id {}\n", self.id);
        if self.standby {
            out += "standby\n";
        }
        if let Some(at) = &self.promoted {
            out += &format!("promoted {at}\n");
        }
        self.from.iter().for_each(|(id, at)| out += &format!("from {id} {at:016x}\n"));
        out
    }

    pub fn of_text(text: &str) -> Option<History> {
        let mut h = History::default();
        for line in text.lines() {
            let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
            match word {
                "id" if is_id(rest) => rest.clone_into(&mut h.id),
                "standby" => h.standby = true,
                "promoted" => h.promoted = Some(rest.to_owned()),
                "from" => {
                    let (id, at) = rest.split_once(' ').filter(|(id, _)| is_id(id))?;
                    h.from.push((id.to_owned(), u64::from_str_radix(at, 16).ok()?));
                }
                _ => return None,
            }
        }
        (!h.id.is_empty()).then_some(h)
    }

    /// The history of a data directory, if it has one of its own.
    pub fn read(dir: &Path) -> Res<Option<History>> {
        match fs::read_to_string(dir.join(FILE)) {
            Ok(text) => match History::of_text(&text) {
                Some(h) => Ok(Some(h)),
                None => Err(pg_err("XX001", format!("the file \"{}\" is damaged", dir.join(FILE).display()))),
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub fn write(&self, dir: &Path) -> io::Result<()> {
        write_durable(&dir.join(FILE), self.to_text().as_bytes())
    }

    /// Was the WAL of history `id` part of this one until position `at`?
    pub fn has(&self, id: &str, at: u64) -> bool {
        self.id == id || self.from.iter().any(|(old, end)| old == id && at <= *end)
    }

    /// The history that goes on from this one at position `at`, when a copy becomes a server of its own.
    pub fn branch(&self, at: u64, now: String) -> Res<History> {
        let mut h = History { promoted: Some(now), ..History::begin()? };
        h.from.push((self.id.clone(), at));
        // What an older one has beyond this position is not part of it.
        h.from.extend(self.from.iter().map(|(id, end)| (id.clone(), (*end).min(at))));
        Ok(h)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::testing::TempDir;

    #[test]
    fn histories() {
        let dir = TempDir::create();
        assert_eq!(History::read(&dir.0).unwrap(), None);
        let a = History::begin().unwrap();
        let copy = History { standby: true, ..a.clone() };
        copy.write(&dir.0).unwrap();
        assert_eq!(History::read(&dir.0).unwrap().unwrap(), copy);
        let b = copy.branch(500, "now".into()).unwrap();
        assert!(!b.standby && b.id != a.id && b.has(&a.id, 500) && !b.has(&a.id, 501) && b.has(&b.id, 900));
        let c = b.branch(400, "later".into()).unwrap();
        assert!(c.has(&a.id, 400) && !c.has(&a.id, 401) && c.has(&b.id, 400) && !a.has(&c.id, 0));
        assert_eq!(History::of_text(&c.to_text()).unwrap(), c);
        for bad in ["", "standby\n", "id x\n", "id 0123456789abcdef\nfrom 0123456789abcdef\n", "what\n"] {
            assert_eq!(History::of_text(bad), None, "{bad}");
        }
        fs::write(dir.0.join(FILE), "?").unwrap();
        assert_eq!(History::read(&dir.0).unwrap_err().code, "XX001");
    }
}
