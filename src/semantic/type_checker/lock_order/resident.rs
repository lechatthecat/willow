//! A new lock cycle must contain an added or newly enabled edge. Project its forward
//! closure, including aliases and imported calls, onto a compact graph.
//! The local and closed-build passes share the transaction, but only the
//! latter may cross a unit boundary.
use super::*;
use crate::compiler_db::effects::LockOrderFacts;

type Node = (UnitId, usize);
type Members = HashMap<UnitId, HashSet<(usize, usize)>>;
type Units = HashMap<UnitId, LockOrderFacts>;

#[derive(Default)]
pub(crate) struct Aliases {
    pub(super) shared: HashMap<Node, Class>,
    equal: HashMap<Class, HashMap<UnitId, usize>>,
    known: HashMap<Type, Members>,
}

impl Aliases {
    pub(super) fn insert(&mut self, node: Node, class: &Class) {
        if class.shared() {
            self.shared.insert(node, class.clone());
            self.equal
                .entry(class.clone())
                .or_default()
                .insert(node.0, node.1);
        }
    }

    // A slot can survive its last use. Only live acquisitions belong
    // between the two halves of an unknown lock's type class.
    pub(super) fn acquire(&mut self, (unit, owner): Node, lock: usize, ty: &Type) {
        self.known
            .entry(ty.clone())
            .or_default()
            .entry(unit)
            .or_default()
            .insert((owner, lock));
    }

    pub(super) fn release(&mut self, (unit, owner): Node, lock: usize, ty: &Type) {
        if let Some(units) = self.known.get_mut(ty) {
            if let Some(members) = units.get_mut(&unit) {
                members.remove(&(owner, lock));
                if members.is_empty() {
                    units.remove(&unit);
                }
            }
            if units.is_empty() {
                self.known.remove(ty);
            }
        }
    }
}

pub(crate) struct Candidate<'a> {
    units: &'a Units,
    aliases: &'a Aliases,
    new: Aliases,
    types: HashMap<Node, &'a Type>,
    locks: HashSet<Node>,
    edits: HashMap<Node, &'a CallPatch>,
    held: HashMap<Node, Vec<(usize, Span, Anchor, HeldKind)>>,
    external: HashMap<Node, FunctionId>,
    functions: HashMap<(UnitId, FunctionId), usize>,
    seeds: HashMap<UnitId, Vec<usize>>,
}

impl<'a> Candidate<'a> {
    pub(crate) fn new(
        units: &'a Units,
        aliases: &'a Aliases,
        changes: &'a HashMap<UnitId, Vec<CallPatch>>,
        provisional: bool,
    ) -> Self {
        let mut candidate = Self {
            units,
            aliases,
            new: Aliases::default(),
            types: HashMap::new(),
            locks: HashSet::new(),
            edits: HashMap::new(),
            held: HashMap::new(),
            external: HashMap::new(),
            functions: HashMap::new(),
            seeds: HashMap::new(),
        };
        let mut visits = 0;
        for (&unit, patches) in changes {
            let input = &units[&unit].0;
            let mut next = input.graph.locks.len();
            let mut vacant = input.index.vacant.iter().rev().copied();
            for patch in patches {
                for (class, ty) in &patch.classes {
                    let node = (unit, next);
                    candidate.locks.insert(node);
                    candidate.new.insert(node, class);
                    if let Some(key) = ty {
                        candidate.types.insert(node, key);
                    }
                    next += 1;
                }
                for &id in &patch.functions {
                    let node = vacant.next().unwrap_or_else(|| {
                        next += 1;
                        next - 1
                    });
                    candidate.functions.insert((unit, id), node);
                }
                for &id in &patch.external {
                    candidate.external.insert((unit, next), id);
                    next += 1;
                }
                visits += patch.edges.len() + patch.added.len() + patch.held.len();
                for &(node, _) in &patch.edges {
                    if let Some(ty) = input
                        .lock_types
                        .get(&node)
                        .or_else(|| candidate.types.get(&(unit, node)).copied())
                        && !matches!(candidate.class((unit, node)), Some(Class::Type(_)))
                    {
                        candidate.new.acquire((unit, patch.root), node, ty);
                    }
                }
                candidate.edits.insert((unit, patch.root), patch);
                for &(from, to, span, kind) in &patch.held {
                    // A provisional graph has no prior acyclicity certificate.
                    // Reissue each implicated held edge, including equal ones.
                    if provisional || kind == HeldKind::Call {
                        candidate.seeds.entry(unit).or_default().push(to);
                    }
                    candidate.held.entry((unit, from)).or_default().push((
                        to,
                        span,
                        patch.origin,
                        kind,
                    ));
                }
                candidate.seeds.entry(unit).or_default().extend(
                    patch
                        .added
                        .iter()
                        .copied()
                        .filter(|&node| input.index.possible.get(node).copied().unwrap_or(true)),
                );
            }
        }
        if !changes.is_empty() {
            crate::query_stats::query_cache(|| {
                serde_json::json!({"lock_proof_stage":{"nodes":candidate.edits.len(),"edges":visits}}).to_string()
            });
        }
        candidate
    }

