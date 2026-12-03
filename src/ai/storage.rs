use super::*;
use std::io::{Read, Write};

pub(super) fn compiler_stamp() -> String {
    static STAMP: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    STAMP.get_or_init(compute_compiler_stamp).clone()
}

fn compute_compiler_stamp() -> String {
    // Artifact identity, rather than the unchanged package version, is the
    // compatibility authority. Read in bounded chunks; never retain a binary.
    let digest = (|| -> Result<String> {
        let mut file = std::fs::File::open(std::env::current_exe()?)?;
        let mut hasher = Sha256::new();
        let mut buffer = [0; 65536];
        loop {
            let n = file.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            hasher.update(&buffer[..n]);
        }
        Ok(format!(
            "{}:{:x}",
            env!("CARGO_PKG_VERSION"),
            crate::hex::Hex(&hasher.finalize())
        ))
    })();
    // Failure cannot yield a portable compatibility promise.
    digest.unwrap_or_else(|_| format!("unavailable:{}", std::process::id()))
}

impl Snapshot {
    pub(super) fn digest(&self) -> Result<String> {
        // This revision-free tuple is the existing digest wire format. Keep its
        // order and tuple representation compatible with stored snapshots.
        hash_serialized(&(
            self.version,
            &self.compiler,
            &self.compatibility,
            &self.workspace,
            &self.sources,
            &self.functions,
            &self.semantic,
        ))
    }

    fn digest_sized(&self) -> Result<(String, u64)> {
        Ok((self.digest()?, serialized_size(self)?))
    }
    pub fn validate(&self) -> Result<()> {
        self.validate_with_limit(None)
    }

