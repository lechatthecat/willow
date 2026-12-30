use super::*;

fn id(index: usize) -> FunctionId {
    FunctionId::free_from_source_name(&format!("f{index}"))
}

fn calls(targets: Vec<FunctionId>, shape: usize) -> Summary {
    let mut summary = Summary::new(0);
    let control = if shape == 0 {
        Control::Dispatch {
            targets,
            arguments: vec![],
        }
    } else {
        let value = Scalar::callable_set(&targets);
        let mut target = summary.terms.push(Term::Constant(value));
        if shape == 2 {
            let fallback = summary.terms.push(Term::Constant(Scalar::Unknown));
            target = summary.terms.push(Term::CallableFallback(target, fallback));
        }
        Control::Call {
            target,
            arguments: vec![],
        }
    };
    summary.entry = summary.control(control);
    summary
}

#[test]
fn recursive_certificates_preserve_every_unsafe_alternative() {
    for shape in 0..3 {
        for fault in 0..10 {
            let mut summaries = HashMap::from([
                (id(0), calls(vec![id(1)], shape)),
                (id(1), calls(vec![id(2)], shape)),
                (id(2), calls(vec![id(0)], shape)),
                (id(3), Summary::new(0)),
            ]);
            let leaf = summaries.get_mut(&id(2)).unwrap();
            let mut opaque = HashSet::new();
            match fault {
                0 => {}
                1 => {
                    leaf.entry = leaf.control(Control::Wait);
                }
                2 => {
                    opaque.insert(id(2));
                }
                3 => {
                    leaf.entry = leaf.control(Control::Dispatch {
                        targets: vec![id(99)],
                        arguments: vec![],
                    });
                }
                4 => {
                    leaf.entry = leaf.control(Control::Dispatch {
                        targets: vec![],
                        arguments: vec![],
                    });
                }
                5 => {
                    leaf.entry = leaf.control(Control::Sequence(vec![usize::MAX]));
                }
                6 => {
                    let target = leaf.terms.push(Term::Formal(0));
                    leaf.entry = leaf.control(Control::Call {
                        target,
                        arguments: vec![],
                    });
                }
                7 => {
                    let target = leaf.terms.push(Term::Constant(Scalar::Unknown));
                    let fallback = leaf.terms.push(Term::Constant(Scalar::callable(id(0))));
                    let target = leaf.terms.push(Term::CallableFallback(target, fallback));
                    leaf.entry = leaf.control(Control::Call {
                        target,
                        arguments: vec![],
                    });
                }
                8 => {
                    let wait = leaf.control(Control::Wait);
                    let condition = leaf.terms.push(Term::Constant(Scalar::Bool(false)));
                    leaf.entry = leaf.control(Control::Branch {
                        condition,
                        yes: wait,
                        no: leaf.entry,
                    });
                }
                9 => {
                    leaf.entry = usize::MAX;
                }
                _ => unreachable!(),
            }
            let proof = Certificate::new(&summaries, &opaque);
            for owner in 0..3 {
                assert_eq!(
                    proof.proves_safe(id(owner), summaries[&id(owner)].entry),
                    fault == 0,
                    "shape={shape} fault={fault} owner={owner}"
                );
            }
            assert!(proof.proves_safe(id(3), 0));
            assert!(!proof.proves_safe(id(99), 0));
            assert!(!proof.proves_safe(id(0), usize::MAX));
        }
    }
}

#[test]
fn certificate_covers_arguments_and_every_constant_candidate() {
    for shape in 0..3 {
        for order in [false, true] {
            let mut targets = vec![id(1), id(2)];
            if order {
                targets.reverse();
            }
            let mut caller = calls(targets, shape);
            let own_call = caller.entry;
            let argument_wait = caller.control(Control::Wait);
            caller.entry = caller.control(Control::Sequence(vec![argument_wait, own_call]));
            let mut summaries = HashMap::from([
                (id(0), caller),
                (id(1), Summary::new(0)),
                (id(2), Summary::new(0)),
            ]);
            let proof = Certificate::new(&summaries, &HashSet::new());
            assert!(proof.proves_safe(id(0), own_call));
            assert!(!proof.proves_safe(id(0), summaries[&id(0)].entry));
            summaries.get_mut(&id(2)).unwrap().controls[0] = Control::Wait;
            assert!(!Certificate::new(&summaries, &HashSet::new()).proves_safe(id(0), own_call));
        }
    }
    // An interned environment cannot be interpreted without its owning evaluator.
    let mut summary = Summary::new(0);
    let target = summary
        .terms
        .push(Term::Constant(Scalar::Callable(super::super::Callable {
            owner: id(1),
            captures: Some(0),
        })));
    summary.entry = summary.control(Control::Call {
        target,
        arguments: vec![],
    });
    let entry = summary.entry;
    let summaries = HashMap::from([(id(0), summary), (id(1), Summary::new(0))]);
    assert!(!Certificate::new(&summaries, &HashSet::new()).proves_safe(id(0), entry));
}

