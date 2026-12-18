//! Strict build isolation. The host accepts bytes, never sandbox-selected paths.
//! Linked native code still executes with application privileges at runtime.
use super::*;
#[cfg(target_os = "linux")]
use std::io::{BufReader, Write};
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(target_os = "linux")]
mod linux;
mod publication;
pub(crate) use publication::Publication;
mod auxiliary;
pub use auxiliary::doctor;
#[cfg(not(feature = "packaged"))]
pub(crate) use auxiliary::{RuntimeBuild, build_runtime};
#[cfg(test)]
mod tests;

#[cfg(target_os = "linux")]
const PROTOCOL: &[u8; 8] = b"WILDSB01";
#[cfg(target_os = "linux")]
const MAX_HEADER: u64 = 8 * 1024 * 1024;
#[cfg(any(target_os = "linux", test))]
const BACKEND: &str = "linux-bwrap-systemd-landlock-v1";

/// A closed, versioned policy. Unsupported relaxations are rejected, never ignored.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub version: u32,
    pub network: String,
    pub read_roots: Vec<PathBuf>,
    pub environment: std::collections::BTreeMap<String, String>,
    /// Executable classes: system tools, pinned toolchain, generated build tools.
    pub executables: Vec<String>,
    pub memory_bytes: u64,
    pub work_bytes: u64,
    pub output_bytes: u64,
    pub processes: u32,
    pub seconds: u32,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            version: 1,
            network: "deny".into(),
            read_roots: Vec::new(),
            environment: Default::default(),
            executables: vec!["system".into(), "toolchain".into(), "generated".into()],
            memory_bytes: 4 * 1024 * 1024 * 1024,
            work_bytes: 2 * 1024 * 1024 * 1024,
            output_bytes: 512 * 1024 * 1024,
            processes: 256,
            seconds: 300,
        }
    }
}

impl Policy {
    pub fn load(path: &Path) -> Result<Self> {
        let file = File::open(path).context("SandboxPolicyInvalid: cannot read policy")?;
        anyhow::ensure!(
            file.metadata()?.len() <= 65536,
            "SandboxPolicyInvalid: policy is too large"
        );
        let policy: Self = serde_json::from_reader(file.take(65537))
            .context("SandboxPolicyInvalid: expected bounded versioned JSON policy")?;
        policy.validate()?;
        Ok(policy)
    }

    pub fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            self.version == 1,
            "SandboxPolicyInvalid: unsupported policy version"
        );
        anyhow::ensure!(
            self.network == "deny",
            "SandboxNetworkDenied: this backend supports deny-only networking, including offline/frozen builds"
        );
        anyhow::ensure!(
            self.executables == ["system", "toolchain", "generated"],
            "SandboxPolicyInvalid: unsupported executable classes"
        );
        anyhow::ensure!(
            self.read_roots.len() <= 256 && self.environment.len() <= 16,
            "SandboxPolicyInvalid: too many policy entries"
        );
        for root in &self.read_roots {
            anyhow::ensure!(
                root.is_absolute() && root.as_os_str().len() <= 4096,
                "SandboxPolicyInvalid: read root must be a bounded absolute path"
            );
        }
        for (key, value) in &self.environment {
            anyhow::ensure!(
                matches!(key.as_str(), "LANG" | "LC_ALL" | "TZ" | "SOURCE_DATE_EPOCH")
                    && value.len() <= 256
                    && !value.contains('\0'),
                "SandboxPolicyInvalid: environment entry is not allowed"
            );
        }
        anyhow::ensure!(
            (64 * 1024 * 1024..=16 * 1024 * 1024 * 1024).contains(&self.memory_bytes)
                && (1024 * 1024..=8 * 1024 * 1024 * 1024).contains(&self.work_bytes)
                && (1024..=1024 * 1024 * 1024).contains(&self.output_bytes)
                && (8..=1024).contains(&self.processes)
                && (1..=3600).contains(&self.seconds),
            "SandboxPolicyInvalid: resource limit outside supported bounds"
        );
        Ok(())
    }

    #[cfg(any(target_os = "linux", test))]
    fn identity(&self) -> Result<String> {
        Ok(hash(&serde_json::to_vec(&(BACKEND, self))?))
    }
}

