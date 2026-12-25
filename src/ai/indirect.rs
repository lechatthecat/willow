//! Conservative closed-workspace function-value effects. Reuse the checker's
//! address-taken model: a call reaches the values of its arity whose type key
//! matches (see [`crate::semantic::indirect_lock::IndirectCall::key`]). Shared
//! buckets avoid caller × candidate edges.
use super::*;
use crate::semantic::indirect_lock::IndirectCall;
use std::collections::HashSet;

#[derive(Default, Clone)]
pub(super) struct Inputs {
    pub values: Vec<(Option<FunctionId>, u64, Option<String>)>,
    pub calls: Vec<IndirectCall>,
}

type Key = (UnitId, FunctionId);
type Calls = HashMap<Key, BTreeSet<String>>;
/// Candidate bucket of each function-value call site, with the reasons
/// precise function flow fell back to that bucket.
pub(super) type Sites = HashMap<(UnitId, FunctionId, Span), (String, Vec<String>)>;
pub(super) struct Inferred {
    pub functions: Vec<Function>,
    pub calls: Calls,
    pub sites: Sites,
}

/// Candidate values of one key, or of no key (`None`).
#[derive(Default)]
struct Candidates {
    targets: HashSet<String>,
    opaque: bool,
}

/// Buckets per arity: a typed call reaches its key's values plus the values
/// without a key (shared through one wildcard bucket); an untyped call
/// reaches every value of the arity. Nodes and edges are linear in values +
/// calls + distinct keys.
pub(super) fn infer(
    captures: &HashMap<UnitId, CapturedUnit>,
    nodes: &HashMap<Key, Function>,
    resolve: &impl Fn(UnitId, FunctionId) -> Key,
    supplied: &[(Option<Key>, u64, Option<String>)],
) -> Inferred {
    let mut typed: [HashMap<&str, Candidates>; 64] = std::array::from_fn(|_| HashMap::new());
    let mut wild: [Candidates; 64] = std::array::from_fn(|_| Candidates::default());
    let mut calls: Calls = HashMap::new();
    let mut precise = HashMap::new();
    let mut sites = Sites::new();
    // Per arity, which bucket variants are called: index 0 serves calls with
    // the typed address-taken bound, index 1 calls flow could not resolve.
    let mut untyped_calls = [[false; 2]; 64];
    let mut typed_calls: [BTreeMap<&str, [bool; 2]>; 64] = std::array::from_fn(|_| BTreeMap::new());
    let local = captures.iter().flat_map(|(&unit, capture)| {
        capture
            .indirect
            .values
            .iter()
            .map(move |(id, bit, key)| (id.map(|id| resolve(unit, id)), bit, key))
    });
    for (target, bit, key) in local.chain(supplied.iter().map(|(id, bit, key)| (*id, bit, key))) {
        let slot = bit.trailing_zeros() as usize;
        let candidates = match key {
            Some(key) => typed[slot].entry(key).or_default(),
            None => &mut wild[slot],
        };
        if let Some(node) = target.and_then(|key| nodes.get(&key)) {
            candidates.targets.insert(node.id.clone());
        } else {
            candidates.opaque = true;
        }
    }
    for (&unit, capture) in captures {
        for call in &capture.indirect.calls {
            if let Some(targets) = &call.targets {
                let caller = calls.entry(resolve(unit, call.caller)).or_default();
                if targets.is_empty() {
                    continue;
                }
                let mut opaque = false;
                let mut callees = Vec::new();
                for target in targets {
                    if let Some(node) = nodes.get(&resolve(unit, *target)) {
                        callees.push(node.id.clone());
                    } else {
                        opaque = true;
                    }
                }
                callees.sort_unstable();
                callees.dedup();
                let slot = call.bit.trailing_zeros() as usize;
                let id = flow_id(slot, opaque, &callees);
                caller.insert(id.clone());
                sites.insert(
                    (unit, call.caller, call.span),
                    (
                        id.clone(),
                        call.unknown_reasons
                            .iter()
                            .map(|reason| reason.as_str().to_owned())
                            .collect(),
                    ),
                );
                precise.entry(id.clone()).or_insert_with(|| {
                    bucket(id, slot, call.key.as_deref(), callees, opaque, false)
                });
                continue;
            }
            let slot = call.bit.trailing_zeros() as usize;
            let open = call.unresolved();
            let closed = match &call.key {
                Some(key) => {
                    typed_calls[slot].entry(key).or_default()[usize::from(open)] = true;
                    typed_bucket_id(slot, key)
                }
                None => {
                    untyped_calls[slot][usize::from(open)] = true;
                    bucket_id(slot)
                }
            };
            let bucket = if open {
                open_bucket_id(&closed)
            } else {
                closed
            };
            sites.insert(
                (unit, call.caller, call.span),
                (
                    bucket.clone(),
                    call.unknown_reasons
                        .iter()
                        .map(|reason| reason.as_str().to_owned())
                        .collect(),
                ),
            );
            calls
                .entry(resolve(unit, call.caller))
                .or_default()
                .insert(bucket);
        }
    }
    let mut functions: Vec<_> = precise.into_values().collect();
    for slot in 0..64 {
        let has_wild = !wild[slot].targets.is_empty() || wild[slot].opaque;
        if untyped_calls[slot].contains(&true) {
            let all = typed[slot].values().chain([&wild[slot]]);
            let opaque = all.clone().any(|c| c.opaque);
            let callees: Vec<_> = all.flat_map(|c| c.targets.iter().cloned()).collect();
            variants(untyped_calls[slot], bucket_id(slot), |id, open| {
                functions.push(bucket(id, slot, None, callees.clone(), opaque, open));
            });
        }
        if typed_calls[slot].is_empty() {
            continue;
        }
        if has_wild {
            let callees = wild[slot].targets.iter().cloned().collect();
            functions.push(bucket(
                wild_bucket_id(slot),
                slot,
                Some("*"),
                callees,
                wild[slot].opaque,
                false,
            ));
        }
        for (&key, &called) in &typed_calls[slot] {
            let own = typed[slot].remove(key).unwrap_or_default();
            let mut callees: Vec<_> = own.targets.into_iter().collect();
            if has_wild {
                callees.push(wild_bucket_id(slot));
            }
            let opaque = own.opaque || wild[slot].opaque;
            variants(called, typed_bucket_id(slot, key), |id, open| {
                functions.push(bucket(id, slot, Some(key), callees.clone(), opaque, open));
            });
        }
    }
    Inferred {
        functions,
        calls,
        sites,
    }
}

