//! Sparse dependencies on the build's post-construction write summary.
//! A field can have both resolved writers and unresolved writers by name.
use super::*;
use crate::semantic::field_writes::Resolution;
use crate::semantic::field_writes::{FieldWrites, RawFieldWrite, WriteKind};
use crate::semantic::symbols::FieldInfo;
use std::{cell::RefCell, collections::HashSet};

use crate::parser::ast::Type;
type Contract = (UnitId, crate::semantic::ids::TypeId);
pub(super) type Writes = HashSet<RawFieldWrite>;
type Owner = (UnitId, FunctionId);
#[derive(Clone, Hash, Eq, PartialEq)]
enum Key {
    Declaration(Span),
    Base(Span),
    Name(String),
    Field(Span, String),
    Model(UnitId, Type, Facet),
    Proof(Type),
}
#[derive(Clone, Copy, Hash, Eq, PartialEq)]
enum Facet {
    Immutable,
    Send,
    Sync,
}
#[derive(Default)]
struct Counts {
    initial: Rc<FieldWrites>,
    graph: Graph,
    changes: HashMap<Key, usize>,
}
impl Counts {
    fn initial(&self, key: &Key) -> usize {
        match key {
            Key::Name(n) => self.initial.by_name.get(n),
            Key::Declaration(s) => self.initial.declarations.get(s),
            Key::Proof(..) | Key::Base(..) | Key::Model(..) | Key::Field(..) => {
                unreachable!("non-counted key")
            }
        }
        .copied()
        .unwrap_or(0)
    }
    fn count(&self, key: &Key) -> usize {
        self.changes
            .get(key)
            .copied()
            .unwrap_or_else(|| self.initial(key))
    }
    fn set(&mut self, key: Key, n: usize) {
        if n == self.initial(&key) {
            self.changes.remove(&key);
        } else {
            self.changes.insert(key, n);
        }
    }
}

#[derive(Default)]
pub(crate) struct Query {
    pub(crate) resolution: RefCell<Resolution>,
    pub(crate) contract: std::cell::Cell<Option<crate::semantic::ids::TypeId>>,
    contracts: RefCell<HashMap<Key, HashSet<Contract>>>,

    counts: Rc<RefCell<Counts>>,
    reads: RefCell<HashMap<Owner, HashSet<Key>>>,
    stack: RefCell<Vec<Key>>,
    pub(crate) semantic_owner: std::cell::Cell<Option<FunctionId>>,
}

