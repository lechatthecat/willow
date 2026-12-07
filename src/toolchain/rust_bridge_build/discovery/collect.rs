use super::*;
use std::collections::{BTreeMap, HashMap};

/// The caller selects an already installed toolchain directory. Discovery never
/// runs rustup, sets RUSTC_BOOTSTRAP, or installs a compiler component.
#[derive(Debug, Clone)]
pub struct Request {
    pub toolchain: PathBuf,
    pub package: String,
    pub limits: Limits,
}

fn executable(root: &Path, name: &str) -> PathBuf {
    root.join("bin")
        .join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
}
fn version(program: &Path) -> Result<String> {
    let output = Command::new(program)
        .arg("--version")
        .output()
        .map_err(|_| unavailable("configured provider tool is missing"))?;
    if !output.status.success() {
        return Err(unavailable("configured provider tool failed"));
    }
    let version = String::from_utf8(output.stdout).map_err(|_| invalid())?;
    let version = version.trim();
    anyhow::ensure!(
        version.len() <= 200
            && version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b" .-()_".contains(&b)),
        failure("DiscoveryInvalidData", "invalid provider version")
    );
    Ok(version.into())
}

/// Keep raw subprocess diagnostics private: Cargo can print registry URLs,
/// credentials, custom build-script output and arbitrary environment values.
fn cargo_error(error: anyhow::Error) -> anyhow::Error {
    let message = error.to_string();
    if message.starts_with("rust_lockfile_stale") {
        failure(
            "DiscoveryCargoFailure",
            "locked resolution rejected; refresh the Rust lock explicitly",
        )
    } else {
        failure("DiscoveryCargoFailure", "Cargo metadata failed")
    }
}

fn policy_identity(options: &BridgeOptions) -> String {
    let environment: BTreeMap<_, _> = std::env::vars_os()
        .map(|(key, value)| {
            (
                key.to_string_lossy().into_owned(),
                hash(value.as_encoded_bytes()),
            )
        })
        .collect();
    hash(
        &serde_json::to_vec(&(
            options.locked,
            options.offline,
            &options.sandbox,
            environment,
        ))
        .expect("policy serializes"),
    )
}

/// Scan source trees once across overlapping Cargo packages. Only digests leave
/// this function; private directories, build outputs and symlinks are excluded.
/// The generated provider bytes are also in the identity, so environment-driven
/// generation can never reuse an old normalized result.
fn sources(metadata: &Value, limits: Limits) -> Result<String> {
    let mut roots = std::collections::BTreeSet::new();
    for package in metadata["packages"].as_array().ok_or_else(invalid)? {
        if package["id"] == metadata["resolve"]["root"] {
            continue;
        }
        let path = Path::new(package["manifest_path"].as_str().ok_or_else(invalid)?);
        let directory =
            fs::canonicalize(path.parent().ok_or_else(invalid)?).map_err(|_| invalid())?;
        anyhow::ensure!(
            !directory
                .components()
                .any(|c| matches!(c.as_os_str().to_str(), Some("requirements" | ".beads"))),
            failure("DiscoveryPolicyDenied", "private source root")
        );
        roots.insert(directory);
    }
    let mut seen = std::collections::HashSet::new();
    let mut entries = BTreeMap::new();
    let mut count = 0usize;
    let mut bytes = 0usize;
    for root in roots {
        let mut pending = vec![root];
        while let Some(path) = pending.pop() {
            if !seen.insert(path.clone()) {
                continue;
            }
            count += 1;
            anyhow::ensure!(
                count <= limits.nodes,
                failure("DiscoveryInvalidData", "source node budget exceeded")
            );
            let metadata = fs::symlink_metadata(&path).map_err(|_| invalid())?;
            if metadata.file_type().is_symlink() {
                return Err(failure(
                    "DiscoveryInvalidData",
                    "source symlinks require a manual adapter",
                ));
            }
            if metadata.is_dir() {
                for entry in fs::read_dir(&path).map_err(|_| invalid())? {
                    let entry = entry.map_err(|_| invalid())?;
                    if matches!(
                        entry.file_name().to_str(),
                        Some("target" | ".git" | ".willow" | "requirements" | "docs" | ".beads")
                    ) {
                        continue;
                    }
                    anyhow::ensure!(
                        count + pending.len() < limits.nodes,
                        failure("DiscoveryInvalidData", "source node budget exceeded")
                    );
                    pending.push(entry.path());
                }
            } else if metadata.is_file() {
                let remaining = limits.bytes.checked_sub(bytes).ok_or_else(invalid)?;
                anyhow::ensure!(
                    metadata.len() <= remaining as u64,
                    failure("DiscoveryInvalidData", "source byte budget exceeded")
                );
                let mut content = Vec::new();
                File::open(&path)?
                    .take((remaining as u64).saturating_add(1))
                    .read_to_end(&mut content)?;
                anyhow::ensure!(
                    content.len() <= remaining,
                    failure("DiscoveryInvalidData", "source byte budget exceeded")
                );
                bytes += content.len();
                entries.insert(hash(path.as_os_str().as_encoded_bytes()), hash(&content));
            }
        }
    }
    Ok(hash(&serde_json::to_vec(&entries)?))
}

