use super::*;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::process::Stdio;

pub(super) struct Backend {
    pub version: String,
}

fn service(program: &str) -> Command {
    let mut command = Command::new(program);
    // This is host control-plane state, never forwarded into the build.
    let uid = unsafe { libc::geteuid() };
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("XDG_RUNTIME_DIR", format!("/run/user/{uid}"))
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path=/run/user/{uid}/bus"),
        );
    command
}

struct Unit(String);
impl Unit {
    fn stop(&self) {
        let _ = service("/usr/bin/systemctl")
            .args(["--user", "stop", &self.0])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}
impl Drop for Unit {
    fn drop(&mut self) {
        self.stop();
        let _ = service("/usr/bin/systemctl")
            .args(["--user", "reset-failed", &self.0])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn namespace(policy: &Policy, unit: &Unit) -> Result<Command> {
    let group = service("/usr/bin/systemctl")
        .args([
            "--user",
            "show",
            "app.slice",
            "--property=ControlGroup",
            "--value",
        ])
        .output()
        .context("SandboxUnavailable: no delegated user cgroup")?;
    let group = String::from_utf8(group.stdout)?;
    anyhow::ensure!(
        group.trim().starts_with('/') && group.trim().ends_with("/app.slice"),
        "SandboxUnavailable: unknown user cgroup layout"
    );
    let limits = Path::new("/sys/fs/cgroup")
        .join(group.trim().trim_start_matches('/'))
        .join(&unit.0);
    let mut command = service("/usr/bin/systemd-run");
    command.args([
        "--user",
        "--pipe",
        "--wait",
        "--quiet",
        "--unit",
        &unit.0,
        "--slice=app.slice",
    ]);
    for property in [
        format!("MemoryMax={}", policy.memory_bytes),
        "MemorySwapMax=0".into(),
        format!("TasksMax={}", policy.processes),
        format!("RuntimeMaxSec={}", policy.seconds),
        "CPUQuota=200%".into(),
        "KillMode=control-group".into(),
        "TimeoutStopSec=2".into(),
        "OOMPolicy=kill".into(),
        "UMask=0077".into(),
        "LimitCORE=0".into(),
    ] {
        command.arg("--property").arg(property);
    }
    command.arg("/usr/bin/bwrap").args([
        "--unshare-all",
        "--unshare-user",
        "--disable-userns",
        "--assert-userns-disabled",
        "--die-with-parent",
        "--new-session",
        "--cap-drop",
        "ALL",
        "--ro-bind",
        "/usr",
        "/usr",
        "--ro-bind",
        "/lib",
        "/lib",
        "--ro-bind",
        "/lib64",
        "/lib64",
        "--symlink",
        "usr/bin",
        "/bin",
        "--symlink",
        "usr/sbin",
        "/sbin",
        "--proc",
        "/proc",
        "--remount-ro",
        "/proc",
        "--dir",
        "/dev",
        "--dev-bind",
        "/dev/null",
        "/dev/null",
        "--dev-bind",
        "/dev/urandom",
        "/dev/urandom",
        "--symlink",
        "/proc/self/fd",
        "/dev/fd",
        "--clearenv",
        "--setenv",
        "PATH",
        "/usr/bin:/bin",
        "--setenv",
        "HOME",
        "/nonexistent",
        "--setenv",
        "CARGO_HOME",
        "/work/cargo",
        "--setenv",
        "CARGO_NET_OFFLINE",
        "true",
        "--setenv",
        "CARGO_CACHE_AUTO_CLEAN_FREQUENCY",
        "never",
        "--setenv",
        "TMPDIR",
        "/work/tmp",
        "--setenv",
        "LC_ALL",
        "C",
    ]);
    command
        .args(["--size", &policy.work_bytes.to_string(), "--tmpfs", "/work"])
        .args(["--dir", "/tmp", "--dir", "/work/tmp"]);
    if Path::new("/etc/alternatives").is_dir() {
        command.args(["--ro-bind", "/etc/alternatives", "/etc/alternatives"]);
    }
    for (key, value) in &policy.environment {
        command.args(["--setenv", key, value]);
    }
    command.arg("--ro-bind").arg(limits).arg("/limits");
    Ok(command)
}

fn unit() -> Unit {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    Unit(format!(
        "willow-rust-sandbox-{}-{}.service",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

impl Backend {
    pub fn new(policy: &Policy) -> Result<Self> {
        policy.validate()?;
        anyhow::ensure!(
            landlock_abi() >= 2,
            "SandboxUnavailable: Landlock execution restriction unavailable"
        );
        let version = service("/usr/bin/bwrap")
            .arg("--version")
            .output()
            .context("SandboxUnavailable: bubblewrap missing")?;
        anyhow::ensure!(
            version.status.success(),
            "SandboxUnavailable: bubblewrap version probe failed"
        );
        let probe = unit();
        let mut command = namespace(policy, &probe)?;
        command
            .arg("--ro-bind")
            .arg(std::env::current_exe()?)
            .arg("/willow-worker")
            .args([
                "--remount-ro",
                "/",
                "--",
                "/willow-worker",
                "__rust-sandbox-probe",
            ])
            .arg(serde_json::to_string(policy)?);
        for namespace in ["user", "mnt", "net", "pid"] {
            command.arg(fs::read_link(format!("/proc/self/ns/{namespace}"))?);
        }
        let output = command
            .output()
            .context("SandboxUnavailable: user service backend missing")?;
        anyhow::ensure!(
            output.status.success() && output.stdout == b"WILLOW_SANDBOX_READY_v1\n",
            "SandboxUnavailable: namespace/resource capability probe failed: {}",
            safe_text(&String::from_utf8_lossy(&output.stderr))
        );
        let manager = service("/usr/bin/systemd-run").arg("--version").output()?;
        anyhow::ensure!(
            manager.status.success(),
            "SandboxUnavailable: service manager version probe failed"
        );
        Ok(Self {
            version: format!(
                "{}; {}; Landlock ABI {}; kernel {}",
                safe_text(&String::from_utf8_lossy(&version.stdout)).trim(),
                safe_text(&String::from_utf8_lossy(&manager.stdout))
                    .lines()
                    .next()
                    .unwrap_or("unknown"),
                landlock_abi(),
                fs::read_to_string("/proc/sys/kernel/osrelease")?.trim()
            ),
        })
    }

    pub fn execute(
        &self,
        request: &Request,
        input: &Path,
        output: &Path,
        project: Option<&ProjectManifest>,
        inputs: &[PathBuf],
    ) -> Result<()> {
        let roots = if let Some(project) = project {
            source_roots(request, project)?
        } else if request.action == "runtime" {
            std::collections::HashSet::from([canonicalize(&request.root)?])
        } else {
            Default::default()
        };
        let unit = unit();
        let mut command = namespace(&request.policy, &unit)?;
        for root in &roots {
            validate_root(root)?;
            command.arg("--ro-bind").arg(root).arg(root);
        }
        command
            .arg("--ro-bind")
            .arg(&request.toolchain_root)
            .arg(&request.toolchain_root);
        command.args(["--setenv", "PATH"]).arg(format!(
            "{}/bin:/usr/bin:/bin",
            request.toolchain_root.display()
        ));
        command
            .args(["--setenv", "RUSTDOC"])
            .arg(request.toolchain_root.join("bin/rustdoc"));
        let cargo_home = Setting::CargoHome
            .os()
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".cargo")));
        if let Some(home) = cargo_home {
            // No config.toml, credentials, bin proxies, agent socket or home mount.
            for subdir in ["registry", "git"] {
                let path = home.join(subdir);
                if path.exists() {
                    let path = canonicalize(&path)?;
                    command
                        .arg("--ro-bind")
                        .arg(path)
                        .arg(format!("/work/cargo/{subdir}"));
                }
            }
        }
        for input in inputs {
            let metadata = fs::symlink_metadata(input)?;
            if metadata.is_dir() {
                // Native search directories are compiler-validated inputs. System
                // directories are already present in the immutable tool image.
                if ["/usr", "/lib", "/lib64"]
                    .iter()
                    .any(|root| input.starts_with(root))
                {
                    continue;
                }
                validate_root(input)?;
            } else {
                anyhow::ensure!(
                    metadata.is_file(),
                    "SandboxInvalidOutput: linker input is not a regular file"
                );
            }
            command.arg("--ro-bind").arg(input).arg(input);
        }
        let executable = std::env::current_exe()?;
        command
            .arg("--ro-bind")
            .arg(executable)
            .arg("/willow-worker")
            .arg("--ro-bind")
            .arg(input)
            .arg("/request.json")
            .args([
                "--chdir",
                "/work",
                "--remount-ro",
                "/",
                "--",
                "/willow-worker",
                "__rust-sandbox-worker",
            ]);
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("SandboxUnavailable: cannot launch build worker")?;
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let limit = request.policy.output_bytes + MAX_HEADER + 16;
        let mut file = new_output(output)?;
        let (copied, diagnostics) = std::thread::scope(|scope| {
            let unit_ref = &unit;
            let errors = scope.spawn(move || {
                let mut bytes = Vec::new();
                // Closing this pipe also stops a diagnostic flood. Memory stays bounded.
                stderr.take(65537).read_to_end(&mut bytes)?;
                if bytes.len() > 65536 {
                    unit_ref.stop();
                }
                Ok::<_, std::io::Error>(bytes)
            });
            let copied = std::io::copy(&mut stdout.take(limit + 1), &mut file);
            if !copied.as_ref().is_ok_and(|n| *n <= limit) {
                unit.stop();
            }
            (copied, errors.join().expect("diagnostic reader panicked"))
        });
        if !copied.as_ref().is_ok_and(|n| *n <= limit) {
            drop(unit);
            let _ = child.wait();
            bail!("SandboxResourceLimit: output limit exceeded");
        }
        let status = child.wait()?;
        let diagnostics = diagnostics?;
        anyhow::ensure!(
            diagnostics.len() <= 65536,
            "SandboxResourceLimit: diagnostic limit exceeded"
        );
        if !status.success() {
            let reason = service("/usr/bin/systemctl")
                .args(["--user", "show", &unit.0, "--property=Result", "--value"])
                .output()?;
            if matches!(
                String::from_utf8_lossy(&reason.stdout).trim(),
                "timeout" | "oom-kill" | "resources" | "watchdog"
            ) {
                bail!(
                    "SandboxResourceLimit: process-tree limit reached: {}",
                    safe_text(&String::from_utf8_lossy(&diagnostics))
                );
            }
        }
        anyhow::ensure!(
            status.success(),
            "SandboxCommandFailure: build worker failed or reached a resource limit: {}",
            safe_text(&String::from_utf8_lossy(&diagnostics))
        );
        file.sync_all()?;
        Ok(())
    }
}

fn validate_root(path: &Path) -> Result<()> {
    anyhow::ensure!(
        path.is_absolute() && path.is_dir(),
        "SandboxMountEscape: read root must be an absolute directory"
    );
    let home = std::env::var_os("HOME").map(PathBuf::from);
    anyhow::ensure!(
        ![
            "/work",
            "/proc",
            "/sys",
            "/dev",
            "/usr",
            "/lib",
            "/lib64",
            "/etc",
            "/willow-worker",
            "/request.json",
            "/limits"
        ]
        .iter()
        .any(|p| path.starts_with(p) || Path::new(p).starts_with(path))
            && !home.as_ref().is_some_and(|home| home.starts_with(path)),
        "SandboxMountEscape: read root overlaps a protected mount or home"
    );
    Ok(())
}

pub(super) fn verify_limits(policy: &Policy) -> Result<()> {
    let limit = |name: &str| -> Result<u64> {
        Ok(fs::read_to_string(Path::new("/limits").join(name))?
            .trim()
            .parse()?)
    };
    anyhow::ensure!(
        limit("memory.max")? <= policy.memory_bytes
            && limit("memory.swap.max")? == 0
            && limit("pids.max")? <= u64::from(policy.processes),
        "SandboxUnavailable: process-tree limits were not enforced"
    );
    let cpu = fs::read_to_string("/limits/cpu.max")?;
    let mut fields = cpu.split_whitespace();
    let quota: u64 = fields
        .next()
        .context("SandboxUnavailable: missing CPU quota")?
        .parse()?;
    let period: u64 = fields
        .next()
        .context("SandboxUnavailable: missing CPU period")?
        .parse()?;
    anyhow::ensure!(
        period > 0 && quota <= period * 2,
        "SandboxUnavailable: CPU limit was not enforced"
    );
    Ok(())
}

pub(super) fn probe() -> Result<()> {
    let mut arguments = std::env::args().skip(2);
    let policy: Policy = serde_json::from_str(
        &arguments
            .next()
            .context("SandboxPolicyInvalid: missing probe policy")?,
    )?;
    verify_limits(&policy)?;
    for namespace in ["user", "mnt", "net", "pid"] {
        let host = arguments
            .next()
            .context("SandboxUnavailable: missing host namespace")?;
        anyhow::ensure!(
            fs::read_link(format!("/proc/self/ns/{namespace}"))? != Path::new(&host),
            "SandboxUnavailable: namespace was not isolated"
        );
    }
    restrict_exec(&[
        Path::new("/usr"),
        Path::new("/lib"),
        Path::new("/lib64"),
        Path::new("/work"),
    ])?;
    anyhow::ensure!(
        fs::write("/outside-work", b"probe").is_err(),
        "SandboxUnavailable: root is writable"
    );
    let socket = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if socket >= 0 {
        unsafe {
            libc::close(socket);
        }
        bail!("SandboxUnavailable: socket policy was not enforced");
    }
    anyhow::ensure!(
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM),
        "SandboxUnavailable: socket probe failed unexpectedly"
    );
    Ok(())
}

pub(super) fn capabilities() -> Value {
    match Backend::new(&Policy::default()) {
        Ok(backend) => {
            serde_json::json!({"backend":BACKEND, "version":backend.version, "available":true,
            "filesystem":true,"network":"deny","process_tree":true,"resource_limits":true,"executable_allowlist":true,"runtime_isolation":false,"unsupported":[]})
        }
        Err(error) => {
            serde_json::json!({"backend":BACKEND,"available":false,"unsupported":[safe_text(&format!("{error:#}"))],"runtime_isolation":false})
        }
    }
}

pub(super) fn toolchain(options: &BridgeOptions) -> Result<(PathBuf, PathBuf, PathBuf)> {
    let resolve = |program: &Path, name: &str| -> Result<PathBuf> {
        if program.is_absolute() {
            return Ok(canonicalize(program)?);
        }
        anyhow::ensure!(
            program == Path::new(name),
            "SandboxPolicyInvalid: toolchain executable must be an absolute path or the default name"
        );
        // Select the compiler-compatible installed toolchain in a neutral directory, ignoring project
        // rust-toolchain files and rustup overrides supplied through environment.
        let home = std::env::var_os("HOME").context("SandboxUnavailable: no toolchain home")?;
        let rustup = PathBuf::from(&home).join(".cargo/bin/rustup");
        let output = Command::new(rustup).args(["which", "--toolchain", env!("WILLOW_BUILD_RUST_RELEASE"), name]).current_dir("/")
            .env_clear().env("HOME", home).env("PATH", "/usr/bin:/bin").output()
            .context("SandboxUnavailable: installed toolchain unavailable; configure absolute cargo/rustc paths")?;
        anyhow::ensure!(
            output.status.success(),
            "SandboxUnavailable: installed toolchain unavailable"
        );
        Ok(canonicalize(Path::new(
            std::str::from_utf8(&output.stdout)?.trim(),
        ))?)
    };
    let cargo = resolve(&options.cargo, "cargo")?;
    let rustc = resolve(&options.rustc, "rustc")?;
    let root = cargo
        .parent()
        .and_then(Path::parent)
        .context("SandboxPolicyInvalid: invalid toolchain layout")?
        .to_owned();
    anyhow::ensure!(
        rustc.parent().and_then(Path::parent) == Some(root.as_path()) && root != Path::new("/"),
        "SandboxPolicyInvalid: cargo/rustc must share a toolchain root"
    );
    Ok((cargo, rustc, root))
}

fn landlock_abi() -> i64 {
    // Query-only syscall: null attributes and zero size, VERSION flag.
    unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<u8>(),
            0,
            1,
        )
    }
}

