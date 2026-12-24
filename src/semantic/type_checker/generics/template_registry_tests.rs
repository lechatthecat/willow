use super::*;
use crate::diagnostics::FileId;
use crate::lexer::Lexer;
use crate::parser::Parser;

fn parse(source: &str) -> Program {
    let (program, diagnostics) = Parser::new(Lexer::new(source).tokenize().unwrap()).parse();
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    program
}

#[test]
fn contextual_new_reuses_specializations_at_increasing_sizes() {
    for uses in [1, 8, 32] {
        for depth in [1, 4, 8] {
            let mut ty = "i64".to_string();
            let mut value = "1".to_string();
            for _ in 0..depth {
                ty = format!("Wrap<{ty}>");
                value = format!("new Wrap({value})");
            }
            let declarations: String = (0..uses)
                .map(|i| format!("let x{i}: {ty} = {value};"))
                .collect();
            let source = format!("class Wrap<T> {{ pub v: T; }} fn main() {{ {declarations} }}");
            let mut checker = TypeChecker::new();
            CONTEXTUAL_NEW_CHECKS.with(|count| count.set(0));
            checker.check_program(&parse(&source));
            assert!(checker.errors.is_empty(), "{:?}", checker.errors);
            let checks = CONTEXTUAL_NEW_CHECKS.with(|count| count.get());
            assert_eq!(checks, uses * depth);
            assert_eq!(checker.generics.objects.len(), uses * depth);
            let registry = checker.generics.registry.borrow();
            assert_eq!(registry.class_specializations, depth);
            println!(
                "contextual new: uses={uses} depth={depth} objects={} specializations={}",
                checker.generics.objects.len(),
                registry.class_specializations
            );
        }
    }
}

#[test]
fn constrained_method_body_work_scales_with_selected_bodies() {
    for methods in [1, 8, 32] {
        for statements in [1, 8, 32] {
            let bodies: String = (0..methods)
                .map(|i| {
                    format!(
                        "pub fn m{i}(self) -> i64 where T: i64 | String {{ {} return 1; }}",
                        "let x = 1;".repeat(statements)
                    )
                })
                .collect();
            // Distinct names keep the body valid while preserving its shape.
            let bodies = bodies.replace("let x = 1;", "1;");
            let program = parse(&format!("class Buffer<T> {{ {bodies} }}"));
            CONSTRAINED_BODY_VISITS.with(|count| count.set(0));
            let mut checker = TypeChecker::new();
            checker.check_program(&program);
            assert!(
                checker.errors.iter().all(|d| d.severity != Severity::Error),
                "{:?}",
                checker.errors
            );
            let visits = CONSTRAINED_BODY_VISITS.with(|count| count.get());
            assert_eq!(visits, 2 * methods * (statements + 1));
            eprintln!("methods={methods} statements={statements} substituted_expressions={visits}");
        }
    }
}

