//! Closed private callable inputs, including transitive formal forwarding.
use super::*;

type Target = (Id, Result<Span, (Id, Option<(Id, Id)>)>);

#[derive(Default)]
struct Vertex {
    targets: HashSet<Target>,
    ordered: Vec<Target>,
    users: Vec<usize>,
    unknown: bool,
}

#[derive(Default)]
struct Graph {
    vertices: Vec<Vertex>,
    pending: VecDeque<(usize, Option<Target>)>,
    #[cfg(test)]
    deliveries: usize,
}

impl Graph {
    fn insert(&mut self, id: usize, target: Option<Target>) {
        // A named declaration has no creating environment. Publication does
        // not consult its caller; retaining callers here would multiply the
        // same fact across every forwarding edge before deduplicating it.
        // Closure and captured-environment descriptors keep their full context.
        let target = target.map(|(caller, value)| (if value.is_ok() { 0 } else { caller }, value));
        let vertex = &mut self.vertices[id];
        let changed = match target {
            Some(target) => {
                if vertex.targets.insert(target) {
                    vertex.ordered.push(target);
                    true
                } else {
                    false
                }
            }
            None => !std::mem::replace(&mut vertex.unknown, true),
        };
        if changed {
            #[cfg(test)]
            CLOSED_INPUT_FACTS.set(CLOSED_INPUT_FACTS.get() + 1);
            self.pending.push_back((id, target));
        }
    }

    fn propagate(&mut self) {
        while let Some((id, target)) = self.pending.pop_front() {
            // Captures belong to the original creating context. Forwarding
            // their descriptor without substituting that context is not proof.
            let target = target.filter(|(_, value)| !matches!(value, Err((_, Some(_)))));
            let users: Vec<_> = self.vertices[id].users.to_vec();
            for user in users {
                #[cfg(test)]
                {
                    self.deliveries += 1;
                    CLOSED_INPUT_DELIVERIES.set(CLOSED_INPUT_DELIVERIES.get() + 1);
                }
                self.insert(user, target);
            }
        }
    }

    fn solve(&mut self) {
        self.propagate();
        for id in 0..self.vertices.len() {
            if self.vertices[id].targets.is_empty() {
                self.insert(id, None);
            }
        }
        self.propagate();
    }
}

struct Operands {
    aliases: Vec<Vec<Id>>,
    independent: HashMap<(Id, Id), (Id, Option<Id>)>,
    forwarders: HashMap<(Id, Id), Id>,
}

impl Operands {
    fn new(programs: &[Program], extra: &[Program], start: usize) -> Self {
        let mut result = Self {
            aliases: programs.iter().map(Program::stable_slot_aliases).collect(),
            independent: HashMap::new(),
            forwarders: HashMap::new(),
        };
        for (caller, program) in programs.iter().enumerate() {
            for closure in &program.closures {
                if closure.captures.iter().all(|&v| v == PLAIN) {
                    result
                        .independent
                        .insert((caller, closure.value), (closure.body, None));
                } else if let Some(k) = closure
                    .body
                    .checked_sub(start)
                    .and_then(|i| extra.get(i))
                    .and_then(|body| body.forwarded_capture(closure.captures.len()))
                {
                    result
                        .forwarders
                        .insert((caller, closure.value), closure.captures[k]);
                } else {
                    result
                        .independent
                        .insert((caller, closure.value), (caller, Some(closure.value)));
                }
            }
        }
        result
    }

    fn resolve(&self, caller: Id, value: Id) -> Option<Id> {
        let mut value = self.aliases[caller][value];
        let mut seen = HashSet::new();
        while let Some(&captured) = self.forwarders.get(&(caller, value)) {
            if !seen.insert(value) {
                return None;
            }
            value = self.aliases[caller][captured];
        }
        Some(value)
    }
}

