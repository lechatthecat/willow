//! Presentation only: resolve shared captured edges without transitive name copies.
use super::*;
use std::collections::{HashMap, HashSet};

#[path = "semantic_diff_text_sources.rs"]
mod sources;
pub(super) use sources::SourceGraph;

/// Capture source names once. Signature-less forwarding records must not turn
/// a source method into two declarations in the collision index.
pub(super) fn source_names(before: &Baseline, after: &Baseline) -> std::sync::Arc<Vec<String>> {
    let mut seen = HashSet::new();
    let mut names = Vec::new();
    for (key, fact) in before.facts.iter().chain(after.facts.iter()) {
        if fact
            .signature
            .as_ref()
            .and_then(|s| s.kind.as_ref())
            .is_some_and(|kind| {
                matches!(
                    kind,
                    SymbolKind::Function | SymbolKind::Method | SymbolKind::Constructor
                )
            })
            && seen.insert(key.as_str())
        {
            names.push(key.clone());
        }
    }
    std::sync::Arc::new(names)
}

/// Resolve collisions once, including unchanged callers and v4 comparisons.
pub(super) struct Names {
    labels: HashMap<String, String>,
    forwarding: HashMap<usize, usize>,
    sources: HashMap<String, Vec<String>>,
    canonical: HashMap<String, String>,
    coverage: HashMap<String, [HashSet<String>; 2]>,
    source_bodies: HashSet<String>,
    candidate_policies: BTreeMap<String, BTreeSet<String>>,
    policy_aliases: HashMap<(String, String), String>,
    #[cfg(test)]
    symbol_visits: usize,
    #[cfg(test)]
    detail_visits: std::cell::Cell<usize>,
}
impl Names {
    pub(super) fn new<'a>(
        changes: &'a [SymbolChange],
        extra: impl Iterator<Item = &'a str>,
        display: &DisplayNames,
        context: &'a [String],
    ) -> Self {
        let mut extra = extra.peekable();
        let context = if changes.is_empty() && extra.peek().is_none() {
            &[][..]
        } else {
            context
        };
        let mut identities = HashMap::new();
        #[cfg(test)]
        let mut symbol_visits = 0;
        for symbol in changes
            .iter()
            .flat_map(|c| {
                std::iter::once(&c.symbol)
                    .chain(direct_callers(c))
                    .chain(c.renamed_to.iter().flatten())
            })
            .chain(context)
            .map(String::as_str)
        {
            #[cfg(test)]
            {
                symbol_visits += 1;
            }
            identities
                .entry(symbol.to_owned())
                .or_insert_with(|| identity(symbol, display));
        }
        for symbol in changes
            .iter()
            .flat_map(|c| c.effects.iter())
            .flat_map(|e| e.added.iter().chain(&e.removed))
            .filter_map(|e| e.strip_prefix("io-callee:"))
        {
            identities
                .entry(symbol.to_owned())
                .or_insert_with(|| identity(symbol, display));
        }
        let mut canonical = HashMap::new();
        for c in changes {
            canonical.insert(c.symbol.clone(), c.symbol.clone());
            if let Some(Some(target)) = &c.renamed_to {
                canonical.insert(target.clone(), c.symbol.clone());
                if c.matching == MatchKind::Exact {
                    let id = identities[target].clone();
                    identities.insert(c.symbol.clone(), id);
                }
            }
        }
        let mut source = HashMap::new();
        for (i, change) in changes.iter().enumerate().filter(|(_, c)| !c.forwarding) {
            let id = &identities[&change.symbol];
            let entry = source
                .entry((id.0.as_str(), id.2.as_str()))
                .or_insert(Some(i));
            if *entry != Some(i) {
                *entry = None;
            }
        }
        let indices: HashMap<_, _> = changes
            .iter()
            .enumerate()
            .map(|(i, c)| (c.symbol.as_str(), i))
            .collect();
        let forwarding: HashMap<_, _> = changes
            .iter()
            .enumerate()
            .filter(|(_, c)| c.forwarding)
            .filter_map(|(i, c)| {
                let id = &identities[&c.symbol];
                let root = source
                    .get(&(id.0.as_str(), id.2.as_str()))
                    .copied()
                    .flatten();
                root.map(|root| (i, root))
            })
            .collect();
        let sources: HashMap<String, Vec<String>> = changes
            .iter()
            .map(|c| {
                let represented = if let Some(root) = forwarding.get(&indices[c.symbol.as_str()]) {
                    vec![changes[*root].symbol.clone()]
                } else {
                    vec![c.symbol.clone()]
                };
                let mut seen = HashSet::new();
                (
                    c.symbol.clone(),
                    represented
                        .into_iter()
                        .map(|s| canonical.get(&s).cloned().unwrap_or(s))
                        .filter(|s| seen.insert(s.clone()))
                        .collect(),
                )
            })
            .collect();
        // A compiler forwarding record is not another source declaration.
        for (&forwarder, &source) in &forwarding {
            if sources[&changes[forwarder].symbol].len() != 1 {
                continue;
            }
            let id = identities[&changes[source].symbol].clone();
            identities.insert(changes[forwarder].symbol.clone(), id);
        }
        // Compiler method selectors and unchanged declarations are one identity.
        let methods: HashMap<_, _> = identities
            .values()
            .filter(|id| id.1 == "method")
            .map(|id| ((id.0.clone(), id.2.clone()), id.clone()))
            .collect();
        for id in identities.values_mut() {
            if id.1 == "function"
                && let Some(method) = methods.get(&(id.0.clone(), id.2.clone()))
            {
                *id = method.clone();
            }
        }
        // v4 comparison symbols are source-qualified names, whereas effect
        // records use declaration keys. Reuse a unique source identity.
        let mut aliases = HashMap::new();
        for id in identities.values() {
            let entry = aliases.entry(id.2.as_str()).or_insert(Some(id));
            if entry.is_some_and(|prior| prior != id) {
                *entry = None;
            }
        }
        let source_ids: HashMap<_, _> = identities
            .iter()
            .map(|(key, id)| (key.strip_suffix("#0").unwrap_or(key), id))
            .collect();
        let extra: Vec<_> = extra
            .map(|symbol| {
                // Captured mappings take precedence even when only the other
                // declaration with this short name has an effect change.
                let id =
                    if let Some(source) = display.0.get(symbol).or_else(|| display.1.get(symbol)) {
                        source_ids
                            .get(source.as_str())
                            .copied()
                            .cloned()
                            .unwrap_or_else(|| identity(symbol, display))
                    } else {
                        aliases
                            .get(symbol)
                            .and_then(|id| *id)
                            .cloned()
                            .unwrap_or_else(|| identity(symbol, display))
                    };
                (symbol.to_owned(), id)
            })
            .collect();
        identities.extend(extra);
        let names = identity_labels(&identities);
        Self {
            labels: names,
            forwarding,
            sources,
            canonical,
            coverage: HashMap::new(),
            source_bodies: HashSet::new(),
            policy_aliases: HashMap::new(),
            candidate_policies: BTreeMap::new(),
            #[cfg(test)]
            symbol_visits,
            #[cfg(test)]
            detail_visits: Default::default(),
        }
    }

    fn source_key<'a>(&'a self, key: &'a str) -> &'a str {
        let key = self.canonical.get(key).map_or(key, String::as_str);
        self.sources
            .get(key)
            .and_then(|s| s.first())
            .map_or(key, String::as_str)
    }
    fn source(&self, change: &SymbolChange) -> bool {
        !self.coverage.contains_key(&change.symbol)
            && (!change.forwarding || self.source_bodies.contains(&change.symbol))
    }
    fn direct(&self, change: &SymbolChange) -> bool {
        self.source(change) && source_edit(change)
    }
    fn callers<'a>(&self, change: &'a SymbolChange) -> &'a [String] {
        if self.direct(change) {
            &change.impacted_callers
        } else {
            &[]
        }
    }

    pub(super) fn get(&self, key: &str) -> String {
        if let Some(sources) = self.sources.get(key)
            && (sources.len() != 1 || sources[0] != key)
        {
            let label = sources
                .iter()
                .map(|s| self.labels.get(s).cloned().unwrap_or_else(|| clean(s)))
                .collect::<Vec<_>>()
                .join(", ");
            return if sources.len() > 1 {
                format!("dispatch through {label}")
            } else {
                label
            };
        }
        self.labels
            .get(key)
            .cloned()
            .unwrap_or_else(|| clean(&matching::human_name(key, &Default::default())))
    }
}

