use super::*;
use crate::package::{PackageIdentity, PackageSourceIdentity};

fn identity(module: String, source: PackageSourceIdentity) -> SymbolIdentity {
    SymbolIdentity {
        package: PackageIdentity {
            name: "sample".into(),
            version: "1".into(),
            source,
            revision: None,
        },
        module,
        symbol: "selected".into(),
    }
}
// Oracle preserves the original direct identity presentation policy.
fn original(mut identity: SymbolIdentity, workspace: &str, absolute: bool) -> SymbolIdentity {
    fn string(path: &mut String, workspace: &str) {
        if let Ok(relative) = Path::new(path).strip_prefix(workspace) {
            let relative = relative.to_string_lossy().replace('\\', "/");
            *path = if relative.is_empty() {
                ".".into()
            } else {
                relative
            };
        }
    }
    if !absolute {
        string(&mut identity.module, workspace);
        match &mut identity.package.source {
            PackageSourceIdentity::Path { path } => {
                if let Ok(relative) = path.strip_prefix(workspace) {
                    let relative = relative.to_string_lossy().replace('\\', "/");
                    *path = if relative.is_empty() {
                        PathBuf::from(".")
                    } else {
                        PathBuf::from(relative)
                    };
                }
            }
            PackageSourceIdentity::GitSubdirectory { path, .. } => string(path, workspace),
            PackageSourceIdentity::Git { .. } => {}
        }
    }
    identity
}
#[test]
fn identity_path_projection_preserves_native_absolute_and_package_spelling() {
    let root = std::fs::canonicalize(std::env::temp_dir()).unwrap();
    let workspace = root.to_str().unwrap();
    let outside = root.parent().unwrap().join("outside-identity");
    let modules = [
        workspace.to_owned(),
        root.join("module.wi").to_string_lossy().into_owned(),
        root.join("literal\\module.wi")
            .to_string_lossy()
            .into_owned(),
        outside.to_string_lossy().into_owned(),
        "logical::module".into(),
    ];
    let sources = vec![
        PackageSourceIdentity::Path { path: root.clone() },
        PackageSourceIdentity::Path {
            path: root.join("dependency"),
        },
        PackageSourceIdentity::Path { path: outside },
        PackageSourceIdentity::GitSubdirectory {
            url: "https://example.invalid/library".into(),
            path: root.join("git-subdir").to_string_lossy().into_owned(),
        },
        PackageSourceIdentity::GitSubdirectory {
            url: "https://example.invalid/library".into(),
            path: "relative/subdir".into(),
        },
        PackageSourceIdentity::Git {
            url: "https://example.invalid/library".into(),
        },
    ];
    #[cfg(unix)]
    let sources = {
        use std::os::unix::ffi::OsStringExt;
        let mut sources = sources;
        sources.push(PackageSourceIdentity::Path {
            path: root.join(std::ffi::OsString::from_vec(b"non-utf8-\xff".to_vec())),
        });
        sources
    };
    for absolute in [false, true] {
        let mut paths = IdentityPaths::default();
        IDENTITY_PATH_PROJECTIONS.set(0);
        for _ in 0..3 {
            for module in &modules {
                for source in &sources {
                    let mut actual = identity(module.clone(), source.clone());
                    let expected = original(actual.clone(), workspace, absolute);
                    project_symbol_identity(&mut actual, absolute, |path| {
                        paths.project(workspace, path)
                    });
                    assert_eq!(actual, expected);
                }
            }
        }
        assert_eq!(IDENTITY_PATH_PROJECTIONS.get(), paths.relative.len());
        if absolute {
            assert!(paths.relative.is_empty());
        } else {
            assert!(paths.relative.len() <= modules.len() + sources.len());
        }
    }
}
#[test]
fn identity_path_projection_work_scales_with_distinct_paths() {
    let root = std::fs::canonicalize(std::env::temp_dir()).unwrap();
    let workspace = root.to_str().unwrap();
    for unique in [1, 8, 32] {
        for repeats in [1, 8, 32] {
            let mut paths = IdentityPaths::default();
            IDENTITY_PATH_PROJECTIONS.set(0);
            for repetition in 0..repeats {
                for module in 0..unique {
                    let mut actual = identity(
                        root.join(format!("module-{module}.wi"))
                            .to_string_lossy()
                            .into_owned(),
                        PackageSourceIdentity::Path { path: root.clone() },
                    );
                    actual.symbol = format!("symbol-{repetition}");
                    let expected = original(actual.clone(), workspace, false);
                    project_symbol_identity(&mut actual, false, |path| {
                        paths.project(workspace, path)
                    });
                    assert_eq!(
                        serde_json::to_vec(&actual).unwrap(),
                        serde_json::to_vec(&expected).unwrap()
                    );
                }
            }
            assert_eq!(IDENTITY_PATH_PROJECTIONS.get(), unique + 1);
            assert_eq!(paths.relative.len(), unique + 1);
        }
    }
}
