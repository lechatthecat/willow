use crate::qualified_name::QualifiedName;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub mod agent;
mod dependency;
pub mod init;
mod rust;
pub use dependency::{CanonicalGitUrl, DependencySource, GitSelector};
pub use rust::{RustDependency, RustDependencySource, RustDependencySpec, RustGitSelector};

use anyhow::Result;
use serde::Deserialize;

/// project.toml — project manifest.
///
/// ```toml
/// [project]
/// name    = "my_project"
/// version = "0.1.0"
/// entry   = "src/main.wi"   # optional; defaults to "src/main.wi"
/// ```
#[derive(Debug, Deserialize)]
pub struct ProjectManifest {
    pub project: ProjectSection,
    #[serde(default)]
    pub dependencies: BTreeMap<String, DependencySource>,
    pub willow: Option<WillowSection>,
    /// Cargo dependencies. Deliberately a separate section from
    /// `[dependencies]`: these never reach the Willow package resolver.
    #[serde(rename = "rust-dependencies", default)]
    pub rust_dependencies: BTreeMap<String, RustDependencySpec>,
    #[serde(default)]
    pub native: Option<crate::toolchain::native::NativeManifest>,
}

#[derive(Debug, Deserialize)]
pub struct WillowSection {
    #[serde(rename = "manifest-version")]
    pub manifest_version: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    #[error("error[{code}]: manifest_invalid: {0}", code = crate::diagnostics::ErrorCode::E2012.as_str())]
    Invalid(String),
    #[error("error[{code}]: dependency_alias_invalid: `{0}`", code = crate::diagnostics::ErrorCode::E2012.as_str())]
    InvalidAlias(String),
    #[error("error[{code}]: unsupported_manifest_version: found {found}, supported {supported}", code = crate::diagnostics::ErrorCode::E2012.as_str())]
    UnsupportedVersion { found: u64, supported: u64 },
    #[error("error[{code}]: rust_dependency_invalid: {0}", code = crate::diagnostics::ErrorCode::E2012.as_str())]
    RustDependencyInvalid(String),
}

#[derive(Debug, Deserialize)]
pub struct ProjectSection {
    pub name: String,
    pub version: String,
    /// Entry-point source file, relative to the project root.
    /// Defaults to `src/main.wi` when omitted.
    pub entry: Option<String>,
}

impl ProjectManifest {
    pub fn load(manifest_path: &Path) -> Result<Self> {
        Self::load_with_source(manifest_path).map(|(manifest, _)| manifest)
    }

    /// CLI selection needs the exact bytes parsed under this lease.
    #[doc(hidden)]
    pub fn load_with_source(manifest_path: &Path) -> Result<(Self, String)> {
        let root = manifest_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let _transaction = crate::workspace_transaction::WorkspaceFileTransaction::existing(root)?;
        Self::read_manifest(manifest_path)
    }

    /// Read a manifest from an already leased, read-only build snapshot.
    #[cfg(target_os = "linux")]
    pub(crate) fn load_snapshot(manifest_path: &Path) -> Result<Self> {
        Self::read_manifest(manifest_path).map(|(manifest, _)| manifest)
    }

    /// Recheck the exact selection without reparsing or waiting on a replaced pipe.
    #[doc(hidden)]
    pub fn source_matches(path: &Path, text: &str) -> bool {
        crate::regular_file::read_input(path).is_ok_and(|actual| actual == text.as_bytes())
    }

