use super::*;

#[test]
fn owned_handle_detection_visits_each_type_node_at_most_once() {
    for depth in [1, 16, 64] {
        for branching in [false, true] {
            let mut ty = NativeType::Value(Scalar::I64);
            for _ in 0..depth {
                ty = if branching {
                    NativeType::Result(Box::new(ty), Box::new(NativeType::Value(Scalar::Bool)))
                } else {
                    NativeType::Option(Box::new(ty))
                };
            }
            OWNED_HANDLE_VISITS.set(0);
            assert!(!ty.contains_owned_handle());
            assert_eq!(
                OWNED_HANDLE_VISITS.get(),
                1 + depth * if branching { 2 } else { 1 }
            );
            let ty = NativeType::Result(
                Box::new(ty),
                Box::new(NativeType::OwnedOpaque("Handle".into())),
            );
            OWNED_HANDLE_VISITS.set(0);
            assert!(ty.contains_owned_handle());
            assert_eq!(OWNED_HANDLE_VISITS.get(), 2);
        }
    }
}

#[test]
fn owned_handle_record_outputs_do_not_generate_input_conversions() {
    for field in [
        "Handle",
        "Option<Handle>",
        "Result<Handle, i64>",
        "Result<i64, Handle>",
        "Option<Result<i64, Option<Handle>>>",
    ] {
        for asynchronous in [false, true] {
            let source = format!(
                "pub struct Handle {{ value: i64 }} pub fn value(v: &Handle) -> i64 {{ v.value }} pub struct Output {{ pub value: {field} }} pub {}fn make() -> Output {{ todo!() }}",
                if asynchronous { "async " } else { "" }
            );
            let program = interface(&source);
            let helpers = program
                .items
                .iter()
                .filter_map(|item| match item {
                    Item::Function(f) => f.rust_bridge.as_ref().and_then(|s| s.native.as_ref()),
                    _ => None,
                })
                .map(|n| n.adapter.as_str())
                .collect::<String>();
            assert!(!helpers.contains("fn to_native_owned_"), "{source}");
            assert!(!helpers.contains("fn to_native_"), "{source}");
            assert!(helpers.contains("fn from_native_"), "{source}");
        }
    }
}

#[test]
fn owned_handle_record_inputs_report_diagnostics_before_conversion() {
    for field in [
        "Handle",
        "Option<Handle>",
        "Result<Handle, i64>",
        "Result<i64, Handle>",
        "Option<Result<i64, Option<Handle>>>",
    ] {
        for asynchronous in [false, true] {
            for indirect in [false, true] {
                let source = format!(
                    "pub struct Handle {{ value: i64 }} pub fn value(v: &Handle) -> i64 {{ v.value }} pub struct Inner {{ pub value: {field} }} pub struct Outer {{ pub inner: Inner }} pub {}fn read(v: {}) {{}}",
                    if asynchronous { "async " } else { "" },
                    if indirect { "Outer" } else { "Inner" }
                );
                let (_, errors) = parse(Path::new("src/native.rs"), &source, FileId(7));
                assert_eq!(errors.len(), 1, "{source}: {errors:?}");
                assert_eq!(errors[0].code, ErrorCode::E0102);
                assert!(
                    errors[0]
                        .message
                        .contains("record inputs cannot consume owned opaque handles"),
                    "{errors:?}"
                );
                assert_eq!(errors[0].labels[0].span.file_id, FileId(7));
            }
        }
    }
}

fn interface(source: &str) -> Program {
    let (program, errors) = parse(Path::new("src/native.rs"), source, FileId(7));
    assert!(errors.is_empty(), "{errors:?}");
    program
}

#[test]
fn adapter_validation_rejects_invalid_rust_with_original_source_label() {
    let source_span = Span::in_file(FileId(7), 100, 120, 8, 3);
    for adapter in [
        "fn broken( {",
        "fn broken() { let value = ; }",
        "fn broken() {} let value = 1;",
        "fn r#self() {}",
    ] {
        let error = validate_adapter(adapter, source_span).unwrap_err();
        assert_eq!(error.code, ErrorCode::E0102);
        assert!(
            error
                .message
                .starts_with("rust_module_adapter: invalid generated Rust at ")
        );
        assert_eq!(error.labels.len(), 1);
        assert_eq!(error.labels[0].span, source_span);
    }
    let error =
        validate_adapter("fn valid() {}\nfn broken() { let value = ; }", source_span).unwrap_err();
    assert!(error.message.contains("at 2:"), "{error:?}");
}

#[test]
fn adapter_validation_is_syntax_only_and_preserves_text() {
    ADAPTER_PARSE_COUNTS.set([0; 2]);
    validate_adapter("", Span::in_file(FileId(7), 0, 1, 1, 1)).unwrap();
    assert_eq!(ADAPTER_PARSE_COUNTS.get(), [0; 2]);
    for adapter in [
        "// shared cleanup has no additional adapter\n",
        "pub fn r#type() -> missing::Type { missing::value() }",
        "pub async fn example() { missing::future().await; }",
        "fn convert(v: Input<'_>) -> Output { Output { r#type: v.r#type } }\nfn second() {}",
    ] {
        validate_adapter(adapter, Span::in_file(FileId(7), 0, 1, 1, 1)).unwrap();
    }
    let program = interface("pub fn value(v:i64)->i64{v}");
    let Item::Function(function) = &program.items[0] else {
        panic!("missing function")
    };
    let native = function
        .rust_bridge
        .as_ref()
        .unwrap()
        .native
        .as_ref()
        .unwrap();
    assert_eq!(
        native.adapter,
        format!(
            "pub fn {}_value(a0: i64,) -> i64 {{ let result = crate::{}::r#value(a0,); result }}\n",
            native.module, native.module
        )
    );
}

