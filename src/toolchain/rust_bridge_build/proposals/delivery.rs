use super::*;
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Staging(PathBuf);
impl Staging {
    fn new(parent: &Path) -> Result<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let path = parent.join(format!(
                ".willow-proposal-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }
}
impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Atomic no-replacement directory publication, including an empty destination
/// created concurrently by another process. No source-project mutation occurs.
fn publish(from: &Path, to: &Path) -> Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::os::unix::ffi::OsStrExt;
        let from = std::ffi::CString::new(from.as_os_str().as_bytes())?;
        let to = std::ffi::CString::new(to.as_os_str().as_bytes())?;
        #[cfg(target_os = "linux")]
        let result = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                from.as_ptr(),
                libc::AT_FDCWD,
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        #[cfg(target_os = "macos")]
        let result = {
            unsafe extern "C" {
                fn renamex_np(
                    from: *const std::ffi::c_char,
                    to: *const std::ffi::c_char,
                    flags: u32,
                ) -> i32;
            }
            // Darwin RENAME_EXCL forbids replacing any existing destination.
            unsafe { renamex_np(from.as_ptr(), to.as_ptr(), 4) }
        };
        if result != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::ffi::OsStrExt;
        unsafe extern "system" {
            fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
        }
        // `fs::rename` may replace an existing empty directory on Windows.
        // MoveFileExW without MOVEFILE_REPLACE_EXISTING fails instead.
        let wide = |path: &Path| -> Vec<u16> {
            path.as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect()
        };
        let (from, to) = (wide(from), wide(to));
        if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = (from, to);
        anyhow::bail!("ProposalUnavailable: atomic directory publication unsupported")
    }
}

fn manifest(project: &crate::project::ProjectManifest, root: &Path) -> Result<String> {
    let mut deps = project.rust_dependencies.clone();
    for dependency in deps.values_mut() {
        if let Some(path) = &mut dependency.path {
            *path = fs::canonicalize(root.join(&*path))?
                .to_str()
                .context("non UTF-8 dependency path")?
                .into();
        }
    }
    #[derive(Serialize)]
    struct Manifest {
        project: Project,
        #[serde(rename = "rust-dependencies")]
        deps: std::collections::BTreeMap<String, crate::project::RustDependencySpec>,
    }
    #[derive(Serialize)]
    struct Project {
        name: &'static str,
        version: &'static str,
    }
    Ok(toml::to_string(&Manifest {
        project: Project {
            name: "rust_proposal",
            version: "0.1.0",
        },
        deps,
    })?)
}