    fn validate_with_limit(&self, limit: Option<u64>) -> Result<()> {
        ensure!(self.version == 1, "unsupported snapshot version");
        ensure!(
            self.compiler == compiler_stamp(),
            "incompatible compiler snapshot"
        );
        let (digest, bytes) = self.digest_sized()?;
        ensure!(
            limit.is_none_or(|limit| bytes <= limit),
            "expanded snapshot exceeds 64 MiB limit"
        );
        ensure!(self.revision == digest, "corrupt snapshot digest");
        let mut module_paths = std::collections::HashSet::new();
        for module in &self.semantic.modules {
            ensure!(
                self.sources.contains_key(&module.path) && module_paths.insert(&module.path),
                "invalid package module source"
            );
            ensure!(
                module
                    .dependencies
                    .iter()
                    .all(|&i| i < self.semantic.modules.len()),
                "invalid package module edge"
            );
        }
        let mut ids = std::collections::HashSet::new();
        for f in &self.functions {
            ensure!(ids.insert(&f.id), "duplicate FunctionId");
            ensure!(
                f.runtime_effects & !RuntimeEffects::ALL.bits() == 0,
                "invalid effects"
            );
            for span in &f.locations {
                ensure!(
                    span.start <= span.end && self.sources.contains_key(&span.path),
                    "invalid location"
                );
            }
        }
        for f in &self.functions {
            for target in &f.callees {
                ensure!(ids.contains(target), "dangling call edge");
            }
        }
        let instances = &self.semantic.instances;
        ensure!(
            instances.callees.len() == instances.owners.len()
                && instances
                    .owners
                    .iter()
                    .flatten()
                    .all(|&owner| (owner as usize) < self.functions.len())
                && instances
                    .callees
                    .iter()
                    .flatten()
                    .all(|&target| (target as usize) < instances.owners.len()),
            "invalid instance graph"
        );
        let mut bridges = std::collections::HashSet::new();
        for bridge in &self.semantic.interop.bridges {
            ensure!(
                ids.contains(&bridge.function) && bridges.insert(&bridge.function),
                "invalid bridge function"
            );
            for span in &bridge.declaration {
                ensure!(
                    span.start <= span.end && self.sources.contains_key(&span.path),
                    "invalid bridge declaration location"
                );
            }
        }
        let mut symbol_ids = std::collections::HashSet::new();
        for symbol in &self.semantic.symbols {
            ensure!(symbol_ids.insert(&symbol.id), "duplicate symbol identity");
            if let Some(l) = &symbol.location {
                ensure!(
                    l.start < l.end && self.sources.contains_key(&l.path),
                    "invalid symbol location"
                );
            }
        }
        for reference in &self.semantic.references {
            let l = &reference.location;
            ensure!(
                symbol_ids.contains(&reference.target),
                "dangling symbol reference"
            );
            ensure!(
                l.start < l.end && self.sources.contains_key(&l.path),
                "invalid reference location"
            );
        }
        for flow in &self.semantic.flows {
            ensure!(
                ids.contains(&flow.function) && flow.entry < flow.nodes.len(),
                "invalid semantic flow"
            );
            for node in &flow.nodes {
                ensure!(
                    node.location.start <= node.location.end
                        && self.sources.contains_key(&node.location.path),
                    "invalid flow location"
                );
                ensure!(
                    node.successors.iter().all(|&i| i < flow.nodes.len()),
                    "invalid flow edge"
                );
            }
        }
        for e in &self.semantic.expressions {
            ensure!(
                ids.contains(&e.function) && e.target.as_ref().is_none_or(|t| ids.contains(t)),
                "invalid semantic identity"
            );
            ensure!(
                e.location.start <= e.location.end && self.sources.contains_key(&e.location.path),
                "invalid expression location"
            );
            ensure!(
                self.semantic
                    .flows
                    .get(e.flow)
                    .is_some_and(|f| f.function == e.function
                        && e.node < f.nodes.len()
                        && !e.occurrences.is_empty()
                        && e.occurrences.iter().all(|&n| n < f.nodes.len())),
                "invalid expression flow"
            );
        }
        for (owner, calls) in &self.semantic.unresolved_calls {
            ensure!(ids.contains(owner), "invalid unresolved-call owner");
            for call in calls {
                ensure!(
                    call.location.start <= call.location.end
                        && self.sources.contains_key(&call.location.path),
                    "invalid unresolved-call location"
                );
                ensure!(
                    call.target.as_ref().is_none_or(|target| !target.is_empty()),
                    "invalid unresolved-call target"
                );
                ensure!(
                    valid_task_site(call.task_site.as_ref(), &call.location),
                    "invalid unresolved-call task location"
                );
            }
        }
        ensure!(
            self.semantic
                .async_functions
                .iter()
                .all(|id| ids.contains(id)),
            "invalid async-function identity"
        );
        for (owner, sites) in &self.semantic.effect_calls {
            ensure!(ids.contains(owner), "invalid effect-call owner");
            for site in sites {
                ensure!(ids.contains(&site.target), "invalid effect-call target");
                ensure!(
                    site.location.start <= site.location.end
                        && self.sources.contains_key(&site.location.path),
                    "invalid effect-call location"
                );
                ensure!(
                    valid_task_site(site.task_site.as_ref(), &site.location),
                    "invalid effect-call task location"
                );
            }
        }
        ensure!(
            self.semantic.witnesses.keys().all(|id| ids.contains(id)),
            "invalid witness identity"
        );
        Ok(())
    }
}

fn valid_task_site(task_site: Option<&Location>, call: &Location) -> bool {
    task_site.is_none_or(|task| {
        task.path == call.path && task.start <= call.start && call.end <= task.end
    })
}

/// Marker for files whose workspace-rooted paths start with [`PLACEHOLDER`].
const PATH_ENCODING: &str = "workspace-placeholder-v1";
const PLACEHOLDER: &str = "${workspace}";

/// Rewrite every string value and object key, iteratively.
fn rewrite_strings(value: &mut serde_json::Value, f: &dyn Fn(&str) -> Option<String>) {
    use serde_json::Value;
    let mut pending = vec![value];
    while let Some(value) = pending.pop() {
        match value {
            Value::String(text) => {
                if let Some(new) = f(text) {
                    *text = new;
                }
            }
            Value::Array(items) => pending.extend(items.iter_mut()),
            Value::Object(map) => {
                if map.keys().any(|k| f(k).is_some()) {
                    let old = std::mem::take(map);
                    for (key, item) in old {
                        map.insert(f(&key).unwrap_or(key), item);
                    }
                }
                pending.extend(map.values_mut());
            }
            _ => {}
        }
    }
}

