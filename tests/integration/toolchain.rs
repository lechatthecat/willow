use super::support::*;

#[test]
fn test_import_as_alias_module_call() {
    let math = r#"
pub fn double(x: i64) -> i64 {
    return x * 2;
}

pub fn is_positive(x: i64) -> bool {
    return x > 0;
}
"#;
    let main = r#"
import math as m;

fn main() {
    let x = m::double(21);

    println(x);
    println(m::is_positive(x));
}
"#;

    let (out, ok) =
        compile_temp_project_and_run(&[("math.wi", math), ("main.wi", main)], "main.wi");
    assert!(ok, "import alias project failed to compile or run");
    assert_eq!(out, "42\ntrue\n");
}

#[test]
fn test_import_diagnostic_unresolved_module_lists_candidate_paths() {
    let stderr = compile_error_stderr(
        r#"
import missing_math;

fn main() {
    println(1);
}
"#,
    );

    for expected in [
        "error[E0401]",
        "unresolved import `missing_math`",
        "module not found",
        "note: tried to find module at:",
        "missing_math.wi",
        "help: create `",
        "or check the import name",
    ] {
        assert!(
            stderr.contains(expected),
            "stderr did not contain `{expected}`:\n{stderr}"
        );
    }
    assert!(
        contains_path_fragment(&stderr, "missing_math/mod.wi"),
        "stderr did not contain missing_math/mod.wi:\n{stderr}"
    );
}

#[test]
fn test_import_diagnostic_private_function_points_to_definition() {
    let tools = r#"
fn secret() -> i64 {
    return 7;
}
"#;
    let main = r#"
import tools;

fn main() {
    println(tools::secret());
}
"#;

    let stderr =
        compile_temp_project_error_stderr(&[("tools.wi", tools), ("main.wi", main)], "main.wi");
    for expected in [
        "error[E0402]",
        "function `secret` is private",
        "private function",
        "`secret` is defined at",
        "tools.wi:2:1",
        "help: make it public with `pub fn secret`",
    ] {
        assert!(
            stderr.contains(expected),
            "stderr did not contain `{expected}`:\n{stderr}"
        );
    }
}

#[test]
fn test_import_diagnostic_cycle_shows_cycle_path() {
    let main = r#"
import a;

fn main() {
    println(1);
}
"#;
    let a = r#"
import b;

pub fn a_value() -> i64 {
    return 1;
}
"#;
    let b = r#"
import a;

pub fn b_value() -> i64 {
    return 2;
}
"#;

    let stderr = compile_temp_project_error_stderr(
        &[("main.wi", main), ("a.wi", a), ("b.wi", b)],
        "main.wi",
    );
    for expected in [
        "error[E0403]",
        "import cycle detected",
        "this import creates a cycle",
        "note: import cycle: a -> b -> a",
        "help: remove one of the imports",
    ] {
        assert!(
            stderr.contains(expected),
            "stderr did not contain `{expected}`:\n{stderr}"
        );
    }
}

#[test]
fn test_import_nested_module_path_compiles_and_runs() {
    let math = r#"
pub fn triple(x: i64) -> i64 {
    return x * 3;
}
"#;
    let main = r#"
import tools::math;

fn main() {
    println(math::triple(14));
}
"#;

    let (out, ok) =
        compile_temp_project_and_run(&[("tools/math.wi", math), ("main.wi", main)], "main.wi");
    assert!(ok, "nested import project failed to compile or run");
    assert_eq!(out, "42\n");
}

#[test]
fn test_import_nested_module_mod_file_compiles_and_runs() {
    let math = r#"
pub fn value() -> i64 {
    return 99;
}
"#;
    let main = r#"
import tools::math as tm;

fn main() {
    println(tm::value());
}
"#;

    let (out, ok) =
        compile_temp_project_and_run(&[("tools/math/mod.wi", math), ("main.wi", main)], "main.wi");
    assert!(
        ok,
        "nested mod-file import project failed to compile or run"
    );
    assert_eq!(out, "99\n");
}

#[test]
fn test_import_nested_diagnostic_lists_candidate_paths() {
    let stderr = compile_error_stderr(
        r#"
import tools::missing_math;

fn main() {
    println(1);
}
"#,
    );

    for expected in ["error[E0401]", "unresolved import `tools::missing_math`"] {
        assert!(
            stderr.contains(expected),
            "stderr did not contain `{expected}`:\n{stderr}"
        );
    }
    for expected in ["tools/missing_math.wi", "tools/missing_math/mod.wi"] {
        assert!(
            contains_path_fragment(&stderr, expected),
            "stderr did not contain `{expected}`:\n{stderr}"
        );
    }
}

#[test]
fn test_import_nested_cycle_shows_cycle_path() {
    let main = r#"
import graph::a;

fn main() {
    println(1);
}
"#;
    let a = r#"
import graph::b;

pub fn a_value() -> i64 {
    return 1;
}
"#;
    let b = r#"
import graph::a;

pub fn b_value() -> i64 {
    return 2;
}
"#;

    let stderr = compile_temp_project_error_stderr(
        &[("main.wi", main), ("graph/a.wi", a), ("graph/b.wi", b)],
        "main.wi",
    );
    for expected in [
        "error[E0403]",
        "import cycle detected",
        "note: import cycle: graph::a -> graph::b -> graph::a",
    ] {
        assert!(
            stderr.contains(expected),
            "stderr did not contain `{expected}`:\n{stderr}"
        );
    }
}

#[test]
fn test_main_signature_accepts_empty_or_array_string_args() {
    let (out, ok) = compile_and_run(
        r#"
import std::collections::Array;

fn main(args: Array<String>) {
    println(42);
}
"#,
    );
    assert!(ok, "main(args: Array<String>) should compile");
    assert_eq!(out, "42\n");
}

#[test]
fn test_main_signature_rejects_invalid_args() {
    assert_compile_error_contains(
        r#"
fn main(args: String) {
    println(args);
}
"#,
        &[
            "error[E1301]",
            "invalid entry point signature for `main`",
            "expected `fn main()` or `fn main(args: Array<String>)`",
        ],
    );
}

