//! Generic interface dispatch per instantiation. The checker's interface node
//! `I::m` unions the implementations of every instantiation of `I`, so a call
//! on `I<A>` would reach `C<B>::m`. A caller whose every call of `I::m` has a
//! keyed receiver (see
//! [`crate::semantic::symbols::SymbolTable::interface_instance_key`]) instead
//! reaches one union per key: the implementations declaring that
//! instantiation plus those without a key (shared through one wildcard
//! union).
use super::*;
use crate::semantic::interface_instances::{InterfaceInstances, Selection};
use crate::semantic::symbols::SymbolTable;
use std::collections::HashSet;

/// One checked call of a generic interface method.
struct InterfaceCallSite {
    caller: FunctionId,
    method: FunctionId,
    key: Option<String>,
    span: Span,
}

/// `sites`: (caller, interface method, receiver key, source span); `targets`: (interface
/// method, implementation, the instantiations that can select it); `monos`: (method of a `$mono$`
/// instance, the same method of its template).
#[derive(Default)]
pub(super) struct Captured {
    sites: Vec<InterfaceCallSite>,
    targets: Vec<(FunctionId, FunctionId, Selection)>,
    monos: Vec<(FunctionId, FunctionId)>,
}

impl Captured {
    /// A call in `caller` resolved to `target`. A call of a generic interface
    /// method is keyed only by a receiver spelled as an instantiation of that
    /// interface; any other call of it (a `Self` receiver in a default body, a
    /// non-method call) records no key, which keeps the caller on the union.
    pub(super) fn site(
        &mut self,
        symbols: &SymbolTable,
        caller: FunctionId,
        target: FunctionId,
        receiver: Option<&Type>,
        span: Span,
    ) {
        let instances = InterfaceInstances::new(symbols);
        let Some(interface) = instances.interface(target) else {
            return;
        };
        let key = receiver.and_then(|receiver| instances.key(interface, receiver));
        self.sites.push(InterfaceCallSite {
            caller,
            method: target,
            key,
            span,
        });
    }

    /// The implementations of the unit's generic interface methods, keyed by
    /// every instantiation their class or its ancestors declare
    /// (`implements I<A>, I<B>`).
    pub(super) fn targets(&mut self, symbols: &SymbolTable, graph: &CallGraph) {
        let instances = InterfaceInstances::new(symbols);
        for (&id, sites) in graph.iter() {
            let Some(owner) = id.owner() else {
                continue;
            };
            // A monomorphized interface's methods (`Self` calls in its default
            // bodies) carry no dispatch targets of their own: `route` links
            // them to the template's union. Classes are filtered there.
            if crate::semantic::ids::synthetic_name_kind(&owner)
                == crate::qualified_name::SyntheticKind::Monomorph
            {
                let template = crate::semantic::ids::source_name(&owner);
                let method = FunctionId::synthetic_method(
                    TypeId::local(template),
                    id.name(),
                    id.synthetic_kind(),
                );
                let method = match (id.module(), id.namespace()) {
                    (Some(module), _) => method.in_module(module),
                    (None, Some(namespace)) => method.in_namespace(namespace),
                    (None, None) => method,
                };
                self.monos.push((id, method));
                continue;
            }
            let Some(interface) = instances.interface(id) else {
                continue;
            };
            for &target in &sites.targets {
                self.targets
                    .push((id, target, instances.selection(interface, target)));
            }
        }
    }
}

type Key = (UnitId, FunctionId);

/// The implementations every generic interface method dispatches to.
/// Declarations alone decide them, so an edited body routes its calls through
/// the accepted table: its own unit cannot see the implementations that other
/// units declare.
#[derive(Default)]
pub(crate) struct Implementations {
    methods: HashMap<Key, Method>,
    /// Owners of the dispatched methods.
    interfaces: HashSet<(UnitId, Option<TypeId>)>,
}