use crate::semantic::verification::Models;
/// Each direct relationship has one owner. In particular the reverse
/// mapping from a field never contains its transitive type consumers.
#[derive(Clone, Default)]
struct Graph {
    votes: im::HashMap<Span, usize>,
    escaping: im::HashMap<Span, bool>,
    conditional: im::HashMap<Span, im::HashMap<(String, Option<Span>), usize>>,
    immutable: im::HashMap<Key, (bool, usize)>,
    markers: im::HashMap<Key, bool>,
    models: Models,
    parents: crate::compiler_db::evidence::Readers<Key, Key>,
    edges: im::HashMap<Key, im::HashSet<Key>>,
}
impl Graph {
    fn link(&mut self, consumer: Key, input: Key) {
        if self
            .edges
            .entry(consumer.clone())
            .or_default()
            .insert(input.clone())
            .is_none()
        {
            self.parents.add(input, consumer);
        }
    }
    fn field(&mut self, span: Span, name: &str) -> Key {
        let key = Key::Field(span, name.to_owned());
        if !self.edges.contains_key(&key) {
            self.link(key.clone(), Key::Declaration(span));
            self.link(key.clone(), Key::Name(name.to_owned()));
        }
        key
    }
}
impl Query {
    #[cfg(test)]
    pub(super) fn proof_models(&self) -> usize {
        self.counts
            .borrow()
            .graph
            .edges
            .keys()
            .filter(|k| matches!(k, Key::Proof(_)))
            .count()
    }
    pub(super) fn require(&self, unit: UnitId, id: FunctionId) {
        self.reads.borrow_mut().entry((unit, id)).or_default();
    }
    pub(crate) fn base_escapes(
        &self,
        unit: UnitId,
        id: Option<FunctionId>,
        span: Span,
        initial: bool,
    ) -> bool {
        self.observe(unit, id, Key::Base(span));
        self.counts
            .borrow()
            .graph
            .escaping
            .get(&span)
            .copied()
            .unwrap_or(initial)
    }
    pub(crate) fn written(&self, name: &str, span: Span, initial: bool) -> bool {
        let counts = self.counts.borrow();
        if counts.changes.is_empty() {
            initial
        } else {
            counts.count(&Key::Declaration(span)) != 0
                || counts.count(&Key::Name(name.to_owned())) != 0
        }
    }
    pub(crate) fn valid_model(&self, t: &Type, version: &str) -> bool {
        let graph = &self.counts.borrow().graph;
        graph.models.version(t) == Some(version) && graph.edges.contains_key(&Key::Proof(t.clone()))
    }
    pub(crate) fn models(&self) -> Models {
        self.counts.borrow().graph.models.clone()
    }
    pub(crate) fn publish_models(&self, models: Models) {
        self.counts.borrow_mut().graph.models = models;
    }
    pub(crate) fn proof_node<'a>(
        &self,
        ty: &Type,
        fields: &[(&str, Span)],
        children: impl Iterator<Item = &'a Type>,
    ) {
        let g = &mut self.counts.borrow_mut().graph;
        let node = Key::Proof(ty.clone());
        g.edges.entry(node.clone()).or_default();
        for &(name, span) in fields {
            let field = g.field(span, name);
            g.link(node.clone(), field)
        }
        for child in children {
            g.link(node.clone(), Key::Proof(child.clone()));
        }
    }
    pub(crate) fn proof_roots(&self, owner: Owner, direct: &[Type]) {
        self.reads
            .borrow_mut()
            .entry(owner)
            .or_default()
            .extend(direct.iter().map(|t| Key::Proof(t.clone())));
    }
    fn observe(&self, unit: UnitId, id: Option<FunctionId>, key: Key) {
        if let Some(parent) = self.stack.borrow().last() {
            self.counts.borrow_mut().graph.link(parent.clone(), key);
        } else if let Some(class) = self.contract.get() {
            self.contracts
                .borrow_mut()
                .entry(key)
                .or_default()
                .insert((unit, class));
        } else if let Some(id) = id.or(self.semantic_owner.get()) {
            self.reads
                .borrow_mut()
                .entry((unit, id))
                .or_default()
                .insert(key);
        }
    }
    fn walk(
        &self,
        unit: UnitId,
        id: Option<FunctionId>,
        ty: &Type,
        facet: Facet,
        hit: bool,
    ) -> Option<TypeWalk<'_>> {
        if !matches!(ty, Type::Generic(..) | Type::Named(_)) {
            return None;
        }
        let key = Key::Model(unit, ty.clone(), facet);
        self.observe(unit, id, key.clone());
        if hit {
            return None;
        }
        self.stack.borrow_mut().push(key);
        Some(TypeWalk(self))
    }
    pub(crate) fn immutable_value(&self, unit: UnitId, ty: &Type) -> Option<(bool, usize)> {
        if !matches!(ty, Type::Generic(..) | Type::Named(_)) {
            return None;
        }
        self.counts
            .borrow()
            .graph
            .immutable
            .get(&Key::Model(unit, ty.clone(), Facet::Immutable))
            .copied()
    }
    pub(crate) fn issue_immutable(&self, unit: UnitId, ty: &Type, value: (bool, usize)) {
        if matches!(ty, Type::Generic(..) | Type::Named(_)) {
            self.counts
                .borrow_mut()
                .graph
                .immutable
                .insert(Key::Model(unit, ty.clone(), Facet::Immutable), value);
        }
    }
    pub(crate) fn immutable(
        &self,
        unit: UnitId,
        id: Option<FunctionId>,
        ty: &Type,
        hit: bool,
    ) -> Option<TypeWalk<'_>> {
        self.walk(unit, id, ty, Facet::Immutable, hit)
    }
    pub(crate) fn marker_value(&self, unit: UnitId, ty: &Type, send: bool) -> Option<bool> {
        if !matches!(ty, Type::Generic(..) | Type::Named(_)) {
            return None;
        }
        let facet = if send { Facet::Send } else { Facet::Sync };
        self.counts
            .borrow()
            .graph
            .markers
            .get(&Key::Model(unit, ty.clone(), facet))
            .copied()
    }
    pub(crate) fn issue_marker(&self, unit: UnitId, ty: &Type, send: bool, result: bool) {
        if matches!(ty, Type::Generic(..) | Type::Named(_)) {
            let facet = if send { Facet::Send } else { Facet::Sync };
            self.counts
                .borrow_mut()
                .graph
                .markers
                .insert(Key::Model(unit, ty.clone(), facet), result);
        }
    }
    pub(crate) fn marker(
        &self,
        unit: UnitId,
        id: Option<FunctionId>,
        ty: &Type,
        send: bool,
    ) -> Option<TypeWalk<'_>> {
        self.walk(
            unit,
            id,
            ty,
            if send { Facet::Send } else { Facet::Sync },
            false,
        )
    }
    pub(crate) fn region(&self) -> Self {
        Self {
            counts: self.counts.clone(),
            ..Default::default()
        }
    }
    pub(crate) fn read(
        &self,
        unit: UnitId,
        id: Option<FunctionId>,
        name: &str,
        field: &FieldInfo,
    ) -> bool {
        let key = self
            .counts
            .borrow_mut()
            .graph
            .field(field.declaration_span, name);
        self.observe(unit, id, key);
        self.written(name, field.declaration_span, field.reassigned)
    }
}
pub(crate) struct TypeWalk<'a>(&'a Query);
impl Drop for TypeWalk<'_> {
    fn drop(&mut self) {
        self.0.stack.borrow_mut().pop();
    }
}
#[derive(Default)]
pub(super) struct Index {
    pub(super) resolution: Resolution,
    contracts: HashMap<Key, HashSet<Contract>>,
    initializers: HashMap<
        Owner,
        (
            Rc<crate::parser::ast::ClassDecl>,
            crate::parser::ast::FieldDecl,
        ),
    >,
    reads: HashMap<Owner, HashSet<Key>>,
    withdrawn: Vec<Key>,
    reverse: crate::compiler_db::evidence::Readers<Key, Owner>,
}
impl Index {
    pub(super) fn capture(effects: &EffectQueries, initial: &Rc<FieldWrites>) -> Self {
        effects.fields.counts.borrow_mut().initial = initial.clone();

        let mut index = Self {
            contracts: effects.fields.contracts.take(),
            resolution: effects.fields.resolution.take(),
            ..Default::default()
        };
        for (owner, keys) in effects.fields.reads.take() {
            index.replace(owner, keys);
        }
        crate::query_stats::query_cache(|| {
            let counts = effects.fields.counts.borrow();
            let graph = &counts.graph;
            let mut facets = [0usize; 5];
            let mut edges = 0;
            for (key, inputs) in &graph.edges {
                facets[match key {
                    Key::Proof(_) => 0,
                    Key::Field(..) => 1,
                    Key::Model(_, _, Facet::Immutable) => 2,
                    Key::Model(_, _, Facet::Send) => 3,
                    Key::Model(_, _, Facet::Sync) => 4,
                    _ => continue,
                }] += 1;
                edges += inputs.len();
            }
            let roots: usize = index.reads.values().map(HashSet::len).sum();
            let contracts: usize = index.contracts.values().map(HashSet::len).sum();
            serde_json::json!({"model_index":{"proof":facets[0],"fields":facets[1],"immutable":facets[2],"send":facets[3],"sync":facets[4],
                "edges":edges,"direct":roots,"contracts":contracts,
                "key_bytes":std::mem::size_of::<Key>(),"owners":index.reads.len()}}).to_string()
        });
        index
    }
    // Initializer expressions live in the same artifact pack as function
    // bodies. Keep a shell only for marker or function-value dependencies.
    pub(super) fn index_initializers(
        &mut self,
        unit: UnitId,
        program: &Program,
        flow: &crate::semantic::function_flow::resident::Index,
    ) {
        if self.reads.is_empty() && !flow.active(unit) {
            return;
        }
        for item in &program.items {
            let Item::Class(c) = item else { continue };
            let mut shell = None;
            for field in &c.fields {
                if !field.is_static() || field.initializer.is_none() {
                    continue;
                }
                let owner = (
                    unit,
                    crate::compiler_db::static_init::initializer_id(&c.name, &field.name),
                );
                if !self.reads.contains_key(&owner) && !flow.has_owner(owner) {
                    continue;
                }
                let class = shell.get_or_insert_with(|| {
                    let mut c = c.clone();
                    c.fields = Vec::new();
                    c.constructors = Vec::new();
                    c.methods = Vec::new();
                    Rc::new(c)
                });
                self.initializers
                    .insert(owner, (class.clone(), field.clone()));
            }
        }
    }
    pub(super) fn initializer(&self, owner: Owner) -> Option<Program> {
        let (class, field) = self.initializers.get(&owner)?;
        let mut c = class.as_ref().clone();
        c.fields.push(field.clone());
        Some(Program::single_item(Item::Class(c)))
    }
    pub(super) fn retire(&mut self, unit: UnitId, id: FunctionId) {
        self.replace((unit, id), HashSet::new());
    }
    fn replace(&mut self, owner: Owner, keys: HashSet<Key>) {
        if let Some(prior) = self.reads.remove(&owner) {
            for k in prior {
                if !keys.contains(&k) {
                    self.reverse.remove(&k, &owner);
                    self.withdrawn.push(k);
                }
            }
        }
        if !keys.is_empty() {
            for k in &keys {
                self.reverse.add(k.clone(), owner);
            }
            self.reads.insert(owner, keys);
        }
    }
    fn rooted(&self, key: &Key) -> bool {
        self.contracts.contains_key(key)
            || !self
                .reverse
                .get(key)
                .is_ok_and(|mut it| it.next().is_none())
    }