    fn read_manifest(manifest_path: &Path) -> Result<(Self, String)> {
        let text = crate::regular_file::read_text(manifest_path).map_err(|e| {
            ManifestError::Invalid(format!("cannot read {}: {e}", manifest_path.display()))
        })?;
        let value: toml::Value = toml::from_str(&text)
            .map_err(|e| ManifestError::Invalid(format!("{}: {e}", manifest_path.display())))?;
        // Reject the removed configuration before interpreting its value or
        // touching its path. Empty, malformed and missing paths share the same
        // migration advice as an otherwise usable bridge.
        if value.get("rust").is_some() {
            return Err(ManifestError::RustDependencyInvalid(
                "rust_bridge_removed: `[rust] bridge` has been removed; move the Rust source to `src/<name>.rs`, use `import <name>;` in Willow, and remove the `[rust]` section. Keep Cargo dependencies in `[rust-dependencies]`.".into(),
            ).into());
        }
        let manifest: Self = value
            .try_into()
            .map_err(|e| ManifestError::Invalid(format!("{}: {e}", manifest_path.display())))?;
        manifest.validate()?;
        Ok((manifest, text))
    }

    /// Dependencies must opt into the versioned manifest format.
    pub fn load_dependency(manifest_path: &Path) -> Result<Self> {
        let manifest = Self::load(manifest_path)?;
        if manifest.willow.is_none() {
            return Err(ManifestError::Invalid(
                "dependency requires [willow] manifest-version = 1".into(),
            )
            .into());
        }
        Ok(manifest)
    }

    /// Absolute path of the entry-point source file.
    pub fn entry_point(&self, project_root: &Path) -> PathBuf {
        let rel = self.project.entry.as_deref().unwrap_or("src/main.wi");
        project_root.join(rel)
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if self.project.name.trim().is_empty() {
            return Err(ManifestError::Invalid("project.name must not be empty".into()).into());
        }
        if let Some(marker) = &self.willow
            && marker.manifest_version != 1
        {
            return Err(ManifestError::UnsupportedVersion {
                found: marker.manifest_version,
                supported: 1,
            }
            .into());
        }
        semver::Version::parse(&self.project.version)
            .map_err(|e| ManifestError::Invalid(format!("project.version: {e}")))?;
        for alias in self.dependencies.keys() {
            let mut bytes = alias.bytes();
            if !bytes
                .next()
                .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
                || alias == "std"
            {
                return Err(ManifestError::InvalidAlias(alias.clone()).into());
            }
        }
        for (alias, spec) in &self.rust_dependencies {
            spec.normalize(alias)?;
        }
        if is_reserved_package_name(&self.project.name) {
            anyhow::bail!(
                "error[E2005]: package name `{}` is reserved\nhelp: `std` is the standard library namespace and cannot be used as a package name",
                self.project.name
            );
        }
        Ok(())
    }
}

fn is_reserved_package_name(name: &str) -> bool {
    name == "std" || name.starts_with("std.") || QualifiedName::new(name).has_qualifier("std")
}

/// Locate a `project.toml` by walking up from `start_dir`.
/// Returns `(manifest, project_root)` if found.
pub fn find_project_manifest(start_dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut dir = std::fs::canonicalize(start_dir).ok()?;
    loop {
        let candidate = dir.join("project.toml");
        if candidate.exists() {
            return Some((candidate, dir));
        }
        if !dir.pop() {
            break;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn temp_manifest(contents: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "willow_project_manifest_{}_{}.toml",
            std::process::id(),
            unique_suffix()
        ));
        std::fs::write(&path, contents).expect("write temp manifest");
        path
    }

    fn unique_suffix() -> String {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let sequence = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time before unix epoch")
            .as_nanos();
        format!("{time}-{sequence}")
    }

    #[test]
    fn rejects_reserved_std_project_name() {
        let path = temp_manifest(
            r#"
[project]
name = "std"
version = "0.1.0"
"#,
        );
        let err = ProjectManifest::load(&path)
            .expect_err("std project name should be rejected")
            .to_string();
        let _ = std::fs::remove_file(path);

        assert!(err.contains("error[E2005]"), "err: {err}");
        assert!(err.contains("package name `std` is reserved"), "err: {err}");
    }

    #[test]
    fn rejects_reserved_std_subnamespace_project_name() {
        let path = temp_manifest(
            r#"
[project]
name = "std.collections"
version = "0.1.0"
"#,
        );
        let err = ProjectManifest::load(&path)
            .expect_err("std.* project name should be rejected")
            .to_string();
        let _ = std::fs::remove_file(path);

        assert!(err.contains("error[E2005]"), "err: {err}");
        assert!(
            err.contains("package name `std.collections` is reserved"),
            "err: {err}"
        );
    }

    #[test]
    fn accepts_non_reserved_project_name() {
        let path = temp_manifest(
            r#"
[project]
name = "stdlib_helpers"
version = "0.1.0"
"#,
        );
        let manifest = ProjectManifest::load(&path).expect("non-reserved name should load");
        let _ = std::fs::remove_file(path);

        assert_eq!(manifest.project.name, "stdlib_helpers");
    }
}

