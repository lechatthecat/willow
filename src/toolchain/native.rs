//! Explicit native artifacts. Cargo continues to own the Rust dependency graph.
//! Resolution produces a validated, ordered link plan; it does not schedule builds.
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use super::rust_bridge_build;

pub mod build;
pub mod distribution;
mod graph;
mod payload;
#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct NativeManifest {
    pub roots: Vec<String>,
    #[serde(default = "yes")]
    pub reproducible: bool,
    pub libraries: BTreeMap<String, Library>,
}
fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Library {
    pub name: String,
    pub version: String,
    pub license: String,
    pub provenance: String,
    #[serde(default)]
    pub dependencies: Vec<String>,
    pub targets: BTreeMap<String, Artifact>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Artifact {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<build::Recipe>,
    pub source: Source,
    pub digest: String,
    pub architecture: String,
    pub abi: String,
    pub abi_version: String,
    pub linkage: Linkage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader: Option<willow_abi::native::LoaderPolicy>,
    pub inputs: Vec<LinkInput>,
    #[serde(default)]
    pub header_roots: Vec<String>,
    #[serde(default)]
    pub adapter_roots: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Source {
    Local {
        path: String,
    },
    /// A pinned raw object archive, never an implicitly extracted tar/zip.
    Artifact {
        url: String,
    },
    System {
        provider: String,
        version: String,
    },
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Linkage {
    Static,
    Shared,
    System,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(
    tag = "kind",
    content = "value",
    rename_all = "kebab-case",
    deny_unknown_fields
)]
pub enum LinkInput {
    File(String),
    Search(String),
    System(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct NativeLock {
    pub schema: u32,
    pub target: String,
    pub linker: String,
    pub manifest: NativeManifest,
    pub identities: BTreeMap<String, String>,
}
#[derive(Debug, Default, Clone, Copy)]
pub struct Work {
    pub vertices: usize,
    pub edges: usize,
    pub bytes: u64,
    pub inputs: usize,
    pub payloads: usize,
}
#[derive(Debug)]
pub struct NativePlan {
    project_root: PathBuf,
    pub builds: Vec<build::Unit>,
    static_symbols: HashMap<String, payload::Definition>,
    pub lock: NativeLock,
    pub args: Vec<String>,
    pub shared: Vec<distribution::SharedArtifact>,
    pub notices: Vec<String>,
    pub work: Work,
}

pub fn digest_file(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buffer = [0; 65536];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        h.update(&buffer[..n]);
    }
    Ok(format!("{:x}", crate::hex::Hex(&h.finalize())))
}
fn digest(bytes: &[u8]) -> String {
    format!("{:x}", crate::hex::Hex(&Sha256::digest(bytes)))
}
fn relative(path: &str) -> Result<()> {
    ensure!(
        !path.is_empty() && !path.contains(['\\', ':']) && !path.starts_with('/'),
        "native_path_escape: {path}"
    );
    ensure!(
        Path::new(path)
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir)),
        "native_path_escape: {path}"
    );
    Ok(())
}
fn rooted(root: &Path, path: &str) -> Result<PathBuf> {
    relative(path)?;
    // These paths become linker arguments, which cannot be verbatim paths.
    let root = rust_bridge_build::canonicalize(root)?;
    let joined = rust_bridge_build::canonicalize(&root.join(path))?;
    ensure!(joined.starts_with(root), "native_path_escape: {path}");
    Ok(joined)
}

/// Hash a directory Merkle tree. Names, entry kinds and content digests are
/// framed; directory identity is independent of its absolute location.
pub fn digest_tree(root: &Path) -> Result<String> {
    hash_tree(root, &mut HashMap::new(), &mut 0)
}
fn hash_tree(root: &Path, cache: &mut HashMap<PathBuf, String>, bytes: &mut u64) -> Result<String> {
    ensure!(
        std::fs::symlink_metadata(root)?.is_dir(),
        "native_source_not_directory"
    );
    let mut stack = vec![(root.to_path_buf(), false)];
    let mut entries = HashMap::new();
    while let Some((dir, finish)) = stack.pop() {
        if cache.contains_key(&dir) {
            continue;
        }
        if finish {
            let mut h = Sha256::new();
            h.update(b"willow-native-tree-v1");
            let children: Vec<(String, bool, PathBuf)> = entries
                .remove(&dir)
                .expect("the traversal records each directory before scheduling its finish frame");
            for (name, directory, path) in children {
                h.update([u8::from(directory)]);
                h.update((name.len() as u64).to_le_bytes());
                h.update(name.as_bytes());
                h.update(cache[&path].as_bytes());
            }
            cache.insert(dir, format!("{:x}", crate::hex::Hex(&h.finalize())));
        } else {
            ensure!(
                std::fs::symlink_metadata(&dir)?.is_dir(),
                "native_source_not_directory"
            );
            let mut children = Vec::new();
            for entry in std::fs::read_dir(&dir)? {
                let entry = entry?;
                let ty = entry.file_type()?;
                ensure!(
                    ty.is_dir() || ty.is_file(),
                    "native_unsafe_link: {}",
                    entry.path().display()
                );
                let name = entry
                    .file_name()
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("native_non_utf8_path"))?;
                children.push((name, ty.is_dir(), entry.path()));
            }
            children.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            stack.push((dir.clone(), true));
            for (_, directory, path) in &children {
                if *directory {
                    stack.push((path.clone(), false));
                } else if !cache.contains_key(path) {
                    let size = std::fs::metadata(path)?.len();
                    let hash = digest_file(path)?;
                    ensure!(
                        std::fs::metadata(path)?.len() == size,
                        "native_source_changed"
                    );
                    cache.insert(path.clone(), hash);
                    *bytes += size;
                }
            }
            entries.insert(dir, children);
        }
    }
    Ok(cache[root].clone())
}

#[derive(Default)]
struct NativeCache {
    checked_files: HashMap<PathBuf, (usize, Linkage)>,
    source_digests: HashMap<PathBuf, String>,
    fetched_artifacts: HashMap<String, PathBuf>,
    shared_exports: HashMap<PathBuf, std::collections::HashSet<String>>,
    symbols: HashMap<String, (usize, payload::Definition)>,
}

struct NativeContext<'a> {
    root: &'a Path,
    manifest: &'a NativeManifest,
    target: &'a str,
    offline: bool,
    arch: &'a str,
    abi: &'a str,
    linker: &'a str,
    graph: &'a graph::Graph<'a>,
}