#[derive(Default)]
struct Method {
    keyed: HashMap<String, BTreeSet<Key>>,
    wild: BTreeSet<Key>,
    /// Implementations without a Willow body are folded into the interface
    /// node's own bits, not edges: every union keeps them.
    own: u16,
    /// The node misses implementations and keeps every caller on it.
    incomplete: bool,
}

impl Implementations {
    /// Units see one implementation through different aliases, and only a unit
    /// that knows a subclass sees the instantiations it adds: join the keys of
    /// every unit. A unit that cannot resolve a spelling defers to the others.
    pub(super) fn new<'a>(
        captured: impl IntoIterator<Item = (UnitId, &'a Captured)>,
        nodes: &HashMap<Key, Function>,
        resolve: &impl Fn(UnitId, FunctionId) -> Key,
    ) -> Self {
        let mut implemented = HashMap::<(Key, Key), Option<BTreeSet<&String>>>::new();
        for (unit, capture) in captured {
            for (method, target, selection) in &capture.targets {
                let target = resolve(unit, *target);
                if nodes.contains_key(&target) {
                    let known = implemented
                        .entry((resolve(unit, *method), target))
                        .or_default();
                    if selection.complete {
                        known.get_or_insert_default().extend(&selection.keys);
                    }
                }
            }
        }
        let mut result = Self::default();
        for ((id, target), keys) in implemented {
            let method = result.methods.entry(id).or_insert_with(|| {
                result.interfaces.insert((id.0, id.1.owner_type()));
                let node = nodes.get(&id);
                Method {
                    own: node.map_or(0, |node| node.runtime_effects),
                    incomplete: node.is_none_or(|node| node.unknown),
                    ..Method::default()
                }
            });
            match keys {
                Some(keys) => {
                    for key in keys {
                        method.keyed.entry(key.clone()).or_default().insert(target);
                    }
                }
                None => {
                    method.wild.insert(target);
                }
            }
        }
        result
    }
}

/// The accepted records an edited body is projected against.
pub(super) struct Accepted<'a> {
    pub function: &'a dyn Fn(UnitId, FunctionId) -> Option<Function>,
    pub union: &'a dyn Fn(&str) -> Option<Function>,
    /// Whether the edited unit declares this callable.
    pub declared: &'a dyn Fn(&Key) -> bool,
}

pub(super) struct Routing {
    pub functions: Vec<Function>,
    /// One source-bearing edge per routed call site, not sites × candidates.
    pub calls: Vec<RoutedCall>,
}

/// The call of interface node `method` at `span` reaches union `target`.
#[derive(Debug, PartialEq)]
pub(super) struct RoutedCall {
    pub caller: String,
    pub method: String,
    pub target: String,
    pub span: Span,
}

