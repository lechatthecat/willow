use super::*;
use std::fs;
use willow_abi::c;
mod ownership {
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/crates/willow_runtime/src/native_adapter.rs"
    ));
}

struct Fixture {
    root: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        Self {
            root: temporary_directory().unwrap(),
        }
    }
    fn artifact(&self) -> Artifact {
        fs::create_dir_all(self.root.join("input")).unwrap();
        fs::write(
            self.root.join("input/adapter.c"),
            "#include \"shared.h\"\nint adapter(void) {return VALUE;}\n",
        )
        .unwrap();
        fs::write(self.root.join("input/shared.h"), "#define VALUE 42\n").unwrap();
        let tool = self.root.join("tool");
        fs::write(&tool, "unexecutable compiler fingerprint").unwrap();
        let tool = Tool {
            sha256: digest_file(&tool).unwrap(),
            path: tool,
            version: "test 1".into(),
        };
        Artifact {
            build: Some(Recipe {
                compiler: tool.clone(),
                archiver: tool.clone(),
                linker: tool,
                family: Family::Gnu,
                language: Language::C,
                dialect: "c11".into(),
                target: "x86_64-unknown-linux-gnu".into(),
                sysroot: None,
                sources: vec![],
                headers: vec!["shared.h".into()],
                adapter: "adapter.c".into(),
                flags: vec![],
                link_flags: vec![],
                defines: BTreeMap::new(),
                environment: BTreeMap::new(),
            }),
            source: Source::Local {
                path: "input".into(),
            },
            digest: digest_tree(&self.root.join("input")).unwrap(),
            architecture: "x86_64".into(),
            abi: "c-sysv".into(),
            abi_version: "1".into(),
            linkage: Linkage::Static,
            loader: None,
            inputs: vec![],
            header_roots: vec![".".into()],
            adapter_roots: vec![],
        }
    }
    fn manifest(&self, artifact: Artifact) -> NativeManifest {
        NativeManifest {
            roots: vec!["demo".into()],
            reproducible: false,
            libraries: BTreeMap::from([(
                "demo".into(),
                Library {
                    name: "demo".into(),
                    version: "1".into(),
                    license: "MIT".into(),
                    provenance: "test".into(),
                    dependencies: vec![],
                    targets: BTreeMap::from([("x86_64-unknown-linux-gnu".into(), artifact)]),
                },
            )]),
        }
    }
    fn prepare(&self, a: &Artifact) -> Result<Unit> {
        prepare(
            &self.root.join("input"),
            a,
            a.build.as_ref().unwrap(),
            "x86_64-unknown-linux-gnu",
            &mut Snapshot::default(),
        )
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn native_build_metadata_never_executes_tools_or_target_probes() {
    let f = Fixture::new();
    let a = f.artifact();
    let p = resolve(&f.root, &f.manifest(a), "x86_64-unknown-linux-gnu", true).unwrap();
    assert_eq!(p.builds.len(), 1);
    assert_eq!(p.args, ["willow-native-build:0"]);
    assert!(
        p.build(true)
            .unwrap_err()
            .to_string()
            .contains("SandboxUnavailable")
    );
    let mut json = serde_json::to_value(recipe(&p.builds[0])).unwrap();
    json["configure"] = serde_json::json!(["./target-probe"]);
    assert!(serde_json::from_value::<Recipe>(json).is_err());
    for target in [
        "x86_64-pc-windows-msvc",
        "aarch64-apple-darwin",
        "x86_64-apple-darwin",
    ] {
        let mut a = f.artifact();
        let r = a.build.as_mut().unwrap();
        r.target = target.into();
        r.family = if target.ends_with("msvc") {
            Family::Msvc
        } else {
            Family::Clang
        };
        prepare(
            &f.root.join("input"),
            &a,
            a.build.as_ref().unwrap(),
            target,
            &mut Snapshot::default(),
        )
        .unwrap();
    }
}
#[test]
fn native_build_invalid_tool_target_dialect_and_inputs_fail_closed() {
    let f = Fixture::new();
    let a = f.artifact();
    for (edit, expected) in [
        (0, "native_target_mismatch"),
        (1, "native_toolchain_family_mismatch"),
        (2, "native_dialect_unsupported"),
        (3, "native_tool_identity_invalid"),
        (4, "native_compiler_absent"),
        (5, "native_tool_digest_mismatch"),
        (6, "native_source_duplicate_or_invalid"),
        (7, "native_path_escape"),
        (8, "native_define_invalid"),
    ] {
        let mut changed = a.clone();
        let r = changed.build.as_mut().unwrap();
        match edit {
            0 => r.target = "aarch64-apple-darwin".into(),
            1 => r.family = Family::Msvc,
            2 => r.dialect = "c89".into(),
            3 => r.compiler.version.clear(),
            4 => r.compiler.path = f.root.join("missing"),
            5 => r.compiler.sha256 = "0".repeat(64),
            6 => r.sources.push(r.adapter.clone()),
            7 => r.adapter = "../escape.c".into(),
            8 => {
                r.defines.insert("bad name".into(), "1".into());
            }
            _ => unreachable!(),
        }
        assert!(
            f.prepare(&changed)
                .unwrap_err()
                .to_string()
                .contains(expected),
            "{edit}"
        );
    }
}
#[test]
fn native_build_recipe_tool_version_flags_and_headers_invalidate_identity() {
    let f = Fixture::new();
    let a = f.artifact();
    let original = f.prepare(&a).unwrap().key;
    for change in 0..5 {
        let mut a = a.clone();
        let r = a.build.as_mut().unwrap();
        match change {
            0 => r.compiler.version.push_str(".1"),
            1 => r.flags.push("-O2".into()),
            2 => {
                r.defines.insert("OTHER".into(), "2".into());
            }
            3 => r.link_flags.push("-pthread".into()),
            4 => {
                fs::write(f.root.join("input/shared.h"), "#define VALUE 43\n").unwrap();
                a.digest = digest_tree(&f.root.join("input")).unwrap();
            }
            _ => unreachable!(),
        }
        assert_ne!(f.prepare(&a).unwrap().key, original);
    }
    fs::write(f.root.join("tool"), "different binary").unwrap();
    let mut changed = a.clone();
    let r = changed.build.as_mut().unwrap();
    for tool in [&mut r.compiler, &mut r.archiver, &mut r.linker] {
        tool.sha256 = digest_file(&tool.path).unwrap();
    }
    assert_ne!(f.prepare(&changed).unwrap().key, original);
}
#[test]
fn native_build_source_change_is_checked_before_subprocess() {
    let f = Fixture::new();
    let a = f.artifact();
    let p = resolve(&f.root, &f.manifest(a), "x86_64-unknown-linux-gnu", true).unwrap();
    fs::write(f.root.join("input/shared.h"), "changed").unwrap();
    assert!(
        p.build(false)
            .unwrap_err()
            .to_string()
            .contains("native_source_changed")
    );
}
#[test]
fn native_build_rejects_double_ownership_and_linker_conflicts() {
    let f = Fixture::new();
    let mut a = f.artifact();
    a.inputs.push(LinkInput::File("adapter.c".into()));
    assert!(
        resolve(&f.root, &f.manifest(a), "x86_64-unknown-linux-gnu", true)
            .unwrap_err()
            .to_string()
            .contains("native_build_ownership")
    );
    let a = f.artifact();
    let first = f.prepare(&a).unwrap();
    let mut other = a.clone();
    other
        .build
        .as_mut()
        .unwrap()
        .link_flags
        .push("-pthread".into());
    assert!(
        validate_linkers(&[first, f.prepare(&other).unwrap()])
            .unwrap_err()
            .to_string()
            .contains("native_linker_conflict")
    );
}
#[test]
fn native_build_shared_header_fanout_hashes_unique_bytes_once() {
    for n in [8, 32, 128] {
        let f = Fixture::new();
        let mut a = f.artifact();
        let r = a.build.as_mut().unwrap();
        for i in 0..n {
            let path = format!("unit{i}.c");
            fs::write(f.root.join("input").join(&path), "#include \"shared.h\"\n").unwrap();
            r.sources.push(path);
            r.headers.push("shared.h".into());
        }
        a.digest = digest_tree(&f.root.join("input")).unwrap();
        let manifest = f.manifest(a);
        let plan = resolve(&f.root, &manifest, "x86_64-unknown-linux-gnu", true).unwrap();
        let expected: u64 = fs::read_dir(f.root.join("input"))
            .unwrap()
            .map(|p| p.unwrap().metadata().unwrap().len())
            .sum();
        assert_eq!(plan.work.bytes, expected);
        assert_eq!(plan.builds[0].sources.len(), n + 1);
        let mut snapshot = Snapshot::default();
        for _ in 0..n {
            snapshot.tool(&recipe(&plan.builds[0]).compiler).unwrap();
        }
        assert_eq!(snapshot.digests.len(), 1);
        assert_eq!(
            snapshot.bytes,
            fs::metadata(f.root.join("tool")).unwrap().len()
        );
        println!(
            "source_units={} unique_source_bytes={} tool_hashes={}",
            n + 1,
            plan.work.bytes,
            snapshot.digests.len()
        );
    }
}

#[test]
fn native_buffer_layout_negotiation_rejects_each_mismatched_field() {
    assert_eq!(c::Layout::CURRENT.validate(), Ok(()));
    let original = c::Layout::CURRENT;
    for field in 0..12 {
        let mut changed = original;
        let word = match field {
            0 => &mut changed.revision,
            1 => &mut changed.little_endian,
            2 => &mut changed.pointer_bits,
            3 => &mut changed.buffer_size,
            4 => &mut changed.buffer_align,
            5 => &mut changed.length_offset,
            6 => &mut changed.release_offset,
            7 => &mut changed.ownership_offset,
            8 => &mut changed.value_size,
            9 => &mut changed.value_align,
            10 => &mut changed.slice_size,
            _ => &mut changed.slice_align,
        };
        *word ^= 1;
        assert_eq!(changed.validate(), Err("native_abi_mismatch"));
    }
}
#[test]
fn native_buffer_success_error_and_cancel_release_on_owner_exactly_once() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    struct Allocation {
        bytes: Vec<u8>,
        releases: Arc<AtomicUsize>,
    }
    unsafe extern "C" fn release(context: *mut std::ffi::c_void) {
        // SAFETY: the test transfers a fresh Box into each owned response.
        let allocation = unsafe { Box::from_raw(context.cast::<Allocation>()) };
        allocation.releases.fetch_add(1, Ordering::SeqCst);
    }
    let releases = Arc::new(AtomicUsize::new(0));
    for case in 0..10 {
        let allocation = Box::new(Allocation {
            bytes: b"abc".to_vec(),
            releases: releases.clone(),
        });
        let mut buffer = c::Buffer {
            data: allocation.bytes.as_ptr(),
            len: 3,
            capacity: 3,
            context: Box::into_raw(allocation).cast(),
            release: Some(release),
            ownership: c::OWNED,
            encoding: c::UTF8,
        };
        match case {
            1 => buffer.len = 4,
            2 => buffer.capacity = u64::MAX,
            3 => buffer.data = std::ptr::null(),
            4 => buffer.ownership = 99,
            5 => buffer.encoding = 99,
            6 => {
                // SAFETY: this allocation is exclusively owned here.
                unsafe {
                    (&mut (*buffer.context.cast::<Allocation>()).bytes)[0] = 255;
                }
            }
            8 => buffer.encoding = c::BYTES,
            _ => {}
        }
        // SAFETY: test retains valid data and a matching release hook, even for malformed metadata.
        let owned = unsafe { ownership::OwnedBuffer::new(buffer) };
        if case == 7 {
            drop(owned);
        }
        // cancelled/error response before conversion
        else if case == 8 {
            assert_eq!(owned.copy_bytes(3).unwrap(), b"abc");
        } else if case == 0 {
            assert_eq!(owned.copy_utf8(3).unwrap(), "abc");
        } else {
            assert!(owned.copy_utf8(if case == 9 { 2 } else { 3 }).is_err());
        }
        assert_eq!(releases.load(Ordering::SeqCst), case + 1);
    }
}
#[test]
fn native_buffer_borrowed_empty_null_is_valid_and_missing_owner_is_rejected() {
    for ownership in [c::BORROWED, c::OWNED] {
        let buffer = c::Buffer {
            data: std::ptr::null(),
            len: 0,
            capacity: 0,
            context: std::ptr::null_mut(),
            release: None,
            ownership,
            encoding: c::UTF8,
        };
        // SAFETY: no bytes and no release hook.
        let result = unsafe { ownership::OwnedBuffer::new(buffer) }.copy_utf8(0);
        if ownership == c::BORROWED {
            assert_eq!(result.unwrap(), "");
        } else {
            assert!(result.is_err());
        }
    }
}

