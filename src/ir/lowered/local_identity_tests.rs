use super::*;

fn erase_debug_names(function: &mut LirFunction) {
    for local in &mut function.locals {
        local.name.clear();
    }
    for param in &mut function.params {
        param.name.clear();
    }
    for capture in &mut function.captures {
        capture.name.clear();
    }
    for block in &mut function.blocks {
        for inst in &mut block.instrs {
            match inst {
                LirInst::Let { name, .. } | LirInst::Assign { name, .. } => name.clear(),
                LirInst::Defer { body, .. } => erase_debug_names(&mut body.function),
                _ => {}
            }
        }
    }
}

#[test]
fn local_identity_ignores_duplicate_dollar_and_shadow_debug_names() {
    let mut hir = super::tests::checked_hir(
        "fn probe(x: i64) -> i64 { let f = || x; defer { let x = 7; println(x); } for x in 0..2 { println(x); } if true { let x = f(); return x; } return 0; }",
    );
    let mut expected = lower_program(&hir);
    for function in expected
        .functions
        .iter_mut()
        .chain(expected.lambdas.iter_mut().map(|l| &mut l.function))
    {
        erase_debug_names(function);
    }
    for spelling in ["x", "x$1", "x$", "async_return_0", "__for0_i$"] {
        for function in &mut hir.functions {
            for name in &mut function.locals.names {
                *name = spelling.to_owned();
            }
        }
        let mut actual = lower_program(&hir);
        for function in actual
            .functions
            .iter_mut()
            .chain(actual.lambdas.iter_mut().map(|l| &mut l.function))
        {
            for (index, local) in function.locals.iter().enumerate() {
                assert_eq!(local.id, LirLocalId(index as u32));
            }
            erase_debug_names(function);
        }
        assert_eq!(actual, expected, "diagnostic spelling {spelling}");
    }
}

#[test]
fn local_identity_binding_allocation_and_cleanup_scaling() {
    for bindings in [8, 64, 512] {
        for regions in [1, 8, 32] {
            let declarations: String = (0..bindings).map(|i| format!("let x{i}={i};")).collect();
            let source = format!(
                "fn probe() {{ {declarations} {} }}",
                format!("defer {{ println(x{}); }}", bindings - 1).repeat(regions)
            );
            let hir = super::tests::checked_hir(&source);
            let function = &hir.functions[0];
            assert_eq!(function.locals.names.len(), bindings);
            let lowered = lower_program(&hir);
            let function = &lowered.functions[0];
            let sites: Vec<_> = function
                .blocks
                .iter()
                .flat_map(|b| &b.instrs)
                .filter_map(|i| {
                    if let LirInst::Defer { body, .. } = i {
                        Some(body)
                    } else {
                        None
                    }
                })
                .collect();
            assert_eq!(sites.len(), regions);
            for site in sites {
                assert_eq!(site.captures.len(), 1);
                assert!(site.function.locals.len() <= 4);
            }
            eprintln!(
                "bindings={bindings} regions={regions} arena={} locals={} instructions={}",
                hir.functions[0].locals.names.len(),
                function.locals.len(),
                function
                    .blocks
                    .iter()
                    .map(|b| b.instrs.len())
                    .sum::<usize>()
            );
        }
    }
}
