//! Whole-provider graph analysis, including nodes absent from root containment.
//! Each containment, inheritance and import edge is processed a bounded number
//! of times. Namespace chains use a reverse worklist, so cycles never recurse.
use super::*;

pub(super) struct Graph {
    pub containment: HashMap<u64, Vec<u64>>,
    pub exports: HashMap<u64, (u64, bool)>,
    pub targets: HashSet<u64>,
    pub visibility: HashMap<u64, Visibility>,
    pub namespaces: HashMap<u64, Namespace>,
    pub positions: HashMap<u64, usize>,
    pub anonymous: HashSet<u64>,
    pub safe_globs: HashSet<u64>,
    pub visits: usize,
}
fn namespace(kind: &str, value: Option<&Value>) -> Namespace {
    match kind {
        "module" | "enum" | "union" | "trait" | "trait_alias" | "type_alias" | "primitive"
        | "assoc_type" | "extern_crate" | "extern_type" => Namespace::Type,
        "function" | "constant" | "static" | "assoc_const" => Namespace::Value,
        "macro" | "proc_macro" => Namespace::Macro,
        "struct" | "variant" => match value.map(|v| &v["kind"]) {
            Some(Value::String(shape)) if matches!(shape.as_str(), "unit" | "plain") => {
                Namespace::TypeAndValue
            }
            Some(shape) if shape.get("tuple").is_some() => Namespace::TypeAndValue,
            Some(shape) if shape.get("plain").is_some() || shape.get("struct").is_some() => {
                Namespace::Type
            }
            _ => Namespace::Unknown,
        },
        _ => Namespace::Unknown,
    }
}
impl Graph {
    #[allow(
        clippy::too_many_lines,
        reason = "Shared linear graph indexes and two independent worklists"
    )]
    pub fn new(provider: &Provider) -> Result<Self> {
        let mut result = Self {
            containment: HashMap::new(),
            exports: HashMap::new(),
            targets: HashSet::new(),
            visibility: HashMap::new(),
            namespaces: HashMap::new(),
            positions: HashMap::new(),
            anonymous: HashSet::new(),
            safe_globs: HashSet::new(),
            visits: 0,
        };
        let mut parents: HashMap<u64, Vec<u64>> = HashMap::new();
        let mut importers: HashMap<u64, Vec<u64>> = HashMap::new();
        let mut kinds = HashMap::new();
        for (&id, item) in &provider.index {
            let (kind, value) = body(item)?;
            kinds.insert(id, kind);
            let children = children(item)?;
            for (position, &child) in children.iter().enumerate() {
                result.positions.insert(child, position);
                if !provider.index.contains_key(&child) {
                    return Err(invalid());
                }
                parents.entry(child).or_default().push(id);
                result.visits += 1;
            }
            if matches!(
                kind,
                "module" | "enum" | "trait" | "struct" | "union" | "variant"
            ) {
                result.containment.insert(id, children);
            }
            if kind == "use"
                && let Some(target) = value.get("id").ok_or_else(invalid)?.as_u64()
            {
                result
                    .exports
                    .insert(id, (target, boolean(&value["is_glob"])?));
                result.targets.insert(target);
                importers.entry(target).or_default().push(id);
            }
            if kind == "use" && text(&value["name"])? == "_" {
                result.anonymous.insert(id);
            }
            result.namespaces.insert(id, namespace(kind, Some(value)));
            result.visibility.insert(id, visibility(&item.visibility)?);
            result.visits += 1;
        }
        // External path summaries can prove a namespace without inventing
        // constructor facts that require the absent item's detailed shape.
        for (&id, path) in &provider.paths {
            result.visits += 1;
            result
                .namespaces
                .entry(id)
                .or_insert_with(|| namespace(&path.kind, None));
        }
        let mut queue: VecDeque<_> = result
            .namespaces
            .iter()
            .filter_map(|(&id, &ns)| (ns != Namespace::Unknown).then_some(id))
            .collect();
        while let Some(target) = queue.pop_front() {
            result.visits += 1;
            if let Some(users) = importers.get(&target) {
                for &id in users {
                    if result.namespaces[&id] == Namespace::Unknown {
                        result.namespaces.insert(id, result.namespaces[&target]);
                        queue.push_back(id);
                    }
                    result.visits += 1;
                }
            }
        }
        let mut inherited: HashMap<u64, Vec<u64>> = HashMap::new();
        for (&id, item) in &provider.index {
            if item.visibility.as_str() != Some("default") {
                continue;
            }
            let Some(owners) = parents.get(&id) else {
                continue;
            };
            // A default member with ambiguous ownership stays unknown.
            let [owner] = owners.as_slice() else {
                continue;
            };
            match kinds.get(owner).copied() {
                Some("enum" | "variant" | "trait") => {
                    inherited.entry(*owner).or_default().push(id);
                }
                Some("module" | "struct" | "union") => {
                    result.visibility.insert(id, Visibility::Private);
                }
                _ => {}
            }
        }
        let mut queue: VecDeque<_> = result
            .visibility
            .iter()
            .filter_map(|(&id, v)| (*v != Visibility::Unknown).then_some(id))
            .collect();
        while let Some(parent) = queue.pop_front() {
            result.visits += 1;
            if let Some(children) = inherited.get(&parent) {
                for &id in children {
                    if result.visibility[&id] == Visibility::Unknown {
                        result
                            .visibility
                            .insert(id, result.visibility[&parent].clone());
                        queue.push_back(id);
                    }
                    result.visits += 1;
                }
            }
        }
        result.prove_globs(provider)?;
        Ok(result)
    }
}