type Identity = (String, String, String, String);
fn identity_labels(identities: &HashMap<String, Identity>) -> HashMap<String, String> {
    // Count distinct source identities, not references to those identities.
    let mut leaves: HashMap<&str, HashSet<(&str, &str, &str)>> = HashMap::new();
    let mut qualified: HashMap<&str, HashSet<(&str, &str)>> = HashMap::new();
    let mut modules: HashMap<(&str, &str), HashSet<&str>> = HashMap::new();
    for (module, kind, name, leaf) in identities.values() {
        leaves.entry(leaf).or_default().insert((module, kind, name));
        qualified.entry(name).or_default().insert((module, kind));
        modules.entry((module, name)).or_default().insert(kind);
    }
    identities
        .iter()
        .map(|(key, (module, kind, name, leaf))| {
            let label = if leaves[leaf.as_str()].len() == 1 {
                leaf.clone()
            } else if qualified[name.as_str()].len() == 1 {
                name.clone()
            } else if modules[&(module.as_str(), name.as_str())].len() == 1 {
                format!("{module}: {name}")
            } else {
                format!("{module}: {name} ({kind})")
            };
            (key.clone(), label)
        })
        .collect()
}

fn identity(symbol: &str, display: &DisplayNames) -> (String, String, String, String) {
    let mut full = matching::human_name(symbol, display);
    if symbol.contains("<lambda ")
        && let Some((_, offset)) = symbol.rsplit_once('@')
    {
        let offset = offset.split('>').next().unwrap_or(offset);
        full.push_str(&format!(" (source offset {offset})"));
    }
    let parts = full.split_once("::").and_then(|(module, rest)| {
        let (kind, name) = rest.split_once("::")?;
        matches!(kind, "function" | "method" | "constant" | "constructor")
            .then_some((module, kind, name))
    });
    let (module, kind, name) = parts.unwrap_or(("", "", &full));
    let name = clean_source_name(name);
    let leaf = source_leaf(&name).to_owned();
    (module.into(), kind.into(), name, leaf)
}

