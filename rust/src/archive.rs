//! The continuous archive below `--backup-dir`: with a backup and the WAL since then, a database can be restored to any
//! second, on another machine if need be.
//!
//! ```text
//! wal/<timeline>-<position>.seg     the WAL from <position> on, byte for byte
//! wal/<timeline>-<position>.times   `<µs since 1970> <position>`: by then the WAL up to <position> was on the disk
//! bloodpg-<time>/origin             `<timeline> <position>`: where the WAL of this backup goes on
//! ```
//!
//! A timeline is one history of a database. A data directory that was restored or copied, or whose WAL does not go on
//! where the archive ends, begins a new one, so that the archive never mixes two histories. Only what is durable in the
//! data directory is archived: the archive is never ahead of it.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::backup;
use crate::cli::nap;
use crate::database::Database;
use crate::disk::{self, write_durable};
use crate::error::{PgError, Res, pg_err};
use crate::fail;
use crate::hash::Map;
use crate::live::random_bytes;
use crate::persist::{CHECKPOINT, WAL_FILE, read_wal};
use crate::server::log_line;
use crate::session::now_us;
use crate::sync::lock;
use crate::wal::HEAD;

/// Time between two copies: the most that is lost together with the data directory.
const EVERY: Duration = Duration::from_secs(1);
const RETRY: Duration = Duration::from_secs(10);
/// Size from which on the next copy begins a new file.
const SEGMENT: u64 = 64 << 20;
const PIECE: u64 = 16 << 20;
/// Where a backup says to which timeline it belongs.
pub const ORIGIN: &str = "origin";

fn wal_dir(root: &Path) -> PathBuf {
    root.join("wal")
}

fn file_of(root: &Path, timeline: &str, start: u64, ext: &str) -> PathBuf {
    wal_dir(root).join(format!("{timeline}-{start:016x}.{ext}"))
}

fn hex(s: &str) -> Option<u64> {
    let digits = s.len() == 16 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if digits { u64::from_str_radix(s, 16).ok() } else { None }
}

struct Segment {
    timeline: String,
    start: u64,
    len: u64,
}

/// All segments by timeline and position.
fn segments(root: &Path) -> io::Result<Vec<Segment>> {
    let (dir, mut out) = (wal_dir(root), Vec::new());
    if !dir.exists() {
        return Ok(out);
    }
    for e in fs::read_dir(&dir)? {
        let e = e?;
        let name = e.file_name();
        let name = name.to_string_lossy();
        let parts = name.strip_suffix(".seg").and_then(|n| n.split_once('-'));
        let Some((timeline, start)) = parts.and_then(|(t, s)| hex(t).and(hex(s)).map(|n| (t, n))) else { continue };
        out.push(Segment { timeline: timeline.to_owned(), start, len: e.metadata()?.len() });
    }
    out.sort_by(|a, b| (&a.timeline, a.start).cmp(&(&b.timeline, b.start)));
    Ok(out)
}

/// The end of the valid records in a segment, and the last of them. What is behind it is cut off: a copy was interrupted
/// there.
fn check_segment(path: &Path) -> io::Result<(u64, Vec<u8>)> {
    let f = OpenOptions::new().read(true).write(true).open(path)?;
    let size = f.metadata()?.len();
    let (mut at, mut last) = (0, Vec::new());
    while let Some((raw, records)) = read_wal(&f, &mut at, size)? {
        if let Some(r) = records.last() {
            last = raw[r.body.start - HEAD..r.body.end].to_vec();
        }
    }
    if at < size {
        f.set_len(at)?;
        f.sync_all()?;
    }
    Ok((at, last))
}

/// Copies the WAL of one timeline.
struct Archiver {
    timeline: String,
    /// The WAL before this position is in the archive.
    shipped: u64,
    /// The file that grows: the position with which it begins, and its size.
    start: u64,
    len: u64,
}

fn root(db: &Database) -> io::Result<&Path> {
    db.options.backup_dir.as_deref().ok_or_else(|| io::Error::other("there is no --backup-dir"))
}