#[test]
fn certificate_work_is_linear_in_depth_and_fanout() {
    for depth in [1, 8, 32, 128] {
        for fanout in [1, 8, 32, 128] {
            for waiting in [false, true] {
                let mut summaries = HashMap::new();
                for n in 0..depth {
                    summaries.insert(id(n), calls(vec![id((n + 1) % depth)], 0));
                }
                for n in depth..depth + fanout {
                    summaries.insert(id(n), calls(vec![id(0)], 0));
                }
                if waiting {
                    summaries.get_mut(&id(0)).unwrap().controls[0] = Control::Wait;
                    summaries.get_mut(&id(0)).unwrap().entry = 0;
                }
                let proof = Certificate::new(&summaries, &HashSet::new());
                for (&owner, summary) in &summaries {
                    assert_eq!(proof.proves_safe(owner, summary.entry), !waiting);
                }
                let (nodes, edges, propagated, terms) = proof.statistics();
                assert_eq!(nodes, 2 * (depth + fanout));
                assert_eq!(edges, depth + fanout);
                assert!(propagated <= nodes);
                assert_eq!(terms, 0);
                println!(
                    "depth={depth} fanout={fanout} waiting={waiting} nodes={nodes} edges={edges} propagated={propagated}"
                );
            }
        }
    }
}

#[test]
fn constant_alias_proof_visits_each_term_once() {
    for depth in [1, 8, 32, 128, 1024] {
        for unknown in [false, true] {
            let mut caller = Summary::new(0);
            let mut target = caller.terms.push(Term::Constant(if unknown {
                Scalar::Unknown
            } else {
                Scalar::callable(id(1))
            }));
            for _ in 0..depth {
                target = caller.terms.push(Term::Local(target, false));
            }
            let fallback = caller.terms.push(Term::Constant(Scalar::callable(id(1))));
            target = caller.terms.push(Term::CallableFallback(target, fallback));
            caller.entry = caller.control(Control::Call {
                target,
                arguments: vec![],
            });
            let entry = caller.entry;
            let summaries = HashMap::from([(id(0), caller), (id(1), Summary::new(0))]);
            let proof = Certificate::new(&summaries, &HashSet::new());
            assert_eq!(proof.proves_safe(id(0), entry), !unknown);
            assert_eq!(proof.statistics().3, depth + 3);
        }
    }
}

#[test]
fn final_dynamic_choices_preserve_certainty_through_shared_unions() {
    use super::super::{Certainty, Evaluator};
    for nested in [false, true] {
        for reverse in [false, true] {
            for (targets, expected) in [
                (vec![1], Certainty::Proven),
                (vec![1, 1], Certainty::Proven),
                (vec![1, 2], Certainty::Bound),
                (vec![1, 3], Certainty::Bound),
                (vec![1, 4], Certainty::Bound),
                (vec![4], Certainty::Unknown),
            ] {
                let mut targets: Vec<_> = targets.into_iter().map(id).collect();
                if reverse {
                    targets.reverse();
                }
                let mut summaries = HashMap::new();
                for owner in 1..=4 {
                    let mut summary = Summary::new(0);
                    if owner != 2 {
                        summary.entry = summary.control(Control::Wait);
                        if owner != 4 {
                            summary.operations.insert(summary.entry, "yield".into());
                        }
                    }
                    summaries.insert(id(owner), summary);
                }
                let choice = if nested { id(5) } else { id(0) };
                summaries.insert(choice, calls(targets, 0));
                if nested {
                    summaries.insert(id(0), calls(vec![choice], 0));
                }
                let choices = HashSet::from([id(0), choice]);
                let mut evaluator = Evaluator::new(&summaries).with_dispatch_unions(&choices);
                for _ in 0..2 {
                    assert_eq!(
                        evaluator
                            .waiting_at(id(0), vec![], summaries[&id(0)].entry)
                            .unwrap()
                            .certainty,
                        expected
                    );
                }
            }
        }
    }
}