#[test]
fn finalization_validates_shared_helpers_and_later_adapters() {
    let source = "pub fn first() {}\npub fn second() {}";
    for corrupt_helpers in [true, false] {
        let mut program = interface(source);
        let Item::Function(function) = &mut program.items[usize::from(!corrupt_helpers)] else {
            panic!("missing function")
        };
        let expected_span = function.span;
        let native = function
            .rust_bridge
            .as_mut()
            .unwrap()
            .native
            .as_mut()
            .unwrap();
        let d = Deriver {
            source,
            file: FileId(7),
            module: native.module.clone(),
            structs: HashMap::new(),
            enums: HashMap::new(),
            payload_enums: HashSet::new(),
            opaque: HashSet::new(),
            bindings: TypeBindings::default(),
        };
        let mut records = RecordInterfaces::default();
        if corrupt_helpers {
            records.helpers = "fn broken_helper() { let value = ; }\n".into();
        } else {
            native.adapter = "fn broken_adapter() { let value = ; }".into();
        }
        let error = records.finish(&d, &mut program).unwrap_err();
        assert!(error.message.starts_with("rust_module_adapter:"));
        assert_eq!(error.labels[0].span, expected_span);
    }
}

#[test]
fn final_adapter_validation_covers_methods_and_shared_cleanup() {
    ADAPTER_PARSE_COUNTS.set([0; 2]);
    let program = interface(
        "pub struct r#type(i64); impl r#type {
            pub fn new() -> Self { Self(1) }
            pub fn read(&self) -> i64 { self.0 }
            pub async fn fetch(&self) -> i64 { self.0 }
            pub fn close(self) {}
        }",
    );
    let mut adapters = Vec::new();
    for item in &program.items {
        if let Item::Function(f) = item {
            adapters.push(
                f.rust_bridge
                    .as_ref()
                    .unwrap()
                    .native
                    .as_ref()
                    .unwrap()
                    .adapter
                    .as_str(),
            );
        }
    }
    // The shared cleanup entry carries the module's type alias; only the
    // public close method emits a function body for the two callers.
    assert_eq!(adapters.len(), 5);
    assert_eq!(
        adapters
            .iter()
            .map(|s| s.matches("::r#type::r#close(").count())
            .sum::<usize>(),
        1
    );
    assert!(adapters.iter().any(|s| s.contains("::r#type::r#close(")));
    assert_eq!(
        ADAPTER_PARSE_COUNTS.get(),
        [5, adapters.iter().map(|s| s.len()).sum()]
    );
}

#[test]
fn adapter_validation_work_is_additive_for_shared_records_and_functions() {
    let mut byte_counts = [[0; 3]; 3];
    for (row, records) in [1, 8, 32].into_iter().enumerate() {
        for (column, functions) in [1, 8, 32].into_iter().enumerate() {
            let mut source = String::new();
            for index in 0..records {
                write!(source, "pub struct R{index:03} {{ pub value: String,").unwrap();
                if index > 0 {
                    write!(source, "pub child: R{:03},", index - 1).unwrap();
                }
                source.push_str("}\n");
            }
            for index in 0..functions {
                for prefix in ["", "async "] {
                    let name = if prefix.is_empty() { "sync" } else { "task" };
                    writeln!(
                        source,
                        "pub {prefix}fn {name}{index:03}(v: R{last:03}) -> R{last:03} {{ v }}",
                        last = records - 1,
                    )
                    .unwrap();
                }
            }
            ADAPTER_PARSE_COUNTS.set([0; 2]);
            let program = interface(&source);
            let mut bytes = 0;
            let mut items = 0;
            for item in &program.items {
                if let Item::Function(f) = item {
                    let adapter = &f
                        .rust_bridge
                        .as_ref()
                        .unwrap()
                        .native
                        .as_ref()
                        .unwrap()
                        .adapter;
                    bytes += adapter.len();
                    items += syn::parse_file(adapter).unwrap().items.len();
                }
            }
            assert_eq!(ADAPTER_PARSE_COUNTS.get(), [2 * functions, bytes]);
            assert_eq!(items, 3 * records + 2 * functions);
            byte_counts[row][column] = bytes;
            println!(
                "records={records} functions={} parse_calls={} parsed_bytes={bytes} generated_items={items}",
                2 * functions,
                ADAPTER_PARSE_COUNTS.get()[0]
            );
        }
    }
    for row in byte_counts {
        assert_eq!((row[1] - row[0]) * 24, (row[2] - row[1]) * 7);
    }
    for column in 0..3 {
        assert_eq!(
            (byte_counts[1][column] - byte_counts[0][column]) * 24,
            (byte_counts[2][column] - byte_counts[1][column]) * 7,
        );
        assert_eq!(
            byte_counts[1][column] - byte_counts[0][column],
            byte_counts[1][0] - byte_counts[0][0]
        );
    }
}
