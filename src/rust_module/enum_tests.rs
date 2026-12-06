use super::*;

fn interface(source: &str) -> Program {
    let (program, errors) = parse(Path::new("src/native.rs"), source, FileId(7));
    assert!(errors.is_empty(), "{source}: {errors:?}");
    program
}
fn symbols(program: &Program) -> Vec<RustBridgeSymbol> {
    program
        .items
        .iter()
        .filter_map(|i| match i {
            Item::Function(f) => f.rust_bridge.as_deref().cloned(),
            _ => None,
        })
        .collect()
}
macro_rules! reject {
    ($name:ident, $source:expr, $needle:expr) => {
        #[test]
        fn $name() {
            let source = concat!("// Rust location\n", $source);
            let (_, errors) = parse(Path::new("native.rs"), source, FileId(7));
            assert_eq!(errors.len(), 1, "{errors:?}");
            let span = errors[0].labels[0].span;
            assert_eq!(span.file_id, FileId(7));
            assert!(source[span.start..span.end].contains($needle), "{errors:?}");
        }
    };
}
reject!(enum_generic, "pub enum Bad<T> { Item(T) }", "T");
reject!(enum_lifetime, "pub enum Bad<'a> { Item(&'a str) }", "'a");
reject!(
    enum_const_generic,
    "pub enum Bad<const N: usize> { Item }",
    "N"
);
reject!(enum_discriminant, "pub enum Bad { Item = 42 }", "42");
reject!(enum_repr, "#[repr(u8)] pub enum Bad { Item }", "repr");
reject!(enum_usize, "pub enum Bad { Item(usize) }", "usize");
reject!(
    enum_reference,
    "pub enum Bad { Item(&'static str) }",
    "&'static str"
);
reject!(
    enum_tuple_payload,
    "pub enum Bad { Item((i64, i64)) }",
    "i64"
);
#[test]
fn enum_unit_payload_interfaces() {
    let syms = symbols(&interface(
        "pub enum E { A(()), B { value: () }, C } pub fn echo(v:E)->E { v }",
    ));
    assert_eq!(
        syms[0].enums[0].variants,
        vec![
            ("A".into(), vec![]),
            ("B".into(), vec![]),
            ("C".into(), vec![]),
        ]
    );
    assert!(matches!(syms[0].output_type, Scalar::Enum(_, true)));
}
reject!(
    enum_array_payload,
    "pub enum Bad { Item(Vec<Option<i64>>) }",
    "Vec"
);
reject!(
    enum_conditional_variant,
    "pub enum Bad { #[cfg(unix)] Item }",
    "cfg"
);
reject!(
    enum_conditional_field,
    "pub enum Bad { Item(#[cfg(unix)] i64) }",
    "cfg"
);
reject!(
    enum_duplicate_variant,
    "pub enum Bad { Item, Item }",
    "Item"
);
reject!(
    enum_duplicate_field,
    "pub enum Bad { Item { value: i64, value: i64 } }",
    "value"
);
reject!(enum_recursive, "pub enum Bad { Item(Option<Bad>) }", "Bad");
reject!(
    enum_record_cycle,
    "pub struct Bad { pub item: Tag } pub enum Tag { Item(Bad) }",
    "Bad"
);
reject!(
    enum_private_payload,
    "enum Private { Item } pub enum Bad { Item(Private) }",
    "Private"
);
reject!(
    enum_owned_handle_input,
    "pub struct Handle { value: i64 } pub fn read(v: &Handle) {} pub enum Bad { Item(Handle) } pub fn input(v: Bad) {}",
    "Bad"
);

#[test]
fn enum_unit_payload_and_named_interfaces() {
    let program = interface(
        "pub enum Failure { Empty, Code(i32), Detail { text: String, count: u64 } } pub fn echo(v: Failure) -> Failure { v }",
    );
    let Item::Enum(e) = &program.items[0] else {
        panic!("enum")
    };
    assert_eq!(
        e.variants
            .iter()
            .map(|v| v.payload.len())
            .collect::<Vec<_>>(),
        [0, 1, 2]
    );
    let syms = symbols(&program);
    assert!(matches!(syms[0].output_type, Scalar::Enum(_, false)));
    assert_eq!(syms[0].enums.len(), 1);
    assert!(
        syms[0]
            .native
            .as_ref()
            .unwrap()
            .adapter
            .contains("r#Detail { r#text: f0,r#count: f1 }")
    );
}

#[test]
fn enum_fieldless_pair_and_niche_representations() {
    let unit = Scalar::Enum("Unit".into(), true);
    let payload = Scalar::Enum("Payload".into(), false);
    assert!(!unit.reference());
    assert!(payload.reference());
    assert!(!Scalar::Option(Box::new(unit.clone())).pair());
    assert!(!Scalar::Result(Box::new(unit), Box::new(Scalar::I64)).pair());
    assert!(!Scalar::Option(Box::new(payload)).pair());
}