#[cfg(test)]
mod dependency_tests {
    use super::*;

    fn load(extra: &str, dependency: bool) -> Result<ProjectManifest> {
        let path = tests::temp_manifest(&format!(
            "[project]\nname = \"demo\"\nversion = \"1.2.3\"\n{extra}"
        ));
        let result = if dependency {
            ProjectManifest::load_dependency(&path)
        } else {
            ProjectManifest::load(&path)
        };
        std::fs::remove_file(path).unwrap();
        result
    }

    #[test]
    fn canonical_sources_preserve_transport() {
        assert_eq!(
            CanonicalGitUrl::new("file:///tmp/repo.git").as_str(),
            "file:///tmp/repo.git"
        );
        assert_ne!(
            CanonicalGitUrl::new("file:///tmp/repo.git"),
            CanonicalGitUrl::new("file:///tmp/repo")
        );
        assert_eq!(
            CanonicalGitUrl::new("https://github.com/a/b"),
            CanonicalGitUrl::new("https://github.com/a/b.git")
        );
        assert_ne!(
            CanonicalGitUrl::new("https://github.com/a/b"),
            CanonicalGitUrl::new("ssh://git@github.com/a/b.git")
        );
    }

    #[test]
    fn growing_dependency_tables() {
        for count in [1, 16, 256, 1024] {
            let mut source = String::from("[dependencies]\n");
            for i in 0..count {
                use std::fmt::Write;
                writeln!(
                    source,
                    "dep_{i:04} = {{ git = 'https://example.org/shared.git', version = '^1.4' }}"
                )
                .unwrap();
            }
            dependency::NORMALIZATIONS.with(|count| count.set(0));
            let m = load(&source, false).unwrap();
            assert_eq!(dependency::NORMALIZATIONS.with(|count| count.get()), count);
            assert_eq!(m.dependencies.len(), count);
            assert!(m.dependencies.values().all(|dep| matches!(dep, DependencySource::Git { url, .. } if url.as_str() == "https://example.org/shared")));
        }
    }

    #[test]
    fn sources_and_selectors() {
        for spec in [
            "path = './lib'",
            "git = 'https://example.org/lib.git'",
            "git = 'https://example.org/lib.git', version = '^1.4'",
            "git = 'x', rev = 'abc'",
            "git = 'x', branch = 'main'",
            "git = 'x', tag = 'v1.0.0'",
        ] {
            let m = load(&format!("[dependencies]\nlib = {{ {spec} }}"), false).unwrap();
            assert_eq!(m.dependencies.len(), 1);
        }
        let m = load(
            "[dependencies]\nlib = { git = 'x', version = '^1.4' }",
            false,
        )
        .unwrap();
        assert!(
            matches!(&m.dependencies["lib"], DependencySource::Git { selector: GitSelector::Version(req), .. } if req.matches(&semver::Version::new(1, 5, 0)))
        );
    }