// This graph proves target sets only. It never rewrites executable operands
// or equates a collection allocation with one of its stored callables.
fn operand_graph(
    graph: &mut Graph,
    programs: &[Program],
    operands: &Operands,
    formals: &HashMap<(Id, CallbackSlot), usize>,
    initializer: impl Fn(Id, Id) -> bool,
) -> Vec<Vec<usize>> {
    let mut vertices = Vec::with_capacity(programs.len());
    for (caller, body) in programs.iter().enumerate() {
        let base = graph.vertices.len();
        graph
            .vertices
            .resize_with(base + body.nodes.len(), Vertex::default);
        let ids: Vec<_> = (base..graph.vertices.len()).collect();
        let private = body.private_sites(false, |id| initializer(caller, id));
        let mut fields: HashMap<(Id, Role), Vec<Id>> = HashMap::new();
        for (site, node) in body.nodes.iter().enumerate() {
            if private[site]
                && let Node::Site(false, values) = node
            {
                for (role, value) in values {
                    fields.entry((site, role.clone())).or_default().push(*value);
                }
            }
        }
        for (value, node) in body.nodes.iter().enumerate() {
            let id = ids[value];
            if let Node::Named(span) = node {
                graph.insert(id, Some((caller, Ok(*span))));
            } else if let Node::Parameter(slot) = node {
                if let Some(&source) = formals.get(&(caller, CallbackSlot::Direct(*slot))) {
                    graph.vertices[source].users.push(id);
                } else {
                    graph.insert(id, None);
                }
            } else if let Some(&(root, None)) = operands.independent.get(&(caller, value)) {
                graph.insert(id, Some((caller, Err((root, None)))));
            } else {
                let values = match node {
                    Node::Join(values) => Some(values),
                    Node::Select(site, role) => fields.get(&(*site, role.clone())),
                    _ => None,
                };
                if let Some(values) = values.filter(|values| !values.is_empty()) {
                    for &source in values {
                        graph.vertices[ids[source]].users.push(id);
                    }
                } else {
                    // Captured environments require the original call context.
                    // Existing direct descriptors retain it; a collection is
                    // not permission to invent or merge that context.
                    graph.insert(id, None);
                }
            }
        }
        vertices.push(ids);
    }
    vertices
}