struct NativeInput<'a> {
    artifact: &'a Artifact,
    name: &'a str,
    index: usize,
    source_root: Option<&'a Path>,
}

impl NativeContext<'_> {
    fn resolve_source(
        &self,
        a: &Artifact,
        name: &str,
        i: usize,
        cache: &mut NativeCache,
        work: &mut Work,
        notices: &mut Vec<String>,
    ) -> Result<Option<PathBuf>> {
        let source_root = match &a.source {
            Source::Local { path } => {
                let dir = rooted(self.root, path)?;
                let actual = hash_tree(&dir, &mut cache.source_digests, &mut work.bytes)?;
                ensure!(
                    actual == a.digest,
                    "native_digest_mismatch: {}",
                    self.graph.path(i)
                );
                Some(dir)
            }
            Source::Artifact { url } => {
                ensure!(
                    url.starts_with("https://"),
                    "native_unpinned_source: HTTPS required"
                );
                ensure!(
                    a.header_roots.is_empty() && a.adapter_roots.is_empty(),
                    "native_raw_artifact_roots"
                );
                if !cache.fetched_artifacts.contains_key(&a.digest) {
                    let file = payload::fetch(self.root, url, &a.digest, self.offline)?;
                    work.bytes += std::fs::metadata(&file)?.len();
                    cache.source_digests.insert(file.clone(), a.digest.clone());
                    cache.fetched_artifacts.insert(a.digest.clone(), file);
                }
                let file = &cache.fetched_artifacts[&a.digest];
                // The single downloaded file is addressed as `artifact`.
                Some(
                    file.parent()
                        .expect("fetched artifacts are stored beneath the artifact cache directory")
                        .to_path_buf(),
                )
            }
            Source::System { provider, version } => {
                ensure!(!self.manifest.reproducible, "native_non_hermetic: {name}");
                ensure!(
                    !provider.is_empty()
                        && !version.is_empty()
                        && a.linkage == Linkage::System
                        && a.header_roots.is_empty()
                        && a.adapter_roots.is_empty(),
                    "native_system_identity_invalid"
                );
                ensure!(
                    a.digest == digest(&serde_json::to_vec(&(provider, version, self.target))?),
                    "native_digest_mismatch: system {name}"
                );
                notices.push(format!(
                    "native_non_hermetic: {name}: {provider} {version} ({})",
                    self.target
                ));
                None
            }
        };
        if let Some(dir) = &source_root {
            ensure!(
                a.linkage != Linkage::System,
                "native_linkage_mismatch: {name}"
            );
            for path in a.header_roots.iter().chain(&a.adapter_roots) {
                ensure!(
                    rooted(dir, path)?.is_dir(),
                    "native_root_not_directory: {path}"
                );
            }
        }
        Ok(source_root)
    }

    fn resolve_inputs(
        &self,
        input: NativeInput<'_>,
        cache: &mut NativeCache,
        work: &mut Work,
        shared_input: &mut Option<distribution::SharedArtifact>,
    ) -> Result<Vec<String>> {
        let NativeInput {
            artifact: a,
            name,
            index: i,
            source_root,
        } = input;
        let mut args = Vec::new();
        let mut has_payload = false;
        ensure!(!a.inputs.is_empty(), "native_link_inputs_empty: {name}");
        for input in &a.inputs {
            work.inputs += 1;
            match input {
                LinkInput::File(path) => {
                    has_payload = true;
                    let dir = source_root.context("native_system_file_forbidden")?;
                    if matches!(a.source, Source::Artifact { .. }) {
                        ensure!(path == "artifact", "native_raw_artifact_path");
                    }
                    let path = rooted(dir, path)?;
                    if a.linkage == Linkage::Shared {
                        let loader = a.loader.as_ref().expect("shared artifact validation requires a loader policy before input resolution");
                        if !cache.shared_exports.contains_key(&path) {
                            let mut exports = std::collections::HashSet::new();
                            payload::validate(
                                &path,
                                self.arch,
                                self.abi,
                                a.linkage,
                                |symbol, _| {
                                    exports.insert(
                                        if self.abi == "c-darwin" {
                                            symbol.strip_prefix('_').unwrap_or(symbol)
                                        } else {
                                            symbol
                                        }
                                        .to_owned(),
                                    );
                                    Ok(())
                                },
                            )?;
                            cache.shared_exports.insert(path.clone(), exports);
                            work.payloads += 1;
                        }
                        let exports = &cache.shared_exports[&path];
                        ensure!(
                            exports.contains(&loader.abi_symbol)
                                && loader.symbols.iter().all(|s| exports.contains(s)),
                            "native_shared_export_missing: {name}"
                        );
                        let hash = match cache.source_digests.get(&path) {
                            Some(hash) => hash.clone(),
                            None => digest_file(&path)?,
                        };
                        *shared_input = Some(distribution::SharedArtifact {
                            source: path,
                            library: willow_abi::native::Library {
                                name: name.into(),
                                digest: hash,
                                policy: loader.clone(),
                            },
                        });
                        continue;
                    }
                    if let Some((previous, linkage)) = cache.checked_files.get(&path) {
                        ensure!(*linkage == a.linkage, "native_linkage_mismatch: {name}");
                        // Identical payload referenced by two identities must not
                        // silently acquire incompatible ABI metadata.
                        ensure!(
                            *previous == i,
                            "native_duplicate_artifact_identity: {} and {}",
                            self.graph.path(*previous),
                            self.graph.path(i)
                        );
                    } else {
                        work.payloads += 1;
                        payload::validate(
                            &path,
                            self.arch,
                            self.abi,
                            a.linkage,
                            |symbol, definition| {
                                if let Some((other, previous)) = cache.symbols.get(symbol) {
                                    ensure!(
                                        previous.compatible(&definition),
                                        "native_symbol_conflict: {symbol}: {} and {}",
                                        self.graph.path(*other),
                                        self.graph.path(i)
                                    );
                                } else {
                                    cache.symbols.insert(symbol.to_owned(), (i, definition));
                                }
                                Ok(())
                            },
                        )?;
                        cache.checked_files.insert(path.clone(), (i, a.linkage));
                    }
                    args.push(path.to_str().context("native_non_utf8_path")?.to_owned());
                }
                LinkInput::Search(path) => {
                    let dir = source_root.context("native_system_search_forbidden")?;
                    let path = rooted(dir, path)?;
                    ensure!(path.is_dir(), "native_search_not_directory");
                    args.push(format!(
                        "{}{}",
                        if self.linker == "msvc" {
                            "/LIBPATH:"
                        } else {
                            "-L"
                        },
                        path.to_str().context("native_non_utf8_path")?
                    ));
                }
                LinkInput::System(name) => {
                    ensure!(
                        matches!(a.source, Source::System { .. })
                            && !name.is_empty()
                            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
                        "native_ambient_lookup_forbidden"
                    );
                    args.push(if self.linker == "msvc" {
                        format!("{name}.lib")
                    } else {
                        format!("-l{name}")
                    });
                }
            }
        }
        ensure!(
            a.linkage == Linkage::System || has_payload,
            "native_artifact_missing: {name}"
        );
        Ok(args)
    }
}