/// No project-controlled executable is used to obtain this record.
pub fn capabilities() -> Value {
    #[cfg(target_os = "linux")]
    {
        linux::capabilities()
    }
    #[cfg(not(target_os = "linux"))]
    {
        serde_json::json!({"backend":null,"available":false,"unsupported":["verified filesystem, network, process-tree and resource containment"]})
    }
}

#[derive(Debug)]
pub(super) struct Stage {
    path: PathBuf,
    _owner: File,
}

#[derive(Debug)]
pub(crate) struct BuildContext {
    #[cfg(target_os = "linux")]
    root: PathBuf,
    #[cfg(not(all(windows, target_env = "msvc")))]
    pub(crate) policy: Policy,
    #[cfg(target_os = "linux")]
    publication: Option<BridgeOptions>,
}

#[cfg(target_os = "linux")]
#[derive(Serialize, Deserialize)]
struct LinkRequest {
    arguments: Vec<String>,
}
impl Stage {
    #[cfg(target_os = "linux")]
    fn create(parent: &Path) -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        fs::create_dir_all(parent)?;
        let parent = fs::canonicalize(parent)?;
        Self::recover(&parent)?;
        for _ in 0..100 {
            let path = parent.join(format!(
                ".willow-sandbox-stage-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&path) {
                Ok(()) => {
                    let mut owner = new_output(&path.join(".owner"))?;
                    owner.lock()?;
                    owner.write_all(b"willow-sandbox-stage-v1")?;
                    return Ok(Self {
                        path,
                        _owner: owner,
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
        bail!("SandboxInvalidOutput: cannot allocate private staging directory")
    }
    #[cfg(target_os = "linux")]
    fn recover(parent: &Path) -> Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        for entry in fs::read_dir(parent)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir()
                || !entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".willow-sandbox-stage-")
            {
                continue;
            }
            let path = entry.path();
            let Ok(mut owner) = OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path.join(".owner"))
            else {
                continue;
            };
            if !owner.metadata()?.is_file() || owner.try_lock().is_err() {
                continue;
            }
            let mut marker = Vec::new();
            std::io::Read::by_ref(&mut owner)
                .take(64)
                .read_to_end(&mut marker)?;
            if marker == b"willow-sandbox-stage-v1" {
                fs::remove_dir_all(path)?;
            }
        }
        Ok(())
    }
}
impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[cfg(target_os = "linux")]
#[derive(Serialize, Deserialize)]
struct Request {
    root: PathBuf,
    options: BridgeOptions,
    action: String,
    policy: Policy,
    toolchain_root: PathBuf,
    link: Option<LinkRequest>,
}
#[cfg(target_os = "linux")]
#[derive(Serialize, Deserialize)]
struct Reply {
    toolchain: RustToolchain,
    cache_key: String,
    review_fingerprint: String,
    target: String,
    messages: CargoMessages,
    metadata: Value,
    direct_dependencies: Value,
    resolution: crate::package::lock::RustLock,
    lock: Vec<u8>,
    manifest: Vec<u8>,
    archive_len: u64,
}

pub(super) fn build(
    project: &ProjectManifest,
    root: &Path,
    options: &BridgeOptions,
    action: BridgeAction<'_>,
) -> Result<Option<BridgeBuild>> {
    let policy = options.sandbox.as_ref().expect("sandbox dispatch");
    policy.validate()?;
    anyhow::ensure!(
        !matches!(action, BridgeAction::Edit { .. }),
        "SandboxPolicyInvalid: dependency edits require explicit trusted preparation"
    );
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (project, root, options);
        bail!("SandboxUnavailable: no verified backend for this host")
    }
    #[cfg(target_os = "linux")]
    {
        // Probe before even a Cargo version query or any project lock/cache write.
        let backend = linux::Backend::new(policy)?;
        if project.rust_dependencies.is_empty()
            && !options.symbols.iter().any(|s| s.native.is_some())
        {
            return Ok(None);
        }
        let root = canonicalize(root)?;
        let project_lease = crate::workspace_transaction::WorkspaceFileTransaction::open(&root)?;
        project_lease.ensure_no_ai_edit()?;
        let cache = canonical_output_path(&options.cache_root)?;
        anyhow::ensure!(
            !cache.starts_with(&root),
            "SandboxPolicyInvalid: cache must be outside source tree"
        );
        let stage = Stage::create(&cache.join("sandbox"))?;
        let mut worker_options = options.clone();
        worker_options.sandbox = None;
        worker_options.offline = true;
        worker_options.cache_root = PathBuf::from("/work/cache");
        let (cargo, rustc, toolchain_root) = linux::toolchain(options)?;
        worker_options.cargo = cargo;
        worker_options.rustc = rustc;
        let request = Request {
            root: root.clone(),
            options: worker_options,
            action: match action {
                BridgeAction::Build => "build",
                BridgeAction::Check => "check",
                _ => "metadata",
            }
            .into(),
            policy: policy.clone(),
            toolchain_root,
            link: None,
        };
        let request_path = stage.path.join("request.json");
        write_request(&request_path, &request)?;
        let response_path = stage.path.join("response");
        backend.execute(&request, &request_path, &response_path, Some(project), &[])?;
        let mut reader = BufReader::new(File::open(&response_path)?);
        let mut magic = [0; 8];
        reader
            .read_exact(&mut magic)
            .context("SandboxInvalidOutput: missing response")?;
        anyhow::ensure!(
            &magic == PROTOCOL,
            "SandboxInvalidOutput: protocol mismatch"
        );
        let length = read_length(&mut reader)?;
        anyhow::ensure!(
            length <= MAX_HEADER,
            "SandboxInvalidOutput: excessive response metadata"
        );
        let mut bytes = vec![0; length as usize];
        reader.read_exact(&mut bytes)?;
        let mut reply: Reply = serde_json::from_slice(&bytes)
            .context("SandboxInvalidOutput: invalid response metadata")?;
        sanitize_messages(&mut reply.messages)?;
        anyhow::ensure!(
            reply.archive_len <= policy.output_bytes,
            "SandboxInvalidOutput: excessive artifact size"
        );
        anyhow::ensure!(
            reply.resolution.cargo_lock_hash == hash_source_bytes(&reply.lock)
                && reply.resolution.bridge_input_hash
                    == crate::package::lock::rust_input_hash(
                        project,
                        &options.wrapper_schema,
                        &options.abi_revision
                    )?,
            "SandboxInvalidOutput: invalid lock identity"
        );
        let _: toml::Table = toml::from_str(std::str::from_utf8(&reply.lock)?)?;
        let _: toml::Table = toml::from_str(std::str::from_utf8(&reply.manifest)?)?;
        let staticlib = if action == BridgeAction::Build {
            anyhow::ensure!(
                reply.archive_len > 8,
                "SandboxInvalidOutput: missing archive"
            );
            let path = stage.path.join("bridge.a");
            let mut output = new_output(&path)?;
            anyhow::ensure!(
                std::io::copy(&mut reader.by_ref().take(reply.archive_len), &mut output)?
                    == reply.archive_len,
                "SandboxInvalidOutput: truncated archive"
            );
            output.sync_all()?;
            let bytes = fs::read(&path)?;
            let archive = object::read::archive::ArchiveFile::parse(bytes.as_slice())
                .context("SandboxInvalidOutput: malformed archive")?;
            anyhow::ensure!(
                !archive.is_thin(),
                "SandboxInvalidOutput: thin archives may reference external files"
            );
            for member in archive.members() {
                member?.data(bytes.as_slice())?;
            }
            Some(path)
        } else {
            anyhow::ensure!(
                reply.archive_len == 0,
                "SandboxInvalidOutput: unexpected artifact"
            );
            None
        };
        anyhow::ensure!(
            reader.read(&mut [0])? == 0,
            "SandboxInvalidOutput: trailing response bytes"
        );
        fs::write(stage.path.join("Cargo.lock"), &reply.lock)?;
        fs::write(stage.path.join("Cargo.toml"), &reply.manifest)?;
        fs::remove_file(response_path)?;
        fs::remove_file(request_path)?;
        let cache_key = hash(&serde_json::to_vec(&(
            policy.identity()?,
            &backend.version,
            &reply.toolchain,
            &reply.target,
            &reply.cache_key,
        ))?);
        // This private result is never a trusted Cargo cache entry. The build lease
        // keeps bytes alive through linking; dropping it removes all staged state.
        let lease = new_output(&stage.path.join(".willow.lock"))?;
        let result = BridgeBuild {
            directory: stage.path.clone(),
            cache_key,
            review_fingerprint: reply.review_fingerprint,
            target: reply.target,
            staticlib,
            messages: reply.messages,
            metadata: reply.metadata,
            direct_dependencies: reply.direct_dependencies,
            toolchain: reply.toolchain,
            _lease: lease,
            _project_lease: Some(project_lease),
            resolution: reply.resolution,
            sandbox_context: Some(BuildContext {
                root: root.clone(),
                policy: policy.clone(),
                publication: if action == BridgeAction::Build
                    && !options.locked
                    && !options.read_only
                {
                    let mut pending = BridgeOptions::new(options.mode)?;
                    pending.offline = true;
                    pending.wrapper_schema = options.wrapper_schema.clone();
                    pending.abi_revision = options.abi_revision.clone();
                    Some(pending)
                } else {
                    None
                },
            }),
            _sandbox_stage: Some(stage),
        };
        if action != BridgeAction::Build && !options.locked && !options.read_only {
            result.persist_resolution(&root, options)?;
        }
        Ok(Some(result))
    }
}

