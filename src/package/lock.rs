//! Root-owned lock policy. Path sources remain live; Git sources use exact commits.
#[cfg(test)]
use super::resolve_path_packages;
use super::{
    PackageGraph, PackageSourceIdentity, PathSource, git::CacheAccess, solve::SolvePolicy,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Lock {
    #[serde(rename = "lock-version")]
    version: u32,
    root: Root,
    #[serde(rename = "package")]
    packages: Vec<Package>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rust: Option<RustLock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native: Option<crate::toolchain::native::NativeLock>,
}
/// Cargo remains authoritative; only fingerprints and direct versions live here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub(crate) struct RustLock {
    /// Retain a module bridge even with no direct dependencies. This capability
    /// marker is not Cargo resolution: inspection may discover additional roots.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub modules: bool,
    pub cargo_lock_hash: String,
    pub bridge_input_hash: String,
    pub dependencies: std::collections::BTreeMap<String, String>,
}

pub(crate) fn rust_input_hash(
    project: &crate::project::ProjectManifest,
    wrapper_schema: &str,
    abi_revision: &str,
) -> Result<String> {
    use sha2::{Digest, Sha256};
    let rust = (&project.rust_dependencies, wrapper_schema, abi_revision);
    // A foreign assertion also covers native code reached through the adapter.
    // Bind its pinned artifacts and link configuration to the same review.
    // Keep projects without native libraries on their existing review identity.
    let bytes = if let Some(native) = &project.native {
        serde_json::to_vec(&(rust, native))?
    } else {
        serde_json::to_vec(&rust)?
    };
    Ok(format!("{:x}", crate::hex::Hex(&Sha256::digest(bytes))))
}

