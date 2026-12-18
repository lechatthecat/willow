//! One-time population and conservative, measured admission for the default.
//! A rejected or invalidated slot remains a clean-check slot. Repeated edits
//! never turn into repeated cache construction. Explicit opt-in remains useful
//! for diagnosing incremental reuse independently of this performance policy.
use super::*;
use std::io::{Read, Write};
use std::time::Instant;

const POLICY_BYTES: u64 = 512;

#[derive(Default, Serialize, Deserialize)]
struct Policy {
    admitted: bool,
    checksum: String,
    clean_us: u128,
    creation_us: u128,
    warm_check_us: u128,
    warm_analysis_us: u128,
    discovery: String,
    #[serde(default)]
    entry: String,
    #[serde(default)]
    instrumented: bool,
}

#[derive(Default)]
struct BufferedDiagnostics {
    diagnostics: Vec<crate::diagnostics::Diagnostic>,
    sources: crate::diagnostics::SourceMaps,
}
impl DiagnosticEmitter for BufferedDiagnostics {
    fn emit(
        &mut self,
        diagnostic: &crate::diagnostics::Diagnostic,
        sources: &dyn crate::diagnostics::source_map::SourceLookup,
    ) -> std::io::Result<()> {
        for file in diagnostic
            .labels
            .iter()
            .map(|label| label.span.file_id)
            .chain(
                diagnostic
                    .fix_suggestions
                    .iter()
                    .map(|fix| fix.span.file_id),
            )
        {
            if self.sources.get(file).is_none()
                && let Some(source) = sources.get(file)
            {
                let mut source = source.clone();
                source.display = sources.display_path(file).map(str::to_owned);
                self.sources.insert(source);
            }
        }
        self.diagnostics.push(diagnostic.clone());
        Ok(())
    }
}

impl BufferedDiagnostics {
    fn replay(&self, emitter: &mut dyn DiagnosticEmitter) -> std::io::Result<()> {
        for diagnostic in &self.diagnostics {
            emitter.emit(diagnostic, &self.sources)?;
        }
        Ok(())
    }
}

fn read_policy(path: &Path, work: &mut RestoreWork) -> Result<Policy> {
    work.policy_metadata_checks += 1;
    let length = std::fs::metadata(path)?.len();
    // Exactly-sized negative records are hints to do clean work, never proof
    // that permits reuse. A damaged record of this length is also a safe miss.
    // This makes the common rejection path one metadata lookup, without an
    // open/read/close sequence. The JSON remains available for diagnostics.
    if length == POLICY_BYTES {
        return Ok(Policy::default());
    }
    anyhow::ensure!(length < POLICY_BYTES, "invalid cache policy size");
    let mut file = crate::regular_file::open(path)?.0;
    let mut prefix = [0; b"{\"admitted\":false".len()];
    let mut count = 0;
    while count < prefix.len() {
        let read = file.read(&mut prefix[count..])?;
        if read == 0 {
            break;
        }
        count += read;
        work.admission_bytes += read as u64;
    }
    // A negative hint never authorizes reuse, so its suffix need not be parsed
    // or allocated. This also recognizes older, unpadded negative records.
    if count == prefix.len() && prefix == *b"{\"admitted\":false" {
        return Ok(Policy::default());
    }
    let mut bytes = prefix[..count].to_vec();
    file.take(POLICY_BYTES + 1 - count as u64)
        .read_to_end(&mut bytes)?;
    work.admission_bytes += (bytes.len() - count) as u64;
    anyhow::ensure!(
        bytes.len() as u64 <= POLICY_BYTES,
        "invalid cache policy size"
    );
    Ok(serde_json::from_slice(&bytes)?)
}

fn policy_bytes(policy: &Policy) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(policy)?;
    anyhow::ensure!(
        bytes.len() < POLICY_BYTES as usize,
        "cache policy size limit"
    );
    if !policy.admitted {
        bytes.resize(POLICY_BYTES as usize, b' ');
    }
    Ok(bytes)
}

/// A create-new claim leaves a conservative miss even if population crashes.
/// Other processes do not wait, remove the claim, or duplicate calibration.
fn claim(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path.parent().context("cache policy parent")?)?;
    let mut file = create_cache_file(path)?;
    file.write_all(&policy_bytes(&Policy::default())?)?;
    Ok(())
}