#[cfg(target_os = "linux")]
fn new_output(path: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).read(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok(options.open(path)?)
}

#[cfg(target_os = "linux")]
fn write_request(path: &Path, request: &Request) -> Result<()> {
    struct Bounded<W> {
        writer: W,
        remaining: usize,
    }
    impl<W: Write> Write for Bounded<W> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.len() > self.remaining {
                return Err(std::io::Error::other(
                    "SandboxResourceLimit: request metadata exceeds 8 MiB",
                ));
            }
            let written = self.writer.write(bytes)?;
            self.remaining -= written;
            Ok(written)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.writer.flush()
        }
    }
    let mut writer = Bounded {
        writer: std::io::BufWriter::with_capacity(65536, new_output(path)?),
        remaining: MAX_HEADER as usize,
    };
    serde_json::to_writer(&mut writer, request)?;
    writer.flush()?;
    Ok(())
}
#[cfg(target_os = "linux")]
fn read_length(reader: &mut impl Read) -> Result<u64> {
    let mut bytes = [0; 8];
    reader.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}
fn safe_text(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .take(65536)
        .collect()
}
#[cfg(target_os = "linux")]
fn sanitize_messages(messages: &mut CargoMessages) -> Result<()> {
    fn sanitize(value: &mut Value) {
        match value {
            Value::String(text) => *text = safe_text(text),
            Value::Array(items) => items.iter_mut().for_each(sanitize),
            Value::Object(items) => items.values_mut().for_each(sanitize),
            _ => (),
        }
    }
    for diagnostic in &mut messages.diagnostics {
        sanitize(diagnostic);
    }
    if let Some(libs) = &messages.native_static_libs {
        anyhow::ensure!(
            !libs.chars().any(char::is_control) && libs.len() < 65536,
            "SandboxInvalidOutput: invalid linker arguments"
        );
    }
    Ok(())
}

