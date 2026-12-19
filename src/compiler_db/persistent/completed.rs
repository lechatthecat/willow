//! Completed compiler checks retain diagnostics and observed inputs, not a
//! frontend. Source and import resolution freshness is checked on every reuse.
use super::*;
use crate::compiler_db::captured::{self, PublicationReads};
use crate::diagnostics::{Diagnostic, source_map::SourceLookup};
use crate::semantic::verification::service;
use std::collections::BTreeMap;

const LIMIT: u64 = 32 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
pub(crate) struct Observations {
    consistent: bool,
    pub(crate) service: service::Receipt,
    pub(super) sources: BTreeMap<PathBuf, String>,
    #[serde(with = "probe_entries")]
    probes: BTreeMap<(PathBuf, bool), Probe>,
}
impl Default for Observations {
    fn default() -> Self {
        Self {
            consistent: true,
            service: service::Receipt::unavailable(),
            sources: BTreeMap::new(),
            probes: BTreeMap::new(),
        }
    }
}
pub(crate) struct SourceChange {
    pub(crate) path: PathBuf,
    pub(crate) text: String,
    pub(crate) fingerprint: String,
}
// A content hash proves what was read, but a later dependency can block
// while an already hashed file changes. Keep only version stamps, not an
// open descriptor or a second copy of every source, through the final guard.
#[derive(PartialEq, Eq)]
struct SourceVersion {
    len: u64,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
    #[cfg(windows)]
    created: u64,
}
impl SourceVersion {
    fn read(path: &Path) -> std::io::Result<Self> {
        PublicationReads::check()?;
        let file = std::fs::metadata(path)?;
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        #[cfg(windows)]
        use std::os::windows::fs::MetadataExt;
        Ok(Self {
            len: file.len(),
            modified: file.modified()?,
            #[cfg(unix)]
            identity: (file.dev(), file.ino(), file.ctime(), file.ctime_nsec()),
            #[cfg(windows)]
            created: file.creation_time(),
        })
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static BEFORE_ENTRY: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
}
fn source_digest(bytes: &[u8]) -> Result<String> {
    if !PublicationReads::active() {
        return Ok(digest(bytes));
    }
    let mut hash = Sha256::new();
    for chunk in bytes.chunks(16 * 1024) {
        PublicationReads::check()?;
        hash.update(chunk);
    }
    Ok(format!("{:x}", crate::hex::Hex(&hash.finalize())))
}

impl Observations {
    pub(in crate::compiler_db) fn validate_candidate(
        &self,
        entry: &Path,
        expected: &BTreeMap<PathBuf, String>,
        read: fn(PathBuf) -> std::io::Result<captured::FileInput>,
        finish: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        anyhow::ensure!(
            self.sources.contains_key(entry),
            "missing entry observation"
        );
        let versions = self
            .sources
            .keys()
            .map(|path| SourceVersion::read(path))
            .collect::<std::io::Result<Vec<_>>>()?;
        // The entry was supplied by the caller at request start. Re-read
        // its actual bytes after blocking dependency reads, without building
        // another line map or retaining the changed bodies a second time.
        let mut bytes = self
            .match_dependencies(entry, expected, read)?
            .context("source dependencies changed before publication")?;
        #[cfg(test)]
        if let Some(action) = BEFORE_ENTRY.take() {
            action();
        }
        let fresh = read(entry.to_owned())?.source;
        bytes += fresh.len();
        anyhow::ensure!(
            Some(&source_digest(fresh.as_bytes())?)
                == expected.get(entry).or_else(|| self.sources.get(entry))
                && expected
                    .iter()
                    .all(|(path, value)| self.sources.get(path).is_some_and(|old| old != value)),
            "candidate source revision changed before publication"
        );
        finish()?;
        // Include paths that did not exist when the import was resolved.
        // They have no source stamp and may now shadow a selected module.
        anyhow::ensure!(
            self.resolution_current()?,
            "import resolution changed during validation"
        );
        for (path, before) in self.sources.keys().zip(versions) {
            anyhow::ensure!(
                SourceVersion::read(path)? == before,
                "source changed during validation"
            );
        }
        crate::query_stats::query_cache(|| {
            serde_json::json!({"source_guard":{"files":self.sources.len(), "bytes":bytes, "resolution_probes":self.probes.len(), "version_checks":self.sources.len()*2}}).to_string()
        });
        Ok(())
    }