pub(super) fn collect(
    proofs: &Proofs,
    programs: &[Program],
    extra: &[Program],
    start: usize,
    references: HashMap<Id, Vec<(Id, Id)>>,
) -> Vec<ClosedInput> {
    if references.is_empty() {
        return Vec::new();
    }
    let operands = Operands::new(programs, extra, start);
    let keys: Vec<_> = (0..programs.len())
        .flat_map(|callee| {
            proofs
                .closed
                .get(&callee)
                .into_iter()
                .flat_map(move |(_, _, slots)| slots.iter().map(move |&slot| (callee, slot)))
        })
        .collect();
    let index: HashMap<_, _> = keys.iter().enumerate().map(|(i, &key)| (key, i)).collect();
    let mut graph = Graph {
        vertices: (0..keys.len()).map(|_| Vertex::default()).collect(),
        ..Default::default()
    };
    let operand_vertices = operand_graph(&mut graph, programs, &operands, &index, |owner, id| {
        proofs.bodies[owner].immutable_carriers.contains(&id)
    });
    for (id, &(callee, slot)) in keys.iter().enumerate() {
        let (span, count, _) = &proofs.closed[&callee];
        let sites = references.get(&callee).map_or(&[][..], Vec::as_slice);
        if sites.len() != *count || proofs.escaped.contains(span) {
            graph.insert(id, None);
            continue;
        }
        for &(caller, at) in sites {
            let body = &programs[caller];
            let Some(values) = slot.actuals(&proofs.bodies[caller], body, at) else {
                graph.insert(id, None);
                continue;
            };
            for &value in values {
                let Some(value) = operands.resolve(caller, value) else {
                    graph.insert(id, None);
                    continue;
                };
                if let Node::Parameter(parameter) = body.nodes[value] {
                    // Keep the existing context-preserving recursive case.
                    if caller == callee && slot == CallbackSlot::Direct(parameter) {
                        continue;
                    }
                    if let Some(&source) = index.get(&(caller, CallbackSlot::Direct(parameter))) {
                        let users = &mut graph.vertices[source].users;
                        // Destinations are visited in order; repeated actuals
                        // for this slot cannot add a duplicate dependency.
                        if users.last() != Some(&id) {
                            users.push(id);
                        }
                    } else {
                        graph.insert(id, None);
                    }
                } else if let Node::Named(span) = body.nodes[value] {
                    graph.insert(id, Some((caller, Ok(span))));
                } else if let Some(&(root, captured)) = operands.independent.get(&(caller, value)) {
                    graph.insert(
                        id,
                        Some((caller, Err((root, captured.map(|value| (value, at)))))),
                    );
                } else {
                    graph.vertices[operand_vertices[caller][value]]
                        .users
                        .push(id);
                }
            }
        }
    }
    for vertex in &mut graph.vertices {
        vertex.users.sort_unstable();
        vertex.users.dedup();
    }
    graph.solve();
    #[cfg(test)]
    CLOSED_INPUT_STATE.set(
        CLOSED_INPUT_STATE.get().max(
            graph
                .vertices
                .iter()
                .map(|v| 1 + v.targets.len() + v.ordered.len() + v.users.len())
                .sum(),
        ),
    );
    keys.into_iter()
        .zip(graph.vertices)
        .filter_map(|((callee, slot), vertex)| {
            if vertex.unknown || vertex.targets.is_empty() {
                return None;
            }
            Some((callee, slot.index(), vertex.ordered))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callable_formal_fan_in_matches_unfactored_flow() {
        let names = [Span::new(1, 2, 1, 1), Span::new(3, 4, 1, 3)];
        let named = HashMap::from([(names[0], 0), (names[1], 1)]);
        for formals in [1, 4, 16] {
            for actual_count in [1, 4, 16] {
                for uses in [1, 4, 16] {
                    for mode in ["known", "mixed", "missing", "empty"] {
                        let consumer = Program {
                            nodes: (0..formals)
                                .flat_map(|p| std::iter::repeat_n(Node::Parameter(p), uses))
                                .collect(),
                            exits: vec![0],
                            ..Default::default()
                        };
                        let producer = Program {
                            nodes: (0..formals)
                                .flat_map(|p| {
                                    (0..actual_count).map(move |a| {
                                        if mode == "mixed" && a == 0 {
                                            Node::Unknown
                                        } else {
                                            Node::Named(names[p % 2])
                                        }
                                    })
                                })
                                .collect(),
                            exits: vec![0],
                            ..Default::default()
                        };
                        let offsets = [2, 2 + consumer.nodes.len()];
                        let size = offsets[1] + producer.nodes.len();
                        let actuals = (0..formals)
                            .filter(|_| mode != "missing")
                            .map(|p| {
                                (
                                    (0, p),
                                    if mode == "empty" {
                                        vec![]
                                    } else {
                                        (0..actual_count)
                                            .map(|a| offsets[1] + p * actual_count + a)
                                            .collect()
                                    },
                                )
                            })
                            .collect();
                        let bodies = [&consumer, &producer];
                        CALLABLE_FLOW_FACTS.set(0);
                        CALLABLE_FLOW_EDGES.set(0);
                        let actual = CallableFlow::build(
                            &bodies,
                            &offsets,
                            size,
                            &named,
                            &actuals,
                            &HashSet::new(),
                        );
                        let edges = CALLABLE_FLOW_EDGES.get();
                        let facts = CALLABLE_FLOW_FACTS.get();
                        let state = CALLABLE_FLOW_STATE.get();
                        WITHOUT_FORMAL_PORTS.set(true);
                        let expected = CallableFlow::build(
                            &bodies,
                            &offsets,
                            size,
                            &named,
                            &actuals,
                            &HashSet::new(),
                        );
                        WITHOUT_FORMAL_PORTS.set(false);
                        assert_eq!(actual, expected, "{formals} {actual_count} {uses} {mode}");
                        assert!(edges <= formals * (actual_count + uses) + 2);
                        assert!(facts <= 3 * (size + formals + 2));
                        assert!(state <= 7 * (size + formals + 2));
                        println!(
                            "formal fan-in formals={formals} actuals={actual_count} uses={uses} mode={mode} edges={edges} facts={facts} state={state}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn published_named_callbacks_share_only_declaration_identity() {
        let first = Span::new(1, 2, 1, 1);
        let second = Span::new(3, 4, 1, 3);
        let mut effects = vec![Effect::default(), Effect::default()];
        let bodies = Arc::new(Vec::<Program>::new().into());
        let labels = Arc::new(HashMap::new());
        Proofs::publish_callbacks(
            &mut effects,
            vec![(
                0,
                0,
                vec![
                    (0, Ok(first)),
                    (1, Ok(first)),
                    (1, Ok(second)),
                    (0, Err((0, None))),
                    (1, Err((0, None))),
                    (0, Err((0, Some((0, 1))))),
                    (1, Err((1, Some((0, 1))))),
                ],
            )],
            (&[true, true], &[0, 0], &[true, true]),
            &bodies,
            &bodies,
            &labels,
        );
        let targets = &effects[0].callbacks[&0];
        assert_eq!(targets.len(), 6);
        assert_eq!(
            targets
                .iter()
                .filter(|v| matches!(v, CallableInput::Named(_)))
                .count(),
            2
        );
        assert_eq!(
            targets
                .iter()
                .filter(|v| matches!(v, CallableInput::Closure(_)))
                .count(),
            2
        );
        assert_eq!(
            targets
                .iter()
                .filter(|v| matches!(v, CallableInput::Environment { .. }))
                .count(),
            2
        );
    }

    fn graph(size: usize) -> Graph {
        Graph {
            vertices: (0..size).map(|_| Vertex::default()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn named_input_propagation_bounds_callers_depth_and_fanout() {
        let name = Span::new(1, 2, 1, 1);
        for callers in [1, 8, 64] {
            for depth in [1, 8, 32] {
                for width in [1, 4] {
                    for unknown in [false, true] {
                        let mut graph = graph(1 + depth * width);
                        graph.vertices[0].users.extend(1..=width);
                        for layer in 1..depth {
                            for column in 0..width {
                                graph.vertices[1 + (layer - 1) * width + column]
                                    .users
                                    .extend(1 + layer * width..1 + (layer + 1) * width);
                            }
                        }
                        // A grounded cycle must preserve the same fixed point.
                        let last = graph.vertices.len() - 1;
                        graph.vertices[last].users.push(0);
                        for caller in 0..callers {
                            graph.insert(0, Some((caller, Ok(name))));
                        }
                        if unknown {
                            graph.insert(0, None);
                        }
                        graph.solve();
                        let edges = width + (depth - 1) * width * width + 1;
                        assert_eq!(graph.deliveries, edges * (1 + usize::from(unknown)));
                        for vertex in &graph.vertices {
                            assert_eq!(vertex.targets, HashSet::from([(0, Ok(name))]));
                            assert_eq!(vertex.ordered, vec![(0, Ok(name))]);
                            assert_eq!(vertex.unknown, unknown);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn named_input_identity_preserves_distinct_names_and_contexts() {
        let first = Span::new(1, 2, 1, 1);
        let second = Span::new(3, 4, 1, 3);
        let mut graph = graph(2);
        graph.vertices[0].users.push(1);
        for caller in [3, 9] {
            graph.insert(0, Some((caller, Ok(first))));
            graph.insert(0, Some((caller, Ok(second))));
            graph.insert(0, Some((caller, Err((12, None)))));
            graph.insert(0, Some((caller, Err((12, Some((17, 23)))))));
        }
        graph.solve();
        assert_eq!(graph.vertices[0].targets.len(), 6);
        assert!(!graph.vertices[0].unknown);
        assert_eq!(
            graph.vertices[1].targets,
            HashSet::from([
                (0, Ok(first)),
                (0, Ok(second)),
                (3, Err((12, None))),
                (9, Err((12, None))),
            ])
        );
        assert!(graph.vertices[1].unknown);
        for caller in [3, 9] {
            assert!(
                graph.vertices[0]
                    .targets
                    .contains(&(caller, Err((12, Some((17, 23))))))
            );
        }
    }

    #[test]
    fn closed_input_forwarding_keeps_seed_owner_and_unknown_cycles() {
        let mut graph = graph(4);
        graph.vertices[0].users.push(1);
        graph.vertices[1].users.push(2);
        graph.vertices[2].users.push(1);
        graph.vertices[3].users.push(3);
        let target = (37, Err((52, None)));
        graph.insert(0, Some(target));
        graph.solve();
        assert_eq!(graph.vertices[2].targets, HashSet::from([target]));
        assert!(!graph.vertices[2].unknown);
        assert!(graph.vertices[3].unknown);
        graph.insert(0, None);
        graph.solve();
        assert!(graph.vertices[2].unknown);
    }

    #[test]
    fn closed_input_forwarding_does_not_erase_capture_context() {
        let mut graph = graph(2);
        graph.vertices[0].users.push(1);
        let target = (37, Err((37, Some((52, 61)))));
        graph.insert(0, Some(target));
        graph.solve();
        assert!(!graph.vertices[0].unknown);
        assert_eq!(graph.vertices[0].targets, HashSet::from([target]));
        assert!(graph.vertices[1].unknown);
    }
    #[test]
    fn closed_input_forwarding_bounds_depth_fanout_and_target_count() {
        for depth in [4, 16, 64] {
            for width in [2, 8] {
                for targets in [1, 4, 16] {
                    let mut graph = graph(1 + depth * width);
                    graph.vertices[0].users.extend(1..=width);
                    for layer in 1..depth {
                        for column in 0..width {
                            let id = 1 + (layer - 1) * width + column;
                            graph.vertices[id]
                                .users
                                .extend(1 + layer * width..1 + (layer + 1) * width);
                        }
                    }
                    for target in 0..targets {
                        graph.insert(0, Some((target, Err((100 + target, None)))));
                    }
                    graph.solve();
                    let edges = width + (depth - 1) * width * width;
                    assert_eq!(graph.deliveries, edges * targets);
                    assert!(
                        graph
                            .vertices
                            .iter()
                            .all(|v| !v.unknown && v.targets.len() == targets)
                    );
                    println!(
                        "closed inputs depth={depth} width={width} targets={targets} vertices={} edges={edges} deliveries={}",
                        graph.vertices.len(),
                        graph.deliveries
                    );
                }
            }
        }
    }
}

// Formal targets are closed only when every occurrence of the lexical
// body is invoked directly and none escapes through another operand role.
pub(super) fn lexical_actuals(
    bodies: &[&Program],
    offsets: &[Id],
    start: usize,
    proofs: &[ClosureProof],
    actuals: &mut HashMap<(Id, usize), Vec<Id>>,
) {
    struct Occurrence {
        body: Id,
        arity: usize,
        valid: bool,
        calls: Vec<Vec<Id>>,
    }
    let mut rejected = HashSet::new();
    for (parent, program) in bodies.iter().enumerate() {
        let mut occurrences = HashMap::<Id, Occurrence>::new();
        for closure in &program.closures {
            let Some(proof) = closure
                .body
                .checked_sub(start)
                .and_then(|id| proofs.get(id))
            else {
                continue;
            };
            if let Some(old) = occurrences.insert(
                closure.value,
                Occurrence {
                    body: closure.body,
                    arity: proof.arity,
                    valid: program.alternatives.is_empty()
                        && matches!(program.nodes.get(closure.value), Some(Node::Plain)),
                    calls: vec![],
                },
            ) {
                rejected.insert(old.body);
                rejected.insert(closure.body);
            }
        }
        if occurrences.is_empty() {
            continue;
        }
        for node in &program.nodes {
            node.each(|id| {
                if let Some(occurrence) = occurrences.get_mut(&id) {
                    occurrence.valid = false;
                }
            });
        }
        for id in program.exits.iter().chain(
            program
                .closures
                .iter()
                .flat_map(|closure| &closure.captures),
        ) {
            if let Some(occurrence) = occurrences.get_mut(id) {
                occurrence.valid = false;
            }
        }
        let mut operands = Vec::new();
        for step in &program.steps {
            operands.clear();
            match step {
                Step::Eval(id) if occurrences.contains_key(id) => (),
                Step::Invoke(target, args, output, _) => {
                    if let Some(occurrence) = occurrences.get_mut(target) {
                        occurrence.valid &= args.len() == occurrence.arity;
                        occurrence
                            .calls
                            .push(args.iter().map(|id| offsets[parent] + id).collect());
                    }
                    operands.extend(args);
                    operands.push(*output);
                }
                _ => step.inputs(&mut operands),
            }
            for id in &operands {
                if let Some(occurrence) = occurrences.get_mut(id) {
                    occurrence.valid = false;
                }
            }
        }
        for occurrence in occurrences.into_values() {
            if !occurrence.valid || occurrence.calls.is_empty() {
                rejected.insert(occurrence.body);
                continue;
            }
            for call in occurrence.calls {
                for (slot, value) in call.into_iter().enumerate() {
                    actuals
                        .entry((occurrence.body, slot))
                        .or_default()
                        .push(value);
                }
            }
        }
    }
    // A partially populated entry would falsely mean a complete target set.
    for body in rejected {
        if let Some(proof) = body.checked_sub(start).and_then(|id| proofs.get(id)) {
            for slot in 0..proof.arity {
                actuals.remove(&(body, slot));
            }
        }
    }
}

#[cfg(test)]
#[test]
fn lexical_input_inventory_poisoning_covers_every_occurrence() {
    let proof = ClosureProof {
        owner: 0,
        spans: vec![],
        arity: 1,
        references: HashSet::new(),
        panic_only: HashSet::new(),
        source_safe: true,
        obligation_free: true,
        immutable_carriers: HashSet::new(),
        children: vec![],
    };
    let child = Program {
        nodes: vec![Node::Parameter(0)],
        exits: vec![0],
        ..Default::default()
    };
    for mode in 0..6 {
        let mut parent = Program {
            nodes: vec![Node::Plain; 6],
            closures: vec![
                Closure {
                    value: 0,
                    body: 1,
                    captures: vec![],
                },
                Closure {
                    value: 1,
                    body: 1,
                    captures: vec![],
                },
            ],
            steps: vec![
                Step::Invoke(0, vec![2], 4, Vec::new()),
                Step::Invoke(1, vec![3], 5, Vec::new()),
            ],
            ..Default::default()
        };
        match mode {
            0 => (),
            1 => parent.exits.push(1),
            2 => parent
                .nodes
                .push(Node::Site(false, vec![(Role::Element, 1)])),
            3 => parent.steps[1] = Step::Invoke(1, vec![], 5, Vec::new()),
            4 => {
                parent.steps.pop();
            }
            5 => parent.closures[0].captures.push(1),
            _ => unreachable!(),
        }
        let mut actuals = HashMap::new();
        lexical_actuals(
            &[&parent, &child],
            &[0, 100],
            1,
            std::slice::from_ref(&proof),
            &mut actuals,
        );
        if mode == 0 {
            let values = actuals.get_mut(&(1, 0)).expect("complete lexical formal");
            values.sort_unstable();
            assert_eq!(values, &[2, 3]);
        } else {
            assert!(!actuals.contains_key(&(1, 0)), "mode {mode}");
        }
    }
}

#[cfg(test)]
#[test]
fn closed_operand_targets_preserve_private_roles_and_unknown_alternatives() {
    for role in [
        Role::Element,
        Role::Field("callback".into()),
        Role::Payload("Some".into(), 0),
    ] {
        for mode in 0..9 {
            let mut body = Program {
                nodes: vec![
                    Node::Named(Span::new(1, 2, 1, 1)),
                    Node::Named(Span::new(3, 4, 1, 3)),
                    Node::Site(
                        false,
                        vec![(role.clone(), 0), (role.clone(), 1), (role.clone(), 0)],
                    ),
                    Node::Select(2, role.clone()),
                ],
                ..Default::default()
            };
            match mode {
                0 => {}
                1 => body.nodes[1] = Node::Unknown,
                2 => body.nodes[3] = Node::Select(2, Role::Field("missing".into())),
                3 => body.steps.push(Step::Write(2, role.clone(), 0, None)),
                4 => body.steps.push(Step::Invoke(0, vec![2], 1, Vec::new())),
                5 => body.exits.push(2),
                6 => body.closures.push(Closure {
                    value: 1,
                    body: 0,
                    captures: vec![2],
                }),
                7 => body.nodes.push(Node::Site(false, vec![(Role::Element, 2)])),
                8 => {
                    body.nodes[1] = Node::Plain;
                    body.closures.push(Closure {
                        value: 1,
                        body: 0,
                        captures: vec![0],
                    });
                }
                _ => unreachable!(),
            }
            let programs = [body];
            let operands = Operands::new(&programs, &[], 1);
            let mut graph = Graph::default();
            let ids = operand_graph(&mut graph, &programs, &operands, &HashMap::new(), |_, _| {
                false
            });
            graph.solve();
            let result = &graph.vertices[ids[0][3]];
            assert_eq!(result.unknown, mode != 0, "role={role:?} mode={mode}");
            if mode == 0 {
                assert_eq!(result.targets.len(), 2);
            }
        }
    }
}

#[cfg(test)]
#[test]
fn closed_operand_targets_scale_and_handle_cycles() {
    for depth in [1, 8, 32] {
        for width in [1, 8, 32] {
            let mut body = Program::default();
            for i in 0..width {
                body.nodes.push(Node::Named(Span::new(i, i + 1, 1, 1)));
            }
            let site = body.nodes.len();
            body.nodes.push(Node::Site(
                false,
                (0..width).map(|i| (Role::Element, i)).collect(),
            ));
            let first = body.nodes.len();
            body.nodes.push(Node::Select(site, Role::Element));
            for _ in 0..depth {
                let previous = body.nodes.len() - 1;
                body.nodes.push(Node::Join(vec![previous, previous]));
            }
            let last = body.nodes.len() - 1;
            // A seeded recursive union is complete; an isolated cycle is not.
            body.nodes.push(Node::Join(vec![first, last + 1]));
            body.nodes.push(Node::Join(vec![last + 2]));
            let programs = [body];
            let operands = Operands::new(&programs, &[], 1);
            let mut graph = Graph::default();
            let ids = operand_graph(&mut graph, &programs, &operands, &HashMap::new(), |_, _| {
                false
            });
            for vertex in &mut graph.vertices {
                vertex.users.sort_unstable();
                vertex.users.dedup();
            }
            graph.solve();
            assert!(!graph.vertices[ids[0][last]].unknown);
            assert_eq!(graph.vertices[ids[0][last]].targets.len(), width);
            assert!(!graph.vertices[ids[0][last + 1]].unknown);
            assert!(graph.vertices[ids[0][last + 2]].unknown);
            println!(
                "closed operands depth={depth} width={width} vertices={} deliveries={} facts={}",
                graph.vertices.len(),
                graph.deliveries,
                graph
                    .vertices
                    .iter()
                    .map(|v| v.targets.len())
                    .sum::<usize>()
            );
            assert!(graph.deliveries <= width * (depth + 4));
        }
    }
}

#[cfg(test)]
#[test]
fn closed_operand_initializer_certificate_never_restores_exposed_sites() {
    for certified in [false, true] {
        for hazard in 0..5 {
            let mut body = Program {
                nodes: vec![
                    Node::Named(Span::new(1, 2, 1, 1)),
                    Node::Site(false, vec![(Role::Payload("Some".into(), 0), 0)]),
                    Node::Select(1, Role::Payload("Some".into(), 0)),
                ],
                steps: vec![Step::CallEdge(1)],
                ..Default::default()
            };
            match hazard {
                0 => {}
                1 => body
                    .steps
                    .push(Step::Write(1, Role::Payload("Some".into(), 0), 0, None)),
                2 => body.exits.push(1),
                3 => body.nodes[0] = Node::Unknown,
                4 => body.steps.push(Step::Invoke(0, vec![1], 2, Vec::new())),
                _ => unreachable!(),
            }
            let programs = [body];
            let operands = Operands::new(&programs, &[], 1);
            let mut graph = Graph::default();
            let ids = operand_graph(
                &mut graph,
                &programs,
                &operands,
                &HashMap::new(),
                |_, id| certified && id == 1,
            );
            graph.solve();
            assert_eq!(
                graph.vertices[ids[0][2]].unknown,
                !certified || hazard != 0,
                "certified={certified} hazard={hazard}"
            );
            assert!(programs[0].private_slots(false)[1].is_none());
        }
    }
}