impl Archiver {
    /// Go on where the archive ends, or begin a new timeline.
    fn attach(db: &Database) -> io::Result<Archiver> {
        let root = root(db)?;
        fs::create_dir_all(wal_dir(root))?;
        let Some(dir) = &db.dir else { return Err(io::Error::other("there is no data directory")) };
        let mark = dir.join("timeline");
        let head = db.wal.position();
        let known = fs::read_to_string(&mark).unwrap_or_default().trim_ascii().to_owned();
        if hex(&known).is_some()
            && let Some(s) = segments(root)?.into_iter().rfind(|s| s.timeline == known)
        {
            let (len, last) = check_segment(&file_of(root, &known, s.start, "seg"))?;
            let shipped = s.start + len;
            let mut same = shipped <= head;
            // The last record in the archive has to be the one that this database wrote there.
            if same && !last.is_empty() {
                let own = db.wal.read(shipped - last.len() as u64, shipped)?;
                same = own.is_empty() || own == last;
            }
            if same && shipped < head {
                same = !db.wal.read(shipped, shipped + 1)?.is_empty();
            }
            if same {
                return Ok(Archiver { timeline: known, shipped, start: s.start, len });
            }
        }
        let id = u64::from_le_bytes(random_bytes().map_err(|e| io::Error::other(e.message))?);
        let a = Archiver { timeline: format!("{id:016x}"), shipped: head, start: head, len: 0 };
        // The first file marks where the timeline begins, even if nothing is ever written to it.
        a.open_segment(root)?;
        write_durable(&mark, format!("{}\n", a.timeline).as_bytes())?;
        Ok(a)
    }

    fn open_segment(&self, root: &Path) -> io::Result<()> {
        for ext in ["times", "seg"] {
            write_durable(&file_of(root, &self.timeline, self.start, ext), b"")?;
        }
        Ok(())
    }

    /// Go on or begin, and see to it that the timeline has a backup to start from: without one its WAL is worth nothing.
    fn begin(db: &Database) -> io::Result<Archiver> {
        let a = Archiver::attach(db)?;
        lock(&db.archive).timeline.clone_from(&a.timeline);
        let root = root(db)?;
        let ours = |b: &String| read_origin(&root.join(b)).is_some_and(|(t, _)| t == a.timeline);
        if !backup::finished(root)?.iter().any(ours) {
            backup::make(db).map_err(|e| io::Error::other(e.message))?;
        }
        Ok(a)
    }

    /// Copy everything that is durable by now. False: the data directory does not have the WAL any more that comes next.
    fn ship(&mut self, db: &Database) -> io::Result<bool> {
        let root = root(db)?;
        let to = db.wal.flush()?;
        // Everything before `to` had happened by this time.
        let now = now_us();
        if self.shipped < to {
            if self.len >= SEGMENT {
                (self.start, self.len) = (self.shipped, 0);
                self.open_segment(root)?;
            }
            let f = OpenOptions::new().write(true).open(file_of(root, &self.timeline, self.start, "seg"))?;
            while self.shipped < to {
                let part = db.wal.read(self.shipped, to.min(self.shipped + PIECE))?;
                if part.is_empty() {
                    f.sync_all()?;
                    return Ok(false);
                }
                f.write_all_at(&part, self.len)?;
                self.len += part.len() as u64;
                self.shipped += part.len() as u64;
            }
            f.sync_all()?;
            let times = OpenOptions::new().write(true).open(file_of(root, &self.timeline, self.start, "times"))?;
            let line = format!("{now} {}\n", self.shipped);
            times.write_all_at(line.as_bytes(), times.metadata()?.len())?;
            times.sync_all()?;
        }
        db.wal.set_archived(self.shipped);
        let mut s = lock(&db.archive);
        s.copies += 1;
        s.last_us = now;
        Ok(true)
    }
}

/// Keep other servers out: they would write into the same files.
fn take(db: &Database) -> io::Result<Option<File>> {
    let dir = wal_dir(root(db)?);
    fs::create_dir_all(&dir)?;
    let path = dir.join("archive.lock");
    let f = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(e)) => Err(e),
    }
}

