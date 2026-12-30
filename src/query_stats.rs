//! Opt-in, session-local operation counts. Scoped query workers collect local
//! counts and merge on join; TLS keeps instrumentation out of semantic APIs.
//! No counters, allocations, atomics, or per-node hooks run when disabled: each
//! coarse operation only checks the empty slot. Read the environment once per
//! session, and restore an enclosing session on every exit (including unwind).
use std::cell::RefCell;
use std::fmt::Write;
use std::marker::PhantomData;
use std::rc::Rc;

use crate::diagnostics::FileId;

pub(crate) enum Counter {
    TypeChecker,
    NonpreemptibleHelpers,
    ClassLayout,
    ClassVslots,
    EffectSolve,
    EffectIoSolve,
    EffectInventory,
    EffectEdges,
    ProjectionInputs,
    ProjectionEquations,
    ProjectionRoots,
    ProjectionCleanup,
    ProjectionCold,
}

#[derive(Default)]
struct Stats {
    counts: [usize; 13],
    source_reads: usize,
    source_bytes: usize,
    artifact_read: u64,
    artifact_written: u64,
    declaration_records: usize,
    analysis_bodies: usize,
    hydrates: usize,
    // File IDs are dense and session-local, including entry file zero. Keeping
    // an indexed vector gives O(1) updates and O(units) ordered reporting.
    hydrates_by_file: Vec<usize>,
    peaks: [usize; 4],
    queries: std::collections::BTreeMap<&'static str, crate::compiler_db::query::QueryStats>,
}

impl Stats {
    fn report(&self) -> String {
        let [
            checkers,
            helpers,
            layouts,
            vslots,
            solves,
            io_solves,
            effect_inventory,
            effect_edges,
            projection_inputs,
            projection_equations,
            projection_roots,
            projection_cleanup,
            projection_cold,
        ] = self.counts;
        let [ast, checker, declared, lir] = self.peaks;
        let mut line = format!(
            "[query-stats] source_reads={} source_bytes={} declaration_records={} analysis_bodies={} hydrates={} type_checkers={checkers} nonpreemptible_helpers={helpers} class_layouts={layouts} class_vslots={vslots} effect_solves={solves} effect_io_solves={io_solves} effect_inventory={effect_inventory} effect_edges={effect_edges} projection_inputs={projection_inputs} projection_equations={projection_equations} projection_roots={projection_roots} projection_cleanup={projection_cleanup} projection_cold={projection_cold} peak_ast={ast} peak_checker={checker} peak_declared={declared} peak_lir={lir} artifact_read={} artifact_written={} hydrates_by_file=",
            self.source_reads,
            self.source_bytes,
            self.declaration_records,
            self.analysis_bodies,
            self.hydrates,
            self.artifact_read,
            self.artifact_written,
        );
        let mut separator = "";
        for (file, count) in self.hydrates_by_file.iter().enumerate() {
            if *count != 0 {
                write!(line, "{separator}{file}:{count}")
                    .expect("formatting into a String cannot fail");
                separator = ",";
            }
        }
        if separator.is_empty() {
            line.push('-');
        }
        for (name, query) in &self.queries {
            write!(
                line,
                " {name}[calls={},hits={},computations={},compute_ns={},max_depth={},frozen_reads={}]",
                query.calls,
                query.hits,
                query.computations,
                query.compute_ns,
                query.max_depth,
                query.frozen_reads
            )
            .expect("formatting into a String cannot fail");
            if *name == "incremental" {
                write!(line, " validations={} green_validations={} recomputations={} green_after_recompute={} changed_results={} dependency_reads={} dependency_edges={} durability_shortcuts={} invalidation_nodes={} invalidation_edges={}",
                    query.validations, query.green_validations, query.recomputations, query.green_after_recompute,
                    query.changed_results, query.dependency_reads, query.dependency_edges, query.durability_shortcuts, query.invalidation_nodes, query.invalidation_edges).expect("formatting into a String cannot fail");
            }
        }
        line
    }
}

thread_local! {
    static TRACE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static LOG: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static ACTIVE: RefCell<Option<Stats>> = const { RefCell::new(None) };
    static OUTPUT: RefCell<Option<Box<dyn std::io::Write>>> = const { RefCell::new(None) };
}

