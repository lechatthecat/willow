//! Persistent address-taken candidate buckets, updated from typed owner outputs.
use super::*;
use crate::qualified_name::SyntheticKind;
use crate::semantic::{
    function_flow::FunctionFlowReason,
    indirect_lock::{IndirectCall, IndirectInputs},
};
use std::{collections::HashSet, sync::Arc};
type Bucket = (u64, Option<String>);
type Caller = (UnitId, FunctionId);
type Counts<K> = im::HashMap<K, usize>;
#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct State {
    owners: im::HashMap<BodyId, (UnitId, Arc<IndirectInputs>)>,
    candidates: crate::semantic::indirect_lock::CandidateIndex,
    calls: im::HashMap<Bucket, Counts<Caller>>,
    arity_calls: im::HashMap<u64, Counts<Caller>>,
    caller_keys: im::HashMap<Caller, Counts<Bucket>>,
    direct_caller_keys: Counts<(Caller, Bucket)>,
    active_ids: Counts<String>,
    typed_calls: Counts<u64>,
    /// How function flow left each caller's calls per bucket: the resolved
    /// targets, or none with the unknown reasons. The projection replays one
    /// call per distinct shape, so a retained caller reaches the same precise,
    /// open or closed bucket as a cold analysis (see `indirect::infer`).
    #[serde(default)]
    shapes: im::HashMap<(Caller, Bucket), Counts<Shape>>,
    /// A full capture found body-level calls `FlowIndex::apply` could not
    /// match, so the retained owners do not hold what `seed` counted. A
    /// delta from this state would replay stale shapes; it takes the full
    /// capture instead.
    #[serde(default)]
    unmatched: bool,
}
/// Resolved targets, or `None` with the reasons flow gave (empty for a call
/// flow never resolved, which keeps the typed bound).
type Shape = (
    Option<Vec<FunctionId>>,
    Vec<FunctionFlowReason>,
    Option<crate::parser::ast::InteractionRow>,
);
/// What a caller's projection to one bucket depends on: spawned-only and the
/// sorted distinct shapes.
type Mode = (bool, Vec<Shape>);
/// What makes two body-level calls the same input: caller, signature,
/// spawned-only and the shape flow left.
type CallIdentity<'a> = (
    FunctionId,
    u64,
    &'a Option<String>,
    bool,
    &'a Option<Vec<FunctionId>>,
    &'a [FunctionFlowReason],
    &'a Option<Arc<crate::parser::ast::EffectClause>>,
);
fn shape(call: &IndirectCall) -> Shape {
    match &call.targets {
        Some(targets) => (
            Some(targets.clone()),
            Vec::new(),
            call.interaction.as_ref().and_then(|c| c.resolved.clone()),
        ),
        None => (
            None,
            call.unknown_reasons.clone(),
            call.interaction.as_ref().and_then(|c| c.resolved.clone()),
        ),
    }
}
fn adjust<K: Eq + std::hash::Hash + Clone>(counts: &mut Counts<K>, key: K, add: bool) {
    if add {
        *counts.entry(key).or_default() += 1;
    } else if let Some(value) = counts.get_mut(&key) {
        if *value <= 1 {
            counts.remove(&key);
        } else {
            *value -= 1;
        }
    }
}
/// Function flow resolves indirect calls per unit after its bodies are
/// checked, so body-level inputs carry neither targets nor unknown reasons.
/// `apply` gives each caller's body-level calls the shapes flow left in the
/// unit-level calls, so the retained capture, `State::seed` and the retained
/// owners all hold the calls a cold analysis resolves, and a retained caller
/// keeps the same precise, open or closed bucket.
#[derive(Default)]
pub(super) struct FlowIndex(HashMap<UnitId, HashMap<FunctionId, Vec<IndirectCall>>>);
impl FlowIndex {
    pub(super) fn add(&mut self, unit: UnitId, calls: &[IndirectCall]) {
        let index = self.0.entry(unit).or_default();
        for call in calls {
            index.entry(call.caller).or_default().push(call.clone());
        }
    }
    /// `None` when a body-level call has no unit-level counterpart: the unit
    /// has no index, the caller's call count differs, or the calls differ in
    /// bit, signature or spawn at some position. A guessed shape would keep
    /// a call cold analysis leaves open as a closed typed bucket, and would
    /// differ from what `State::seed` counted, so the caller takes the full
    /// capture instead.
    pub(super) fn apply(&self, unit: UnitId, mut inputs: IndirectInputs) -> Option<IndirectInputs> {
        if inputs.calls.is_empty() {
            return Some(inputs);
        }
        let index = self.0.get(&unit)?;
        let mut own: HashMap<FunctionId, usize> = HashMap::new();
        for call in &inputs.calls {
            *own.entry(call.caller).or_default() += 1;
        }
        // A caller's calls all lie in its own body, which the body check and
        // the unit check visit in the same order.
        for (caller, count) in &own {
            if index.get(caller).map(Vec::len) != Some(*count) {
                return None;
            }
        }
        let mut next: HashMap<FunctionId, usize> = HashMap::new();
        for call in &mut inputs.calls {
            let ordinal = next.entry(call.caller).or_default();
            let source = &index[&call.caller][*ordinal];
            *ordinal += 1;
            if (source.bit, &source.key, source.spawned, &source.interaction)
                != (call.bit, &call.key, call.spawned, &call.interaction)
            {
                return None;
            }
            call.targets.clone_from(&source.targets);
            call.unknown_reasons.clone_from(&source.unknown_reasons);
        }
        Some(inputs)
    }
}
impl State {
    pub(super) fn seed(&mut self, captures: &HashMap<UnitId, CapturedUnit>) {
        for (&unit, capture) in captures {
            for (target, bit, key) in &capture.indirect.values {
                self.candidates
                    .value(unit, *target, *bit, key.clone(), true);
            }
            for call in &capture.indirect.calls {
                self.call(unit, call, true);
            }
        }
    }
    pub(super) fn mark_unmatched(&mut self) {
        self.unmatched = true;
    }
    pub(super) fn unmatched(&self) -> bool {
        self.unmatched
    }
    pub(super) fn remember(&mut self, unit: UnitId, body: BodyId, inputs: IndirectInputs) {
        self.owners.insert(body, (unit, Arc::new(inputs)));
    }
    fn call(
        &mut self,
        unit: UnitId,
        call: &crate::semantic::indirect_lock::IndirectCall,
        add: bool,
    ) {
        let bucket = (call.bit, call.key.clone());
        let caller = (unit, call.caller);
        if !call.spawned {
            adjust(&mut self.direct_caller_keys, (caller, bucket.clone()), add);
        }
        let key = (caller, bucket.clone());
        let shapes = self.shapes.entry(key.clone()).or_default();
        adjust(shapes, shape(call), add);
        if shapes.is_empty() {
            self.shapes.remove(&key);
        }
        // A resolved call reaches its content-addressed flow bucket, which
        // the projection rebuilds; only calls without targets keep an arity
        // or typed bucket (open when flow gave reasons) alive.
        if call.targets.is_none() {
            let slot = call.bit.trailing_zeros() as usize;
            let id = call.key.as_ref().map_or_else(
                || indirect::bucket_id(slot),
                |key| indirect::typed_bucket_id(slot, key),
            );
            let id = if call.unresolved() {
                indirect::open_bucket_id(&id)
            } else {
                id
            };
            adjust(&mut self.active_ids, id, add);
            if call.key.is_some() {
                adjust(&mut self.typed_calls, call.bit, add);
            }
        }
        adjust(self.calls.entry(bucket.clone()).or_default(), caller, add);
        if self
            .calls
            .get(&bucket)
            .is_some_and(|counts| counts.is_empty())
        {
            self.calls.remove(&bucket);
        }
        adjust(self.arity_calls.entry(call.bit).or_default(), caller, add);
        if self
            .arity_calls
            .get(&call.bit)
            .is_some_and(|counts| counts.is_empty())
        {
            self.arity_calls.remove(&call.bit);
        }
        adjust(self.caller_keys.entry(caller).or_default(), bucket, add);
        if self
            .caller_keys
            .get(&caller)
            .is_some_and(|counts| counts.is_empty())
        {
            self.caller_keys.remove(&caller);
        }
    }
    pub(super) fn replace(
        &mut self,
        unit: UnitId,
        body: BodyId,
        inputs: Option<IndirectInputs>,
    ) -> HashSet<Caller> {
        if let Some(inputs) = &inputs
            && let Some((old_unit, old)) = self.owners.get(&body)
            && *old_unit == unit
            && old
                .values
                .iter()
                .map(|value| (value.target, value.bit, &value.key))
                .eq(inputs
                    .values
                    .iter()
                    .map(|value| (value.target, value.bit, &value.key)))
            && old
                .calls
                .iter()
                .map(Self::call_identity)
                .eq(inputs.calls.iter().map(Self::call_identity))
        {
            self.remember(unit, body, inputs.clone());
            return HashSet::new();
        }
        let mut presence = HashMap::new();
        let mut call_modes = HashMap::new();
        for (call_unit, calls) in self
            .owners
            .get(&body)
            .map(|(old_unit, old)| (*old_unit, old.calls.as_slice()))
            .into_iter()
            .chain(inputs.as_ref().map(|input| (unit, input.calls.as_slice())))
        {
            for call in calls {
                let key = ((call_unit, call.caller), (call.bit, call.key.clone()));
                call_modes
                    .entry(key)
                    .or_insert_with_key(|(caller, bucket)| self.mode(*caller, bucket));
            }
        }
        if let Some((old_unit, old)) = self.owners.get(&body) {
            for value in &old.values {
                let bucket = (value.bit, value.key.clone());
                let target = (*old_unit, value.target);
                presence
                    .entry((bucket.clone(), target))
                    .or_insert_with(|| self.candidates.contains(&bucket, target));
            }
        }
        if let Some(inputs) = &inputs {
            for value in &inputs.values {
                let bucket = (value.bit, value.key.clone());
                let target = (unit, value.target);
                presence
                    .entry((bucket.clone(), target))
                    .or_insert_with(|| self.candidates.contains(&bucket, target));
            }
        }
        if let Some((old_unit, old)) = self.owners.remove(&body) {
            for value in &old.values {
                self.candidates
                    .value(old_unit, value.target, value.bit, value.key.clone(), false);
            }
            for call in &old.calls {
                self.call(old_unit, call, false);
            }
        }
        if let Some(inputs) = inputs {
            for value in &inputs.values {
                self.candidates
                    .value(unit, value.target, value.bit, value.key.clone(), true);
            }
            for call in &inputs.calls {
                self.call(unit, call, true);
            }
            self.remember(unit, body, inputs);
        }
        let buckets: HashSet<_> = presence
            .into_iter()
            .filter_map(|((bucket, target), before)| {
                (before != self.candidates.contains(&bucket, target)).then_some(bucket)
            })
            .collect();
        let mut callers: HashSet<_> = call_modes
            .into_iter()
            .filter_map(|((caller, bucket), before)| {
                (before != self.mode(caller, &bucket)).then_some(caller)
            })
            .collect();
        for (bit, key) in buckets {
            if key.is_none() {
                callers.extend(
                    self.arity_calls
                        .get(&bit)
                        .into_iter()
                        .flat_map(|counts| counts.keys())
                        .copied(),
                );
            } else {
                callers.extend(
                    self.calls
                        .get(&(bit, key))
                        .into_iter()
                        .flat_map(|counts| counts.keys())
                        .copied(),
                );
                callers.extend(
                    self.calls
                        .get(&(bit, None))
                        .into_iter()
                        .flat_map(|counts| counts.keys())
                        .copied(),
                );
            }
        }
        callers
    }
    fn call_identity(call: &IndirectCall) -> CallIdentity<'_> {
        (
            call.caller,
            call.bit,
            &call.key,
            call.spawned,
            &call.targets,
            &call.unknown_reasons,
            &call.interaction,
        )
    }
    fn mode(&self, caller: Caller, bucket: &Bucket) -> Option<Mode> {
        let key = (caller, bucket.clone());
        let mut shapes: Vec<_> = self.shapes.get(&key)?.keys().cloned().collect();
        shapes.sort_unstable();
        Some((!self.direct_caller_keys.contains_key(&key), shapes))
    }
    pub(super) fn active(&self, id: &str, kind: SyntheticKind) -> bool {
        if self.active_ids.contains_key(id) {
            return true;
        }
        let SyntheticKind::Indirect {
            slot,
            wildcard: true,
        } = kind
        else {
            return false;
        };
        let Some(bit) = 1u64.checked_shl(u32::from(slot)) else {
            return false;
        };
        self.candidates.active(&(bit, None)) && self.typed_calls.contains_key(&bit)
    }
    pub(super) fn inputs(&self, callers: &HashSet<Caller>) -> HashMap<UnitId, indirect::Inputs> {
        let mut result = HashMap::<UnitId, indirect::Inputs>::new();
        let mut requested = HashSet::new();
        for caller in callers {
            for bucket in self
                .caller_keys
                .get(caller)
                .into_iter()
                .flat_map(|keys| keys.keys())
            {
                let Some((spawned, shapes)) = self.mode(*caller, bucket) else {
                    continue;
                };
                let (bit, key) = bucket;
                // One call per distinct shape: a caller can reach the same
                // signature through resolved, unresolved and unflowed calls.
                for (targets, unknown_reasons, interaction) in shapes {
                    if targets.is_none() {
                        requested.insert((*bit, key.clone()));
                    }
                    result.entry(caller.0).or_default().calls.push(
                        crate::semantic::indirect_lock::IndirectCall {
                            interaction: interaction.map(|row| {
                                Arc::new(crate::parser::ast::EffectClause {
                                    inferred: None,
                                    names: Vec::new(),
                                    callbacks: Vec::new(),
                                    span: Span::dummy(),
                                    resolved: Some(row),
                                })
                            }),
                            caller: caller.1,
                            spawned,
                            bit: *bit,
                            key: key.clone(),
                            span: Span::dummy(),
                            targets,
                            unknown_reasons,
                        },
                    );
                }
            }
        }
        let values = self.candidates.matching(requested);
        for ((unit, target), bit, key) in values {
            result
                .entry(unit)
                .or_default()
                .values
                .push((target, bit, key));
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn flow_index_applies_matching_shapes_and_rejects_any_mismatch() {
        use crate::semantic::{function_flow::FunctionFlowReason, indirect_lock::IndirectCall};
        let unit = UnitId::ENTRY;
        let caller = FunctionId::free("caller");
        let target = FunctionId::free("target");
        let call = |bit: u64, spawned: bool| IndirectCall {
            interaction: None,
            caller,
            spawned,
            bit,
            key: Some("fn(i64)->i64".into()),
            span: Span::dummy(),
            targets: None,
            unknown_reasons: Vec::new(),
        };
        let body = |calls: Vec<IndirectCall>| IndirectInputs {
            calls,
            ..Default::default()
        };
        let resolved = IndirectCall {
            targets: Some(vec![target]),
            ..call(1, false)
        };
        let open = IndirectCall {
            unknown_reasons: vec![FunctionFlowReason::UnknownStorage],
            ..call(2, false)
        };
        let mut flow = FlowIndex::default();
        flow.add(unit, &[resolved, open]);
        // Matching calls take the flowed shapes, in order.
        let applied = flow
            .apply(unit, body(vec![call(1, false), call(2, false)]))
            .unwrap();
        assert_eq!(applied.calls[0].targets, Some(vec![target]));
        assert!(applied.calls[1].unresolved());
        // A body without calls needs no index.
        assert!(FlowIndex::default().apply(unit, body(vec![])).is_some());
        // Any mismatch is refused instead of keeping a guessed closed shape.
        for calls in [
            vec![call(1, false)],
            vec![call(1, false), call(2, false), call(2, false)],
            vec![call(1, false), call(4, false)],
            vec![call(1, false), call(2, true)],
            vec![call(2, false), call(1, false)],
        ] {
            assert!(flow.apply(unit, body(calls)).is_none());
        }
        assert!(
            FlowIndex::default()
                .apply(unit, body(vec![call(1, false)]))
                .is_none()
        );
        let other = IndirectCall {
            caller: FunctionId::free("other"),
            ..call(1, false)
        };
        assert!(flow.apply(unit, body(vec![other])).is_none());
    }
    #[test]
    fn retained_indirect_spawn_mode_changes_match_cold_and_preserve_mixed_calls() {
        use crate::semantic::{
            call_graph::CallSites, effects::RuntimeEffects, indirect_lock::IndirectCall,
        };
        let unit = UnitId::ENTRY;
        let caller = FunctionId::free("caller");
        let first = BodyId::fresh();
        let second = BodyId::fresh();
        let inputs = |modes: &[bool]| IndirectInputs {
            calls: modes
                .iter()
                .map(|&spawned| IndirectCall {
                    interaction: None,
                    caller,
                    spawned,
                    bit: 1,
                    key: Some("fn()->void".into()),
                    span: Span::dummy(),
                    targets: None,
                    unknown_reasons: Vec::new(),
                })
                .collect(),
            ..Default::default()
        };
        let requested = HashSet::from([(unit, caller)]);
        let mut warm = State::default();
        warm.replace(unit, first, Some(inputs(&[true])));
        let mut previously_spawned = true;
        for modes in [
            vec![false],
            vec![false, true],
            vec![true],
            vec![false, true],
            vec![],
            vec![true],
            vec![],
        ] {
            let current = inputs(&modes);
            let changed = warm.replace(unit, second, Some(current.clone()));
            let spawned = !modes.contains(&false);
            assert_eq!(
                changed.contains(&(unit, caller)),
                spawned != previously_spawned
            );
            previously_spawned = spawned;
            let mut cold = State::default();
            cold.replace(unit, first, Some(inputs(&[true])));
            cold.replace(unit, second, Some(current.clone()));
            assert_eq!(warm.calls, cold.calls);
            assert_eq!(warm.caller_keys, cold.caller_keys);
            assert_eq!(warm.direct_caller_keys, cold.direct_caller_keys);
            let projected = warm.inputs(&requested);
            let calls = &projected[&unit].calls;
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].spawned, spawned);
            let mut sites = CallSites::default();
            sites.record_target(calls[0].bound(), calls[0].spawned);
            assert_eq!(
                sites
                    .transmission_mask(&calls[0].bound())
                    .contains(RuntimeEffects::MAY_SUSPEND),
                !spawned
            );
            assert!(warm.replace(unit, second, Some(current)).is_empty());
        }
        assert!(warm.replace(unit, second, None).is_empty());
        assert_eq!(warm.replace(unit, first, None), requested);
        assert!(warm.inputs(&requested).is_empty());
        assert!(warm.direct_caller_keys.is_empty());
    }

    #[test]
    fn retained_indirect_reference_counts_remove_last_candidate_and_call() {
        let unit = UnitId::ENTRY;
        let first = BodyId::fresh();
        let second = BodyId::fresh();
        let caller_body = BodyId::fresh();
        let caller = FunctionId::free("caller");
        let values = IndirectInputs {
            values: vec![crate::semantic::indirect_lock::FunctionValue {
                creator: None,
                target: None,
                bit: 1,
                span: Span::new(0, 1, 1, 1),
                key: None,
            }],
            ..Default::default()
        };
        let calls = IndirectInputs {
            calls: vec![crate::semantic::indirect_lock::IndirectCall {
                interaction: None,
                caller,
                spawned: false,
                bit: 1,
                key: Some("fn()->void".into()),
                span: Span::dummy(),
                targets: None,
                unknown_reasons: Vec::new(),
            }],
            ..Default::default()
        };
        let mut state = State::default();
        let wildcard = SyntheticKind::Indirect {
            slot: 0,
            wildcard: true,
        };
        state.replace(unit, caller_body, Some(calls));
        state.replace(unit, first, Some(values.clone()));
        assert!(state.replace(unit, second, Some(values.clone())).is_empty());
        assert!(state.active(&indirect::wild_bucket_id(0), wildcard));
        assert!(state.active("renamed wildcard", wildcard));
        assert!(!state.active(&indirect::wild_bucket_id(0), SyntheticKind::Source));
        assert!(!state.active(
            &indirect::wild_bucket_id(0),
            SyntheticKind::Indirect {
                slot: 64,
                wildcard: true,
            },
        ));
        assert!(state.replace(unit, first, Some(values)).is_empty());
        assert!(state.replace(unit, first, None).is_empty());
        assert!(state.active(&indirect::wild_bucket_id(0), wildcard));
        let affected = state.replace(unit, second, None);
        assert!(affected.contains(&(unit, caller)));
        assert!(!state.active(&indirect::wild_bucket_id(0), wildcard));
        assert!(state.active(
            &indirect::typed_bucket_id(0, "fn()->void"),
            SyntheticKind::Indirect {
                slot: 0,
                wildcard: false,
            },
        ));
        state.replace(unit, caller_body, None);
        assert!(
            state.owners.is_empty()
                && state.candidates.is_empty()
                && state.calls.is_empty()
                && state.arity_calls.is_empty()
                && state.caller_keys.is_empty()
                && state.direct_caller_keys.is_empty()
                && state.active_ids.is_empty()
                && state.typed_calls.is_empty()
                && state.shapes.is_empty()
        );
    }
    #[test]
    fn retained_indirect_duplicate_candidates_do_not_visit_unrelated_callers() {
        for count in [8, 32, 128] {
            let unit = UnitId::ENTRY;
            let first = BodyId::fresh();
            let duplicate = BodyId::fresh();
            let mut state = State::default();
            for i in 0..count {
                state.replace(
                    unit,
                    BodyId::fresh(),
                    Some(IndirectInputs {
                        calls: vec![crate::semantic::indirect_lock::IndirectCall {
                            interaction: None,
                            caller: FunctionId::free(format!("caller_{i}")),
                            spawned: false,
                            bit: 1,
                            key: Some("fn()->void".into()),
                            span: Span::dummy(),
                            targets: None,
                            unknown_reasons: Vec::new(),
                        }],
                        ..Default::default()
                    }),
                );
            }
            let values = IndirectInputs {
                values: vec![crate::semantic::indirect_lock::FunctionValue {
                    creator: None,
                    target: None,
                    bit: 1,
                    span: Span::new(0, 1, 1, 1),
                    key: None,
                }],
                ..Default::default()
            };
            assert_eq!(
                state.replace(unit, first, Some(values.clone())).len(),
                count
            );
            assert!(state.replace(unit, duplicate, Some(values)).is_empty());
            assert!(state.replace(unit, first, None).is_empty());
            assert_eq!(state.replace(unit, duplicate, None).len(), count);
        }
    }
}