/// Archive until the server ends.
pub fn run(db: &Database) {
    // What comes from another server is archived there, until this one decides for itself.
    if db.follow.is_active() {
        while db.follow.is_active() {
            if nap(db, RETRY / 10) {
                return;
            }
        }
        db.wal.set_archived(0);
    }
    let mut failing = false;
    let mut failed = |e: &io::Error, on: bool| {
        if on && !failing {
            log_line(&format!("cannot archive the WAL: {e}; the WAL is kept, next attempt in 10 s"));
        } else if !on && failing {
            log_line("the archive works again");
        }
        failing = on;
    };
    let fine = io::Error::other("");
    while !db.is_stopping() {
        let _lock = match take(db) {
            Ok(Some(l)) => l,
            Ok(None) => {
                log_line("another server uses the archive: nothing is archived");
                nap(db, RETRY);
                continue;
            }
            Err(e) => {
                failed(&e, true);
                nap(db, RETRY);
                continue;
            }
        };
        let mut a: Option<Archiver> = None;
        while !db.is_stopping() {
            let known = lock(&db.archive).timeline.clone();
            let mut step = || -> io::Result<bool> {
                if a.is_none() {
                    let new = Archiver::begin(db)?;
                    if new.timeline != known {
                        let dir = wal_dir(root(db)?);
                        log_line(&format!("archiving the WAL to {}, timeline {}", dir.display(), new.timeline));
                    }
                    a = Some(new);
                }
                a.as_mut().map_or(Ok(true), |a| a.ship(db))
            };
            match step() {
                Ok(true) => {
                    failed(&fine, false);
                    nap(db, EVERY);
                }
                // Attaching again finds out that the archive cannot go on, and begins a new timeline.
                Ok(false) => a = None,
                Err(e) => {
                    a = None;
                    {
                        let mut s = lock(&db.archive);
                        s.failures += 1;
                        s.failed_us = now_us();
                    }
                    failed(&e, true);
                    nap(db, RETRY);
                }
            }
        }
    }
}

/// The last copy, when nobody writes any more.
pub fn rest(db: &Database) {
    if db.follow.is_active() {
        return;
    }
    let done = || -> io::Result<bool> {
        let Some(_lock) = take(db)? else { return Ok(true) };
        Archiver::begin(db)?.ship(db)
    };
    if !matches!(done(), Ok(true)) {
        log_line("the last part of the WAL is not in the archive; it is kept for the next start");
    }
}

// ---- backups in the archive

/// Timeline and position of a backup; `None` for one that was made without the archive.
pub fn read_origin(dir: &Path) -> Option<(String, u64)> {
    let text = fs::read_to_string(dir.join(ORIGIN)).ok()?;
    let (timeline, at) = text.trim_ascii().split_once(' ')?;
    hex(timeline)?;
    Some((timeline.to_owned(), hex(at)?))
}

pub fn write_origin(dir: &Path, timeline: &str, at: u64) -> io::Result<()> {
    write_durable(&dir.join(ORIGIN), format!("{timeline} {at:016x}\n").as_bytes())
}

/// Remove the WAL before the oldest backup that is left of each timeline, and timelines without any.
pub fn prune(root: &Path, backups: &[String], current: &str) -> io::Result<()> {
    let mut oldest: Map<String, u64> = Map::default();
    for (t, at) in backups.iter().filter_map(|b| read_origin(&root.join(b))) {
        oldest.entry(t).and_modify(|o| *o = at.min(*o)).or_insert(at);
    }
    for s in segments(root)? {
        let gone = match oldest.get(&s.timeline) {
            Some(at) => s.start + s.len <= *at,
            None => s.timeline != current,
        };
        // The last one of the current timeline is still being written.
        if gone && (s.timeline != current || s.len >= SEGMENT) {
            for ext in ["seg", "times"] {
                match fs::remove_file(file_of(root, &s.timeline, s.start, ext)) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                    _ => {}
                }
            }
        }
    }
    Ok(())
}

// ---- restoring

/// The lines of a file with times.
fn times(root: &Path, s: &Segment) -> Vec<(i64, u64)> {
    let text = fs::read_to_string(file_of(root, &s.timeline, s.start, "times")).unwrap_or_default();
    let line = |l: &str| l.split_once(' ').and_then(|(us, at)| Some((us.parse().ok()?, at.parse().ok()?)));
    text.lines().filter_map(line).collect()
}

