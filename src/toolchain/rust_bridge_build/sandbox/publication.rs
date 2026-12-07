//! Stage the complete output bundle before replacing any user-visible path.
use super::*;

pub(crate) struct Publication {
    #[cfg(target_os = "linux")]
    target: PathBuf,
    stage: Stage,
}
impl Publication {
    pub(crate) fn new(output: &str, policy: &Policy) -> Result<Self> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (output, policy);
            bail!("SandboxUnavailable: no verified output backend")
        }
        #[cfg(target_os = "linux")]
        {
            linux::Backend::new(policy)?;
            let output = Path::new(output);
            let parent = canonicalize(
                output
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new(".")),
            )?;
            let target = parent.join(
                output
                    .file_name()
                    .context("SandboxInvalidOutput: missing output name")?,
            );
            for path in [
                &target,
                &crate::toolchain::source_map_path(target.to_str().context("non UTF-8 output")?),
            ] {
                regular_or_missing(path)?;
            }
            let native = willow_abi::native::directory(&target).map_err(anyhow::Error::msg)?;
            match fs::symlink_metadata(&native) {
                Ok(metadata) => anyhow::ensure!(
                    metadata.is_dir(),
                    "SandboxInvalidOutput: native distribution must be a directory"
                ),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => {
                    return Err(error)
                        .context("SandboxInvalidOutput: native distribution path is invalid");
                }
            }
            // Validates existing ownership and path lengths without replacing it.
            crate::toolchain::native::distribution::prepare(&target, &[])?;
            let stage = Stage::create(&parent)?;
            Ok(Self { target, stage })
        }
    }
    pub(crate) fn output(&self) -> PathBuf {
        self.stage.path.join("program")
    }
    pub(crate) fn publish(self, bridge: Option<&BridgeBuild>) -> Result<()> {
        #[cfg(not(target_os = "linux"))]
        {
            let _ = bridge;
            bail!("SandboxUnavailable: no verified publication backend")
        }
        #[cfg(target_os = "linux")]
        {
            self.publish_with(bridge, || Ok(()))
        }
    }
    #[cfg(target_os = "linux")]
    fn publish_with(
        self,
        bridge: Option<&BridgeBuild>,
        after_locks: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        use crate::workspace_transaction::{FileChange, WorkspaceFileTransaction, read_optional};
        let output = self.output();
        let target = self.target.to_str().context("non UTF-8 output")?;
        let staged = output.to_str().context("non UTF-8 staged output")?;
        let mut changes = vec![
            Change::new(&self.stage.path, 0, self.target.clone(), output.clone())?,
            Change::new(
                &self.stage.path,
                1,
                crate::toolchain::source_map_path(target),
                crate::toolchain::source_map_path(staged),
            )?,
            Change::new(
                &self.stage.path,
                2,
                willow_abi::native::directory(&self.target).map_err(anyhow::Error::msg)?,
                willow_abi::native::directory(&output).map_err(anyhow::Error::msg)?,
            )?,
        ];
        let publication = bridge.and_then(|b| {
            b.sandbox_context
                .as_ref()
                .and_then(|c| c.publication.as_ref().map(|o| (b, c, o)))
        });
        let paths = ["project.lock", ".willow/rust/Cargo.lock"];
        let transaction = publication
            .map(|(_, c, _)| WorkspaceFileTransaction::open(&c.root))
            .transpose()?;
        let before = publication
            .map(|(_, c, _)| {
                paths
                    .iter()
                    .map(|p| read_optional(&c.root.join(p)))
                    .collect::<Result<Vec<_>>>()
            })
            .transpose()?;
        // Ordinary abandoned build stages can be swept. Publication backups
        // must survive an interrupted host or an IO failure during rollback.
        fs::write(
            self.stage.path.join(".owner"),
            b"willow-sandbox-publication-v1",
        )?;
        let mut locks_attempted = false;
        let result = (|| {
            for change in &mut changes {
                change.install()?;
            }
            if let Some((build, context, options)) = publication {
                locks_attempted = true;
                build.persist_resolution(&context.root, options)?;
            }
            after_locks()?;
            crate::workspace_transaction::sync_directory(
                self.target.parent().expect("output parent"),
            )?;
            Ok(())
        })();
        if let Err(error) = result {
            let mut errors = Vec::new();
            if locks_attempted {
                let restore = (|| -> Result<()> {
                    let (_, context, _) = publication.expect("attempted lock publication");
                    let after = paths
                        .iter()
                        .map(|p| read_optional(&context.root.join(p)))
                        .collect::<Result<Vec<_>>>()?;
                    transaction.as_ref().expect("lock transaction").publish(
                        paths
                            .into_iter()
                            .zip(after)
                            .zip(before.expect("lock snapshots"))
                            .map(|((p, a), b)| FileChange::new(p, a, b))
                            .collect(),
                    )
                })();
                if let Err(error) = restore {
                    errors.push(format!("locks: {error:#}"));
                }
            }
            for change in changes.iter_mut().rev() {
                if let Err(error) = change.rollback() {
                    errors.push(format!("{}: {error:#}", change.target.display()));
                }
            }
            if let Err(error) = crate::workspace_transaction::sync_directory(
                self.target.parent().expect("output parent"),
            ) {
                errors.push(format!("sync: {error:#}"));
            }
            if !errors.is_empty() {
                let evidence = self.stage.path.clone();
                // Preserve backups when the filesystem cannot restore them.
                std::mem::forget(self);
                bail!(
                    "SandboxInvalidOutput: publication failed: {error:#}; rollback failed: {}; backups retained at {}",
                    errors.join("; "),
                    evidence.display()
                );
            }
            return Err(error);
        }
        // Backups and intermediate artifacts are private and removed by Stage.
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn regular_or_missing(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => anyhow::ensure!(
            metadata.is_file(),
            "SandboxInvalidOutput: output must be a regular file"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => return Err(error).context("SandboxInvalidOutput: output path is invalid"),
    }
    Ok(())
}
#[cfg(target_os = "linux")]
struct Change {
    target: PathBuf,
    staged: PathBuf,
    backup: PathBuf,
    backed_up: bool,
    installed: bool,
}
#[cfg(target_os = "linux")]
impl Change {
    fn new(parent: &Path, index: usize, target: PathBuf, staged: PathBuf) -> Result<Self> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // Validate the complete bundle and make final permissions independent
        // of the caller's umask, before replacing any user-visible output.
        let owner = unsafe { libc::geteuid() };
        match fs::symlink_metadata(&staged) {
            Ok(metadata) => {
                anyhow::ensure!(
                    metadata.uid() == owner,
                    "SandboxInvalidOutput: unexpected output owner"
                );
                if index == 2 {
                    anyhow::ensure!(
                        metadata.is_dir(),
                        "SandboxInvalidOutput: distribution is not a directory"
                    );
                    fs::set_permissions(&staged, fs::Permissions::from_mode(0o700))?;
                    for entry in fs::read_dir(&staged)? {
                        let path = entry?.path();
                        let metadata = fs::symlink_metadata(&path)?;
                        anyhow::ensure!(
                            metadata.is_file() && metadata.uid() == owner,
                            "SandboxInvalidOutput: unsafe distribution entry"
                        );
                        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
                    }
                } else {
                    anyhow::ensure!(
                        metadata.is_file(),
                        "SandboxInvalidOutput: staged output is not a regular file"
                    );
                    fs::set_permissions(
                        &staged,
                        fs::Permissions::from_mode(if index == 0 { 0o700 } else { 0o600 }),
                    )?;
                }
            }
            Err(error) if index != 0 && error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error).context("SandboxInvalidOutput: missing staged output"),
        }
        Ok(Self {
            target,
            staged,
            backup: parent.join(format!("previous-{index}")),
            backed_up: false,
            installed: false,
        })
    }
    fn install(&mut self) -> Result<()> {
        match fs::symlink_metadata(&self.target) {
            Ok(_) => {
                fs::rename(&self.target, &self.backup)?;
                self.backed_up = true;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        if self.staged.try_exists()? {
            fs::rename(&self.staged, &self.target)?;
            self.installed = true;
        }
        Ok(())
    }
    fn rollback(&mut self) -> Result<()> {
        if self.installed {
            fs::rename(&self.target, &self.staged)?;
            self.installed = false;
        }
        if self.backed_up {
            fs::rename(&self.backup, &self.target)?;
            self.backed_up = false;
        }
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    #[test]
    fn output_bundle_rolls_back_late_failure_for_new_and_existing_artifacts() -> Result<()> {
        for existing in [false, true] {
            let parent = Stage::create(&std::env::temp_dir())?;
            let target = parent.path.join("program");
            let map = crate::toolchain::source_map_path(target.to_str().expect("fixture"));
            let directory = willow_abi::native::directory(&target).map_err(anyhow::Error::msg)?;
            if existing {
                fs::write(&target, b"old exe")?;
                fs::write(&map, b"old map")?;
                fs::create_dir(&directory)?;
                fs::write(directory.join("old"), b"old library")?;
            }
            // Construct directly to inject an error at the final sequence point.
            let publication = Publication {
                target: target.clone(),
                stage: Stage::create(&parent.path)?,
            };
            fs::write(publication.output(), b"new exe")?;
            fs::write(
                crate::toolchain::source_map_path(publication.output().to_str().expect("fixture")),
                b"new map",
            )?;
            let staged_dir =
                willow_abi::native::directory(&publication.output()).map_err(anyhow::Error::msg)?;
            fs::create_dir(&staged_dir)?;
            fs::write(staged_dir.join("new"), b"new library")?;
            assert!(
                publication
                    .publish_with(None, || {
                        use std::os::unix::fs::PermissionsExt;
                        assert_eq!(fs::metadata(&target)?.permissions().mode() & 0o777, 0o700);
                        assert_eq!(fs::metadata(&map)?.permissions().mode() & 0o777, 0o600);
                        assert_eq!(
                            fs::metadata(&directory)?.permissions().mode() & 0o777,
                            0o700
                        );
                        assert_eq!(
                            fs::metadata(directory.join("new"))?.permissions().mode() & 0o777,
                            0o600
                        );
                        bail!("injected final publication failure")
                    })
                    .is_err()
            );
            if existing {
                assert_eq!(fs::read(&target)?, b"old exe");
                assert_eq!(fs::read(&map)?, b"old map");
                assert_eq!(fs::read(directory.join("old"))?, b"old library");
            } else {
                assert!(!target.exists());
                assert!(!map.exists());
                assert!(!directory.exists());
            }
        }
        Ok(())
    }
    #[test]
    fn output_bundle_restores_both_locks_after_final_failure() -> Result<()> {
        use crate::package::lock::{RustLock, rust_input_hash};
        for existing in [false, true] {
            let parent = Stage::create(&std::env::temp_dir())?;
            let root = parent.path.join("source");
            fs::create_dir_all(root.join("src"))?;
            fs::write(
                root.join("project.toml"),
                "[project]\nname='publication'\nversion='0.1.0'\n",
            )?;
            fs::write(root.join("src/main.wi"), "fn main() {}")?;
            let project = ProjectManifest::load(&root.join("project.toml"))?;
            let mut options = BridgeOptions::new(BuildMode::Debug)?;
            options.offline = true;
            let directory = parent.path.join("bridge");
            fs::create_dir(&directory)?;
            let old_lock = b"version = 3\n";
            fs::write(directory.join("Cargo.lock"), old_lock)?;
            let mut bridge = BridgeBuild {
                directory: directory.clone(),
                cache_key: String::new(),
                review_fingerprint: String::new(),
                target: String::new(),
                staticlib: None,
                messages: CargoMessages::default(),
                metadata: Value::Null,
                direct_dependencies: Value::Null,
                toolchain: RustToolchain {
                    cargo: PathBuf::new(),
                    rustc: PathBuf::new(),
                    cargo_version: String::new(),
                    rustc_version: String::new(),
                    host: String::new(),
                },
                _lease: File::create(directory.join("lease"))?,
                _project_lease: None,
                _sandbox_stage: None,
                resolution: RustLock {
                    modules: true,
                    cargo_lock_hash: hash_source_bytes(old_lock),
                    bridge_input_hash: rust_input_hash(
                        &project,
                        &options.wrapper_schema,
                        &options.abi_revision,
                    )?,
                    dependencies: Default::default(),
                },
                sandbox_context: Some(BuildContext {
                    root: root.clone(),
                    policy: Policy::default(),
                    publication: Some(options.clone()),
                }),
            };
            if existing {
                bridge.persist_resolution(&root, &options)?;
            }
            let paths = [
                root.join("project.lock"),
                root.join(".willow/rust/Cargo.lock"),
            ];
            let before = paths
                .iter()
                .map(|p| crate::workspace_transaction::read_optional(p))
                .collect::<Result<Vec<_>>>()?;
            let next_lock = b"version = 3\n# changed resolution\n";
            fs::write(directory.join("Cargo.lock"), next_lock)?;
            bridge.resolution.cargo_lock_hash = hash_source_bytes(next_lock);
            let target = parent.path.join("program");
            if existing {
                fs::write(&target, b"old executable")?;
            }
            let publication = Publication {
                target: target.clone(),
                stage: Stage::create(&parent.path)?,
            };
            fs::write(publication.output(), b"new executable")?;
            assert!(
                publication
                    .publish_with(Some(&bridge), || {
                        assert_eq!(fs::read(&paths[1])?, next_lock);
                        assert!(paths[0].is_file());
                        bail!("injected failure after both locks and outputs were published")
                    })
                    .is_err()
            );
            for (path, before) in paths.iter().zip(before) {
                assert_eq!(crate::workspace_transaction::read_optional(path)?, before);
            }
            if existing {
                assert_eq!(fs::read(&target)?, b"old executable");
            } else {
                assert!(!target.exists());
            }
        }
        Ok(())
    }
}
