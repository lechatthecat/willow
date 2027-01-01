//! Shared caller reachability for every changed symbol.
use super::*;

pub(super) fn count(changes: &[SymbolChange]) -> usize {
    changes
        .iter()
        .flat_map(|change| &change.impacted_callers)
        .collect::<BTreeSet<_>>()
        .len()
}

// Function-only entries with no source declaration are compiler forwarding
// nodes: class/interface dispatch and injected default-method forwarding.
// Lambdas and other executable synthetic bodies remain source boundaries.
pub(super) fn is_forwarder(capture: &Capture, name: &str) -> bool {
    capture.kinds.get(name).is_some_and(|kind| {
        kind.symbol == SymbolKind::Function
            && matches!(
                kind.synthetic,
                crate::qualified_name::SyntheticKind::Source
                    | crate::qualified_name::SyntheticKind::Dispatch
            )
            && capture
                .baseline
                .facts
                .get(name)
                .is_some_and(|fact| fact.signature.is_none())
    })
}

const BITSET_WORD_LIMIT: usize = 8 * 1024 * 1024;

struct Reachability {
    components: Vec<usize>,
    bits: Vec<Vec<u64>>,
    word_unions: usize,
}
impl Reachability {
    fn contains(&self, node: usize, seed: usize) -> bool {
        self.bits[self.components[node]][seed / 64] & (1 << (seed % 64)) != 0
    }
    fn words(&self) -> usize {
        self.bits.iter().map(Vec::len).sum()
    }
}

// Stop at source bodies: a path through another real function is mutual or
// transitive recursion, even when forwarding nodes occur along that path.
fn mark_recursion(
    changes: &mut [SymbolChange],
    seeds: &[(usize, String)],
    names: &[String],
    ids: &BTreeMap<&str, usize>,
    capture: &Capture,
    target: bool,
) -> Result<usize> {
    let mut starts = Vec::new();
    let mut terminals = Vec::new();
    for (bit, (index, seed)) in seeds.iter().enumerate() {
        let change = &changes[*index];
        let name = if target {
            change
                .renamed_to
                .as_ref()
                .and_then(Option::as_ref)
                .unwrap_or(seed)
        } else {
            seed
        };
        if change.forwarding {
            continue;
        }
        let mut direct = false;
        for caller in capture.baseline.callers.get(name).into_iter().flatten() {
            direct |= caller == name;
            if is_forwarder(capture, caller)
                && let Some(&node) = ids.get(caller.as_str())
            {
                starts.push((node, bit));
            }
        }
        if let Some(&node) = ids.get(name.as_str()) {
            terminals.push((*index, node, bit));
        }
        changes[*index].recursive |= direct;
    }
    if starts.is_empty() {
        return Ok(0);
    }
    let edges: Vec<Vec<usize>> = names
        .iter()
        .map(|name| {
            if is_forwarder(capture, name) {
                capture
                    .baseline
                    .callers
                    .get(name)
                    .into_iter()
                    .flatten()
                    .filter_map(|caller| ids.get(caller.as_str()).copied())
                    .collect()
            } else {
                vec![]
            }
        })
        .collect();
    let reach = propagate(&edges, seeds.len(), starts, BITSET_WORD_LIMIT)?;
    for (index, node, bit) in terminals {
        changes[index].recursive |= reach.contains(node, bit);
    }
    Ok(reach.word_unions)
}