#[test]
fn test_main_signature_rejects_duplicate_main() {
    assert_compile_error_contains(
        r#"
fn main() {}

fn main() {}
"#,
        &[
            "error[E1302]",
            "duplicate entry point `main`",
            "first `main` defined here",
        ],
    );
}

#[test]
fn test_main_signature_rejects_missing_main() {
    assert_compile_error_contains(
        r#"
fn helper() {
    println(1);
}
"#,
        &[
            "error[E1303]",
            "missing entry point `main`",
            "help: define an entry point",
        ],
    );
}

#[test]
fn test_runtime_start_runs_user_main_with_program_arguments() {
    let (out, ok) = compile_and_run_with_program_args(
        r#"
fn main() {
    println(42);
}
"#,
        &["alpha", "beta"],
    );
    assert!(ok, "Rust runtime main should return success");
    assert_eq!(out, "42\n");
}

#[test]
fn test_env_args_len_and_arg_read_program_arguments() {
    let (out, ok) = compile_and_run_with_program_args(
        r#"
fn main() {
    println(env::args_len());
    println(env::arg(0).unwrap());
    println(env::arg(1).unwrap());
}
"#,
        &["alpha", "beta"],
    );
    assert!(ok, "env argument builtins should run successfully");
    assert_eq!(out, "2\nalpha\nbeta\n");
}

#[test]
fn test_run_command_forwards_args_after_separator() {
    let (out, ok) = run_command_with_program_args(
        r#"
fn main() {
    println(env::args_len());
    println(env::arg(0).unwrap());
}
"#,
        &["from-run"],
    );
    assert!(ok, "willow run should forward program args after --");
    assert_eq!(out, "1\nfrom-run\n");
}

#[test]
fn test_env_arg_out_of_range_is_option_none() {
    let (out, ok) = compile_and_run_with_program_args(
        r#"
fn main() {
    println(env::arg(-1).is_none());
    println(env::arg(1).is_none());
}
"#,
        &["only"],
    );
    assert!(ok, "env::arg absence must be semantic Option::None: {out}");
    assert_eq!(out, "true\ntrue\n");
}

#[test]
fn test_env_program_name_returns_binary_path() {
    let (out, ok) = compile_and_run_with_program_args(
        r#"
fn main() {
    println(env::program_name());
}
"#,
        &[],
    );
    assert!(ok, "env::program_name should run successfully");
    assert!(
        out.trim().contains("willow_args_test_"),
        "program name should include the generated binary path, got `{out}`"
    );
}

/// Read the generated ABI table the backend imports from the runtime staticlib.
fn backend_runtime_symbols() -> Vec<String> {
    willow_compiler::backend::abi::RUNTIME_SYMBOLS
        .iter()
        .map(|symbol| symbol.name.to_string())
        .collect()
}

#[test]
fn test_backend_runtime_symbol_table_lists_expected_symbols() {
    // Guard the generated schema itself with a non-trivial floor and anchors.
    let symbols = backend_runtime_symbols();
    assert!(
        symbols.len() >= 50,
        "expected the backend runtime symbol table to cover the full imported surface, parsed {}",
        symbols.len()
    );
    for anchor in [
        "willow_alloc_typed",
        "willow_panic",
        "willow_string_alloc",
        "willow_unwind_reason",
    ] {
        assert!(
            symbols.iter().any(|s| s == anchor),
            "backend runtime symbol table failed to find {anchor}"
        );
    }
}

/// Assert the given runtime staticlib exports every symbol the backend imports.
/// Shared by the debug and release coverage tests so the exported
/// surface cannot silently diverge between build profiles.
fn assert_staticlib_exports_backend_symbols(runtime_lib: &Path) {
    use object::{Object, ObjectSymbol};
    let bytes = fs::read(runtime_lib).expect("runtime staticlib should be readable");
    let archive = object::read::archive::ArchiveFile::parse(bytes.as_slice())
        .expect("runtime staticlib should be an archive");
    let mut symbols = std::collections::HashSet::new();
    for member in archive.members() {
        let member = member.expect("archive member should parse");
        let data = member
            .data(bytes.as_slice())
            .expect("archive member should be readable");
        // Rust archives can also contain LLVM bitcode. The callable ABI must
        // be defined in native object members, independent of the host nm's
        // LLVM version or platform-specific output format.
        let Ok(object) = object::File::parse(data) else {
            continue;
        };
        for symbol in object
            .symbols()
            .filter(|s| s.is_definition() && s.is_global())
        {
            if let Ok(name) = symbol.name() {
                let name = if object.format() == object::BinaryFormat::MachO {
                    name.strip_prefix('_').unwrap_or(name)
                } else {
                    name
                };
                symbols.insert(name.to_owned());
            }
        }
    }
    // Generated code now reaches the mark-phase and card-epoch gates through
    // the pinned context, but the staticlib keeps exporting both data symbols
    // for ABI compatibility: they remain the default runtime's gates.
    let missing: Vec<_> = backend_runtime_symbols()
        .into_iter()
        .chain([
            willow_abi::GC_MARK_PHASE_SYMBOL.to_string(),
            willow_abi::GC_CARD_EPOCH_SYMBOL.to_string(),
        ])
        .filter(|name| !symbols.contains(name))
        .collect();
    assert!(
        missing.is_empty(),
        "runtime staticlib {runtime_lib:?} is missing backend symbols: {missing:?}"
    );
}

#[test]
fn test_rust_runtime_staticlib_exports_required_symbols() {
    // Every symbol emitted as a runtime import by the backend must be present in
    // the staticlib, so generated programs always link.
    let runtime_lib = build_runtime_staticlib(false);
    assert_staticlib_exports_backend_symbols(&runtime_lib);
}