    fn resolution_current(&self) -> Result<bool> {
        for ((path, file), expected) in &self.probes {
            PublicationReads::check()?;
            if Probe::read(path, *file) != *expected {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Shared by disk admission and the final, possibly edited inventory.
    fn match_dependencies(
        &self,
        entry: &Path,
        changed: &BTreeMap<PathBuf, String>,
        read: fn(PathBuf) -> std::io::Result<captured::FileInput>,
    ) -> Result<Option<usize>> {
        if !self.consistent {
            return Ok(None);
        }
        let mut bytes = 0;
        for (path, original) in &self.sources {
            if path == entry {
                continue;
            }
            let current = read(path.clone())?.source;
            if source_digest(current.as_bytes())? != *changed.get(path).unwrap_or(original) {
                return Ok(None);
            }
            bytes += current.len();
        }
        Ok(Some(bytes))
    }

    /// Hash the ordered source inventory as observed during compilation.
    /// The receiver substitutes the proposed change into its accepted inventory.
    pub(crate) fn source_identity(&self, change: Option<&SourceChange>) -> Result<String> {
        anyhow::ensure!(self.consistent, "inconsistent source reads");
        let mut hash = sha2::Sha256::new();
        hash.update(b"willow/source-and-discovery/v2");
        for ((path, file), probe) in &self.probes {
            PublicationReads::check()?;
            hash.update([u8::from(*file), u8::from(probe.present)]);
            for p in [Some(path), probe.canonical.as_ref()] {
                let bytes = p.map_or(&[][..], |p| p.as_os_str().as_encoded_bytes());
                hash.update(bytes.len().to_le_bytes());
                hash.update(bytes);
            }
        }
        hash.update(self.sources.len().to_le_bytes());
        for (path, value) in &self.sources {
            PublicationReads::check()?;
            let key = path.as_os_str().as_encoded_bytes();
            hash.update(key.len().to_le_bytes());
            hash.update(key);
            hash.update(
                change
                    .filter(|c| c.path == *path)
                    .map_or(value, |c| &c.fingerprint),
            );
        }
        Ok(format!("{:x}", crate::hex::Hex(&hash.finalize())))
    }

    /// Freshness is the only project-wide work on a retained check. Return
    /// changed bytes separately; callers do not replay semantic records here.
    pub(crate) fn refresh(&self, entry: &Path, source: &str) -> Result<Option<Vec<SourceChange>>> {
        if !self.consistent {
            return Ok(None);
        }
        let mut changed = Vec::new();
        let single = PublicationReads::active();
        let mut bytes = 0;
        let mut entry_hash = source_digest(source.as_bytes())?;
        for (path, expected) in &self.sources {
            let (current, fingerprint) = if path == entry {
                (
                    std::borrow::Cow::Borrowed(source),
                    std::mem::take(&mut entry_hash),
                )
            } else {
                // Any intermediate import can retire a transitive input.
                let file = captured::FileInput::read_optional(path.clone())?;
                let hash = source_digest(file.source.as_bytes())?;
                (std::borrow::Cow::Owned(file.source), hash)
            };
            bytes += current.len();
            if fingerprint != *expected {
                if single && !changed.is_empty() {
                    return Ok(None);
                }
                changed.push(SourceChange {
                    path: path.clone(),
                    text: current.into_owned(),
                    fingerprint,
                });
            }
        }
        if !self.resolution_current()? {
            return Ok(None);
        }
        crate::query_stats::query_cache(|| {
            let work = serde_json::json!({"files": self.sources.len(), "bytes": bytes, "resolution_probes": self.probes.len()});
            serde_json::json!({"resident_check": true, "source_inspection":work, "changed_sources": changed.len()}).to_string()
        });
        Ok(Some(changed))
    }

    pub(crate) fn fingerprint(&self, path: &Path) -> Option<&str> {
        self.sources.get(path).map(String::as_str)
    }

    pub(crate) fn replace_source(&mut self, path: PathBuf, fingerprint: String) {
        self.sources.insert(path, fingerprint);
    }
}
#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Probe {
    present: bool,
    canonical: Option<PathBuf>,
}
impl Probe {
    fn read(path: &Path, file: bool) -> Self {
        Self {
            present: if file { path.is_file() } else { path.exists() },
            canonical: std::fs::canonicalize(path).ok(),
        }
    }
}
thread_local! {
    static OBSERVED: RefCell<Option<Observations>> = const { RefCell::new(None) };
}
pub(crate) fn record_source(path: &Path, source: &str) {
    OBSERVED.with_borrow_mut(|current| {
        if let Some(current) = current {
            let value = digest(source.as_bytes());
            if let Some(previous) = current.sources.insert(path.to_owned(), value.clone()) {
                current.consistent &= previous == value;
            }
        }
    });
}
pub(crate) fn probe(path: &Path, file: bool) -> bool {
    OBSERVED.with_borrow_mut(|current| {
        if let Some(current) = current {
            let value = Probe::read(path, file);
            let present = value.present;
            if let Some(previous) = current.probes.get(&(path.to_owned(), file)) {
                current.consistent &= previous == &value;
            }
            current.probes.insert((path.to_owned(), file), value);
            present
        } else if file {
            path.is_file()
        } else {
            path.exists()
        }
    })
}
pub(crate) struct Trace(Option<Option<Observations>>, service::Guard);
impl Trace {
    pub(crate) fn enter(map: &SourceMap) -> Self {
        let previous = OBSERVED.replace(Some(Observations::default()));
        record_source(Path::new(&map.path), &map.source);
        Self(Some(previous), service::Scope::begin())
    }
    pub(crate) fn receipt(&self) -> service::Receipt {
        self.1.scope.receipt()
    }
    pub(crate) fn stable(
        &self,
        request: &Request,
        inputs: &CompilerInputs,
        map: &SourceMap,
        overview: bool,
    ) -> bool {
        // Reading a file normally records it in the active trace. A final
        // guard must compare against the frozen evidence without extending it.
        let frozen = OBSERVED.take();
        let valid = frozen.as_ref().is_some_and(|obs| {
            let receipt = self.receipt();
            request
                .guard(
                    inputs,
                    map,
                    obs,
                    &BTreeMap::new(),
                    overview,
                    Admission::Fresh(&receipt),
                )
                .unwrap_or(false)
        });
        OBSERVED.set(frozen);
        valid
    }
    pub(crate) fn finish(mut self) -> Observations {
        let mut observed = OBSERVED
            .replace(self.0.take().expect("active trace"))
            .expect("active observations");
        observed.service = self.1.scope.receipt();
        observed
    }
}
impl Drop for Trace {
    fn drop(&mut self) {
        if let Some(previous) = self.0.take() {
            OBSERVED.replace(previous);
        }
    }
}

// Keep the offset index once per referenced source. Replaying a warning
// must not rebuild and clone all the source maps on every warm request.
#[derive(Clone)]
pub(crate) struct DiagnosticSource(std::rc::Rc<SourceMap>);

#[derive(Serialize, Deserialize)]
struct SourceData<S> {
    file: FileId,
    path: S,
    display: Option<S>,
    source: S,
}
impl Serialize for DiagnosticSource {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        SourceData {
            file: self.0.file_id,
            path: &self.0.path,
            display: self.0.display.as_ref(),
            source: &self.0.source,
        }
        .serialize(s)
    }
}
impl<'de> Deserialize<'de> for DiagnosticSource {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let data = SourceData::<String>::deserialize(d)?;
        let mut map = SourceMap::with_file_id(data.file, data.path, data.source);
        map.display = data.display;
        Ok(Self(std::rc::Rc::new(map)))
    }
}
struct DisplaySources<'a> {
    entry: &'a SourceMap,
    files: &'a BTreeMap<FileId, DiagnosticSource>,
}
impl SourceLookup for DisplaySources<'_> {
    fn get(&self, id: FileId) -> Option<&SourceMap> {
        if id == self.entry.file_id {
            Some(self.entry)
        } else {
            self.files.get(&id).map(|s| s.0.as_ref())
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Recorded {
    pub(crate) diagnostics: Vec<Diagnostic>,
    pub(crate) sources: BTreeMap<FileId, DiagnosticSource>,
}
impl Recorded {
    pub(crate) fn set_source(&mut self, file: FileId, path: &Path, text: &str) {
        if file != FileId::ENTRY {
            self.sources.insert(
                file,
                DiagnosticSource(std::rc::Rc::new(SourceMap::with_file_id(
                    file,
                    path.to_string_lossy(),
                    text,
                ))),
            );
        }
    }
    pub(crate) fn emit(&self, map: &SourceMap, emitter: &mut dyn DiagnosticEmitter) -> Result<()> {
        if !self.diagnostics.is_empty() {
            let sources = DisplaySources {
                entry: map,
                files: &self.sources,
            };
            for diagnostic in &self.diagnostics {
                emitter.emit(diagnostic, &sources)?;
            }
        }
        crate::query_stats::query_cache(|| {
            serde_json::json!({"output": {"diagnostics": self.diagnostics.len()}}).to_string()
        });
        Ok(())
    }
}
#[derive(Default)]
pub(crate) struct Recording {
    recorded: Recorded,
}
impl Recording {
    pub(crate) fn buffered() -> Self {
        Self::default()
    }
    pub(crate) fn finish(self) -> Recorded {
        self.recorded
    }
}
impl DiagnosticEmitter for Recording {
    fn emit(&mut self, diagnostic: &Diagnostic, sources: &dyn SourceLookup) -> std::io::Result<()> {
        for file in diagnostic
            .labels
            .iter()
            .map(|l| l.span.file_id)
            .chain(diagnostic.fix_suggestions.iter().map(|f| f.span.file_id))
        {
            if file != FileId::ENTRY
                && let Some(source) = sources.get(file)
            {
                self.recorded.sources.entry(file).or_insert_with(|| {
                    let mut map = source.clone();
                    map.display = sources
                        .display_path(file)
                        .filter(|display| *display != source.path)
                        .map(str::to_owned);
                    DiagnosticSource(std::rc::Rc::new(map))
                });
            }
        }
        self.recorded.diagnostics.push(diagnostic.clone());
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct Completed {
    key: CacheKey,
    modules: BTreeMap<String, PathBuf>,
    observations: Observations,
    output: Recorded,
    #[serde(default)]
    effects: Option<String>,
}
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Request {
    key: CacheKey,
    modules: BTreeMap<String, PathBuf>,
    path: PathBuf,
}
pub(crate) enum Replay {
    Hit,
    Miss,
    Changed,
}
/// Resolution is part of the request, even when two spellings share a
/// canonical cache slot. Resolve again in OS order after any blocking probe.
pub(crate) fn entry_current(access: &str, selected: &Path) -> bool {
    std::fs::canonicalize(access).is_ok_and(|path| path == selected)
}
/// Only a trace just produced by the authoritative frontend names
/// mandatory inputs. Old inventories (including edits) may contain
/// retired paths and must never wait for a pipe writer.
pub(crate) enum Admission<'a> {
    Fresh(&'a service::Receipt),
    Candidate(&'a service::Receipt),
    Reuse(&'a service::Receipt),
    Producer(&'a dyn Fn() -> bool),
    // Discarded attempts have no outputs to accept.
    NoProof,
}

impl Request {
    /// The opening inventory admits a speculative lookup. Never use its
    /// buffered entry text as evidence at acceptance, even without a solver.
    /// Recheck the project layout after reading the source inventory: opening
    /// a source can itself block while a new module or alias appears.
    pub(crate) fn guard(
        &self,
        inputs: &CompilerInputs,
        map: &SourceMap,
        observed: &Observations,
        expected: &BTreeMap<PathBuf, String>,
        overview: bool,
        admission: Admission<'_>,
    ) -> Result<bool> {
        // Invalid service evidence permits re-verification. A changed
        // project requires discarding the entire speculative request.
        let read = match admission {
            Admission::Fresh(_) => captured::FileInput::read,
            _ => captured::FileInput::read_optional,
        };
        let mut current = false;
        observed.validate_candidate(self.entry(), expected, read, || {
            anyhow::ensure!(
                CacheKey::new(inputs, self.entry())? == self.key,
                "configuration changed"
            );
            current = match admission {
                Admission::Producer(confirm) => confirm(),
                Admission::Reuse(receipt) => receipt.reusable() && receipt.current(),
                Admission::Fresh(receipt) | Admission::Candidate(receipt) => receipt.current(),
                Admission::NoProof => true,
            };
            if let Some(project) = inputs.query_cache_root.as_deref() {
                let (project, root) = crate::discovery_roots(inputs, project, &inputs.project_root);
                let modules = if captured::PublicationReads::active() {
                    crate::package::discover_sources_checked(&project, &root, overview, || {
                        #[cfg(test)]
                        captured::expire_on_visit(&captured::DISCOVERY_VISITS);
                        captured::PublicationReads::check()
                    })?
                } else if overview {
                    crate::package::discover_sources_for_overview(&project, &root)?
                } else {
                    crate::package::discover_sources(&project, &root)?
                };
                anyhow::ensure!(modules == self.modules, "discovery changed");
            }
            anyhow::ensure!(
                entry_current(map.shown_path(), self.entry()),
                "entry binding changed"
            );
            Ok(())
        })?;
        Ok(current)
    }

    pub(crate) fn entry(&self) -> &Path {
        &self.key.entry
    }
    pub(crate) fn compile_key(&self) -> Result<String> {
        // This can be the owner's existing (unbounded) foreground key.
        // Reject it before JSON expands byte vectors into decimal arrays.
        let mut budget = PublicationReads::CONFIG_LIMIT;
        for part in &self.key.configuration {
            PublicationReads::check()?;
            budget = budget
                .checked_sub(part.len().max(1))
                .context("oversized publication configuration")?;
        }
        let mut hash = Sha256::new();
        let mut encoded = 5 * PublicationReads::CONFIG_LIMIT;
        PublicationReads::serialize(&self.key, &mut encoded, |bytes| hash.update(bytes))?;
        Ok(format!("{:x}", crate::hex::Hex(&hash.finalize())))
    }

    pub(crate) fn bind_cache(&mut self, domain: &Path) {
        self.path = domain.join("completed-check.json");
    }
    pub(crate) fn new(inputs: &CompilerInputs, map: &SourceMap) -> Option<Self> {
        if super::bypassed()
            || !willow_abi::settings::query_cache()
            || inputs.verification
            || inputs.capture_analysis
            || inputs.options.sandbox_rust.is_some()
            || inputs
                .query_cache_root
                .as_ref()
                .is_some_and(|root| root.join("rust-review.toml").exists())
        {
            return None;
        }
        Self::observe(inputs, map)
    }
    // Bypassing replay on a retry must not bypass final input validation.
    pub(crate) fn observe(inputs: &CompilerInputs, map: &SourceMap) -> Option<Self> {
        let entry = Path::new(&map.path);
        let key = CacheKey::new(inputs, entry).ok()?;
        let root = inputs
            .query_cache_root
            .as_deref()
            .unwrap_or(&inputs.project_root);
        Some(Self {
            key,
            modules: inputs.check_modules.clone(),
            path: cache_path(root, entry).with_file_name("completed-check.json"),
        })
    }
    fn load(&self, map: &SourceMap) -> Result<Option<(Completed, usize)>> {
        use std::io::Read;
        let mut bytes = Vec::new();
        crate::regular_file::open(&self.path)?
            .0
            .take(LIMIT + 1)
            .read_to_end(&mut bytes)?;
        anyhow::ensure!(
            bytes.len() as u64 <= LIMIT && bytes.len() > 65,
            "invalid completed check size"
        );
        anyhow::ensure!(
            bytes[64] == b'\n' && digest(&bytes[65..]).as_bytes() == &bytes[..64],
            "invalid completed check checksum"
        );
        let completed: Completed = serde_json::from_slice(&bytes[65..])?;
        if !completed.observations.service.reusable()
            || !completed.observations.consistent
            || completed.key != self.key
            || completed.modules != self.modules
            || !completed.observations.sources.contains_key(&self.key.entry)
        {
            return Ok(None);
        }
        // A changed entry can retire imports. Do not open an obsolete
        // dependency before deciding that this checkpoint already missed.
        if completed.observations.fingerprint(self.entry()) != Some(&digest(map.source.as_bytes()))
        {
            return Ok(None);
        }
        let Some(dependencies) = completed.observations.match_dependencies(
            self.entry(),
            &BTreeMap::new(),
            captured::FileInput::read_optional,
        )?
        else {
            return Ok(None);
        };
        if !completed.observations.resolution_current()? {
            return Ok(None);
        }
        let source_bytes = map.source.len() + dependencies;
        Ok(Some((completed, source_bytes)))
    }
    fn admit(
        &self,
        inputs: &CompilerInputs,
        map: &SourceMap,
        completed: &Completed,
        source_bytes: usize,
        overview: bool,
    ) -> Replay {
        let observed = &completed.observations;
        match self.guard(
            inputs,
            map,
            observed,
            &BTreeMap::new(),
            overview,
            Admission::Reuse(&observed.service),
        ) {
            Err(_) => return Replay::Changed,
            Ok(false) => return Replay::Miss,
            Ok(true) => {}
        }
        crate::query_stats::query_cache(|| {
            serde_json::json!({
            "completed_check": true,
            "source_inspection": { "files": observed.sources.len(), "bytes": source_bytes, "resolution_probes": observed.probes.len() },
            "cache_restoration": { "diagnostics": completed.output.diagnostics.len(), "semantic_records": 0 },
            "semantic_analysis": { "queries": 0, "effect_summaries": 0 }
        }).to_string()
        });
        Replay::Hit
    }
    pub(crate) fn replay(
        &self,
        inputs: &CompilerInputs,
        map: &SourceMap,
        emitter: &mut dyn DiagnosticEmitter,
    ) -> Result<Replay> {
        let Ok(Some((completed, source_bytes))) = self.load(map) else {
            return Ok(Replay::Miss);
        };
        let admission = self.admit(inputs, map, &completed, source_bytes, false);
        if matches!(admission, Replay::Hit) {
            completed.output.emit(map, emitter)?;
        }
        Ok(admission)
    }
    pub(crate) fn effects(
        &self,
        inputs: &CompilerInputs,
        map: &SourceMap,
        selector: &str,
        access: &str,
        emitter: &mut dyn DiagnosticEmitter,
    ) -> Result<Option<crate::ai::direct::DirectSession>> {
        let Ok(Some((completed, source_bytes))) = self.load(map) else {
            return Ok(None);
        };
        let Some(revision) = &completed.effects else {
            return Ok(None);
        };
        let Ok(session) = crate::ai::effect_cache::load(
            &self.path.with_file_name("completed-effects.cache"),
            revision,
            selector,
        ) else {
            return Ok(None);
        };
        if !matches!(
            self.admit(inputs, map, &completed, source_bytes, true),
            Replay::Hit
        ) || !entry_current(access, self.entry())
        {
            return Ok(None);
        }
        completed.output.emit(map, emitter)?;
        Ok(Some(session))
    }
    pub(crate) fn projection(&self) -> crate::ai::effect_cache::Projection {
        super::projection::load(
            &self.path.with_file_name("completed-projection.cache"),
            &self.key,
        )
        .unwrap_or_else(|error| {
            crate::query_stats::query_cache(|| {
                serde_json::json!({"projection_cache_miss": error.to_string()}).to_string()
            });
            Default::default()
        })
    }
    pub(crate) fn prepare_effects(
        &self,
        frontend: &Frontend,
        entry: &Path,
        source: &str,
        project: Option<&Path>,
        projection: crate::ai::effect_cache::Projection,
    ) -> Option<crate::ai::effect_cache::Prepared> {
        crate::ai::effect_cache::prepare(frontend, entry, source, project, projection)
            .map_err(|error| {
                crate::query_stats::query_cache(|| {
                    serde_json::json!({"projection_capture_skipped": error.to_string()}).to_string()
                })
            })
            .ok()
    }
    /// A live owner needs only query summaries for other read-only clients.
    /// Executable body/declaration state is already retained in its database;
    /// serializing another full analysis/projection copy would duplicate it.
    pub(crate) fn save_owned(
        &self,
        observations: &Observations,
        output: &Recorded,
        snapshot: Option<&crate::ai::effect_cache::Resident>,
    ) {
        let result = (|| -> Result<()> {
            anyhow::ensure!(
                observations.consistent
                    && observations.service.reusable()
                    && observations.sources.contains_key(&self.key.entry),
                "inconsistent source observations"
            );
            let effects = snapshot.and_then(|snapshot| {
                snapshot
                    .save(&self.path.with_file_name("completed-effects.cache"))
                    .ok()
                    .map(|()| snapshot.revision().to_owned())
            });
            if effects.is_none() {
                match std::fs::remove_file(self.path.with_file_name("completed-effects.cache")) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
            #[derive(Serialize)]
            struct Completion<'a> {
                key: &'a CacheKey,
                modules: &'a BTreeMap<String, PathBuf>,
                observations: &'a Observations,
                output: &'a Recorded,
                effects: Option<String>,
            }
            let payload = serde_json::to_vec(&Completion {
                key: &self.key,
                modules: &self.modules,
                observations,
                output,
                effects,
            })?;
            anyhow::ensure!(
                payload.len() as u64 + 65 <= LIMIT,
                "completed check size limit"
            );
            let mut bytes = digest(&payload).into_bytes();
            bytes.push(b'\n');
            bytes.extend(payload);
            std::fs::create_dir_all(self.path.parent().context("completed check parent")?)?;
            replace_cache(&self.path, &bytes)?;
            for name in [
                "analysis.cache",
                "completed-projection.cache",
                "admission.json",
            ] {
                match std::fs::remove_file(self.path.with_file_name(name)) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
            Ok(())
        })();
        if let Err(error) = result {
            crate::query_stats::query_cache(|| {
                serde_json::json!({"owned_summary_write_skipped": error.to_string()}).to_string()
            });
        }
    }
    pub(crate) fn retire_owned_checkpoint(&self) {
        // The live records are authoritative after an edit. Retire the two
        // immutable cold checkpoints once, rather than retaining stale files or
        // serializing the whole accepted database on every body publication.
        for path in [
            &self.path,
            &self.path.with_file_name("completed-effects.cache"),
        ] {
            if let Err(error) = std::fs::remove_file(path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                crate::query_stats::query_cache(|| {
                    format!("owned checkpoint retirement skipped: {error}")
                });
            }
        }
    }
    pub(crate) fn save(
        self,
        observations: Observations,
        output: Recorded,
        snapshot: Option<crate::ai::effect_cache::Prepared>,
    ) {
        let result = (|| -> Result<()> {
            // A successful check always observes its entry. Never publish an
            // empty observation set after a cancelled or nested capture.
            anyhow::ensure!(
                observations.consistent
                    && observations.service.reusable()
                    && observations.sources.contains_key(&self.key.entry),
                "inconsistent source observations"
            );
            std::fs::create_dir_all(self.path.parent().context("completed check parent")?)?;
            if let Some(snapshot) = &snapshot
                && let Err(error) = super::projection::save(
                    &self.path.with_file_name("completed-projection.cache"),
                    &self.key,
                    &observations,
                    snapshot,
                )
            {
                crate::query_stats::query_cache(|| {
                    serde_json::json!({"projection_write_skipped": error.to_string()}).to_string()
                });
            }
            let effects = snapshot.and_then(|snapshot| {
                crate::ai::effect_cache::save(
                    &self.path.with_file_name("completed-effects.cache"),
                    snapshot,
                )
                .ok()
                .flatten()
            });
            let payload = serde_json::to_vec(&Completed {
                key: self.key,
                modules: self.modules,
                observations,
                output,
                effects,
            })?;
            anyhow::ensure!(
                payload.len() as u64 + 65 <= LIMIT,
                "completed check size limit"
            );
            let mut bytes = digest(&payload).into_bytes();
            bytes.push(b'\n');
            bytes.extend(payload);
            std::fs::create_dir_all(self.path.parent().context("completed check parent")?)?;
            replace_cache(&self.path, &bytes)
        })();
        if let Err(error) = result {
            crate::query_stats::query_cache(|| {
                serde_json::json!({"completed_check_write_skipped": error.to_string()}).to_string()
            });
        }
    }
}

mod probe_entries {
    use super::*;
    pub(super) fn serialize<S: serde::Serializer>(
        entries: &BTreeMap<(PathBuf, bool), Probe>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(entries.iter())
    }
    pub(super) fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BTreeMap<(PathBuf, bool), Probe>, D::Error> {
        let entries = Vec::<((PathBuf, bool), Probe)>::deserialize(deserializer)?;
        let length = entries.len();
        let result: BTreeMap<_, _> = entries.into_iter().collect();
        if result.len() != length {
            return Err(serde::de::Error::custom("duplicate resolution probe"));
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::{ErrorCode, Label, Severity, Span};
    fn root(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("willow-completed-{name}-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        // Entries are observed by resolved path; macOS reaches temp through
        // the /var symlink.
        std::fs::canonicalize(root).unwrap()
    }
    fn request(root: &Path, map: &SourceMap) -> Request {
        Request {
            key: CacheKey::new(
                &CompilerInputs::native(crate::CompilerOptions::debug(), root.to_owned()),
                Path::new(&map.path),
            )
            .unwrap(),
            modules: BTreeMap::new(),
            path: root.join("completed.json"),
        }
    }
    #[test]
    fn publication_key_matches_normal_serialization_and_declines_large_retained_keys() {
        let root = root("key-budget");
        let map = SourceMap::new(root.join("main.wi").to_str().unwrap(), "fn main(){}");
        let mut request = request(&root, &map);
        assert_eq!(
            request.compile_key().unwrap(),
            crate::ai::hash_serialized(&request.key).unwrap()
        );
        request
            .key
            .configuration
            .push(vec![255; PublicationReads::CONFIG_LIMIT]);
        assert!(request.compile_key().is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn completed_check_rejects_special_configuration_at_final_validation() {
        // macOS limits socket paths to 104 bytes; the canonical temp root is long.
        let root = root("cfg");
        let entry = root.join("main.wi");
        let lock = root.join("project.lock");
        let text = "fn main(){}";
        std::fs::write(&entry, text).unwrap();
        std::fs::write(&lock, "# original").unwrap();
        let map = SourceMap::new(entry.to_str().unwrap(), text);
        let inputs = CompilerInputs::native(crate::CompilerOptions::debug(), root.clone());
        let request = request(&root, &map);
        let mut observed = Observations::default();
        observed.replace_source(entry, digest(text.as_bytes()));
        let validate = || {
            request.guard(
                &inputs,
                &map,
                &observed,
                &BTreeMap::new(),
                false,
                Admission::NoProof,
            )
        };
        assert!(validate().unwrap());
        let changed = lock.clone();
        BEFORE_ENTRY.set(Some(Box::new(move || {
            std::fs::remove_file(&changed).unwrap();
            std::os::unix::net::UnixListener::bind(changed).unwrap();
        })));
        assert!(validate().is_err());
        std::fs::remove_file(&lock).unwrap();
        std::fs::write(&lock, "# original").unwrap();
        assert!(validate().unwrap());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn completed_check_versions_cover_every_source_until_final_admission() {
        let root = root("interval");
        let entry = root.join("main.wi");
        let other = root.join("early.wi");
        let mut observed = Observations::default();
        for path in [&entry, &other] {
            observed.replace_source(path.clone(), digest(b"original"));
        }
        for changed in [&entry, &other] {
            for path in [&entry, &other] {
                std::fs::write(path, "original").unwrap();
            }
            let validate = || {
                observed.validate_candidate(
                    &entry,
                    &BTreeMap::new(),
                    captured::FileInput::read_optional,
                    || Ok(()),
                )
            };
            validate().unwrap();
            let result = observed.validate_candidate(
                &entry,
                &BTreeMap::new(),
                captured::FileInput::read_optional,
                || {
                    std::fs::write(changed, "longer changed content")?;
                    Ok(())
                },
            );
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("during validation")
            );
            assert!(validate().is_err());
            std::fs::write(changed, "original").unwrap();
            validate().unwrap();
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn completed_check_reuses_only_fresh_observed_inputs() {
        let root = root("freshness");
        let entry = root.join("main.wi");
        let dependency = root.join("dep.wi");
        let candidate = root.join("dep.rs");
        std::fs::write(&entry, "fn main() {}").unwrap();
        std::fs::write(&dependency, "fn f() -> i64 { return 1; }").unwrap();
        let map = SourceMap::new(
            entry.to_str().unwrap(),
            std::fs::read_to_string(&entry).unwrap(),
        );
        let trace = Trace::enter(&map);
        super::super::super::captured::FileInput::read(dependency.clone()).unwrap();
        assert!(!probe(&candidate, true));
        request(&root, &map).save(trace.finish(), Recorded::default(), None);
        assert!(request(&root, &map).load(&map).unwrap().is_some());
        std::fs::write(&dependency, "fn f() -> i64 { return 2; }").unwrap();
        assert!(request(&root, &map).load(&map).unwrap().is_none());
        std::fs::write(&dependency, "fn f() -> i64 { return 1; }").unwrap();
        std::fs::write(&candidate, "pub fn f() {}").unwrap();
        assert!(request(&root, &map).load(&map).unwrap().is_none());
        std::fs::remove_file(candidate).unwrap();
        let mut changed = request(&root, &map);
        changed.modules.insert("new".into(), root.join("new.wi"));
        assert!(changed.load(&map).unwrap().is_none());
        let mut changed = request(&root, &map);
        changed.key.compiler.push('x');
        assert!(changed.load(&map).unwrap().is_none());
        let mut bytes = std::fs::read(root.join("completed.json")).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        std::fs::write(root.join("completed.json"), bytes).unwrap();
        assert!(request(&root, &map).load(&map).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn completed_check_preserves_diagnostics_and_current_entry_display() {
        let root = root("diagnostics");
        let entry = root.join("main.wi");
        let mut map = SourceMap::new(
            entry.to_str().unwrap(),
            "fn main() {}
",
        );
        // Spelled by hand: a Windows verbatim (`\\?\`) root would drop the `.`
        // component on join and would not resolve it when kept.
        let separator = std::path::MAIN_SEPARATOR;
        let plain = root.to_str().unwrap().trim_start_matches(r"\\?\");
        let original = format!("{plain}{separator}.{separator}main.wi");
        let current = entry.to_string_lossy().into_owned();
        assert_ne!(original, current);
        map.display = Some(original.clone());
        std::fs::write(&entry, &map.source).unwrap();
        struct Sink(Vec<(Diagnostic, String)>);
        impl DiagnosticEmitter for Sink {
            fn emit(
                &mut self,
                diagnostic: &Diagnostic,
                sources: &dyn SourceLookup,
            ) -> std::io::Result<()> {
                self.0.push((
                    diagnostic.clone(),
                    sources.display_path(FileId::ENTRY).unwrap().into(),
                ));
                Ok(())
            }
        }
        let mut sink = Sink(Vec::new());
        let mut recording = Recording::buffered();
        let diagnostic = Diagnostic::new(Severity::Warning, ErrorCode::W2003, "unused import")
            .with_label(Label::primary(Span::new(0, 2, 1, 1), "here"));
        recording.emit(&diagnostic, &map).unwrap();
        let output = recording.finish();
        output.emit(&map, &mut sink).unwrap();
        let trace = Trace::enter(&map);
        request(&root, &map).save(trace.finish(), output, None);
        map.display = Some(root.join("missing.wi").to_string_lossy().into_owned());
        assert!(matches!(
            request(&root, &map)
                .replay(
                    &CompilerInputs::native(crate::CompilerOptions::debug(), root.clone()),
                    &map,
                    &mut sink
                )
                .unwrap(),
            Replay::Changed
        ));
        map.display = Some(current.clone());
        assert!(matches!(
            request(&root, &map)
                .replay(
                    &CompilerInputs::native(crate::CompilerOptions::debug(), root.clone()),
                    &map,
                    &mut sink
                )
                .unwrap(),
            Replay::Hit
        ));
        assert_eq!(
            sink.0,
            vec![(diagnostic.clone(), original), (diagnostic, current)]
        );
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn completed_check_nested_observations_restore_and_reject_races() {
        let map = SourceMap::new("/example.wi", "original");
        let outer = Trace::enter(&map);
        let inner = Trace::enter(&map);
        assert!(inner.finish().consistent);
        record_source(Path::new(&map.path), "changed");
        assert!(!outer.finish().consistent);
        OBSERVED.with_borrow(|observed| assert!(observed.is_none()));
        {
            let _trace = Trace::enter(&map);
        }
        OBSERVED.with_borrow(|observed| assert!(observed.is_none()));
    }
}