pub(crate) fn read_rust_lock(root: &Path) -> Result<Option<RustLock>> {
    match crate::regular_file::read_text(&root.join("project.lock")) {
        Ok(text) => Ok(toml::from_str::<Lock>(&text)?.rust),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Rust edits leave Willow dependencies unchanged: retain the existing Willow
/// lock graph and attach Cargo's candidate summary without resolving it again.
/// A missing lock requires one candidate Willow resolution before publication.
pub(crate) fn candidate_rust_lock(
    root: &Path,
    project: crate::project::ProjectManifest,
    rust: Option<RustLock>,
    offline: bool,
) -> Result<String> {
    if let Some(bytes) = crate::workspace_transaction::read_optional(&root.join("project.lock"))? {
        let text = std::str::from_utf8(&bytes)?;
        let mut lock: Lock = toml::from_str(text)?;
        anyhow::ensure!(lock.version == 1, "unsupported_lock_version");
        if lock.rust == rust {
            return Ok(text.to_owned());
        }
        lock.rust = rust;
        return lock.canonical_text();
    }
    let mut source = PathSource::open(root, false)?;
    source.replace_manifest(project)?;
    let (pins, checksums) = command_pins(root, None, false)?;
    let graph = super::solve::resolve_source(
        source,
        pins,
        checksums,
        SolvePolicy {
            cache: CacheAccess {
                offline,
                ..Default::default()
            },
            ..Default::default()
        },
    )?;
    super::PackageImports::new(&graph)?;
    let mut lock = Lock::from_graph(&graph)?;
    lock.rust = rust;
    lock.native = resolve_native_lock(root, offline)?;
    lock.canonical_text()
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Root {
    package: String,
}
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Package {
    id: String,
    name: String,
    version: String,
    source: Source,
    #[serde(skip_serializing_if = "Option::is_none")]
    revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    checksum: Option<String>,
    dependencies: Vec<Dependency>,
}
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Source {
    Path { path: String },
    Git { url: String },
    GitSubdirectory { url: String, path: String },
}
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Dependency {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    selector: Option<String>,
    alias: String,
    package: String,
}

// Both arguments are canonical absolute paths. Reject different filesystem
// prefixes instead of leaking an absolute machine-specific path into the lock.
fn relative_path(base: &Path, target: &Path) -> Result<String> {
    let base: Vec<_> = base.components().collect();
    let target: Vec<_> = target.components().collect();
    anyhow::ensure!(
        base.first() == target.first(),
        "lockfile_path_unrepresentable"
    );
    let shared = base.iter().zip(&target).take_while(|(a, b)| a == b).count();
    let mut parts = vec![".."; base.len() - shared];
    for component in &target[shared..] {
        parts.push(
            component
                .as_os_str()
                .to_str()
                .context("lockfile_path_not_utf8")?,
        );
    }
    Ok(if parts.is_empty() {
        ".".into()
    } else {
        parts.join("/")
    })
}

impl Lock {
    fn canonical_text(mut self) -> Result<String> {
        self.packages.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        for p in &mut self.packages {
            p.dependencies
                .sort_unstable_by(|a, b| a.alias.cmp(&b.alias));
        }
        Ok(toml::to_string_pretty(&self)?)
    }

    // Index borrowed keys once: a valid lock needs no sorting or nested scans.
    fn matches(&self, expected: &Self) -> bool {
        use std::collections::HashMap;
        if self.version != expected.version
            || self.root != expected.root
            || self.packages.len() != expected.packages.len()
        {
            return false;
        }
        let packages: HashMap<_, _> = self.packages.iter().map(|p| (&p.id, p)).collect();
        if packages.len() != self.packages.len() {
            return false;
        }
        expected.packages.iter().all(|p| {
            #[cfg(test)]
            VALIDATION_VISITS.with(|counts| {
                let (v, e) = counts.get();
                counts.set((v + 1, e));
            });
            let Some(actual) = packages.get(&p.id) else {
                return false;
            };
            if actual.name != p.name
                || actual.version != p.version
                || actual.source != p.source
                || actual.revision != p.revision
                || actual.checksum != p.checksum
                || actual.dependencies.len() != p.dependencies.len()
            {
                return false;
            }
            let dependencies: HashMap<_, _> = actual
                .dependencies
                .iter()
                .map(|d| (&d.alias, (&d.package, &d.selector)))
                .collect();
            dependencies.len() == actual.dependencies.len()
                && p.dependencies.iter().all(|d| {
                    #[cfg(test)]
                    VALIDATION_VISITS.with(|counts| {
                        let (v, e) = counts.get();
                        counts.set((v, e + 1));
                    });
                    dependencies.get(&d.alias) == Some(&(&d.package, &d.selector))
                })
        })
    }

    fn pins(&self) -> std::collections::HashMap<String, super::solve::GitPin> {
        let mut pins: std::collections::HashMap<_, _> = self
            .packages
            .iter()
            .filter_map(|p| {
                let Source::Git { url } = &p.source else {
                    return None;
                };
                Some((
                    url.clone(),
                    super::solve::GitPin {
                        identity: super::PackageIdentity {
                            name: p.name.clone(),
                            version: p.version.clone(),
                            source: PackageSourceIdentity::Git { url: url.clone() },
                            revision: p.revision.clone(),
                        },
                        selectors: Default::default(),
                    },
                ))
            })
            .collect();
        let urls: std::collections::HashMap<_, _> = self
            .packages
            .iter()
            .filter_map(|p| {
                let Source::Git { url } = &p.source else {
                    return None;
                };
                Some((p.id.as_str(), url))
            })
            .collect();
        for dependency in self.packages.iter().flat_map(|p| &p.dependencies) {
            if let Some(url) = urls.get(dependency.package.as_str())
                && let Some(selector) = &dependency.selector
            {
                pins.get_mut(*url)
                    .expect("the URL index and pin map are built from the same Git packages")
                    .selectors
                    .insert(selector.clone());
            }
        }
        pins
    }

    fn from_graph(graph: &PackageGraph) -> Result<Self> {
        let root = &graph.get(graph.root).context("invalid root package")?.root;
        let ids: Vec<_> = graph
            .packages
            .iter()
            .map(|p| match &p.identity.source {
                PackageSourceIdentity::Path { path } => {
                    Ok(format!("path:{}", relative_path(root, path)?))
                }
                PackageSourceIdentity::Git { url } => Ok(format!("git:{url}")),
                PackageSourceIdentity::GitSubdirectory { url, path } => {
                    Ok(format!("git-path:{}", serde_json::to_string(&(url, path))?))
                }
            })
            .collect::<Result<_>>()?;
        let mut packages = Vec::with_capacity(ids.len());
        for p in &graph.packages {
            let dependencies: Vec<_> = p
                .dependencies
                .iter()
                .map(|d| Dependency {
                    selector: d.selector.clone(),
                    alias: d.alias.clone(),
                    package: ids[d.package.0 as usize].clone(),
                })
                .collect();
            let source = match &p.identity.source {
                PackageSourceIdentity::Path { .. } => Source::Path {
                    path: ids[p.id.0 as usize][5..].into(),
                },
                PackageSourceIdentity::Git { url } => Source::Git { url: url.clone() },
                PackageSourceIdentity::GitSubdirectory { url, path } => Source::GitSubdirectory {
                    url: url.clone(),
                    path: path.clone(),
                },
            };
            packages.push(Package {
                id: ids[p.id.0 as usize].clone(),
                name: p.identity.name.clone(),
                version: p.identity.version.clone(),
                source,
                revision: p.identity.revision.clone(),
                checksum: p.checksum.clone(),
                dependencies,
            });
        }
        Ok(Self {
            version: 1,
            root: Root {
                package: ids[graph.root.0 as usize].clone(),
            },
            packages,
            rust: None,
            native: graph.native.as_ref().map(|plan| plan.lock.clone()),
        })
    }
}

#[derive(Clone, Copy, Default)]
pub struct FetchOptions {
    pub locked: bool,
    pub offline: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LockPublication {
    Publish,
    Preserve,
}

/// Validate all live path manifests once. The resulting graph is reused by the
/// compiler, so lock validation does not cause a second dependency traversal.
/// Only the selected root lock is read. A matching lock is never rewritten.
pub fn resolve_locked_path_packages(root: &Path, locked: bool) -> Result<PackageGraph> {
    fetch_with_options(
        root,
        FetchOptions {
            locked,
            ..Default::default()
        },
    )
}

/// Preserve the public library calling convention for existing clients.
pub fn fetch_packages(root: &Path, locked: bool, offline: bool) -> Result<PackageGraph> {
    fetch_with_options(root, FetchOptions { locked, offline })
}

/// Resolve and cache dependencies without invoking the compiler or runtime builder.
pub fn fetch_with_options(root: &Path, options: FetchOptions) -> Result<PackageGraph> {
    let transaction = crate::workspace_transaction::WorkspaceFileTransaction::open(root)?;
    transaction.ensure_no_ai_edit()?;
    resolve_source(
        PathSource::open(root, false)?,
        options,
        LockPublication::Publish,
    )
}

pub(crate) fn resolve_project_analysis(
    root: &Path,
    options: FetchOptions,
    publication: LockPublication,
) -> Result<Option<PackageGraph>> {
    let _transaction = match publication {
        LockPublication::Publish => {
            let transaction = crate::workspace_transaction::WorkspaceFileTransaction::open(root)?;
            transaction.ensure_no_ai_edit()?;
            Some(transaction)
        }
        LockPublication::Preserve => {
            crate::workspace_transaction::WorkspaceFileTransaction::existing(root)?
        }
    };
    let source = PathSource::open(root, false)?;
    let package_mode = source.manifest.willow.is_some()
        || !source.manifest.dependencies.is_empty()
        || source.manifest.native.is_some();
    let graph = resolve_source(source, options, publication)?;
    Ok(package_mode.then_some(graph))
}

pub(super) fn update(root: &Path) -> Result<PackageGraph> {
    let transaction = crate::workspace_transaction::WorkspaceFileTransaction::open(root)?;
    transaction.ensure_no_ai_edit()?;
    let graph = super::resolve_packages(root)?;
    let path = graph
        .get(graph.root)
        .expect("successful package resolution includes the root package")
        .root
        .join("project.lock");
    atomic_write(&path, command_lock(&graph, false)?.as_bytes(), || Ok(()))?;
    Ok(graph)
}

fn resolve_source(
    source: PathSource,
    options: FetchOptions,
    publication: LockPublication,
) -> Result<PackageGraph> {
    let FetchOptions { locked, offline } = options;
    let native = source
        .manifest
        .native
        .as_ref()
        .map(|manifest| {
            crate::toolchain::native::resolve(
                &source.root,
                manifest,
                &target_lexicon::HOST.to_string(),
                offline,
            )
        })
        .transpose()?;
    let has_rust_dependencies = !source.manifest.rust_dependencies.is_empty();
    let path = source.root.join("project.lock");
    let previous = match crate::regular_file::read_text(&path) {
        Ok(text) => Some(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).context("cannot read project.lock"),
    };
    if locked && previous.is_none() {
        return Err(
            super::CommandError::new("lockfile_missing", path.display().to_string())
                .with_field("path", path.to_string_lossy())
                .into(),
        );
    }
    let current = previous
        .as_deref()
        .and_then(|text| toml::from_str::<Lock>(text).ok());
    let mut pins = std::collections::HashMap::new();
    let mut checksums = std::collections::HashMap::new();
    if let Some(lock) = &current
        && lock.version == 1
    {
        pins = lock.pins();
        for package in &lock.packages {
            if let Source::Git { url } = &package.source
                && let Some(checksum) = &package.checksum
            {
                checksums.insert(url.clone(), checksum.clone());
            }
        }
    }
    let policy = SolvePolicy {
        cache: CacheAccess {
            offline,
            ..Default::default()
        },
        repair_pins: !locked,
    };
    let mut graph = match super::solve::resolve_source(source, pins, checksums, policy) {
        Ok(graph) => graph,
        Err(
            error @ (super::PackageError::CacheMissingOffline(_)
            | super::PackageError::CacheChecksumMismatch(_)),
        ) => return Err(error.into()),
        Err(error) if locked => {
            return Err(super::CommandError::new(
                "lockfile_stale",
                format!("cannot validate locked graph: {error}"),
            )
            .with_field("path", path.to_string_lossy())
            .into());
        }
        Err(error) => return Err(error.into()),
    };
    graph.native = native;
    let mut expected = Lock::from_graph(&graph)?;
    expected.rust = current.as_ref().and_then(|lock| lock.rust.clone());
    if !has_rust_dependencies
        && current
            .as_ref()
            .is_some_and(|lock| lock.rust.as_ref().is_some_and(|rust| !rust.modules))
    {
        anyhow::ensure!(
            !locked,
            "rust_lockfile_stale: Rust dependencies were removed"
        );
        expected.rust = None;
    }
    if !current.as_ref().is_some_and(|current| {
        current.matches(&expected)
            && current.rust == expected.rust
            && current.native == expected.native
    }) {
        if locked {
            return Err(
                super::CommandError::new("lockfile_stale", path.display().to_string())
                    .with_field("path", path.to_string_lossy())
                    .into(),
            );
        }
        if publication == LockPublication::Publish {
            let text = expected.canonical_text()?;
            atomic_write(&path, text.as_bytes(), || Ok(()))?;
        }
    }
    Ok(graph)
}

struct Temporary(PathBuf);
impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

// A complete validated temporary is persisted before replacement. Manifest is
// never mutated here: an interrupted manifest edit leaves a detectable stale
// lock that ordinary build can regenerate and --locked will reject.
fn atomic_write(
    path: &Path,
    bytes: &[u8],
    before_rename: impl FnOnce() -> Result<()>,
) -> Result<()> {
    atomic_write_validated(path, bytes, || {
        let lock: Lock = toml::from_str(std::str::from_utf8(bytes)?)?;
        anyhow::ensure!(lock.version == 1, "unsupported_lock_version");
        before_rename()
    })
}

pub(crate) fn atomic_write_validated(
    path: &Path,
    bytes: &[u8],
    validate: impl FnOnce() -> Result<()>,
) -> Result<()> {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let (guard, mut file) = loop {
        let seq = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let temp = path.with_file_name(format!(".project.lock.{}.{seq}.tmp", std::process::id()));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
        {
            Ok(file) => break (Temporary(temp), file),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("cannot create project lock temporary {}", temp.display())
                });
            }
        }
    };
    file.write_all(bytes)
        .with_context(|| format!("cannot write project lock temporary {}", guard.0.display()))?;
    file.sync_all()
        .with_context(|| format!("cannot flush project lock temporary {}", guard.0.display()))?;
    drop(file);
    validate()?;
    std::fs::rename(&guard.0, path)
        .with_context(|| format!("cannot publish project lock {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests;

#[cfg(test)]
thread_local! { static VALIDATION_VISITS: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) }; }

/// Read pins without materializing sources or modifying the lock.
pub(super) fn command_pins(
    root: &Path,
    update: Option<Option<&str>>,
    refresh_versions: bool,
) -> Result<(
    std::collections::HashMap<String, super::solve::GitPin>,
    std::collections::HashMap<String, String>,
)> {
    let text = match crate::regular_file::read_text(&root.join("project.lock")) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(e) => return Err(e.into()),
    };
    let lock: Lock =
        toml::from_str(&text).context("invalid project.lock; run fetch to repair it")?;
    anyhow::ensure!(lock.version == 1, "unsupported_lock_version");
    // Adding a constraint re-solves version sources within their requirements.
    // Moving references remain locked: only an explicit update follows them.
    let fixed: std::collections::HashSet<_> = if refresh_versions {
        lock.packages
            .iter()
            .flat_map(|p| &p.dependencies)
            .filter(|d| {
                d.selector
                    .as_ref()
                    .is_some_and(|s| !s.starts_with("version:"))
            })
            .map(|d| d.package.as_str())
            .collect()
    } else {
        Default::default()
    };
    let mut unlocked = std::collections::HashSet::new();
    if let Some(alias) = update {
        if let Some(alias) = alias {
            let by_id: std::collections::HashMap<_, _> =
                lock.packages.iter().map(|p| (p.id.as_str(), p)).collect();
            let mut pending: Vec<_> = by_id
                .get(lock.root.package.as_str())
                .into_iter()
                .flat_map(|p| &p.dependencies)
                .filter(|d| d.alias == alias)
                .map(|d| d.package.as_str())
                .collect();
            while let Some(id) = pending.pop() {
                #[cfg(test)]
                COMMAND_UNLOCK_VISITS.with(|n| n.set(n.get() + 1));
                if unlocked.insert(id)
                    && let Some(package) = by_id.get(id)
                {
                    pending.extend(package.dependencies.iter().map(|d| d.package.as_str()));
                }
            }
        } else {
            unlocked.extend(lock.packages.iter().map(|p| p.id.as_str()));
        }
    }
    let mut pins = lock.pins();
    let mut checksums = std::collections::HashMap::new();
    for package in &lock.packages {
        if unlocked.contains(package.id.as_str())
            || (refresh_versions && !fixed.contains(package.id.as_str()))
        {
            if let Source::Git { url } = &package.source {
                pins.remove(url);
            }
            continue;
        }

        if let Source::Git { url } = &package.source
            && let Some(checksum) = &package.checksum
        {
            checksums.insert(url.clone(), checksum.clone());
        }
    }
    Ok((pins, checksums))
}

/// Preview candidates may verify existing native cache entries, but must not
/// fetch or materialize artifacts (even when resolution ultimately fails).
pub(super) fn command_lock(graph: &PackageGraph, cache_only: bool) -> Result<String> {
    let mut lock = Lock::from_graph(graph)?;
    let root = &graph.get(graph.root).context("invalid root package")?.root;
    lock.rust = read_rust_lock(root)?;
    lock.native = resolve_native_lock(root, cache_only)?;
    lock.canonical_text()
}

#[cfg(test)]
thread_local! { static COMMAND_UNLOCK_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

/// Read the previous resolved identities without resolving or touching caches.
pub(super) fn previous_identities(
    text: Option<&str>,
    root: &Path,
) -> Result<(
    Vec<super::PackageIdentity>,
    std::collections::HashMap<String, super::PackageIdentity>,
)> {
    let Some(text) = text else {
        return Ok(Default::default());
    };
    let lock: Lock = toml::from_str(text)?;
    let identities: std::collections::HashMap<_, _> = lock
        .packages
        .iter()
        .map(|p| {
            let source = match &p.source {
                Source::Path { path } => {
                    let mut normalized = PathBuf::new();
                    for c in root.join(path).components() {
                        if c == std::path::Component::ParentDir {
                            normalized.pop();
                        } else {
                            normalized.push(c);
                        }
                    }
                    PackageSourceIdentity::Path { path: normalized }
                }
                Source::Git { url } => PackageSourceIdentity::Git { url: url.clone() },
                Source::GitSubdirectory { url, path } => PackageSourceIdentity::GitSubdirectory {
                    url: url.clone(),
                    path: path.clone(),
                },
            };
            (
                p.id.as_str(),
                super::PackageIdentity {
                    name: p.name.clone(),
                    version: p.version.clone(),
                    revision: p.revision.clone(),
                    source,
                },
            )
        })
        .collect();
    let direct = lock
        .packages
        .iter()
        .find(|p| p.id == lock.root.package)
        .into_iter()
        .flat_map(|p| &p.dependencies)
        .filter_map(|d| {
            identities
                .get(d.package.as_str())
                .map(|p| (d.alias.clone(), p.clone()))
        })
        .collect();
    Ok((
        identities
            .into_iter()
            .filter(|(id, _)| *id != lock.root.package)
            .map(|(_, p)| p)
            .collect(),
        direct,
    ))
}

fn resolve_native_lock(
    root: &Path,
    offline: bool,
) -> Result<Option<crate::toolchain::native::NativeLock>> {
    let manifest = crate::project::ProjectManifest::load(&root.join("project.toml"))?;
    manifest
        .native
        .as_ref()
        .map(|native| {
            crate::toolchain::native::resolve(
                root,
                native,
                &target_lexicon::HOST.to_string(),
                offline,
            )
            .map(|plan| plan.lock)
        })
        .transpose()
}

#[cfg(test)]
mod review_input_tests {
    use super::*;

    #[test]
    fn unified_review_binds_native_manifest_without_changing_rust_only_identity() {
        use sha2::{Digest, Sha256};
        let mut project: crate::project::ProjectManifest =
            toml::from_str("[project]\nname='review_inputs'\nversion='0.1.0'\n").unwrap();
        let legacy = serde_json::to_vec(&(&project.rust_dependencies, "wrapper", "abi")).unwrap();
        let rust_only = rust_input_hash(&project, "wrapper", "abi").unwrap();
        assert_eq!(
            rust_only,
            format!("{:x}", crate::hex::Hex(&Sha256::digest(legacy)))
        );
        let native = serde_json::json!({
            "roots": ["math"], "reproducible": true,
            "libraries": {"math": {
                "name": "math", "version": "1", "license": "MIT", "provenance": "local",
                "dependencies": [], "targets": {"x86_64-unknown-linux-gnu": {
                    "source": {"kind": "local", "path": "native"},
                    "digest": "a".repeat(64), "architecture": "x86_64", "abi": "C",
                    "abi-version": "1", "linkage": "static", "inputs": [],
                    "header-roots": [], "adapter-roots": []
                }}
            }}
        });
        project.native = Some(serde_json::from_value(native.clone()).unwrap());
        let reviewed = rust_input_hash(&project, "wrapper", "abi").unwrap();
        assert_ne!(reviewed, rust_only);
        for (pointer, replacement) in [
            ("/libraries/math/version", serde_json::json!("2")),
            (
                "/libraries/math/targets/x86_64-unknown-linux-gnu/digest",
                serde_json::json!("b".repeat(64)),
            ),
            (
                "/libraries/math/targets/x86_64-unknown-linux-gnu/abi-version",
                serde_json::json!("2"),
            ),
            (
                "/libraries/math/targets/x86_64-unknown-linux-gnu/source/path",
                serde_json::json!("other"),
            ),
            (
                "/libraries/math/targets/x86_64-unknown-linux-gnu/adapter-roots",
                serde_json::json!(["adapter"]),
            ),
            (
                "/libraries/math/targets/x86_64-unknown-linux-gnu/inputs",
                serde_json::json!([{"kind":"system","value":"math"}]),
            ),
            ("/reproducible", serde_json::json!(false)),
            ("/roots", serde_json::json!([])),
        ] {
            let mut edited = native.clone();
            *edited.pointer_mut(pointer).unwrap() = replacement;
            project.native = Some(serde_json::from_value(edited).unwrap());
            assert_ne!(
                reviewed,
                rust_input_hash(&project, "wrapper", "abi").unwrap(),
                "{pointer}"
            );
        }
    }
}
