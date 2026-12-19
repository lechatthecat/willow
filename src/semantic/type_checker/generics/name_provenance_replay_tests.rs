use super::*;
use crate::qualified_name::SyntheticKind;
use crate::semantic::ids::{
    SymbolInterner, project_source_names, source_name, specialization_name, synthetic_name_kind,
};
use crate::semantic::type_checker::precheck::Cache;
use crate::semantic::type_checker::precheck_journal::Key;
use serde_json::json;

#[test]
fn generic_name_metadata_replays_across_fresh_symbol_owners() {
    fn execute(size: usize, prior: Option<&[u8]>, body: BodyId) -> (Vec<u8>, usize, usize) {
        let symbols = SymbolInterner::new();
        let _scope = symbols.enter();
        let cache = Rc::new(match prior {
            Some(bytes) => Cache::restore(serde_json::from_slice(bytes).unwrap()).unwrap(),
            None => Cache::default(),
        });
        let mut checker = TypeChecker::new();
        checker.prechecks = Some(Rc::clone(&cache));
        REPLAYED_NAME_ROWS.set(0);
        let (names, alias) = checker.precheck_operation(
            "synthetic_names".into(),
            body,
            crate::compiler_db::syntax::input(&size),
            |checker| {
                cache.bodies.set(cache.bodies.get() + 1);
                let mut names = Vec::new();
                for i in 0..size {
                    let args = vec![Type::FixedArray(Box::new(Type::I64), i as u64)];
                    let name = symbol("Item", &args);
                    checker.generics.instances.insert(
                        (1, "0::Item".into(), args),
                        QualifiedName::join("$local::module", &name),
                    );
                    names.push(name);
                }
                let canonical = "module::Payload";
                let alias = symbol("$type", &[Type::Named(canonical.into())]);
                crate::semantic::ids::register_synthetic_name(
                    &alias,
                    canonical,
                    SyntheticKind::NominalAlias,
                );
                Rc::make_mut(&mut checker.generics.nominal_aliases)
                    .insert(alias.clone(), canonical.into());
                (names, alias)
            },
        );
        let mut suffixes = HashSet::new();
        for name in names {
            assert_eq!(synthetic_name_kind(&name), SyntheticKind::Monomorph);
            let qualified = QualifiedName::join("$local::module", &name);
            assert_eq!(source_name(&qualified), "$local::module::Item");
            assert_eq!(
                project_source_names(&format!("no method on {qualified}"), &HashMap::new()),
                "no method on module::Item"
            );
            let suffix = specialization_name(&qualified);
            assert!(!suffix.is_empty());
            suffixes.insert(suffix);
        }
        assert_eq!(suffixes.len(), size);
        assert_eq!(synthetic_name_kind(&alias), SyntheticKind::NominalAlias);
        assert_eq!(source_name(&alias), "module::Payload");
        (
            serde_json::to_vec(&cache.active_records()).unwrap(),
            cache.bodies.get(),
            REPLAYED_NAME_ROWS.get(),
        )
    }

    for size in [1, 16, 128] {
        let body = BodyId::fresh();
        let (mut bytes, checks, _) = execute(size, None, body);
        assert_eq!(checks, 1);
        for _ in 0..3 {
            let (next, checks, rows) = execute(size, Some(&bytes), body);
            assert_eq!(checks, 0);
            assert_eq!(rows, size + 1);
            bytes = next;
        }
    }
}

#[test]
fn generic_name_metadata_replays_only_present_changed_rows() {
    for size in [1, 16, 128] {
        for field in [
            "generic.instances",
            "registry.instantiated_classes",
            "registry.interface_instances",
        ] {
            let symbols = SymbolInterner::new();
            let _scope = symbols.enter();
            let rows: Vec<_> = (0..size)
                .map(|i| json!([(1, format!("0::Item{i}"), vec![Type::<String>::I64]), null]))
                .collect();
            REPLAYED_NAME_ROWS.set(0);
            restore_name_provenance(&Key::new(field, None), &json!(rows)).unwrap();
            assert_eq!(REPLAYED_NAME_ROWS.get(), size);
            let key = Key::new(
                field,
                Some(json!((1, "0::Changed", vec![Type::<String>::Bool]))),
            );
            REPLAYED_NAME_ROWS.set(0);
            restore_name_provenance(&key, &json!([true, null])).unwrap();
            assert_eq!(REPLAYED_NAME_ROWS.get(), 1);
            REPLAYED_NAME_ROWS.set(0);
            restore_name_provenance(&key, &json!([false, null])).unwrap();
            assert_eq!(REPLAYED_NAME_ROWS.get(), 0);
        }
        let rows: Vec<_> = (0..size)
            .map(|i| json!([format!("alias{i}"), format!("Payload{i}")]))
            .collect();
        let key = Key::new("generic.nominal_aliases", None);
        REPLAYED_NAME_ROWS.set(0);
        restore_name_provenance(&key, &json!(rows)).unwrap();
        assert_eq!(REPLAYED_NAME_ROWS.get(), size);
        for i in 0..size {
            assert_eq!(
                synthetic_name_kind(&format!("alias{i}")),
                SyntheticKind::NominalAlias
            );
            assert_eq!(source_name(&format!("alias{i}")), format!("Payload{i}"));
        }
    }
}