pub(super) fn restrict_exec(roots: &[&Path]) -> Result<()> {
    #[repr(C)]
    struct Ruleset {
        handled_access_fs: u64,
    }
    #[repr(C, packed)]
    struct PathRule {
        allowed_access: u64,
        parent_fd: i32,
    }
    let attributes = Ruleset {
        handled_access_fs: 1 | (1 << 13),
    };
    // The kernel copies these fixed-layout input structures during each syscall.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &attributes,
            std::mem::size_of::<Ruleset>(),
            0,
        )
    };
    anyhow::ensure!(
        fd >= 0,
        "SandboxUnavailable: cannot create execution allowlist"
    );
    let ruleset = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    for root in roots {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_CLOEXEC)
            .open(root)?;
        let rule = PathRule {
            allowed_access: if *root == Path::new("/work") {
                1 | (1 << 13)
            } else {
                1
            },
            parent_fd: file.as_raw_fd(),
        };
        let result = unsafe {
            libc::syscall(
                libc::SYS_landlock_add_rule,
                ruleset.as_raw_fd(),
                1,
                &rule,
                0,
            )
        };
        anyhow::ensure!(
            result == 0,
            "SandboxUnavailable: cannot install executable root"
        );
    }
    let result = unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) };
    anyhow::ensure!(
        result == 0,
        "SandboxUnavailable: cannot restrict privileges"
    );
    let result = unsafe { libc::syscall(libc::SYS_landlock_restrict_self, ruleset.as_raw_fd(), 0) };
    anyhow::ensure!(
        result == 0,
        "SandboxUnavailable: cannot enforce executable allowlist"
    );
    restrict_sockets()?;
    Ok(())
}

