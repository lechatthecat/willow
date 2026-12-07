#![allow(
    clippy::unwrap_used,
    reason = "Tests fail directly on invalid fixtures"
)]
use super::*;

#[test]
fn sandbox_policy_rejects_unsupported_relaxations_and_bad_limits() {
    let default = Policy::default();
    default.validate().unwrap();
    let mut policy = default.clone();
    policy.version = 2;
    assert!(policy.validate().is_err());
    policy = default.clone();
    policy.network = "allow".into();
    assert!(
        policy
            .validate()
            .unwrap_err()
            .to_string()
            .contains("SandboxNetworkDenied")
    );
    for key in [
        "HOME",
        "PATH",
        "RUSTC_WRAPPER",
        "SSH_AUTH_SOCK",
        "AWS_SECRET_ACCESS_KEY",
        "CARGO_HOME",
        "LD_PRELOAD",
    ] {
        policy = default.clone();
        policy.environment.insert(key.into(), "value".into());
        assert!(policy.validate().is_err(), "{key}");
    }
    policy = default.clone();
    policy.executables.push("source".into());
    assert!(policy.validate().is_err());
    policy = default.clone();
    policy.seconds = 0;
    assert!(policy.validate().is_err());
    policy = default.clone();
    policy.processes = 0;
    assert!(policy.validate().is_err());
    policy = default.clone();
    policy.memory_bytes = 0;
    assert!(policy.validate().is_err());
    policy = default.clone();
    policy.work_bytes = u64::MAX;
    assert!(policy.validate().is_err());
    policy = default.clone();
    policy.output_bytes = u64::MAX;
    assert!(policy.validate().is_err());
    let mut value = serde_json::to_value(&default).unwrap();
    value["trusted_fallback"] = true.into();
    assert!(serde_json::from_value::<Policy>(value).is_err());
}

#[test]
fn sandbox_policy_identity_separates_all_resource_and_input_dimensions() {
    let original = Policy::default();
    let identity = original.identity().unwrap();
    for change in 0..8 {
        let mut p = original.clone();
        match change {
            0 => p.memory_bytes += 1,
            1 => p.work_bytes += 1,
            2 => p.output_bytes += 1,
            3 => p.seconds += 1,
            4 => p.processes += 1,
            5 => p.read_roots.push("/source".into()),
            6 => {
                p.environment.insert("LANG".into(), "C".into());
            }
            _ => p.version += 1,
        }
        assert_ne!(identity, p.identity().unwrap());
    }
    assert_ne!(identity, hash(b"trusted"));
}

#[test]
fn sandbox_diagnostics_remove_terminal_controls_and_bound_content() {
    assert_eq!(safe_text("a\x1b\x07\0b\n\t"), "ab\n\t");
    assert_eq!(safe_text(&"x".repeat(100000)).len(), 65536);
}

