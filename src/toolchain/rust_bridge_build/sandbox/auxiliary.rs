//! Tool probes and opt-in runtime builds use the same worker boundary as bridges.
use super::*;

#[cfg(not(feature = "packaged"))]
pub(crate) struct RuntimeBuild {
    pub path: PathBuf,
    _stage: Stage,
}

pub fn doctor(options: &BridgeOptions, required: bool) -> Result<Value> {
    let deferred =
        serde_json::json!({"available":false,"required":required,"deferred":"SandboxUnavailable"});
    let unavailable = |sandbox| serde_json::json!({"sandbox":sandbox,"native_linker":deferred,"cargo":deferred,"rustc":deferred});
    #[cfg(not(target_os = "linux"))]
    {
        let _ = options;
        Ok(unavailable(capabilities()))
    }
    #[cfg(target_os = "linux")]
    {
        let policy = options
            .sandbox
            .as_ref()
            .context("SandboxPolicyInvalid: missing doctor policy")?;
        let backend = match linux::Backend::new(policy) {
            Ok(backend) => backend,
            Err(error) => {
                return Ok(unavailable(
                    serde_json::json!({"available":false,"unsupported":[safe_text(&format!("{error:#}"))],"runtime_isolation":false}),
                ));
            }
        };
        let stage = Stage::create(&options.cache_root.join("sandbox"))?;
        let (cargo, rustc, toolchain_root) = linux::toolchain(options)?;
        let mut worker_options = options.clone();
        worker_options.cargo = cargo;
        worker_options.rustc = rustc;
        let request = Request {
            root: PathBuf::from("/work"),
            options: worker_options,
            action: "doctor".into(),
            policy: policy.clone(),
            toolchain_root,
            link: None,
        };
        let input = stage.path.join("request.json");
        let output = stage.path.join("response");
        write_request(&input, &request)?;
        backend.execute(&request, &input, &output, None, &[])?;
        anyhow::ensure!(
            fs::metadata(&output)?.len() <= 65536,
            "SandboxInvalidOutput: oversized probe response"
        );
        let mut report: Value = serde_json::from_reader(File::open(output)?)?;
        for name in ["cargo", "rustc", "native_linker"] {
            report[name]["required"] = required.into();
        }
        report["native_linker"]["required"] = true.into();
        report["sandbox"] = serde_json::json!({"backend":BACKEND,"version":backend.version,"available":true,"filesystem":true,"network":"deny","process_tree":true,"resource_limits":true,"executable_allowlist":true,"runtime_isolation":false,"unsupported":[]});
        Ok(report)
    }
}

#[cfg(not(feature = "packaged"))]
pub(crate) fn build_runtime(policy: &Policy, mode: BuildMode) -> Result<RuntimeBuild> {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (policy, mode);
        bail!("SandboxUnavailable: no verified runtime build backend")
    }
    #[cfg(target_os = "linux")]
    {
        let backend = linux::Backend::new(policy)?;
        let mut options = BridgeOptions::new(mode)?;
        let stage = Stage::create(&options.cache_root.join("sandbox"))?;
        let (cargo, rustc, toolchain_root) = linux::toolchain(&options)?;
        options.cargo = cargo;
        options.rustc = rustc;
        let request = Request {
            root: canonicalize(Path::new(env!("CARGO_MANIFEST_DIR")))?,
            options,
            action: "runtime".into(),
            policy: policy.clone(),
            toolchain_root,
            link: None,
        };
        let input = stage.path.join("request.json");
        let response = stage.path.join("response");
        write_request(&input, &request)?;
        backend.execute(&request, &input, &response, None, &[])?;
        let mut reader = BufReader::new(File::open(&response)?);
        let mut magic = [0; 8];
        reader.read_exact(&mut magic)?;
        anyhow::ensure!(
            &magic == b"WILDRUN1",
            "SandboxInvalidOutput: runtime protocol mismatch"
        );
        let len = read_length(&mut reader)?;
        anyhow::ensure!(
            len <= policy.output_bytes,
            "SandboxInvalidOutput: runtime archive size limit"
        );
        let path = stage.path.join("runtime.a");
        let mut output = new_output(&path)?;
        anyhow::ensure!(
            std::io::copy(&mut reader.by_ref().take(len), &mut output)? == len
                && reader.read(&mut [0])? == 0,
            "SandboxInvalidOutput: invalid runtime archive length"
        );
        let bytes = fs::read(&path)?;
        let archive = object::read::archive::ArchiveFile::parse(bytes.as_slice())
            .context("SandboxInvalidOutput: invalid runtime archive")?;
        anyhow::ensure!(
            !archive.is_thin(),
            "SandboxInvalidOutput: thin runtime archive"
        );
        for member in archive.members() {
            member?.data(bytes.as_slice())?;
        }
        output.sync_all()?;
        fs::remove_file(response)?;
        fs::remove_file(input)?;
        Ok(RuntimeBuild {
            path,
            _stage: stage,
        })
    }
}

#[cfg(target_os = "linux")]
pub(super) fn doctor_worker(request: &Request) -> Result<()> {
    let probe = |program: &Path, argument| -> Value {
        match Command::new(program).arg(argument).output() {
            Ok(output) => {
                serde_json::json!({"available":output.status.success(),"program":program,"version":safe_text(&String::from_utf8_lossy(&output.stdout))})
            }
            Err(error) => {
                serde_json::json!({"available":false,"program":program,"error":safe_text(&error.to_string())})
            }
        }
    };
    let report = serde_json::json!({"cargo":probe(&request.options.cargo,"--version"), "rustc":probe(&request.options.rustc,"-vV"), "native_linker":probe(Path::new("/usr/bin/cc"),"--version")});
    serde_json::to_writer(std::io::stdout().lock(), &report)?;
    Ok(())
}

#[cfg(target_os = "linux")]
pub(super) fn runtime_worker(request: &Request) -> Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let mut command = Command::new(&request.options.cargo);
    command
        .args([
            "build",
            "--offline",
            "--locked",
            "-j2",
            "-p",
            "willow_runtime",
            "--target-dir",
            "/work/target",
            "--manifest-path",
        ])
        .arg(request.root.join("Cargo.toml"))
        .env("RUSTC", &request.options.rustc)
        .current_dir("/work");
    let profile = if request.options.mode == BuildMode::Release {
        command.arg("--release");
        "release"
    } else {
        "debug"
    };
    let output = command.output()?;
    anyhow::ensure!(
        output.status.success(),
        "SandboxCommandFailure: runtime opt-in rebuild failed: {}",
        safe_text(&String::from_utf8_lossy(&output.stderr))
    );
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(format!("/work/target/{profile}/libwillow_runtime.a"))?;
    let metadata = file.metadata()?;
    let opened_path = fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
    anyhow::ensure!(
        opened_path.starts_with("/work/target"),
        "SandboxInvalidOutput: runtime archive escaped output root"
    );
    anyhow::ensure!(
        metadata.is_file()
            && metadata.uid() == unsafe { libc::geteuid() }
            && metadata.mode() & 0o022 == 0
            && metadata.len() <= request.policy.output_bytes,
        "SandboxInvalidOutput: unsafe runtime archive"
    );
    let mut out = std::io::stdout().lock();
    out.write_all(b"WILDRUN1")?;
    out.write_all(&metadata.len().to_le_bytes())?;
    std::io::copy(&mut file, &mut out)?;
    Ok(())
}