/// Internal transport entry point. It cannot disable sandboxing in the parent.
/// Calling it directly merely runs a trusted build, like omitting --sandbox-rust.
pub fn worker_main() -> i32 {
    match worker() {
        Ok(()) => 0,
        Err(error) => {
            eprintln!(
                "SandboxCommandFailure: {}",
                safe_text(&format!("{error:#}"))
            );
            if let Some(details) = error.downcast_ref::<crate::package::CommandError>()
                && let Ok(text) = serde_json::to_string(&details.fields)
            {
                eprintln!("{}", safe_text(&text));
            }
            1
        }
    }
}
fn worker() -> Result<()> {
    #[cfg(not(target_os = "linux"))]
    {
        bail!("SandboxUnavailable: unsupported worker host")
    }
    #[cfg(target_os = "linux")]
    {
        let mut request: Request =
            serde_json::from_reader(File::open("/request.json")?.take(MAX_HEADER))?;
        request.policy.validate()?;
        linux::verify_limits(&request.policy)?;
        linux::restrict_exec(&[
            Path::new("/usr"),
            Path::new("/lib"),
            Path::new("/lib64"),
            &request.toolchain_root,
            Path::new("/work"),
        ])?;
        std::thread::spawn(|| {
            let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
            // The host owns the only write end. Its death must stop this PID namespace.
            std::process::exit(1);
        });
        if request.action == "runtime" {
            return auxiliary::runtime_worker(&request);
        }
        if request.action == "doctor" {
            return auxiliary::doctor_worker(&request);
        }
        if let Some(link) = &request.link {
            return link_worker(link, &request.policy);
        }
        request.options.sandbox_worker = true;
        let project = ProjectManifest::load_snapshot(&request.root.join("project.toml"))?;
        let action = match request.action.as_str() {
            "build" => BridgeAction::Build,
            "check" => BridgeAction::Check,
            "metadata" => BridgeAction::Metadata,
            _ => bail!("SandboxPolicyInvalid: unknown worker action"),
        };
        let build = prepare_bridge(&project, &request.root, &request.options, action)?
            .context("SandboxInvalidOutput: missing bridge")?;
        let mut archive = if let Some(path) = &build.staticlib {
            use std::os::fd::AsRawFd;
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)?;
            let metadata = file.metadata()?;
            let opened_path = fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
            anyhow::ensure!(
                opened_path.starts_with(&build.directory),
                "SandboxInvalidOutput: artifact escaped output root"
            );
            anyhow::ensure!(
                metadata.is_file()
                    && metadata.uid() == unsafe { libc::geteuid() }
                    && metadata.mode() & 0o022 == 0
                    && metadata.len() <= request.policy.output_bytes
                    && path.starts_with(&build.directory),
                "SandboxInvalidOutput: unsafe archive"
            );
            Some(file)
        } else {
            None
        };
        let reply = Reply {
            toolchain: build.toolchain.clone(),
            cache_key: build.cache_key.clone(),
            review_fingerprint: build.review_fingerprint.clone(),
            target: build.target.clone(),
            messages: build.messages,
            metadata: build.metadata,
            direct_dependencies: build.direct_dependencies,
            resolution: build.resolution,
            lock: crate::regular_file::read_input(&build.directory.join("Cargo.lock"))?,
            manifest: crate::regular_file::read_input(&build.directory.join("Cargo.toml"))?,
            archive_len: archive
                .as_ref()
                .map(|f| f.metadata().map(|m| m.len()))
                .transpose()?
                .unwrap_or(0),
        };
        let header = serde_json::to_vec(&reply)?;
        anyhow::ensure!(
            header.len() as u64 <= MAX_HEADER,
            "SandboxResourceLimit: excessive metadata"
        );
        let mut output = std::io::stdout().lock();
        output.write_all(PROTOCOL)?;
        output.write_all(&(header.len() as u64).to_le_bytes())?;
        output.write_all(&header)?;
        if let Some(file) = &mut archive {
            std::io::copy(file, &mut output)?;
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
struct LinkInputs {
    replacements: std::collections::HashMap<std::ffi::OsString, std::ffi::OsString>,
    inputs: Vec<PathBuf>,
    #[cfg(test)]
    canonicalizations: usize,
}

#[cfg(target_os = "linux")]
fn link_inputs(
    object: &Path,
    runtime: &Path,
    archive: Option<&Path>,
    native_args: &[String],
) -> Result<LinkInputs> {
    let mut replacements =
        std::collections::HashMap::<std::ffi::OsString, std::ffi::OsString>::new();
    let mut inputs = std::collections::HashSet::new();
    #[cfg(test)]
    let mut canonicalizations = 0;
    for original in [Some(object), Some(runtime), archive].into_iter().flatten() {
        if replacements.contains_key(original.as_os_str()) {
            continue;
        }
        let path = canonicalize(original)?;
        #[cfg(test)]
        {
            canonicalizations += 1;
        }
        replacements.insert(original.as_os_str().to_owned(), path.as_os_str().to_owned());
        inputs.insert(path);
    }
    for argument in native_args {
        if replacements.contains_key(std::ffi::OsStr::new(argument)) {
            continue;
        }
        let (prefix, name) = argument
            .strip_prefix("-L")
            .map_or(("", argument.as_str()), |path| ("-L", path));
        if !Path::new(name).is_absolute() {
            continue;
        }
        let path = canonicalize(Path::new(name))?;
        #[cfg(test)]
        {
            canonicalizations += 1;
        }
        let mut replacement = std::ffi::OsString::from(prefix);
        replacement.push(&path);
        replacements.insert(argument.into(), replacement);
        inputs.insert(path);
    }
    Ok(LinkInputs {
        replacements,
        inputs: inputs.into_iter().collect(),
        #[cfg(test)]
        canonicalizations,
    })
}

#[cfg(not(all(windows, target_env = "msvc")))]
pub(crate) fn link(
    command: &Command,
    object: &Path,
    runtime: &Path,
    output: &str,
    bridge: Option<&BridgeBuild>,
    policy: &Policy,
    native_args: &[String],
) -> Result<std::process::ExitStatus> {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (
            command,
            object,
            runtime,
            output,
            bridge,
            policy,
            native_args,
        );
        bail!("SandboxUnavailable: no verified linker backend")
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::process::ExitStatusExt;
        let backend = linux::Backend::new(policy)?;
        let archive = bridge.and_then(|b| b.staticlib.as_deref());
        let LinkInputs {
            replacements,
            inputs,
            ..
        } = link_inputs(object, runtime, archive, native_args)?;
        let mut arguments = Vec::new();
        for argument in command.get_args() {
            let replacement = replacements.get(argument);
            let argument = if argument == output {
                std::ffi::OsStr::new("/work/program")
            } else {
                replacement.map_or(argument, |s| s.as_os_str())
            };
            arguments.push(
                argument
                    .to_str()
                    .context("SandboxPolicyInvalid: non UTF-8 linker argument")?
                    .into(),
            );
        }
        let source_map = crate::toolchain::source_map_path(output);
        if let Ok(metadata) = fs::symlink_metadata(source_map) {
            anyhow::ensure!(
                metadata.is_file(),
                "SandboxInvalidOutput: source map must be a regular file"
            );
        }
        let output = Path::new(output);
        if let Ok(metadata) = fs::symlink_metadata(output) {
            anyhow::ensure!(
                metadata.is_file(),
                "SandboxInvalidOutput: output must be a regular file"
            );
        }
        let parent = canonicalize(
            output
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
        )?;
        let destination = parent.join(
            output
                .file_name()
                .context("SandboxInvalidOutput: missing output name")?,
        );
        let stage = Stage::create(&parent)?;
        let request = Request {
            root: bridge
                .and_then(|b| b.sandbox_context.as_ref())
                .map(|c| c.root.clone())
                .unwrap_or(std::env::current_dir()?),
            options: BridgeOptions::new(BuildMode::Debug)?,
            action: "link".into(),
            policy: policy.clone(),
            toolchain_root: PathBuf::from("/usr"),
            link: Some(LinkRequest { arguments }),
        };
        let input = stage.path.join("request.json");
        write_request(&input, &request)?;
        let response = stage.path.join("response");
        let project = bridge
            .map(|_| ProjectManifest::load(&request.root.join("project.toml")))
            .transpose()?;
        backend.execute(&request, &input, &response, project.as_ref(), &inputs)?;
        let mut reader = BufReader::new(File::open(&response)?);
        let mut magic = [0; 8];
        reader.read_exact(&mut magic)?;
        anyhow::ensure!(
            &magic == b"WILDLNK1",
            "SandboxInvalidOutput: invalid linker response"
        );
        let len = read_length(&mut reader)?;
        anyhow::ensure!(
            len <= policy.output_bytes,
            "SandboxInvalidOutput: executable size limit"
        );
        let artifact = stage.path.join("program");
        let mut file = new_output(&artifact)?;
        anyhow::ensure!(
            std::io::copy(&mut reader.by_ref().take(len), &mut file)? == len
                && reader.read(&mut [0])? == 0,
            "SandboxInvalidOutput: invalid executable length"
        );
        let bytes = fs::read(&artifact)?;
        let parsed = object::File::parse(bytes.as_slice())
            .context("SandboxInvalidOutput: malformed executable")?;
        use object::Object;
        anyhow::ensure!(
            parsed.format() == object::BinaryFormat::Elf
                && ((cfg!(target_arch = "x86_64")
                    && parsed.architecture() == object::Architecture::X86_64)
                    || (cfg!(target_arch = "aarch64")
                        && parsed.architecture() == object::Architecture::Aarch64)),
            "SandboxInvalidOutput: executable target does not match the host"
        );
        anyhow::ensure!(
            matches!(
                parsed.kind(),
                object::ObjectKind::Executable | object::ObjectKind::Dynamic
            ),
            "SandboxInvalidOutput: expected executable"
        );
        file.set_permissions(fs::Permissions::from_mode(0o700))?;
        file.sync_all()?;
        fs::rename(&artifact, &destination)?;
        crate::workspace_transaction::sync_directory(&parent)?;
        Ok(std::process::ExitStatus::from_raw(0))
    }
}

#[cfg(target_os = "linux")]
fn link_worker(request: &LinkRequest, policy: &Policy) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let result = Command::new("/usr/bin/cc")
        .args(&request.arguments)
        .output()?;
    anyhow::ensure!(
        result.status.success(),
        "SandboxCommandFailure: linker failed: {}",
        safe_text(&String::from_utf8_lossy(&result.stderr))
    );
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open("/work/program")?;
    let metadata = file.metadata()?;
    anyhow::ensure!(
        metadata.is_file()
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.len() <= policy.output_bytes,
        "SandboxInvalidOutput: unsafe executable"
    );
    let mut out = std::io::stdout().lock();
    out.write_all(b"WILDLNK1")?;
    out.write_all(&metadata.len().to_le_bytes())?;
    std::io::copy(&mut file, &mut out)?;
    Ok(())
}

/// Internal capability probe, executed only inside the candidate backend.
pub fn probe_main() -> i32 {
    #[cfg(target_os = "linux")]
    match linux::probe() {
        Ok(()) => {
            println!("WILLOW_SANDBOX_READY_v1");
            0
        }
        Err(error) => {
            eprintln!("SandboxUnavailable: {}", safe_text(&format!("{error:#}")));
            1
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        1
    }
}