    fn class(&self, node: Node) -> Option<&Class> {
        self.new
            .shared
            .get(&node)
            .or_else(|| self.aliases.shared.get(&node))
    }

    fn index(&self, slice: &mut Slice, node: Node) -> usize {
        *slice.indices.entry(node).or_insert_with(|| {
            if let Some(class) = self.class(node) {
                *slice
                    .shared
                    .entry(class.clone())
                    .or_insert_with(|| slice.graph.node(true))
            } else {
                slice.graph.node(
                    self.locks.contains(&node)
                        || self.units[&node.0]
                            .0
                            .graph
                            .locks
                            .get(node.1)
                            .copied()
                            .unwrap_or(false),
                )
            }
        })
    }

    pub(crate) fn diagnostics(
        &self,
        local: Option<UnitId>,
        resolve: impl Fn(UnitId, FunctionId) -> Option<(UnitId, FunctionId)>,
        locate: impl Fn(Option<Anchor>, Span) -> Span,
        safe_call: impl Fn(Span) -> bool,
    ) -> Vec<Diagnostic> {
        let mut slice = Slice::default();
        scoped(&self.seeds, local, |unit, nodes| {
            slice
                .pending
                .extend(nodes.iter().map(|&n| ((unit, n), true)));
        });
        // A provider edit can change a call's argument-sensitive proof without
        // changing its caller's raw edges. Visit the held-occurrence index, not
        // the complete graph, and seed every currently unproved retained call.
        // This is linear in the sites already covered by the final wait solve.
        let selected = local.and_then(|unit| self.units.get_key_value(&unit));
        let units = selected
            .into_iter()
            .chain(
                self.units
                    .iter()
                    .take(if local.is_none() { self.units.len() } else { 0 }),
            );
        for (&unit, (input, _)) in units {
            for (&owner, occurrences) in &input.graph.held {
                if self.edits.contains_key(&(unit, owner)) {
                    continue;
                }
                let anchor = input.anchors.get(&owner).copied();
                for &(from, slot, kind) in occurrences {
                    slice.visits += 1;
                    if kind == HeldKind::Call {
                        let (to, span) = input.graph.edges[from][slot];
                        if !safe_call(locate(anchor, span)) {
                            slice.pending.push(((unit, to), true));
                        }
                    }
                }
            }
        }
        if slice.pending.is_empty() {
            return Vec::new();
        }
        let mut visited = HashSet::new();
        let mut expanded = HashSet::new();
        let mut members = HashSet::new();
        let mut typed = HashMap::<_, Vec<_>>::new();
        while let Some((key @ (unit, node), incoming)) = slice.pending.pop() {
            let input = &self.units[&unit].0;
            let class = self.class(key);
            // Reaching a known lock also reaches the outgoing side of
            // its opaque type. It cannot reach the other members unless
            // an actual acquisition reaches the incoming side.
            if incoming
                && let Some(Class::Type(ty)) = class
                && members.insert(ty)
            {
                for (aliases, edited) in [(self.aliases, false), (&self.new, true)] {
                    if let Some(units) = aliases.known.get(ty) {
                        scoped(units, local, |u, nodes| {
                            slice.visits += nodes.len();
                            slice.pending.extend(nodes.iter().filter_map(|&(owner, n)| {
                                (edited || !self.edits.contains_key(&(u, owner)))
                                    .then_some(((u, n), true))
                            }));
                        });
                    }
                }
            }
            if !visited.insert(key) {
                continue;
            }
            let from = self.index(&mut slice, key);
            if let Some(class) = class
                && expanded.insert(class.clone())
            {
                slice.aliases(self, class, local);
            }
            if !matches!(class, Some(Class::Type(_)))
                && let Some(ty) = input
                    .lock_types
                    .get(&node)
                    .or_else(|| self.types.get(&key).copied())
            {
                typed.entry(ty.clone()).or_default().push(from);
                let opaque = Class::Type(ty.clone());
                if expanded.insert(opaque.clone()) {
                    slice.aliases(self, &opaque, local);
                }
            }
            let changed = self.edits.get(&key);
            let edges = changed
                .map(|p| &p.edges)
                .or_else(|| input.graph.edges.get(node));
            for (slot, &(to, span)) in edges.into_iter().flatten().enumerate() {
                slice.visits += 1;
                let held = input.index.held.get(&(node, slot));
                let owner = held.map_or(node, |v| v.0);
                if owner != node && self.edits.contains_key(&(unit, owner)) {
                    continue;
                }
                let anchor = changed
                    .map(|p| p.origin)
                    .or_else(|| input.anchors.get(&owner).copied());
                if held.is_some_and(|&(owner, offset)| {
                    input.graph.held[&owner][offset].2 == HeldKind::Call
                }) && safe_call(locate(anchor, span))
                {
                    continue;
                }
                slice.add(self, from, (unit, to), (anchor, span));
            }
            for &(to, span, anchor, kind) in self.held.get(&key).into_iter().flatten() {
                slice.visits += 1;
                if kind == HeldKind::Call && safe_call(locate(Some(anchor), span)) {
                    continue;
                }
                slice.add(self, from, (unit, to), (Some(anchor), span));
            }
            if local.is_none()
                && let Some(&id) = input
                    .index
                    .external
                    .get(&node)
                    .or_else(|| self.external.get(&key))
            {
                slice.visits += 1;
                if let Some(target @ (u, f)) = resolve(unit, id)
                    && let Some(&to) = self
                        .functions
                        .get(&target)
                        .or_else(|| self.units.get(&u)?.0.functions.get(&f))
                {
                    slice.add(self, from, (u, to), dummy());
                }
            }
        }
        let classes = slice
            .graph
            .expand_aliases(&slice.shared, typed, |node| node, dummy());
        crate::query_stats::query_cache(|| {
            serde_json::json!({"lock_proof_delta":{"nodes":visited.len(),"edges":slice.visits,
                "scc_nodes":slice.graph.edges.len(),"scc_edges":slice.graph.edges.iter().map(Vec::len).sum::<usize>(),
                "local":local.is_some()}}).to_string()
        });
        slice.graph.diagnostics_with(&classes, |(anchor, span)| {
            if span == Span::dummy() {
                span
            } else {
                locate(anchor, span)
            }
        })
    }
}

