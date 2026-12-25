//! Doing many things of the same kind on many threads.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

/// How many threads there are: many more than most machines have CPUs, because most of them wait for
/// the disk, and an SSD is faster the more it has to do, up to about this many reads.
const THREADS: usize = 64;

/// Call `each` with the numbers from 0 to `count`, on many threads, until `deadline`. Each thread
/// makes something with `prepare` that it passes to all of its calls. Returns what `each`
/// returned, in the order of the numbers; after the deadline, only for the first numbers.
pub fn map<S, T: Send>(count: usize, deadline: Option<Instant>, prepare: impl Fn() -> S + Sync, each: impl Fn(&mut S, usize) -> T + Sync) -> Vec<T> {
    let next = AtomicUsize::new(0);
    let work = || {
        let mut prepared = prepare();
        let mut results = Vec::new();
        while deadline.is_none_or(|deadline| Instant::now() < deadline) {
            let index = next.fetch_add(1, Ordering::Relaxed);
            if index >= count {
                break;
            }
            results.push((index, each(&mut prepared, index)));
        }
        results
    };
    let mut results: Vec<(usize, T)> = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..THREADS.min(count)).map(|_| scope.spawn(work)).collect();
        threads.into_iter().flat_map(|thread| thread.join().expect("the thread didn't panic")).collect()
    });
    results.sort_unstable_by_key(|&(index, _)| index);
    results.into_iter().map(|(_, result)| result).collect()
}