#[test]
fn test_release_runtime_staticlib_exports_required_symbols() {
    // The ABI surface must be identical across build profiles: a program built
    // with --release links against the release staticlib, so it must export the
    // same backend-imported symbols as the debug one.
    let runtime_lib = build_runtime_staticlib(true);
    assert_staticlib_exports_backend_symbols(&runtime_lib);
}

#[test]
fn test_build_uses_rust_runtime_without_generated_c_artifacts() {
    let id = unique_test_id();
    let src_path = temp_path(format!("willow_rust_runtime_no_c_{id}.wi"));
    let bin_path = temp_path(format!("willow_rust_runtime_no_c_{id}"));
    fs::write(&src_path, "fn main() { println(42); }").unwrap();

    let compiler = env!("CARGO_BIN_EXE_willow");
    let status = Command::new(compiler)
        .args(["build", &src_path, "-o", &bin_path])
        .test_status()
        .expect("failed to run compiler");

    assert!(status.success(), "Rust runtime build should succeed");
    assert!(
        !Path::new(&format!("{bin_path}_runtime.c")).exists(),
        "compiler must not emit generated runtime C"
    );
    assert!(
        !Path::new(&format!("{bin_path}_runtime.o")).exists(),
        "compiler must not emit generated runtime object"
    );

    let out = Command::new(&bin_path)
        .test_output()
        .expect("failed to run binary");
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "42\n");

    let _ = fs::remove_file(&src_path);
    remove_output_artifacts(&bin_path);
}

/// Check actual elimination, not just the spelling of the linker flags. The
/// used and unused functions live in the same input object so archive-member
/// selection alone cannot make this test pass.
#[cfg(target_os = "linux")]
#[test]
fn test_link_discards_unused_function_sections() {
    let id = unique_test_id();
    let source = temp_path(format!("willow_dead_strip_{id}.c"));
    let object = temp_path(format!("willow_dead_strip_{id}.o"));
    let binary = temp_path(format!("willow_dead_strip_{id}"));
    fs::write(
        &source,
        "int willow_unused_link_probe(void) { return 7; }\nint main(void) { return 0; }\n",
    )
    .unwrap();
    assert!(
        Command::new("cc")
            .args(["-ffunction-sections", "-c", &source, "-o", &object])
            .test_status()
            .unwrap()
            .success()
    );
    let runtime = build_runtime_staticlib(false);
    for strip_symbols in [false, true] {
        let linked = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "toolchain::native_link_fixture", "--nocapture"])
            .env("WILLOW_LINK_FIXTURE_OBJECT", &object)
            .env("WILLOW_LINK_FIXTURE_RUNTIME", &*runtime)
            .env("WILLOW_LINK_FIXTURE_BINARY", &binary)
            .env(
                "WILLOW_LINK_FIXTURE_STRIP",
                if strip_symbols { "1" } else { "0" },
            )
            .test_compile_output(std::time::Duration::from_secs(600))
            .unwrap();
        assert!(linked.status.success(), "{linked:?}");
        assert!(Command::new(&binary).test_status().unwrap().success());
        if !strip_symbols {
            use object::{Object, ObjectSymbol};
            let bytes = fs::read(&binary).unwrap();
            let file = object::File::parse(bytes.as_slice()).unwrap();
            assert!(file.symbols().any(|symbol| symbol.name() == Ok("main")));
            assert!(
                !file
                    .symbols()
                    .any(|symbol| { symbol.name() == Ok("willow_unused_link_probe") })
            );
        }
    }
    let _ = fs::remove_file(source);
    let _ = fs::remove_file(object);
    remove_output_artifacts(&binary);
}

/// Invoke the real linker API inside a bounded, tree-owned fixture process.
#[cfg(target_os = "linux")]
#[test]
fn native_link_fixture() {
    let Some(object) = std::env::var_os("WILLOW_LINK_FIXTURE_OBJECT") else {
        return;
    };
    use willow_compiler::toolchain::{HostToolchain, Toolchain};
    let runtime = std::env::var_os("WILLOW_LINK_FIXTURE_RUNTIME").unwrap();
    let binary = std::env::var("WILLOW_LINK_FIXTURE_BINARY").unwrap();
    let mut options = willow_compiler::CompilerOptions::debug();
    options.target.emit_debug_info = false; // This fixture is C, not Willow.
    options.target.strip_symbols = std::env::var("WILLOW_LINK_FIXTURE_STRIP").as_deref() == Ok("1");
    assert!(
        HostToolchain::new(&options.target)
            .link(Path::new(&object), Path::new(&runtime), &binary)
            .unwrap()
            .success()
    );
}

/// Relocation emitted by the unmodified native ObjectModule import policy.
fn ordinary_import_relocation_flags() -> Vec<object::RelocationFlags> {
    use cranelift_codegen::{
        ir::{InstBuilder, UserFuncName},
        settings::{self, Configurable},
    };
    use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
    use cranelift_module::{Linkage, Module};
    use cranelift_object::{ObjectBuilder, ObjectModule};
    use object::{Object, ObjectSection, ObjectSymbol, RelocationTarget};
    let mut flags = settings::builder();
    if cfg!(target_vendor = "apple") {
        flags.set("is_pic", "true").unwrap();
    }
    let isa = cranelift_native::builder()
        .unwrap()
        .finish(settings::Flags::new(flags))
        .unwrap();
    let mut module = ObjectModule::new(
        ObjectBuilder::new(
            isa,
            "ordinary_import",
            cranelift_module::default_libcall_names(),
        )
        .unwrap(),
    );
    let signature = module.make_signature();
    let import = module
        .declare_function("fallback_probe", Linkage::Import, &signature)
        .unwrap();
    let caller = module
        .declare_function("caller", Linkage::Export, &signature)
        .unwrap();
    let mut context = module.make_context();
    context.func.signature = signature;
    context.func.name = UserFuncName::user(0, caller.as_u32());
    let reference = module.declare_func_in_func(import, &mut context.func);
    let mut builder_context = FunctionBuilderContext::new();
    let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
    let block = builder.create_block();
    builder.switch_to_block(block);
    builder.ins().call(reference, &[]);
    builder.ins().return_(&[]);
    builder.seal_all_blocks();
    builder.finalize(module.target_config());
    module.define_function(caller, &mut context).unwrap();
    let bytes = module.finish().emit().unwrap();
    let file = object::File::parse(bytes.as_slice()).unwrap();
    let relocations: Vec<_> = file
        .sections()
        .flat_map(|section| section.relocations())
        .filter_map(|(_, relocation)| {
            if let RelocationTarget::Symbol(index) = relocation.target()
                && file
                    .symbol_by_index(index)
                    .unwrap()
                    .name()
                    .unwrap()
                    .trim_start_matches('_')
                    == "fallback_probe"
            {
                Some(relocation.flags())
            } else {
                None
            }
        })
        .collect();
    assert!(!relocations.is_empty());
    relocations
}