    #[test]
    fn invalid_dependencies() {
        for spec in [
            "path = 'x', git = 'x'",
            "path = 'x', version = '1'",
            "git = 'x', version = 'bad'",
            "git = 'x', rev = ''",
            "path = ''",
            "git = ''",
            "",
            "git = 'x', typo = 'x'",
        ] {
            assert!(
                load(&format!("[dependencies]\nlib = {{ {spec} }}"), false).is_err(),
                "{spec}"
            );
        }
        let selectors = ["version", "rev", "branch", "tag"];
        for (i, a) in selectors.iter().enumerate() {
            for b in &selectors[i + 1..] {
                assert!(
                    load(
                        &format!("[dependencies]\nlib = {{ git = 'x', {a} = '1', {b} = '1' }}"),
                        false
                    )
                    .is_err()
                );
            }
        }
        for alias in ["std", "a-b", "1abc", "", "日本"] {
            let err = load(
                &format!("[dependencies]\n'{alias}' = {{ path = 'x' }}"),
                false,
            )
            .unwrap_err();
            assert!(matches!(
                err.downcast_ref::<ManifestError>(),
                Some(ManifestError::InvalidAlias(_))
            ));
        }
        assert!(
            load(
                "[dependencies]\na = { path = 'x' }\na = { path = 'y' }",
                false
            )
            .is_err()
        );
    }

    #[test]
    fn marker_and_legacy_entry() {
        assert_eq!(
            load("", false).unwrap().entry_point(Path::new("/tmp")),
            Path::new("/tmp/src/main.wi")
        );
        assert!(load("", true).is_err());
        assert!(load("[willow]\nmanifest-version = 1", true).is_ok());
        let err = load("[willow]\nmanifest-version = 7", false).unwrap_err();
        assert!(matches!(
            err.downcast_ref::<ManifestError>(),
            Some(ManifestError::UnsupportedVersion {
                found: 7,
                supported: 1
            })
        ));
        assert!(load("[willow]\nmanifest-version = '1'", false).is_err());
    }

    #[test]
    fn version_ranges() {
        for (req, yes, no) in [
            ("=1.4.2", "1.4.2", "1.4.3"),
            ("^1.4", "1.9.0", "2.0.0"),
            ("~1.4", "1.4.9", "1.5.0"),
            (">=1.2,<2", "1.8.0", "2.0.0"),
            ("1.4", "1.8.0", "2.0.0"),
            ("0.2", "0.2.9", "0.3.0"),
            ("*", "1.0.0", "1.0.0-alpha.1"),
            ("^1.0.0-alpha.1", "1.0.0-alpha.2", "1.1.0-alpha.1"),
        ] {
            let m = load(
                &format!("[dependencies]\nlib = {{ git = 'x', version = '{req}' }}"),
                false,
            )
            .unwrap();
            let DependencySource::Git {
                selector: GitSelector::Version(range),
                ..
            } = &m.dependencies["lib"]
            else {
                panic!()
            };
            assert!(range.matches(&semver::Version::parse(yes).unwrap()));
            assert!(!range.matches(&semver::Version::parse(no).unwrap()));
        }
    }

    #[test]
    fn invalid_project_version_and_missing_file() {
        let path = tests::temp_manifest("[project]\nname='demo'\nversion='1.2'");
        assert!(ProjectManifest::load(&path).is_err());
        std::fs::remove_file(&path).unwrap();
        assert!(ProjectManifest::load(&path).is_err());
    }
}

#[cfg(test)]
mod rust_manifest_tests {
    use super::*;

    /// A real directory, because bridge resolution touches the file system.
    struct Project(PathBuf);

    impl Project {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let root = std::env::temp_dir().join(format!(
                "willow-rust-manifest-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&root).unwrap();
            Self(std::fs::canonicalize(root).unwrap())
        }

        fn load(&self, extra: &str) -> Result<ProjectManifest> {
            let path = self.0.join("project.toml");
            std::fs::write(
                &path,
                format!("[project]\nname = \"demo\"\nversion = \"1.2.3\"\n{extra}"),
            )
            .unwrap();
            ProjectManifest::load(&path)
        }
    }

    impl Drop for Project {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn dependency(spec: &str) -> Result<RustDependency> {
        let project = Project::new();
        let manifest = project.load(&format!("[rust-dependencies]\nlib = {spec}\n"))?;
        Ok(manifest.rust_dependencies["lib"].normalize("lib")?)
    }

