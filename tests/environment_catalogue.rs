#![allow(
    clippy::unwrap_used,
    reason = "Integration test helpers intentionally fail on invalid fixtures"
)]

//! Guard the production configuration boundary across all cfg targets.
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use syn::visit::Visit;

fn test_only(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("test")
            || (attr.path().is_ident("cfg")
                && attr
                    .parse_args::<syn::Path>()
                    .is_ok_and(|p| p.is_ident("test")))
    })
}

struct Sources {
    file: PathBuf,
    module_dir: PathBuf,
    seen: BTreeSet<PathBuf>,
    violations: Vec<String>,
}

impl Sources {
    fn read(&mut self, path: PathBuf, module_dir: PathBuf) {
        if !self.seen.insert(path.clone()) {
            return;
        }
        let source =
            std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let parsed = syn::parse_file(&source).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let previous_file = std::mem::replace(&mut self.file, path);
        let previous_dir = std::mem::replace(&mut self.module_dir, module_dir);
        self.visit_file(&parsed);
        self.file = previous_file;
        self.module_dir = previous_dir;
    }
}

impl<'ast> Visit<'ast> for Sources {
    fn visit_item_mod(&mut self, module: &'ast syn::ItemMod) {
        if test_only(&module.attrs) {
            return;
        }
        if let Some((_, items)) = &module.content {
            let previous = self.module_dir.clone();
            self.module_dir.push(module.ident.to_string());
            for item in items {
                self.visit_item(item);
            }
            self.module_dir = previous;
        } else {
            let explicit = module.attrs.iter().find_map(|attr| {
                if !attr.path().is_ident("path") {
                    return None;
                }
                let syn::Meta::NameValue(meta) = &attr.meta else {
                    return None;
                };
                let syn::Expr::Lit(value) = &meta.value else {
                    return None;
                };
                let syn::Lit::Str(path) = &value.lit else {
                    return None;
                };
                Some(self.file.parent().unwrap().join(path.value()))
            });
            let stem = self.module_dir.join(module.ident.to_string());
            let file = explicit.unwrap_or_else(|| {
                let flat = stem.with_extension("rs");
                if flat.exists() {
                    flat
                } else {
                    stem.join("mod.rs")
                }
            });
            let dir = if file.file_name().unwrap() == "mod.rs" {
                file.parent().unwrap().to_owned()
            } else {
                file.with_extension("")
            };
            self.read(file, dir);
        }
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        if !test_only(&item.attrs) {
            syn::visit::visit_item_fn(self, item);
        }
    }

    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let syn::Expr::Path(function) = &*call.func {
            let names: Vec<_> = function
                .path
                .segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect();
            if matches!(names.last().map(String::as_str), Some("var" | "var_os")) {
                let allowed_reader = self.file.ends_with("crates/willow_abi/src/environment.rs");
                let application_api = self.file.ends_with("crates/willow_runtime/src/args.rs");
                let configuration = match call.args.first() {
                    Some(syn::Expr::Lit(value)) => match &value.lit {
                        syn::Lit::Str(name) => name.value().starts_with("WILLOW_"),
                        _ => true,
                    },
                    _ => true,
                };
                if configuration && !allowed_reader && !application_api {
                    self.violations.push(format!(
                        "{}: direct configuration read",
                        self.file.display()
                    ));
                }
            }
        }
        syn::visit::visit_expr_call(self, call);
    }
}

#[test]
fn production_configuration_reads_use_the_catalogue() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut sources = Sources {
        file: PathBuf::new(),
        module_dir: PathBuf::new(),
        seen: BTreeSet::new(),
        violations: Vec::new(),
    };
    for entry in [
        "src/lib.rs",
        "src/willow.rs",
        "crates/willow_runtime/src/lib.rs",
        "crates/willow_abi/src/lib.rs",
        "build.rs",
        "crates/willow_runtime/examples/gc_acceptance.rs",
        "crates/willow_runtime/examples/preemption_gate.rs",
    ] {
        let file = root.join(entry);
        sources.read(file.clone(), file.parent().unwrap().to_owned());
    }
    assert!(
        sources.seen.len() > 100,
        "must inspect the production module trees"
    );
    assert!(
        sources.violations.is_empty(),
        "{}",
        sources.violations.join("\n")
    );
}
