//! Files that are complete or not there at all.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

/// Behind the name of a file that is being written. A crash can leave one behind.
const TEMPORARY: &str = ".blood-tmp-";

/// Make new and renamed files of a directory durable.
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

/// A file that appears under its name when it is complete. Dropped before that, it leaves nothing behind.
pub struct AtomicFile {
    file: File,
    /// Empty once the file has its name.
    temporary: PathBuf,
    target: PathBuf,
}

impl AtomicFile {
    pub fn create(target: &Path) -> io::Result<AtomicFile> {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let name = target.file_name().unwrap_or_default().to_string_lossy();
        let n = COUNT.fetch_add(1, Ordering::Relaxed);
        let temporary = target.with_file_name(format!(".{name}{TEMPORARY}{}-{n}", std::process::id()));
        let file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temporary)?;
        Ok(AtomicFile { file, temporary, target: target.to_owned() })
    }

    pub fn write(&mut self, data: &[u8]) -> io::Result<()> {
        self.file.write_all(data)
    }

    /// Give the file its name, durably.
    pub fn commit(mut self) -> io::Result<()> {
        self.file.sync_all()?;
        fs::rename(&self.temporary, &self.target)?;
        self.temporary = PathBuf::new();
        sync_dir(self.target.parent().unwrap_or(Path::new("/")))
    }
}

impl Drop for AtomicFile {
    fn drop(&mut self) {
        if !self.temporary.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.temporary);
        }
    }
}

/// Write a whole file durably.
pub fn write_durable(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut f = AtomicFile::create(path)?;
    f.write(data)?;
    f.commit()
}

/// Remove what a crash left behind while one of these files was written.
pub fn remove_leftovers(dir: &Path, names: &[&str]) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if names
            .iter()
            .any(|n| name.strip_prefix('.').and_then(|r| r.strip_prefix(n)).is_some_and(|r| r.starts_with(TEMPORARY)))
        {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// Refuse a file with secrets that other users of this machine can read.
pub fn check_private(path: &Path) -> crate::error::Res<()> {
    let Ok(m) = fs::metadata(path) else { crate::fail!("58P01", "cannot read \"{}\"", path.display()) };
    let me = fs::metadata("/proc/self").map_or(m.uid(), |m| m.uid());
    // A file of root may belong to a group that this server is in, as tools for certificates leave it.
    let others = if m.uid() == me { 0o077 } else { 0o037 };
    if m.mode() & others != 0 {
        crate::fail!("F0000", "\"{}\" can be read by other users of this machine: chmod 600", path.display());
    }
    Ok(())
}

/// Size of a file, `None` if there is none.
pub fn size(path: &Path) -> io::Result<Option<u64>> {
    match fs::metadata(path) {
        Ok(m) => Ok(Some(m.len())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
pub mod testing {
    use super::*;

    /// A directory for a test, removed afterwards.
    pub struct TempDir(pub PathBuf);

    impl TempDir {
        pub fn create() -> TempDir {
            static COUNT: AtomicU32 = AtomicU32::new(0);
            let n = COUNT.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("bloodpg-test-{}-{n}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::TempDir;
    use super::*;

    #[test]
    fn files_are_complete_or_absent() {
        let dir = TempDir::create();
        let path = dir.0.join("x");
        write_durable(&path, b"one").unwrap();
        let mut f = AtomicFile::create(&path).unwrap();
        f.write(b"tw").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"one");
        drop(f);
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
        fs::write(dir.0.join(".x.blood-tmp-1-1"), b"").unwrap();
        fs::write(dir.0.join(".y.blood-tmp-1-1"), b"").unwrap();
        remove_leftovers(&dir.0, &["x"]).unwrap();
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 2);
        assert_eq!((size(&path).unwrap(), size(&dir.0.join("z")).unwrap()), (Some(3), None));
    }
}