fn scoped<T>(units: &HashMap<UnitId, T>, local: Option<UnitId>, mut visit: impl FnMut(UnitId, &T)) {
    if let Some(unit) = local {
        if let Some(value) = units.get(&unit) {
            visit(unit, value);
        }
    } else {
        for (&unit, value) in units {
            visit(unit, value);
        }
    }
}

type Witness = (Option<Anchor>, Span);
fn dummy() -> Witness {
    (None, Span::dummy())
}

#[derive(Default)]
struct Slice {
    indices: HashMap<Node, usize>,
    shared: HashMap<Class, usize>,
    graph: Graph<Witness>,
    pending: Vec<(Node, bool)>,
    visits: usize,
}

impl Slice {
    fn aliases(&mut self, candidate: &Candidate<'_>, class: &Class, local: Option<UnitId>) {
        for index in [candidate.aliases, &candidate.new] {
            if let Some(units) = index.equal.get(class) {
                scoped(units, local, |u, &node| {
                    self.visits += 1;
                    self.pending.push(((u, node), false));
                });
            }
        }
    }

    fn add(&mut self, candidate: &Candidate<'_>, from: usize, key: Node, label: Witness) {
        let to = candidate.index(self, key);
        self.graph.edge(from, to, label);
        self.pending.push((key, true));
    }
}
