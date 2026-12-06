use super::{check::check_source, *};

fn diagnostics(body: &str) -> Vec<Diagnostic> {
    check_source(&format!(
        "import std::collections::Map; fn f() {{ {body} }}"
    ))
}

#[test]
fn unresolved_map_captures_return_diagnostics_without_panicking() {
    // Both arguments, both type mismatches, nested captures, read-only methods,
    // empty captures, and shadowing exercise the inference record's lifetime.
    for body in [
        "let m = Map::new(); m.insert((|| { m.insert(1, 2); return 3; })(), 4);",
        "let m = Map::new(); m.insert(1, (|| { m.insert(2, 3); return 4; })());",
        "let m = Map::new(); m.insert((|| { m.insert(1, 2); return true; })(), 4);",
        "let m = Map::new(); m.insert(1, (|| { m.insert(2, 3); return true; })());",
        "let m = Map::new(); m.insert((|| { m.insert(1, 2); return 3; })(), true);",
        "let m = Map::new(); m.insert(true, (|| { m.insert(2, 3); return 4; })());",
        "let m = Map::new(); let f = || { m.insert(1, 2); };",
        "let m = Map::new(); let f = || { return m.len(); };",
        "let m = Map::new(); let f = || { return m.get(1); };",
        "let m = Map::new(); let f = || { return m.contains(1); };",
        "let m = Map::new(); let f = || { let g = || { m.insert(1, 2); }; };",
        "let m = Map::new(); let f = || { m.insert(1, 2); let m = Map<i64, i64>::new(); m.insert(3, 4); };",
    ] {
        let errors = diagnostics(body);
        assert!(
            errors.iter().any(|d| d.severity == Severity::Error
                && d.code == ErrorCode::E0201
                && d.message.contains("cannot capture a map")),
            "{body}: {errors:?}"
        );
    }
}

#[test]
fn resolved_map_captures_retain_outer_argument_type_checks() {
    for (body, expected) in [
        (
            "let m: Map<i64, i64> = Map::new(); m.insert((|| { m.insert(1, 2); return true; })(), 4);",
            "key",
        ),
        (
            "let m: Map<i64, i64> = Map::new(); m.insert(1, (|| { m.insert(2, 3); return true; })());",
            "value",
        ),
        (
            "let m: Map<i64, i64> = Map::new(); m.insert((|| { m.insert(1, 2); return 3; })(), true);",
            "value",
        ),
        (
            "let m: Map<i64, i64> = Map::new(); m.insert(true, (|| { m.insert(2, 3); return 4; })());",
            "key",
        ),
    ] {
        let errors = diagnostics(body);
        assert!(
            errors.iter().any(|d| d.severity == Severity::Error
                && d.message.contains(expected)
                && !d.message.contains("capture")),
            "{body}: {errors:?}"
        );
    }
}

#[test]
fn resolved_map_captures_and_unrelated_maps_remain_valid() {
    for body in [
        "let m: Map<i64, i64> = Map::new(); m.insert((|| { m.insert(1, 2); return 3; })(), 4);",
        "let m = Map<i64, i64>::new(); m.insert(1, (|| { m.insert(2, 3); return 4; })());",
        "let m = Map::new(); m.insert(1, 2); let f = || { m.insert(3, 4); };",
        "let m = Map::new(); m.insert(1, 2); let f = || { return m.len(); };",
        "let m = Map::new(); m.insert(1, 2); let f = || { let g = || { m.insert(3, 4); }; };",
        "let m = Map::new(); m.insert((|| { let other = Map::new(); other.insert(true, false); return 1; })(), 2);",
        "let m = Map::new(); m.insert(1, (|| { let m = Map::new(); m.insert(true, false); return 2; })());",
        "let m = Map::new(); m.insert(1, 2); m.insert(3, 4);",
    ] {
        let errors = diagnostics(body);
        assert!(
            !errors.iter().any(|d| d.severity == Severity::Error),
            "{body}: {errors:?}"
        );
    }
}

#[test]
fn recursive_map_inference_checks_each_call_once() {
    use super::check_collections::MAP_METHOD_CHECKS;
    for count in [1, 8, 32, 128] {
        let mut body = String::new();
        for i in 0..count {
            body.push_str(&format!(
                "let m{i} = Map::new(); m{i}.insert((|| {{ m{i}.insert(1, 2); return 3; }})(), 4);"
            ));
        }
        MAP_METHOD_CHECKS.with(|n| n.set(0));
        let errors = diagnostics(&body);
        assert!(
            errors
                .iter()
                .any(|d| d.message.contains("cannot capture a map"))
        );
        assert_eq!(MAP_METHOD_CHECKS.with(|n| n.get()), count * 2);
    }
}