    // Internal edges in a recursive model are not external references.
    // Follow parents lazily, stopping at the first surviving subscription.
    // On exhaustion every visited component is unreachable. Cache only the
    // successful path, never a side branch closed by a back edge.
    fn unrooted(
        &self,
        graph: &Graph,
        start: &Key,
        live: &mut HashSet<Key>,
        visits: &mut usize,
    ) -> Option<HashSet<Key>> {
        let mut stack = vec![(start, graph.parents.get(start).ok()?)];
        let mut seen = HashSet::from([start]);
        while let Some((_, iter)) = stack.last_mut() {
            let Some(parent) = iter.next() else {
                stack.pop();
                continue;
            };
            *visits += 1;
            if !seen.insert(parent) {
                continue;
            }
            if live.contains(parent) || self.rooted(parent) {
                live.extend(stack.into_iter().map(|(k, _)| k.clone()));
                return None;
            }
            stack.push((parent, graph.parents.get(parent).ok()?));
        }
        Some(seen.into_iter().cloned().collect())
    }

    /// Wait until all incoming subscriptions have been installed. Otherwise
    /// moving a root between two owners would discard the live model.
    pub(super) fn collect(&mut self, query: &Query) {
        if self.withdrawn.is_empty() {
            return;
        }
        let graph = &mut query.counts.borrow_mut().graph;
        let mut live = HashSet::new();
        let mut visits = 0;
        let mut released = 0;
        while let Some(key) = self.withdrawn.pop() {
            if live.contains(&key) || self.rooted(&key) {
                continue;
            }
            let mut drop_node = |key: &Key, pending: &mut Vec<Key>, graph: &mut Graph| {
                graph.immutable.remove(key);
                graph.markers.remove(key);
                if let Key::Proof(t) = key {
                    graph.models.invalidate(t);
                }
                if let Some(inputs) = graph.edges.remove(key) {
                    released += 1;
                    for input in inputs {
                        graph.parents.remove(&input, key);
                        pending.push(input);
                    }
                }
            };
            if graph
                .parents
                .get(&key)
                .is_ok_and(|mut it| it.next().is_none())
            {
                drop_node(&key, &mut self.withdrawn, graph);
            } else if matches!(key, Key::Proof(_) | Key::Model(..))
                && let Some(group) = self.unrooted(graph, &key, &mut live, &mut visits)
            {
                for node in group {
                    drop_node(&node, &mut self.withdrawn, graph);
                }
            }
        }
        crate::query_stats::query_cache(|| {
            serde_json::json!({"model_retirement":{
                "parents_visited":visits, "nodes_released":released
            }})
            .to_string()
        });
    }
    pub(super) fn stage(&self, base: &EffectQueries, changes: Changes) -> Option<Patch> {
        let mut patch = Patch {
            counts: base.fields.counts.clone(),
            previous: Some(base.fields.counts.borrow().graph.clone()),
            contracts: HashSet::new(),
            undo: Vec::new(),
            readers: HashSet::new(),
            reads: HashMap::new(),
        };
        let mut counts = patch.counts.borrow_mut();
        let mut pending = Vec::new();
        let changes = changes.resolve(&self.resolution, &mut counts, &mut pending)?;
        let mut flags = HashMap::new();
        let mut delta = Vec::new();
        for (key, change) in changes {
            if change == 0 {
                continue;
            }
            let old = counts.count(&key);
            let new = old.checked_add_signed(change)?;
            if (old == 0) != (new == 0) {
                for field in counts.graph.parents.get(&key).ok()? {
                    let Key::Field(span, name) = field else {
                        return None;
                    };
                    let written = counts.count(&Key::Declaration(*span)) != 0
                        || counts.count(&Key::Name(name.clone())) != 0;
                    flags.insert(field.clone(), written);
                }
            }
            delta.push((key, new, old));
        }
        for (key, new, old) in delta {
            counts.set(key.clone(), new);
            patch.undo.push((key, old));
        }
        let mut direct = HashMap::<Key, isize>::new();
        let mut edges = 0;
        for (key, old) in flags {
            let Key::Field(span, name) = &key else {
                return None;
            };
            if old
                != (counts.count(&Key::Declaration(*span)) != 0
                    || counts.count(&Key::Name(name.clone())) != 0)
            {
                for node in counts.graph.parents.get(&key).ok()? {
                    edges += 1;
                    if matches!(node, Key::Proof(_)) {
                        *direct.entry(node.clone()).or_default() += if old { -1 } else { 1 };
                    } else {
                        pending.push(node.clone());
                    }
                }
                pending.push(key);
            }
        }
        // Heights cannot change on a write-only delta. A parent observes
        // each final child once, after all shorter paths have settled.
        let graph = &mut counts.graph;
        let mut levels = std::collections::BTreeMap::<usize, HashSet<Key>>::new();
        for (key, delta) in direct {
            let Key::Proof(ty) = &key else {
                return None;
            };
            if graph.models.adjust_writes(ty, delta)? {
                levels
                    .entry(graph.models.height(ty)?)
                    .or_default()
                    .insert(key);
            }
        }
        while let Some((_, level)) = levels.pop_first() {
            for key in level {
                let Key::Proof(child) = &key else {
                    return None;
                };
                for parent in graph.parents.get(&key).ok()? {
                    edges += 1;
                    let Key::Proof(ty) = parent else {
                        return None;
                    };
                    if graph.models.change_child(ty, child)? {
                        levels
                            .entry(graph.models.height(ty)?)
                            .or_default()
                            .insert(parent.clone());
                    }
                }
                pending.push(key);
            }
        }
        let mut visited = HashSet::new();
        while let Some(key) = pending.pop() {
            if !visited.insert(key.clone()) {
                continue;
            }
            graph.immutable.remove(&key);
            graph.markers.remove(&key);
            if let Some(contracts) = self.contracts.get(&key) {
                patch.contracts.extend(contracts);
            }
            patch.readers.extend(self.reverse.get(&key).ok()?);
            if matches!(key, Key::Field(..) | Key::Proof(..)) {
                continue;
            }
            for parent in graph.parents.get(&key).ok()? {
                edges += 1;
                pending.push(parent.clone());
            }
        }
        drop(counts);
        if !patch.undo.is_empty() {
            crate::query_stats::query_cache(|| {
                serde_json::json!({"field_proof":{"changed_keys":patch.undo.len(),"model_nodes":visited.len(),"model_edges":edges,"readers":patch.readers.len(),"contracts":patch.contracts.len()}}).to_string()
            });
        }
        Some(patch)
    }
}

