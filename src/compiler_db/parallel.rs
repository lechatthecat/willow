//! Bounded scoped evaluation of independent work over immutable inputs.
//! Results are returned in input order. No worker owns mutable database state.
use std::sync::Mutex;

// Keep the number of simultaneously live bodies bounded independently of input
// size. The serial path does not freeze symbols, allocate a queue, or spawn.
const MAX_WORKERS: usize = 8;
#[cfg(test)]
thread_local! {
    static TEST_WORKERS: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

pub(crate) fn workers() -> usize {
    #[cfg(test)]
    if let Some(workers) = TEST_WORKERS.with(std::cell::Cell::get) {
        return workers;
    }
    static WORKERS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *WORKERS.get_or_init(|| {
        willow_abi::settings::worker_count()
            .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, usize::from))
            .min(MAX_WORKERS)
    })
}

#[cfg(test)]
pub(crate) fn with_workers<R>(workers: usize, run: impl FnOnce() -> R) -> R {
    struct Restore(Option<usize>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_WORKERS.with(|slot| slot.set(self.0));
        }
    }
    let _restore = Restore(TEST_WORKERS.with(|slot| slot.replace(Some(workers.max(1)))));
    run()
}

pub(crate) fn map<T: Send, R: Send>(items: Vec<T>, compute: impl Fn(T) -> R + Sync) -> Vec<R> {
    if workers() <= 1 || items.len() <= 1 {
        return items.into_iter().map(compute).collect();
    }
    map_after(
        items.into_iter().map(|item| (item, None)).collect(),
        compute,
    )
}