/// Resolve without publishing locks. Callers publish only after all graphs pass.
pub fn resolve(
    root: &Path,
    manifest: &NativeManifest,
    target: &str,
    offline: bool,
) -> Result<NativePlan> {
    let (arch, abi, linker) = target_properties(target)?;
    let mut work = Work::default();
    let graph = graph::Graph::new(manifest, &mut work)?;
    let components = graph.components(&mut work);
    for component in &components {
        let cyclic = component.len() > 1 || graph.edges[component[0]].contains(&component[0]);
        if cyclic {
            ensure!(
                linker == "gnu"
                    && component.iter().all(|&i| manifest.libraries[graph.names[i]]
                        .targets
                        .get(target)
                        .is_some_and(|a| a.linkage == Linkage::Static)),
                "UnsupportedLinkCycle: {} ({target})",
                graph.path(component[0])
            );
        }
    }
    let mut identities = BTreeMap::new();
    let mut builds = Vec::new();
    let mut build_cache = build::Snapshot::default();
    let mut inputs = Vec::with_capacity(graph.names.len());
    let mut shared_inputs = vec![None; graph.names.len()];
    let mut distribution_names = std::collections::HashSet::new();
    let mut notices = Vec::new();
    let mut versions: HashMap<&str, (usize, &str)> = HashMap::new();
    let mut cache = NativeCache::default();
    let context = NativeContext {
        root,
        manifest,
        target,
        offline,
        arch: &arch,
        abi,
        linker,
        graph: &graph,
    };
    for (i, name) in graph.names.iter().enumerate() {
        let lib = &manifest.libraries[*name];
        ensure!(
            !lib.name.is_empty()
                && !lib.version.is_empty()
                && !lib.license.is_empty()
                && !lib.provenance.is_empty(),
            "native_identity_incomplete: {name}"
        );
        if let Some((other, version)) = versions.insert(&lib.name, (i, &lib.version)) {
            ensure!(
                version == lib.version,
                "native_version_conflict: {} and {}",
                graph.path(other),
                graph.path(i)
            );
        }
        let a = lib
            .targets
            .get(target)
            .with_context(|| format!("native_target_missing: {}: {target}", graph.path(i)))?;
        ensure!(
            a.architecture == arch && a.abi == abi && a.abi_version == "1",
            crate::package::CommandError::new("native_abi_mismatch", graph.path(i))
        );
        if a.linkage == Linkage::Shared {
            let loader = a.loader.as_ref().context("native_loader_policy_required")?;
            ensure!(
                !manifest.reproducible,
                "native_non_hermetic: platform loader dependency search requires reproducible = false"
            );
            notices.push(format!(
                "native_non_hermetic: {name}: loader {} {}",
                loader.platform_provider, loader.platform_version
            ));
            ensure!(
                loader.valid() && willow_abi::native::identifier(name),
                "native_loader_policy_invalid"
            );
            ensure!(
                distribution_names.insert(loader.distribution_name.to_ascii_lowercase()),
                "native_distribution_collision"
            );
            ensure!(
                a.inputs.len() == 1 && matches!(a.inputs[0], LinkInput::File(_)),
                "native_shared_requires_one_file"
            );
        } else {
            ensure!(a.loader.is_none(), "native_loader_policy_on_non_shared");
        }
        ensure!(
            a.digest.len() == 64
                && a.digest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "native_digest_invalid: {name}"
        );
        let source_root =
            context.resolve_source(a, name, i, &mut cache, &mut work, &mut notices)?;
        let (args, build_identity) = if let Some(recipe) = &a.build {
            ensure!(
                !manifest.reproducible,
                "native_non_hermetic: explicit native toolchains require reproducible = false"
            );
            notices.push(format!("native_non_hermetic: {name}: native tools may read platform SDK and driver support files"));
            let unit = build::prepare(
                source_root.as_deref().context("native_build_source")?,
                a,
                recipe,
                target,
                &mut build_cache,
            )?;
            let key = unit.key.clone();
            let args = vec![format!("willow-native-build:{}", builds.len())];
            builds.push(unit);
            (args, Some(key))
        } else {
            (
                context.resolve_inputs(
                    NativeInput {
                        artifact: a,
                        name,
                        index: i,
                        source_root: source_root.as_deref(),
                    },
                    &mut cache,
                    &mut work,
                    &mut shared_inputs[i],
                )?,
                None,
            )
        };
        identities.insert(
            (*name).to_owned(),
            if let Some(key) = build_identity {
                digest(&serde_json::to_vec(&(lib, target, key))?)
            } else {
                digest(&serde_json::to_vec(&(lib, target))?)
            },
        );
        inputs.push(args);
    }
    // Shared dependencies load before consumers; static link arguments retain
    // the opposite (consumer-first) ordering needed by archive linkers.
    let mut shared = Vec::new();
    for component in components.iter().rev() {
        for &i in component {
            if let Some(artifact) = shared_inputs[i].take() {
                shared.push(artifact);
            }
        }
    }
    let mut args = Vec::new();
    for component in components {
        let cyclic = component.len() > 1 || graph.edges[component[0]].contains(&component[0]);
        if cyclic {
            ensure!(
                linker == "gnu"
                    && component
                        .iter()
                        .all(
                            |&i| manifest.libraries[graph.names[i]].targets[target].linkage
                                == Linkage::Static
                        ),
                "UnsupportedLinkCycle: {} ({target})",
                graph.path(component[0])
            );
            args.push("-Wl,--start-group".into());
        }
        for i in component {
            args.append(&mut inputs[i]);
        }
        if cyclic {
            args.push("-Wl,--end-group".into());
        }
    }
    build::validate_linkers(&builds)?;
    let static_symbols = if builds.is_empty() {
        HashMap::new()
    } else {
        cache
            .symbols
            .into_iter()
            .map(|(name, (_, definition))| (name, definition))
            .collect()
    };
    Ok(NativePlan {
        project_root: rust_bridge_build::canonicalize(root)?,
        builds,
        static_symbols,
        lock: NativeLock {
            schema: 1,
            target: target.into(),
            linker: linker.into(),
            manifest: manifest.clone(),
            identities,
        },
        args,
        shared,
        notices,
        work,
    })
}

fn target_properties(target: &str) -> Result<(String, &'static str, &'static str)> {
    let triple: target_lexicon::Triple = target
        .parse()
        .map_err(|e| anyhow::anyhow!("native_target_invalid: {e}"))?;
    let arch = triple.architecture.to_string();
    ensure!(
        matches!(arch.as_str(), "x86_64" | "aarch64"),
        crate::package::CommandError::new("native_target_unsupported", target)
    );
    let (abi, linker) = if target.ends_with("windows-msvc") {
        ("c-msvc", "msvc")
    } else if target.ends_with("apple-darwin") {
        ("c-darwin", "darwin")
    } else if target.ends_with("linux-gnu") {
        ("c-sysv", "gnu")
    } else {
        bail!(crate::package::CommandError::new(
            "native_target_unsupported",
            target
        ));
    };
    Ok((arch, abi, linker))
}
