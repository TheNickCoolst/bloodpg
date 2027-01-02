//! Backups below `--backup-dir`: one directory `bloodpg-20270131T020000` each, which is a complete data directory.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::archive;
use crate::database::Database;
use crate::datetime::{DAY_US, civil_from_days, parse_timestamp};
use crate::disk;
use crate::error::{Res, pg_err};
use crate::fail;
use crate::persist::CHECKPOINT;
use crate::server::log_line;
use crate::session::now_us;
use crate::sync::lock;

const PREFIX: &str = "bloodpg-";

/// The name of a backup that was made at this time.
pub fn name_at(us: i64) -> String {
    let (y, m, d) = civil_from_days(us.div_euclid(DAY_US));
    let s = us.rem_euclid(DAY_US) / 1_000_000;
    format!("{PREFIX}{y:04}{m:02}{d:02}T{:02}{:02}{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// Is this a name as [`name_at`] makes them? Nothing else below the directory is ours.
fn is_name(s: &str) -> bool {
    s.strip_prefix(PREFIX).is_some_and(|t| {
        t.len() == 15 && t.bytes().enumerate().all(|(i, b)| if i == 8 { b == b'T' } else { b.is_ascii_digit() })
    })
}

fn directory(db: &Database) -> Res<&Path> {
    match &db.options.backup_dir {
        Some(d) => Ok(d),
        None => fail!("42501", "BACKUP needs a server started with --backup-dir"),
    }
}

/// Write a backup of the database as of now. Returns its directory and size.
pub fn make(db: &Database) -> Res<(PathBuf, u64)> {
    let root = directory(db)?;
    // Two in the same second would have the same name: wait for the next one.
    let free = || Some(root.join(name_at(now_us()))).filter(|d| !d.exists());
    let dir = (0..30).find_map(|i| {
        if i > 0 {
            std::thread::sleep(Duration::from_millis(100));
        }
        free()
    });
    let Some(dir) = dir else { fail!("58P02", "a backup with this name already exists") };
    let shown = dir.display();
    let cannot = |e: &dyn std::fmt::Display| pg_err("58030", format!("could not write the backup to \"{shown}\": {e}"));
    let (size, at) = db.backup(&dir).map_err(|e| cannot(&e.message))?;
    let timeline = lock(&db.archive).timeline.clone();
    if db.options.archive && !timeline.is_empty() {
        archive::write_origin(&dir, &timeline, at).map_err(|e| cannot(&e))?;
    }
    disk::sync_dir(root).map_err(|e| cannot(&e))?;
    Ok((dir, size))
}

/// Finished backups, oldest first, and those that a crash or a full disk has left unfinished.
fn list(root: &Path) -> io::Result<(Vec<String>, Vec<String>)> {
    let (mut done, mut broken) = (Vec::new(), Vec::new());
    if !root.exists() {
        return Ok((done, broken));
    }
    for e in fs::read_dir(root)? {
        let Ok(name) = e?.file_name().into_string() else { continue };
        if is_name(&name) {
            if root.join(&name).join(CHECKPOINT).exists() { done.push(name) } else { broken.push(name) }
        }
    }
    done.sort();
    Ok((done, broken))
}

/// When the newest finished backup was made, in microseconds since 1970.
pub fn newest(root: &Path) -> Option<i64> {
    let name = finished(root).ok()?.pop()?;
    let t = name.strip_prefix(PREFIX)?;
    let part = |from: usize, to: usize| t.get(from..to).unwrap_or("");
    let text = [part(0, 4), "-", part(4, 6), "-", part(6, 8), " ", part(9, 11), ":", part(11, 13), ":", part(13, 15)];
    parse_timestamp(text.concat().as_bytes(), true)
}

pub fn finished(root: &Path) -> io::Result<Vec<String>> {
    Ok(list(root)?.0)
}

/// Is it time for the next automatic backup? Those made by hand count, and so do those from before a restart.
fn is_due(db: &Database) -> bool {
    let (Some(every), Some(root)) = (db.options.backup_every, &db.options.backup_dir) else { return false };
    // The archive makes the first backup of a timeline itself.
    if db.options.archive && lock(&db.archive).timeline.is_empty() {
        return false;
    }
    let limit = name_at(now_us() - every.as_micros() as i64);
    finished(root).map_or(true, |all| all.last().is_none_or(|last| *last <= limit))
}

/// Make a backup if it is time for one. False: that did not work.
pub fn automatic(db: &Database) -> bool {
    if !is_due(db) {
        return true;
    }
    match make(db) {
        Ok((dir, size)) => log_line(&format!("backup written to {}, {size} bytes", dir.display())),
        Err(e) => {
            log_line(&format!("automatic backup failed: {}; next attempt in 10 minutes", e.message));
            return false;
        }
    }
    // Only after a new one is there.
    match prune(db) {
        Ok(gone) => gone.iter().for_each(|n| log_line(&format!("old backup {n} removed"))),
        Err(e) => log_line(&format!("cannot remove old backups: {e}")),
    }
    true
}

/// Remove all but the newest backups. One that holds anything besides the backup itself has been used as a data directory
/// and stays. Returns what was removed.
fn prune(db: &Database) -> io::Result<Vec<String>> {
    let Some(root) = &db.options.backup_dir else { return Ok(Vec::new()) };
    let (mut done, mut gone) = list(root)?;
    let keep = db.options.backup_keep;
    gone.extend(done.drain(..done.len().saturating_sub(keep)));
    let mut out = Vec::new();
    for name in gone {
        let dir = root.join(&name);
        let mut ours = true;
        for e in fs::read_dir(&dir)? {
            let n = e?.file_name();
            let n = n.to_string_lossy();
            ours &= n == CHECKPOINT || n == archive::ORIGIN || n.starts_with(&format!(".{CHECKPOINT}."));
        }
        if ours {
            fs::remove_dir_all(&dir)?;
            out.push(name);
        }
    }
    if db.options.archive {
        archive::prune(root, &finished(root)?, &lock(&db.archive).timeline.clone())?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(name_at(1_801_360_800_000_000 + 999_999), "bloodpg-20270131T020000");
        assert!(is_name("bloodpg-20270131T020000"));
        for bad in ["bloodpg-20270131T02000", "bloodpg-20270131x020000", "other-20270131T020000", "bloodpg-"] {
            assert!(!is_name(bad), "{bad}");
        }
        let dir = crate::disk::testing::TempDir::create();
        assert_eq!(newest(&dir.0), None);
        for (at, whole) in
            [(1_801_360_800_000_000, true), (1_801_360_700_000_000, true), (1_801_360_900_000_000, false)]
        {
            let d = dir.0.join(name_at(at));
            fs::create_dir(&d).unwrap();
            if whole {
                fs::write(d.join(CHECKPOINT), b"").unwrap();
            }
        }
        assert_eq!(newest(&dir.0), Some(1_801_360_800_000_000));
    }
}