/// Compile a complete candidate with ordinary native-module lowering, then
/// publish into a new destination. Rejected selections never reach Cargo.
pub fn generate(
    proposal: &Proposal,
    doc: &d::Document,
    project: &crate::project::ProjectManifest,
    root: &Path,
    destination: &Path,
    options: &BridgeOptions,
) -> Result<()> {
    ensure!(
        proposal.schema == SCHEMA && proposal.discovery_identity == doc.identity.digest(),
        failure(Reason::Type, "proposal identity mismatch")
    );
    ensure!(
        proposal.items.iter().all(|i| i.status == Status::Supported) && !proposal.items.is_empty(),
        "ProposalRejected: review item reasons; use explicit adapters"
    );
    ensure!(
        fs::symlink_metadata(destination).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
        failure(Reason::Collision, "destination already exists")
    );
    let parent = fs::canonicalize(
        destination
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new(".")),
    )?;
    let destination = parent.join(
        destination
            .file_name()
            .context(failure(Reason::Collision, "invalid destination"))?,
    );
    let staging = Staging::new(&parent)?;
    fs::create_dir(staging.0.join("src"))?;
    fs::write(staging.0.join("project.toml"), manifest(project, root)?)?;
    fs::write(staging.0.join("src/proposed.rs"), &proposal.rust_source)?;
    fs::write(
        staging.0.join("src/main.wi"),
        format!("{}\nfn main() {{}}\n", proposal.willow_source),
    )?;
    let candidate = crate::project::ProjectManifest::load(&staging.0.join("project.toml"))?;
    let entry = staging.0.join("src/main.wi");
    let mut compiler_options = crate::CompilerOptions::debug();
    compiler_options.offline = options.offline;
    let snapshot = crate::CompilerSession::new(
        entry.to_str().context("non UTF-8 proposal path")?,
        "",
        &compiler_options,
        Some(staging.0.clone()),
    )
    .analysis_for_edit_with_emitter(&mut crate::diagnostics::HumanEmitter)?;
    let mut options = options.clone();
    options.read_only = false;
    // The current lock is neither consumed nor published. This is a distinct
    // candidate project; Cargo owns its resolution and diagnostics.
    options.symbols = snapshot.semantic.rust_bridges.clone();
    options.target = Some(doc.identity.target.clone());
    ensure!(
        options.symbols.len() == proposal.items.len()
            && options
                .symbols
                .iter()
                .all(|s| s.effects == proposal.effects && !s.has_assumptions()),
        failure(Reason::Type, "conservative bridge lowering mismatch")
    );
    let build = build_bridge(&candidate, &staging.0, &options, true)?
        .context(failure(Reason::Type, "missing compiled bridge"))?;
    // Metadata from a different package version must not authorize this output.
    let root_node = build.metadata["resolve"]["nodes"]
        .as_array()
        .context("missing Cargo nodes")?
        .iter()
        .find(|n| n["id"] == build.metadata["resolve"]["root"])
        .context("missing Cargo root")?;
    ensure!(
        root_node["deps"]
            .as_array()
            .context("missing Cargo dependencies")?
            .iter()
            .any(|dep| dep["name"] == proposal.cargo_alias
                && dep["pkg"]
                    .as_str()
                    .is_some_and(|id| hash(id.as_bytes()) == doc.identity.package.identity)),
        failure(Reason::Type, "Cargo alias identity changed")
    );
    let package = build.metadata["packages"]
        .as_array()
        .context("missing Cargo packages")?
        .iter()
        .find(|p| {
            p["id"]
                .as_str()
                .is_some_and(|id| hash(id.as_bytes()) == doc.identity.package.identity)
        })
        .context(failure(Reason::Type, "Cargo package identity changed"))?;
    ensure!(
        package["name"] == doc.identity.package.name
            && package["version"] == doc.identity.package.version,
        failure(Reason::Type, "Cargo package changed")
    );
    let node = build.metadata["resolve"]["nodes"]
        .as_array()
        .context("missing Cargo nodes")?
        .iter()
        .find(|n| n["id"] == package["id"])
        .context("missing Cargo node")?;
    let mut features: Vec<String> = serde_json::from_value(node["features"].clone())?;
    features.sort_unstable();
    let mut expected = doc.identity.features.clone();
    expected.sort_unstable();
    ensure!(
        features == expected,
        failure(Reason::Type, "Cargo features changed")
    );
    drop(build);
    // Keep only review material, never cache objects or transient lock files.
    fs::write(
        staging.0.join("proposal.json"),
        serde_json::to_vec_pretty(proposal)?,
    )?;
    for path in [".willow", ".willow-edits", "target"] {
        let path = staging.0.join(path);
        if path.is_dir() {
            fs::remove_dir_all(path)?;
        }
    }
    let lock = staging.0.join("project.lock");
    if lock.exists() {
        fs::remove_file(lock)?;
    }
    publish(&staging.0, &destination).context(failure(
        Reason::Collision,
        "cannot publish candidate without replacement",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn proposal_publication_never_replaces_existing_directory() {
        let stage = Staging::new(&std::env::temp_dir()).expect("temporary stage");
        let from = stage.0.join("from");
        let to = stage.0.join("to");
        fs::create_dir(&from).expect("source");
        fs::create_dir(&to).expect("destination");
        assert!(publish(&from, &to).is_err());
        assert!(from.is_dir() && to.is_dir());
    }
}
