use super::*;
use crate::semantic::symbols::EnumInfo;

#[test]
fn carried_enum_identity_is_shared_without_exposing_bare_names() {
    for identity in ["consumer::Value", "Local"] {
        for count in [1, 16, 256] {
            let mut checker = TypeChecker::new();
            let before = checker.symbols.enums.len();
            let info = Rc::new(InstantiationType::Enum(EnumInfo {
                bounds: Vec::new(),
                name: identity.into(),
                public: true,
                type_params: Vec::new(),
                variants: Vec::new(),
                declaration_span: Span::dummy(),
            }));
            for i in 0..count {
                let alias = format!("$type$carried{i}");
                checker.register_instantiation_type(&alias, Rc::clone(&info));
                assert_eq!(checker.symbols.lookup_enum(&alias).unwrap().name, identity);
            }
            assert!(checker.symbols.lookup_enum(identity).is_none());
            assert!(!checker.enum_nameable_bare(identity));
            let added = checker.symbols.enums.len() - before;
            assert_eq!(added, count);
            let (mut program, errors) = crate::parser::Parser::new(
                crate::lexer::Lexer::new("fn probe<T>(value: T) {}")
                    .tokenize()
                    .unwrap(),
            )
            .parse();
            assert!(errors.is_empty());
            let Item::Function(function) = &mut program.items[0] else {
                panic!()
            };
            function.params[0].ty = Type::Named(format!("$type$carried{}", count - 1));
            let template = checker
                .generics
                .registry
                .borrow_mut()
                .intern_function(function);
            checker.generics.functions.insert("probe".into(), template);
            checker.validate_generic_templates(function.span.file_id, &program);
            assert!(
                checker.errors.is_empty(),
                "{identity}: {:?}",
                checker.errors
            );
            assert!(!checker.enum_nameable_bare(identity));
            for _ in 0..count {
                let mut body = checker.fork_body();
                assert!(Rc::ptr_eq(
                    &checker.generics.nominal_aliases,
                    &body.generics.nominal_aliases
                ));
                let alias_name = format!("$type$carried{}", count - 1);
                body.register_instantiation_type(&alias_name, Rc::clone(&info));
                assert!(Rc::ptr_eq(
                    &checker.generics.nominal_aliases,
                    &body.generics.nominal_aliases
                ));
                let alias = Type::Named(alias_name);
                let ty = body.normalize_type(&alias, Span::dummy());
                assert_eq!(ty, alias);
                body.validate_type(&ty, Span::dummy());
                assert!(body.errors.is_empty());
                assert!(!body.enum_nameable_bare(identity));
            }
            let mut changed = checker.fork_body();
            changed.register_instantiation_type("$type$new", Rc::clone(&info));
            assert!(!Rc::ptr_eq(
                &checker.generics.nominal_aliases,
                &changed.generics.nominal_aliases
            ));
            assert!(!checker.generics.nominal_aliases.contains_key("$type$new"));
            assert!(changed.generics.nominal_aliases.contains_key("$type$new"));
            eprintln!(
                "carried enum={identity} aliases={count} registrations={added} shared_reregistrations={count}"
            );
        }
    }
}
