//! Best-effort persistent compiler analysis. Final artifacts and linking are
//! deliberately outside this cache; every accepted revision runs the backend.
use super::{
    body::{BodyQueries, BodySnapshot},
    ids::BodyIndex,
    incremental::{SyntaxQueries, SyntaxSnapshot},
    inputs::CompilerInputs,
};
use crate::{
    Frontend,
    diagnostics::{DiagnosticEmitter, FileId, SourceMap},
    module::{
        UnitId,
        artifacts::{ArtifactStore, ParsedRecords, UnitArtifacts},
    },
    parser::ast::Program,
    semantic::ids::SymbolModule,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    cell::RefCell,
    path::{Path, PathBuf},
    rc::Rc,
};
use willow_abi::environment::Setting;

// Version 11 retains shared query payloads in their compact encoded form.
const FORMAT: u32 = 14;

pub(crate) mod completed;
mod packed_fields;
mod projection;
pub(crate) mod summary_store;
const MAX_BYTES: u64 = 512 * 1024 * 1024;
const ADMISSION_SOURCE_BYTES: usize = 16 * 1024 * 1024;
const AUTOMATIC_ADMISSION_BYTES: u64 = 16 * 1024;
type ModuleIdentity = (UnitId, PathBuf, Option<SymbolModule>);

thread_local! { static BYPASS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }
pub(crate) struct Bypass(bool);
impl Bypass {
    pub(crate) fn enter() -> Self {
        Self(BYPASS.with(|value| value.replace(true)))
    }
}
impl Drop for Bypass {
    fn drop(&mut self) {
        BYPASS.with(|value| value.set(self.0));
    }
}
pub(crate) fn bypassed() -> bool {
    BYPASS.with(std::cell::Cell::get)
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct CacheKey {
    format: u32,
    compiler: String,
    target: String,
    runtime_abi: u64,
    std_schema: String,
    configuration: Vec<Vec<u8>>,
    entry: PathBuf,
}
impl CacheKey {
    fn new(inputs: &CompilerInputs, entry: &Path) -> Result<Self> {
        Self::with_limit(inputs, entry, None)
    }

    fn with_limit(inputs: &CompilerInputs, entry: &Path, limit: Option<usize>) -> Result<Self> {
        let configuration = super::captured::configuration_with_limit(
            inputs,
            entry,
            Some(&inputs.project_root),
            limit,
        )?
        .into_iter()
        .map(|(_, value)| value.get::<Vec<u8>>().clone())
        .collect();
        Ok(Self {
            format: FORMAT,
            compiler: format!(
                "{}:{}",
                env!("CARGO_PKG_VERSION"),
                env!("WILLOW_COMPILER_SCHEMA_HASH")
            ),
            target: target_lexicon::HOST.to_string(),
            runtime_abi: willow_abi::fingerprint::ABI_HASH_64,
            std_schema: env!("WILLOW_STDLIB_SCHEMA_HASH").into(),
            configuration,
            entry: entry.to_owned(),
        })
    }
}

#[derive(Serialize, Deserialize)]
struct Admission {
    key: CacheKey,
    sources: Vec<super::incremental::admission::SourceFingerprint>,
}

/// Only transformed trees need their own payload. Ordinary parsed/expanded
/// artifacts refer to the immutable parse query in this same cache generation.
#[derive(Serialize, Deserialize)]
enum StoredProgram<P> {
    Query { query: PathBuf, checksum: String },
    Inline(P),
}
impl StoredProgram<Program> {
    fn restore(self, syntax: &SyntaxQueries) -> Result<Program> {
        match self {
            Self::Query { query, checksum } => syntax.shared_program_record(&query, &checksum),
            Self::Inline(program) => Ok(program),
        }
    }
}
fn store_program(
    syntax: &SyntaxQueries,
    file: FileId,
    program: Box<serde_json::value::RawValue>,
) -> Result<StoredProgram<Box<serde_json::value::RawValue>>> {
    Ok(match syntax.shared_program(file, &program)? {
        Some(query) => StoredProgram::Query {
            query,
            checksum: digest(program.get().as_bytes()),
        },
        None => StoredProgram::Inline(program),
    })
}

#[derive(Serialize, Deserialize)]
struct Snapshot<
    Records = Vec<(
        String,
        crate::semantic::type_checker::precheck::EncodedRecord,
    )>,
    Facts = [crate::semantic::type_checker::precheck::ClassBodyFacts; 2],
    ProgramRecord = Program,
    Bodies = BodySnapshot,
> {
    // Must remain first: admission reads this field before loading any payload.
    admission: Admission,
    // Must follow admission for the explicit incremental-mode prefix reader.
    density: Vec<super::incremental::admission::SourceAdmission>,
    #[serde(
        serialize_with = "packed_fields::serialize",
        deserialize_with = "packed_fields::deserialize",
        bound(
            serialize = "Records: Serialize",
            deserialize = "Records: serde::de::DeserializeOwned"
        )
    )]
    prechecks: Records,
    class_body_facts: Facts,
    key: CacheKey,
    id_ends: [u64; 2],
    modules: Vec<ModuleIdentity>,
    #[serde(
        serialize_with = "packed_fields::serialize",
        deserialize_with = "packed_fields::deserialize",
        bound(
            serialize = "ProgramRecord: Serialize",
            deserialize = "ProgramRecord: serde::de::DeserializeOwned"
        )
    )]
    parsed: Vec<(FileId, String, StoredProgram<ProgramRecord>)>,
    #[serde(
        serialize_with = "packed_fields::serialize",
        deserialize_with = "packed_fields::deserialize",
        bound(
            serialize = "ProgramRecord: Serialize",
            deserialize = "ProgramRecord: serde::de::DeserializeOwned"
        )
    )]
    expanded: Vec<(FileId, StoredProgram<ProgramRecord>)>,
    index: Rc<BodyIndex>,
    #[serde(
        serialize_with = "packed_fields::serialize",
        deserialize_with = "packed_fields::deserialize",
        bound(
            serialize = "Bodies: Serialize",
            deserialize = "Bodies: serde::de::DeserializeOwned"
        )
    )]
    bodies: Bodies,
    #[serde(with = "packed_fields")]
    syntax: SyntaxSnapshot,
    #[serde(with = "packed_fields")]
    effects: super::effects::EffectSnapshot,
    definitions: Vec<(
        super::stable_path::StableDefPath,
        crate::parser::ast::BodyId,
    )>,
}