    fn rejection(extra: &str) -> String {
        Project::new()
            .load(extra)
            .expect_err(&format!("should reject: {extra}"))
            .to_string()
    }

    fn dependency_rejection(spec: &str) -> String {
        rejection(&format!("[rust-dependencies]\nlib = {spec}\n"))
    }

    #[test]
    fn short_and_expanded_registry_forms_agree() {
        let short = dependency("\"1.12\"").unwrap();
        assert_eq!(
            short.source,
            RustDependencySource::Registry {
                version: "1.12".into()
            }
        );
        // The requirement text reaches Cargo verbatim, not as a reformatted range.
        assert_eq!(short, dependency("{ version = \"1.12\" }").unwrap());
        assert!(short.default_features);
        assert!(short.features.is_empty());
    }

    #[test]
    fn git_sources_carry_rev_tag_or_default_selector() {
        for (spec, expected) in [
            (
                "{ git = 'https://example.org/c.git', rev = '63d8c7' }",
                RustGitSelector::Revision("63d8c7".into()),
            ),
            (
                "{ git = 'https://example.org/c.git', tag = 'v2.1.0' }",
                RustGitSelector::Tag("v2.1.0".into()),
            ),
            (
                "{ git = 'https://example.org/c.git' }",
                RustGitSelector::Default,
            ),
        ] {
            let RustDependencySource::Git { url, selector } = dependency(spec).unwrap().source
            else {
                panic!("{spec} should be a git source");
            };
            assert_eq!(url.as_str(), "https://example.org/c");
            assert_eq!(selector, expected, "{spec}");
        }
    }

    #[test]
    fn path_sources_may_leave_the_project_root() {
        assert_eq!(
            dependency("{ path = '../my-native' }").unwrap().source,
            RustDependencySource::Path {
                path: "../my-native".into()
            }
        );
    }

    #[test]
    fn features_and_default_features_are_preserved() {
        let json = dependency("{ version = '1', features = ['preserve_order'] }").unwrap();
        assert_eq!(json.features, ["preserve_order"]);
        assert!(json.default_features);
        let foo =
            dependency("{ version = '2', default-features = false, features = ['fast'] }").unwrap();
        assert_eq!(foo.features, ["fast"]);
        assert!(!foo.default_features);
        // Features and default-features are orthogonal to the source kind.
        assert!(
            !dependency("{ path = '../n', default-features = false }")
                .unwrap()
                .default_features
        );
    }

    #[test]
    fn optional_true_is_rejected_and_optional_false_is_accepted() {
        let error = dependency_rejection("{ version = '1', optional = true }");
        assert!(error.contains("error[E2012]"), "{error}");
        assert!(error.contains("rust_dependency_invalid"), "{error}");
        assert!(
            error.contains("`optional = true` is not supported"),
            "{error}"
        );
        assert!(dependency("{ version = '1', optional = false }").is_ok());
    }

    #[test]
    fn branch_is_rejected_by_name_rather_than_as_an_unknown_key() {
        let error = dependency_rejection("{ git = 'x', branch = 'main' }");
        assert!(error.contains("rust_dependency_invalid"), "{error}");
        assert!(error.contains("use `rev` or `tag`"), "{error}");
    }

    #[test]
    fn mixed_sources_and_stray_selectors_are_rejected() {
        for spec in [
            "{ version = '1', git = 'x' }",
            "{ version = '1', path = '../n' }",
            "{ git = 'x', path = '../n' }",
            "{ version = '1', git = 'x', path = '../n' }",
            "{ git = 'x', rev = 'a', tag = 'v1' }",
            "{ version = '1', rev = 'a' }",
            "{ path = '../n', tag = 'v1' }",
            "{}",
        ] {
            let error = dependency_rejection(spec);
            assert!(error.contains("rust_dependency_invalid"), "{spec}: {error}");
        }
    }