#[test]
fn test_runtime_calls_follow_native_import_policy() {
    use object::{Object, ObjectSection, ObjectSymbol, RelocationTarget};
    let id = unique_test_id();
    let target_direct = willow_compiler::backend::cranelift::supports_direct_runtime_calls(
        &target_lexicon::Triple::host(),
    );
    // Use Cranelift's ordinary import lowering as the fallback oracle instead
    // of assuming that non-colocated calls have one encoding on every ISA.
    let fallback_flags = ordinary_import_relocation_flags();
    let source = temp_path(format!("willow_import_runtime_{id}.wi"));
    let binary = temp_path(format!("willow_import_runtime_{id}"));
    fs::write(&source, "fn main() { println(42); }").unwrap();
    for mode in ["--debug", "--release"] {
        for explicit_runtime in [false, true] {
            let direct = target_direct && !explicit_runtime;
            let mut command = Command::new(env!("CARGO_BIN_EXE_willow"));
            command.args(["build", &source, "-o", &binary, mode]);
            // RuntimeStaticlib owns a private snapshot. Only retain it
            // when the subprocess bypasses automatic runtime resolution.
            let runtime = explicit_runtime.then(|| build_runtime_staticlib(mode == "--release"));
            if let Some(runtime) = &runtime {
                command.arg("--runtime-lib").arg(&**runtime);
            }
            let output = command
                .env_remove("WILLOW_RUNTIME_LIB")
                .env("WILLOW_KEEP_OBJECT", "1")
                .test_output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let bytes = fs::read(object_path(&binary)).unwrap();
            let file = object::File::parse(bytes.as_slice()).unwrap();
            let mut calls = 0;
            let mut actual_fallback = Vec::new();
            for section in file.sections() {
                for (_, relocation) in section.relocations() {
                    if let RelocationTarget::Symbol(index) = relocation.target()
                        && file
                            .symbol_by_index(index)
                            .unwrap()
                            .name()
                            .unwrap()
                            .trim_start_matches('_')
                            == "willow_println_i64"
                    {
                        assert!(file.symbol_by_index(index).unwrap().is_undefined());
                        // Static runtime calls use signed PC-relative relocations,
                        // while retaining undefined/import symbol linkage.
                        if !direct {
                            actual_fallback.push(relocation.flags());
                            calls += 1;
                            continue;
                        }
                        let expected = match (file.format(), file.architecture()) {
                            (object::BinaryFormat::Elf, object::Architecture::X86_64) => {
                                object::RelocationFlags::Elf {
                                    r_type: object::elf::R_X86_64_PLT32,
                                }
                            }
                            (object::BinaryFormat::Elf, object::Architecture::Aarch64) => {
                                object::RelocationFlags::Elf {
                                    r_type: object::elf::R_AARCH64_CALL26,
                                }
                            }
                            (object::BinaryFormat::Coff, object::Architecture::X86_64) => {
                                object::RelocationFlags::Coff {
                                    typ: object::pe::IMAGE_REL_AMD64_REL32,
                                }
                            }
                            (object::BinaryFormat::Coff, object::Architecture::Aarch64) => {
                                object::RelocationFlags::Coff {
                                    typ: object::pe::IMAGE_REL_ARM64_BRANCH26,
                                }
                            }
                            (object::BinaryFormat::MachO, object::Architecture::X86_64) => {
                                object::RelocationFlags::MachO {
                                    r_type: object::macho::X86_64_RELOC_BRANCH,
                                    r_pcrel: true,
                                    r_length: 2,
                                }
                            }
                            (object::BinaryFormat::MachO, object::Architecture::Aarch64) => {
                                object::RelocationFlags::MachO {
                                    r_type: object::macho::ARM64_RELOC_BRANCH26,
                                    r_pcrel: true,
                                    r_length: 2,
                                }
                            }
                            target => panic!("unsupported native test target: {target:?}"),
                        };
                        assert_eq!(relocation.flags(), expected);
                        calls += 1;
                    }
                }
            }
            assert!(
                calls > 0,
                "expected an imported print runtime helper reference"
            );
            if !direct {
                assert_eq!(actual_fallback, fallback_flags);
            }
            let output = Command::new(&binary).test_output().unwrap();
            assert!(output.status.success());
            assert_eq!(output.stdout, b"42\n");
        }
    }
    let _ = fs::remove_file(source);
    let _ = fs::remove_file(object_path(&binary));
    remove_output_artifacts(&binary);
}

