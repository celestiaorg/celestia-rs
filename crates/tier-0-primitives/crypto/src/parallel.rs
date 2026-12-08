//! Order-preserving parallel checks for signature batches.

/// Below this many items, checking them on one thread is cheaper than
/// starting threads.
pub const PARALLEL_MIN: usize = 16;

/// A batch check ([`first_failure_batched`]) is given at least this many
/// items: for one item the single check is the cheaper one.
pub const BATCH_MIN: usize = 2;

/// The index of the first item of `items` (in order) for which `ok` is
/// false. With [`PARALLEL_MIN`] or more items and more than one CPU, the
/// items are split into contiguous chunks checked on [`pool`] (started
/// once, never shared with other work), and
/// the lowest failing index is returned: the same answer as a sequential
/// scan, for a pure `ok`. Workers share the lowest failure found so far
/// and stop before an item past it, so an early failure still ends the
/// work promptly (at most one more check per thread), as a sequential scan
/// does. A panic in a check is re-raised, never taken for success.
pub fn first_failure<T: Sync>(items: &[T], ok: impl Fn(&T) -> bool + Sync) -> Option<usize> {
    run(items, &ok, None::<&fn(&[T]) -> bool>)
}

/// [`first_failure`] with a cheaper check for several items at once:
/// `all_ok(part)` may be true only if `ok` is true for every item of
/// `part` (it may be false for any reason). Each chunk of at least
/// [`BATCH_MIN`] items (all the items, when they are checked on one
/// thread) is first given to `all_ok`; if that passes, its items are not
/// checked one by one. Otherwise the chunk is scanned with `ok`, as
/// [`first_failure`] does, so the answer is still the sequential scan's.
/// An early failure ends the work after at most one more batch per thread.
pub fn first_failure_batched<T: Sync>(
    items: &[T],
    ok: impl Fn(&T) -> bool + Sync,
    all_ok: impl Fn(&[T]) -> bool + Sync,
) -> Option<usize> {
    run(items, &ok, Some(&all_ok))
}

fn run<T: Sync>(
    items: &[T],
    ok: &(impl Fn(&T) -> bool + Sync),
    all_ok: Option<&(impl Fn(&[T]) -> bool + Sync)>,
) -> Option<usize> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let passes_batch =
        |part: &[T]| part.len() >= BATCH_MIN && all_ok.is_some_and(|all_ok| all_ok(part));
    let threads = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let pool = match pool() {
        Some(pool) if items.len() >= PARALLEL_MIN && threads >= 2 => pool,
        _ if passes_batch(items) => return None,
        _ => return items.iter().position(|item| !ok(item)),
    };
    let chunks = threads.min(items.len() / (PARALLEL_MIN / 2)).max(1);
    let size = items.len().div_ceil(chunks);
    let first = AtomicUsize::new(usize::MAX);
    let (first, passes_batch) = (&first, &passes_batch);
    // `scope_fifo` returns when every chunk is done and re-raises a
    // chunk's panic. FIFO order starts the lowest chunk first (rayon's
    // default runs the last one spawned first), so an early failure is
    // found as soon as with one thread per chunk.
    pool.scope_fifo(|scope| {
        for (c, part) in items.chunks(size).enumerate() {
            scope.spawn_fifo(move |_| {
                // A lower item already failed: nothing here can win.
                if c * size > first.load(Ordering::Relaxed) || passes_batch(part) {
                    return;
                }
                for (i, item) in part.iter().enumerate() {
                    let index = c * size + i;
                    if index > first.load(Ordering::Relaxed) {
                        return;
                    }
                    if !ok(item) {
                        first.fetch_min(index, Ordering::Relaxed);
                        return;
                    }
                }
            });
        }
    });
    let found = first.load(Ordering::Relaxed);
    (found != usize::MAX).then_some(found)
}