#[test]
fn enum_nested_definition_closure_is_shared() {
    let program = interface(
        "pub struct Leaf { pub text: String } pub enum Inner { Data(Leaf) } pub enum Outer { Data(Inner), Empty } pub fn a(v: Outer) -> Outer {v} pub fn b(v: Outer) -> Outer {v}",
    );
    let syms = symbols(&program);
    assert_eq!(syms[0].records.len(), 1);
    assert_eq!(syms[0].enums.len(), 2);
    assert!(std::sync::Arc::ptr_eq(&syms[0].enums, &syms[1].enums));
    assert!(syms[0].records.shares_storage(&syms[1].records));
}

#[test]
fn enum_generation_scales_additively_for_variants_and_calls() {
    for variants in [1, 8, 64, 128] {
        for calls in [1, 8, 32] {
            let mut source = String::from("pub enum Error {");
            for i in 0..variants {
                write!(source, "V{i:03}(String),").unwrap();
            }
            source.push_str("}\n");
            for i in 0..calls {
                writeln!(source, "pub fn f{i:03}(v: Error) -> Error {{v}}").unwrap();
            }
            let syms = symbols(&interface(&source));
            let wrappers = crate::rust_bridge_ir::wrappers(&syms, Path::new("abi.rs"), 2);
            let adapters = syms
                .iter()
                .map(|s| s.native.as_ref().unwrap().adapter.as_str())
                .collect::<String>();
            // Each variant appears once in the declaration and five shared conversion occurrences.
            assert_eq!(wrappers.matches("r#V000").count(), 6);
            assert_eq!(adapters.matches("fn from_native_").count(), 1);
            assert_eq!(adapters.matches("fn to_native_").count(), 1);
            assert!(!wrappers.contains("variants.iter()"));
            eprintln!(
                "variants={variants} calls={calls} wrapper_bytes={} adapter_bytes={}",
                wrappers.len(),
                adapters.len()
            );
            assert!(wrappers.len() < 60000 + variants * 2200 + calls * 3500);
            assert!(adapters.len() < variants * 1200 + calls * 800 + 4000);
        }
    }
}

#[test]
fn enum_opaque_output_debug_descriptor_is_tag_indexed() {
    let syms = symbols(&interface(
        "pub struct Handle { value:i64 } pub fn read(v:&Handle){} pub enum Error { Empty, Handle(Box<Handle>) } pub fn make()->Error { todo!() }",
    ));
    let shape = syms
        .iter()
        .find(|s| s.willow_function == "make")
        .unwrap()
        .handle_debug_descriptor()
        .unwrap();
    assert_eq!(shape[shape[0] as usize], willow_abi::handle_debug::ENUM);
}

#[test]
fn enum_signature_fingerprint_covers_variant_shape_and_order() {
    let mut names = HashSet::new();
    for variants in ["A, B", "B, A", "A, B, C", "A", "A(i64), B"] {
        let syms = symbols(&interface(&format!(
            "pub enum Choice {{ {variants} }} pub fn echo(v:Choice)->Choice {{v}}"
        )));
        assert!(names.insert(syms[0].bind("same-source").abi_symbol));
    }
}

#[test]
fn enum_stale_adapters_reject_added_removed_variants_and_accept_reordering() {
    let original = "pub enum Choice { A, B(i64) } pub fn echo(v:Choice)->Choice {v}";
    let syms = symbols(&interface(original));
    let native = syms[0].native.as_ref().unwrap();
    let abi = Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/willow_abi/src/ffi.rs");
    let wrappers = crate::rust_bridge_ir::wrappers(
        &syms,
        &abi,
        willow_abi::ffi::WILLOW_RUST_BRIDGE_ABI_REVISION,
    );
    let temp = std::env::temp_dir().join(format!("willow-enum-stale-{}", std::process::id()));
    std::fs::create_dir_all(&temp).unwrap();
    for (variants, success, diagnostic) in [
        ("A, B(i64)", true, ""),
        ("B(i64), A", true, ""),
        ("A, B(i64), C", false, "non-exhaustive"),
        ("A", false, "no variant"),
    ] {
        let source = format!(
            "mod {} {{ pub enum Choice {{ {variants} }} pub fn echo(v:Choice)->Choice {{v}} }}\nmod bridge {{ {} }}\n{wrappers}",
            native.module, native.adapter
        );
        let file = temp.join("stale.rs");
        std::fs::write(&file, source).unwrap();
        let output = std::process::Command::new("rustc")
            .args(["--edition=2024", "--crate-type=lib", "--emit=metadata"])
            .arg(&file)
            .arg("-o")
            .arg(temp.join("stale.rmeta"))
            .output()
            .unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.success(), success, "{variants}: {error}");
        assert!(success || error.contains(diagnostic), "{error}");
    }
    std::fs::remove_dir_all(temp).unwrap();
}

