//! Declaration obligations remain independent of caller-facing write witnesses.
use super::*;

#[cfg(test)]
thread_local! {
    static OBLIGATION_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static OBLIGATION_EDGES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Mode {
    Outer,
    Deep,
}

#[derive(Default)]
pub(super) struct Local {
    unknown: bool,
    obligations: Vec<(Id, Mode)>,
    calls: Vec<(Id, Vec<Id>)>,
}

pub(super) struct Mapped(Local);

impl Local {
    pub(super) fn collect(g: &Payloads) -> Self {
        let mut value = Self {
            unknown: g.unsupported
                || g.opaque
                || g.capability_opaque
                || !g.lambda_steps.is_empty()
                || !g.replacements.is_empty()
                || !g.invocations.is_empty(),
            ..Self::default()
        };
        value
            .obligations
            .extend(g.capability_arguments.iter().map(|&id| (id, Mode::Outer)));
        let observer_sites: HashSet<_> = g.observers_at.iter().map(|(site, _, _)| *site).collect();
        let private = private_destinations(g);
        for step in g.steps.iter().chain(g.callbacks.values().flatten()) {
            match step {
                Step::Write(target, _, source, at) => {
                    value.obligations.push((*target, Mode::Outer));
                    // Synchronization transfers payload ownership even when
                    // the freshly allocated destination stays in this body.
                    if at.is_some_and(|at| g.synchronized_writes.contains(&at))
                        || !private.contains(target)
                    {
                        value.obligations.push((*source, Mode::Deep));
                    }
                }
                Step::Writable(id) => value.obligations.push((*id, Mode::Deep)),
                Step::Invoke(..) => value.unknown = true,
                Step::CallEdge(id)
                    if !g.panic_only.contains(id)
                        && !matches!(g.nodes[*id], Node::Call(..))
                        && !observer_sites.contains(id) =>
                {
                    value.unknown = true
                }
                Step::Eval(_) | Step::CallEdge(_) | Step::Control(_) | Step::Exit(_) => {}
            }
        }
        // Resolved builtin writes can be recorded separately from ordered steps.
        for (at, write) in &g.writes {
            value.obligations.push((write.target, Mode::Outer));
            if g.synchronized_writes.contains(at) || !private.contains(&write.target) {
                value
                    .obligations
                    .extend(write.slots.iter().map(|(_, id)| (*id, Mode::Deep)));
            }
        }
        for node in &g.nodes {
            if let Node::Call(callee, args) = node {
                value.calls.push((*callee, args.clone()));
            }
        }
        value.calls.extend(
            g.observers_at
                .iter()
                .map(|(_, callee, args)| (*callee, args.clone())),
        );
        value
    }

    pub(super) fn roots(&self) -> impl Iterator<Item = Id> + '_ {
        self.obligations
            .iter()
            .map(|(id, _)| *id)
            .chain(self.calls.iter().flat_map(|(_, args)| args.iter().copied()))
    }

    pub(super) fn map(self, ids: &[Id]) -> Mapped {
        Mapped(Self {
            unknown: self.unknown,
            obligations: self
                .obligations
                .into_iter()
                .map(|(id, mode)| (ids[id], mode))
                .collect(),
            calls: self
                .calls
                .into_iter()
                .map(|(callee, args)| (callee, args.into_iter().map(|id| ids[id]).collect()))
                .collect(),
        })
    }
}