struct OutputDirectory(PathBuf);
impl Drop for OutputDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn command(
    build: &BridgeBuild,
    options: &BridgeOptions,
    rustdoc: &Path,
    package: &str,
    output: &Path,
    root: &Path,
) -> Command {
    let mut command = Command::new(&build.toolchain.cargo);
    command
        .current_dir(root)
        .env("RUSTC", &build.toolchain.rustc)
        .env("RUSTDOC", rustdoc)
        .args(["rustdoc", "--manifest-path"])
        .arg(build.directory.join("Cargo.toml"))
        .args([
            "--package",
            package,
            "--lib",
            "--target",
            &build.target,
            "--target-dir",
        ])
        .arg(output);
    // Dependency feature selection belongs to the generated root manifest.
    // Cargo rejects --features for a selected non-workspace dependency.
    if options.offline {
        command.arg("--offline");
    }
    if options.locked {
        command.arg("--locked");
    }
    command.args(["--", "-Z", "unstable-options", "--output-format", "json"]);
    command
}

struct Selection<'a> {
    id: &'a str,
    package: &'a Value,
    aliases: Vec<String>,
    features: Vec<String>,
    library_name: &'a str,
}
#[allow(clippy::too_many_lines, reason = "One indexed Cargo graph projection")]
fn select<'a>(metadata: &'a Value, selector: &str) -> Result<Selection<'a>> {
    let packages: HashMap<_, _> = metadata["packages"]
        .as_array()
        .ok_or_else(invalid)?
        .iter()
        .map(|p| Ok((p["id"].as_str().ok_or_else(invalid)?, p)))
        .collect::<Result<_>>()?;
    let nodes: HashMap<_, _> = metadata["resolve"]["nodes"]
        .as_array()
        .ok_or_else(invalid)?
        .iter()
        .map(|p| Ok((p["id"].as_str().ok_or_else(invalid)?, p)))
        .collect::<Result<_>>()?;
    let root_id = metadata["resolve"]["root"].as_str().ok_or_else(invalid)?;
    let root_node = nodes.get(root_id).ok_or_else(invalid)?;
    let direct = root_node["deps"].as_array().ok_or_else(invalid)?;
    let mut aliases: HashMap<&str, Vec<String>> = HashMap::new();
    for dep in direct {
        aliases
            .entry(dep["pkg"].as_str().ok_or_else(invalid)?)
            .or_default()
            .push(dep["name"].as_str().ok_or_else(invalid)?.into());
    }
    let mut matches = aliases
        .iter()
        .filter(|(id, names)| **id == selector || names.iter().any(|name| name == selector));
    let (&id, names) = matches
        .next()
        .ok_or_else(|| unavailable("select a resolved direct package ID or alias"))?;
    anyhow::ensure!(
        matches.next().is_none(),
        failure("DiscoveryInvalidData", "ambiguous package selector")
    );
    let package = *packages.get(id).ok_or_else(invalid)?;
    let library = package["targets"]
        .as_array()
        .ok_or_else(invalid)?
        .iter()
        .find(|t| {
            t["kind"]
                .as_array()
                .is_some_and(|k| k.iter().any(|v| v == "lib" || v == "rlib"))
        })
        .ok_or_else(|| unavailable("package has no library target"))?;
    let library_name = library["name"].as_str().ok_or_else(invalid)?;
    anyhow::ensure!(
        library_name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_'),
        failure("DiscoveryInvalidData", "invalid library name")
    );
    let mut features: Vec<String> = nodes.get(id).ok_or_else(invalid)?["features"]
        .as_array()
        .ok_or_else(invalid)?
        .iter()
        .map(|f| f.as_str().map(str::to_owned).ok_or_else(invalid))
        .collect::<Result<_>>()?;
    features.sort_unstable();
    features.dedup();
    let mut aliases = names.clone();
    aliases.sort_unstable();
    Ok(Selection {
        id,
        package,
        aliases,
        features,
        library_name,
    })
}