// A source spelling can contain qualified types inside generic arguments.
// Shorten only at a top-level separator, including nested generic type orders.
fn source_leaf(name: &str) -> &str {
    let mut depth = 0usize;
    let mut start = 0;
    for (offset, character) in name.char_indices() {
        match character {
            '<' | '(' | '[' | '{' => depth += 1,
            '>' if offset > 0 && name.as_bytes()[offset - 1] == b'-' => {}
            '>' | ')' | ']' | '}' => depth = depth.saturating_sub(1),
            ':' if depth == 0 && name[offset..].starts_with("::") => start = offset + 2,
            _ => {}
        }
    }
    &name[start..]
}

fn clean_source_name(text: &str) -> String {
    text.replace("::$default$", "::")
}

fn clean(text: &str) -> String {
    clean_source_name(
        &text
            .replace("::function::", ": ")
            .replace("::method::", ": "),
    )
}

#[derive(Default)]
struct Facts {
    labels: BTreeMap<String, String>,
    covered: HashSet<String>,
}
impl Facts {
    fn new(effects: &[String]) -> Self {
        let mut facts = Self::default();
        let mut categories = HashSet::new();
        let mut operations = HashSet::new();
        let mut console = BTreeSet::new();
        for effect in effects {
            if let Some(rest) = effect.strip_prefix("io-operation:") {
                if let Some((category, operation)) = rest.split_once(':') {
                    if category == "console" {
                        console.insert(operation);
                    }
                    operations.insert(category);
                    categories.insert(category);
                }
            } else if let Some(category) = effect.strip_prefix("may-io:") {
                categories.insert(category);
            }
        }
        for effect in effects {
            if effect.starts_with("io-callee:") {
                continue;
            }
            let (key, label) = if let Some(rest) = effect.strip_prefix("io-operation:") {
                let (category, operation) = rest.split_once(':').unwrap_or(("other", rest));
                facts.covered.insert("may-io".into());
                facts.covered.insert(format!("may-io:{category}"));
                if category == "console" {
                    if facts.labels.contains_key("console-output") {
                        continue;
                    }
                    (
                        "console-output".into(),
                        format!(
                            "write to the console ({})",
                            console.iter().copied().collect::<Vec<_>>().join(", ")
                        ),
                    )
                } else {
                    (
                        effect.clone(),
                        format!("{} ({operation})", category_label(category)),
                    )
                }
            } else if let Some(category) = effect.strip_prefix("may-io:") {
                facts.covered.insert("may-io".into());
                if operations.contains(category) {
                    continue;
                }
                (effect.clone(), category_label(category).into())
            } else {
                if effect == "may-io" && !categories.is_empty() {
                    continue;
                }
                let label = match effect.as_str() {
                    "may-allocate" => "allocate",
                    "may-block" => "block",
                    "may-suspend" => "suspend",
                    "may-preempt" => "be preempted",
                    "no-preempt-region" => "enter a non-preemptible region",
                    "may-panic" => "panic",
                    "may-checked-panic" => "fail a runtime check",
                    "may-io" => "perform I/O",
                    other => other,
                };
                (effect.clone(), label.into())
            };
            facts.covered.insert(key.clone());
            facts.labels.insert(key, label);
        }
        facts
    }