/// Write the workspace path once: a path string that starts with it (locations,
/// source keys, module paths, the root package source) is stored as
/// `${workspace}/rest`. Opaque identities that embed a path are left intact so
/// IDs copied from the file still match query results. [`expand_output_paths`]
/// restores the exact in-memory snapshot, so the revision digest is unaffected.
/// Falls back to the plain form if any string already starts with the marker.
#[cfg(test)]
fn compact_paths(snapshot: &Snapshot) -> Result<serde_json::Value> {
    Ok(compact_output_paths(
        serde_json::to_value(snapshot)?,
        &snapshot.workspace,
    ))
}

/// Compact serialized analysis output without changing opaque IDs. The envelope
/// records the workspace once; `expand_output_paths` restores original paths.
pub fn compact_output_paths(mut value: serde_json::Value, workspace: &str) -> serde_json::Value {
    if !value.is_object() {
        return value;
    }
    let rooted = |text: &str| {
        text.strip_prefix(workspace)
            .filter(|rest| rest.is_empty() || rest.starts_with(['/', '\\']))
            .map(|rest| format!("{PLACEHOLDER}{rest}"))
    };
    let mut ambiguous = workspace.is_empty();
    let mut pending = vec![&value];
    while let Some(item) = pending.pop().filter(|_| !ambiguous) {
        match item {
            serde_json::Value::String(text) => ambiguous = text.starts_with(PLACEHOLDER),
            serde_json::Value::Array(items) => pending.extend(items),
            serde_json::Value::Object(map) => {
                ambiguous = map.keys().any(|k| k.starts_with(PLACEHOLDER));
                pending.extend(map.values());
            }
            _ => {}
        }
    }
    if ambiguous {
        return value;
    }
    rewrite_strings(&mut value, &rooted);
    let map = value.as_object_mut().unwrap();
    map.insert("workspace".into(), workspace.into());
    map.insert("path_encoding".into(), PATH_ENCODING.into());
    value
}

