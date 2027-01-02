//! Threads for parallel scans. They are started once and wait for work, because starting them for every query would
//! take longer than most queries.
//!
//! Work is a range of numbers that the participating threads take one after the other. The caller takes part, so work
//! gets done even if all threads are busy, and work inside of work cannot block itself.

use std::any::Any;
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, PoisonError};

use crate::monitor::{self, Cell};
use crate::zone::{self, Local};

/// Something other threads can help with.
trait Help: Send + Sync {
    fn help(&self);
}

struct Pool {
    queue: Mutex<VecDeque<Arc<dyn Help>>>,
    wake: Condvar,
    width: usize,
}

static POOL: LazyLock<Pool> = LazyLock::new(|| {
    let width = std::thread::available_parallelism().map_or(1, usize::from);
    for i in 1..width {
        // With fewer threads everything still works, only slower.
        let _ = std::thread::Builder::new().name(format!("scan-{i}")).spawn(worker);
    }
    Pool { queue: Mutex::default(), wake: Condvar::new(), width }
});

/// The data behind these locks is consistent at any time, so a panic elsewhere does not matter.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Threads that can work at the same time.
pub fn width() -> usize {
    POOL.width
}

fn worker() {
    loop {
        let mut queue = lock(&POOL.queue);
        let work = loop {
            match queue.pop_front() {
                Some(w) => break w,
                None => queue = POOL.wake.wait(queue).unwrap_or_else(PoisonError::into_inner),
            }
        };
        // Waking one thread takes a while: whoever is awake helps with that.
        let more = queue.len();
        drop(queue);
        for _ in 0..more.min(2) {
            POOL.wake.notify_one();
        }
        work.help();
    }
}

struct State<B, F> {
    /// What to do; taken away when everything is done, so that nothing outlives the call.
    tools: Option<Arc<F>>,
    parts: Vec<B>,
    active: usize,
    panic: Option<Box<dyn Any + Send>>,
}

/// Gives the next number that nobody has taken.
type Next<'a> = &'a dyn Fn() -> Option<usize>;

struct Work<B, F> {
    next: AtomicUsize,
    n: usize,
    /// The session that wants it, and how it reads and shows times.
    cell: Option<Arc<Cell>>,
    times: Local,
    state: Mutex<State<B, F>>,
    idle: Condvar,
}

impl<B: Send, F: Fn(Next) -> Option<B> + Send + Sync> Help for Work<B, F> {
    fn help(&self) {
        let tools = {
            let mut s = lock(&self.state);
            let Some(t) = s.tools.clone() else { return };
            s.active += 1;
            t
        };
        let before = (zone::enter(self.times.clone()), monitor::enter(self.cell.clone()));
        let next = || Some(self.next.fetch_add(1, Ordering::Relaxed)).filter(|i| *i < self.n);
        let done = catch_unwind(AssertUnwindSafe(|| tools(&next)));
        zone::enter(before.0);
        monitor::enter(before.1);
        drop(tools);
        let mut s = lock(&self.state);
        match done {
            Ok(part) => s.parts.extend(part),
            Err(p) => {
                self.next.store(self.n, Ordering::Relaxed);
                s.panic = Some(p);
            }
        }
        s.active -= 1;
        if s.active == 0 {
            self.idle.notify_one();
        }
    }
}

/// Up to `ways` threads take the numbers below `n` one after the other. Each begins with `init()`, passes that to `step`
/// with every number, and makes the result of it with `finish`. Returns those of all threads, in no order. A panic in
/// there continues here.
pub fn fold<A: 'static, B: Send + 'static>(
    n: usize,
    ways: usize,
    init: impl Fn() -> A + Send + Sync + 'static,
    step: impl Fn(&mut A, usize) + Send + Sync + 'static,
    finish: impl Fn(A) -> B + Send + Sync + 'static,
) -> Vec<B> {
    let ways = ways.min(n);
    if ways <= 1 {
        let mut a = init();
        (0..n).for_each(|i| step(&mut a, i));
        return vec![finish(a)];
    }
    let tools = Arc::new(move |next: Next| {
        // Who comes too late has nothing to do.
        let first = next()?;
        let mut a = init();
        step(&mut a, first);
        while let Some(i) = next() {
            step(&mut a, i);
        }
        Some(finish(a))
    });
    let state = State { tools: Some(tools), parts: Vec::with_capacity(ways), active: 0, panic: None };
    let (next, cell, times) = (AtomicUsize::new(0), monitor::current(), zone::current());
    let work = Arc::new(Work { next, n, cell, times, state: Mutex::new(state), idle: Condvar::new() });
    {
        let mut queue = lock(&POOL.queue);
        queue.extend((1..ways).map(|_| Arc::clone(&work) as Arc<dyn Help>));
    }
    POOL.wake.notify_one();
    if ways > 2 {
        POOL.wake.notify_one();
    }
    work.help();
    let mut s = lock(&work.state);
    s.tools = None;
    while s.active > 0 {
        s = work.idle.wait(s).unwrap_or_else(PoisonError::into_inner);
    }
    if let Some(p) = s.panic.take() {
        drop(s);
        resume_unwind(p);
    }
    std::mem::take(&mut s.parts)
}

/// `f` of every number below `n`, in their order, calculated by up to `ways` threads.
pub fn map<U: Send + 'static>(n: usize, ways: usize, f: impl Fn(usize) -> U + Send + Sync + 'static) -> Vec<U> {
    let mut all: Vec<(usize, U)> =
        fold(n, ways, Vec::new, move |out, i| out.push((i, f(i))), |out| out).into_iter().flatten().collect();
    all.sort_unstable_by_key(|x| x.0);
    all.into_iter().map(|x| x.1).collect()
}

/// Where part `k` of `parts` begins when `n` things are divided evenly.
#[inline]
pub fn share_start(n: usize, parts: usize, k: usize) -> usize {
    n / parts * k + n % parts * k / parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn results_come_in_order_and_captures_are_released() {
        let data = Arc::new((0..10_000u64).collect::<Vec<_>>());
        for ways in [1, 2, 7, 64] {
            let d = Arc::clone(&data);
            let out = map(100, ways, move |k| d[k * 100..(k + 1) * 100].iter().sum::<u64>());
            assert_eq!(out.len(), 100);
            assert_eq!(out[3], (300..400).sum());
            assert_eq!(out.iter().sum::<u64>(), 49_995_000);
            // Nothing of the call is left, although some threads may not have begun yet.
            assert_eq!(Arc::strong_count(&data), 1);
        }
    }

    #[test]
    fn work_inside_of_work() {
        let out = map(50, 50, |i| map(50, 50, move |j| i * j).into_iter().sum::<usize>());
        assert_eq!(out.iter().sum::<usize>(), 1225 * 1225);
    }

    #[test]
    fn a_panic_reaches_the_caller_and_the_pool_goes_on() {
        for _ in 0..20 {
            let r = catch_unwind(|| map(1000, 16, |i| if i == 700 { panic!("seven hundred") } else { i }));
            assert_eq!(*r.unwrap_err().downcast::<&str>().unwrap(), "seven hundred");
        }
        assert_eq!(map(1000, 16, |i| i).len(), 1000);
    }

    #[test]
    fn shares_cover_everything() {
        for (n, parts) in [(64, 7), (5, 8), (0, 3), (100, 1)] {
            assert_eq!(share_start(n, parts, 0), 0);
            assert_eq!(share_start(n, parts, parts), n);
            assert!((0..parts).all(|k| share_start(n, parts, k) <= share_start(n, parts, k + 1)));
        }
    }
}