pub(crate) struct DiskRevision {
    pub prechecks: crate::semantic::type_checker::precheck::Cache,
    pub store: Rc<ArtifactStore>,
    pub parsed: ParsedRecords,
    pub expanded: std::collections::HashMap<FileId, usize>,
    pub index: Rc<BodyIndex>,
    pub bodies: BodyQueries,
    pub effects: super::effects::EffectQueries,
    pub modules: Vec<ModuleIdentity>,
    pub definitions:
        std::collections::HashMap<super::stable_path::StableDefPath, crate::parser::ast::BodyId>,
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", crate::hex::Hex(&Sha256::digest(bytes)))
}

fn create_cache_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// One fixed scratch slot bounds abandoned writes as well as live cache data.
/// A crashed writer leaves a conservative unwritable cache, never a torn read.
fn replace_cache(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    replace_cache_with(path, |file| {
        file.write_all(bytes)?;
        file.sync_all()
    })
}

fn replace_cache_with(
    path: &Path,
    write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> Result<()> {
    let scratch = path.with_extension("partial");
    let mut file = create_cache_file(&scratch)?;
    let result = (|| -> Result<()> {
        write(&mut file)?;
        drop(file);
        std::fs::rename(&scratch, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&scratch);
    }
    result
}
fn cache_path(root: &Path, _entry: &Path) -> PathBuf {
    Setting::QueryCacheDir
        .os()
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("target").join("willow-query-cache"))
        .join("analysis.cache")
}

#[derive(Default, Serialize)]
struct RestoreWork {
    policy_metadata_checks: usize,
    admission_bytes: u64,
    validated_sources: usize,
    validated_owners: usize,
    current_source_bytes: usize,
    payload_bytes: u64,
    payload_loads: usize,
    changed_sources: usize,
}

#[cfg(test)]
fn load_admitted(
    path: &Path,
    key: &CacheKey,
    source: &str,
    work: &mut RestoreWork,
) -> Result<(DiskRevision, SyntaxQueries)> {
    load_admitted_revision(path, key, source, work, None, None)
}

fn load_admitted_revision(
    path: &Path,
    key: &CacheKey,
    source: &str,
    work: &mut RestoreWork,
    entry_fingerprint: Option<[u8; 32]>,
    expected_checksum: Option<&str>,
) -> Result<(DiskRevision, SyntaxQueries)> {
    use std::io::{BufReader, Read, Seek, SeekFrom};
    let unchanged_only = entry_fingerprint.is_some();
    // Bound speculative metadata reads independently of the semantic payload.
    // A rejected header is only a miss. Accepted files still undergo full
    // checksum, compiler-key and record validation in load().
    struct Counted<R> {
        reader: R,
        bytes: u64,
    }
    impl<R: Read> Read for Counted<R> {
        fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
            let count = self.reader.read(bytes)?;
            self.bytes += count as u64;
            Ok(count)
        }
    }
    let (file, metadata) = crate::regular_file::open(path)?;
    let length = metadata.len();
    anyhow::ensure!(length <= MAX_BYTES, "invalid cache size");
    let budget = if unchanged_only {
        AUTOMATIC_ADMISSION_BYTES
    } else {
        16 * 1024 * 1024
    };
    let mut reader = BufReader::with_capacity(
        512,
        Counted {
            reader: file.take(budget),
            bytes: 0,
        },
    );
    let mut prefix = [0; 78];
    let prefix_result = reader.read_exact(&mut prefix);
    let prefix_bytes = reader.get_ref().bytes;
    work.admission_bytes += prefix_bytes;
    prefix_result?;
    anyhow::ensure!(
        expected_checksum.is_none_or(|expected| prefix[..64] == *expected.as_bytes()),
        "uncalibrated cache snapshot"
    );
    anyhow::ensure!(
        &prefix[64..] == b"\n{\"admission\":",
        "missing admission metadata"
    );
    let admission = Admission::deserialize(&mut serde_json::Deserializer::from_reader(&mut reader));
    work.admission_bytes += reader.get_ref().bytes - prefix_bytes;
    let admission = admission?;
    anyhow::ensure!(admission.key == *key, "incompatible admission metadata");
    if unchanged_only {
        for input in admission.sources {
            work.validated_sources += 1;
            if input.file == FileId::ENTRY {
                anyhow::ensure!(
                    input.matches_fingerprint(entry_fingerprint.expect("automatic admission")),
                    "inconsistent entry fingerprint"
                );
                continue;
            }
            let current = super::captured::FileInput::read_limited(
                input.path.clone(),
                ADMISSION_SOURCE_BYTES.saturating_sub(work.current_source_bytes),
            )?
            .source;
            work.current_source_bytes += current.len();
            if !input.unchanged(&current) {
                work.changed_sources += 1;
                anyhow::bail!("uncalibrated source revision");
            }
        }
    } else {
        let before = reader.get_ref().bytes;
        let sources = (|| -> Result<Vec<super::incremental::admission::SourceAdmission>> {
            let mut separator = [0; b",\"density\":".len()];
            reader.read_exact(&mut separator)?;
            anyhow::ensure!(&separator == b",\"density\":", "missing reuse density");
            Ok(Vec::deserialize(
                &mut serde_json::Deserializer::from_reader(&mut reader),
            )?)
        })();
        work.admission_bytes += reader.get_ref().bytes - before;
        let mut density = super::incremental::admission::ReuseDensity::default();
        for input in sources? {
            work.validated_sources += 1;
            work.validated_owners += input.owners();
            if input.path.starts_with("<std>") {
                continue;
            }
            let current = if input.file == FileId::ENTRY {
                std::borrow::Cow::Borrowed(source)
            } else {
                match super::captured::FileInput::read_optional(input.path.clone()) {
                    Ok(file) => std::borrow::Cow::Owned(file.source),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        std::borrow::Cow::Borrowed("")
                    }
                    Err(error) => return Err(error.into()),
                }
            };
            work.current_source_bytes += current.len();
            if !input.unchanged(&current) {
                work.changed_sources += 1;
            }
            let matched = input
                .density(&current)?
                .context("changed cache declarations")?;
            density.owners += matched.owners;
            density.matched += matched.matched;
            density.bytes += matched.bytes;
            density.matched_bytes += matched.matched_bytes;
        }
        anyhow::ensure!(
            density.matched * 2 >= density.owners && density.matched_bytes * 2 >= density.bytes,
            "insufficient reusable cache payload"
        );
    }
    work.payload_bytes = length.saturating_sub(65);
    work.payload_loads = 1;
    // Keep the opened inode across admission and restore. An atomic writer may
    // replace path meanwhile; reopening it would bypass this admission decision.
    let mut file = reader.into_inner().reader.into_inner();
    file.seek(SeekFrom::Start(0))?;
    load_file(file, key)
}