#[test]
fn enum_record_variant_descriptors_are_shared_without_per_call_scans() {
    for variants in [1, 8, 64] {
        let mut source = String::new();
        for i in 0..variants {
            writeln!(source, "pub struct R{i:03} {{ pub value: i64 }}").unwrap();
        }
        source.push_str("pub enum E {");
        for i in 0..variants {
            write!(source, "V{i:03}(R{i:03}),").unwrap();
        }
        source.push_str("}\n");
        for i in 0..8 {
            writeln!(source, "pub fn f{i}(v:E)->E{{v}}").unwrap();
        }
        let syms = symbols(&interface(&source));
        for s in &syms {
            assert_eq!(s.native_records.len(), variants);
            assert!(s.native_records.shares_storage(&syms[0].native_records));
        }
        let wrappers = crate::rust_bridge_ir::wrappers(&syms, Path::new("abi.rs"), 2);
        assert_eq!(
            wrappers
                .matches("frame.native_descriptors = records;")
                .count(),
            8
        );
        assert_eq!(wrappers.matches("frame.descriptors.insert(").count(), 0);
        assert_eq!(
            wrappers.matches("frame.native_descriptor(").count(),
            variants
        );
        eprintln!(
            "record_variants={variants} table_assignments=8 descriptor_load_sites={variants}"
        );
    }
}

#[test]
fn enum_layout_analysis_is_linear_with_the_only_payload_last() {
    for variants in [1, 8, 64, 128] {
        let mut source = String::from("pub enum E {");
        for i in 1..variants {
            write!(source, "V{i},").unwrap();
        }
        source.push_str("Last(String) } pub fn echo(v:E)->E {v}");
        let syms = symbols(&interface(&source));
        crate::rust_bridge_ir::ENUM_LAYOUT_VISITS.set(0);
        crate::rust_bridge_ir::wrappers(&syms, Path::new("abi.rs"), 2);
        let visits = crate::rust_bridge_ir::ENUM_LAYOUT_VISITS.get();
        assert_eq!(visits, 3 * variants);
        eprintln!("variants={variants} layout_visits={visits}");
    }
}

#[test]
fn enum_serialized_metadata_scales_with_disjoint_groups_and_shared_calls() {
    for groups in [8, 16, 32] {
        for calls in [1, 8] {
            let mut source = String::new();
            for i in 0..groups {
                writeln!(
                    source,
                    "pub struct R{i} {{ pub value: i64 }} pub enum E{i} {{ V(R{i}) }}"
                )
                .unwrap();
                for j in 0..calls {
                    writeln!(source, "pub fn f{i}_{j}(v:E{i})->E{i} {{v}}").unwrap();
                }
            }
            let syms = symbols(&interface(&source));
            let encoded = crate::rust_bridge_ir::metadata::encode(&syms).unwrap();
            let metadata: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
            let tables = metadata["record_tables"].as_array().unwrap();
            let entries: usize = tables.iter().map(|t| t.as_array().unwrap().len()).sum();
            // One module table plus each disjoint function closure, never F * R.
            assert_eq!(entries, 2 * groups);
            assert_eq!(metadata["enum_tables"].as_array().unwrap().len(), groups);
            let functions = metadata["functions"].as_array().unwrap();
            assert_eq!(functions.len(), groups * calls);
            let module_table = functions[0]["native_records"].as_u64().unwrap();
            for (original, function) in syms.iter().zip(functions) {
                assert_eq!(function["native_records"].as_u64(), Some(module_table));
                let mut restored = function["symbol"].clone();
                for (field, table) in [
                    ("records", "record_tables"),
                    ("native_records", "record_tables"),
                    ("enums", "enum_tables"),
                ] {
                    restored[field] =
                        metadata[table][function[field].as_u64().unwrap() as usize].clone();
                }
                assert_eq!(restored, serde_json::to_value(original).unwrap());
            }
            // A fresh parse has new Arc addresses but must yield identical cache bytes.
            assert_eq!(
                encoded,
                crate::rust_bridge_ir::metadata::encode(&symbols(&interface(&source))).unwrap()
            );
            let changed = source.replacen("value: i64", "value: i32", 1);
            assert_ne!(
                encoded,
                crate::rust_bridge_ir::metadata::encode(&symbols(&interface(&changed))).unwrap()
            );
            eprintln!(
                "groups={groups} calls={calls} serialized_records={entries} functions={} bytes={}",
                functions.len(),
                encoded.len()
            );
        }
    }
}