/// An owner forwards instrumentation to the requesting client, not to whichever
/// process happened to start it. This does not enable otherwise disabled logs.
pub(crate) struct Output(Option<Box<dyn std::io::Write>>);
impl Output {
    pub(crate) fn enter(writer: impl std::io::Write + 'static) -> Self {
        Self(OUTPUT.replace(Some(Box::new(writer))))
    }
}
impl Drop for Output {
    fn drop(&mut self) {
        OUTPUT.replace(self.0.take());
    }
}
fn output(line: std::fmt::Arguments<'_>) {
    use std::io::Write as _;
    OUTPUT.with_borrow_mut(|sink| {
        if let Some(sink) = sink {
            let _ = writeln!(sink, "{line}");
        } else {
            let _ = writeln!(std::io::stderr().lock(), "{line}");
        }
    });
}

pub(crate) struct Session {
    previous: Option<Stats>,
    emit: bool,
    previous_log: bool,
    previous_trace: bool,
    _thread_bound: PhantomData<Rc<()>>,
}

impl Session {
    pub(crate) fn enter() -> Self {
        let session = Self::start(*crate::diagnostic_settings::QUERY_STATS, true);
        LOG.with(|log| log.set(crate::diagnostic_settings::QUERY_LOG.text()));
        TRACE.with(|trace| trace.set(crate::diagnostic_settings::QUERY_LOG.json()));
        session
    }