    #[test]
    fn unknown_keys_and_malformed_values_are_rejected() {
        for spec in [
            "{ version = '1', typo = 'x' }",
            "{ version = '1', registry = 'private' }",
            "{ version = 'not a version' }",
            "{ version = '' }",
            "{ git = '' }",
            "{ path = '' }",
            "{ git = 'x', rev = '  ' }",
            "{ version = '1', features = [''] }",
            "{ version = 1 }",
            "true",
        ] {
            assert!(
                !dependency_rejection(spec).is_empty(),
                "{spec} should be rejected"
            );
        }
    }

    #[test]
    fn aliases_follow_cargo_naming_not_willow_import_naming() {
        // Hyphens are legal Cargo package names and must survive, unlike in
        // `[dependencies]`, where the alias becomes a Willow identifier.
        let project = Project::new();
        let manifest = project
            .load("[rust-dependencies]\nserde-json = '1'\n_private = '1'\n")
            .unwrap();
        assert_eq!(manifest.rust_dependencies.len(), 2);
        for alias in ["1abc", "", "日本", "a.b", "a b", "-lead"] {
            let error = rejection(&format!("[rust-dependencies]\n'{alias}' = '1'\n"));
            assert!(
                error.contains("rust_dependency_invalid"),
                "{alias}: {error}"
            );
        }
    }

    #[test]
    fn removed_bridge_key_reports_module_migration_for_every_value() {
        for extra in [
            "[rust]\nbridge = 'bridge.rs'",
            "[rust]\nbridge = 'missing.rs'",
            "[rust]\nbridge = '../outside.rs'",
            "[rust]\nbridge = '/tmp/outside.rs'",
            "[rust]\nbridge = ''",
            "[rust]\nbridge = '.'",
            "[rust]\nbridge = 42",
            "[rust]\nbridge = false",
            "[rust]\nbridge = ['bridge.rs']",
            "[rust]\nbridge = { path = 'bridge.rs' }",
            "[rust]\nbridge = 'bridge.rs'\nextra = 1",
            "[rust]",
            "rust = { bridge = 'bridge.rs' }\n[project]\nname='demo'\nversion='1.2.3'",
        ] {
            // The last spelling starts at the document root; the fixture's
            // project section would otherwise make it a project-local key.
            let error = if extra.starts_with("rust =") {
                let path = tests::temp_manifest(extra);
                let error = ProjectManifest::load(&path).unwrap_err().to_string();
                std::fs::remove_file(path).unwrap();
                error
            } else {
                rejection(extra)
            };
            for expected in [
                "error[E2012]",
                "rust_bridge_removed",
                "src/<name>.rs",
                "import <name>;",
                "remove the `[rust]` section",
                "[rust-dependencies]",
            ] {
                assert!(error.contains(expected), "{extra}: {error}");
            }
        }
    }

    #[test]
    fn removed_bridge_rejects_existing_files_without_loading_them() {
        let project = Project::new();
        std::fs::write(project.0.join("bridge.rs"), "pub fn f() {}\n").unwrap();
        let error = project.load("[rust]\nbridge = 'bridge.rs'").unwrap_err();
        assert!(error.to_string().contains("rust_bridge_removed"), "{error}");
        assert_eq!(
            std::fs::read_to_string(project.0.join("bridge.rs")).unwrap(),
            "pub fn f() {}\n"
        );
    }

    #[test]
    fn rust_sections_do_not_disturb_willow_dependency_parsing() {
        let project = Project::new();
        let manifest = project
            .load(
                "[dependencies]\nhttp = { git = 'https://example.org/h.git', version = '^1.4' }\n\n[rust-dependencies]\nregex = '1.12'\n",
            )
            .unwrap();
        assert_eq!(manifest.dependencies.len(), 1);
        assert_eq!(manifest.rust_dependencies.len(), 1);
        // A manifest without Rust dependencies keeps that table empty.
        let plain = project.load("").unwrap();
        assert!(plain.rust_dependencies.is_empty());
    }
}