/// Explicit opt-in only. No discovery data is fed back into adapter lowering.
#[allow(
    clippy::too_many_lines,
    reason = "Keep collection, identity and publication ordering visible"
)]
pub fn discover(
    project: &ProjectManifest,
    root: &Path,
    options: &BridgeOptions,
    request: &Request,
) -> Result<Value> {
    // This backend cannot transfer a user-selected doc toolchain into the strict
    // sandbox worker. Fail before any process runs instead of weakening policy.
    anyhow::ensure!(
        options.sandbox.is_none(),
        failure(
            "DiscoveryPolicyDenied",
            "provider generation is unavailable under this sandbox policy; use an explicit Rust adapter"
        )
    );
    eprintln!(
        "note: API discovery may execute Cargo build scripts and procedural macros, including child processes, with your current user privileges."
    );
    let toolchain = fs::canonicalize(&request.toolchain)
        .map_err(|_| unavailable("configured toolchain is missing"))?;
    let rustdoc = executable(&toolchain, "rustdoc");
    let mut options = options.clone();
    options.cargo = executable(&toolchain, "cargo");
    options.rustc = executable(&toolchain, "rustc");
    // Tool availability is distinct from a failed Cargo operation. Probe every
    // configured executable before resolution or creating any cache artifacts.
    let provider_version = version(&rustdoc)?;
    let cargo_version = version(&options.cargo)?;
    let compiler_version = version(&options.rustc)?;
    options.read_only = true;
    // Resolution needs a generated Cargo root, but discovery must never replace
    // the normal build's captured symbols, wrapper source or warm artifacts.
    options.cache_root = options.cache_root.join("rust-discovery");
    let build = inspect_bridge(project, root, &options)
        .map_err(cargo_error)?
        .ok_or_else(|| unavailable("no Rust dependencies"))?;
    let selected = select(&build.metadata, &request.package)?;
    let Selection {
        id,
        package,
        aliases,
        features,
        library_name,
    } = selected;
    let source_digest = sources(&build.metadata, request.limits)?;
    let lock_digest = hash_file(&build.directory.join("Cargo.lock"))?;
    // The bridge lease serializes requests for this cache directory. A fresh
    // target directory means a killed provider cannot donate a stale JSON file.
    let output = build.directory.join("discovery-provider-work");
    if output.exists() {
        fs::remove_dir_all(&output)?;
    }
    fs::create_dir(&output)?;
    let output = OutputDirectory(output);
    let result = command(&build, &options, &rustdoc, id, &output.0, root)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map_err(|_| unavailable("provider could not start"))?;
    if !result.success() {
        return Err(failure(
            "DiscoveryCargoFailure",
            "rustdoc generation failed; use an explicit Rust adapter",
        ));
    }
    let bytes = read_bounded(
        &output
            .0
            .join(&build.target)
            .join("doc")
            .join(format!("{library_name}.json")),
        request.limits,
    )?;
    anyhow::ensure!(
        source_digest == sources(&build.metadata, request.limits)?
            && lock_digest == hash_file(&build.directory.join("Cargo.lock"))?,
        failure("DiscoveryInvalidData", "inputs changed during collection")
    );
    let cfg_output = Command::new(&build.toolchain.rustc)
        .args(["--print", "cfg", "--target", &build.target])
        .output()
        .map_err(|_| unavailable("compiler cfg query failed"))?;
    anyhow::ensure!(
        cfg_output.status.success(),
        failure("DiscoveryCargoFailure", "compiler cfg query failed")
    );
    let mut cfg: Vec<_> = String::from_utf8(cfg_output.stdout)
        .map_err(|_| invalid())?
        .lines()
        .map(str::to_owned)
        .collect();
    cfg.sort_unstable();
    let identity = Identity {
        schema: SCHEMA,
        package: Package {
            identity: hash(id.as_bytes()),
            name: package["name"].as_str().ok_or_else(invalid)?.into(),
            version: package["version"].as_str().ok_or_else(invalid)?.into(),
            aliases,
        },
        source_digest,
        lock_digest,
        cargo_version,
        compiler_version,
        provider_version,
        provider_format: PROVIDER_FORMAT,
        target: build.target.clone(),
        features,
        cfg,
        cfg_complete: false,
        policy_digest: policy_identity(&options),
        provider_digest: hash(&bytes),
    };
    let source_root = Path::new(package["manifest_path"].as_str().ok_or_else(invalid)?)
        .parent()
        .ok_or_else(invalid)?;
    let document =
        super::import::normalize_with_root(&bytes, identity, request.limits, Some(source_root))?;
    let path = publish(&build.directory, &document)?;
    Ok(
        json!({"schema":SCHEMA, "kind":"rust.discover", "ok":true, "document": document, "cache":path,
        "provider_invocations":1, "rust_dependency_build_execution_notice":{"build_time_code_execution_possible":true,"process_tree_policy":"current_user_privileges"}}),
    )
}