// A sufficient all-operation privacy proof. Returning a value preserves its
// alias summary; passing/storing it elsewhere can expose it before a later
// write, so all such uses invalidate privacy independent of control order.
fn private_destinations(g: &Payloads) -> HashSet<Id> {
    let mut escaped = HashSet::new();
    let mut pending = g.capability_arguments.clone();
    pending.extend(g.replacements.iter().map(|(_, id)| *id));
    pending.extend(
        g.observers_at
            .iter()
            .flat_map(|(_, _, args)| args.iter().copied()),
    );
    for node in &g.nodes {
        match node {
            Node::Call(_, args) => pending.extend(args),
            Node::Site(_, slots) => pending.extend(slots.iter().map(|(_, id)| id)),
            _ => {}
        }
    }
    for step in g.steps.iter().chain(g.callbacks.values().flatten()) {
        match step {
            Step::Write(_, _, source, _) | Step::Writable(source) => pending.push(*source),
            Step::Invoke(target, args, _, _) => {
                pending.push(*target);
                pending.extend(args);
            }
            _ => {}
        }
    }
    pending.extend(
        g.writes
            .values()
            .flat_map(|w| w.slots.iter().map(|(_, id)| *id)),
    );
    while let Some(id) = pending.pop() {
        if escaped.insert(id) {
            g.nodes[id].each(|child| pending.push(child));
        }
    }
    g.nodes
        .iter()
        .enumerate()
        .filter_map(|(id, node)| {
            (matches!(node, Node::Site(false, _)) && !escaped.contains(&id)).then_some(id)
        })
        .collect()
}

impl Arena {
    pub(super) fn solve_capability_demands(&mut self, proofs: &Proofs, facts: &mut [Effect]) {
        // This dependency graph includes scalar/void observers. It must not
        // change the return solver's treatment of recursive storage results.
        let mut needed = HashSet::new();
        let mut pending: Vec<_> = proofs
            .bodies
            .iter()
            .enumerate()
            .filter_map(|(id, body)| {
                (body.capability_candidate
                    && !facts[id].unknown
                    && self
                        .demands
                        .get(&id)
                        .is_some_and(|mapped| !mapped.0.unknown))
                .then_some(id)
            })
            .collect();
        while let Some(id) = pending.pop() {
            if !needed.insert(id) {
                continue;
            }
            if let Some(mapped) = self.demands.get(&id) {
                pending.extend(mapped.0.calls.iter().map(|(callee, _)| *callee));
            } else if id >= proofs.bodies.len() {
                pending.extend(&proofs.families[id]);
            }
        }
        let mut missing = vec![0; facts.len()];
        let mut users = vec![Vec::new(); facts.len()];
        for (id, count) in missing.iter_mut().enumerate() {
            if !needed.contains(&id) {
                continue;
            }
            let mut dependencies = HashSet::new();
            if let Some(mapped) = self.demands.get(&id) {
                dependencies.extend(mapped.0.calls.iter().map(|(callee, _)| *callee));
            } else if id >= proofs.bodies.len() {
                dependencies.extend(proofs.families[id].iter().copied());
            }
            *count = dependencies.len();
            for callee in dependencies {
                users[callee].push(id);
            }
        }
        let mut ready: Vec<_> = missing
            .iter()
            .enumerate()
            .filter_map(|(i, n)| (*n == 0 && needed.contains(&i)).then_some(i))
            .collect();
        let mut expressions: Vec<Option<[Id; 2]>> = vec![None; facts.len()];
        while let Some(id) = ready.pop() {
            let expression = if facts[id].unknown {
                None
            } else if let Some(mapped) = self.demands.remove(&id) {
                self.compose_demands(mapped.0, &expressions)
            } else if id >= proofs.bodies.len() && !proofs.families[id].is_empty() {
                let arms: Option<Vec<_>> = proofs.families[id]
                    .iter()
                    .map(|&c| expressions[c])
                    .collect();
                arms.map(|arms| {
                    [
                        self.join(arms.iter().map(|v| v[0]).collect()),
                        self.join(arms.iter().map(|v| v[1]).collect()),
                    ]
                })
            } else {
                None
            };
            if let Some(roots) = expression {
                facts[id].local_capability_demand = self.demanded_parameters(roots);
            }
            expressions[id] = expression;
            for &caller in &users[id] {
                missing[caller] -= 1;
                if missing[caller] == 0 {
                    ready.push(caller);
                }
            }
        }
    }