/// Restore absolute paths in a compact analysis response in place: expands
/// `${workspace}` path prefixes and drops the encoding marker. Files without the
/// marker are left unchanged.
pub fn expand_output_paths(value: &mut serde_json::Value) -> Result<()> {
    let Some(map) = value.as_object_mut() else {
        return Ok(());
    };
    let Some(encoding) = map.remove("path_encoding") else {
        return Ok(());
    };
    ensure!(
        encoding == PATH_ENCODING,
        "unsupported analysis path encoding"
    );
    let workspace = map
        .get("workspace")
        .and_then(|w| w.as_str())
        .context("analysis workspace")?
        .to_owned();
    rewrite_strings(value, &|text| {
        text.strip_prefix(PLACEHOLDER)
            .map(|rest| format!("{workspace}{rest}"))
    });
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct FunctionChange {
    pub before: Option<String>,
    pub after: Option<String>,
    pub kind: String,
    pub added_effects: u8,
    pub removed_effects: u8,
    pub added_callees: Vec<String>,
    pub removed_callees: Vec<String>,
}
#[derive(Debug, Serialize)]
pub struct Difference {
    pub before_revision: String,
    pub after_revision: String,
    pub changes: Vec<FunctionChange>,
    pub before_impact: Option<Impact>,
    pub after_impact: Option<Impact>,
}

impl Snapshot {
    pub fn compare(&self, after: &Self, limits: Limits) -> Result<Difference> {
        self.validate()?;
        after.validate()?;
        ensure!(
            self.workspace == after.workspace && self.compatibility == after.compatibility,
            "incompatible workspace/configuration/dependencies"
        );
        let before: HashMap<_, _> = self.functions.iter().map(|f| (&f.id, f)).collect();
        let next: HashMap<_, _> = after.functions.iter().map(|f| (&f.id, f)).collect();
        let mut changes = Vec::new();
        let mut old_seeds = Vec::new();
        let mut new_seeds = Vec::new();
        // Unique body matches report renames; ambiguous equal bodies remain
        // explicit additions/deletions instead of guessing correspondence.
        let mut removed = HashMap::<(&str, &str), Vec<&Function>>::new();
        let mut added = HashMap::<(&str, &str), Vec<&Function>>::new();
        for f in &self.functions {
            if !next.contains_key(&f.id) && !f.synthetic {
                removed
                    .entry((&f.module, &f.body_fingerprint))
                    .or_default()
                    .push(f);
            }
        }
        for f in &after.functions {
            if !before.contains_key(&f.id) && !f.synthetic {
                added
                    .entry((&f.module, &f.body_fingerprint))
                    .or_default()
                    .push(f);
            }
        }
        let mut renames = HashMap::new();
        let mut matched = std::collections::HashSet::new();
        for (key, old) in removed {
            if old.len() == 1
                && let Some(new) = added.get(&key)
                && new.len() == 1
            {
                renames.insert(&old[0].id, new[0]);
                matched.insert(&new[0].id);
            }
        }
        for old in &self.functions {
            let new = next
                .get(&old.id)
                .copied()
                .or_else(|| renames.get(&old.id).copied());
            if let Some(new) = new {
                if old.id == new.id
                    && old.fingerprint == new.fingerprint
                    && old.callees == new.callees
                    && old.runtime_effects == new.runtime_effects
                    && old.unknown == new.unknown
                    && old.unresolved == new.unresolved
                {
                    continue;
                }
                changes.push(change(
                    Some(old),
                    Some(new),
                    if old.id == new.id {
                        "modified"
                    } else {
                        "renamed"
                    },
                ));
                new_seeds.push(new.id.clone());
            } else {
                changes.push(change(Some(old), None, "deleted"));
            }
            old_seeds.push(old.id.clone());
        }
        for new in &after.functions {
            if !before.contains_key(&new.id) && !matched.contains(&new.id) {
                changes.push(change(None, Some(new), "added"));
                new_seeds.push(new.id.clone());
            }
        }
        changes.sort_by(|a, b| (&a.before, &a.after).cmp(&(&b.before, &b.after)));
        Ok(Difference {
            before_revision: self.revision.clone(),
            after_revision: after.revision.clone(),
            changes,
            before_impact: if old_seeds.is_empty() {
                None
            } else {
                Some(self.impact(&old_seeds, Direction::Callers, limits, None)?)
            },
            after_impact: if new_seeds.is_empty() {
                None
            } else {
                Some(after.impact(&new_seeds, Direction::Callers, limits, None)?)
            },
        })
    }
}
fn change(old: Option<&Function>, new: Option<&Function>, kind: &str) -> FunctionChange {
    let old_bits = old.map_or(0, |f| f.runtime_effects);
    let new_bits = new.map_or(0, |f| f.runtime_effects);
    let old_edges: BTreeSet<_> = old.into_iter().flat_map(|f| f.callees.iter()).collect();
    let new_edges: BTreeSet<_> = new.into_iter().flat_map(|f| f.callees.iter()).collect();
    FunctionChange {
        before: old.map(|f| f.id.clone()),
        after: new.map(|f| f.id.clone()),
        kind: kind.into(),
        added_effects: new_bits & !old_bits,
        removed_effects: old_bits & !new_bits,
        added_callees: new_edges
            .difference(&old_edges)
            .map(|s| (*s).clone())
            .collect(),
        removed_callees: old_edges
            .difference(&new_edges)
            .map(|s| (*s).clone())
            .collect(),
    }
}

/// Count the actual Serde wire schema without retaining serialized bytes.
#[derive(Default)]
struct CountingWriter(u64);

impl Write for CountingWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| std::io::Error::other("serialized size overflow"))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn serialized_size(value: &impl Serialize) -> Result<u64> {
    let mut writer = CountingWriter::default();
    serde_json::to_writer(&mut writer, value)?;
    Ok(writer.0)
}

