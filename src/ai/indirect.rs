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
    let mut untyped_calls = [false; 64];
    let mut typed_calls: [BTreeSet<&str>; 64] = std::array::from_fn(|_| BTreeSet::new());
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
                precise
                    .entry(id.clone())
                    .or_insert_with(|| bucket(id, slot, call.key.as_deref(), callees, opaque));
                continue;
            }
            let slot = call.bit.trailing_zeros() as usize;
            let bucket = match &call.key {
                Some(key) => {
                    typed_calls[slot].insert(key);
                    typed_bucket_id(slot, key)
                }
                None => {
                    untyped_calls[slot] = true;
                    bucket_id(slot)
                }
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
        if untyped_calls[slot] {
            let all = typed[slot].values().chain([&wild[slot]]);
            let opaque = all.clone().any(|c| c.opaque);
            let callees = all.flat_map(|c| c.targets.iter().cloned()).collect();
            functions.push(bucket(bucket_id(slot), slot, None, callees, opaque));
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
            ));
        }
        for &key in &typed_calls[slot] {
            let own = typed[slot].remove(key).unwrap_or_default();
            let mut callees: Vec<_> = own.targets.into_iter().collect();
            if has_wild {
                callees.push(wild_bucket_id(slot));
            }
            functions.push(bucket(
                typed_bucket_id(slot, key),
                slot,
                Some(key),
                callees,
                own.opaque || wild[slot].opaque,
            ));
        }
    }
    Inferred {
        functions,
        calls,
        sites,
    }
}

fn bucket(
    id: String,
    slot: usize,
    key: Option<&str>,
    mut callees: Vec<String>,
    opaque: bool,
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
            "<function-value candidates: arity {slot}{}{}>",
            if slot == 63 { "+" } else { "" },
            key.map_or_else(String::new, |key| format!(", type {key}")),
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
        runtime_effects: if unknown {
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

pub(super) fn bucket_id(slot: usize) -> String {
    format!("$indirect-arity:{slot}")
}

pub(super) fn wild_bucket_id(slot: usize) -> String {
    format!("$indirect-arity:{slot}:*")
}

pub(super) fn typed_bucket_id(slot: usize, key: &str) -> String {
    format!("$indirect-arity:{slot}:{}", hash(key))
}
