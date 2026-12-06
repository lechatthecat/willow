//! Refresh-boundary I/O. Query evaluation consumes these immutable captures.
use super::{
    inputs::CompilerInputs,
    tracked::{InputNode, QueryValue, ResultFingerprint},
};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

// This is a scoped candidate-filesystem transaction, shared by source reads,
// module discovery and package resolution invoked through public compiler entry
// points. It deliberately covers the entire synchronous verification call, not
// a particular query table. SourceOverlay is thread-bound and restores the prior
// transaction on every exit; independent threads keep independent file views.
thread_local! {
    static SOURCE_OVERLAY: std::cell::RefCell<OverlayInputs> = const { std::cell::RefCell::new(OverlayInputs { sources: std::collections::BTreeMap::new(), inventory: None }) };
}

#[derive(Default)]
struct OverlayInputs {
    sources: std::collections::BTreeMap<PathBuf, String>,
    inventory: Option<OverlayInventory>,
}
pub(crate) struct OverlayInventory {
    pub root: PathBuf,
    pub files: std::collections::HashSet<PathBuf>,
    pub modules: std::collections::BTreeMap<String, PathBuf>,
}
pub(crate) fn source_is_visible(path: &Path) -> bool {
    SOURCE_OVERLAY.with(|current| {
        current.borrow().inventory.as_ref().is_none_or(|inventory| {
            !path.starts_with(&inventory.root) || inventory.files.contains(path)
        })
    })
}
pub(crate) fn overlay_modules() -> Option<std::collections::BTreeMap<String, PathBuf>> {
    SOURCE_OVERLAY.with(|current| {
        current
            .borrow()
            .inventory
            .as_ref()
            .map(|inventory| inventory.modules.clone())
    })
}

/// Candidate source bytes retain their original compiler input identities.
/// The guard is intentionally thread-bound and restores a surrounding session.
pub(crate) struct SourceOverlay {
    previous: OverlayInputs,
    _thread_bound: std::marker::PhantomData<std::rc::Rc<()>>,
}
impl SourceOverlay {
    #[cfg(test)]
    pub(crate) fn enter(sources: std::collections::BTreeMap<PathBuf, String>) -> Self {
        Self::with_inventory(sources, None)
    }
    pub(crate) fn with_inventory(
        sources: std::collections::BTreeMap<PathBuf, String>,
        inventory: Option<OverlayInventory>,
    ) -> Self {
        Self {
            previous: SOURCE_OVERLAY
                .with(|current| current.replace(OverlayInputs { sources, inventory })),
            _thread_bound: std::marker::PhantomData,
        }
    }
}
impl Drop for SourceOverlay {
    fn drop(&mut self) {
        SOURCE_OVERLAY.with(|current| {
            current.replace(std::mem::take(&mut self.previous));
        });
    }
}

pub(crate) struct FileInput {
    pub path: PathBuf,
    pub source: String,
}
#[cfg(test)]
thread_local! {
    static LIMITED_READ_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
fn read_limited_bytes(path: &Path, limit: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take((limit as u64).saturating_add(1))
        .read_to_end(&mut bytes)?;
    #[cfg(test)]
    LIMITED_READ_BYTES.set(bytes.len());
    if bytes.len() > limit {
        return Err(std::io::Error::other(
            "input exceeds cache admission budget",
        ));
    }
    Ok(bytes)
}
impl FileInput {
    pub(crate) fn capture(path: &Path) -> Result<Self> {
        super::tracked::assert_frozen_read();
        let path = std::fs::canonicalize(path)?;
        Ok(Self::read(path)?)
    }
    /// Resolution already selected a physical path. Capture once before lexing;
    /// the resolver spools this exact value for later semantic reads.
    pub(crate) fn read(path: PathBuf) -> std::io::Result<Self> {
        Self::read_with_limit(path, None)
    }
    pub(crate) fn read_limited(path: PathBuf, limit: usize) -> std::io::Result<Self> {
        Self::read_with_limit(path, Some(limit))
    }
    fn read_with_limit(path: PathBuf, limit: Option<usize>) -> std::io::Result<Self> {
        super::tracked::assert_frozen_read();
        let too_large = || std::io::Error::other("source exceeds cache admission budget");
        let overlaid = SOURCE_OVERLAY.with(|current| {
            let current = current.borrow();
            if let Some(inventory) = &current.inventory
                && path.starts_with(&inventory.root)
                && !inventory.files.contains(&path)
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "source absent from candidate inventory",
                ));
            }
            let source = current.sources.get(&path);
            if source.is_some_and(|source| limit.is_some_and(|limit| source.len() > limit)) {
                return Err(too_large());
            }
            Ok(source.cloned())
        })?;
        let source = match overlaid {
            Some(source) => source,
            None => match limit {
                None => crate::diagnostics::source_encoding::read(&path)?,
                Some(limit) => {
                    let bytes = read_limited_bytes(&path, limit)?;
                    String::from_utf8(bytes).map_err(|error| {
                        std::io::Error::new(std::io::ErrorKind::InvalidData, error)
                    })?
                }
            },
        };
        Ok(Self { path, source })
    }
}