#[cfg(test)]
fn load(path: &Path, key: &CacheKey) -> Result<(DiskRevision, SyntaxQueries)> {
    load_file(crate::regular_file::open(path)?.0, key)
}

fn load_file(file: std::fs::File, key: &CacheKey) -> Result<(DiskRevision, SyntaxQueries)> {
    use std::io::Read;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_BYTES && bytes.len() > 65,
        "invalid cache size"
    );
    anyhow::ensure!(bytes[64] == b'\n', "invalid cache checksum header");
    anyhow::ensure!(
        digest(&bytes[65..]).as_bytes() == &bytes[..64],
        "cache checksum mismatch"
    );
    // The fallback restores a full revision. Parsing a bounded slice avoids
    // serde's byte-at-a-time reader overhead; release it before constructing
    // query tables and artifact stores. Completed checks use no such payload.
    let snapshot: Snapshot = serde_json::from_slice(&bytes[65..])?;
    drop(bytes);
    anyhow::ensure!(snapshot.key == *key, "incompatible compiler cache");
    let mut units = std::collections::HashSet::new();
    for (unit, _, _) in &snapshot.modules {
        // Leave headroom for newly discovered imports, as for syntax IDs below.
        anyhow::ensure!(
            unit.0 > 0 && unit.0 <= u32::MAX - (1 << 20) && units.insert(*unit),
            "invalid cached module identity"
        );
    }
    // Reserving ranges also covers IDs belonging only to synthesized bodies.
    crate::parser::ast::reserve_cached_ids(snapshot.id_ends)?;
    crate::query_stats::query_cache(|| {
        let (inputs, queries, values) = snapshot.syntax.record_counts();
        serde_json::json!({"cache_restoration": {"inputs": inputs, "query_memos": queries,
            "shared_payloads": values, "precheck_records": snapshot.prechecks.len(),
            "parsed_modules": snapshot.parsed.len(), "expanded_modules": snapshot.expanded.len()}})
        .to_string()
    });
    let syntax = SyntaxQueries::from_disk(snapshot.syntax)?;
    let artifacts = UnitArtifacts::new()?;
    let store = Rc::clone(&artifacts.store);
    let mut parsed = ParsedRecords::new();
    for (file, hash, program) in snapshot.parsed {
        let program = program.restore(&syntax)?;
        anyhow::ensure!(
            parsed
                .insert(file, (hash, store.write(&program)?))
                .is_none(),
            "duplicate cached module"
        );
    }
    let expanded = snapshot
        .expanded
        .into_iter()
        .map(|(file, program)| Ok((file, store.write(&program.restore(&syntax)?)?)))
        .collect::<Result<_>>()?;
    let bodies = BodyQueries::from_disk(
        snapshot.bodies,
        Rc::clone(&store),
        Rc::clone(&snapshot.index),
    )?;
    let effects = super::effects::EffectQueries::default();
    effects.restore_solutions(snapshot.effects)?;
    let mut prechecks =
        crate::semantic::type_checker::precheck::Cache::restore(snapshot.prechecks)?;
    prechecks.body_facts = snapshot.class_body_facts.map(RefCell::new);
    Ok((
        DiskRevision {
            prechecks,
            effects,
            store,
            parsed,
            expanded,
            index: snapshot.index,
            bodies,
            modules: snapshot.modules,
            definitions: snapshot.definitions.into_iter().collect(),
        },
        syntax,
    ))
}