#[test]
fn test_runtime_lib_relocatable_bundle() {
    let root = PathBuf::from(temp_path(format!("willow bundle {}", unique_test_id())));
    let original = root.join("original");
    fs::create_dir_all(original.join("bin")).unwrap();
    fs::create_dir_all(original.join("lib")).unwrap();
    let executable = format!("willow{}", std::env::consts::EXE_SUFFIX);
    fs::copy(
        env!("CARGO_BIN_EXE_willow"),
        original.join("bin").join(&executable),
    )
    .unwrap();
    {
        let runtime = build_runtime_staticlib(false);
        fs::copy(&*runtime, original.join("lib").join(runtime.archive_name())).unwrap();
    }
    let relocated = root.join("relocated");
    fs::rename(&original, &relocated).unwrap();
    let working = root.join("unrelated cwd");
    fs::create_dir(&working).unwrap();
    fs::write(working.join("hello.wi"), "fn main() { println(42); }").unwrap();
    // Any attempt to enter the development fallback fails before Cargo starts.
    let blocked_target = root.join("not a directory");
    fs::write(&blocked_target, "blocked").unwrap();
    for mode in ["--debug", "--release"] {
        let output = Command::new(relocated.join("bin").join(&executable))
            .current_dir(&working)
            .env_remove("WILLOW_RUNTIME_LIB")
            .env("CARGO_TARGET_DIR", &blocked_target)
            .args(["run", "hello.wi", mode])
            .test_output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"42\n");
    }
    // An invalid explicit override must not silently select the valid bundle.
    for cli_override in [false, true] {
        let mut command = Command::new(relocated.join("bin").join(&executable));
        command.current_dir(&working).args(["run", "hello.wi"]);
        if cli_override {
            command
                .env_remove("WILLOW_RUNTIME_LIB")
                .args(["--runtime-lib", "missing-runtime"]);
        } else {
            command.env("WILLOW_RUNTIME_LIB", "missing-runtime");
        }
        let output = command.test_output().unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("missing-runtime"));
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn test_runtime_lib_cli_override_links_program() {
    let runtime_lib = build_runtime_staticlib(false);
    let id = unique_test_id();
    let src_path = temp_path(format!("willow_runtime_cli_override_{id}.wi"));
    let bin_path = temp_path(format!("willow_runtime_cli_override_{id}"));
    fs::write(
        &src_path,
        r#"fn sum(n: i64) -> i64 {
    if n == 0 { return 0; }
    return n + sum(n - 1);
}
fn main() {
    defer { println("override"); }
    println(sum(10));
}"#,
    )
    .unwrap();

    let compiler = env!("CARGO_BIN_EXE_willow");
    let status = Command::new(compiler)
        .args([
            "build",
            &src_path,
            "-o",
            &bin_path,
            "--runtime-lib",
            runtime_lib.to_str().unwrap(),
        ])
        .test_status()
        .expect("failed to run compiler");

    assert!(status.success(), "--runtime-lib build should succeed");
    let out = Command::new(&bin_path)
        .test_output()
        .expect("failed to run binary");
    assert!(out.status.success(), "override binary failed: {out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "55\noverride\n");

    let _ = fs::remove_file(&src_path);
    remove_output_artifacts(&bin_path);
}

#[test]
fn test_runtime_lib_env_override_links_program() {
    let runtime_lib = build_runtime_staticlib(false);
    let id = unique_test_id();
    let src_path = temp_path(format!("willow_runtime_env_override_{id}.wi"));
    let bin_path = temp_path(format!("willow_runtime_env_override_{id}"));
    fs::write(
        &src_path,
        r#"fn sum(n: i64) -> i64 {
    if n == 0 { return 0; }
    return n + sum(n - 1);
}
fn main() {
    defer { println(env::args_len()); }
    println(sum(10));
}"#,
    )
    .unwrap();

    let compiler = env!("CARGO_BIN_EXE_willow");
    let status = Command::new(compiler)
        .args(["build", &src_path, "-o", &bin_path])
        .env("WILLOW_RUNTIME_LIB", &runtime_lib)
        .test_status()
        .expect("failed to run compiler");

    assert!(status.success(), "WILLOW_RUNTIME_LIB build should succeed");
    let out = Command::new(&bin_path)
        .test_output()
        .expect("failed to run binary");
    assert!(out.status.success(), "override binary failed: {out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "55\n0\n");

    let _ = fs::remove_file(&src_path);
    remove_output_artifacts(&bin_path);
}

#[test]
fn test_missing_runtime_lib_reports_actionable_diagnostic() {
    let id = unique_test_id();
    let src_path = temp_path(format!("willow_runtime_missing_{id}.wi"));
    let bin_path = temp_path(format!("willow_runtime_missing_{id}"));
    let missing = temp_path(format!("willow_runtime_missing_{id}.a"));
    fs::write(&src_path, "fn main() { println(1); }").unwrap();

    let compiler = env!("CARGO_BIN_EXE_willow");
    let output = Command::new(compiler)
        .args([
            "build",
            &src_path,
            "-o",
            &bin_path,
            "--runtime-lib",
            &missing,
        ])
        .test_output()
        .expect("failed to run compiler");

    assert!(!output.status.success(), "missing runtime lib should fail");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("runtime library unavailable"), "{stderr}");
    assert!(stderr.contains("--runtime-lib"), "{stderr}");
    assert!(stderr.contains(&missing), "{stderr}");

    let _ = fs::remove_file(&src_path);
    remove_output_artifacts(&bin_path);
}

#[test]
fn test_pow_and_powf_builtins() {
    let (out, ok) = compile_and_run(
        r#"
fn main() {
    println(pow(2.0, 8.0));
    println(powf(9.0, 0.5));
}
"#,
    );
    assert!(ok, "pow builtins should compile and run");
    assert_eq!(out, "256.0\n3.0\n");
}

#[test]
fn test_pow_builtin_requires_f64_arguments() {
    assert_compile_error_contains(
        r#"
fn main() {
    println(pow(2, 8.0));
}
"#,
        &[
            "error[E0201]",
            "mismatched types: expected `f64`, found `i64`",
            "expected `f64`",
        ],
    );
}

#[test]
fn test_f64_to_string_static_call() {
    let (out, ok) = compile_and_run(
        r#"
fn main() {
    let pi = f64::to_string(3.14);
    println(pi);
    println(f64::to_string(10.0));
}
"#,
    );
    assert!(ok, "f64::to_string should compile and run");
    assert_eq!(out, "3.14\n10.0\n");
}

#[test]
fn test_f64_to_string_requires_f64_argument() {
    assert_compile_error_contains(
        r#"
fn main() {
    println(f64::to_string(1));
}
"#,
        &[
            "error[E0201]",
            "mismatched types: expected `f64`, found `i64`",
            "expected `f64`",
        ],
    );
}