impl Graph {
    /// Rustdoc may omit ambiguous candidates. Only prove glob reachability for
    /// one distinct source without a competing explicit name. Nested glob names
    /// are opaque here: mixed nested scopes stay unknown rather than flattening
    /// exported-name sets (which can multiply work across fan-out and cycles).
    fn prove_globs(&mut self, provider: &Provider) -> Result<()> {
        let mut names = HashMap::new();
        let mut targets = HashMap::new();
        for (&scope, children) in &self.containment {
            let mut bindings = HashSet::new();
            let mut globs = HashSet::new();
            for &child in children {
                self.visits += 1;
                if let Some(&(target, true)) = self.exports.get(&child) {
                    globs.insert(target);
                } else if !self.anonymous.contains(&child) {
                    let item = &provider.index[&child];
                    let (kind, value) = body(item)?;
                    if kind == "use" {
                        bindings.insert(text(&value["name"])?);
                    } else if let Some(name) = item.name.as_deref() {
                        bindings.insert(name);
                    }
                }
            }
            names.insert(scope, bindings);
            targets.insert(scope, globs);
        }
        // Pure single-glob forwarding scopes share the terminal name set.
        // Resolve them once through reverse edges, without copying names along
        // a deep chain. Cycles and mixed/competing surfaces stay opaque.
        let mut surfaces = HashMap::new();
        let mut forwarders: HashMap<u64, Vec<u64>> = HashMap::new();
        let mut queue = VecDeque::new();
        for (&scope, globs) in &targets {
            if globs.is_empty() {
                surfaces.insert(scope, scope);
                queue.push_back(scope);
            } else if globs.len() == 1 && names[&scope].is_empty() {
                let target = *globs.iter().next().ok_or_else(invalid)?;
                forwarders.entry(target).or_default().push(scope);
            }
        }
        while let Some(target) = queue.pop_front() {
            self.visits += 1;
            if let Some(scopes) = forwarders.get(&target) {
                for &scope in scopes {
                    surfaces.insert(scope, surfaces[&target]);
                    queue.push_back(scope);
                    self.visits += 1;
                }
            }
        }
        for (&scope, children) in &self.containment {
            let globs = &targets[&scope];
            if globs.len() != 1 {
                continue;
            }
            let target = *globs.iter().next().ok_or_else(invalid)?;
            if !self.containment.contains_key(&target) {
                continue;
            }
            let bindings = &names[&scope];
            self.visits += bindings.len();
            let safe = bindings.is_empty()
                || surfaces
                    .get(&target)
                    .is_some_and(|surface| bindings.is_disjoint(&names[surface]));
            if safe {
                for &child in children {
                    self.visits += 1;
                    if self.exports.get(&child).is_some_and(|(_, glob)| *glob) {
                        self.safe_globs.insert(child);
                    }
                }
            }
        }
        Ok(())
    }
}
