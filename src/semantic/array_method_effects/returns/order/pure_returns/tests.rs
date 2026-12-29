use super::*;

fn selector(parameters: usize, panic: bool) -> Program {
    let mut steps = vec![
        Step::Control(Boundary::Enter),
        Step::Control(Boundary::Fork),
        Step::Control(Boundary::Arm),
        Step::Control(Boundary::Join),
    ];
    if panic {
        steps.push(Step::Control(Boundary::Panic));
    }
    steps.push(Step::Exit(None));
    steps.push(Step::Control(Boundary::Leave));
    Program {
        nodes: (0..parameters).map(Node::Parameter).collect(),
        exits: (0..parameters).collect(),
        steps,
        binding_stable: true,
        ..Default::default()
    }
}

#[test]
fn pure_return_unions_share_formals_and_keep_capture_and_panic_positions() {
    for parameters in [1, 4, 16] {
        for calls in [1, 4, 16] {
            for panic in [false, true] {
                let mut caller = Program::default();
                let mut captures = Vec::new();
                for _ in 0..calls {
                    let args: Vec<_> = (0..parameters)
                        .map(|p| {
                            let id = caller.nodes.len();
                            caller.nodes.push(Node::Parameter(p));
                            id
                        })
                        .collect();
                    let id = caller.nodes.len();
                    caller.nodes.push(Node::Call(0, args));
                    caller.steps.push(Step::Eval(id));
                    captures.push(id);
                }
                let value = caller.nodes.len();
                caller.nodes.push(Node::Plain);
                caller.closures.push(Closure {
                    value,
                    body: 2,
                    captures,
                });
                caller.exits.push(value);
                let mut programs = vec![selector(parameters, panic), caller, Program::default()];
                INPUT_WORK.set(0);
                OUTPUT_SIZE.set(0);
                normalize(&mut programs);
                let caller = &programs[1];
                assert_eq!(caller.closures.len(), 1);
                assert_eq!(caller.closures[0].body, 2);
                assert_eq!(caller.closures[0].value, caller.exits[0]);
                assert_eq!(caller.closures[0].captures.len(), calls);
                let roots: HashSet<_> = caller.closures[0]
                    .captures
                    .iter()
                    .map(|id| {
                        let Node::Join(values) = &caller.nodes[*id] else {
                            panic!("capture alias")
                        };
                        assert_eq!(values.len(), 1);
                        values[0]
                    })
                    .collect();
                assert_eq!(roots.len(), 1);
                let Node::Join(inputs) = &caller.nodes[*roots.iter().next().expect("one union")]
                else {
                    panic!("shared union")
                };
                assert_eq!(inputs.len(), parameters);
                assert_eq!(
                    caller.steps,
                    vec![Step::Control(Boundary::Panic); if panic { calls } else { 0 }]
                );
                assert!(INPUT_WORK.get() <= 8 * (parameters + 1) * (calls + 1));
                assert!(OUTPUT_SIZE.get() <= 8 * (parameters + calls + 1));
            }
        }
    }
}

#[test]
fn pure_return_certificates_reject_effectful_and_unresolved_dependencies() {
    let mut cases = Vec::new();
    for node in [
        Node::Unknown,
        Node::External,
        Node::Diverge,
        Node::Site(false, vec![]),
        Node::Select(0, Role::Any),
        Node::Call(0, vec![]),
    ] {
        let mut body = selector(1, false);
        body.nodes.push(node);
        // A discarded Eval still has to be pure.
        body.steps.insert(0, Step::Eval(1));
        cases.push(body);
    }
    for boundary in [
        Boundary::While,
        Boundary::Repeat,
        Boundary::Guard,
        Boundary::Register,
        Boundary::RegisterRecovery,
        Boundary::Cleanup,
        Boundary::Resume,
        Boundary::Enter,
        Boundary::Leave,
    ] {
        let mut body = selector(1, false);
        body.steps.insert(0, Step::Control(boundary));
        cases.push(body);
    }
    for step in [
        Step::Write(0, Role::Any, 0, None),
        Step::Writable(0),
        Step::CallEdge(0),
        Step::Invoke(0, vec![], 0, vec![]),
    ] {
        let mut body = selector(1, false);
        body.steps.insert(0, step);
        cases.push(body);
    }
    let mut body = selector(1, false);
    body.binding_stable = false;
    cases.push(body);
    let mut body = selector(1, false);
    body.borrowed_parameters.insert(0, Span::dummy());
    cases.push(body);
    let mut body = selector(1, false);
    body.inferred_parameters.insert(0);
    cases.push(body);
    let mut body = selector(1, false);
    body.nodes[0] = Node::Join(vec![0]);
    cases.push(body);
    let mut body = selector(1, false);
    body.nodes[0] = Node::Join(vec![99]);
    cases.push(body);
    for body in cases {
        assert!(Pure::collect(&body).is_none(), "{body:?}");
    }
}

#[test]
fn pure_return_frame_boundaries_preserve_nested_returns_and_panics() {
    for depth in [0, 1, 4, 16] {
        for panic in [false, true] {
            let mut body = selector(2, panic);
            for _ in 0..depth {
                body.steps.insert(0, Step::Control(Boundary::Enter));
                body.steps.push(Step::Control(Boundary::Leave));
            }
            let summary = Pure::collect(&body).expect("balanced pure frames");
            assert_eq!(summary.parameters, vec![0, 1]);
            assert_eq!(summary.panic, panic);
            let mut missing = body.clone();
            missing.steps.pop();
            assert!(Pure::collect(&missing).is_none());
            body.steps.insert(0, Step::Control(Boundary::Leave));
            assert!(Pure::collect(&body).is_none());
        }
    }
}

#[test]
fn pure_return_unions_keep_distinct_actuals_missing_formals_and_repeated_evaluations() {
    for panic in [false, true] {
        let caller = Program {
            nodes: vec![
                Node::Parameter(0),
                Node::Parameter(1),
                Node::Call(0, vec![0]),
                Node::Call(0, vec![1]),
                Node::Call(0, vec![]),
            ],
            exits: vec![2, 3, 4],
            steps: vec![Step::Eval(2), Step::Eval(3), Step::Eval(2), Step::Eval(4)],
            ..Default::default()
        };
        let mut programs = vec![selector(1, panic), caller];
        normalize(&mut programs);
        let body = &programs[1];
        assert_ne!(body.nodes[body.exits[0]], body.nodes[body.exits[1]]);
        assert!(matches!(&body.nodes[body.exits[2]], Node::Call(0, args) if args.is_empty()));
        assert_eq!(
            body.steps
                .iter()
                .filter(|s| **s == Step::Control(Boundary::Panic))
                .count(),
            if panic { 3 } else { 0 }
        );
    }
}