// Resolve each write in its own declaration environment. Only net
// zero crossings can change a reader's answer in this revision.
#[derive(Default)]
pub(super) struct Changes {
    writes: HashMap<Key, isize>,
    votes: HashMap<Span, isize>,
    conditional: HashMap<Span, HashMap<(String, Option<Span>), isize>>,
}
fn written_key(name: String, span: Option<Span>) -> Key {
    span.map_or(Key::Name(name), Key::Declaration)
}
impl Changes {
    pub(super) fn record(
        &mut self,
        index: &Resolution,
        deps: &crate::compiler_db::dependencies::ModuleDependencies,
        before: &Writes,
        after: &Writes,
    ) {
        for w in before.symmetric_difference(after) {
            let diff = if after.contains(w) { 1 } else { -1 };
            match (w.kind, index.resolve(w, deps)) {
                (WriteKind::InitEscapes, Some((class, _))) => {
                    *self.votes.entry(class).or_default() += diff
                }
                (WriteKind::InitEscapes, None) => (),
                (WriteKind::AfterBaseInit, Some((class, field))) => {
                    *self
                        .conditional
                        .entry(class)
                        .or_default()
                        .entry((w.field.clone(), field))
                        .or_default() += diff
                }
                (_, target) => {
                    *self
                        .writes
                        .entry(written_key(
                            w.field.clone(),
                            target.and_then(|(_, field)| field),
                        ))
                        .or_default() += diff
                }
            }
        }
    }
    fn resolve(
        mut self,
        index: &Resolution,
        counts: &mut Counts,
        pending: &mut Vec<Key>,
    ) -> Option<HashMap<Key, isize>> {
        let graph = &mut counts.graph;
        let initial = &counts.initial;
        let votes = |g: &Graph, id: &Span| {
            g.votes
                .get(id)
                .or_else(|| index.escapes.get(id))
                .copied()
                .unwrap_or(0)
        };
        let base = |g: &Graph, id: &Span| {
            g.escaping
                .get(id)
                .copied()
                .unwrap_or_else(|| initial.base_init_escapes(*id))
        };
        let mut queue = Vec::new();
        for (class, diff) in self.votes {
            let old = votes(graph, &class);
            let new = old.checked_add_signed(diff)?;
            graph.votes.insert(class, new);
            if (old == 0) != (new == 0) && !base(graph, &class) {
                queue.push(class);
            }
        }
        // Recompute only descendants whose inherited escape flag changes.
        // A class with an independent vote cuts off propagation.
        while let Some(parent) = queue.pop() {
            let escapes = base(graph, &parent) || votes(graph, &parent) > 0;
            for &child in index.children.get(&parent).into_iter().flatten() {
                if base(graph, &child) == escapes {
                    continue;
                }
                graph.escaping.insert(child, escapes);
                pending.push(Key::Base(child));
                if votes(graph, &child) == 0 {
                    queue.push(child);
                }
                if let Some(writes) = graph
                    .conditional
                    .get(&child)
                    .or_else(|| index.conditional.get(&child))
                {
                    for ((name, field), n) in writes {
                        *self
                            .writes
                            .entry(written_key(name.clone(), *field))
                            .or_default() += if escapes { *n as isize } else { -(*n as isize) };
                    }
                }
            }
        }
        for (id, delta) in self.conditional {
            let enabled = base(graph, &id);
            let current = graph
                .conditional
                .entry(id)
                .or_insert_with(|| index.conditional.get(&id).cloned().unwrap_or_default());
            for (slot, diff) in delta {
                let n = current
                    .get(&slot)
                    .copied()
                    .unwrap_or(0)
                    .checked_add_signed(diff)?;
                if enabled {
                    *self
                        .writes
                        .entry(written_key(slot.0.clone(), slot.1))
                        .or_default() += diff;
                }
                if n == 0 {
                    current.remove(&slot);
                } else {
                    current.insert(slot, n);
                }
            }
        }
        Some(self.writes)
    }
}