    fn remaining(&self, parent: Option<&Self>) -> String {
        self.labels
            .iter()
            .filter(|(key, _)| parent.is_none_or(|p| !p.covered.contains(*key)))
            .map(|(_, label)| label.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn category_label(category: &str) -> &str {
    match category {
        "console" => "use the console",
        "fs-read" => "read files",
        "fs-write" => "write files",
        "net" => "use the network",
        "process" => "interact with processes",
        "other" => "perform other I/O",
        other => other,
    }
}

fn source_edit(change: &SymbolChange) -> bool {
    change.body_changed
        || change.matching != MatchKind::Exact
        || change
            .contract
            .as_ref()
            .is_some_and(|c| c.change != ContractChange::Unchanged)
}
fn direct(change: &SymbolChange) -> bool {
    !change.forwarding && source_edit(change)
}

fn direct_callers(change: &SymbolChange) -> &[String] {
    if direct(change) {
        &change.impacted_callers
    } else {
        &[]
    }
}

struct Owner {
    root: usize,
    added: u32,
    removed: u32,
}

struct Plan<'a> {
    owner: HashMap<&'a str, Owner>,
    aggregate_keys: HashMap<String, u32>,
    children: Vec<Vec<usize>>,
    roots: Vec<usize>,
    #[cfg(test)]
    visits: (usize, usize),
}
impl<'a> Plan<'a> {
    fn new(changes: &'a [SymbolChange], names: &'a Names) -> Self {
        let mut plan = Self {
            owner: HashMap::new(),
            aggregate_keys: effect_names(RuntimeEffects::ALL.bits())
                .into_iter()
                .chain(std::iter::once("console-output".into()))
                .enumerate()
                .map(|(i, key)| (key, 1 << i))
                .collect(),
            children: vec![Vec::new(); changes.len()],
            roots: Vec::new(),
            #[cfg(test)]
            visits: (0, 0),
        };
        for (i, change) in changes.iter().enumerate() {
            #[cfg(test)]
            {
                plan.visits.0 += 1;
            }
            if !names.direct(change) {
                continue;
            }
            // Only aggregate effects propagate; operation/resource evidence is
            // local to a callable. Union a fixed-size mask per membership, not
            // every root's potentially unbounded operation strings.
            let mask = |effects: &[String]| {
                let facts = Facts::new(effects);
                plan.aggregate_keys
                    .iter()
                    .filter(|(key, _)| facts.covered.contains(*key))
                    .fold(0, |mask, (_, bit)| mask | bit)
            };
            let added = mask(change.effects.as_ref().map_or(&[], |e| e.added.as_slice()));
            let removed = mask(
                change
                    .effects
                    .as_ref()
                    .map_or(&[], |e| e.removed.as_slice()),
            );
            let source = names.source_key(&change.symbol);
            for caller in &change.impacted_callers {
                #[cfg(test)]
                {
                    plan.visits.1 += 1;
                }
                let caller = names
                    .canonical
                    .get(caller)
                    .map_or(caller.as_str(), String::as_str);
                if names.source_key(caller) != source {
                    let owner = plan.owner.entry(caller).or_insert(Owner {
                        root: i,
                        added: 0,
                        removed: 0,
                    });
                    owner.added |= added;
                    owner.removed |= removed;
                }
            }
            plan.roots.push(i);
        }
        for (&forwarder, &source) in &names.forwarding {
            plan.owner.insert(
                &changes[forwarder].symbol,
                Owner {
                    root: plan
                        .owner
                        .get(changes[source].symbol.as_str())
                        .map_or(source, |owner| owner.root),
                    added: 0,
                    removed: 0,
                },
            );
        }
        for (i, change) in changes.iter().enumerate() {
            #[cfg(test)]
            {
                plan.visits.0 += 1;
            }
            if names.direct(change) {
                continue;
            }
            if let Some(parent) = plan.owner.get(change.symbol.as_str()) {
                plan.children[parent.root].push(i);
            } else {
                plan.roots.push(i);
            }
        }
        plan
    }
}

/// Each change and supplied caller membership is indexed a constant number of
/// times. No per-root scan of all changes, transitive closure, or cause chains.
pub(super) fn changes(
    changes: &[SymbolChange],
    names: &Names,
    locations: &locations::HumanLocations,
) -> String {
    let plan = Plan::new(changes, names);
    let Plan {
        owner,
        aggregate_keys,
        children,
        roots,
        ..
    } = plan;
    let recursive: HashSet<_> = changes
        .iter()
        .filter(|c| c.recursive)
        .map(|c| c.symbol.as_str())
        .collect();
    let mut text = String::new();
    let mut forwarding_text = forwarding_details(changes, names, locations);
    for root in roots {
        let change = &changes[root];
        if names.coverage.contains_key(&change.symbol) || names.forwarding.contains_key(&root) {
            continue;
        }
        let added = Facts::new(change.effects.as_ref().map_or(&[], |e| e.added.as_slice()));
        let removed = Facts::new(
            change
                .effects
                .as_ref()
                .map_or(&[], |e| e.removed.as_slice()),
        );
        render_change(&mut text, change, names, locations, &added, &removed, None);
        if let Some(details) = forwarding_text.remove(&root) {
            text.push_str(&details);
        }
        let source = names.source_key(&change.symbol);
        let mut seen_callers = HashSet::new();
        let callers: Vec<_> = names
            .callers(change)
            .iter()
            .filter(|name| names.source_key(name) != source)
            .map(|name| {
                let label = names.get(name);
                if recursive.contains(name.as_str()) {
                    format!("{label} (recursive)")
                } else {
                    label
                }
            })
            .filter(|label| seen_callers.insert(label.clone()))
            .collect();
        if !callers.is_empty() {
            text.push_str(&format!("  also reaches: {}\n", callers.join(", ")));
        }
        for &child in &children[root] {
            if names.coverage.contains_key(&changes[child].symbol)
                || names.forwarding.contains_key(&child)
            {
                continue;
            }
            let c = &changes[child];
            let mut a = Facts::new(c.effects.as_ref().map_or(&[], |e| e.added.as_slice()));
            let mut r = Facts::new(c.effects.as_ref().map_or(&[], |e| e.removed.as_slice()));
            if let Some(owner) = owner.get(c.symbol.as_str()) {
                a.labels.retain(|key, _| {
                    aggregate_keys
                        .get(key)
                        .is_none_or(|bit| owner.added & bit == 0)
                });
                r.labels.retain(|key, _| {
                    aggregate_keys
                        .get(key)
                        .is_none_or(|bit| owner.removed & bit == 0)
                });
            }
            let child_start = text.len();
            render_change(
                &mut text,
                c,
                names,
                locations,
                &a,
                &r,
                Some((&added, &removed)),
            );
            if let Some(details) = forwarding_text.remove(&child) {
                if text.len() == child_start {
                    text.push_str(&format!("  {}\n", names.get(&c.symbol)));
                }
                for line in details.lines() {
                    text.push_str("  ");
                    text.push_str(line);
                    text.push('\n');
                }
            }
        }
    }
    text
}

fn forwarding_details(
    changes: &[SymbolChange],
    names: &Names,
    locations: &locations::HumanLocations,
) -> HashMap<usize, String> {
    let mut output = HashMap::new();
    if names.forwarding.is_empty() {
        return output;
    }
    let facts: HashMap<_, _> = changes
        .iter()
        .map(|c| {
            (
                c.symbol.as_str(),
                (
                    Facts::new(c.effects.as_ref().map_or(&[], |e| &e.added)),
                    Facts::new(c.effects.as_ref().map_or(&[], |e| &e.removed)),
                ),
            )
        })
        .collect();
    let stable: HashMap<_, _> = names
        .forwarding
        .values()
        .copied()
        .collect::<HashSet<_>>()
        .into_iter()
        .map(|i| {
            (
                i,
                [
                    Facts::new(changes[i].effects.as_ref().map_or(&[], |e| &e.base)),
                    Facts::new(changes[i].effects.as_ref().map_or(&[], |e| &e.target)),
                ],
            )
        })
        .collect();
    let mut emitted: HashMap<usize, [HashSet<String>; 2]> = HashMap::new();
    let mut callers: HashSet<_> = changes
        .iter()
        .filter(|c| names.source(c))
        .flat_map(|c| std::iter::once(&c.symbol).chain(names.callers(c)))
        .map(|key| names.source_key(key))
        .collect();
    for index in (0..changes.len()).filter(|i| names.forwarding.contains_key(i)) {
        let c = &changes[index];
        let owner = names.forwarding[&index];
        let owner_change = &changes[owner];
        let lifecycle = matches!(c.matching, MatchKind::Added | MatchKind::Removed);
        let prior = emitted.entry(owner).or_default();
        let text = output
            .entry(names.forwarding[&index])
            .or_insert_with(String::new);
        let mut added = Facts::default();
        let mut removed = Facts::default();
        let (a, r) = &facts[c.symbol.as_str()];
        for (visible, covered, side) in [(a, &mut added, 0), (r, &mut removed, 1)] {
            for key in visible.labels.keys() {
                #[cfg(test)]
                names.detail_visits.set(names.detail_visits.get() + 1);
                let owner_delta = &facts[owner_change.symbol.as_str()];
                if lifecycle
                    || stable[&owner][side].covered.contains(key)
                    || (if side == 0 {
                        &owner_delta.0
                    } else {
                        &owner_delta.1
                    })
                    .covered
                    .contains(key)
                    || !prior[side].insert(key.clone())
                    || names
                        .coverage
                        .get(&c.symbol)
                        .is_some_and(|m| m[side].contains(key))
                    || names.sources[&c.symbol]
                        .iter()
                        .filter(|s| *s != &c.symbol)
                        .filter_map(|s| facts.get(s.as_str()))
                        .any(|pair| {
                            (if side == 0 { &pair.0 } else { &pair.1 })
                                .covered
                                .contains(key)
                        })
                {
                    covered.covered.insert(key.clone());
                }
            }
        }
        render_change(text, c, names, locations, a, r, Some((&added, &removed)));
        let extra: Vec<_> = c
            .impacted_callers
            .iter()
            .map(|s| names.source_key(s))
            .filter(|s| callers.insert(*s))
            .map(|s| names.get(s))
            .collect();
        if !extra.is_empty() {
            text.push_str(&format!(
                "  call analysis also reaches: {}\n",
                extra.join(", ")
            ));
        }
    }
    output.retain(|_, text| !text.is_empty());
    output
}

fn render_change(
    text: &mut String,
    change: &SymbolChange,
    names: &Names,
    locations: &locations::HumanLocations,
    added: &Facts,
    removed: &Facts,
    parent: Option<(&Facts, &Facts)>,
) {
    let target_causes = effect_causes(change, Side::Target);
    let base_causes = effect_causes(change, Side::Base);
    let added_locations = category_locations(change.effects.as_ref().map_or(&[], |e| &e.added));
    let removed_locations = category_locations(change.effects.as_ref().map_or(&[], |e| &e.removed));
    let select = |facts: &Facts, parent: Option<&Facts>, side| {
        facts
            .labels
            .iter()
            .filter(|(key, _)| parent.is_none_or(|p| !p.covered.contains(*key)))
            .map(|(key, label)| {
                (
                    label.clone(),
                    effect_location(
                        if side == Side::Target {
                            &target_causes
                        } else {
                            &base_causes
                        },
                        key,
                        if side == Side::Target {
                            &added_locations
                        } else {
                            &removed_locations
                        },
                        locations,
                    ),
                )
            })
            .collect::<Vec<_>>()
    };
    let a = select(added, parent.map(|p| p.0), Side::Target);
    let r = select(removed, parent.map(|p| p.1), Side::Base);
    let all: BTreeSet<_> = a.iter().chain(&r).map(|(_, loc)| loc.as_str()).collect();
    let common = if all.len() == 1 {
        all.iter().next().copied().unwrap_or("").to_owned()
    } else {
        String::new()
    };
    let format = |items: Vec<(String, String)>, side: &str| {
        items
            .into_iter()
            .map(|(label, loc)| {
                if common.is_empty() && !loc.is_empty() {
                    format!("{label} ({side} {loc})")
                } else {
                    label
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let added = format(a, "target");
    let removed = format(r, "base");
    let mut details = String::new();
    if !added.is_empty() {
        details.push_str(&format!(" now may: {added}"));
    }
    if !removed.is_empty() {
        if !details.is_empty() {
            details.push(';');
        }
        details.push_str(&format!(" no longer may: {removed}"));
    }
    if names.direct(change)
        && let Some(effects) = &change.effects
    {
        for (effects, visible, verb) in [
            (&effects.added, &added, "now calls I/O function"),
            (&effects.removed, &removed, "no longer calls I/O function"),
        ] {
            if effects.iter().all(|e| e.starts_with("io-callee:")) && visible.is_empty() {
                let mut seen = HashSet::new();
                for callee in effects
                    .iter()
                    .filter_map(|e| e.strip_prefix("io-callee:"))
                    .filter(|c| seen.insert(names.source_key(c)))
                {
                    details.push_str(&format!("\n  {verb}: {}", names.get(callee)));
                }
            }
        }
    }
    if change.body_changed && names.source(change) {
        if details.is_empty() {
            details.push_str(" body changed");
        }
        details.push_str(&format!(
            "\n  Result change: {}",
            change.result_change.unwrap_or("not checked")
        ));
        if let Some(behavior) = &change.behavior
            && let Some(model) = &behavior.counterexample
        {
            details.push_str(&format!(
                "\n  Inputs: {:?}; counterexample: {model}",
                behavior.input_symbols
            ));
        }
    }
    if change.recursive && parent.is_none() {
        details.push_str("\n  recursive");
    }
    if change.matching == MatchKind::Renamed
        && let Some(Some(target)) = &change.renamed_to
    {
        details.push_str(&format!("\n  Renamed to: {}", names.get(target)));
    }
    match change.matching {
        _ if !names.source(change) => {}
        MatchKind::Ambiguous => details.push_str(" identity ambiguous"),
        MatchKind::Added => details.push_str("\n  declaration added"),
        MatchKind::Removed => details.push_str("\n  declaration removed"),
        MatchKind::SignatureChanged => details.push_str("\n  signature changed"),
        _ => {}
    }
    if let Some(contract) = &change.contract {
        if contract.change != ContractChange::Unchanged {
            let list = |c: &BTreeSet<String>| {
                if c.is_empty() {
                    "none".into()
                } else {
                    c.iter().cloned().collect::<Vec<_>>().join(", ")
                }
            };
            details.push_str(&format!(
                "\n  Contract {}: {} -> {}",
                contract.change,
                list(&contract.base),
                list(&contract.target)
            ));
        }
        if !contract.base_violations.is_empty() || !contract.target_violations.is_empty() {
            details.push_str(&format!(
                "\n  Contract violations: base {}; target {}",
                violation_list(&contract.base_violations),
                violation_list(&contract.target_violations)
            ));
        }
    }
    if change.public_api != PublicApiChange::Unchanged {
        details.push_str(&format!("\n  Public API: {}", change.public_api));
    }
    // Call edges and unchanged summaries remain available in --explain.
    if details.is_empty() && (parent.is_some() || change.forwarding) {
        return;
    }
    if details.is_empty() {
        details.push_str(" call targets or analysis changed (--explain for evidence)");
    }
    text.push_str(if parent.is_some() { "  " } else { "" });
    if names.coverage.contains_key(&change.symbol) {
        text.push_str("call analysis");
    } else {
        text.push_str(&names.get(&change.symbol));
    }
    let location = common;
    if !location.is_empty() {
        text.push_str(&format!(" ({location})"));
    }
    if parent.is_some() {
        text.push_str(&details.replace("\n", "\n  "));
    } else {
        text.push_str(&details);
    }
    text.push('\n');
}

fn effect_causes(change: &SymbolChange, side: Side) -> HashMap<&str, &Cause> {
    let mut index: HashMap<&str, &Cause> = HashMap::new();
    for cause in &change.cause {
        if cause.side != Some(side) || cause.location.is_none() {
            continue;
        }
        for effect in &cause.effect {
            let prior = index.entry(effect.as_str()).or_insert(cause);
            if prior.chain.len() != 1 && cause.chain.len() == 1 {
                *prior = cause;
            }
        }
    }
    index
}

fn category_locations(delta: &[String]) -> HashSet<String> {
    let mut operations: HashMap<&str, usize> = HashMap::new();
    for effect in delta {
        if let Some((category, _)) = effect
            .strip_prefix("io-operation:")
            .and_then(|s| s.split_once(':'))
        {
            *operations.entry(category).or_default() += 1;
        }
    }
    delta
        .iter()
        .filter(|e| {
            e.strip_prefix("may-io:")
                .is_some_and(|c| operations.get(c) == Some(&1))
        })
        .cloned()
        .collect()
}

fn effect_location(
    causes: &HashMap<&str, &Cause>,
    key: &str,
    eligible: &HashSet<String>,
    locations: &locations::HumanLocations,
) -> String {
    let category = if key == "console-output" {
        Some("may-io:console".to_owned())
    } else {
        key.strip_prefix("io-operation:")
            .and_then(|s| s.split_once(':'))
            .map(|(c, _)| format!("may-io:{c}"))
    };
    let cause = causes.get(key).or_else(|| {
        category.as_ref().and_then(|category| {
            eligible
                .contains(category)
                .then(|| causes.get(category.as_str()))
                .flatten()
        })
    });
    cause.map_or_else(String::new, |cause| {
        locations.format(
            cause.side,
            cause
                .location
                .as_ref()
                .map(|l| (l.path.as_str(), l.start, l.end)),
        )
    })
}

fn violation_list(effects: &[String]) -> String {
    let text = Facts::new(effects).remaining(None);
    if text.is_empty() { "none".into() } else { text }
}

fn policy_sources(policy: &str, symbols: &[String], names: &Names) -> BTreeSet<String> {
    let direct: HashSet<_> = symbols
        .iter()
        .filter(|s| {
            names
                .sources
                .get(*s)
                .is_none_or(|ids| ids.len() == 1 && &ids[0] == *s)
        })
        .collect();
    let mut result = BTreeSet::new();
    for symbol in symbols {
        if let Some(source) = names
            .policy_aliases
            .get(&(policy.to_owned(), symbol.clone()))
        {
            result.insert(source.clone());
        } else if let Some(sources) = names.sources.get(symbol) {
            let matched = sources.iter().any(|s| direct.contains(s));
            result.extend(
                sources
                    .iter()
                    .filter(|s| !matched || direct.contains(s))
                    .cloned(),
            );
        } else {
            result.insert(symbol.clone());
        }
    }
    result
}

pub(super) fn summary(
    text: &mut String,
    summary: &ReportSummary,
    names: &Names,
    display: &DisplayNames,
) {
    for (policy, symbols) in &summary.human_policy {
        if !symbols.is_empty() {
            let ids = policy_sources(policy, symbols, names);
            let mut labels: Vec<_> = ids.iter().map(|symbol| names.get(symbol)).collect();
            labels.sort();
            let count = labels.len();
            let noun = if count == 1 { "function" } else { "functions" };
            let labels = labels.into_iter().collect::<Vec<_>>().join(", ");
            text.push_str(&format!(
                "{} {noun} broke --fail-on {policy}: {labels}\n",
                count
            ));
            for symbol in ids {
                if names
                    .candidate_policies
                    .get(&symbol)
                    .is_some_and(|policies| policies.contains(*policy))
                {
                    text.push_str(&format!("  {}: Policy {policy} includes compiler candidate-set changes; this does not establish an effect change in this function.\n", names.get(&symbol)));
                }
            }
        }
    }
    for scope in &summary.unchecked {
        text.push_str(&format!("Not checked: {scope}\n"));
    }
    if let Some(assumptions) = &summary.assumptions {
        let count: usize = assumptions
            .base
            .values()
            .chain(assumptions.target.values())
            .map(BTreeMap::len)
            .sum();
        if count > 0 {
            text.push_str(&format!(
                "Assumptions: {count} (base + target; --explain for locations)\n"
            ));
        }
    }
    text.push_str(&format!(
        "Contract violations: {}; policy violations: {}\n",
        summary.contract_violations(),
        summary
            .policy_violations()
            .saturating_sub(summary.human_policy.values().map(Vec::len).sum::<usize>())
            + summary
                .human_policy
                .iter()
                .map(|(policy, symbols)| policy_sources(policy, symbols, names).len())
                .sum::<usize>()
    ));
    for reason in &summary.uncertainty {
        text.push_str(&format!(
            "Incomplete: {}\n",
            clean(&matching::human_name(reason, display))
        ));
    }
    text.push_str("Details: --explain; structured report: --format json.\n");
}

pub(super) fn render(report: &SemanticDiff) -> String {
    let mut names = Names::new(
        &report.changes,
        std::iter::empty(),
        &report.display_names,
        &report.summary.human_names,
    );
    names.resolve(&report.changes, &report.summary, &report.display_names);
    let mut text = format!("Semantic verification: {}\n", report.status);
    text.push_str(&changes(&report.changes, &names, &report.human_locations));
    summary(&mut text, &report.summary, &names, &report.display_names);
    text
}

#[cfg(test)]
#[path = "semantic_diff_text_tests.rs"]
mod tests;
