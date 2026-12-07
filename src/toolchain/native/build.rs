//! Explicit source builds. Resolution never executes a compiler or target probe.
//! This layer has no artifact cache: each link owns fresh intermediate archives.
use super::*;
use crate::package::CommandError;
use std::collections::HashSet;
use std::process::Command;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Tool {
    pub path: PathBuf,
    pub version: String,
    pub sha256: String,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Family {
    Clang,
    Gnu,
    Msvc,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Language {
    C,
    Cpp,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Sysroot {
    pub path: PathBuf,
    pub sha256: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
pub struct Recipe {
    pub compiler: Tool,
    pub archiver: Tool,
    pub linker: Tool,
    pub family: Family,
    pub language: Language,
    pub dialect: String,
    /// Toolchain target, explicit even for compilers with a fixed default target.
    pub target: String,
    pub sysroot: Option<Sysroot>,
    pub sources: Vec<String>,
    pub headers: Vec<String>,
    pub adapter: String,
    #[serde(default)]
    pub flags: Vec<String>,
    #[serde(default)]
    pub link_flags: Vec<String>,
    #[serde(default)]
    pub defines: BTreeMap<String, String>,
    /// Complete native tool environment; ambient CPATH/CFLAGS/LIB are not inherited.
    #[serde(default)]
    pub environment: BTreeMap<String, String>,
}
#[derive(Debug)]
pub struct Unit {
    pub key: String,
    root: PathBuf,
    artifact: Artifact,
    sources: Vec<PathBuf>,
    target: String,
}
#[derive(Default)]
pub(super) struct Snapshot {
    digests: HashMap<PathBuf, String>,
    bytes: u64,
}
impl Snapshot {
    fn tool(&mut self, tool: &Tool) -> Result<()> {
        ensure!(
            tool.path.is_absolute() && !tool.version.trim().is_empty(),
            CommandError::new("native_tool_identity_invalid", "invalid native build input")
        );
        let path = rust_bridge_build::canonicalize(&tool.path).with_context(|| {
            CommandError::new("native_compiler_absent", tool.path.display().to_string())
        })?;
        if !self.digests.contains_key(&path) {
            self.bytes += std::fs::metadata(&path)?.len();
            self.digests.insert(path.clone(), digest_file(&path)?);
        }
        ensure!(
            self.digests[&path] == tool.sha256,
            CommandError::new(
                "native_tool_digest_mismatch",
                tool.path.display().to_string()
            )
        );
        Ok(())
    }
}
pub(super) fn prepare(
    root: &Path,
    artifact: &Artifact,
    recipe: &Recipe,
    target: &str,
    snapshot: &mut Snapshot,
) -> Result<Unit> {
    ensure!(
        matches!(artifact.source, Source::Local { .. })
            && artifact.linkage == Linkage::Static
            && artifact.inputs.is_empty(),
        CommandError::new(
            "native_build_ownership",
            "source builds require local static inputs owned by Willow"
        )
    );
    ensure!(
        recipe.target == target,
        CommandError::new("native_target_mismatch", "invalid native build input")
    );
    ensure!(
        (recipe.family == Family::Msvc) == target.ends_with("windows-msvc"),
        CommandError::new(
            "native_toolchain_family_mismatch",
            "invalid native build input"
        )
    );
    ensure!(
        matches!(
            (recipe.language, recipe.dialect.as_str()),
            (Language::C, "c11" | "c17") | (Language::Cpp, "c++17" | "c++20")
        ),
        CommandError::new("native_dialect_unsupported", "invalid native build input")
    );
    for tool in [&recipe.compiler, &recipe.archiver, &recipe.linker] {
        snapshot.tool(tool)?;
    }
    if let Some(sysroot) = &recipe.sysroot {
        ensure!(
            sysroot.path.is_absolute() && recipe.family != Family::Msvc,
            CommandError::new("native_sysroot_unsupported", "invalid native build input")
        );
        let path = rust_bridge_build::canonicalize(&sysroot.path)?;
        ensure!(
            hash_tree(&path, &mut snapshot.digests, &mut snapshot.bytes)? == sysroot.sha256,
            CommandError::new(
                "native_sysroot_digest_mismatch",
                "invalid native build input"
            )
        );
    }
    // Path-bearing options must use explicit inputs/sysroot fields. A response
    // file or injected include would otherwise escape the recorded snapshot.
    for flag in &recipe.flags {
        ensure!(
            matches!(
                flag.as_str(),
                "-O0"
                    | "-O1"
                    | "-O2"
                    | "-O3"
                    | "-Os"
                    | "-g"
                    | "-fPIC"
                    | "-pthread"
                    | "-Wall"
                    | "-Wextra"
                    | "-Werror"
                    | "/Od"
                    | "/O1"
                    | "/O2"
                    | "/Zi"
                    | "/MD"
                    | "/MT"
                    | "/W4"
                    | "/WX"
            ),
            CommandError::new("native_flag_unsupported", flag)
        );
    }
    for flag in &recipe.link_flags {
        ensure!(
            matches!(flag.as_str(), "-pthread" | "-g"),
            CommandError::new("native_link_flag_unsupported", flag)
        );
    }
    for name in recipe.defines.keys() {
        ensure!(
            willow_abi::native::identifier(name),
            CommandError::new("native_define_invalid", "invalid native build input")
        );
    }
    let mut unique = HashSet::new();
    let mut sources = Vec::new();
    for input in recipe.sources.iter().chain([&recipe.adapter]) {
        let path = rooted(root, input)?;
        ensure!(
            path.is_file() && unique.insert(path.clone()),
            CommandError::new("native_source_duplicate_or_invalid", input)
        );
        sources.push(path);
    }
    for input in &recipe.headers {
        ensure!(
            rooted(root, input)?.is_file(),
            CommandError::new("native_header_invalid", input)
        );
    }
    // Source digest covers every file, including transitive includes, only once
    // in the native resolver snapshot; repeated header references add no hashing.
    let key = digest(&serde_json::to_vec(&(
        artifact,
        target,
        include_str!("../../../crates/willow_abi/include/willow_native.h"),
    ))?);
    Ok(Unit {
        key,
        root: root.to_owned(),
        artifact: artifact.clone(),
        sources,
        target: target.to_owned(),
    })
}
fn recipe(unit: &Unit) -> &Recipe {
    unit.artifact
        .build
        .as_ref()
        .expect("source build unit has recipe")
}

pub(super) fn validate_linkers(units: &[Unit]) -> Result<()> {
    if let Some(first) = units.first() {
        let a = recipe(first);
        for unit in &units[1..] {
            let b = recipe(unit);
            ensure!(
                (
                    &a.linker,
                    &a.link_flags,
                    &a.environment,
                    &a.sysroot,
                    a.family
                ) == (
                    &b.linker,
                    &b.link_flags,
                    &b.environment,
                    &b.sysroot,
                    b.family
                ),
                CommandError::new("native_linker_conflict", "invalid native build input")
            );
        }
    }
    Ok(())
}
#[derive(Debug, Clone)]
pub(crate) struct Linker {
    pub program: PathBuf,
    pub flags: Vec<String>,
    pub environment: BTreeMap<String, String>,
}
fn target_flags(recipe: &Recipe) -> Vec<String> {
    let mut flags = Vec::new();
    if recipe.family == Family::Clang {
        flags.push(format!("--target={}", recipe.target));
    }
    if let Some(sysroot) = &recipe.sysroot {
        flags.push(format!("--sysroot={}", sysroot.path.display()));
    }
    flags
}
impl Linker {
    pub(crate) fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command
            .env_clear()
            .envs(&self.environment)
            .args(&self.flags);
        command
    }
}
/// Keeps all native intermediates alive through the final link, then removes them.
#[derive(Debug, Default)]
pub struct Built {
    directories: Vec<PathBuf>,
    pub args: Vec<String>,
    pub(crate) linker: Option<Linker>,
}
impl Drop for Built {
    fn drop(&mut self) {
        for dir in &self.directories {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}
fn run(command: &mut Command) -> Result<()> {
    let output = command.output().with_context(|| {
        CommandError::new(
            "native_build_spawn_failed",
            command.get_program().to_string_lossy(),
        )
    })?;
    ensure!(
        output.status.success(),
        CommandError::new(
            "native_build_failed",
            String::from_utf8_lossy(&output.stderr)
        )
        .with_field("tool", command.get_program().to_string_lossy())
        .with_field("status", output.status.to_string())
    );
    Ok(())
}
impl NativePlan {
    pub fn build(&self, sandboxed: bool) -> Result<Built> {
        ensure!(
            !sandboxed || self.builds.is_empty(),
            "SandboxUnavailable: explicit native source tools are not supported by this sandbox backend"
        );
        let mut built = Built {
            args: self.args.clone(),
            directories: Vec::new(),
            linker: None,
        };
        let mut snapshot = Snapshot::default();
        if self.builds.is_empty() {
            return Ok(built);
        }
        let input_snapshot = temporary_directory()?;
        built.directories.push(input_snapshot.clone());
        let mut copied = HashSet::new();
        for unit in &self.builds {
            copy_inputs(&self.project_root, &unit.root, &input_snapshot, &mut copied)?;
        }
        let mut sources = HashMap::new();
        let mut bytes = 0;
        let mut symbols = self.static_symbols.clone();
        // Revalidate the complete snapshot before starting any subprocess.
        for unit in &self.builds {
            ensure!(
                hash_tree(
                    &input_snapshot.join(unit.root.strip_prefix(&self.project_root)?),
                    &mut sources,
                    &mut bytes
                )? == unit.artifact.digest,
                CommandError::new("native_source_changed", "invalid native build input")
            );
            prepare(
                &input_snapshot.join(unit.root.strip_prefix(&self.project_root)?),
                &unit.artifact,
                recipe(unit),
                &unit.target,
                &mut snapshot,
            )?;
        }
        let mut replacements = HashMap::new();
        for (index, unit) in self.builds.iter().enumerate() {
            let source_root = input_snapshot.join(unit.root.strip_prefix(&self.project_root)?);
            let dir = temporary_directory()?;
            built.directories.push(dir.clone());
            std::fs::write(
                dir.join("willow_native.h"),
                include_bytes!("../../../crates/willow_abi/include/willow_native.h"),
            )?;
            let archive = compile_archive(unit, &source_root, &dir)?;
            payload::validate(
                &archive,
                &unit.artifact.architecture,
                &unit.artifact.abi,
                Linkage::Static,
                |name, definition| {
                    if let Some(previous) = symbols.get(name) {
                        ensure!(
                            definition.compatible(previous),
                            "native_symbol_conflict: {name}"
                        );
                    } else {
                        symbols.insert(name.to_owned(), definition);
                    }
                    Ok(())
                },
            )?;
            let placeholder = format!("willow-native-build:{index}");
            replacements.insert(
                placeholder,
                archive.to_str().context("native_non_utf8_path")?.to_owned(),
            );
        }
        for arg in &mut built.args {
            if let Some(path) = replacements.get(arg) {
                *arg = path.clone();
            }
        }
        if let Some(unit) = self.builds.first() {
            let r = recipe(unit);
            let mut flags = target_flags(r);
            flags.extend(r.link_flags.clone());
            built.linker = Some(Linker {
                program: r.linker.path.clone(),
                flags,
                environment: r.environment.clone(),
            });
        }
        Ok(built)
    }
}
fn temporary_directory() -> Result<PathBuf> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    loop {
        let path = std::env::temp_dir().join(format!(
            "willow-native-build-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        match builder.create(&path) {
            Ok(()) => return Ok(rust_bridge_build::canonicalize(&path)?),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
}
#[cfg(test)]
mod tests;

// Preserve relative include topology across overlapping source roots while
// copying every unique file at most once. Never compile mutable project inputs.
fn copy_inputs(
    project: &Path,
    root: &Path,
    output: &Path,
    seen: &mut HashSet<PathBuf>,
) -> Result<()> {
    let mut pending = vec![root.to_owned()];
    while let Some(path) = pending.pop() {
        if !seen.insert(path.clone()) {
            continue;
        }
        let destination = output.join(path.strip_prefix(project)?);
        let metadata = std::fs::symlink_metadata(&path)?;
        if metadata.is_dir() {
            std::fs::create_dir_all(&destination)?;
            for entry in std::fs::read_dir(path)? {
                pending.push(entry?.path());
            }
        } else {
            ensure!(
                metadata.is_file() && !metadata.file_type().is_symlink(),
                "native_unsafe_link"
            );
            if let Some(parent) = destination.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(path, destination)?;
        }
    }
    Ok(())
}

fn compile_archive(unit: &Unit, source_root: &Path, dir: &Path) -> Result<PathBuf> {
    let r = recipe(unit);
    let include_roots = unit
        .artifact
        .header_roots
        .iter()
        .map(|p| rooted(source_root, p))
        .collect::<Result<Vec<_>>>()?;
    let mut objects = Vec::new();
    for (i, source) in unit.sources.iter().enumerate() {
        let source = source_root.join(source.strip_prefix(&unit.root)?);
        let object = format!("unit-{i}.o");
        let mut command = Command::new(&r.compiler.path);
        command
            .env_clear()
            .envs(&r.environment)
            .current_dir(dir)
            .args(target_flags(r))
            .args(&r.flags);
        if r.family == Family::Msvc {
            command.args([
                "/nologo",
                "/c",
                if r.language == Language::C {
                    "/TC"
                } else {
                    "/TP"
                },
            ]);
            command
                .arg(format!("/std:{}", r.dialect))
                .arg(format!("/I{}", dir.display()));
            if r.language == Language::Cpp {
                command.arg("/EHsc");
            }
            for header in &include_roots {
                command.arg(format!("/I{}", header.display()));
            }
            for (key, value) in &r.defines {
                command.arg(format!("/D{key}={value}"));
            }
            command.arg(&source).arg(format!("/Fo{object}"));
        } else {
            command.args([
                "-c",
                "-x",
                if r.language == Language::C {
                    "c"
                } else {
                    "c++"
                },
            ]);
            command
                .arg(format!("-std={}", r.dialect))
                .arg("-I")
                .arg(dir);
            for header in &include_roots {
                command.arg("-I").arg(header);
            }
            for (key, value) in &r.defines {
                command.arg(format!("-D{key}={value}"));
            }
            command.arg(&source).arg("-o").arg(&object);
        }
        run(&mut command)?;
        objects.push(object);
    }
    let archive = dir.join(if r.family == Family::Msvc {
        "native.lib"
    } else {
        "libnative.a"
    });
    let mut command = Command::new(&r.archiver.path);
    command.env_clear().envs(&r.environment).current_dir(dir);
    if r.family == Family::Msvc {
        command
            .arg("/nologo")
            .arg(format!("/OUT:{}", archive.display()));
    } else {
        command.arg("crs").arg(&archive);
    }
    run(command.args(objects))?;

    Ok(archive)
}
