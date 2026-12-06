#![allow(
    clippy::unwrap_used,
    reason = "Integration test helpers intentionally fail on invalid fixtures"
)]

//! Allocation regression checks for the actual analysis sizing path.
use serde::{
    Serialize,
    ser::{SerializeMap, SerializeSeq},
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::BTreeMap;
use willow_compiler::ai::{Snapshot, evidence::EffectFact};
use willow_compiler::parser::ast::Type;

// Exercise the production helper without exposing a public testing API.
#[path = "../src/ai/json_size.rs"]
mod json_size;

#[derive(Clone, Copy, Default, Debug)]
struct Work {
    allocations: usize,
    bytes: usize,
    live: usize,
    peak: usize,
}
thread_local! { static WORK: Cell<Option<Work>> = const { Cell::new(None) }; }
struct Allocator;
fn record(old: usize, new: usize) {
    let _ = WORK.try_with(|cell| {
        if let Some(mut work) = cell.get() {
            work.live = work.live.saturating_sub(old) + new;
            work.peak = work.peak.max(work.live);
            if new != 0 {
                work.allocations += 1;
                work.bytes += new;
            }
            cell.set(Some(work));
        }
    });
}
unsafe impl GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(0, layout.size());
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(0, layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        record(layout.size(), 0);
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new: usize) -> *mut u8 {
        record(layout.size(), new);
        unsafe { System.realloc(ptr, layout, new) }
    }
}
#[global_allocator]
static ALLOCATOR: Allocator = Allocator;
fn measured<T>(f: impl FnOnce() -> T) -> (T, Work) {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            WORK.with(|cell| cell.set(None));
        }
    }
    WORK.with(|cell| cell.set(Some(Work::default())));
    let _reset = Reset;
    let value = f();
    (value, WORK.with(|cell| cell.get().unwrap()))
}

// Independent reproduction of the former per-record canonicalization boundary.
struct LegacyFacts<'a>(&'a BTreeMap<String, Vec<EffectFact>>);
impl Serialize for LegacyFacts<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        struct Records<'a>(&'a [EffectFact]);
        impl Serialize for Records<'_> {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
                for fact in self.0 {
                    let value = serde_json::to_value(fact).map_err(serde::ser::Error::custom)?;
                    seq.serialize_element(&value)?;
                }
                seq.end()
            }
        }
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, facts) in self.0 {
            map.serialize_entry(key, &Records(facts))?;
        }
        map.end()
    }
}

fn fixture(count: usize, width: usize, ty: Option<Type>) -> Snapshot {
    let mut snapshot: Snapshot = serde_json::from_value(serde_json::json!({
        "version":1,"compiler":"stable","compatibility":"stable","workspace":"/w",
        "revision":"","sources":{},"functions":[],
        "semantic":{"symbols":[],"references":[],"expressions":[],"flows":[],"witnesses":{},"compiler_effects":{}}
    })).unwrap();
    let text = "é\n\"\\".repeat(width);
    let mut fact: EffectFact = serde_json::from_value(serde_json::json!({
        "effect":1,"witness":{"kind":"wait","owner":text,"reason":text,"awaited_type":text,
            "cause":{"operation":"await","location":{"path":text,"start":10,"end":100,"line":1,"column":2},
                "lock":{"mode":format!("lock {text}"),"target":null,"expression":text}}},
        "paths":{"normal":{"may_allocate":"none"},"panic":{"may_allocate":"may"},"scope":text,"location":null}
    })).unwrap();
    fact.witness
        .cause
        .as_mut()
        .unwrap()
        .lock
        .as_mut()
        .unwrap()
        .ty = ty;
    snapshot
        .semantic
        .witnesses
        .insert("f".into(), vec![fact; count]);
    snapshot
}

#[test]
fn snapshot_witness_size_does_not_copy_growing_strings_or_records() {
    for with_type in [false, true] {
        for count in [1, 16, 64] {
            let mut baseline = None;
            for width in [16, 1024, 16384] {
                let ty = with_type
                    .then(|| Type::Generic("Box".into(), vec![Type::Named("Value".into())]));
                let snapshot = fixture(count, width, ty);
                let exact = serde_json::to_vec(&snapshot).unwrap().len() as u64;
                let (bytes, current) = measured(|| json_size::size(&snapshot, u64::MAX).unwrap());
                assert_eq!(bytes, exact);
                assert_eq!(current.live, 0);
                if let Some((allocations, allocated, peak)) = baseline {
                    assert_eq!(
                        (current.allocations, current.bytes, current.peak),
                        (allocations, allocated, peak)
                    );
                } else {
                    baseline = Some((current.allocations, current.bytes, current.peak));
                }
                if !with_type {
                    assert_eq!(current.allocations, 0);
                }
                let (_, old) = measured(|| {
                    json_size::size(&LegacyFacts(&snapshot.semantic.witnesses), u64::MAX).unwrap()
                });
                assert!(old.bytes > current.bytes);
                assert!(old.peak > current.peak);
                println!(
                    "witness_size count={count} width={width} type={with_type} bytes={bytes} new_allocs={} new_bytes={} new_peak={} old_allocs={} old_bytes={} old_peak={}",
                    current.allocations,
                    current.bytes,
                    current.peak,
                    old.allocations,
                    old.bytes,
                    old.peak
                );
            }
        }
    }
}

#[test]
fn snapshot_witness_type_scratch_scales_with_type_nodes_not_text() {
    let mut previous = 0;
    for nodes in [1, 16, 64, 256] {
        let ty = (1..nodes).fold(Type::Named("leaf".into()), |ty, _| {
            Type::Array(Box::new(ty))
        });
        let snapshot = fixture(1, 16, Some(ty));
        let (size, work) = measured(|| json_size::size(&snapshot, u64::MAX).unwrap());
        assert_eq!(size, serde_json::to_vec(&snapshot).unwrap().len() as u64);
        assert_eq!(work.live, 0);
        assert!(work.peak >= previous);
        assert!(work.peak <= 256 * nodes + 512, "{nodes} nodes: {work:?}");
        previous = work.peak;
        println!(
            "witness_type nodes={nodes} size={size} allocations={} bytes={} peak={}",
            work.allocations, work.bytes, work.peak
        );
    }
}