// Readers see tentative counts only inside this serialized owner transaction.
// A diagnostic rejection or failed publication restores the accepted state.
pub(super) struct Patch {
    pub(super) contracts: HashSet<Contract>,
    counts: Rc<RefCell<Counts>>,
    undo: Vec<(Key, usize)>,
    previous: Option<Graph>,
    pub(super) readers: HashSet<Owner>,
    reads: HashMap<Owner, HashSet<Key>>,
}
impl Patch {
    pub(super) fn observe(
        &mut self,
        unit: UnitId,
        owners: &[FunctionId],
        q: &EffectQueries,
    ) -> Result<()> {
        let mut reads = q.fields.reads.borrow_mut();
        for &id in owners {
            let keys = reads
                .remove(&(unit, id))
                .context("missing field observations for checked phase")?;
            self.reads.insert((unit, id), keys);
        }
        Ok(())
    }
    pub(super) fn accept(mut self, index: &mut Index) {
        self.previous = None;
        self.undo.clear();
        for (owner, keys) in self.reads.drain() {
            index.replace(owner, keys);
        }
    }
}
impl Drop for Patch {
    fn drop(&mut self) {
        if let Some(graph) = self.previous.take() {
            self.counts.borrow_mut().graph = graph;
        }
        for (key, n) in self.undo.drain(..) {
            self.counts.borrow_mut().set(key, n);
        }
    }
}

#[test]
fn retained_verification_reclaims_recursive_models_after_last_external_read() {
    let query = Query::default();
    let mut index = Index::default();
    let a = Key::Proof(Type::Named("A".into()));
    let b = Key::Proof(Type::Named("B".into()));
    let first = (UnitId::ENTRY, FunctionId::free("first"));
    let other = (UnitId::ENTRY, FunctionId::free("other"));
    for _ in 0..128 {
        let mut counts = query.counts.borrow_mut();
        counts.graph.link(a.clone(), b.clone());
        counts.graph.link(b.clone(), a.clone());
        drop(counts);
        index.replace(first, HashSet::from([a.clone()]));
        index.replace(other, HashSet::from([b.clone()]));
        index.retire(first.0, first.1);
        index.collect(&query);
        assert_eq!(query.proof_models(), 2);
        index.retire(other.0, other.1);
        index.collect(&query);
        assert_eq!(query.proof_models(), 0);
    }
}
