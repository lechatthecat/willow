//! One immutable, admitted semantic revision per owner. Query indexes and
//! parallel proof inputs are retained together and discarded on any input change.
use super::*;
use crate::compiler_db::persistent::completed::{Admission, Observations, Recorded, Request};
use crate::diagnostics::{DiagnosticEmitter, SourceMap};

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SemanticMode {
    Overview,
    Edit,
    Parallel,
    Extended,
    Suggest,
}
impl SemanticMode {
    fn analysis(self) -> AnalysisMode {
        match self {
            Self::Overview => AnalysisMode::Overview,
            _ => AnalysisMode::Edit,
        }
    }
}
pub(super) struct AdmissionState {
    pub(super) request: Request,
    pub(super) inputs: compiler_db::inputs::CompilerInputs,
    pub(super) observations: Observations,
    pub(super) diagnostics: Recorded,
    pub(super) map: SourceMap,
}
struct Cached {
    source: String,
    project: Option<PathBuf>,
    mode: SemanticMode,
    admission: AdmissionState,
    session: ai::direct::DirectSession,
}
/// Single-entry cache: changing the policy or workspace releases the previous
/// graph before constructing its replacement. Warm requests only validate inputs.
#[derive(Default)]
pub struct SemanticCache {
    cached: Option<Cached>,
    configured: Option<(CompilerOptions, Vec<u8>)>,
    #[cfg(test)]
    builds: usize,
    #[cfg(test)]
    hits: usize,
}
impl SemanticCache {
    /// Retain the invoking process's resolved policy. The owner may have a
    /// different CPU affinity, so it must not choose the worker count again.
    pub fn configure(&mut self, options: CompilerOptions) -> Result<()> {
        let encoded = serde_json::to_vec(&options)?;
        if self
            .configured
            .as_ref()
            .is_none_or(|(_, previous)| previous != &encoded)
        {
            self.clear();
            self.configured = Some((options, encoded));
        }
        Ok(())
    }
    pub fn clear(&mut self) {
        self.cached = None;
    }
    pub fn with_session<T>(
        &mut self,
        source: &str,
        project: Option<PathBuf>,
        mode: SemanticMode,
        emitter: &mut dyn DiagnosticEmitter,
        consume: impl FnOnce(&mut ai::direct::DirectSession) -> Result<T>,
    ) -> Result<T> {
        let _stats = query_stats::Session::enter();
        let current = self.cached.as_ref().is_some_and(|cached| {
            cached.source == source
                && cached.project == project
                && cached.mode == mode
                && cached
                    .session
                    .snapshot()
                    .edit_context
                    .as_ref()
                    .is_some_and(|context| context.verify_files().is_ok())
                && compiler_db::persistent::completed::entry_current(
                    source,
                    cached.admission.request.entry(),
                )
                && cached
                    .admission
                    .request
                    .guard(
                        &cached.admission.inputs,
                        &cached.admission.map,
                        &cached.admission.observations,
                        &Default::default(),
                        mode == SemanticMode::Overview,
                        Admission::Reuse(&cached.admission.observations.service),
                    )
                    .unwrap_or(false)
                // The source spelling can be retargeted while a dependency
                // read blocks inside the guard. Its canonical map alone does
                // not prove the original request still selects this entry.
                && compiler_db::persistent::completed::entry_current(
                    source,
                    cached.admission.request.entry(),
                )
        });
        if current {
            #[cfg(test)]
            {
                self.hits += 1;
            }
            let cached = self.cached.as_mut().expect("validated semantic cache");
            cached
                .admission
                .diagnostics
                .emit(&cached.admission.map, emitter)?;
            query_stats::query_cache(|| "{\"semantic_cache\":\"hit\"}".into());
            return consume(&mut cached.session);
        }
        self.clear();
        let mut admission = None;
        let options = self
            .configured
            .as_ref()
            .map_or_else(CompilerOptions::debug, |(options, _)| options.clone());
        let mut session = CompilerSession::new(source, "", &options, project.clone())
            .analysis_attempt(
                emitter,
                mode.analysis(),
                |frontend, snapshot| {
                    let parallel = match mode {
                        SemanticMode::Overview | SemanticMode::Edit => None,
                        SemanticMode::Parallel => {
                            Some(ai::parallel::Inputs::capture(frontend, &snapshot)?)
                        }
                        SemanticMode::Extended => {
                            Some(ai::parallel::Inputs::capture_extended(frontend, &snapshot)?)
                        }
                        SemanticMode::Suggest => Some(ai::parallel::Inputs::capture_suggestions(
                            frontend, &snapshot,
                        )?),
                    };
                    let mut session = ai::direct::DirectSession::new(snapshot)?;
                    session.parallel = parallel;
                    Ok(session)
                },
                true,
                Some(&mut admission),
            )?;
        #[cfg(test)]
        {
            self.builds += 1;
        }
        let result = consume(&mut session);
        if let Some(admission) = admission {
            self.cached = Some(Cached {
                source: source.into(),
                project,
                mode,
                admission,
                session,
            });
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "willow-semantic-cache-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn source(&self, text: &str) -> String {
            let path = self.0.join("main.wi");
            std::fs::write(&path, text).unwrap();
            path.to_str().unwrap().to_owned()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn query(cache: &mut SemanticCache, path: &str, mode: SemanticMode) -> String {
        cache
            .with_session(
                path,
                None,
                mode,
                &mut diagnostics::HumanEmitter,
                |session| Ok(session.session.revision().to_owned()),
            )
            .unwrap()
    }
    #[test]
    fn semantic_cache_reuses_indexes_on_increasing_project_sizes() {
        for count in [1, 8, 32] {
            let fixture = Fixture::new();
            let text = (0..count)
                .map(|n| format!("fn f{n}() -> i64 {{ return {n}; }}\n"))
                .collect::<String>()
                + "fn main() {}\n";
            let path = fixture.source(&text);
            let mut cache = SemanticCache::default();
            let first = query(&mut cache, &path, SemanticMode::Overview);
            for _ in 0..3 {
                assert_eq!(query(&mut cache, &path, SemanticMode::Overview), first);
            }
            assert_eq!(cache.builds, 1);
            assert_eq!(cache.hits, 3);
        }
    }
    #[test]
    fn semantic_cache_invalidates_equal_length_edits_and_failed_sources() {
        let fixture = Fixture::new();
        let path = fixture.source("fn value() -> i64 { return 1; } fn main() {}\n");
        let mut cache = SemanticCache::default();
        let first = query(&mut cache, &path, SemanticMode::Overview);
        fixture.source("fn value() -> i64 { return 2; } fn main() {}\n");
        let second = query(&mut cache, &path, SemanticMode::Overview);
        assert_ne!(first, second);
        assert_eq!(cache.builds, 2);
        fixture.source("fn main( {\n");
        assert!(
            cache
                .with_session(
                    &path,
                    None,
                    SemanticMode::Overview,
                    &mut diagnostics::HumanEmitter,
                    |_| Ok(())
                )
                .is_err()
        );
        assert!(cache.cached.is_none());
        fixture.source("fn value() -> i64 { return 1; } fn main() {}\n");
        assert_eq!(query(&mut cache, &path, SemanticMode::Overview), first);
        assert_eq!(cache.builds, 3);
    }
    #[test]
    fn semantic_cache_configuration_reuses_equal_policy_and_invalidates_changes() {
        let fixture = Fixture::new();
        let path = fixture.source("fn main() {}\n");
        let mut cache = SemanticCache::default();
        let mut options = CompilerOptions::debug().resolve_environment();
        options.worker_count = Some(1);
        cache.configure(options.clone()).unwrap();
        query(&mut cache, &path, SemanticMode::Overview);
        assert_eq!(
            cache
                .cached
                .as_ref()
                .unwrap()
                .admission
                .inputs
                .options
                .worker_count,
            Some(1)
        );
        cache.configure(options.clone()).unwrap();
        query(&mut cache, &path, SemanticMode::Overview);
        assert_eq!(cache.builds, 1);
        assert_eq!(cache.hits, 1);
        options.worker_count = Some(2);
        cache.configure(options).unwrap();
        assert!(cache.cached.is_none());
        query(&mut cache, &path, SemanticMode::Overview);
        assert_eq!(cache.builds, 2);
        assert_eq!(
            cache
                .cached
                .as_ref()
                .unwrap()
                .admission
                .inputs
                .options
                .worker_count,
            Some(2)
        );
    }

    #[cfg(unix)]
    #[test]
    fn semantic_cache_rechecks_entry_alias_after_dependency_guard() {
        let fixture = Fixture::new();
        let first = fixture.0.join("first.wi");
        let second = fixture.0.join("second.wi");
        let alias = fixture.0.join("alias.wi");
        std::fs::write(&first, "fn main() {}\n").unwrap();
        std::fs::write(&second, "fn value() -> i64 { return 1; } fn main() {}\n").unwrap();
        std::os::unix::fs::symlink(&first, &alias).unwrap();
        let mut cache = SemanticCache::default();
        let revision = query(&mut cache, alias.to_str().unwrap(), SemanticMode::Overview);
        let changed_alias = alias.clone();
        compiler_db::persistent::completed::BEFORE_ENTRY.set(Some(Box::new(move || {
            std::fs::remove_file(&changed_alias).unwrap();
            std::os::unix::fs::symlink(&second, &changed_alias).unwrap();
        })));
        let updated = query(&mut cache, alias.to_str().unwrap(), SemanticMode::Overview);
        assert_ne!(revision, updated);
        assert_eq!(cache.builds, 2);
        assert_eq!(cache.hits, 0);
    }

    #[test]
    fn semantic_cache_replaces_policy_and_parallel_proofs_together() {
        let fixture = Fixture::new();
        let path = fixture.source("fn main() {}\n");
        let mut cache = SemanticCache::default();
        for mode in [
            SemanticMode::Overview,
            SemanticMode::Edit,
            SemanticMode::Parallel,
            SemanticMode::Extended,
            SemanticMode::Suggest,
        ] {
            query(&mut cache, &path, mode);
            assert_eq!(
                cache.cached.as_ref().unwrap().session.parallel.is_some(),
                matches!(
                    mode,
                    SemanticMode::Parallel | SemanticMode::Extended | SemanticMode::Suggest
                )
            );
            query(&mut cache, &path, mode);
        }
        assert_eq!(cache.builds, 5);
        assert_eq!(cache.hits, 5);
        cache.clear();
        assert!(cache.cached.is_none());
    }
}