/// Each optional predecessor must appear earlier in input order. Scheduling
/// visits each node/edge once; workers never block on queued prerequisites.
pub(crate) fn map_after<T: Send, R: Send>(
    items: Vec<(T, Option<usize>)>,
    compute: impl Fn(T) -> R + Sync,
) -> Vec<R> {
    for (index, (_, parent)) in items.iter().enumerate() {
        assert!(
            parent.is_none_or(|parent| parent < index),
            "query prerequisite must precede its dependent"
        );
    }
    let workers = workers().min(items.len());
    if workers <= 1 {
        return items.into_iter().map(|(item, _)| compute(item)).collect();
    }
    struct Queue<T> {
        items: Vec<Option<T>>,
        ready: std::collections::VecDeque<usize>,
        remaining: usize,
        cancelled: bool,
    }
    let len = items.len();
    let mut children = vec![Vec::new(); len];
    let mut ready = std::collections::VecDeque::new();
    let mut values = Vec::with_capacity(len);
    for (index, (item, parent)) in items.into_iter().enumerate() {
        if let Some(parent) = parent {
            children[parent].push(index);
        } else {
            ready.push_back(index);
        }
        values.push(Some(item));
    }
    // A single chain has no parallel work. Avoid creating idle workers.
    let branch_width = ready.len()
        + children
            .iter()
            .map(|c| c.len().saturating_sub(1))
            .sum::<usize>();
    let workers = workers.min(branch_width);
    if workers <= 1 {
        return values
            .into_iter()
            .map(|item| compute(item.expect("owned query input")))
            .collect();
    }
    let queue = Mutex::new(Queue {
        items: values,
        ready,
        remaining: len,
        cancelled: false,
    });
    let changed = std::sync::Condvar::new();
    let frozen = crate::semantic::ids::SymbolInterner::current().freeze_for_workers();
    let symbols = frozen.symbols();
    let observed = crate::query_stats::worker_observation();
    let results = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let (queue, changed, children, compute, symbols) =
                (&queue, &changed, &children, &compute, &symbols);
            handles.push(scope.spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let owner = symbols.enter();
                    let _symbols = owner.enter();
                    let stats = crate::query_stats::Session::worker(observed);
                    let mut results = Vec::new();
                    loop {
                        let task = {
                            let mut state = queue.lock().expect("query work queue poisoned");
                            loop {
                                if state.cancelled || state.remaining == 0 {
                                    break None;
                                }
                                if let Some(index) = state.ready.pop_front() {
                                    break Some((
                                        index,
                                        state.items[index].take().expect("queued query input"),
                                    ));
                                }
                                state = changed.wait(state).expect("query work queue poisoned");
                            }
                        };
                        let Some((index, item)) = task else {
                            break;
                        };
                        results.push((index, compute(item)));
                        let mut state = queue.lock().expect("query work queue poisoned");
                        state.remaining -= 1;
                        state.ready.extend(children[index].iter().copied());
                        changed.notify_all();
                    }
                    (results, stats.finish_worker())
                }));
                if outcome.is_err() {
                    queue
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .cancelled = true;
                    changed.notify_all();
                }
                outcome
            }));
        }
        handles
            .into_iter()
            .map(|handle| handle.join())
            .collect::<Vec<_>>()
    });
    let mut ordered: Vec<Option<R>> = std::iter::repeat_with(|| None).take(len).collect();
    for result in results {
        let (items, stats) = match result {
            Ok(Ok(result)) => result,
            Ok(Err(panic)) | Err(panic) => std::panic::resume_unwind(panic),
        };
        crate::query_stats::merge_worker(stats);
        for (index, result) in items {
            ordered[index] = Some(result);
        }
    }
    ordered
        .into_iter()
        .map(|value| value.expect("worker returned every query result"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc, Barrier,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn parallel_queries_overlap_and_return_input_order() {
        with_workers(2, || {
            let barrier = Barrier::new(2);
            let result = map(vec![0, 1], |index| {
                barrier.wait();
                index + 40
            });
            assert_eq!(result, [40, 41]);
        });
    }

    #[test]
    fn parallel_queries_visit_each_node_once_on_chains_and_fanout() {
        for size in [16, 64, 256] {
            for workers in [1, 2, 4] {
                for chain in [false, true] {
                    with_workers(workers, || {
                        let seen: Vec<_> = (0..size).map(|_| AtomicUsize::new(0)).collect();
                        let input = (0..size)
                            .map(|index| {
                                (
                                    index,
                                    if index == 0 {
                                        None
                                    } else {
                                        Some(if chain { index - 1 } else { 0 })
                                    },
                                )
                            })
                            .collect();
                        let result = map_after(input, |index| {
                            if index != 0 {
                                assert_eq!(
                                    seen[if chain { index - 1 } else { 0 }].load(Ordering::Acquire),
                                    1
                                );
                            }
                            assert_eq!(seen[index].fetch_add(1, Ordering::AcqRel), 0);
                            index
                        });
                        assert_eq!(result, (0..size).collect::<Vec<_>>());
                        assert_eq!(
                            seen.iter()
                                .map(|n| n.load(Ordering::Acquire))
                                .sum::<usize>(),
                            size
                        );
                    });
                }
            }
        }
    }

    #[test]
    fn parallel_queries_cancel_waiting_dependents_and_restore_symbols_after_panic() {
        with_workers(2, || {
            let symbol = crate::semantic::ids::FunctionId::free("before_parallel_panic");
            let result = std::panic::catch_unwind(|| {
                map_after(vec![(0, None), (1, Some(0)), (2, Some(0))], |index| {
                    assert_ne!(index, 0, "cancel dependent schedule");
                    index
                })
            });
            assert!(result.is_err());
            assert_eq!(symbol.name().as_ref(), "before_parallel_panic");
            assert_eq!(
                crate::semantic::ids::FunctionId::free("after_parallel_panic")
                    .name()
                    .as_ref(),
                "after_parallel_panic"
            );
        });
    }

    #[test]
    fn parallel_queries_share_symbol_identity_without_interning_or_copying() {
        with_workers(2, || {
            let symbol = crate::semantic::ids::FunctionId::free("parallel_symbol");
            let barrier = Arc::new(Barrier::new(2));
            let results = map(vec![symbol, symbol], |id| {
                barrier.wait();
                (id, id.name())
            });
            assert_eq!(results[0].0, results[1].0);
            assert!(Arc::ptr_eq(&results[0].1, &results[1].1));
            assert_eq!(results[0].0, symbol);
        });
    }

    #[test]
    fn parallel_queries_reject_worker_interning_and_allow_coordinator_recovery() {
        with_workers(2, || {
            assert!(
                std::panic::catch_unwind(|| map(vec![0, 1], |_| {
                    crate::semantic::ids::FunctionId::free("forbidden_worker_symbol")
                }))
                .is_err()
            );
            let id = crate::semantic::ids::FunctionId::free("coordinator_recovered");
            assert_eq!(id.name().as_ref(), "coordinator_recovered");
        });
    }

    #[test]
    fn parallel_queries_preserve_observation_and_empty_and_single_paths() {
        with_workers(2, || {
            let _stats = crate::query_stats::Session::start(true, false);
            let barrier = Barrier::new(2);
            map(vec![0, 1], |_| {
                barrier.wait();
                crate::query_stats::add(crate::query_stats::Counter::ClassLayout, 1);
            });
            assert_eq!(
                crate::query_stats::count(crate::query_stats::Counter::ClassLayout),
                2
            );
            assert!(map::<i32, i32>(vec![], |n| n).is_empty());
            assert_eq!(map(vec![42], |n| n), [42]);
        });
    }
}