    pub(crate) fn start(enabled: bool, emit: bool) -> Self {
        Self {
            previous: ACTIVE.with(|slot| slot.replace(enabled.then(Stats::default))),
            emit,
            previous_log: LOG.with(|log| log.replace(false)),
            previous_trace: TRACE.with(|trace| trace.replace(false)),
            _thread_bound: PhantomData,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct WorkerObservation {
    enabled: bool,
    log: bool,
    trace: bool,
}
pub(crate) fn worker_observation() -> WorkerObservation {
    WorkerObservation {
        enabled: timing_enabled(),
        log: LOG.with(std::cell::Cell::get),
        trace: TRACE.with(std::cell::Cell::get),
    }
}

pub(crate) struct WorkerStats(Option<Stats>);
impl Session {
    pub(crate) fn worker(observation: WorkerObservation) -> Self {
        let session = Self::start(observation.enabled, false);
        LOG.with(|slot| slot.set(observation.log));
        TRACE.with(|slot| slot.set(observation.trace));
        session
    }
    pub(crate) fn finish_worker(self) -> WorkerStats {
        // Drop restores the worker's enclosing instrumentation scope.
        let finished = ACTIVE.with(|slot| slot.borrow_mut().take());
        drop(self);
        WorkerStats(finished)
    }
}
pub(crate) fn merge_worker(worker: WorkerStats) {
    let Some(worker) = worker.0 else {
        return;
    };
    record(|stats| {
        stats.source_reads += worker.source_reads;
        stats.source_bytes += worker.source_bytes;
        stats.artifact_read += worker.artifact_read;
        stats.artifact_written += worker.artifact_written;
        stats.declaration_records += worker.declaration_records;
        stats.analysis_bodies += worker.analysis_bodies;
        for (left, right) in stats.counts.iter_mut().zip(worker.counts) {
            *left += right;
        }
        for (name, worker) in worker.queries {
            let query = stats.queries.entry(name).or_default();
            query.calls += worker.calls;
            query.hits += worker.hits;
            query.computations += worker.computations;
            query.compute_ns += worker.compute_ns;
            query.max_depth = query.max_depth.max(worker.max_depth);
            query.frozen_reads += worker.frozen_reads;
        }
    });
}

impl Drop for Session {
    fn drop(&mut self) {
        LOG.with(|log| log.set(self.previous_log));
        TRACE.with(|trace| trace.set(self.previous_trace));
        let finished = ACTIVE.with(|slot| slot.replace(self.previous.take()));
        if self.emit
            && let Some(stats) = finished
        {
            output(format_args!("{}", stats.report()));
        }
    }
}

fn record(update: impl FnOnce(&mut Stats)) {
    ACTIVE.with(|slot| {
        if let Some(stats) = slot.borrow_mut().as_mut() {
            update(stats);
        }
    });
}

#[cfg(test)]
pub(crate) fn count(counter: Counter) -> usize {
    ACTIVE.with(|active| {
        active
            .borrow()
            .as_ref()
            .map_or(0, |stats| stats.counts[counter as usize])
    })
}

pub(crate) fn add(counter: Counter, count: usize) {
    record(|stats| stats.counts[counter as usize] += count);
}

#[cfg(test)]
pub(crate) fn frontend_work() -> (usize, usize, usize) {
    ACTIVE.with_borrow(|active| {
        active.as_ref().map_or((0, 0, 0), |stats| {
            (
                stats.declaration_records,
                stats.analysis_bodies,
                stats.hydrates,
            )
        })
    })
}

pub(crate) fn hydrate(file: FileId) {
    record(|stats| {
        stats.hydrates += 1;
        let index = file.0 as usize;
        if stats.hydrates_by_file.len() <= index {
            stats.hydrates_by_file.resize(index + 1, 0);
        }
        stats.hydrates_by_file[index] += 1;
    });
}

pub(crate) fn peaks(peaks: [usize; 4]) {
    record(|stats| {
        for (peak, observed) in stats.peaks.iter_mut().zip(peaks) {
            *peak = (*peak).max(observed);
        }
    });
}

/// Persistent query-cache reports are opt-in through `WILLOW_QUERY_CACHE_STATS=1`;
/// printing lives here so compiler queries stay free of output.
pub(crate) fn query_cache(message: impl FnOnce() -> String) {
    if *crate::diagnostic_settings::QUERY_CACHE_STATS {
        output(format_args!("willow-query-cache {}", message()));
    }
}

pub(crate) fn timing_enabled() -> bool {
    ACTIVE.with(|slot| slot.borrow().is_some())
}

pub(crate) fn query_call(name: &'static str) {
    record(|stats| stats.queries.entry(name).or_default().calls += 1);
}

pub(crate) fn query_hit(name: &'static str) {
    record(|stats| stats.queries.entry(name).or_default().hits += 1);
}

pub(crate) fn query_frozen_read(name: &'static str) {
    record(|stats| stats.queries.entry(name).or_default().frozen_reads += 1);
}

pub(crate) fn query_enter(
    name: &'static str,
    depth: usize,
    frame: impl FnOnce(&mut dyn FnMut(&str)),
) {
    record(|stats| {
        let query = stats.queries.entry(name).or_default();
        query.computations += 1;
        query.max_depth = query.max_depth.max(depth);
    });
    if LOG.with(|log| log.get()) {
        frame(&mut |frame| trace(format_args!("enter depth={depth} {frame}")));
    }
}

pub(crate) fn query_exit(
    name: &'static str,
    depth: usize,
    elapsed: u128,
    frame: impl FnOnce(&mut dyn FnMut(&str)),
) {
    record(|stats| stats.queries.entry(name).or_default().compute_ns += elapsed);
    if LOG.with(|log| log.get()) {
        frame(&mut |frame| {
            trace(format_args!(
                "exit depth={depth} {frame} compute_ns={elapsed}"
            ))
        });
    }
}

/// Logical record bytes, including reads satisfied by a pack's bounded windows.
pub(crate) fn artifact_io(read: u64, written: u64) {
    record(|stats| {
        stats.artifact_read += read;
        stats.artifact_written += written;
    });
}

pub(crate) fn declarations_materialized(count: usize) {
    record(|stats| stats.declaration_records += count);
}

pub(crate) fn source_inspected(bytes: usize) {
    record(|stats| {
        stats.source_reads += 1;
        stats.source_bytes += bytes;
    });
}

pub(crate) fn tracked_counts(
    before: crate::compiler_db::tracked::TrackedStats,
    after: crate::compiler_db::tracked::TrackedStats,
) {
    record(|stats| {
        let q = stats.queries.entry("incremental").or_default();
        q.validations += after.validated - before.validated;
        q.invalidation_nodes +=
            after.invalidation_nodes_visited - before.invalidation_nodes_visited;
        q.invalidation_edges +=
            after.invalidation_edges_visited - before.invalidation_edges_visited;
        q.green_validations += after.green_validations - before.green_validations;
        q.recomputations += after.recomputed - before.recomputed;
        q.green_after_recompute += after.green_after_recompute - before.green_after_recompute;
        q.changed_results += after.changed - before.changed;
        q.dependency_reads += after.dependency_reads - before.dependency_reads;
        q.dependency_edges += after.dependency_edges_visited - before.dependency_edges_visited;
        q.durability_shortcuts += after.durability_shortcuts - before.durability_shortcuts;
    });
}

pub(crate) fn tracked_event(
    node: &crate::compiler_db::tracked::QueryNode,
    event: &str,
    revision: u64,
) {
    if LOG.with(|log| log.get()) {
        trace(format_args!("{event} revision={revision} {node:?}"));
    }
    if TRACE.with(|trace| trace.get()) {
        let record =
            serde_json::json!({"event": event, "revision": revision, "query": format!("{node:?}")});
        output(format_args!("{record}"));
    }
}

fn trace(message: std::fmt::Arguments<'_>) {
    // A closed stderr must not panic while an evaluator is unwinding.
    output(format_args!("[query-log] {message}"));
}

/// Separate verification reporting work from compiler cache/front-end work.
pub(crate) fn verification_phase(phase: &str, start: std::time::Instant) {
    if *crate::diagnostic_settings::QUERY_CACHE_STATS {
        output(format_args!(
            "willow-verification-phase {}",
            serde_json::json!({"phase": phase, "elapsed_us": start.elapsed().as_micros()})
        ));
    }
}

pub(crate) fn analysis_body() {
    record(|stats| stats.analysis_bodies += 1);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report() -> String {
        ACTIVE.with(|slot| slot.borrow().as_ref().unwrap().report())
    }

    #[test]
    fn named_query_counts_and_timing_are_session_local() {
        let _session = Session::start(true, false);
        let table = crate::compiler_db::query::QueryTable::named("checked_body");
        table.query(1, || Ok(42)).unwrap();
        table.query(1, || Ok(0)).unwrap();
        let expected = table.stats();
        ACTIVE.with(|slot| {
            assert_eq!(
                slot.borrow().as_ref().unwrap().queries["checked_body"],
                expected
            )
        });
        assert!(report().contains("checked_body[calls=2,hits=1,computations=1,compute_ns="));
    }

    #[test]
    fn disabled_logging_does_not_evaluate_trace_formatter() {
        let _session = Session::start(false, false);
        query_enter("unused", 1, |_| panic!("disabled trace formatter"));
        query_exit("unused", 1, 0, |_| panic!("disabled trace formatter"));
        assert!(!timing_enabled());
    }

    #[test]
    fn query_stats_line_has_stable_order_and_per_file_totals() {
        let _session = Session::start(true, false);
        hydrate(FileId(2));
        hydrate(FileId::ENTRY);
        hydrate(FileId(2));
        for counter in [
            Counter::TypeChecker,
            Counter::NonpreemptibleHelpers,
            Counter::ClassLayout,
            Counter::ClassVslots,
            Counter::EffectSolve,
            Counter::EffectIoSolve,
        ] {
            add(counter, 3);
        }
        peaks([1, 2, 1, 1]);
        peaks([2, 1, 1, 1]);
        assert_eq!(
            report(),
            "[query-stats] source_reads=0 source_bytes=0 declaration_records=0 analysis_bodies=0 hydrates=3 type_checkers=3 nonpreemptible_helpers=3 class_layouts=3 class_vslots=3 effect_solves=3 effect_io_solves=3 effect_inventory=0 effect_edges=0 projection_inputs=0 projection_equations=0 projection_roots=0 projection_cleanup=0 projection_cold=0 peak_ast=2 peak_checker=2 peak_declared=1 peak_lir=1 artifact_read=0 artifact_written=0 hydrates_by_file=0:1,2:2"
        );
    }

    #[test]
    fn query_stats_nested_disabled_and_unwinding_sessions_are_isolated() {
        let _outer = Session::start(true, false);
        hydrate(FileId::ENTRY);
        let expected = report();
        {
            let _disabled = Session::start(false, false);
            hydrate(FileId(u32::MAX)); // Must not allocate when disabled.
            add(Counter::TypeChecker, 1);
            peaks([9; 4]);
            ACTIVE.with(|slot| assert!(slot.borrow().is_none()));
        }
        assert_eq!(report(), expected);
        let result = std::panic::catch_unwind(|| {
            let _inner = Session::start(true, false);
            hydrate(FileId(9));
            panic!("test unwind");
        });
        assert!(result.is_err());
        assert_eq!(report(), expected);
        std::thread::spawn(|| {
            let _other = Session::start(true, false);
            assert!(report().contains("hydrates=0 "));
            hydrate(FileId(4));
        })
        .join()
        .unwrap();
        assert_eq!(report(), expected);
    }
}
