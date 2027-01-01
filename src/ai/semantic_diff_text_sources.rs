//! Shared direct edges for presentation identity. Never materialize descendants.
use super::*;

#[derive(Debug, Default)]
pub(crate) struct SourceGraph {
    keys: Vec<String>,
    ids: HashMap<String, usize>,
    edges: Vec<Vec<usize>>,
    callers: Vec<Vec<usize>>,
    synthetic: Vec<bool>,
    declaration_context: Vec<Option<(usize, usize)>>,
    #[cfg(test)]
    visits: std::sync::atomic::AtomicUsize,
}
impl SourceGraph {
    pub(crate) fn capture(before: &Capture, after: &Capture) -> Self {
        let keys: Vec<_> = before
            .baseline
            .facts
            .keys()
            .chain(after.baseline.facts.keys())
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let ids: HashMap<_, _> = keys
            .iter()
            .enumerate()
            .map(|(i, k)| (k.clone(), i))
            .collect();
        let mut synthetic: Vec<bool> = keys
            .iter()
            .map(|k| {
                impact::is_forwarder(before, k)
                    || impact::is_forwarder(after, k)
                    || [before, after].iter().any(|c| {
                        c.kinds.get(k).is_some_and(|kind| {
                            matches!(
                                kind.synthetic,
                                crate::qualified_name::SyntheticKind::Indirect { .. }
                            )
                        })
                    })
            })
            .collect();
        let mut edges: Vec<Vec<usize>> = keys
            .iter()
            .map(|k| {
                [before, after]
                    .iter()
                    .filter_map(|c| c.baseline.facts.get(k))
                    .flat_map(|f| &f.callees)
                    .filter_map(|k| ids.get(k).copied())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect()
            })
            .collect();
        // Injected copies retain the defining body range even when normalization
        // assigns fresh AST IDs. Use that declaration origin, never effect causes.
        // A unique executable body (including an initializer without a signature)
        // remains a source boundary.
        for capture in [before, after] {
            let mut bodies = HashMap::new();
            for (key, function) in capture.retained.presentation_functions() {
                if let Some(location) = &function.body_location
                    && let Some(&node) = ids.get(key)
                {
                    let body = (&location.path, location.start, location.end);
                    let rank = (synthetic[node], node);
                    let entry = bodies.entry(body).or_insert(rank);
                    if rank < *entry {
                        *entry = rank;
                    }
                }
            }
            for (key, function) in capture.retained.presentation_functions() {
                if let Some(location) = &function.body_location
                    && let Some(&node) = ids.get(key)
                {
                    let body = (&location.path, location.start, location.end);
                    let source = bodies[&body].1;
                    if node == source {
                        synthetic[node] = false;
                    } else if synthetic[node] {
                        edges[node].push(source);
                    }
                }
            }
        }
        let mut declaration_context = vec![None; keys.len()];
        for capture in [before, after] {
            Self::inherit_closure_sources(
                capture,
                &ids,
                &mut synthetic,
                &mut edges,
                &mut declaration_context,
            );
        }
        for edges in &mut edges {
            edges.sort_unstable();
            edges.dedup();
        }
        let mut callers = vec![vec![]; keys.len()];
        for (caller, callees) in edges.iter().enumerate() {
            for &callee in callees {
                callers[callee].push(caller);
            }
        }
        Self {
            keys,
            ids,
            edges,
            callers,
            synthetic,
            declaration_context,
            #[cfg(test)]
            visits: Default::default(),
        }
    }