#[test]
fn test_f64_parse_static_call_ok_and_err() {
    let (out, ok) = compile_and_run(
        r#"
fn main() {
    let parsed = f64::parse("3.5").unwrap();
    println(parsed);

    let message = match f64::parse("not-a-number") {
        Result::Ok(value) => f64::to_string(value),
        Result::Err(error) => match error {
            ParseFloatError::Invalid(text) => text,
        },
    };
    println(message);
}
"#,
    );
    assert!(ok, "f64::parse should compile and run");
    assert_eq!(out, "3.5\ninvalid float: invalid float literal\n");
}

#[test]
fn test_f64_parse_round_trips_to_string_output() {
    let (out, ok) = compile_and_run(
        r#"
fn main() {
    let value = 0.1 + 0.2;
    let text = f64::to_string(value);
    let parsed = f64::parse(text).unwrap();
    println(parsed == value);
    println(f64::to_string(f64::parse("NaN").unwrap()));
    println(f64::to_string(f64::parse("inf").unwrap()));
    println(f64::to_string(f64::parse("-inf").unwrap()));
}
"#,
    );
    assert!(ok, "f64::parse should round-trip f64::to_string output");
    assert_eq!(out, "true\nNaN\nInfinity\n-Infinity\n");
}

#[test]
fn test_f64_parse_requires_string_argument() {
    assert_compile_error_contains(
        r#"
fn main() {
    println(f64::parse(1.0));
}
"#,
        &[
            "error[E0201]",
            "mismatched types: expected `String`, found `f64`",
            "expected `String`",
        ],
    );
}

#[test]
fn test_f64_parse_wrong_arity_is_error() {
    assert_compile_error_contains(
        r#"
fn main() {
    println(f64::parse());
}
"#,
        &[
            "error[E0201]",
            "function `f64::parse` expects 1 argument, got 0",
        ],
    );
}

#[test]
fn test_format_f64_supported_specifiers() {
    let (out, ok) = compile_and_run(
        r#"
fn main() {
    println(format("{:.6f}", 3.14));
    println(format("{:.16f}", 1.5));
    println(format("{:.17g}", 3.14));
}
"#,
    );
    assert!(ok, "format builtin should compile and run");
    assert_eq!(out, "3.140000\n1.5000000000000000\n3.1400000000000001\n");
}

#[test]
fn test_format_f64_invalid_specifier_reports_e1401() {
    // `{}` became a valid display placeholder; a genuinely
    // unsupported specifier still reports E1401.
    assert_compile_error_contains(
        r#"
fn main() {
    println(format("{:x}", 3.14));
}
"#,
        &["error[E1401]", "invalid format specifier `{:x}`"],
    );
}

#[test]
fn test_optional_class_reference_accepts_none_and_predicate() {
    let (out, ok) = compile_and_run(
        r#"
class Node {
    value: i64;
    next: Option<Node>;
}

fn main() {
    let node: Option<Node> = None;
    println(node.is_none());
}
"#,
    );
    assert!(ok, "optional class reference should accept None");
    assert_eq!(out, "true\n");
}

#[test]
fn test_qualified_none_requires_option_context() {
    assert_compile_error_contains(
        r#"
fn main() {
    let value = Option::None;
}
"#,
        &[
            "error[E1801]",
            "cannot infer type parameter `T` for `Option::None`",
            "add a type annotation",
        ],
    );
}

#[test]
fn test_none_rejected_for_non_option_type() {
    assert_compile_error_contains(
        r#"
fn main() {
    let value: i64 = Option::None;
}
"#,
        &[
            "error[E0201]",
            "mismatched types: expected `i64`, found `Option<void>`",
            "expected `i64`",
        ],
    );
}

#[test]
fn test_none_rejected_for_non_option_return() {
    assert_compile_error_contains(
        r#"
class Node {
    value: i64;
}

fn missing() -> Node {
    return Option::None;
}

fn main() {
}
"#,
        &[
            "error[E0201]",
            "mismatched types: expected `Node`, found `Option<void>`",
        ],
    );
}

#[test]
fn test_nullable_value_rejected_for_non_nullable_parameter() {
    assert_compile_error_contains(
        r#"
class Node {
    value: i64;
}

fn use_node(node: Node) {
}

fn main() {
    let node: Option<Node> = None;
    use_node(node);
}
"#,
        &[
            "error[E0201]",
            "mismatched types: expected `Node`, found `Option<Node>`",
        ],
    );
}

#[test]
fn test_nullable_primitive_sugar_is_boxed_option() {
    let (out, ok) = compile_and_run(
        r#"
fn main() {
    let value: i64? = None;
    println(value.is_none());
}
"#,
    );
    assert!(ok, "i64? should normalize to Option<i64>");
    assert_eq!(out, "true\n");
}

#[test]
fn test_option_field_and_method_access_after_match() {
    let (out, ok) = compile_and_run(
        r#"
class Node {
    pub init(self, value: i64, next: Option<Node>) {
        self.value = value;
        self.next = next;
    }
    pub value: i64;
    next: Option<Node>;

    pub fn get(self) -> i64 {
        return self.value;
    }
}

fn value_or_zero(node: Option<Node>) -> i64 {
    match node {
        Some(value) => return value.value,
        None => return 0,
    }
}

fn method_value_or_zero(node: Option<Node>) -> i64 {
    match node {
        Some(value) => return value.get(),
        None => return 0,
    }
}

fn main() {
    let node: Node = new Node(7, None);
    let maybe: Option<Node> = Some(node);
    println(value_or_zero(maybe));
    println(value_or_zero(None));
    println(method_value_or_zero(maybe));
    match maybe { Some(value) => println(value.value), None => println(0) }
}
"#,
    );
    assert!(
        ok,
        "matching Option should allow safe field and method access"
    );
    assert_eq!(out, "7\n0\n7\n7\n");
}

