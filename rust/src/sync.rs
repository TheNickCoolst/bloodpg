//! Locks around shared data.
//!
//! A bug in reading or calculating panics, and the session turns that into an error of its statement. But if a thread
//! panics while it holds a lock for writing, the data behind it may be half changed. Nobody may see that, so the next
//! one to ask for the lock ends the process. The next start repeats the WAL: everything confirmed is there, and
//! nothing half done.

use std::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

fn half_changed() -> ! {
    use std::io::Write;
    let text =
        b"PANIC: a thread failed while it was changing shared data; ending the process, the next start recovers\n";
    let _ = std::io::stderr().write_all(text);
    std::process::abort()
}

#[inline]
pub fn lock<T: ?Sized>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|_| half_changed())
}

#[inline]
pub fn read<T: ?Sized>(m: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    m.read().unwrap_or_else(|_| half_changed())
}

#[inline]
pub fn write<T: ?Sized>(m: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    m.write().unwrap_or_else(|_| half_changed())
}