/// Reroute `edges` of callers whose every call of a known, complete generic
/// interface method is keyed; returns the new unions. Linear in sites +
/// targets + distinct (method, key) pairs: each union holds its own targets
/// and one edge to the method's shared wildcard union. An edited body links to
/// the accepted unions, so only the first use of an instantiation reads its
/// implementations.
pub(super) fn route<'a>(
    captured: impl IntoIterator<Item = (UnitId, &'a Captured)>,
    implementations: &Implementations,
    nodes: &mut HashMap<Key, Function>,
    resolve: &impl Fn(UnitId, FunctionId) -> Key,
    edges: &mut HashMap<Key, BTreeSet<String>>,
    accepted: Option<&Accepted<'_>>,
) -> Result<Routing> {
    let mut calls = HashMap::<(Key, Key), Option<BTreeSet<&str>>>::new();
    let mut monos = Vec::new();
    let mut source_sites = HashMap::<(Key, Key), Vec<(Option<&str>, Span)>>::new();
    for (unit, capture) in captured {
        monos.extend(
            capture
                .monos
                .iter()
                .map(|&(mono, template)| (resolve(unit, mono), resolve(unit, template))),
        );
        for InterfaceCallSite {
            caller,
            method,
            key,
            span,
        } in &capture.sites
        {
            source_sites
                .entry((resolve(unit, *caller), resolve(unit, *method)))
                .or_default()
                .push((key.as_deref(), *span));
            let keys = calls
                .entry((resolve(unit, *caller), resolve(unit, *method)))
                .or_insert_with(|| Some(BTreeSet::new()));
            match (keys.as_mut(), key) {
                (Some(keys), Some(key)) => {
                    keys.insert(key);
                }
                _ => *keys = None,
            }
        }
    }
    // The checker records interface dispatch on the template only: a
    // monomorphized interface method calls the template's union, and the
    // template's other members (default bodies, which dispatch reaches)
    // stand for their instances. Class instances keep their own edges.
    for (mono, template) in monos {
        let dispatched = implementations.methods.contains_key(&template);
        if !dispatched
            && !implementations
                .interfaces
                .contains(&(template.0, template.1.owner_type()))
        {
            continue;
        }
        let Some(instance) = nodes.get(&mono).map(|node| node.id.clone()) else {
            continue;
        };
        let Some(source) = node(nodes, accepted, template) else {
            continue;
        };
        if dispatched {
            let source = source.id.clone();
            edges.entry(mono).or_default().insert(source);
        } else if accepted.is_none_or(|accepted| (accepted.declared)(&template)) {
            edges.entry(template).or_default().insert(instance);
        }
    }
    let mut functions = Vec::new();
    let mut routed_calls = Vec::new();
    let mut made = HashSet::new();
    for ((caller, method_key), keys) in calls {
        let (Some(keys), Some(method)) = (keys, implementations.methods.get(&method_key)) else {
            continue;
        };
        if method.incomplete {
            continue;
        }
        let Some(interface) = nodes.get(&method_key).cloned() else {
            continue;
        };
        let Some(caller_edges) = edges.get_mut(&caller) else {
            continue;
        };
        if !caller_edges.remove(&interface.id) {
            continue;
        }
        let mut routed = HashMap::new();
        for key in keys {
            // No implementation of this instantiation is known: keep the
            // whole union rather than claim the call reaches nothing.
            if !method.keyed.contains_key(key) && method.wild.is_empty() {
                caller_edges.insert(interface.id.clone());
                continue;
            }
            let id = union_id(&interface, key);
            caller_edges.insert(id.clone());
            routed.insert(key, id.clone());
            if !made.insert(id.clone()) {
                continue;
            }
            if let Some(union) = accepted.and_then(|accepted| (accepted.union)(&id)) {
                functions.push(union);
                continue;
            }
            let mut callees = match method.keyed.get(key) {
                Some(members) => member_ids(nodes, accepted, members)?,
                None => Vec::new(),
            };
            if !method.wild.is_empty() {
                let wild = union_id(&interface, "*");
                if made.insert(wild.clone()) {
                    functions.push(
                        match accepted.and_then(|accepted| (accepted.union)(&wild)) {
                            Some(union) => union,
                            None => union(
                                wild.clone(),
                                &interface,
                                method.own,
                                "*",
                                member_ids(nodes, accepted, &method.wild)?,
                            ),
                        },
                    );
                }
                callees.push(wild);
            }
            functions.push(union(id, &interface, method.own, key, callees));
        }
        for (key, span) in source_sites
            .remove(&(caller, method_key))
            .unwrap_or_default()
        {
            if let Some(target) = key.and_then(|key| routed.get(key)) {
                routed_calls.push(RoutedCall {
                    caller: nodes[&caller].id.clone(),
                    method: interface.id.clone(),
                    target: target.clone(),
                    span,
                });
            }
        }
    }
    Ok(Routing {
        functions,
        calls: routed_calls,
    })
}

/// A node of this projection, or the accepted record it is linked to.
fn node<'a>(
    nodes: &'a mut HashMap<Key, Function>,
    accepted: Option<&Accepted<'_>>,
    key: Key,
) -> Option<&'a Function> {
    match nodes.entry(key) {
        std::collections::hash_map::Entry::Occupied(entry) => Some(entry.into_mut()),
        std::collections::hash_map::Entry::Vacant(entry) => {
            Some(entry.insert((accepted?.function)(key.0, key.1)?))
        }
    }
}