#[cfg(target_os = "linux")]
#[test]
fn sandbox_staging_is_private_and_removed_on_failure() {
    use std::os::unix::fs::PermissionsExt;
    let stage = Stage::create(&std::env::temp_dir()).unwrap();
    let path = stage.path.clone();
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o700
    );
    fs::write(path.join("partial"), "unpublished").unwrap();
    drop(stage);
    assert!(!path.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn sandbox_output_creation_never_follows_existing_links() {
    let stage = Stage::create(&std::env::temp_dir()).unwrap();
    let path = stage.path.join("output");
    std::os::unix::fs::symlink("/etc/passwd", &path).unwrap();
    assert!(new_output(&path).is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn sandbox_linker_controls_are_rejected() {
    let mut messages = CargoMessages {
        native_static_libs: Some("-lc\n-lsecret".into()),
        ..Default::default()
    };
    assert!(sanitize_messages(&mut messages).is_err());
    messages.native_static_libs = Some("-lgcc_s -lutil -lrt -lpthread -lm -ldl -lc".into());
    sanitize_messages(&mut messages).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn sandbox_recovers_abandoned_stages_but_preserves_active_leases() {
    let parent = Stage::create(&std::env::temp_dir()).unwrap();
    let active = Stage::create(&parent.path).unwrap();
    let orphan_path = parent.path.join(".willow-sandbox-stage-abandoned");
    fs::create_dir(&orphan_path).unwrap();
    fs::write(orphan_path.join(".owner"), b"willow-sandbox-stage-v1").unwrap();
    let retained = parent.path.join(".willow-sandbox-stage-publication");
    fs::create_dir(&retained).unwrap();
    fs::write(retained.join(".owner"), b"willow-sandbox-publication-v1").unwrap();
    fs::write(retained.join("previous-0"), b"recovery evidence").unwrap();
    let next = Stage::create(&parent.path).unwrap();
    assert_eq!(
        fs::read(retained.join("previous-0")).unwrap(),
        b"recovery evidence"
    );
    assert!(!orphan_path.exists());
    assert!(active.path.exists());
    drop(next);
}

#[cfg(target_os = "linux")]
#[test]
fn sandbox_mount_plan_scales_linearly_and_deduplicates_shared_sources() {
    let stage = Stage::create(&std::env::temp_dir()).unwrap();
    let project: ProjectManifest =
        toml::from_str("[project]\nname='mounts'\nversion='0.1.0'\n").unwrap();
    let mut request = Request {
        root: stage.path.clone(),
        options: BridgeOptions::new(BuildMode::Debug).unwrap(),
        action: "metadata".into(),
        policy: Policy::default(),
        toolchain_root: "/usr".into(),
        link: None,
    };
    for count in [16, 64, 256] {
        request.policy.read_roots.clear();
        for index in 0..count {
            let root = stage.path.join(format!("source-{index:04}"));
            fs::create_dir_all(&root).unwrap();
            request.policy.read_roots.push(root);
        }
        request.policy.validate().unwrap();
        let planned = linux::source_roots(&request, &project).unwrap();
        assert_eq!(planned.len(), count + 1);
        let bytes = serde_json::to_vec(&request.policy.read_roots).unwrap();
        let one = serde_json::to_vec(&request.policy.read_roots[0])
            .unwrap()
            .len();
        assert_eq!(bytes.len(), 1 + count * (one + 1));
        eprintln!(
            "sandbox mounts={} policy_path_bytes={}",
            planned.len(),
            bytes.len()
        );
        request.policy.read_roots.fill(stage.path.clone());
        assert_eq!(linux::source_roots(&request, &project).unwrap().len(), 1);
    }
}

#[test]
fn sandbox_transport_preserves_shared_definition_tables_at_scale() {
    use crate::rust_bridge_ir::{Record, RecordDefinitions, RustBridgeSymbol, Scalar};
    for count in [16, 64, 256] {
        let records: RecordDefinitions = (0..count)
            .map(|i| Record {
                name: format!("Record{i}"),
                fields: vec![("value".into(), Scalar::I64)],
            })
            .collect::<Vec<_>>()
            .into();
        let mut options = BridgeOptions::new(BuildMode::Debug).unwrap();
        for i in 0..count {
            let mut symbol = RustBridgeSymbol::new(format!("function{i}"), vec![], Scalar::Void);
            symbol.records = records.clone();
            options.symbols.push(symbol);
        }
        let encoded = serde_json::to_value(&options).unwrap();
        assert_eq!(
            encoded["symbols"]["record_tables"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            encoded["symbols"]["record_tables"][0]
                .as_array()
                .unwrap()
                .len(),
            count
        );
        assert_eq!(
            encoded["symbols"]["functions"].as_array().unwrap().len(),
            count
        );
        let decoded: BridgeOptions = serde_json::from_value(encoded.clone()).unwrap();
        assert_eq!(decoded.symbols.len(), count);
        assert!(
            decoded
                .symbols
                .iter()
                .all(|s| s.records.shares_storage(&decoded.symbols[0].records))
        );
        eprintln!(
            "sandbox transport functions={count} shared_records={count} tables=1 bytes={}",
            serde_json::to_vec(&options).unwrap().len()
        );
        let mut invalid = encoded;
        invalid["symbols"]["functions"][0]["records"] = (count + 1).into();
        assert!(serde_json::from_value::<BridgeOptions>(invalid).is_err());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn sandbox_link_inputs_canonicalize_shared_paths_once_at_scale() {
    let stage = Stage::create(&std::env::temp_dir()).unwrap();
    let object = stage.path.join("main.o");
    let runtime = stage.path.join("runtime.a");
    fs::write(&object, b"fixture").unwrap();
    fs::write(&runtime, b"fixture").unwrap();
    for count in [16, 64, 256] {
        let mut args = Vec::new();
        for index in 0..count {
            let file = stage.path.join(format!("library-{index}.a"));
            fs::write(&file, b"fixture").unwrap();
            let file = file.to_str().unwrap().to_owned();
            args.extend([file.clone(), file, format!("-L{}", stage.path.display())]);
        }
        let plan = link_inputs(&object, &runtime, None, &args).unwrap();
        assert_eq!(plan.canonicalizations, count + 3);
        assert_eq!(plan.inputs.len(), count + 3);
        assert_eq!(plan.replacements.len(), count + 3);
        for argument in &args {
            assert!(
                plan.replacements
                    .contains_key(std::ffi::OsStr::new(argument))
            );
        }
        eprintln!(
            "sandbox native_args={} canonicalizations={} mounts={}",
            args.len(),
            plan.canonicalizations,
            plan.inputs.len()
        );
    }
}