pub(super) fn assign(
    changes: &mut [SymbolChange],
    before: &Capture,
    after: &Capture,
) -> Result<usize> {
    let seeds: Vec<_> = changes
        .iter()
        .enumerate()
        .filter(|(_, change)| change.matching != MatchKind::Ambiguous)
        .map(|(i, change)| (i, change.symbol.clone()))
        .collect();
    if seeds.is_empty() {
        return Ok(0);
    }
    for (index, seed) in &seeds {
        let change = &mut changes[*index];
        let target = change
            .renamed_to
            .as_ref()
            .and_then(Option::as_ref)
            .unwrap_or(seed);
        change.forwarding = is_forwarder(before, seed) || is_forwarder(after, target);
    }
    let mut aliases: BTreeMap<String, String> = BTreeMap::new();
    for change in changes.iter() {
        if let Some(Some(new)) = &change.renamed_to {
            aliases.insert(change.symbol.clone(), new.clone());
            aliases.insert(new.clone(), change.symbol.clone());
        }
    }
    let mut reached: BTreeSet<String> = seeds.iter().map(|(_, s)| s.clone()).collect();
    let mut pending: VecDeque<_> = reached.iter().cloned().collect();
    let mut graph = BTreeMap::new();
    while let Some(node) = pending.pop_front() {
        let edges: BTreeSet<_> = before
            .baseline
            .callers
            .get(&node)
            .into_iter()
            .flatten()
            .chain(after.baseline.callers.get(&node).into_iter().flatten())
            .chain(aliases.get(&node).into_iter().flat_map(|alias| {
                before
                    .baseline
                    .callers
                    .get(alias)
                    .into_iter()
                    .flatten()
                    .chain(after.baseline.callers.get(alias).into_iter().flatten())
            }))
            .cloned()
            .collect();
        for caller in &edges {
            if reached.insert(caller.clone()) {
                pending.push_back(caller.clone());
            }
        }
        graph.insert(node, edges);
    }
    let names: Vec<_> = reached.into_iter().collect();
    let ids: BTreeMap<_, _> = names
        .iter()
        .enumerate()
        .map(|(i, s)| (s.as_str(), i))
        .collect();
    let edges: Vec<Vec<usize>> = names
        .iter()
        .map(|s| graph[s].iter().map(|c| ids[c.as_str()]).collect())
        .collect();
    let recursion_work = mark_recursion(changes, &seeds, &names, &ids, before, false)?
        + mark_recursion(changes, &seeds, &names, &ids, after, true)?;
    let reach = propagate(
        &edges,
        seeds.len(),
        seeds
            .iter()
            .enumerate()
            .map(|(bit, (_, seed))| (ids[seed.as_str()], bit)),
        BITSET_WORD_LIMIT,
    )?;
    // Walk the other direction through forwarding nodes to identify the source
    // bodies represented by each forwarding change. They are its self identity,
    // not its impacted callers. Preserve evidence and external callers.
    let forwarding: Vec<_> = names
        .iter()
        .map(|name| is_forwarder(before, name) || is_forwarder(after, name))
        .collect();
    let represented = if changes.iter().any(|change| change.forwarding) {
        let mut represented_edges = vec![vec![]; names.len()];
        for (callee, callers) in edges.iter().enumerate() {
            for &caller in callers {
                if forwarding[caller] {
                    represented_edges[caller].push(callee);
                }
            }
        }
        Some(propagate(
            &represented_edges,
            seeds.len(),
            seeds
                .iter()
                .enumerate()
                .filter(|(_, (index, _))| changes[*index].forwarding)
                .map(|(bit, (_, seed))| (ids[seed.as_str()], bit)),
            BITSET_WORD_LIMIT - reach.words(),
        )?)
    } else {
        None
    };
    let mut emitted = 0usize;
    for (node, name) in names.iter().enumerate() {
        // Summaries remain in the graph so real callers behind virtual
        // dispatch are reached, but are not themselves source callers.
        if forwarding[node] {
            continue;
        }
        for (word, &value) in reach.bits[reach.components[node]].iter().enumerate() {
            let mut value = value;
            while value != 0 {
                let bit = word * 64 + value.trailing_zeros() as usize;
                let (change, seed) = &seeds[bit];
                let change = &mut changes[*change];
                let renamed_self =
                    change.renamed_to.as_ref().and_then(Option::as_ref) == Some(name);
                if !renamed_self
                    && (seed != name || change.recursive)
                    && !represented
                        .as_ref()
                        .is_some_and(|represented| represented.contains(node, bit))
                {
                    emitted += 1;
                    ensure!(emitted <= 1_000_000, "caller evidence exceeds output limit");
                    change.impacted_callers.push(name.clone());
                }
                value &= value - 1;
            }
        }
    }
    Ok(reach.word_unions + recursion_work + represented.as_ref().map_or(0, |r| r.word_unions))
}

fn propagate(
    edges: &[Vec<usize>],
    seed_count: usize,
    starts: impl IntoIterator<Item = (usize, usize)>,
    word_limit: usize,
) -> Result<Reachability> {
    let components = crate::semantic::effects::strongly_connected_components(edges);
    let count = components.iter().max().map_or(0, |c| c + 1);
    let mut dag = vec![BTreeSet::new(); count];
    let mut indegree = vec![0; count];
    for (node, edges) in edges.iter().enumerate() {
        let from = components[node];
        for &target in edges {
            let to = components[target];
            if from != to && dag[from].insert(to) {
                indegree[to] += 1;
            }
        }
    }
    let words = seed_count.div_ceil(64);
    ensure!(
        count.checked_mul(words).is_some_and(|n| n <= word_limit),
        "caller evidence exceeds 64 MiB"
    );
    let mut bits = vec![vec![0u64; words]; count];
    for (node, bit) in starts {
        bits[components[node]][bit / 64] |= 1 << (bit % 64);
    }
    let mut ready: VecDeque<_> = indegree
        .iter()
        .enumerate()
        .filter(|(_, n)| **n == 0)
        .map(|(i, _)| i)
        .collect();
    let mut word_unions = 0;
    while let Some(from) = ready.pop_front() {
        let source = bits[from].clone();
        for &to in &dag[from] {
            for (target, source) in bits[to].iter_mut().zip(&source) {
                *target |= source;
                word_unions += 1;
            }
            indegree[to] -= 1;
            if indegree[to] == 0 {
                ready.push_back(to);
            }
        }
    }
    Ok(Reachability {
        components,
        bits,
        word_unions,
    })
}