fn clean(
    source: &str,
    root: &Path,
    map: &SourceMap,
    inputs: CompilerInputs,
    emitter: &mut dyn DiagnosticEmitter,
    work: RestoreWork,
) -> Result<Frontend> {
    let frontend = crate::run_frontend_revision(source, root, map, inputs, emitter, None, None)?;
    report_clean(&frontend, work);
    Ok(frontend)
}

fn report_clean(frontend: &Frontend, work: RestoreWork) {
    crate::query_stats::query_cache(|| {
        serde_json::json!({
            "loaded": false, "admission_skipped": true,
            "restore_work": work,
            "typechecks": frontend.db.typed_bodies.typechecks(),
            "reused_bodies": frontend.db.typed_bodies.reused(),
        })
        .to_string()
    });
}

pub(super) fn run(
    source: &str,
    root: &Path,
    map: &SourceMap,
    inputs: CompilerInputs,
    emitter: &mut dyn DiagnosticEmitter,
) -> Result<Frontend> {
    let path = cache_path(
        inputs.query_cache_root.as_deref().unwrap_or(root),
        Path::new(&map.path),
    );
    let policy_path = path.with_file_name("admission.json");
    let mut work = RestoreWork::default();
    match read_policy(&policy_path, &mut work) {
        Ok(policy) if policy.admitted => {
            if let Ok((previous, syntax)) = restore(&path, &policy, source, map, &inputs, &mut work)
            {
                let Ok(candidate) = syntax.candidate() else {
                    return clean(source, root, map, inputs, emitter, work);
                };
                let syntax = Rc::new(RefCell::new(candidate));
                syntax
                    .borrow_mut()
                    .configure_sources(inputs.package_graph.as_deref());
                let mut cached_inputs = inputs.clone();
                cached_inputs.cache_analysis = true;
                let mut diagnostics = BufferedDiagnostics::default();
                let restored = crate::run_frontend_revision_cached(
                    source,
                    root,
                    map,
                    cached_inputs,
                    &mut diagnostics,
                    (None, Some(&previous)),
                    Some(Rc::clone(&syntax)),
                )
                .and_then(|frontend| {
                    syntax.borrow_mut().finish()?;
                    Ok(frontend)
                });
                let Ok(frontend) = restored else {
                    return clean(source, root, map, inputs, emitter, work);
                };
                diagnostics.replay(emitter)?;
                crate::query_stats::query_cache(|| {
                    serde_json::json!({
                    "loaded": true, "restore_work": work,
                    "typechecks": frontend.db.typed_bodies.typechecks(),
                    "reused_bodies": frontend.db.typed_bodies.reused(),
                    "queries_recomputed": syntax.borrow().stats().recomputed,
                    "dependency_edges_visited": syntax.borrow().stats().dependency_edges_visited,
                }).to_string()
                });
                return Ok(frontend);
            }
        }
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                && !inputs.capture_analysis
                && !inputs.verification =>
        {
            let start = Instant::now();
            let mut diagnostics = BufferedDiagnostics::default();
            let result = crate::run_frontend_revision(
                source,
                root,
                map,
                inputs.clone(),
                &mut diagnostics,
                None,
                None,
            );
            let clean_us = start.elapsed().as_micros();
            // Compare compiler work, not the speed of the caller's diagnostic
            // sink. A blocked terminal must not make a slow cache look cheap.
            diagnostics.replay(emitter)?;
            drop(diagnostics);
            let frontend = result?;
            report_clean(&frontend, work);
            // Test writability and reserve the one slot before constructing any
            // extra semantic facts. A read-only/full target just returns clean.
            if can_persist(&frontend) && claim(&policy_path).is_ok() {
                let attempt = populate(&path, source, root, map, inputs, clean_us);
                if let Ok(policy) = attempt {
                    crate::query_stats::query_cache(|| {
                        serde_json::json!({"population": policy}).to_string()
                    });
                    if let Ok(bytes) = policy_bytes(&policy) {
                        let _ = replace_cache(&policy_path, &bytes);
                    }
                }
            }
            return Ok(frontend);
        }
        _ => {}
    }
    clean(source, root, map, inputs, emitter, work)
}