    // A closure copied with an injected body shares that declaration's
    // origin. Its contextual identity is not another source declaration.
    fn inherit_closure_sources(
        capture: &Capture,
        ids: &HashMap<String, usize>,
        synthetic: &mut [bool],
        edges: &mut [Vec<usize>],
        declaration_context: &mut [Option<(usize, usize)>],
    ) {
        let parents: HashMap<_, _> = capture
            .retained
            .presentation_functions()
            .filter_map(|(key, function)| {
                let (module, _) = crate::qualified_name::QualifiedName::new(key).split_first()?;
                Some(((module, function.name.as_str()), *ids.get(key)?))
            })
            .collect();
        let parent = |key: &str, name: &str| {
            let (module, _) = crate::qualified_name::QualifiedName::new(key).split_first()?;
            let (owner, _) = name.strip_prefix("<lambda ")?.rsplit_once('@')?;
            parents.get(&(module, owner)).copied()
        };
        // Generic expansion can omit a copied enclosing method record. The
        // exact shared source range still connects its closure to the declared
        // closure and its enclosing source body, without guessing from effects.
        let mut origins = HashMap::new();
        for (key, function) in capture.retained.presentation_functions() {
            if matching::is_lambda(key)
                && let Some(owner) = parent(key, &function.name)
                && !synthetic[owner]
                && let Some(location) = &function.body_location
            {
                origins.insert(
                    (&location.path, location.start, location.end),
                    (ids[key], owner),
                );
            }
        }
        for (key, function) in capture.retained.presentation_functions() {
            if !matching::is_lambda(key) {
                continue;
            }
            let owner = parent(key, &function.name);
            if owner.is_some_and(|owner| !synthetic[owner]) {
                continue;
            }
            let origin = function
                .body_location
                .as_ref()
                .and_then(|location| origins.get(&(&location.path, location.start, location.end)));
            let context = owner.or_else(|| origin.map(|(_, owner)| *owner));
            if let Some(context) = context {
                let node = ids[key];
                synthetic[node] = true;
                edges[node].push(origin.map_or(context, |(source, _)| *source));
                declaration_context[node] =
                    Some((context, origin.map_or(context, |(_, source)| *source)));
            }
        }
    }

    // Multi-source traversal assigns one representative without copying its
    // descendants. Source bodies are boundaries in either direction.
    fn walk(
        &self,
        seeds: impl Iterator<Item = usize>,
        reverse: bool,
    ) -> (Vec<Option<usize>>, usize) {
        let mut visits = 0;
        let mut owners = vec![None; self.keys.len()];
        let mut queue = VecDeque::new();
        for seed in seeds {
            owners[seed] = Some(seed);
            queue.push_back(seed);
        }
        while let Some(node) = queue.pop_front() {
            let edges = if reverse {
                &self.edges[node]
            } else {
                &self.callers[node]
            };
            for &next in edges {
                visits += 1;
                if self.synthetic[next] && owners[next].is_none() {
                    owners[next] = owners[node];
                    queue.push_back(next);
                }
            }
        }
        #[cfg(test)]
        self.visits
            .fetch_add(visits, std::sync::atomic::Ordering::Relaxed);
        (owners, visits)
    }
    fn owners(&self, seeds: impl Iterator<Item = usize>, reverse: bool) -> Vec<Option<usize>> {
        self.walk(seeds, reverse).0
    }
    // Two distinct witnesses suffice to distinguish a unique source from a
    // candidate set. Each node is queued at most twice; descendants stay shared.
    fn representatives(&self, canonical: &HashMap<String, String>) -> Vec<[Option<usize>; 2]> {
        let mut result = vec![[None; 2]; self.keys.len()];
        let mut queue = VecDeque::new();
        for (node, key) in self.keys.iter().enumerate() {
            if !self.synthetic[node] {
                let source = canonical
                    .get(key)
                    .and_then(|key| self.ids.get(key))
                    .copied()
                    .unwrap_or(node);
                result[node][0] = Some(source);
                queue.push_back((node, source));
            }
        }
        while let Some((node, source)) = queue.pop_front() {
            for &next in &self.callers[node] {
                #[cfg(test)]
                self.visits
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if self.synthetic[next]
                    && !result[next].contains(&Some(source))
                    && let Some(slot) = result[next].iter_mut().find(|slot| slot.is_none())
                {
                    *slot = Some(source);
                    queue.push_back((next, source));
                }
            }
        }
        result
    }
    #[cfg(test)]
    pub(super) fn work(&self) -> usize {
        self.visits.load(std::sync::atomic::Ordering::Relaxed)
    }
    #[cfg(test)]
    pub(super) fn metrics(&self) -> (usize, usize, usize) {
        let seeds = (0..self.keys.len()).filter(|i| !self.synthetic[*i]);
        let (_, visits) = self.walk(seeds, false);
        (
            self.keys.len(),
            self.edges.iter().map(Vec::len).sum(),
            visits,
        )
    }
}