#[test]
fn test_option_ternary_uses_explicit_some_and_none() {
    let (out, ok) = compile_and_run(
        r#"
class Node {
    pub init(self, value: i64, next: Option<Node>) {
        self.value = value;
        self.next = next;
    }
    value: i64;
    next: Option<Node>;
}

fn choose(cond: bool, node: Node) -> Option<Node> {
    return cond ? Some(node) : None;
}

fn main() {
    let node: Node = new Node(9, None);
    let selected = choose(true, node);
    let missing = choose(false, node);
    println(selected.is_some());
    println(missing.is_none());
}
"#,
    );
    assert!(ok, "ternary should preserve Option<Node>");
    assert_eq!(out, "true\ntrue\n");
}

#[test]
fn test_nullable_direct_field_access_is_rejected() {
    assert_compile_error_contains(
        r#"
class Node {
    value: i64;
    next: Option<Node>;
}

fn value(node: Option<Node>) -> i64 {
    return node.value;
}
"#,
        &[
            "error[E0201]",
            "cannot access field `value` on `Option<Node>` without handling absence",
        ],
    );
}

#[test]
fn test_nullable_direct_method_call_is_rejected() {
    assert_compile_error_contains(
        r#"
class Node {
    value: i64;
    next: Option<Node>;

    pub fn get(self) -> i64 {
        return self.value;
    }
}

fn value(node: Option<Node>) -> i64 {
    return node.get();
}
"#,
        &[
            "error[E0201]",
            "cannot call method `get` on `Option<Node>` without handling absence",
        ],
    );
}

#[test]
fn test_option_assignment_does_not_allow_direct_field_access() {
    assert_compile_error_contains(
        r#"
class Node {
    value: i64;
    next: Option<Node>;
}

fn value(node: Option<Node>) -> i64 {
    let mut current: Option<Node> = node;
    current = None;
    return current.value;
}
"#,
        &[
            "error[E0201]",
            "cannot access field `value` on `Option<Node>` without handling absence",
        ],
    );
}

#[test]
fn test_option_equality_is_rejected() {
    assert_compile_error_contains(
        r#"
fn main() {
    let value: Option<i64> = None;
    println(value == None);
}
"#,
        &[
            "error[E0201]",
            "`Option<T>` does not support `==`",
            "use `value.is_none()`",
        ],
    );
}

// Check object alignment as well as final addresses: a coincidentally aligned
// link must not hide a missing alignment requirement on the input section.
#[test]
fn test_generated_functions_have_cache_line_alignment() {
    use object::{Object, ObjectSection, ObjectSymbol, SymbolKind};

    let id = unique_test_id();
    let source = temp_path(format!("willow_function_alignment_{id}.wi"));
    let binary = temp_path(format!("willow_function_alignment_{id}"));
    fs::write(
        &source,
        r#"fn power(x: f64, y: f64) -> f64 { return x ** y; }
fn fib(n: i64) -> i64 {
    if n < 2 { return n; }
    return fib(n - 1) + fib(n - 2);
}
fn main() {
    defer { println(7); }
    println(fib(10));
    println(power(2.0, 3.0));
}"#,
    )
    .unwrap();
    for mode in ["--debug", "--release"] {
        let output = Command::new(env!("CARGO_BIN_EXE_willow"))
            .args(["build", &source, "-o", &binary, mode])
            .env("WILLOW_KEEP_OBJECT", "1")
            .test_output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let bytes = fs::read(object_path(&binary)).unwrap();
        let file = object::File::parse(bytes.as_slice()).unwrap();
        let mut names = std::collections::HashSet::new();
        for symbol in file
            .symbols()
            .filter(|s| s.kind() == SymbolKind::Text && s.is_definition())
        {
            let name = symbol.name().unwrap();
            let section = file
                .section_by_index(symbol.section_index().unwrap())
                .unwrap();
            assert!(
                section.align() >= 64,
                "{mode}: {name}: section alignment {}",
                section.align()
            );
            assert_eq!(symbol.address() % 64, 0, "{mode}: {name}");
            names.insert(name.to_owned());
        }
        assert!(
            names.iter().any(|name| name.contains("pow_f64")),
            "missing math helper: {names:?}"
        );
        assert!(
            names.iter().any(|name| name.contains("poll")),
            "missing async poll: {names:?}"
        );
        assert!(
            names.iter().any(|name| name.contains("fib")),
            "missing recursive function: {names:?}"
        );
        let linked_bytes = fs::read(&binary).unwrap();
        let linked = object::File::parse(linked_bytes.as_slice()).unwrap();
        for symbol in linked
            .symbols()
            .filter(|s| s.kind() == SymbolKind::Text && s.is_definition())
        {
            if symbol.name().is_ok_and(|name| names.contains(name)) {
                assert_eq!(
                    symbol.address() % 64,
                    0,
                    "{mode}: linked {}",
                    symbol.name().unwrap()
                );
            }
        }
        let output = Command::new(&binary).test_output().unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"55\n8.0\n7\n");
    }
    let _ = fs::remove_file(source);
    let _ = fs::remove_file(object_path(&binary));
    remove_output_artifacts(&binary);
}

#[test]
fn abi_handshake_has_one_call_for_increasing_function_counts() {
    for count in [1, 8, 32] {
        let mut source = String::new();
        for i in 0..count {
            source.push_str(&format!(
                "fn f{i}(x: i64) -> i64 {{ if x > 0 {{ return x; }} return 0; }}\n"
            ));
        }
        source.push_str("fn main() { println(f0(42)); }");
        let targets = compile_and_collect_relocation_targets_all(&source, &[]);
        assert_eq!(
            targets
                .iter()
                .filter(|name| *name == "willow_runtime_check_abi")
                .count(),
            1,
            "{count} functions"
        );
    }
}