pub(crate) fn check_size(snapshot: &Snapshot) -> Result<()> {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            if self.0 > 64 * 1024 * 1024 {
                return Err(std::io::Error::other("analysis state exceeds 64 MiB"));
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(&mut Counter(0), snapshot)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_validates_resolved_and_unresolved_spawn_boundaries() {
        let mut s = snapshot("/w", "/");
        s.compiler = compiler_stamp();
        let location = Location {
            display: None,
            path: "/w/src/main.wi".into(),
            start: 6,
            end: 20,
        };
        let task = Location {
            start: 0,
            ..location.clone()
        };
        s.functions.push(
            serde_json::from_value(serde_json::json!({
                "id":"f", "module":"m", "name":"f", "locations":[location],
                "synthetic":false, "fingerprint":"", "body_fingerprint":"",
                "callees":[], "runtime_effects":0, "unknown":false, "unresolved":[]
            }))
            .unwrap(),
        );
        s.semantic.effect_calls.insert(
            "f".into(),
            vec![semantic::EffectCall {
                target: "f".into(),
                indirect: None,
                fallback: vec![],
                location: location.clone(),
                task_site: Some(task.clone()),
            }],
        );
        s.semantic.unresolved_calls.insert(
            "f".into(),
            vec![semantic::UnresolvedCall {
                operation: "missing".into(),
                target: Some("missing".into()),
                location: location.clone(),
                task_site: Some(task.clone()),
            }],
        );
        s.revision = s.digest().unwrap();
        s.validate().unwrap();
        for invalid in [
            Location {
                path: "/elsewhere/y.wi".into(),
                ..task.clone()
            },
            Location {
                start: 7,
                ..task.clone()
            },
            Location {
                end: 19,
                ..task.clone()
            },
        ] {
            for unresolved in [false, true] {
                let mut changed = s.clone();
                if unresolved {
                    changed.semantic.unresolved_calls.get_mut("f").unwrap()[0].task_site =
                        Some(invalid.clone());
                } else {
                    changed.semantic.effect_calls.get_mut("f").unwrap()[0].task_site =
                        Some(invalid.clone());
                }
                changed.revision = changed.digest().unwrap();
                assert!(
                    changed
                        .validate()
                        .unwrap_err()
                        .to_string()
                        .contains("task location")
                );
            }
        }
    }

    #[test]
    fn output_path_rewrite_visits_each_repeated_location_once() {
        use serde_json::json;
        for n in [16, 32, 64, 128] {
            let mut value = json!(vec![json!({"path":"/w/main.wi"}); n]);
            let calls = std::cell::Cell::new(0);
            rewrite_strings(&mut value, &|text| {
                calls.set(calls.get() + 1);
                text.strip_prefix("/w/")
                    .map(|rest| format!("${{workspace}}/{rest}"))
            });
            // One key and one path per location, even for repeated locations.
            assert_eq!(calls.get(), 2 * n);
            assert!(
                value
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|item| { item["path"] == "${workspace}/main.wi" })
            );
        }
    }

    #[test]
    fn snapshot_structural_size_and_legacy_digest() {
        for n in [0, 1, 16, 32, 64, 128] {
            let mut s = snapshot("/日本語/\"quoted\"", "/");
            s.sources.clear();
            s.semantic = SemanticFacts::default();
            for i in 0..n {
                s.sources.insert(format!("/日本語/{i}\n\\"), "é".repeat(i));
            }
            for revision in ["", "r", "日本語\n\"\\"] {
                s.revision = revision.into();
                let legacy = serde_json::to_vec(&(
                    s.version,
                    &s.compiler,
                    &s.compatibility,
                    &s.workspace,
                    &s.sources,
                    &s.functions,
                    &s.semantic,
                ))
                .unwrap();
                let (digest, count) = s.digest_sized().unwrap();
                assert_eq!(digest, hash(&legacy));
                assert_eq!(count, serde_json::to_vec(&s).unwrap().len() as u64);
            }
        }
        let mut options = snapshot("/w", "/");
        for present in [false, true] {
            let symbol = &mut options.semantic.symbols[0];
            symbol.source_name = present.then(|| "日本語".into());
            symbol.ty = present.then_some(crate::parser::ast::Type::I64);
            if !present {
                symbol.location = None;
            }
            assert_eq!(
                options.digest_sized().unwrap().1,
                serde_json::to_vec(&options).unwrap().len() as u64
            );
        }
        // Deterministic byte counts for increasing repeated payloads.
        let mut scaled = snapshot("/w", "/");
        scaled.sources.clear();
        scaled.sources.insert("payload".into(), String::new());
        let base = serialized_size(&scaled).unwrap();
        for n in [16, 32, 64, 128] {
            scaled.sources.insert("payload".into(), "x".repeat(n));
            assert_eq!(serialized_size(&scaled).unwrap(), base + n as u64);
        }
        // A newly added serialized field is counted without editing the writer.
        #[derive(Serialize)]
        struct Extended<'a> {
            #[serde(flatten)]
            snapshot: &'a Snapshot,
            added: Option<&'a str>,
        }
        let s = snapshot("/w", "/");
        for added in [None, Some(""), Some("日本語\n\"")] {
            let extended = Extended {
                snapshot: &s,
                added,
            };
            assert_eq!(
                serialized_size(&extended).unwrap(),
                serde_json::to_vec(&extended).unwrap().len() as u64
            );
        }
    }

    #[test]
    fn snapshot_exact_64_mib_boundary_and_stored_compatibility() {
        let mut s = snapshot("/w", "/");
        s.compiler = compiler_stamp();
        s.sources.clear();
        s.semantic = SemanticFacts::default();
        s.sources.insert("payload".into(), String::new());
        s.revision = s.digest().unwrap();
        let overhead = serialized_size(&s).unwrap() as usize;
        s.sources
            .insert("payload".into(), "x".repeat(64 * 1024 * 1024 - overhead));
        s.revision = s.digest().unwrap();
        assert_eq!(serialized_size(&s).unwrap(), 64 * 1024 * 1024);
        assert!(check_size(&s).is_ok());
        assert!(s.validate_with_limit(Some(64 * 1024 * 1024)).is_ok());
        s.sources.get_mut("payload").unwrap().push('x');
        s.revision = s.digest().unwrap();
        assert!(check_size(&s).is_err());
        assert!(s.validate_with_limit(Some(64 * 1024 * 1024)).is_err());
        // Reconstruct the old digest algorithm, then deserialize its stored JSON.
        let mut old = snapshot("/w", "/");
        old.compiler = compiler_stamp();
        old.revision = hash(
            serde_json::to_vec(&(
                old.version,
                &old.compiler,
                &old.compatibility,
                &old.workspace,
                &old.sources,
                &old.functions,
                &old.semantic,
            ))
            .unwrap(),
        );
        let restored: Snapshot =
            serde_json::from_slice(&serde_json::to_vec(&old).unwrap()).unwrap();
        assert!(restored.validate().is_ok());
    }

    #[test]
    fn instance_graph_indices_are_validated() {
        let base = || {
            let mut s = snapshot("/w", "/");
            s.compiler = compiler_stamp();
            s.functions = vec![Function {
                synthetic_kind: crate::qualified_name::SyntheticKind::Source,
                identity: None,
                source_name: None,
                body_id: None,
                body_location: None,
                rename_calls: vec![],
                rename_imports: vec![],
                id: "f".into(),
                module: "/w/src/main.wi".into(),
                name: "f".into(),
                locations: vec![],
                synthetic: false,
                fingerprint: String::new(),
                body_fingerprint: String::new(),
                callees: vec![],
                runtime_effects: 0,
                unknown: false,
                unresolved: vec![],
            }];
            s
        };
        type Case = (Vec<Option<u32>>, Vec<Vec<u32>>, bool);
        let cases: [Case; 5] = [
            (vec![Some(0), None], vec![vec![1], vec![]], true),
            (vec![], vec![], true),
            (vec![Some(1)], vec![vec![]], false),
            (vec![Some(0)], vec![vec![1]], false),
            (vec![Some(0)], vec![], false),
        ];
        for (owners, callees, valid) in cases {
            let mut s = base();
            s.semantic.instances = graph::Instances { owners, callees };
            s.revision = s.digest().unwrap();
            assert_eq!(s.validate().is_ok(), valid, "{:?}", s.semantic.instances);
        }
    }

    fn snapshot(workspace: &str, sep: &str) -> Snapshot {
        let file = format!("{workspace}{sep}src{sep}main.wi");
        let mut semantic = SemanticFacts::default();
        let id = serde_json::to_string(&[&file, "Box"]).unwrap();
        semantic.symbols.push(symbols::Symbol {
            origin: Default::default(),
            source_name: None,
            details: Default::default(),
            identity: None,
            id: format!("symbol:{id}"),
            name: "Box".into(),
            kind: "class".into(),
            location: Some(Location {
                display: None,
                path: file.clone(),
                start: 0,
                end: 3,
            }),
            ty: None,
        });
        Snapshot {
            edit_context: None,
            version: 1,
            compiler: "test".into(),
            compatibility: "c".into(),
            workspace: workspace.into(),
            revision: "r".into(),
            sources: BTreeMap::from([
                (file, "h".into()),
                (format!("{workspace}-other{sep}x.wi"), "h".into()),
                ("/elsewhere/y.wi".into(), "h".into()),
            ]),
            functions: vec![],
            semantic,
        }
    }

    fn roundtrip(snapshot: &Snapshot) -> serde_json::Value {
        let mut compact = compact_paths(snapshot).unwrap();
        let written = compact.clone();
        expand_output_paths(&mut compact).unwrap();
        assert_eq!(compact, serde_json::to_value(snapshot).unwrap());
        written
    }

    #[test]
    fn workspace_paths_are_written_once_and_restored_exactly() {
        // Unix and Windows spellings round-trip exactly.
        for (workspace, sep) in [("/home/u/app", "/"), (r"C:\Users\u\app", r"\")] {
            let s = snapshot(workspace, sep);
            assert_eq!(
                s.digest_sized().unwrap().1 as usize,
                serde_json::to_vec(&s).unwrap().len()
            );
            let written = roundtrip(&s);
            let text = written.to_string();
            assert_eq!(written["workspace"], workspace);
            assert_eq!(written["path_encoding"], PATH_ENCODING);
            let symbol = &written["semantic"]["symbols"][0];
            // Locations and source keys are rewritten...
            assert_eq!(
                symbol["location"]["path"],
                format!("{PLACEHOLDER}{sep}src{sep}main.wi")
            );
            assert!(
                written["sources"]
                    .as_object()
                    .unwrap()
                    .contains_key(&format!("{PLACEHOLDER}{sep}src{sep}main.wi"))
            );
            // ...but a sibling directory sharing the prefix, external paths
            // and opaque IDs are not.
            assert!(text.contains("-other"));
            assert!(!text.contains(&format!("{PLACEHOLDER}-other")));
            assert!(text.contains("/elsewhere/y.wi"));
            assert_eq!(symbol["id"], s.semantic.symbols[0].id.as_str());
        }
        // A string that already starts with the marker disables compaction.
        let mut s = snapshot("/w", "/");
        s.semantic.symbols[0].name = format!("{PLACEHOLDER}/x");
        let written = compact_paths(&s).unwrap();
        assert!(written.get("path_encoding").is_none());
        assert_eq!(written, serde_json::to_value(&s).unwrap());
        // Files written before the encoding load unchanged.
        let mut plain = serde_json::to_value(snapshot("/w", "/")).unwrap();
        let before = plain.clone();
        expand_output_paths(&mut plain).unwrap();
        assert_eq!(plain, before);
        // Unknown encodings are rejected rather than misread.
        let mut unknown = before.clone();
        unknown["path_encoding"] = "future".into();
        assert!(expand_output_paths(&mut unknown).is_err());
        let mut escaped = snapshot("/日本語/\"quoted\"", "/");
        escaped.revision = "\"\\\n日本語".into();
        assert_eq!(
            escaped.digest_sized().unwrap().1 as usize,
            serde_json::to_vec(&escaped).unwrap().len()
        );
        let mut bounded = snapshot("/w", "/");
        bounded.compiler = compiler_stamp();
        bounded.revision = bounded.digest().unwrap();
        let bytes = bounded.digest_sized().unwrap().1;
        assert!(bounded.validate_with_limit(Some(bytes)).is_ok());
        assert!(bounded.validate_with_limit(Some(bytes - 1)).is_err());
    }
}