fn restrict_sockets() -> Result<()> {
    // A network namespace alone does not isolate pathname Unix sockets inside a
    // source mount. Deny socket creation and io_uring (which could create sockets
    // without a socket syscall). socketpair remains private and is permitted.
    #[cfg(target_arch = "x86_64")]
    const ARCH: u32 = 0xc000003e;
    #[cfg(target_arch = "aarch64")]
    const ARCH: u32 = 0xc00000b7;
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    const ARCH: u32 = 0; // Any unknown syscall ABI fails closed.
    let statement = |code, k| libc::sock_filter {
        code,
        jt: 0,
        jf: 0,
        k,
    };
    let jump = |k, jt, jf| libc::sock_filter {
        code: 0x15,
        jt,
        jf,
        k,
    };
    let deny = 0x00050000 | libc::EPERM as u32;
    let mut filter = [
        statement(0x20, 4),
        jump(ARCH, 1, 0),
        statement(0x06, 0x80000000),
        statement(0x20, 0),
        // The x32 syscall table shares AUDIT_ARCH_X86_64; do not permit it.
        libc::sock_filter {
            code: 0x45,
            jt: 0,
            jf: 1,
            k: 0x40000000,
        },
        statement(0x06, deny),
        jump(libc::SYS_socket as u32, 0, 1),
        statement(0x06, deny),
        jump(libc::SYS_io_uring_setup as u32, 0, 1),
        statement(0x06, deny),
        statement(0x06, 0x7fff0000),
    ];
    let program = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    // Kernel copies the filter before returning. no_new_privs is already set.
    let result = unsafe { libc::prctl(libc::PR_SET_SECCOMP, 2, &program) };
    anyhow::ensure!(
        result == 0,
        "SandboxUnavailable: cannot enforce socket policy"
    );
    Ok(())
}

pub(super) fn source_roots(
    request: &Request,
    project: &ProjectManifest,
) -> Result<std::collections::HashSet<PathBuf>> {
    let mut roots = std::collections::HashSet::new();
    roots.insert(request.root.clone());
    for path in &request.policy.read_roots {
        roots.insert(canonicalize(path).context("SandboxMountEscape: invalid read root")?);
    }
    for (alias, spec) in &project.rust_dependencies {
        if let RustDependencySource::Path { path } = spec.normalize(alias)?.source {
            roots.insert(
                canonicalize(&request.root.join(path))
                    .context("SandboxMountEscape: invalid dependency root")?,
            );
        }
    }
    Ok(roots)
}