#[cfg(test)]
pub(super) fn policy_digest(options: &BridgeOptions) -> String {
    policy_identity(options)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    reason = "Synthetic Cargo graph fixtures fail directly"
)]
mod tests {
    use super::*;
    #[test]
    fn discovery_cargo_failure_redacts_credentials_and_environment_text() {
        let error = cargo_error(anyhow::anyhow!(
            "registry https://user:password@host TOKEN=sentinel"
        ));
        let output = crate::package::CommandErrorFamily::Rust.render(&error);
        assert_eq!(output["error"]["kind"], "DiscoveryCargoFailure");
        let text = output.to_string();
        assert!(!text.contains("password") && !text.contains("sentinel"));
    }
    #[test]
    fn discovery_cargo_projection_preserves_aliases_and_multiple_versions() {
        let metadata = json!({"packages":[
            {"id":"one","name":"same","version":"1.0.0","targets":[{"kind":["lib"],"name":"library_one"}]},
            {"id":"two","name":"same","version":"2.0.0","targets":[{"kind":["lib"],"name":"library_two"}]}
        ],"resolve":{"root":"root","nodes":[
            {"id":"root","deps":[{"name":"renamed_old","pkg":"one"},{"name":"renamed_new","pkg":"two"}]},
            {"id":"one","features":["old"]},{"id":"two","features":["new"]}
        ]}});
        let old = select(&metadata, "renamed_old").unwrap();
        let new = select(&metadata, "two").unwrap();
        assert_eq!(old.id, "one");
        assert_eq!(old.library_name, "library_one");
        assert_eq!(old.features, ["old"]);
        assert_eq!(new.id, "two");
        assert_eq!(new.package["version"], "2.0.0");
        assert_eq!(new.aliases, ["renamed_new"]);
        assert!(select(&metadata, "same").is_err());
        let mut ambiguous = metadata.clone();
        ambiguous["resolve"]["nodes"][0]["deps"][1]["name"] = json!("renamed_old");
        assert!(select(&ambiguous, "renamed_old").is_err());
    }
    #[test]
    fn discovery_provider_command_keeps_target_tools_and_lock_network_policy() {
        let temp = super::super::tests::Temp::new();
        let mut options = BridgeOptions::new(BuildMode::Debug).unwrap();
        let build = BridgeBuild {
            toolchain: RustToolchain {
                cargo: "pinned-cargo".into(),
                rustc: "pinned-rustc".into(),
                cargo_version: String::new(),
                rustc_version: String::new(),
                host: String::new(),
            },
            directory: temp.0.clone(),
            cache_key: String::new(),
            review_fingerprint: String::new(),
            target: "aarch64-apple-darwin".into(),
            staticlib: None,
            messages: CargoMessages::default(),
            metadata: Value::Null,
            direct_dependencies: Value::Null,
            sandbox_context: None,
            _sandbox_stage: None,
            _lease: File::create(temp.0.join("lease")).unwrap(),
            _project_lease: None,
            resolution: crate::package::lock::RustLock {
                modules: false,
                cargo_lock_hash: String::new(),
                bridge_input_hash: String::new(),
                dependencies: Default::default(),
            },
        };
        for (offline, locked) in [(false, false), (true, false), (false, true), (true, true)] {
            options.offline = offline;
            options.locked = locked;
            let cmd = command(
                &build,
                &options,
                Path::new("pinned-rustdoc"),
                "package-id",
                &temp.0,
                &temp.0,
            );
            let args: Vec<_> = cmd
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            assert_eq!(args.iter().any(|a| a == "--offline"), offline);
            assert_eq!(args.iter().any(|a| a == "--locked"), locked);
            assert!(
                args.windows(2)
                    .any(|w| w == ["--target", "aarch64-apple-darwin"])
            );
            assert!(args.windows(2).any(|w| w == ["--package", "package-id"]));
            assert!(
                !args
                    .iter()
                    .any(|a| a == "--features" || a.contains("install"))
            );
            let env: HashMap<_, _> = cmd.get_envs().collect();
            assert_eq!(
                env.get(std::ffi::OsStr::new("RUSTDOC")),
                Some(&Some(std::ffi::OsStr::new("pinned-rustdoc")))
            );
            assert!(!env.contains_key(std::ffi::OsStr::new("RUSTC_BOOTSTRAP")));
        }
    }
    #[test]
    fn discovery_source_fingerprint_is_bounded_and_tracks_content() {
        let temp = super::super::tests::Temp::new();
        fs::write(temp.0.join("Cargo.toml"), "manifest").unwrap();
        fs::write(temp.0.join("lib.rs"), "source").unwrap();
        let metadata = json!({"packages":[{"id":"dep","manifest_path":temp.0.join("Cargo.toml")}],"resolve":{"root":"root"}});
        let original = sources(&metadata, Limits::default()).unwrap();
        fs::write(temp.0.join("lib.rs"), "changed").unwrap();
        assert_ne!(original, sources(&metadata, Limits::default()).unwrap());
        assert!(
            sources(
                &metadata,
                Limits {
                    bytes: 1,
                    ..Limits::default()
                }
            )
            .is_err()
        );
        assert!(
            sources(
                &metadata,
                Limits {
                    nodes: 1,
                    ..Limits::default()
                }
            )
            .is_err()
        );
        let mut overlapping = metadata.clone();
        overlapping["packages"]
            .as_array_mut()
            .unwrap()
            .push(metadata["packages"][0].clone());
        assert_eq!(
            sources(&metadata, Limits::default()).unwrap(),
            sources(&overlapping, Limits::default()).unwrap()
        );
    }
}
