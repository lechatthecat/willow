use std::path::PathBuf;
use target_lexicon::Triple;

/// Runtime capabilities belong to the compilation target, not the machine
/// running a semantic query. The native backend currently selects HOST.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetCapabilities {
    pub sync_stack_preemption: bool,
}

impl TargetCapabilities {
    pub fn for_triple(target: &Triple) -> Self {
        let arch = target.architecture.to_string();
        let os = target.operating_system.to_string();
        let env = target.environment.to_string();
        let native_arch = arch == "x86_64" || arch == "aarch64";
        Self {
            sync_stack_preemption: native_arch
                && ((os == "linux" && env == "gnu")
                    || os == "darwin"
                    || os == "macosx"
                    || (os == "windows" && env == "msvc" && arch == "x86_64")),
        }
    }

    pub fn native() -> Self {
        Self::for_triple(&target_lexicon::HOST)
    }
}

#[derive(Debug, Clone)]
pub struct CompilerInputs {
    pub(crate) verification_request: Option<crate::semantic::verification::service::Scope>,
    pub(crate) snapshot: crate::ai::incremental_snapshot::CaptureScope,
    pub(crate) snapshot_generation: Option<String>,
    pub(crate) proof_cache: Option<crate::semantic::verification::ProofCache>,
    pub(crate) capture_analysis: bool,
    /// Retain reusable body/reference facts without query-only source views.
    pub(crate) cache_analysis: bool,
    /// Completed-check requests require incremental semantic reuse independent
    /// of the legacy whole-snapshot timing admission policy.
    pub(crate) incremental_check: bool,
    /// Keep frozen body evaluators for an in-process checking revision.
    pub(crate) resident_check: bool,
    pub(crate) verification: bool,
    pub(crate) check_modules: std::collections::BTreeMap<String, PathBuf>,
    pub options: crate::CompilerOptions,
    pub project_root: PathBuf,
    /// Explicit project directory for disk caches; import resolution stays source-relative.
    pub(crate) query_cache_root: Option<PathBuf>,
    /// An explicitly selected project, including legacy manifests without packages.
    pub(crate) project_mode: bool,
    pub target: TargetCapabilities,
    pub package_graph: Option<std::sync::Arc<crate::package::PackageGraph>>,
    pub root_package: Option<crate::package::PackageId>,
}

impl CompilerInputs {
    pub(crate) fn resolve_project(self, root: Option<&std::path::Path>) -> anyhow::Result<Self> {
        self.resolve_project_analysis(root, crate::package::LockPublication::Publish)
    }
    pub(crate) fn resolve_project_analysis(
        mut self,
        root: Option<&std::path::Path>,
        publication: crate::package::LockPublication,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            root.is_some() || !(self.options.locked || self.options.offline),
            "`--locked` requires project mode (also --offline/--frozen)"
        );
        let publication = if let Some(policy) = &self.options.sandbox_rust {
            policy.validate()?;
            self.options.offline = true;
            crate::package::LockPublication::Preserve
        } else {
            publication
        };
        if let Some(root) = root {
            self.project_mode = true;
            self.query_cache_root = Some(root.to_path_buf());
            // Lock all projects, while preserving legacy compiler identities.
            if let Some(graph) = crate::package::resolve_project_analysis(
                root,
                crate::package::FetchOptions {
                    locked: self.options.locked,
                    offline: self.options.offline,
                },
                publication,
            )? {
                self = self.with_packages(std::sync::Arc::new(graph));
            }
        }
        Ok(self)
    }

    pub fn with_packages(mut self, graph: std::sync::Arc<crate::package::PackageGraph>) -> Self {
        self.project_mode = true;
        self.root_package = Some(graph.root);
        self.package_graph = Some(graph);
        self
    }

    /// The completed request already owns the discovery inventory. Keep
    /// only configuration for revalidation if checking consumes the database.
    pub(crate) fn guard_configuration(&self) -> Self {
        Self {
            query_cache_root: self.query_cache_root.clone(),
            project_mode: self.project_mode,
            target: self.target,
            package_graph: self.package_graph.clone(),
            root_package: self.root_package,
            ..Self::native(self.options.clone(), self.project_root.clone())
        }
    }

    pub fn native(options: crate::CompilerOptions, project_root: PathBuf) -> Self {
        Self {
            snapshot: Default::default(),
            snapshot_generation: None,
            proof_cache: None,
            verification_request: None,
            capture_analysis: false,
            cache_analysis: false,
            incremental_check: false,
            resident_check: false,
            verification: false,
            check_modules: Default::default(),
            options,
            project_root,
            query_cache_root: None,
            project_mode: false,
            target: TargetCapabilities::native(),
            package_graph: None,
            root_package: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn capabilities_follow_target_instead_of_host() {
        for (triple, supported) in [
            ("x86_64-unknown-linux-gnu", true),
            ("aarch64-unknown-linux-gnu", true),
            ("x86_64-apple-darwin", true),
            ("aarch64-apple-darwin", true),
            ("x86_64-pc-windows-msvc", true),
            ("aarch64-pc-windows-msvc", false),
            ("x86_64-pc-windows-gnu", false),
            ("x86_64-unknown-linux-musl", false),
            ("wasm32-unknown-unknown", false),
        ] {
            assert_eq!(
                TargetCapabilities::for_triple(&triple.parse().unwrap()).sync_stack_preemption,
                supported,
                "{triple}"
            );
        }
    }
}