    fn compose_demands(
        &mut self,
        local: Local,
        expressions: &[Option<[Id; 2]>],
    ) -> Option<[Id; 2]> {
        if local.unknown {
            return None;
        }
        let mut roots = [Vec::new(), Vec::new()];
        for (id, mode) in local.obligations {
            roots[usize::from(mode == Mode::Deep)].push(id);
        }
        for (callee, args) in local.calls {
            let values = expressions[callee]?;
            if values == [PLAIN, PLAIN] {
                continue;
            }
            let env = self.environment(&args, false);
            for (mode, value) in values.into_iter().enumerate() {
                roots[mode].push(self.substitute(value, env));
            }
        }
        let [outer, deep] = roots;
        let outer = self.join(outer);
        let deep = self.join(deep);
        Some([
            self.abstract_obligation(outer, Mode::Outer),
            self.abstract_obligation(deep, Mode::Deep),
        ])
    }

    // Obligation identity is permission identity, not allocation identity.
    // Discard a fresh outer root before propagating its proof to callers; its
    // payload matters only to Deep, or to an already-resolved projection.
    fn abstract_obligation(&mut self, root: Id, mode: Mode) -> Id {
        let mut work = vec![(root, false)];
        while let Some((id, exit)) = work.pop() {
            if self.demand_roots.contains_key(&(id, mode)) {
                continue;
            }
            let children: Vec<_> = match &self.nodes[id] {
                Node::Join(arms) => arms.clone(),
                Node::Site(_, slots) if mode == Mode::Deep => {
                    slots.iter().map(|(_, id)| *id).collect()
                }
                _ => Vec::new(),
            };
            if !exit && !children.is_empty() {
                work.push((id, true));
                work.extend(children.into_iter().map(|id| (id, false)));
                continue;
            }
            let normalized = match &self.nodes[id] {
                Node::Parameter(_) | Node::Select(..) | Node::Unknown => id,
                Node::Join(_) | Node::Site(_, _) if !children.is_empty() => {
                    let mut roots: Vec<_> = children
                        .iter()
                        .map(|child| self.demand_roots[&(*child, mode)])
                        .collect();
                    roots.retain(|id| *id != PLAIN);
                    if roots.is_empty() {
                        PLAIN
                    } else {
                        self.join(roots)
                    }
                }
                _ => PLAIN,
            };
            self.demand_roots.insert((id, mode), normalized);
        }
        self.demand_roots[&(root, mode)]
    }