fn save(path: &Path, key: CacheKey, frontend: &Frontend, syntax: &SyntaxQueries) -> Result<()> {
    let artifacts = frontend
        .module_graph
        .artifacts
        .as_ref()
        .context("missing analysis artifacts")?;
    let mut parsed = artifacts
        .parsed
        .iter()
        .map(|(&file, (hash, record))| {
            Ok((
                file,
                hash.clone(),
                store_program(syntax, file, artifacts.store.read(*record)?)?,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    parsed.sort_by_key(|(file, _, _)| file.0);
    let definitions =
        super::stable_path::inventory(&key.entry, &frontend.module_graph.files, artifacts, syntax)?
            .into_iter()
            .map(|(id, key)| (key, id))
            .collect();
    let density = syntax.disk_admission()?;
    let mut sources = density
        .iter()
        .filter(|input| !input.path.starts_with("<std>"))
        .map(|input| input.fingerprint())
        .collect::<Vec<_>>();
    // Reject a changed entry before reading any dependencies from the old tree.
    if let Some(entry) = sources.iter().position(|input| input.file == FileId::ENTRY) {
        sources.swap(0, entry);
    }
    let snapshot = Snapshot {
        admission: Admission {
            key: key.clone(),
            sources,
        },
        density,
        prechecks: frontend.db.prechecks.active_records(),
        class_body_facts: &frontend.db.prechecks.body_facts,
        key,
        id_ends: crate::parser::ast::cached_id_ends(),
        modules: frontend
            .module_graph
            .files
            .iter()
            .map(|m| (m.id, m.path.clone(), m.symbol_module))
            .collect(),
        parsed,
        expanded: artifacts
            .expanded
            .iter()
            .map(|(&file, &record)| {
                Ok((
                    file,
                    store_program(syntax, file, artifacts.store.read(record)?)?,
                ))
            })
            .collect::<Result<_>>()?,
        index: Rc::clone(&artifacts.bodies),
        bodies: frontend.db.typed_bodies.disk_snapshot()?,
        syntax: syntax.disk_snapshot()?,
        effects: frontend.db.effects.disk_snapshot(),
        definitions,
    };
    std::fs::create_dir_all(path.parent().context("cache parent")?)?;
    replace_cache_with(path, |file| {
        use std::io::{BufWriter, Seek, SeekFrom, Write};
        struct HashedWriter<W> {
            writer: W,
            hash: Sha256,
            bytes: u64,
        }
        impl<W: Write> Write for HashedWriter<W> {
            fn write(&mut self, input: &[u8]) -> std::io::Result<usize> {
                if input.len() as u64 > MAX_BYTES.saturating_sub(65 + self.bytes) {
                    return Err(std::io::Error::other("compiler cache size limit"));
                }
                let count = self.writer.write(input)?;
                self.hash.update(&input[..count]);
                self.bytes += count as u64;
                Ok(count)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.writer.flush()
            }
        }
        file.write_all(&[b' '; 65])?;
        // Buffer above hashing so serde's small writes do not each call SHA.
        let mut writer = BufWriter::with_capacity(
            64 * 1024,
            HashedWriter {
                writer: &mut *file,
                hash: Sha256::new(),
                bytes: 0,
            },
        );
        serde_json::to_writer(&mut writer, &snapshot)?;
        writer.flush()?;
        let checksum = format!(
            "{:x}",
            crate::hex::Hex(&writer.get_ref().hash.clone().finalize())
        );
        drop(writer);
        file.seek(SeekFrom::Start(0))?;
        file.write_all(checksum.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()
    })
}

pub(crate) fn run(
    source: &str,
    root: &Path,
    map: &SourceMap,
    inputs: CompilerInputs,
    emitter: &mut dyn DiagnosticEmitter,
) -> Result<Frontend> {
    // Cargo path dependency contents are not Willow body-cache inputs. Reviewed
    // foreign projects always pass through fresh metadata and semantic checks.
    if inputs
        .query_cache_root
        .as_ref()
        .is_some_and(|root| root.join("rust-review.toml").exists())
    {
        return crate::run_frontend_revision(source, root, map, inputs, emitter, None, None);
    }
    if bypassed() || !willow_abi::settings::query_cache() {
        return crate::run_frontend_revision(source, root, map, inputs, emitter, None, None);
    }
    if inputs.incremental_check
        || Setting::QueryCache.os().as_deref() == Some(std::ffi::OsStr::new("1"))
    {
        // Preserve explicit opt-in for cache diagnostics and incremental probes.
        run_enabled(source, root, map, inputs, emitter)
    } else {
        automatic::run(source, root, map, inputs, emitter)
    }
}

// The frontend owns the scope that issued its results, even when a
// standalone driver's thread-local guard has already been dropped. Disk
// snapshots include safety and effect facts, so exclude any solver demand.
pub(crate) fn can_persist(frontend: &Frontend) -> bool {
    frontend
        .db
        .effects
        .proofs
        .borrow()
        .request
        .as_ref()
        .is_some_and(|request| request.receipt().reusable())
}

fn run_enabled(
    source: &str,
    root: &Path,
    map: &SourceMap,
    mut inputs: CompilerInputs,
    emitter: &mut dyn DiagnosticEmitter,
) -> Result<Frontend> {
    // Analysis may reuse validated build/check records, but must never publish
    // caches, including when analyzing isolated edit candidates or a cache miss.
    let read_only = inputs.capture_analysis || inputs.verification;
    // Persist complete semantic facts so later read-only queries can replay
    // bodies without losing references that build/check would otherwise omit.
    inputs.cache_analysis = true;
    let entry = Path::new(&map.path);
    let Ok(key) = CacheKey::new(&inputs, entry) else {
        return crate::run_frontend_revision(source, root, map, inputs, emitter, None, None);
    };
    let path = cache_path(inputs.query_cache_root.as_deref().unwrap_or(root), entry);
    let restore_start = std::time::Instant::now();
    let mut restore_work = RestoreWork::default();
    let loaded = load_admitted_revision(
        &path,
        &key,
        source,
        &mut restore_work,
        None,
        inputs.snapshot_generation.as_deref(),
    )
    .ok();
    let hit = loaded.is_some();
    if !hit {
        inputs.snapshot = Default::default();
    }
    let (previous, syntax) = match loaded {
        Some((previous, syntax)) => (Some(previous), syntax),
        None => (None, SyntaxQueries::default()),
    };
    let syntax = Rc::new(RefCell::new(syntax.candidate()?));
    syntax
        .borrow_mut()
        .configure_sources(inputs.package_graph.as_deref());
    let restore_us = restore_start.elapsed().as_micros();
    let frontend_start = std::time::Instant::now();
    let frontend = crate::run_frontend_revision_cached(
        source,
        root,
        map,
        inputs,
        emitter,
        (None, previous.as_ref()),
        Some(Rc::clone(&syntax)),
    )?;
    syntax.borrow_mut().finish()?;
    let frontend_us = frontend_start.elapsed().as_micros();
    let stats = syntax.borrow().stats();
    crate::query_stats::query_cache(|| {
        serde_json::json!({"loaded": hit, "restore_work": restore_work, "cache_restore_us": restore_us, "frontend_us": frontend_us, "effects_scanned": frontend.db.effects.work().0, "effects_recomputed": frontend.db.effects.work().1, "precheck_replay_us": frontend.db.prechecks.replay_us.get(), "precheck_semantic_us": frontend.db.prechecks.semantic_us.get(), "declaration_validations": frontend.db.prechecks.validations.get(), "precheck_declarations": frontend.db.prechecks.declarations.get(), "precheck_bodies": frontend.db.prechecks.bodies.get(), "precheck_signatures": frontend.db.prechecks.signatures.get(), "precheck_instances": frontend.db.prechecks.instances.get(), "precheck_templates": frontend.db.prechecks.templates.get(), "signature_checks": frontend.db.typed_bodies.signature_checks.get(), "concurrency_checks": frontend.db.typed_bodies.concurrency_checks.get(), "async_borrow_checks": frontend.db.typed_bodies.async_borrow_checks.get(), "typechecks": frontend.db.typed_bodies.typechecks(), "reused_bodies": frontend.db.typed_bodies.reused(), "queries_recomputed": stats.recomputed, "queries_validated": stats.validated, "dependency_edges_visited": stats.dependency_edges_visited, "invalidation_nodes_visited": stats.invalidation_nodes_visited, "invalidation_edges_visited": stats.invalidation_edges_visited}).to_string()
    });
    // Cache failures never change successful compilation into a failure.
    if !read_only
        && can_persist(&frontend)
        && (!hit || restore_work.changed_sources != 0 || frontend.db.typed_bodies.typechecks() != 0)
        && let Err(error) = save(&path, key, &frontend, &syntax.borrow())
    {
        crate::query_stats::query_cache(|| format!("write skipped: {error}"));
    }
    Ok(frontend)
}

#[path = "persistent_automatic.rs"]
mod automatic;

#[cfg(test)]
#[path = "persistent_tests.rs"]
mod tests;