#[test]
fn task_migration_allocation_context_has_linear_generated_size() {
    let mut measurements = Vec::new();
    for count in [1, 8, 32] {
        let mut source = String::from("class Cell { pub value: i64; }\n");
        for i in 0..count {
            source.push_str(&format!(
                "fn f{i}(x: i64) -> Cell {{ return new Cell(x); }}\n"
            ));
        }
        source.push_str("fn main() {");
        for i in 0..count {
            source.push_str(&format!("println(f{i}({i}).value);"));
        }
        source.push('}');
        let targets = compile_and_collect_relocation_targets_all(&source, &[]);
        let lookups = targets
            .iter()
            .filter(|name| *name == "willow_gc_current_tlab")
            .count();
        assert_eq!(lookups, 0, "allocation must use the pinned context");
        assert!(!targets.iter().any(|name| name == "willow_stack_helper_set"));
        assert!(!targets.iter().any(|name| name == "__willow_gc_tlab_state"));
        let slow_sites = targets
            .iter()
            .filter(|name| *name == "willow_gc_alloc_slow")
            .count();
        assert!(slow_sites > 0 && slow_sites <= 8 * count + 8);
        println!("functions={count} allocation_tls_lookups={lookups} slow_sites={slow_sites}");
        measurements.push((count, slow_sites));
    }
    let slope_numerator = measurements[1].1 - measurements[0].1;
    assert_eq!(
        (measurements[2].1 - measurements[0].1) * 7,
        slope_numerator * 31
    );
}

#[test]
fn abi_handshake_covers_empty_async_and_static_entry_paths() {
    for source in [
        "fn main() {}",
        "fn main() { println(42); }",
        "class C { pub static x: i64 = 42; } fn main() { println(C::x); }",
    ] {
        let targets = compile_and_collect_relocation_targets_all(source, &[]);
        assert_eq!(
            targets
                .iter()
                .filter(|name| *name == "willow_runtime_check_abi")
                .count(),
            1
        );
        assert!(compile_and_run(source).1);
    }
}

#[test]
fn test_runtime_direct_call_operations() {
    let source =
        include_str!("../../tests/regressions/runtime_direct_calls.wi").replace("10000", "100");
    for run in [
        compile_and_run,
        compile_and_run_release,
        compile_and_run_gc_stress_all,
    ] {
        let (output, success) = run(&source);
        assert!(success, "{output}");
        assert_eq!(output, "190\n100\n99\nruntime direct calls\n");
    }
}

#[test]
fn test_i64_parse_rules_and_composition() {
    // Signed boundaries, zeros and leading zeros; then every rejected syntax
    // family. All paths go through compiled Willow and typed Result matching.
    let valid = [
        ("0", "0"),
        ("-0", "0"),
        ("+0", "0"),
        ("42", "42"),
        ("+42", "42"),
        ("-42", "-42"),
        ("00042", "42"),
        ("-00042", "-42"),
        ("9223372036854775807", "9223372036854775807"),
        ("+9223372036854775807", "9223372036854775807"),
        ("-9223372036854775808", "-9223372036854775808"),
    ];
    let invalid = [
        "",
        "+",
        "-",
        " 1",
        "1 ",
        "1 2",
        "++1",
        "--1",
        "+-1",
        "-+1",
        "1_000",
        "0xff",
        "0b10",
        "1.0",
        "1e2",
        "NaN",
        "１２",
        "−1",
        "9223372036854775808",
        "-9223372036854775809",
        "999999999999999999999999999",
    ];
    let mut source = String::from(
        r#"
fn parse(text: String) -> Result<i64, ParseIntError> {
    let value = i64::parse(text)?;
    return Result::Ok(value);
}
fn display(text: String) -> String {
    let result: Result<i64, ParseIntError> = parse(text);
    return match result {
        Result::Ok(value) => value.to_string(),
        Result::Err(error) => match error { ParseIntError::Invalid(message) => "invalid", },
    };
}
fn main() {
"#,
    );
    let mut expected = String::new();
    for (input, output) in valid {
        source.push_str(&format!("println(display(\"{input}\"));\n"));
        expected.push_str(output);
        expected.push('\n');
    }
    for input in invalid {
        source.push_str(&format!("println(display(\"{input}\"));\n"));
        expected.push_str("invalid\n");
    }
    source.push_str(
        r#"
    println(true ? i64::parse("7").unwrap() : 0);
    println(false ? 0 : i64::parse("8").unwrap());
    println(i64::parse((-42).to_string()).unwrap() + 43);
    println(true ? f64::parse("2.5").unwrap() : 0.0);
}
"#,
    );
    expected.push_str("7\n8\n1\n2.5\n");
    let (out, ok) = compile_and_run(&source);
    assert!(ok, "{out}");
    assert_eq!(out, expected);
}

#[test]
fn test_i64_parse_diagnostics() {
    for (call, message) in [
        (
            "i64::parse(1)",
            "mismatched types: expected `String`, found `i64`",
        ),
        (
            "i64::parse()",
            "function `i64::parse` expects 1 argument, got 0",
        ),
        (
            "i64::parse(\"1\", \"2\")",
            "function `i64::parse` expects 1 argument, got 2",
        ),
    ] {
        assert_compile_error_contains(
            &format!("fn main() {{ {call}; }}"),
            &["error[E0201]", message],
        );
    }
}

#[test]
fn test_i64_parse_gc_stress() {
    let (out, ok) = compile_and_run_gc_stress_all(
        r#"
fn main() {
    let mut sum = 0;
    for i in 0..100 {
        let text = i.to_string();
        let result = i64::parse(text);
        let error = i64::parse(text + "x");
        sum += result.unwrap();
        let message = match error {
            Result::Ok(value) => "unexpected",
            Result::Err(error) => match error { ParseIntError::Invalid(message) => message, },
        };
        if i == 99 { println(message); }
    }
    println(sum);
}
"#,
    );
    assert!(ok, "{out}");
    assert_eq!(
        out,
        "invalid integer: invalid digit found in string\n4950\n"
    );
}

#[test]
fn test_i64_parse_example() {
    let (out, ok) = compile_and_run(include_str!("../../example/i64_parse.wi"));
    assert!(ok, "{out}");
    assert_eq!(out, "42\n-9223372036854775808\nparse failed\n");
}
