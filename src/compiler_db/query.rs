//! Memoized evaluation with per-key ownership and session-local wait tracking.
//! Query bodies run without table, cell, statistics, or wait-graph locks.
use anyhow::Result;
use std::{
    collections::HashMap,
    fmt::Debug,
    hash::Hash,
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread::ThreadId,
    time::Instant,
};

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

enum State<V> {
    Empty,
    Computing(u64),
    Ready(Arc<V>),
    Failed(String),
}
struct Cell<V> {
    state: Mutex<State<V>>,
    changed: Condvar,
}
impl<V> Default for Cell<V> {
    fn default() -> Self {
        Self {
            state: Mutex::new(State::Empty),
            changed: Condvar::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QueryStats {
    pub calls: usize,
    pub hits: usize,
    pub computations: usize,
    pub compute_ns: u128,
    pub max_depth: usize,
    /// Successful [`QueryTable::ready`] reads: reuse of a completed result by
    /// a frozen reader, which records neither a call nor a hit.
    pub frozen_reads: usize,
    pub validations: usize,
    pub green_validations: usize,
    pub recomputations: usize,
    pub green_after_recompute: usize,
    pub changed_results: usize,
    pub dependency_reads: usize,
    pub dependency_edges: usize,
    pub durability_shortcuts: usize,
    pub invalidation_nodes: usize,
    pub invalidation_edges: usize,
}

pub struct QueryTable<K, V> {
    context: QueryContext,
    states: Mutex<HashMap<K, Arc<Cell<V>>>>,
    name: &'static str,
    stats: Mutex<QueryStats>,
}

/// Related tables must share a context, including when called on different
/// workers. Each wait references a computation generation, never just a thread:
/// completion invalidates incoming edges before that thread can start more work.
#[derive(Clone, Default)]
pub struct QueryContext {
    graph: Arc<Mutex<WaitGraph>>,
    #[cfg(test)]
    wait_changed: Arc<Condvar>,
}
#[derive(Default)]
struct WaitGraph {
    next: u64,
    owners: HashMap<u64, ThreadId>,
    stacks: HashMap<ThreadId, Vec<(u64, String)>>,
    waits: HashMap<ThreadId, u64>,
}
impl WaitGraph {
    fn begin(&mut self, thread: ThreadId, label: String) -> (u64, usize) {
        self.next = self
            .next
            .checked_add(1)
            .expect("query generations exhausted");
        let id = self.next;
        self.owners.insert(id, thread);
        let stack = self.stacks.entry(thread).or_default();
        stack.push((id, label));
        (id, stack.len())
    }
    fn cycle(&self, thread: ThreadId, mut id: u64, requested: &str) -> Option<String> {
        let mut waits = Vec::new();
        loop {
            let &owner = self.owners.get(&id)?;
            waits.push((owner, id));
            if owner == thread {
                break;
            }
            id = *self.waits.get(&owner)?;
        }
        let mut path = Vec::new();
        if waits.len() == 1 {
            if let Some(stack) = self.stacks.get(&thread) {
                path.extend(stack.iter().map(|(_, label)| label.clone()));
            }
            path.push(requested.to_owned());
        } else {
            // Materialize a witness only after finding a cycle. Each wait
            // targets a computation, possibly an ancestor of its owner's leaf.
            for (owner, target) in waits {
                if let Some(stack) = self.stacks.get(&owner) {
                    path.extend(
                        stack
                            .iter()
                            .skip_while(|(id, _)| *id != target)
                            .map(|(_, label)| label.clone()),
                    );
                }
            }
            // The closing worker is scheduling-dependent; canonical rotation
            // makes the diagnostic independent of which wait closes the ring.
            let first = path
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| a.cmp(b))
                .map(|(index, _)| index)
                .expect("cycle witness");
            path.rotate_left(first);
            path.push(path[0].clone());
        }
        Some(format!(
            "E0800: compiler query cycle: {}",
            path.join(" -> ")
        ))
    }
    fn finish(&mut self, thread: ThreadId, id: u64) {
        self.owners.remove(&id);
        let stack = self.stacks.get_mut(&thread).expect("active query stack");
        assert_eq!(stack.pop().map(|frame| frame.0), Some(id));
        if stack.is_empty() {
            self.stacks.remove(&thread);
        }
    }
}

impl<K, V> Default for QueryTable<K, V> {
    fn default() -> Self {
        Self::named("query")
    }
}
impl<K, V> QueryTable<K, V> {
    pub(crate) fn set_context(&mut self, context: &QueryContext) {
        self.context = context.clone();
    }
    /// Drop a structural pass's memoized values once its last consumer has
    /// finished. The retained evaluator owns its own immutable result roots.
    pub(super) fn release_completed(&self) {
        let mut states = lock(&self.states);
        debug_assert!(
            states
                .values()
                .all(|cell| matches!(*lock(&cell.state), State::Ready(_)))
        );
        *states = HashMap::new();
    }
    pub fn named(name: &'static str) -> Self {
        Self::in_context(name, &QueryContext::default())
    }
    pub fn in_context(name: &'static str, context: &QueryContext) -> Self {
        Self {
            context: context.clone(),
            states: Mutex::default(),
            name,
            stats: Mutex::default(),
        }
    }
}
impl<K: Clone + Eq + Hash + Debug, V> QueryTable<K, V> {
    pub(crate) fn seed(&self, key: K, value: V) {
        self.seed_shared(key, Arc::new(value));
    }
    pub(crate) fn seed_shared(&self, key: K, value: Arc<V>) {
        let mut states = lock(&self.states);
        assert!(!states.contains_key(&key));
        states.insert(
            key,
            Arc::new(Cell {
                state: Mutex::new(State::Ready(value)),
                changed: Condvar::new(),
            }),
        );
    }
    pub fn stats(&self) -> QueryStats {
        *lock(&self.stats)
    }
    pub fn ready(&self, key: &K) -> Option<Arc<V>> {
        super::tracked::assert_frozen_read();
        let cell = lock(&self.states).get(key).cloned()?;
        let value = match &*lock(&cell.state) {
            State::Ready(value) => Arc::clone(value),
            _ => return None,
        };
        lock(&self.stats).frozen_reads += 1;
        crate::query_stats::query_frozen_read(self.name);
        Some(value)
    }
    pub fn is_ready(&self, key: &K) -> bool {
        super::tracked::assert_frozen_read();
        lock(&self.states)
            .get(key)
            .is_some_and(|cell| matches!(*lock(&cell.state), State::Ready(_)))
    }
    pub fn query(&self, key: K, compute: impl FnOnce() -> Result<V>) -> Result<Arc<V>> {
        crate::compiler_stack::run_ready(self.query_async(key, async { compute() }))
    }
    /// Compiler continuations stay on their evaluating thread. No mutex guard
    /// is retained across an await; cancellation releases ownership and wakes
    /// waiters, one of which can retry the cancelled computation.
    pub(crate) async fn query_async(
        &self,
        key: K,
        compute: impl std::future::Future<Output = Result<V>>,
    ) -> Result<Arc<V>> {
        super::tracked::assert_frozen_read();
        lock(&self.stats).calls += 1;
        crate::query_stats::query_call(self.name);
        let cell = lock(&self.states).entry(key.clone()).or_default().clone();
        let thread = std::thread::current().id();
        let (id, depth, label) = {
            let mut state = lock(&cell.state);
            loop {
                match &*state {
                    State::Ready(value) => {
                        lock(&self.stats).hits += 1;
                        crate::query_stats::query_hit(self.name);
                        return Ok(Arc::clone(value));
                    }
                    State::Failed(error) => {
                        lock(&self.stats).hits += 1;
                        crate::query_stats::query_hit(self.name);
                        anyhow::bail!("{error}");
                    }
                    State::Computing(id) => {
                        let mut graph = lock(&self.context.graph);
                        let label = format!("{}({key:?})", self.name);
                        if let Some(error) = graph.cycle(thread, *id, &label) {
                            anyhow::bail!("{error}");
                        }
                        graph.waits.insert(thread, *id);
                        #[cfg(test)]
                        self.context.wait_changed.notify_all();
                        drop(graph);
                        state = cell
                            .changed
                            .wait(state)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        lock(&self.context.graph).waits.remove(&thread);
                    }
                    State::Empty => {
                        let label = format!("{}({key:?})", self.name);
                        let (id, depth) = lock(&self.context.graph).begin(thread, label.clone());
                        *state = State::Computing(id);
                        break (id, depth, label);
                    }
                }
            }
        };
        struct Guard<'a, V> {
            cell: &'a Cell<V>,
            context: &'a QueryContext,
            stats: &'a Mutex<QueryStats>,
            name: &'static str,
            label: String,
            thread: ThreadId,
            id: u64,
            started: Option<Instant>,
            depth: usize,
            _thread: std::marker::PhantomData<std::rc::Rc<()>>,
        }
        impl<V> Drop for Guard<'_, V> {
            fn drop(&mut self) {
                let elapsed = self
                    .started
                    .map_or(0, |started| started.elapsed().as_nanos());
                lock(self.stats).compute_ns += elapsed;
                crate::query_stats::query_exit(self.name, self.depth, elapsed, |write| {
                    write(&self.label)
                });
                let mut state = lock(&self.cell.state);
                lock(&self.context.graph).finish(self.thread, self.id);
                if matches!(*state, State::Computing(_)) {
                    *state = State::Empty;
                }
                self.cell.changed.notify_all();
            }
        }
        let guard = Guard {
            cell: &cell,
            context: &self.context,
            stats: &self.stats,
            name: self.name,
            label,
            thread,
            id,
            started: crate::query_stats::timing_enabled().then(Instant::now),
            depth,
            _thread: std::marker::PhantomData,
        };
        {
            let mut stats = lock(&self.stats);
            stats.computations += 1;
            stats.max_depth = stats.max_depth.max(depth);
        }
        crate::query_stats::query_enter(self.name, depth, |write| write(&guard.label));
        match compute.await {
            Ok(value) => {
                let value = Arc::new(value);
                *lock(&cell.state) = State::Ready(Arc::clone(&value));
                Ok(value)
            }
            Err(error) => {
                *lock(&cell.state) = State::Failed(format!("{error:#}"));
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn waiters(context: &QueryContext, count: usize) {
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        let mut graph = lock(&context.graph);
        while graph.waits.len() < count {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "query wait registration timed out");
            graph = context
                .wait_changed
                .wait_timeout(graph, remaining)
                .unwrap()
                .0;
        }
    }

    #[test]
    fn concurrent_same_key_is_computed_once_and_waiters_share_the_value() {
        let table = Arc::new(QueryTable::named("shared"));
        let (started, ready) = std::sync::mpsc::channel();
        let (release, resume) = std::sync::mpsc::channel();
        let owner = {
            let table = table.clone();
            std::thread::spawn(move || {
                table
                    .query(1, || {
                        started.send(()).unwrap();
                        resume.recv().unwrap();
                        Ok(42)
                    })
                    .unwrap()
            })
        };
        ready
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap();
        assert!(table.ready(&1).is_none());
        assert!(!table.is_ready(&1));
        let readers: Vec<_> = (0..4)
            .map(|_| {
                let table = table.clone();
                std::thread::spawn(move || {
                    table.query(1, || panic!("duplicate evaluation")).unwrap()
                })
            })
            .collect();
        waiters(&table.context, readers.len());
        release.send(()).unwrap();
        let value = owner.join().unwrap();
        for reader in readers {
            assert!(Arc::ptr_eq(&value, &reader.join().unwrap()));
        }
        assert_eq!(table.stats().computations, 1);
        assert_eq!(table.stats().hits, 4);
        assert!(lock(&table.context.graph).waits.is_empty());
    }

    #[test]
    fn concurrent_distinct_keys_overlap_without_holding_the_table_lock() {
        let table = Arc::new(QueryTable::named("independent"));
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let (tx, rx) = std::sync::mpsc::channel();
        let handles: Vec<_> = (0..2)
            .map(|key| {
                let (table, barrier, tx) = (table.clone(), barrier.clone(), tx.clone());
                std::thread::spawn(move || {
                    let result = table.query(key, || {
                        barrier.wait();
                        Ok(key)
                    });
                    tx.send(result).unwrap();
                })
            })
            .collect();
        for _ in 0..2 {
            rx.recv_timeout(std::time::Duration::from_secs(10))
                .unwrap()
                .unwrap();
        }
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(table.stats().max_depth, 1);
    }

    #[test]
    fn concurrent_cycles_across_two_and_three_threads_and_tables_fail() {
        for count in [2, 3] {
            let context = QueryContext::default();
            let tables = Arc::new(
                (0..count)
                    .map(|_| QueryTable::in_context("cycle", &context))
                    .collect::<Vec<_>>(),
            );
            let barrier = Arc::new(std::sync::Barrier::new(count));
            let (tx, rx) = std::sync::mpsc::channel();
            let handles: Vec<_> = (0..count)
                .map(|index| {
                    let (tables, barrier, tx) = (tables.clone(), barrier.clone(), tx.clone());
                    std::thread::spawn(move || {
                        let result = tables[index].query(index, || {
                            barrier.wait();
                            tables[(index + 1) % count]
                                .query((index + 1) % count, || Ok(0))
                                .map(|value| *value)
                        });
                        tx.send(result.unwrap_err().to_string()).unwrap();
                    })
                })
                .collect();
            for _ in 0..count {
                let error = rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
                assert!(error.contains("E0800"), "{error}");
                let mut labels: Vec<_> =
                    (0..count).map(|index| format!("cycle({index})")).collect();
                labels.push("cycle(0)".into());
                assert_eq!(
                    error,
                    format!("E0800: compiler query cycle: {}", labels.join(" -> "))
                );
                for index in 0..count {
                    assert!(error.contains(&format!("cycle({index})")), "{error}");
                }
            }
            for handle in handles {
                handle.join().unwrap();
            }
            let graph = lock(&context.graph);
            assert!(graph.stacks.is_empty() && graph.waits.is_empty() && graph.owners.is_empty());
        }
    }

    #[test]
    fn concurrent_failure_is_memoized_and_panic_releases_waiting_retry() {
        for panic in [false, true] {
            let table = Arc::new(QueryTable::named("failure"));
            let (tx, rx) = std::sync::mpsc::channel();
            let (release, resume) = std::sync::mpsc::channel();
            let owner = {
                let table = table.clone();
                std::thread::spawn(move || {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        table.query(0, || -> Result<i32> {
                            tx.send(()).unwrap();
                            resume.recv().unwrap();
                            assert!(!panic, "cancel owner");
                            anyhow::bail!("stable failure")
                        })
                    }))
                })
            };
            rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
            let reader = {
                let table = table.clone();
                std::thread::spawn(move || table.query(0, || Ok(42)))
            };
            waiters(&table.context, 1);
            release.send(()).unwrap();
            let result = reader.join().unwrap();
            if panic {
                assert_eq!(*result.unwrap(), 42);
                assert!(owner.join().unwrap().is_err());
            } else {
                assert!(result.unwrap_err().to_string().contains("stable failure"));
                assert!(owner.join().unwrap().unwrap().is_err());
            }
            assert!(lock(&table.context.graph).waits.is_empty());
        }
    }

    #[test]
    fn completed_wait_generation_does_not_attach_to_reused_thread() {
        let thread = std::thread::current().id();
        let other = std::thread::spawn(|| std::thread::current().id())
            .join()
            .unwrap();
        let mut graph = WaitGraph::default();
        let (old, _) = graph.begin(other, "old".into());
        graph.waits.insert(thread, old);
        graph.finish(other, old);
        let (new, _) = graph.begin(other, "new".into());
        graph.waits.insert(other, new);
        assert!(graph.cycle(thread, old, "completed").is_none());
    }

    #[test]
    fn cancelled_async_query_can_be_retried_without_a_false_cycle() {
        use std::future::Future;
        let table = QueryTable::named("cancelled");
        let mut future = Box::pin(table.query_async(1, std::future::pending::<Result<i32>>()));
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(future.as_mut().poll(&mut context).is_pending());
        drop(future);
        assert_eq!(*table.query(1, || Ok(42)).unwrap(), 42);
        assert!(lock(&table.context.graph).stacks.is_empty());
    }

    #[test]
    fn independent_query_contexts_do_not_share_depth_or_cycle_paths() {
        let outer = QueryTable::named("outer");
        let inner = QueryTable::named("inner");
        outer
            .query(1, || {
                let error = inner
                    .query(2, || inner.query(2, || Ok(0)).map(|v| *v))
                    .unwrap_err();
                assert!(error.to_string().contains("inner(2) -> inner(2)"));
                assert!(!error.to_string().contains("outer"));
                assert_eq!(lock(&outer.context.graph).stacks.len(), 1);
                Ok(42)
            })
            .unwrap();
        assert_eq!(outer.stats().max_depth, 1);
        assert_eq!(inner.stats().max_depth, 1);
        assert!(lock(&outer.context.graph).stacks.is_empty());
        assert!(lock(&inner.context.graph).stacks.is_empty());
    }

    #[test]
    fn independent_query_contexts_run_concurrently_and_recover_from_panics() {
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let workers: Vec<_> = (0..2)
            .map(|value| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let table = QueryTable::named("worker");
                    table
                        .query(0, || {
                            barrier.wait();
                            Ok(value)
                        })
                        .unwrap();
                    assert!(
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            table.query(1, || -> Result<i32> { panic!("cancel") })
                        }))
                        .is_err()
                    );
                    assert_eq!(*table.query(1, || Ok(value + 10)).unwrap(), value + 10);
                    assert_eq!(table.stats().max_depth, 1);
                    assert!(lock(&table.context.graph).stacks.is_empty());
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
    }

    fn nested_query(
        table: &QueryTable<usize, usize>,
        depth: usize,
        fail: bool,
    ) -> crate::compiler_stack::Continuation<'_, Result<Arc<usize>>> {
        // SAFETY: each future retains and directly awaits its child continuation.
        unsafe {
            crate::compiler_stack::Continuation::new(async move {
                table
                    .query_async(depth, async {
                        if depth == 0 {
                            assert!(!fail, "query leaf panic");
                            Ok(1)
                        } else {
                            Ok(*nested_query(table, depth - 1, fail).await? + 1)
                        }
                    })
                    .await
            })
        }
    }

    #[test]
    fn continuation_queries_keep_linear_counts_and_unwind_guards() {
        std::thread::Builder::new()
            .stack_size(512 * 1024)
            .spawn(|| {
                for depth in [16, 64, 256] {
                    let table = QueryTable::default();
                    assert!(
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            crate::compiler_stack::run(nested_query(&table, depth, true))
                        }))
                        .is_err()
                    );
                    assert!(lock(&table.context.graph).stacks.is_empty());
                    assert!(
                        lock(&table.states)
                            .values()
                            .all(|cell| matches!(*lock(&cell.state), State::Empty))
                    );
                    assert_eq!(
                        *crate::compiler_stack::run(nested_query(&table, depth, false)).unwrap(),
                        depth + 1
                    );
                    assert_eq!(
                        *table.query(depth, || panic!("must reuse")).unwrap(),
                        depth + 1
                    );
                    let stats = table.stats();
                    assert_eq!(stats.computations, 2 * (depth + 1));
                    assert_eq!(stats.hits, 1);
                    assert_eq!(stats.max_depth, depth + 1);
                    assert!(lock(&table.context.graph).stacks.is_empty());
                    println!(
                        "query depth={depth} computations={} hits={} max_depth={}",
                        stats.computations, stats.hits, stats.max_depth
                    );
                }
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn reuses_success_failure_and_reports_cycles() {
        let table = QueryTable::default();
        for _ in 0..10 {
            assert_eq!(*table.query(1, || Ok(42)).unwrap(), 42);
        }
        let error = table
            .query(2, || table.query(2, || Ok(0)).map(|v| *v))
            .unwrap_err();
        assert!(error.to_string().contains("E0800"));
        assert!(table.query(2, || Ok(0)).is_err());
        assert_eq!(table.stats().computations, 2);
    }
    #[test]
    fn cycle_chain_includes_other_query_tables() {
        let context = QueryContext::default();
        let first = QueryTable::in_context("checked_body", &context);
        let second = QueryTable::in_context("body_effects", &context);
        let error = first
            .query(7, || {
                second
                    .query(9, || first.query(7, || Ok(0)).map(|value| *value))
                    .map(|value| *value)
            })
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("checked_body(7) -> body_effects(9) -> checked_body(7)")
        );
        assert_eq!(first.stats().max_depth, 1);
        assert_eq!(second.stats().max_depth, 2);
        assert!(lock(&context.graph).stacks.is_empty());
        assert!(first.query(7, || Ok(1)).is_err());
    }

    #[test]
    fn disabled_observation_preserves_query_results_without_timing() {
        let _session = crate::query_stats::Session::start(false, false);
        let table = QueryTable::named("disabled");
        assert_eq!(*table.query(1, || Ok(42)).unwrap(), 42);
        assert_eq!(*table.query(1, || panic!("cached")).unwrap(), 42);
        assert_eq!(
            table.stats(),
            QueryStats {
                calls: 2,
                hits: 1,
                computations: 1,
                compute_ns: 0,
                max_depth: 1,
                frozen_reads: 0,
                ..Default::default()
            }
        );
    }

    #[test]
    fn frozen_reads_count_reuse_without_calls_or_hits() {
        let _session = crate::query_stats::Session::start(false, false);
        let table = QueryTable::named("frozen");
        assert!(table.ready(&1).is_none());
        table.query(1, || Ok(7)).unwrap();
        for _ in 0..5 {
            assert_eq!(*table.ready(&1).unwrap(), 7);
        }
        assert!(table.is_ready(&1));
        assert!(table.ready(&2).is_none());
        let stats = table.stats();
        assert_eq!(
            (
                stats.calls,
                stats.hits,
                stats.computations,
                stats.frozen_reads
            ),
            (1, 0, 1, 5)
        );
    }

    #[test]
    fn nested_queries_and_unwinding_release_borrows() {
        let table = QueryTable::default();
        assert_eq!(
            *table
                .query(1, || table.query(2, || Ok(42)).map(|v| *v))
                .unwrap(),
            42
        );
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            table.query(3, || panic!("test"))
        }));
        assert_eq!(*table.query(3, || Ok(9)).unwrap(), 9);
    }
}
