use super::*;

fn session(name: &str, body: &str) -> (QuerySession, usize) {
    let directory = std::env::temp_dir().join(format!(
        "willow-spawn-evidence-{name}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("main.wi");
    std::fs::write(
        &path,
        format!(
            "fn worker() {{ let xs = [1, 2]; sleep(1); }} fn caller() {{ {body} }} fn main() {{}}"
        ),
    )
    .unwrap();
    let snapshot = crate::CompilerSession::new(
        path.to_str().unwrap(),
        "",
        &crate::CompilerOptions::debug(),
        None,
    )
    .analysis_with_emitter(&mut crate::diagnostics::HumanEmitter)
    .unwrap();
    std::fs::remove_dir_all(directory).unwrap();
    let root = snapshot
        .functions
        .iter()
        .position(|f| f.name == "caller")
        .unwrap();
    (QuerySession::new(snapshot).unwrap(), root)
}

#[test]
fn explicit_spawn_marks_child_evidence_without_child_suspension() {
    let (session, root) = session("explicit", "let t = spawn worker(); yield();");
    assert!(session.snapshot.semantic.async_functions.is_empty());
    let mut walk = EffectWalk::new(&session, root);
    walk.run();
    let allocation = &walk.evidence[&RuntimeEffects::MAY_ALLOCATE.bits()];
    let route = allocation.task_relationship.as_ref().unwrap();
    assert!(matches!(route.kind, TaskKind::Spawn));
    assert!(route.location.is_some());
    assert!(!walk.suspension_sites.is_empty());
    assert_eq!(walk.child_suspension_sites.len(), 1);
    assert!(walk.child_suspension_sites[0].task_relationship.is_some());
    assert!(walk.suspension_sites.iter().all(|site| {
        site.task_relationship
            .as_ref()
            .is_some_and(|route| matches!(route.kind, TaskKind::Await) && route.target.is_none())
    }));
}

#[test]
fn child_wait_evidence_survives_without_parent_wait_capability() {
    let (mut session, root) = session("child-only", "let t = spawn worker();");
    let function = session.snapshot.functions[root].id.clone();
    assert_eq!(
        session.snapshot.functions[root].runtime_effects & RuntimeEffects::MAY_SUSPEND.bits(),
        0
    );
    let mut walk = EffectWalk::new(&session, root);
    walk.run();
    assert!(walk.suspension_sites.is_empty());
    assert_eq!(walk.child_suspension_sites.len(), 1);
    assert!(!walk.complete_missing_witnesses(0));
    let result = session.effects(&function);
    let QueryData::Effects(effects) = result.data else {
        panic!("effects result");
    };
    assert_eq!(
        effects.bounds.unwrap().runtime & RuntimeEffects::MAY_SUSPEND.bits(),
        0
    );
    let child: Vec<_> = effects
        .effect_evidence
        .unwrap()
        .into_iter()
        .filter(|fact| fact.effect == RuntimeEffects::MAY_SUSPEND.bits())
        .collect();
    assert_eq!(child.len(), 1);
    assert!(matches!(
        child[0].task_relationship.as_ref().unwrap().kind,
        TaskKind::Spawn
    ));

    // A conservative parent wait bound still needs a parent witness;
    // child evidence cannot accidentally satisfy that obligation.
    session.snapshot.functions[root].runtime_effects |= RuntimeEffects::MAY_SUSPEND.bits();
    let mut walk = EffectWalk::new(&session, root);
    walk.run();
    assert!(walk.complete_missing_witnesses(0));
    assert_eq!(
        walk.evidence[&RuntimeEffects::MAY_SUSPEND.bits()].status,
        Some(EvidenceStatus::MissingWitness)
    );
}

#[test]
fn mixed_spawn_and_ordinary_sites_keep_ordinary_evidence() {
    for (name, body) in [
        ("ordinary-first", "worker(); let t = spawn worker();"),
        ("spawn-first", "let t = spawn worker(); worker();"),
        (
            "indirect-ordinary",
            "let f = worker; let t = spawn worker(); f();",
        ),
    ] {
        let (session, root) = session(name, body);
        let mut walk = EffectWalk::new(&session, root);
        walk.run();
        assert!(!walk.suspension_sites.is_empty(), "{name}");
        assert!(
            walk.suspension_sites
                .iter()
                .all(|site| if name == "indirect-ordinary" {
                    // Caller-supplied code cites the indirect site rather
                    // than attributing its internal wait to this task.
                    site.task_relationship.is_none()
                } else {
                    site.task_relationship.as_ref().is_some_and(|route| {
                        matches!(route.kind, TaskKind::Await) && route.target.is_none()
                    })
                }),
            "{name}"
        );
    }
}