fn member_ids(
    nodes: &mut HashMap<Key, Function>,
    accepted: Option<&Accepted<'_>>,
    members: &BTreeSet<Key>,
) -> Result<Vec<String>> {
    members
        .iter()
        .map(|&member| {
            node(nodes, accepted, member)
                .map(|node| node.id.clone())
                .context("missing interface implementation projection")
        })
        .collect()
}

fn union_id(interface: &Function, key: &str) -> String {
    hash(
        serde_json::to_vec(&(&interface.id, key))
            .expect("string-based semantic identities always serialize to JSON"),
    )
}

fn union(
    id: String,
    interface: &Function,
    own: u16,
    key: &str,
    mut callees: Vec<String>,
) -> Function {
    callees.sort_unstable();
    callees.dedup();
    Function {
        // A dispatch union holds no effects of its own: queries close it over
        // the implementations of the revision they read.
        synthetic_kind: if own == 0 {
            crate::qualified_name::SyntheticKind::Dispatch
        } else {
            crate::qualified_name::SyntheticKind::Source
        },
        identity: None,
        source_name: None,
        body_id: None,
        body_location: None,
        rename_calls: vec![],
        rename_imports: vec![],
        id,
        module: interface.module.clone(),
        name: format!("<{} implementations: {key}>", interface.name),
        locations: vec![],
        synthetic: true,
        fingerprint: String::new(),
        body_fingerprint: String::new(),
        callees,
        runtime_effects: own,
        unknown: false,
        unresolved: vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::semantic::ids::SymbolInterner;
    use crate::semantic::interface_instances::{KEY_ANCESTOR_INDEXES, KEY_ANCESTOR_VISITS};

    fn node(id: &str, runtime_effects: u16) -> Function {
        let mut node = union(
            id.into(),
            &union(String::new(), &root(), 0, "", vec![]),
            runtime_effects,
            "",
            vec![],
        );
        node.synthetic = false;
        node
    }

    fn root() -> Function {
        let mut root = union(String::new(), &placeholder(), 0, "", vec![]);
        root.module = "m".into();
        root
    }

    fn placeholder() -> Function {
        Function {
            synthetic_kind: crate::qualified_name::SyntheticKind::Source,
            identity: None,
            source_name: None,
            body_id: None,
            body_location: None,
            rename_calls: vec![],
            rename_imports: vec![],
            id: String::new(),
            module: String::new(),
            name: String::new(),
            locations: vec![],
            synthetic: true,
            fingerprint: String::new(),
            body_fingerprint: String::new(),
            callees: vec![],
            runtime_effects: 0,
            unknown: false,
            unresolved: vec![],
        }
    }

    #[test]
    fn dispatch_effects_generic_ancestry_is_indexed_once_per_class() {
        let directory = std::env::temp_dir().join(format!(
            "willow-interface-key-scaling-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("main.wi");
        for shape in ["chain", "fanout", "interfaces"] {
            for n in [8, 32, 128] {
                let interfaces = if shape == "interfaces" { n } else { 1 };
                let mut source = String::new();
                for i in 0..interfaces {
                    source.push_str(&format!("interface I{i}<T> {{ fn work(self) -> i64; }}\n"));
                }
                let contracts = (0..interfaces)
                    .map(|i| format!("I{i}<i64>"))
                    .collect::<Vec<_>>()
                    .join(", ");
                source.push_str(&format!("open class Root implements {contracts} {{ pub open fn work(self) -> i64 {{ return 0; }} }}\n"));
                for i in 0..n {
                    let base = if shape == "chain" && i != 0 {
                        format!("C{}", i - 1)
                    } else {
                        "Root".into()
                    };
                    source.push_str(&format!("open class C{i} extends {base} {{ pub open override fn work(self) -> i64 {{ return 0; }} }}\n"));
                }
                source.push_str("fn invoke(w: I0<i64>) -> i64 { return w.work(); } fn main() {}\n");
                std::fs::write(&path, source).unwrap();
                KEY_ANCESTOR_VISITS.with(|n| n.set(0));
                KEY_ANCESTOR_INDEXES.set(0);
                let snapshot = crate::CompilerSession::new(
                    path.to_str().unwrap(),
                    "",
                    &crate::CompilerOptions::debug(),
                    None,
                )
                .analysis_with_emitter(&mut crate::diagnostics::HumanEmitter)
                .unwrap();
                let visits = KEY_ANCESTOR_VISITS.with(std::cell::Cell::get);
                // Source checking, concrete checking, AI capture and the final
                // checked dispatch inventory each own an immutable declaration
                // snapshot. Each index must visit
                // every class once, independent of ancestry/interface width.
                let indexes = KEY_ANCESTOR_INDEXES.get();
                assert!((1..=4).contains(&indexes), "{shape} n={n}: {indexes}");
                assert_eq!(visits, indexes * (n + 1), "{shape} n={n}");
                let function = snapshot
                    .functions
                    .iter()
                    .position(|f| f.name == "invoke")
                    .unwrap();
                let states = super::super::effect_states::Analysis::new(&snapshot).output(function);
                assert!(
                    states
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|e| e["state"] == "none"),
                    "{states}"
                );
                println!(
                    "interface keys shape={shape} classes={} interfaces={interfaces} indexes={indexes} ancestry_visits={visits}",
                    n + 1
                );
            }
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    /// Bodyless/builtin implementations are folded into the interface node's
    /// own bits; a keyed union must keep them (review round 3).
    #[test]
    fn rerouted_unions_keep_the_interface_nodes_own_effects() {
        let interner = SymbolInterner::new();
        let _scope = interner.enter();
        let unit = UnitId::ENTRY;
        let method = FunctionId::method(TypeId::local("I"), "m");
        let a = FunctionId::method(TypeId::local("A"), "m");
        let b = FunctionId::method(TypeId::local("B"), "m");
        let caller = FunctionId::free("caller");
        let bits = RuntimeEffects::ALL.bits();
        let mut interfaces = Captured::default();
        for (target, key) in [(a, "a"), (b, "b")] {
            let selection = Selection {
                keys: BTreeSet::from([key.into()]),
                complete: true,
            };
            interfaces.targets.push((method, target, selection));
        }
        interfaces.sites.push(InterfaceCallSite {
            caller,
            method,
            key: Some("a".into()),
            span: Span::dummy(),
        });
        let mut nodes = HashMap::from([
            ((unit, method), node("I::m", bits)),
            ((unit, a), node("A::m", 0)),
            ((unit, b), node("B::m", 0)),
            ((unit, caller), node("caller", 0)),
        ]);
        let mut edges = HashMap::from([((unit, caller), BTreeSet::from(["I::m".to_owned()]))]);
        let resolve = |unit, id| (unit, id);
        let implementations = Implementations::new([(unit, &interfaces)], &nodes, &resolve);
        let unions = route(
            [(unit, &interfaces)],
            &implementations,
            &mut nodes,
            &resolve,
            &mut edges,
            None,
        )
        .unwrap();
        assert_eq!(unions.calls.len(), 1);
        assert_eq!(
            unions.calls[0],
            RoutedCall {
                caller: "caller".into(),
                method: "I::m".into(),
                target: unions.functions[0].id.clone(),
                span: Span::dummy(),
            }
        );
        let unions = unions.functions;
        assert_eq!(unions.len(), 1);
        assert_eq!(unions[0].callees, ["A::m"]);
        assert_eq!(unions[0].runtime_effects, bits);
        assert_eq!(
            edges[&(unit, caller)],
            BTreeSet::from([unions[0].id.clone()])
        );
    }
}
