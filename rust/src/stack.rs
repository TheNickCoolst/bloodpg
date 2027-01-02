//! How deep statements may be nested. Running out of stack would end the process, so everything that calls itself
//! asks here first, like `check_stack_depth()` in PostgreSQL.

use std::cell::Cell;

use crate::error::{Res, pg_err};

/// Stack of the threads that run statements. Only what is used takes memory.
pub const SIZE: usize = 32 << 20;
/// So much of it may be in use when something goes one level deeper.
const LIMIT: usize = 24 << 20;
/// For threads that were not started with [`SIZE`], such as those of tests.
const SMALL_LIMIT: usize = 1 << 20;

thread_local! {
    /// Address near the beginning of the stack, and the limit from there.
    static BASE: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
}

/// An address in the current stack frame.
#[inline(never)]
fn here() -> usize {
    let x = 0u8;
    std::ptr::addr_of!(x) as usize
}

/// Call this first in a thread with a stack of [`SIZE`].
pub fn begin() {
    BASE.set((here(), LIMIT));
}

/// An error if the stack is nearly used up.
#[inline]
pub fn check() -> Res<()> {
    let at = here();
    let (base, limit) = BASE.get();
    if base == 0 {
        BASE.set((at, SMALL_LIMIT));
        return Ok(());
    }
    // The stack grows downwards.
    if base.saturating_sub(at) > limit {
        return Err(pg_err("54001", "stack depth limit exceeded: the statement is nested too deeply"));
    }
    Ok(())
}

/// Run something in a thread with a large stack and wait for it.
pub fn with_large_stack<T: Send>(f: impl FnOnce() -> T + Send) -> std::io::Result<T> {
    std::thread::scope(|s| {
        let t = std::thread::Builder::new().stack_size(SIZE).spawn_scoped(s, || {
            begin();
            f()
        })?;
        t.join().map_or_else(|p| std::panic::resume_unwind(p), Ok)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn down(n: usize) -> Res<usize> {
        check()?;
        let x = std::hint::black_box([n; 32]);
        Ok(down(n + 1)?.max(x[3]))
    }

    #[test]
    fn endless_recursion_is_an_error() {
        assert_eq!(down(0).unwrap_err().code, "54001");
        assert_eq!(with_large_stack(|| down(0)).unwrap().unwrap_err().code, "54001");
    }
}