/// The worker pool for signature checks: one thread per CPU (whatever
/// `RAYON_NUM_THREADS` says), named
/// `sig-check-N`, started on first use. It is separate from rayon's global
/// pool, which other code in the node uses (the Fibre server's erasure
/// coding), so a commit check never queues behind that work. `None` if the
/// threads cannot be started; checks then run on the calling thread.
fn pool() -> Option<&'static rayon::ThreadPool> {
    static POOL: std::sync::LazyLock<Option<rayon::ThreadPool>> = std::sync::LazyLock::new(|| {
        // Sized from the CPU count, as `first_failure` splits the work;
        // left to rayon, `RAYON_NUM_THREADS` would set it.
        let threads = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("sig-check-{i}"))
            .build()
            .ok()
    });
    POOL.as_ref()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_a_sequential_scan() {
        for len in [0usize, 1, 15, 16, 17, 40, 100, 1000] {
            let items: Vec<usize> = (0..len).collect();
            for bad in [
                vec![],
                vec![0],
                vec![len.saturating_sub(1)],
                vec![7, 3],
                vec![len / 2, len / 3 + 1],
            ] {
                let ok = |i: &usize| !bad.contains(i);
                assert_eq!(
                    first_failure(&items, ok),
                    items.iter().position(|i| !ok(i)),
                    "len {len} bad {bad:?}"
                );
            }
        }
    }

    /// An early failure stops the other workers: far fewer checks than
    /// items, as with a sequential scan that stops at the failure.
    #[test]
    fn an_early_failure_stops_the_work() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let items: Vec<usize> = (0..10_000).collect();
        let checks = AtomicUsize::new(0);
        let found = first_failure(&items, |i| {
            checks.fetch_add(1, Ordering::Relaxed);
            // Slow enough that the other workers see the failure.
            std::thread::sleep(std::time::Duration::from_micros(200));
            *i != 0
        });
        assert_eq!(found, Some(0));
        let threads = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        assert!(
            checks.load(Ordering::Relaxed) <= 2 * threads + 2,
            "{checks:?}"
        );
    }

    /// Checks run on the fixed `sig-check-N` threads: calls do not start
    /// threads of their own (verifying every block's commit did, at a
    /// cost of one thread start per CPU per commit), and no other work
    /// shares them.
    #[test]
    fn calls_reuse_the_same_worker_threads() {
        use std::collections::HashSet;
        use std::sync::Mutex;
        let threads = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        if threads < 2 {
            return;
        }
        let items: Vec<usize> = (0..256).collect();
        let seen = Mutex::new(HashSet::new());
        for _ in 0..50 {
            assert_eq!(
                first_failure(&items, |_| {
                    let me = std::thread::current();
                    assert!(me.name().is_some_and(|n| n.starts_with("sig-check-")));
                    seen.lock().unwrap().insert(me.id());
                    true
                }),
                None
            );
        }
        let seen = seen.into_inner().unwrap().len();
        assert!(seen <= threads, "{seen} threads for {threads} CPUs");
    }

    /// With a batch check, the answer is still the sequential scan's, for
    /// every length (one thread and many) and failure position.
    #[test]
    fn batched_matches_a_sequential_scan() {
        for len in [0usize, 1, 2, 15, 16, 17, 40, 100, 1000] {
            let items: Vec<usize> = (0..len).collect();
            for bad in [
                vec![],
                vec![0],
                vec![len.saturating_sub(1)],
                vec![7, 3],
                vec![len / 2, len / 3 + 1],
            ] {
                let ok = |i: &usize| !bad.contains(i);
                assert_eq!(
                    first_failure_batched(&items, ok, |part| part.iter().all(ok)),
                    items.iter().position(|i| !ok(i)),
                    "len {len} bad {bad:?}"
                );
                // A batch check that never passes only costs time.
                assert_eq!(
                    first_failure_batched(&items, ok, |_| false),
                    items.iter().position(|i| !ok(i)),
                    "len {len} bad {bad:?}"
                );
            }
        }
    }

    /// Items that pass their batch check are not checked one by one, every
    /// item is in exactly one batch, and a batch has at least
    /// [`BATCH_MIN`] items.
    #[test]
    fn a_passing_batch_skips_the_single_checks() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        for len in [2usize, 9, 16, 100, 1000] {
            let items: Vec<usize> = (0..len).collect();
            let (singles, batched) = (AtomicUsize::new(0), AtomicUsize::new(0));
            let found = first_failure_batched(
                &items,
                |_| {
                    singles.fetch_add(1, Ordering::Relaxed);
                    true
                },
                |part| {
                    assert!(part.len() >= BATCH_MIN);
                    batched.fetch_add(part.len(), Ordering::Relaxed);
                    true
                },
            );
            assert_eq!(found, None);
            assert_eq!(singles.load(Ordering::Relaxed), 0, "len {len}");
            assert_eq!(batched.load(Ordering::Relaxed), len, "len {len}");
        }
        // One item: no batch.
        assert_eq!(
            first_failure_batched(&[7usize], |_| false, |_| panic!("batch of one")),
            Some(0)
        );
    }

    #[test]
    #[should_panic(expected = "batch boom")]
    fn a_panicking_batch_check_is_re_raised() {
        let items: Vec<usize> = (0..64).collect();
        first_failure_batched(
            &items,
            |_| true,
            |part| {
                assert!(!part.contains(&50), "batch boom");
                true
            },
        );
    }

    #[test]
    #[should_panic(expected = "boom")]
    fn a_panicking_check_is_re_raised() {
        let items: Vec<usize> = (0..64).collect();
        first_failure(&items, |i| {
            assert!(*i != 50, "boom");
            true
        });
    }
}