/// Emits the called variants of one candidate set: the closed bucket under
/// `closed` and the open one under its `open_bucket_id`.
fn variants(called: [bool; 2], closed: String, mut emit: impl FnMut(String, bool)) {
    if called[1] {
        emit(open_bucket_id(&closed), true);
    }
    if called[0] {
        emit(closed, false);
    }
}

/// `open`: the bucket serves calls precise function flow could not resolve
/// (`IndirectCall::unresolved`): a value supplied by a future caller, an
/// escaped store or a flow beyond the depth limit. Its candidates still
/// contribute their witnessed effects, but such a call can add any effect, so
/// every bit is an unwitnessed bound, like the contract checker's unknown
/// callee. The bucket stays complete in the snapshot sense (`unknown` means an
/// absent value or body, which makes reports incomplete). A closed bucket with
/// the same candidates serves calls that keep the typed address-taken bound.
fn bucket(
    id: String,
    slot: usize,
    key: Option<&str>,
    mut callees: Vec<String>,
    opaque: bool,
    open: bool,
) -> Function {
    let unknown = opaque || callees.is_empty();
    callees.sort_unstable();
    Function {
        identity: None,
        source_name: None,
        body_id: None,
        body_location: None,
        rename_calls: vec![],
        rename_imports: vec![],
        id,
        module: String::new(),
        name: format!(
            "<function-value candidates: arity {slot}{}{}{}>",
            if slot == 63 { "+" } else { "" },
            key.map_or_else(String::new, |key| format!(", type {key}")),
            if open { ", unresolved call" } else { "" },
        ),
        locations: vec![],
        synthetic: true,
        synthetic_kind: crate::qualified_name::SyntheticKind::Indirect {
            slot: u8::try_from(slot).expect("indirect arity slot"),
            wildcard: key == Some("*"),
        },
        fingerprint: String::new(),
        body_fingerprint: String::new(),
        callees,
        runtime_effects: if unknown || open {
            RuntimeEffects::ALL.bits()
        } else {
            0
        },
        unknown,
        unresolved: if unknown {
            vec!["incomplete-function-value-candidates".into()]
        } else {
            vec![]
        },
    }
}

pub(super) fn flow_id(slot: usize, opaque: bool, callees: &[String]) -> String {
    format!(
        "$indirect-arity:{slot}:flow:{}",
        hash(format!("{opaque}:{callees:?}"))
    )
}

pub(super) fn is_flow_id(id: &str) -> bool {
    id.starts_with("$indirect-arity:") && id.contains(":flow:")
}

pub(super) fn bucket_id(slot: usize) -> String {
    format!("$indirect-arity:{slot}")
}

pub(super) fn wild_bucket_id(slot: usize) -> String {
    format!("$indirect-arity:{slot}:*")
}

/// The open variant of an arity or typed bucket (never of a wildcard or a
/// precise flow bucket). Typed ids end in a hex digest, so the suffix cannot
/// collide with another id.
pub(super) fn open_bucket_id(closed: &str) -> String {
    format!("{closed}:open")
}

pub(super) fn typed_bucket_id(slot: usize, key: &str) -> String {
    format!("$indirect-arity:{slot}:{}", hash(key))
}