#[test]
fn generic_diagnostic_class_name_index_scaling() {
    for templates in [1, 16, 256] {
        for parameters in [1, 4, 16] {
            let names = (0..parameters)
                .map(|i| format!("P{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let program = parse(&format!("class Heap<{names}> {{}}"));
            let Item::Class(class) = &program.items[0] else {
                unreachable!()
            };
            let mut checker = TypeChecker::new();
            checker.register_class(class, None);
            let template = checker.generics.registry.borrow_mut().intern_class(class);
            checker.generics.classes.insert("Heap".into(), template);
            for i in 1..templates {
                let mut other = class.clone();
                other.name = format!("Other{i}");
                checker.generics.registry.borrow_mut().intern_class(&other);
            }
            // Force the file/name index fallback for a canonical instance.
            let canonical = format!("$local::module::Heap$mono${:064x}", 7);
            crate::semantic::ids::register_monomorph_name(
                &canonical,
                "$local::module::Heap",
                &format!("{:064x}", 7),
            );
            let mut info = checker.symbols.lookup_class("Heap").unwrap().clone();
            info.name = canonical.clone();
            checker.symbols.define_class(canonical.clone(), info);
            let mut queries = 0;
            for _ in 0..64 {
                assert_eq!(
                    checker.diagnostic_class_name("Heap"),
                    format!("Heap<{names}>")
                );
                assert_eq!(
                    checker.diagnostic_class_name(&canonical),
                    format!("$local::module::Heap<{names}>")
                );
                queries += 2;
            }
            assert_eq!(queries, 128);
            assert_eq!(checker.generics.registry.borrow().classes.len(), templates);
            eprintln!(
                "generic name index: templates={templates} parameters={parameters} queries={queries} retained_templates={templates}"
            );
        }
    }
}

#[test]
fn generic_diagnostic_declaration_index_is_shared_without_speculative_state() {
    let program = parse("class Heap<T> {} class Other<U> {}");
    let Item::Class(heap) = &program.items[0] else {
        unreachable!()
    };
    let Item::Class(other) = &program.items[1] else {
        unreachable!()
    };
    let mut source = TemplateRegistry::default();
    source.intern_class(heap);
    let mut abstract_registry = TemplateRegistry {
        classes: Rc::clone(&source.classes),
        ..Default::default()
    };
    for _ in 0..64 {
        source.intern_class(heap);
        assert!(Rc::ptr_eq(&source.classes, &abstract_registry.classes));
    }
    assert_eq!(source.class_copies, 1);
    abstract_registry
        .requested
        .insert((1, "speculative".into(), vec![Type::I64]), ());
    assert!(source.requested.is_empty());
    abstract_registry.intern_class(other);
    assert_eq!(source.classes.len(), 1);
    assert_eq!(abstract_registry.classes.len(), 2);
    assert!(!Rc::ptr_eq(&source.classes, &abstract_registry.classes));
}

#[test]
fn abstract_source_references_are_opt_in_and_resolved_once() {
    for n in [1, 16, 256] {
        let source = format!(
            "fn fold<T>(x: T) -> T {{ return x; }} fn wrapper<T>(x: T) -> T {{ {} return x; }} fn main() {{}}",
            "fold(x);".repeat(n),
        );
        let program = parse(&source);
        let Item::Function(fold) = &program.items[0] else {
            unreachable!()
        };
        for enabled in [false, true] {
            let mut checker = TypeChecker::new();
            checker
                .generics
                .registry
                .borrow_mut()
                .capture_source_references = enabled;
            checker.check_program(&program);
            assert!(checker.errors.is_empty(), "{:?}", checker.errors);
            let references = &checker.generics.source_symbols.references;
            let calls: Vec<_> = references
                .iter()
                .filter(|r| r.role == "call" && r.target.kind == "function")
                .collect();
            assert_eq!(calls.len(), if enabled { n } else { 0 });
            assert!(
                calls
                    .iter()
                    .all(|r| r.written == "fold" && r.target.span == fold.span)
            );
            assert!(checker.generics.pending.is_empty());
            assert!(checker.generics.emitted.is_empty());
            println!(
                "abstract_calls={n} enabled={enabled} resolved_references={} queued_instances=0",
                calls.len()
            );
        }
    }
}
#[test]
fn nested_deferred_lambdas_check_each_generic_call_once() {
    // Each level's lambda is typed after its sibling argument and holds the
    // next generic call, so re-checking a deferred lambda would grow the
    // count exponentially with depth.
    for depth in [1, 4, 8, 16, 32] {
        let mut expression = format!("x{} + 1", depth - 1);
        for level in (0..depth).rev() {
            let input = if level == 0 {
                "1".to_string()
            } else {
                format!("x{}", level - 1)
            };
            expression = format!("apply({input}, |x{level}| {expression})");
        }
        let source = format!(
            "fn apply<T, U>(x: T, f: fn(T) -> U) -> U {{ return f(x); }} fn main() {{ let n: i64 = {expression}; println(n); }}"
        );
        let mut checker = TypeChecker::new();
        GENERIC_CALL_CHECKS.with(|count| count.set(0));
        checker.check_program(&parse(&source));
        assert!(checker.errors.is_empty(), "{:?}", checker.errors);
        let visits = GENERIC_CALL_CHECKS.with(|count| count.get());
        assert_eq!(visits, depth);
        println!(
            "WILLOW_GENERIC_AUDIT {}",
            serde_json::json!({"case":"nested_deferred_lambda", "depth":depth, "generic_call_checks":visits})
        );
    }
}
#[test]
fn generic_caller_chains_check_each_generic_call_once() {
    // Every link is a generic function that calls `fold` and the previous
    // link with unannotated lambdas typed from its own `T`.
    for depth in [1, 4, 16, 64] {
        let mut source = "import std::collections::Array; fn fold<T, A>(xs: Array<T>, init: A, f: fn(A, T) -> A) -> A { let mut acc = init; for x in xs { acc = f(acc, x); } return acc; }".to_string();
        for link in 0..depth {
            let previous = if link == 0 {
                "0".to_string()
            } else {
                format!("c{}(xs, |y| p(y))", link - 1)
            };
            source.push_str(&format!(
                    " fn c{link}<T>(xs: Array<T>, p: fn(T) -> bool) -> i64 {{ return fold(xs, 0, |n, x| if p(x) {{ n + 1 }} else {{ n }}) + {previous}; }}"
                ));
        }
        source.push_str(&format!(
            " fn main() {{ println(c{}([1, 2], |v| v > 1)); }}",
            depth - 1
        ));
        let mut checker = TypeChecker::new();
        GENERIC_CALL_CHECKS.with(|count| count.set(0));
        checker.check_program(&parse(&source));
        assert!(checker.errors.is_empty(), "{:?}", checker.errors);
        let visits = GENERIC_CALL_CHECKS.with(|count| count.get());
        // `fold` in every link, the previous link in all but the first,
        // and the call in `main`.
        assert_eq!(visits, 2 * depth);
        println!(
            "WILLOW_GENERIC_AUDIT {}",
            serde_json::json!({"case":"generic_caller_chain", "depth":depth, "generic_call_checks":visits})
        );
    }
}
#[test]
fn nested_reference_inference_checks_each_generic_call_once() {
    for depth in [1, 4, 8, 16] {
        let mut expression = "0".to_string();
        for _ in 0..depth {
            expression = format!("index(&a[{expression}])");
        }
        let source = format!(
            "import std::collections::Array; fn index<T>(x: &T) -> i64 {{ return 0; }} fn main() {{ let a: Array<i64> = [1]; println({expression}); }}"
        );
        let mut checker = TypeChecker::new();
        GENERIC_CALL_CHECKS.with(|count| count.set(0));
        checker.check_program(&parse(&source));
        assert!(checker.errors.is_empty(), "{:?}", checker.errors);
        let visits = GENERIC_CALL_CHECKS.with(|count| count.get());
        assert_eq!(visits, depth);
        println!(
            "WILLOW_GENERIC_AUDIT {}",
            serde_json::json!({"case":"nested_reference", "depth":depth, "generic_call_checks":visits})
        );
    }
}

#[test]
fn reachable_method_specialization_counts_ignore_unused_body_width() {
    for methods in [1, 8, 32] {
        for width in [1, 16, 64] {
            let unused: String = (0..methods)
                .map(|n| {
                    format!(
                        "pub fn unused{n}(self) {{ {} }}",
                        "println(0);".repeat(width)
                    )
                })
                .collect();
            let source = format!(
                "class Cell<T> {{ pub value: T; pub fn get(self) -> T {{ return self.value; }} {unused} }} fn main() {{ let a = new Cell<i64>(7); println(a.get()); println(a.get()); }}"
            );
            let mut checker = TypeChecker::new();
            checker.check_program(&parse(&source));
            let mut bodies = 0;
            while let Some(instance) = checker.generics.pending.pop_front() {
                bodies += usize::from(instance.kind.is_method_fragment());
                checker.check_generic_instance(instance);
            }
            assert!(checker.errors.is_empty(), "{:?}", checker.errors);
            assert_eq!(bodies, 1, "methods={methods} width={width}");
            let emitted: usize = checker
                .generics
                .emitted
                .iter()
                .map(|item| {
                    if let Item::Class(c) = item {
                        c.methods.len()
                    } else {
                        0
                    }
                })
                .sum();
            assert_eq!(emitted, 1);
            println!("methods={methods} body_width={width} specialized={bodies} emitted={emitted}");
        }
    }
}

#[test]
fn specialization_reservations_enforce_limit_before_body_cloning() {
    let mut registry = TemplateRegistry::default();
    for index in 0..4096 {
        assert_eq!(
            registry.reserve(&(0, index.to_string(), vec![Type::I64])),
            Ok(true)
        );
    }
    assert_eq!(
        registry.reserve(&(0, "extra".into(), vec![Type::I64])),
        Err(())
    );
    assert_eq!(
        registry.reserve(&(0, "0".into(), vec![Type::I64])),
        Ok(false)
    );
    assert_eq!(registry.requested.len(), 4096);
}

#[test]
fn generic_lambda_annotations_reuse_class_specializations() {
    for uses in [1, 8, 32] {
        for depth in [1, 4, 8] {
            let mut ty = "i64".to_string();
            for _ in 0..depth {
                ty = format!("Wrap<{ty}>");
            }
            let mut body = String::new();
            for index in 0..uses {
                body.push_str(&format!("let f{index} = |x: {ty}| x;"));
            }
            let source = format!("class Wrap<T> {{ pub v: T; }} fn main() {{ {body} }}");
            let mut checker = TypeChecker::new();
            checker.check_program(&parse(&source));
            assert!(checker.errors.is_empty(), "{:?}", checker.errors);
            let registry = checker.generics.registry.borrow();
            assert_eq!(registry.class_requests, uses * depth);
            assert_eq!(registry.class_specializations, depth);
            // `Wrap` and the bundled `Array` template are each copied once.
            assert_eq!(registry.class_copies, 2);
            println!(
                "lambda annotations: uses={uses} depth={depth} requests={} specializations={} copies={}",
                registry.class_requests, registry.class_specializations, registry.class_copies
            );
        }
    }
}

#[test]
fn imported_member_access_scaling_reuses_specialization() {
    for width in [1, 16, 64] {
        let template = parse(&format!(
            "pub class Box<T> {{ pub value: T; pub fn get(self) -> T {{ {} return self.value; }} }} pub fn make() -> Box<i64> {{ return new Box<i64>(1); }}",
            "println(1);".repeat(width)
        ));
        for consumers in [1, 8, 32] {
            for uses in [1, 16, 64] {
                let registry = Rc::new(RefCell::new(TemplateRegistry::default()));
                let mut pending = 0;
                for _ in 0..consumers {
                    let mut checker = TypeChecker::new();
                    checker.generics.registry = registry.clone();
                    checker.register_module("boxes", "boxes", "boxes.wi", &template);
                    let entry = parse(&format!(
                        "fn main() {{ {} }}",
                        "println(boxes::make().value);".repeat(uses)
                    ));
                    checker.check_program(&entry);
                    assert!(checker.errors.is_empty(), "{:?}", checker.errors);
                    pending += checker.generics.pending.len();
                }
                let registry = registry.borrow();
                assert_eq!(registry.class_requests, consumers * uses);
                assert_eq!(registry.class_specializations, 1);
                // `Box` and the bundled `Array` template are each copied once.
                assert_eq!(registry.class_copies, 2);
                assert_eq!(pending, 1);
                println!(
                    "WILLOW_GENERIC_MEMBER_AUDIT {}",
                    serde_json::json!({
                        "body_width": width, "consumers": consumers, "uses_per_consumer": uses,
                        "class_requests": registry.class_requests,
                        "specializations": registry.class_specializations,
                        "template_copies": registry.class_copies, "queued_bodies": pending
                    })
                );
            }
        }
    }
}

#[test]
fn consumer_fanout_specializes_each_body_once() {
    for width in [1, 16, 256] {
        let templates = parse(&format!(
            "pub fn identity<T>(x: T) -> T {{ {} return x; }} pub class Box<T> {{ pub value: T; pub fn get(self) -> T {{ {} return self.value; }} }}",
            "println(1);".repeat(width),
            "println(1);".repeat(width)
        ));
        let Item::Function(f) = &templates.items[0] else {
            unreachable!()
        };
        let Item::Class(c) = &templates.items[1] else {
            unreachable!()
        };
        for count in [1, 16, 256] {
            let registry = Rc::new(RefCell::new(TemplateRegistry::default()));
            let f = registry.borrow_mut().intern_function(f);
            let c = registry.borrow_mut().intern_class(c);
            let mut pending = 0;
            for _ in 0..count {
                let mut checker = TypeChecker::new();
                checker.generics.registry = registry.clone();
                checker
                    .generics
                    .functions
                    .insert("identity".into(), f.clone());
                checker.generics.classes.insert("Box".into(), c.clone());
                let program =
                    parse("fn main() { identity(1); let b = new Box<i64>(1); println(b.get()); }");
                checker.check_program(&program);
                assert!(checker.errors.is_empty(), "{:?}", checker.errors);
                pending += checker.generics.pending.len();
            }
            let registry = registry.borrow();
            assert_eq!(pending, 3, "width={width} consumers={count}");
            assert_eq!(registry.function_specializations, 1);
            assert_eq!(registry.class_specializations, 1);
            println!(
                "WILLOW_GENERIC_AUDIT {}",
                serde_json::json!({"case":"consumer_fanout", "body_width":width, "consumers":count, "function_specializations":registry.function_specializations, "class_specializations":registry.class_specializations, "queued_bodies":pending})
            );
        }
    }
}

#[test]
fn repeated_interning_copies_each_template_body_once() {
    for width in [1, 16, 256] {
        let source = format!(
            "fn identity<T>(x: T) -> T {{ {} return x; }} class Box<T> {{ pub value: T; pub fn get(self) -> T {{ {} return self.value; }} }}",
            "println(1);".repeat(width),
            "println(1);".repeat(width)
        );
        let program = parse(&source);
        let Item::Function(function) = &program.items[0] else {
            unreachable!()
        };
        let Item::Class(class) = &program.items[1] else {
            unreachable!()
        };
        for count in [1, 16, 256] {
            let shared = Rc::new(RefCell::new(TemplateRegistry::default()));
            let first_function = shared.borrow_mut().intern_function(function);
            let first_class = shared.borrow_mut().intern_class(class);
            for _ in 0..count {
                // A distinct checker-local handle shares the build registry.
                let registry = Rc::clone(&shared);
                assert!(Rc::ptr_eq(
                    &first_function,
                    &registry.borrow_mut().intern_function(function)
                ));
                assert!(Rc::ptr_eq(
                    &first_class,
                    &registry.borrow_mut().intern_class(class)
                ));
            }
            assert_eq!(
                shared.borrow().function_copies,
                1,
                "width={width}, uses={count}"
            );
            assert_eq!(
                shared.borrow().class_copies,
                1,
                "width={width}, uses={count}"
            );
            println!(
                "WILLOW_GENERIC_AUDIT {}",
                serde_json::json!({"case":"template_interning", "body_width":width, "uses":count, "function_copies":shared.borrow().function_copies, "class_copies":shared.borrow().class_copies})
            );
        }
    }
}

#[test]
fn same_named_declarations_in_different_files_are_distinct() {
    let program = parse("fn identity<T>(x: T) -> T { return x; } class Box<T> { pub value: T; }");
    let Item::Function(function) = &program.items[0] else {
        unreachable!()
    };
    let Item::Class(class) = &program.items[1] else {
        unreachable!()
    };
    let mut other_function = function.clone();
    other_function.span.file_id = FileId(1);
    let mut other_class = class.clone();
    other_class.span.file_id = FileId(1);
    let mut registry = TemplateRegistry::default();
    assert!(!Rc::ptr_eq(
        &registry.intern_function(function),
        &registry.intern_function(&other_function)
    ));
    assert!(!Rc::ptr_eq(
        &registry.intern_class(class),
        &registry.intern_class(&other_class)
    ));
    assert_eq!(registry.function_copies, 2);
    assert_eq!(registry.class_copies, 2);
}

#[test]
fn import_usage_default_body_visits_are_not_added_by_import_collection() {
    use super::super::check_decls::DEFAULT_BODY_CHECKS;
    use crate::parser::import_usage::DEFAULT_BODY_PARSES;
    for width in [1, 8, 32] {
        for templates in [1, 8, 32] {
            for instantiated in [false, true] {
                DEFAULT_BODY_PARSES.with(|v| v.set(0));
                DEFAULT_BODY_CHECKS.with(|v| v.set(0));
                let source = format!(
                    "import std::fs; {}",
                    (0..templates)
                        .map(|n| format!(
                            "interface I{n}<T> {{ fn f(self) {{ {} }} }}",
                            (0..width)
                                .map(|i| format!("let text{i} = fs::read_to_string(\"x\");"))
                                .collect::<String>()
                        ))
                        .collect::<String>()
                );
                let mut program = parse(&source);
                assert_eq!(DEFAULT_BODY_PARSES.with(|v| v.get()), templates);
                let mut checker = TypeChecker::new();
                checker.check_program(&program);
                assert!(checker.errors.is_empty(), "{:?}", checker.errors);
                assert_eq!(DEFAULT_BODY_CHECKS.with(|v| v.get()), 0);
                if instantiated {
                    for item in &program.items {
                        let Item::Interface(interface) = item else {
                            unreachable!()
                        };
                        let interface = Rc::new(interface.clone());
                        // Repeated equivalent requests must share existing checks.
                        for _ in 0..8 {
                            let instance = checker
                                .instantiate_interface_template(
                                    &interface,
                                    &[Type::I64],
                                    interface.span,
                                )
                                .unwrap();
                            assert!(instance.default_import_uses.is_empty());
                        }
                    }
                    while let Some(instance) = checker.generics.pending.pop_front() {
                        checker.check_generic_instance(instance);
                    }
                    assert!(checker.errors.is_empty(), "{:?}", checker.errors);
                }
                let checks = DEFAULT_BODY_CHECKS.with(|v| v.get());
                assert_eq!(checks, if instantiated { templates } else { 0 });
                assert_eq!(DEFAULT_BODY_PARSES.with(|v| v.get()), templates);
                checker.expand_generics(&mut program, &mut FreshIds::default());
                let mut final_checker = TypeChecker::new();
                final_checker.source_imports_checked = true;
                final_checker.check_program(&program);
                assert!(
                    final_checker.errors.is_empty(),
                    "{:?}",
                    final_checker.errors
                );
                let total = DEFAULT_BODY_CHECKS.with(|v| v.get());
                assert_eq!(total, 2 * checks);
                assert_eq!(DEFAULT_BODY_PARSES.with(|v| v.get()), templates);
                println!(
                    "import_usage defaults={templates} width={width} instantiated={instantiated} parses={templates} generic_body_checks={checks} total_body_checks={total}"
                );
            }
        }
    }
}

#[test]
fn foreign_default_receivers_share_one_interface_instance() {
    // Every receiver of one instantiation reuses the provider's single
    // checked instance; only a new type argument adds one.
    for width in [1, 16, 256] {
        let provider = parse(&format!(
            "pub interface Get<T> {{ fn raw(self) -> T; fn get(self) -> i64 {{ {} return 1; }} }}",
            "println(1);".repeat(width)
        ));
        let Item::Interface(template) = &provider.items[0] else {
            unreachable!()
        };
        let default = template.methods[1].default_body.clone().unwrap();
        for receivers in [1, 16, 256] {
            let registry = Rc::new(RefCell::new(TemplateRegistry::default()));
            registry.borrow_mut().intern_interface(template);
            let mut pending = 0;
            for consumer in 0..receivers {
                let mut checker = TypeChecker::new();
                checker.generics.registry = registry.clone();
                checker.register_module("util", "util", "util.wi", &provider);
                let arg = if consumer % 2 == 0 { "i64" } else { "String" };
                let program = parse(&format!(
                    "class C implements util::Get<{arg}> {{ pub fn raw(self) -> {arg} {{ return self.raw(); }} pub fn get(self) -> i64 {{ return 0; }} }}"
                ));
                let Item::Class(class) = &program.items[0] else {
                    unreachable!()
                };
                let mut class = class.clone();
                class.span.file_id = FileId(1);
                let copy = &mut class.methods[1];
                copy.body = default.clone();
                copy.is_interface_default = true;
                copy.is_default_injected = false;
                let handled = checker.cached_class_defaults(&class);
                assert!(handled.contains("get"), "{:?}", checker.errors);
                pending += checker.generics.pending.len();
            }
            let distinct = receivers.min(2);
            let registry = registry.borrow();
            assert_eq!(registry.interface_specializations, distinct);
            assert_eq!(registry.interface_instances.len(), distinct);
            assert_eq!(pending, distinct);
            println!(
                "WILLOW_GENERIC_AUDIT {}",
                serde_json::json!({"case":"foreign_default_receivers", "body_width":width, "receivers":receivers, "interface_specializations":registry.interface_specializations, "queued_bodies":pending})
            );
        }
    }
}

#[test]
fn repeated_nominal_bindings_copy_metadata_once() {
    for width in [1, 16, 256] {
        let fields: String = (0..width)
            .map(|index| format!("pub field{index}: i64;"))
            .collect();
        let program = parse(&format!("class Payload {{ {fields} }}"));
        let Item::Class(class) = &program.items[0] else {
            unreachable!()
        };
        for count in [1, 16, 256] {
            let mut checker = TypeChecker::new();
            checker.register_class(class, None);
            let bindings = (0..count)
                .map(|index| (format!("T{index}"), Type::Named("Payload".into())))
                .collect();
            INSTANTIATION_METADATA_COPIES.with(|copies| copies.set(0));
            let (substituted, metadata) = checker.instantiation_bindings(Span::dummy(), &bindings);
            assert_eq!(substituted.len(), count);
            assert_eq!(metadata.len(), 1);
            let one = HashMap::from([("T".to_string(), Type::Named("Payload".into()))]);
            for _ in 0..count {
                let (_, next) = checker.instantiation_bindings(Span::dummy(), &one);
                assert!(Rc::ptr_eq(&metadata[0].1, &next[0].1));
            }
            assert_eq!(
                INSTANTIATION_METADATA_COPIES.with(|copies| copies.get()),
                1,
                "width={width}, uses={count}"
            );
            println!(
                "WILLOW_GENERIC_AUDIT {}",
                serde_json::json!({"case":"nominal_metadata", "fields":width, "uses":count, "metadata_copies":INSTANTIATION_METADATA_COPIES.with(|copies| copies.get())})
            );
        }
    }
}

/// Generic method instances per shape: one copy for each distinct
/// (owner instance, method, method type arguments), never one per call site.
#[test]
fn generic_method_instances_scale_with_distinct_type_arguments() {
    fn measure(source: &str) -> (usize, usize, usize) {
        let mut checker = TypeChecker::new();
        checker.check_program(&parse(source));
        let mut bodies = 0;
        while let Some(instance) = checker.generics.pending.pop_front() {
            bodies += usize::from(instance.kind == InstanceKind::GenericMethod);
            checker.check_generic_instance(instance);
        }
        assert!(checker.errors.is_empty(), "{:?}", checker.errors);
        let copies = checker.generics.method_copies.len();
        let specializations = checker.generics.registry.borrow().function_specializations;
        assert_eq!(copies, bodies, "{source}");
        (bodies, copies, specializations)
    }
    for n in [1usize, 8, 64] {
        let calls = "println(u.id(1));".repeat(n);
        let repeated = measure(&format!(
            "class U {{ pub fn id<V>(self, v: V) -> V {{ return v; }} }} fn main() {{ let u = new U(); {calls} }}"
        ));
        assert_eq!(repeated, (1, 1, 1), "repeated n={n}");

        let kinds: String = (0..n)
            .map(|i| format!("class K{i} {{ pub v: i64; }}"))
            .collect();
        let calls: String = (0..n)
            .map(|i| format!("u.id(new K{i}(1)); u.id(new K{i}(2));"))
            .collect();
        let distinct = measure(&format!(
            "{kinds} class U {{ pub fn id<V>(self, v: V) -> V {{ return v; }} }} fn main() {{ let u = new U(); {calls} }}"
        ));
        assert_eq!(distinct, (n, n, n), "distinct n={n}");

        let links: String = (0..n)
            .map(|i| {
                if i + 1 == n {
                    format!("pub fn a{i}<V>(self, v: V) -> V {{ return v; }}")
                } else {
                    format!(
                        "pub fn a{i}<V>(self, v: V) -> V {{ return self.a{}(v); }}",
                        i + 1
                    )
                }
            })
            .collect();
        let chain = measure(&format!(
            "class C {{ {links} }} fn main() {{ let c = new C(); println(c.a0(1)); println(c.a0(2)); }}"
        ));
        assert_eq!(chain, (n, n, n), "chain n={n}");

        let owners: String = (0..n)
            .map(|i| format!("let b{i} = new Box(new K{i}(1)); b{i}.map(|x| 1); b{i}.map(|x| 2);"))
            .collect();
        let fanout = measure(&format!(
            "{kinds} class Box<T> {{ pub value: T; pub fn map<V>(self, f: fn(T) -> V) -> V {{ return f(self.value); }} }} fn main() {{ {owners} }}"
        ));
        assert_eq!(fanout, (n, n, n), "fanout n={n}");
        println!(
            "generic methods n={n}: repeated={repeated:?} distinct={distinct:?} chain={chain:?} fanout={fanout:?}"
        );
    }
}