pub(crate) fn bytes(value: Vec<u8>) -> QueryValue {
    let fingerprint = ResultFingerprint::bytes(&value);
    QueryValue::new(value, fingerprint)
}

/// Explicit configuration boundaries; no formatted aggregate equality gate.
/// Graph entries are sorted by persistent package identity, never resolver IDs.
pub(crate) fn configuration(
    inputs: &CompilerInputs,
    entry: &Path,
    project: Option<&Path>,
) -> Result<Vec<(InputNode, QueryValue)>> {
    configuration_with_limit(inputs, entry, project, None)
}

pub(crate) fn configuration_with_limit(
    inputs: &CompilerInputs,
    entry: &Path,
    project: Option<&Path>,
    limit: Option<usize>,
) -> Result<Vec<(InputNode, QueryValue)>> {
    super::tracked::assert_frozen_read();
    use serde_json::json;
    let options = &inputs.options;
    let mut values = vec![
        (InputNode::Entry, json!([entry, inputs.project_root])),
        (
            InputNode::Options,
            json!({
                "locked": options.locked, "offline": options.offline,
                "release": options.target.build_mode == crate::BuildMode::Release,
                "overflow_checks": options.target.overflow_checks,
                "debug_info": options.target.emit_debug_info,
                "source_map": options.target.emit_source_map,
                "strip": options.target.strip_symbols,
                "runtime_lib": options.target.runtime_lib,
                "cargo_target_dir": options.target.cargo_target_dir,
                "workers": options.worker_count,
            }),
        ),
        (InputNode::Target, json!(target_lexicon::HOST.to_string())),
        (
            InputNode::RuntimeCapabilities,
            json!(inputs.target.sync_stack_preemption),
        ),
        (InputNode::Features, json!(options.enforce_send_sync)),
        (
            InputNode::CompilerStamp,
            json!([
                env!("CARGO_PKG_VERSION"),
                willow_abi::OBJECT_LAYOUT_REVISION
            ]),
        ),
        // These tables are compiled into the executable. A live revision cannot
        // outlive that executable; on-disk compatibility is a separate phase.
        (InputNode::StdlibStamp, json!(env!("CARGO_PKG_VERSION"))),
        (
            InputNode::RuntimeAbiRevision,
            json!(willow_abi::OBJECT_LAYOUT_REVISION),
        ),
        (InputNode::ManifestMode, json!(inputs.project_mode)),
    ];
    let mut graph_entries = Vec::new();
    if let Some(graph) = &inputs.package_graph {
        for package in &graph.packages {
            let mut dependencies = package
                .dependencies
                .iter()
                .map(|dep| {
                    let target = graph.get(dep.package).expect("resolved package dependency");
                    json!([dep.alias, dep.selector, target.identity])
                })
                .collect::<Vec<_>>();
            dependencies.sort_by_cached_key(|v| v.to_string());
            graph_entries.push(json!([
                package.identity,
                package.root,
                package.checksum,
                dependencies
            ]));
        }
        graph_entries.sort_by_cached_key(|v| v.to_string());
        values.push((
            InputNode::PackageGraph,
            json!([
                graph.get(graph.root).expect("root package").identity,
                graph_entries
            ]),
        ));
    } else {
        values.push((InputNode::PackageGraph, json!(null)));
    }
    let mut result = values
        .into_iter()
        .map(|(node, v)| Ok((node, bytes(serde_json::to_vec(&v)?))))
        .collect::<Result<Vec<_>>>()?;
    let mut remaining = limit.unwrap_or(usize::MAX);
    for (_, value) in &result {
        remaining = remaining
            .checked_sub(value.get::<Vec<u8>>().len())
            .context("configuration exceeds cache admission budget")?;
    }
    let roots: std::collections::BTreeSet<_> = project
        .into_iter()
        .map(Path::to_path_buf)
        // Persistent cache admission may pass the entry's source directory.
        // The selected project still owns its review and configuration files.
        .chain(inputs.query_cache_root.iter().cloned())
        .chain(
            inputs
                .package_graph
                .iter()
                .flat_map(|g| g.packages.iter().map(|p| p.root.clone())),
        )
        .collect();
    for root in roots {
        if let Some(digest) =
            crate::toolchain::rust_bridge_build::review::source_input_fingerprint(&root)?
        {
            remaining = remaining
                .checked_sub(digest.len())
                .context("configuration exceeds cache admission budget")?;
            result.push((
                InputNode::Lock(root.join(".willow/review-source-inputs")),
                bytes(digest.into_bytes()),
            ));
        }
        for (name, manifest) in [
            ("project.toml", true),
            ("project.lock", false),
            ("rust-review.toml", false),
            (".willow/rust/Cargo.lock", false),
        ] {
            let path = root.join(name);
            let read = match limit {
                Some(_) => read_limited_bytes(&path, remaining.saturating_sub(1)),
                None => std::fs::read(&path),
            };
            let captured = match read {
                Ok(bytes) => Some(bytes),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e.into()),
            };
            let node = if manifest {
                InputNode::Manifest(path)
            } else {
                InputNode::Lock(path)
            };
            let mut encoded = Vec::with_capacity(1 + captured.as_ref().map_or(0, Vec::len));
            encoded.push(u8::from(captured.is_some()));
            if let Some(captured) = captured {
                encoded.extend(captured);
            }
            remaining = remaining
                .checked_sub(encoded.len())
                .context("configuration exceeds cache admission budget")?;
            result.push((node, bytes(encoded)));
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler_db::tracked::TrackedQueryTable;

    #[test]
    fn cache_configuration_limits_reads_and_preserves_identity() {
        let root =
            std::env::temp_dir().join(format!("willow-config-admission-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let entry = root.join("main.wi");
        let inputs = CompilerInputs::native(crate::CompilerOptions::debug(), root.clone());
        let capture = |limit| configuration_with_limit(&inputs, &entry, Some(&root), limit);
        std::fs::write(root.join("project.lock"), "small configuration").unwrap();
        let clean = capture(None).unwrap();
        let bounded = capture(Some(4096)).unwrap();
        assert_eq!(clean.len(), bounded.len());
        for ((left_node, left), (right_node, right)) in clean.iter().zip(&bounded) {
            assert_eq!(left_node, right_node);
            assert_eq!(left.get::<Vec<u8>>(), right.get::<Vec<u8>>());
        }
        for size in [8192, 65536] {
            std::fs::write(root.join("project.lock"), vec![b'x'; size]).unwrap();
            LIMITED_READ_BYTES.set(0);
            assert!(capture(Some(4096)).is_err());
            assert!(LIMITED_READ_BYTES.get() <= 4097);
            assert!(capture(None).is_ok());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn limited_source_admission_bounds_reads_and_respects_overlays() {
        let root =
            std::env::temp_dir().join(format!("willow-source-admission-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("module.wi");
        for size in [8, 128, 2048] {
            std::fs::write(&path, "x".repeat(size)).unwrap();
            LIMITED_READ_BYTES.set(0);
            assert!(FileInput::read_limited(path.clone(), 7).is_err());
            assert_eq!(LIMITED_READ_BYTES.get(), 8);
            assert_eq!(FileInput::read(path.clone()).unwrap().source.len(), size);
        }
        std::fs::write(&path, "日本").unwrap();
        assert_eq!(
            FileInput::read_limited(path.clone(), 6).unwrap().source,
            "日本"
        );
        assert!(FileInput::read_limited(path.clone(), 5).is_err());
        {
            let _overlay = SourceOverlay::enter([(path.clone(), "a long candidate".into())].into());
            LIMITED_READ_BYTES.set(0);
            assert!(FileInput::read_limited(path.clone(), 7).is_err());
            assert_eq!(LIMITED_READ_BYTES.get(), 0);
            assert_eq!(
                FileInput::read(path.clone()).unwrap().source,
                "a long candidate"
            );
        }
        std::fs::write(&path, [0xff]).unwrap();
        let error = FileInput::read_limited(path, 7).err().unwrap();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(crate::diagnostics::source_encoding::invalid_utf8(&error).is_some());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn configuration_invalidates_on_unimported_review_source_changes() {
        let root = std::env::temp_dir().join(format!(
            "willow-review-configuration-{}",
            std::process::id()
        ));
        assert!(!root.exists());
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("project.toml"),
            "[project]\nname='review_configuration'\nversion='0.1.0'\n",
        )
        .unwrap();
        let mut inputs = CompilerInputs::native(crate::CompilerOptions::debug(), root.join("src"));
        inputs.query_cache_root = Some(root.clone());
        let entry = root.join("src/main.wi");
        let node = InputNode::Lock(root.join(".willow/review-source-inputs"));
        let capture = || configuration(&inputs, &entry, Some(&inputs.project_root)).unwrap();
        assert!(!capture().iter().any(|(key, _)| key == &node));
        std::fs::write(root.join("rust-review.toml"), "fingerprint='review'").unwrap();
        let mut table = TrackedQueryTable::default();
        table.replace_inputs(capture()).unwrap();
        for source in [Some("pub fn a() {}"), Some("pub fn b() {}"), None] {
            match source {
                Some(source) => std::fs::write(root.join("src/unused.rs"), source).unwrap(),
                None => std::fs::remove_file(root.join("src/unused.rs")).unwrap(),
            }
            let after = capture();
            let changed: Vec<_> = after
                .iter()
                .filter(|entry| !table.matches_inputs(std::slice::from_ref(*entry)))
                .map(|(key, _)| key.clone())
                .collect();
            assert_eq!(changed.as_slice(), std::slice::from_ref(&node));
            table.replace_inputs(after).unwrap();
        }
        std::fs::remove_file(root.join("rust-review.toml")).unwrap();
        assert!(!capture().iter().any(|(key, _)| key == &node));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn overflow_override_invalidates_configuration() {
        let mut inputs =
            CompilerInputs::native(crate::CompilerOptions::debug(), PathBuf::from("root"));
        let entry = Path::new("root/main.wi");
        let mut table = TrackedQueryTable::default();
        table
            .replace_inputs(configuration(&inputs, entry, None).unwrap())
            .unwrap();
        for checks in [Some(false), Some(true), None] {
            inputs.options.target.overflow_checks = checks;
            let after = configuration(&inputs, entry, None).unwrap();
            let changed: Vec<_> = after
                .iter()
                .filter(|entry| !table.matches_inputs(std::slice::from_ref(*entry)))
                .map(|(node, _)| node.clone())
                .collect();
            assert_eq!(changed, [InputNode::Options]);
            table.replace_inputs(after).unwrap();
        }
    }

    #[test]
    fn configuration_inputs_are_independent() {
        let mut inputs =
            CompilerInputs::native(crate::CompilerOptions::debug(), PathBuf::from("root"));
        let mut table = TrackedQueryTable::default();
        let before = configuration(&inputs, Path::new("root/main.wi"), None).unwrap();
        table.replace_inputs(before).unwrap();
        inputs.options.worker_count = Some(123);
        let after = configuration(&inputs, Path::new("root/main.wi"), None).unwrap();
        let changed: Vec<_> = after
            .iter()
            .filter(|entry| !table.matches_inputs(std::slice::from_ref(*entry)))
            .map(|(n, _)| n.clone())
            .collect();
        assert_eq!(changed, [InputNode::Options]);
        table.replace_inputs(after).unwrap();
        inputs.target.sync_stack_preemption = !inputs.target.sync_stack_preemption;
        let after = configuration(&inputs, Path::new("root/main.wi"), None).unwrap();
        let changed: Vec<_> = after
            .iter()
            .filter(|entry| !table.matches_inputs(std::slice::from_ref(*entry)))
            .map(|(n, _)| n.clone())
            .collect();
        assert_eq!(changed, [InputNode::RuntimeCapabilities]);
    }
    #[test]
    fn graph_fingerprints_ignore_resolver_ids_order_and_observation_counters() {
        use crate::package::{
            PackageGraph, PackageId, PackageIdentity, PackageSourceIdentity, ResolvedDependency,
            ResolvedPackage,
        };
        let make = |reverse: bool| {
            let package = |name: &str, id, dependency| ResolvedPackage {
                checksum: None,
                id: PackageId(id),
                identity: PackageIdentity {
                    name: name.into(),
                    version: "1.0.0".into(),
                    source: PackageSourceIdentity::Path {
                        path: PathBuf::from(name),
                    },
                    revision: None,
                },
                root: PathBuf::from(format!("__captured_test_{name}__")),
                dependencies: if name == "a" {
                    vec![ResolvedDependency {
                        selector: None,
                        alias: "dep".into(),
                        package: PackageId(dependency),
                    }]
                } else {
                    vec![]
                },
            };
            let packages = if reverse {
                vec![package("b", 0, 0), package("a", 1, 0)]
            } else {
                vec![package("a", 0, 1), package("b", 1, 1)]
            };
            let mut graph = PackageGraph {
                native: None,
                root: PackageId(u32::from(reverse)),
                packages,
                stats: Default::default(),
            };
            graph.stats.manifests_loaded = if reverse { 100 } else { 2 };
            CompilerInputs::native(crate::CompilerOptions::debug(), PathBuf::from("root"))
                .with_packages(std::sync::Arc::new(graph))
        };
        let mut table = TrackedQueryTable::default();
        table
            .replace_inputs(configuration(&make(false), Path::new("main.wi"), None).unwrap())
            .unwrap();
        assert!(
            table.matches_inputs(&configuration(&make(true), Path::new("main.wi"), None).unwrap())
        );
    }
}