/// Build the data directory `target` from the archive: the newest backup that is not too new, and the WAL from there on.
/// A server that starts on it repeats that WAL as after a crash. Returns a line that says what was done.
pub fn restore(root: &Path, target: &Path, until: Option<i64>) -> Res<String> {
    let bad = |text: String| -> PgError { pg_err("58P01", text) };
    let io =
        |e: io::Error| bad(format!("could not read \"{}\" or write \"{}\": {e}", root.display(), target.display()));
    if target.exists() && fs::read_dir(target).map_err(io)?.next().is_some() {
        fail!("58P01", "\"{}\" is not empty: restore into a new directory", target.display());
    }
    let latest = until.map(backup::name_at);
    let all = backup::finished(root).map_err(io)?;
    let Some(base) = all.iter().rfind(|b| latest.as_ref().is_none_or(|l| *b <= l)) else {
        let when = if until.is_some() { " from before that time" } else { "" };
        fail!("58P01", "\"{}\" has no backup{when}", root.display());
    };
    let from = root.join(base);
    make_private(target).map_err(io)?;
    fs::copy(from.join(CHECKPOINT), target.join(CHECKPOINT)).map_err(io)?;
    File::open(target.join(CHECKPOINT)).and_then(|f| f.sync_all()).map_err(io)?;
    let Some((timeline, at)) = read_origin(&from) else {
        return Ok(format!("restored backup {base}; it was made without the archive, so nothing after it is included"));
    };
    let mine: Vec<Segment> = segments(root).map_err(io)?.into_iter().filter(|s| s.timeline == timeline).collect();
    let stop = match until {
        None => u64::MAX,
        // The last position that was on the disk by then.
        Some(u) => mine.iter().flat_map(|s| times(root, s)).filter(|t| t.0 <= u).map(|t| t.1).fold(at, u64::max),
    };
    // Everything goes into one file that begins at the position of the backup.
    let wal = target.join(WAL_FILE);
    write_durable(&wal, b"").map_err(io)?;
    let out = OpenOptions::new().write(true).open(&wal).map_err(io)?;
    let mut done = at;
    for s in mine.iter().filter(|s| s.start + s.len > at) {
        if done >= stop {
            break;
        }
        if s.start > done {
            let at = crate::catalog::lsn_text(done);
            fail!("58P01", "the archive has a hole after position {at}: a file of timeline {timeline} is missing");
        }
        let f = File::open(file_of(root, &timeline, s.start, "seg")).map_err(io)?;
        let end = (s.start + s.len).min(stop);
        while done < end {
            let mut buf = vec![0; (end - done).min(PIECE) as usize];
            f.read_exact_at(&mut buf, done - s.start).map_err(io)?;
            out.write_all_at(&buf, done - at).map_err(io)?;
            done += buf.len() as u64;
        }
    }
    out.sync_all().map_err(io)?;
    disk::sync_dir(target).map_err(io)?;
    let newer = newer_history(root, &timeline, until).map_err(io)?;
    let end = crate::catalog::lsn_text(done);
    Ok(format!("restored backup {base} and {} bytes of WAL up to position {end}{newer}", done - at))
}

/// A directory that only its owner can enter.
fn make_private(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

/// A warning if the archive goes on in another timeline that has no backup yet: then this is not the last state.
fn newer_history(root: &Path, used: &str, until: Option<i64>) -> io::Result<String> {
    let all = backup::finished(root)?;
    let based: Vec<String> = all.iter().filter_map(|b| read_origin(&root.join(b))).map(|o| o.0).collect();
    let all = segments(root)?;
    let last = |s: &Segment| times(root, s).last().map_or(0, |t| t.0);
    let ours = all.iter().filter(|s| s.timeline == used).map(last).max().unwrap_or(0);
    let newer = all.iter().find(|s| {
        let t = last(s);
        s.timeline != used && !based.contains(&s.timeline) && t > ours && until.is_none_or(|u| u >= t)
    });
    Ok(newer.map_or(String::new(), |s| {
        format!(
            "\nbloodpg: WARNING: this is not the latest state: the archive has newer WAL (timeline {}) without a backup \
             to start from",
            s.timeline
        )
    }))
}