impl Names {
    fn attribute_policy(
        &mut self,
        policy: &str,
        symbol: &str,
        selected: &str,
        direct: &HashSet<String>,
    ) {
        let selected = self
            .canonical
            .get(selected)
            .map_or(selected, String::as_str);
        if direct.contains(symbol) && !direct.contains(selected) {
            self.candidate_policies
                .entry(selected.to_owned())
                .or_default()
                .insert(policy.to_owned());
        }
        self.policy_aliases
            .insert((policy.to_owned(), symbol.to_owned()), selected.to_owned());
    }

    pub(crate) fn resolve(
        &mut self,
        changes: &[SymbolChange],
        summary: &ReportSummary,
        display: &DisplayNames,
    ) {
        let graph = &summary.human_graph;
        if graph.keys.is_empty() {
            return;
        }
        self.source_bodies.extend(
            graph
                .keys
                .iter()
                .enumerate()
                .filter(|(i, _)| !graph.synthetic[*i])
                .map(|(_, k)| k.clone()),
        );
        let indices: HashMap<_, _> = changes
            .iter()
            .enumerate()
            .map(|(i, c)| (c.symbol.as_str(), i))
            .collect();
        let id = |key: &str| graph.ids.get(key).copied();
        let real = |node: &usize| !graph.synthetic[*node];
        fn canonical_key<'a>(map: &'a HashMap<String, String>, key: &'a String) -> &'a String {
            map.get(key).unwrap_or(key)
        }
        let changed = graph.owners(
            graph
                .keys
                .iter()
                .enumerate()
                .filter(|(i, k)| {
                    real(i) && indices.contains_key(canonical_key(&self.canonical, k).as_str())
                })
                .map(|(i, _)| i),
            false,
        );
        let representatives = graph.representatives(&self.canonical);
        let represented: Vec<_> = representatives.iter().map(|pair| pair[0]).collect();
        let callers = graph.owners((0..graph.keys.len()).filter(real), true);
        // Callee identity also applies to unchanged synthetic records referenced
        // only by a newly added call edge.
        for (node, source) in represented.iter().enumerate() {
            if graph.synthetic[node]
                && let Some(source) = source
            {
                let key = if let Some((_, source)) = graph.declaration_context[node] {
                    canonical_key(&self.canonical, &graph.keys[source]).clone()
                } else if representatives[node][1].is_some() {
                    graph.keys[node].clone()
                } else {
                    canonical_key(&self.canonical, &graph.keys[*source]).clone()
                };
                self.labels
                    .entry(key.clone())
                    .or_insert_with(|| clean(&matching::human_name(&key, display)));
                self.sources.insert(graph.keys[node].clone(), vec![key]);
            }
        }
        let direct_policies: HashMap<_, HashSet<_>> = summary
            .human_policy
            .iter()
            .map(|(p, keys)| {
                (
                    *p,
                    keys.iter()
                        .map(|k| canonical_key(&self.canonical, k).clone())
                        .collect(),
                )
            })
            .collect();
        let violating: Vec<_> = summary
            .human_policy
            .iter()
            .map(|(policy, symbols)| {
                let symbols: HashSet<_> = symbols
                    .iter()
                    .map(|k| canonical_key(&self.canonical, k))
                    .collect();
                (
                    *policy,
                    graph.owners(
                        graph
                            .keys
                            .iter()
                            .enumerate()
                            .filter(|(i, k)| {
                                real(i) && symbols.contains(canonical_key(&self.canonical, k))
                            })
                            .map(|(i, _)| i),
                        false,
                    ),
                )
            })
            .collect();
        // A method-name query activates dispatch records for unrelated classes
        // too. Attribute an otherwise disconnected record to the source query,
        // never to an unchanged method that the compiler merely enumerated.
        let mut queries = HashMap::new();
        for (node, caller) in callers.iter().enumerate() {
            if graph.synthetic[node]
                && let Some(caller) = caller
            {
                queries
                    .entry(source_leaf(&graph.keys[node]))
                    .or_insert(*caller);
            }
        }
        let fixed: Vec<_> = effect_names(RuntimeEffects::ALL.bits())
            .into_iter()
            .chain(std::iter::once("console-output".into()))
            .collect();
        let mut masks = vec![[0u32; 2]; graph.keys.len()];
        let mut queue = VecDeque::new();
        for (node, key) in graph.keys.iter().enumerate() {
            if let Some(&index) = indices.get(canonical_key(&self.canonical, key).as_str())
                && !graph.synthetic[node]
            {
                let c = &changes[index];
                for (side, delta) in [
                    c.effects.as_ref().map_or(&[][..], |e| e.added.as_slice()),
                    c.effects.as_ref().map_or(&[][..], |e| e.removed.as_slice()),
                ]
                .into_iter()
                .enumerate()
                {
                    let facts = Facts::new(delta);
                    for (bit, key) in fixed.iter().enumerate() {
                        if facts.covered.contains(key) {
                            masks[node][side] |= 1 << bit;
                        }
                    }
                }
                queue.push_back(node);
            }
        }
        while let Some(node) = queue.pop_front() {
            for &next in &graph.callers[node] {
                #[cfg(test)]
                graph
                    .visits
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if !graph.synthetic[next] {
                    continue;
                }
                let merged = [
                    masks[next][0] | masks[node][0],
                    masks[next][1] | masks[node][1],
                ];
                if merged != masks[next] {
                    masks[next] = merged;
                    queue.push_back(next);
                }
            }
        }
        for (i, c) in changes.iter().enumerate() {
            let Some(node) = id(&c.symbol).filter(|n| graph.synthetic[*n]) else {
                continue;
            };
            // Copied closures belong to the same declaration change as their
            // containing injected body, even if their call edges differ.
            let context = graph.declaration_context[node].map_or(node, |(context, _)| context);
            let caller = callers[context]
                .or_else(|| queries.get(source_leaf(&graph.keys[context])).copied());
            let owner = changed[context].or(caller).or(represented[context]);
            if let Some(owner) = owner {
                let key = self
                    .canonical
                    .get(&graph.keys[owner])
                    .unwrap_or(&graph.keys[owner])
                    .clone();
                let identity = if let Some((_, source)) = graph.declaration_context[node] {
                    source
                } else if representatives[node][1].is_some() {
                    node
                } else {
                    represented[node].unwrap_or(owner)
                };
                let identity = self
                    .canonical
                    .get(&graph.keys[identity])
                    .unwrap_or(&graph.keys[identity])
                    .clone();
                self.sources.insert(c.symbol.clone(), vec![identity]);
                if let Some(&index) = indices.get(key.as_str()) {
                    self.forwarding.insert(i, index);
                }
                for (policy, owners) in &violating {
                    let selected = owners[context].or(caller).unwrap_or(owner);
                    self.attribute_policy(
                        policy,
                        &c.symbol,
                        &graph.keys[selected],
                        &direct_policies[policy],
                    );
                }
            }
            self.coverage.insert(
                c.symbol.clone(),
                std::array::from_fn(|side| {
                    fixed
                        .iter()
                        .enumerate()
                        .filter(|(bit, _)| masks[node][side] & (1 << bit) != 0)
                        .map(|(_, key)| key.clone())
                        .collect()
                }),
            );
        }
    }
}