#[test]
fn native_build_snapshot_is_immutable_and_copies_overlapping_inputs_once() {
    let f = Fixture::new();
    let _a = f.artifact();
    let input = f.root.join("input");
    let output = f.root.join("snapshot");
    fs::create_dir(input.join("nested")).unwrap();
    fs::write(input.join("nested/extra.h"), "shared").unwrap();
    let mut seen = HashSet::new();
    copy_inputs(&f.root, &input.join("nested"), &output, &mut seen).unwrap();
    copy_inputs(&f.root, &input, &output, &mut seen).unwrap();
    assert_eq!(seen.len(), 5); // two directories, three unique files
    let count = seen.len();
    copy_inputs(&f.root, &input, &output, &mut seen).unwrap();
    assert_eq!(seen.len(), count);
    fs::write(input.join("shared.h"), "changed").unwrap();
    assert_eq!(
        fs::read_to_string(output.join("input/shared.h")).unwrap(),
        "#define VALUE 42\n"
    );
}

#[test]
fn native_build_rejects_hidden_input_flags_and_requires_explicit_hermeticity() {
    let f = Fixture::new();
    let mut a = f.artifact();
    a.build.as_mut().unwrap().flags.push("@hidden.rsp".into());
    assert!(
        f.prepare(&a)
            .unwrap_err()
            .to_string()
            .contains("native_flag_unsupported")
    );
    let mut manifest = f.manifest(f.artifact());
    manifest.reproducible = true;
    assert!(
        resolve(&f.root, &manifest, "x86_64-unknown-linux-gnu", true)
            .unwrap_err()
            .to_string()
            .contains("native_non_hermetic")
    );
}
#[cfg(unix)]
#[test]
fn native_build_reports_compiler_failure_without_running_an_output() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    let mut a = f.artifact();
    let r = a.build.as_mut().unwrap();
    fs::write(
        &r.compiler.path,
        "#!/bin/sh\nprintf 'deliberate compiler rejection' >&2\nexit 2\n",
    )
    .unwrap();
    fs::set_permissions(&r.compiler.path, fs::Permissions::from_mode(0o700)).unwrap();
    for tool in [&mut r.compiler, &mut r.archiver, &mut r.linker] {
        tool.sha256 = digest_file(&tool.path).unwrap();
    }
    let plan = resolve(&f.root, &f.manifest(a), "x86_64-unknown-linux-gnu", true).unwrap();
    let error = plan.build(false).unwrap_err().to_string();
    assert!(
        error.contains("native_build_failed") && error.contains("deliberate compiler rejection"),
        "{error}"
    );
}