    fn demanded_parameters(&self, roots: [Id; 2]) -> Option<Vec<usize>> {
        let mut pending = vec![(roots[0], Mode::Outer), (roots[1], Mode::Deep)];
        let mut visited = HashSet::new();
        let mut params = Vec::new();
        while let Some((id, mode)) = pending.pop() {
            if !visited.insert((id, mode)) {
                continue;
            }
            #[cfg(test)]
            OBLIGATION_VISITS.set(OBLIGATION_VISITS.get() + 1);
            #[cfg(test)]
            {
                let edges = match &self.nodes[id] {
                    Node::Join(arms) => arms.len(),
                    Node::Select(..) => 1,
                    Node::Site(_, slots) if mode == Mode::Deep => slots.len(),
                    _ => 0,
                };
                OBLIGATION_EDGES.set(OBLIGATION_EDGES.get() + edges);
            }
            match &self.nodes[id] {
                Node::Unknown | Node::Call(..) => return None,
                Node::Parameter(p) => {
                    if params.len() <= *p {
                        params.resize(*p + 1, false);
                    }
                    params[*p] = true;
                }
                Node::Join(arms) => pending.extend(arms.iter().map(|&id| (id, mode))),
                Node::Select(base, _) => pending.push((*base, mode)),
                Node::Site(_, slots) if mode == Mode::Deep => {
                    pending.extend(slots.iter().map(|(_, id)| (*id, mode)))
                }
                Node::Site(..)
                | Node::Plain
                | Node::Acquired
                | Node::External
                | Node::Diverge
                | Node::Named(_) => {}
            }
        }
        Some(
            params
                .into_iter()
                .enumerate()
                .filter_map(|(i, used)| used.then_some(i))
                .collect(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arena() -> Arena {
        let mut arena = Arena::default();
        arena.intern(Node::Unknown);
        arena.intern(Node::Plain);
        arena
    }

    #[test]
    fn capability_demand_distinguishes_fresh_outer_and_borrowed_payload() {
        let mut arena = arena();
        let param = arena.intern(Node::Parameter(0));
        let field = Role::Field("row".into());
        let borrowed = arena.normalize(Node::Select(param, field.clone()));
        let site = arena.intern(Node::Site(false, vec![(field.clone(), borrowed)]));
        assert_eq!(arena.demanded_parameters([site, PLAIN]), Some(vec![]));
        assert_eq!(arena.demanded_parameters([PLAIN, site]), Some(vec![0]));
        let selected = arena.normalize(Node::Select(site, field));
        assert_eq!(arena.demanded_parameters([selected, PLAIN]), Some(vec![0]));
        assert_eq!(arena.demanded_parameters([UNKNOWN, PLAIN]), None);
    }

    #[test]
    fn capability_demand_substitutes_obligations_before_formal_projection() {
        let mut arena = arena();
        let param = arena.intern(Node::Parameter(0));
        let field = Role::Field("row".into());
        let selected = arena.normalize(Node::Select(param, field.clone()));
        let fresh = arena.intern(Node::Site(false, vec![(field, selected)]));
        for (callee, expected) in [(param, vec![]), (selected, vec![0])] {
            let local = Local {
                calls: vec![(0, vec![fresh])],
                ..Default::default()
            };
            let expression = arena
                .compose_demands(local, &[Some([callee, PLAIN])])
                .unwrap();
            assert_eq!(arena.demanded_parameters(expression), Some(expected));
        }
    }

    #[test]
    fn capability_demand_retains_suppressed_writes_and_all_control_arms() {
        let graph = Payloads {
            nodes: vec![
                Node::Unknown,
                Node::Plain,
                Node::Parameter(0),
                Node::Parameter(1),
            ],
            steps: vec![
                Step::Write(2, Role::Element, PLAIN, None),
                Step::Writable(3),
            ],
            ..Default::default()
        };
        let local = Local::collect(&graph);
        assert!(local.obligations.contains(&(2, Mode::Outer)));
        assert!(local.obligations.contains(&(3, Mode::Deep)));
        assert!(!local.unknown);
        let nested = Payloads {
            capability_opaque: true,
            ..graph
        };
        assert!(Local::collect(&nested).unknown);
    }
    #[test]
    fn capability_demand_visits_shared_depth_and_fanout_once() {
        for depth in [4, 16, 64, 256] {
            for width in [2, 8, 32] {
                let mut arena = arena();
                let mut root = arena.intern(Node::Parameter(0));
                for _ in 0..depth {
                    root = arena.intern(Node::Site(
                        false,
                        (0..width)
                            .map(|i| (Role::Field(i.to_string()), root))
                            .collect(),
                    ));
                }
                OBLIGATION_VISITS.set(0);
                OBLIGATION_EDGES.set(0);
                assert_eq!(arena.demanded_parameters([PLAIN, root]), Some(vec![0]));
                assert_eq!(OBLIGATION_VISITS.get(), depth + 2);
                assert_eq!(OBLIGATION_EDGES.get(), depth * width);
                println!(
                    "capability depth={depth} width={width} nodes={} edges={}",
                    OBLIGATION_VISITS.get(),
                    OBLIGATION_EDGES.get()
                );
            }
        }
    }
    #[test]
    fn capability_demand_private_site_rejects_prior_or_later_escape() {
        let field = Role::Field("row".into());
        let mut graph = Payloads {
            nodes: vec![
                Node::Unknown,
                Node::Plain,
                Node::Parameter(0),
                Node::Site(false, vec![]),
            ],
            steps: vec![Step::Write(3, field.clone(), 2, None)],
            exits: vec![3],
            ..Default::default()
        };
        assert!(private_destinations(&graph).contains(&3));
        assert!(
            !Local::collect(&graph)
                .obligations
                .contains(&(2, Mode::Deep))
        );
        for before in [false, true] {
            let mut escaped = graph.clone();
            escaped
                .steps
                .insert(usize::from(!before), Step::Write(2, field.clone(), 3, None));
            assert!(!private_destinations(&escaped).contains(&3));
            assert!(
                Local::collect(&escaped)
                    .obligations
                    .contains(&(2, Mode::Deep))
            );
        }
        graph.capability_arguments.push(3);
        assert!(!private_destinations(&graph).contains(&3));
    }
}