fn measure_probe(
    source: &str,
    root: &Path,
    map: &SourceMap,
    inputs: CompilerInputs,
) -> Result<u128> {
    let start = Instant::now();
    {
        // Each later CLI invocation starts with an empty symbol arena. Sharing
        // the initial check's arena would undercount restore allocations and
        // retain probe-only symbols in the frontend returned to the caller.
        let symbols = crate::semantic::ids::SymbolInterner::new();
        let _scope = symbols.enter();
        let mut diagnostics = BufferedDiagnostics::default();
        drop(run_enabled(source, root, map, inputs, &mut diagnostics)?);
    }
    Ok(start.elapsed().as_micros())
}

fn populate(
    path: &Path,
    source: &str,
    root: &Path,
    map: &SourceMap,
    inputs: CompilerInputs,
    clean_us: u128,
) -> Result<Policy> {
    let discovery = digest(&serde_json::to_vec(&inputs.check_modules)?);
    let creation_us = measure_probe(source, root, map, inputs.clone())?;
    let mut prefix = [0; 65];
    let mut file = crate::regular_file::open(path)?.0;
    file.read_exact(&mut prefix)?;
    // The automatic prefix has its own small bound. An explicit-mode snapshot
    // with a larger inventory must not receive an unusable positive policy.
    let mut tag = [0; b"{\"admission\":".len()];
    file.read_exact(&mut tag)?;
    anyhow::ensure!(&tag == b"{\"admission\":", "missing compact admission");
    let _: Admission = Admission::deserialize(&mut serde_json::Deserializer::from_reader(
        std::io::BufReader::new(file.take(AUTOMATIC_ADMISSION_BYTES - 65 - tag.len() as u64)),
    ))?;
    let warm_check_us = measure_probe(source, root, map, inputs.clone())?;
    let warm_analysis_us = if warm_check_us.saturating_mul(2) < clean_us {
        let mut analysis = inputs;
        analysis.capture_analysis = true;
        measure_probe(source, root, map, analysis)?
    } else {
        // The cheaper candidate already failed; avoid another full replay.
        0
    };
    // A safety margin is an admission heuristic, not a promised/user-specified
    // initial-cost ceiling. Uncalibrated edits always take the clean route.
    let admitted = warm_check_us.max(warm_analysis_us).saturating_mul(2) < clean_us;
    Ok(Policy {
        admitted,
        checksum: String::from_utf8(prefix[..64].to_vec())?,
        clean_us,
        creation_us,
        warm_check_us,
        warm_analysis_us,
        discovery,
        entry: digest(source.as_bytes()),
        instrumented: crate::query_stats::timing_enabled(),
    })
}

fn restore(
    path: &Path,
    policy: &Policy,
    source: &str,
    map: &SourceMap,
    inputs: &CompilerInputs,
    work: &mut RestoreWork,
) -> Result<(DiskRevision, SyntaxQueries)> {
    anyhow::ensure!(
        source.len() <= ADMISSION_SOURCE_BYTES,
        "source exceeds cache admission budget"
    );
    let fingerprint: [u8; 32] = Sha256::digest(source.as_bytes()).into();
    work.current_source_bytes += source.len();
    if policy.entry != format!("{:x}", crate::hex::Hex(&fingerprint)) {
        work.changed_sources += 1;
        anyhow::bail!("uncalibrated entry revision");
    }
    anyhow::ensure!(
        policy.instrumented == crate::query_stats::timing_enabled(),
        "uncalibrated instrumentation"
    );
    anyhow::ensure!(
        policy.discovery == digest(&serde_json::to_vec(&inputs.check_modules)?),
        "uncalibrated module discovery"
    );
    let key = CacheKey::with_limit(inputs, Path::new(&map.path), Some(ADMISSION_SOURCE_BYTES))?;
    let (previous, syntax) = load_admitted_revision(
        path,
        &key,
        source,
        work,
        Some(fingerprint),
        Some(&policy.checksum),
    )?;
    Ok((previous, syntax))
}
