use super::*;

#[test]
fn constructor_capture_visits_each_sibling_once() {
    for count in [16, 64, 256] {
        let key = (UnitId::ENTRY, FunctionId::free("constructor_group"));
        let members: HashSet<_> = (0..count).map(|_| BodyId::fresh()).collect();
        let groups = HashMap::from([(key, members.clone())]);
        let roots: Vec<_> = (0..count)
            .map(|member| Root {
                item: 0,
                kind: RootKind::Constructor(member),
                span: Span::dummy(),
                key,
            })
            .collect();
        let visited: Vec<_> = constructor_capture_siblings(roots.iter(), &groups).collect();
        assert_eq!(visited.len(), count);
        assert_eq!(visited.into_iter().collect::<HashSet<_>>(), members);
        assert_eq!(
            constructor_capture_siblings(roots[..1].iter(), &groups).count(),
            count
        );
        assert_eq!(
            constructor_capture_siblings(roots[..0].iter(), &groups).count(),
            0
        );
    }
}

#[test]
fn snapshot_contexts_keep_interleaved_revisions_and_clone_lifetimes_independent() {
    let state = VerificationSnapshotState {
        metadata: Some(Arc::new(Snapshot {
            edit_context: None,
            version: 1,
            compiler: String::new(),
            compatibility: String::new(),
            workspace: String::new(),
            revision: String::new(),
            sources: BTreeMap::new(),
            functions: vec![],
            semantic: SemanticFacts::default(),
        })),
        ..Default::default()
    };
    for count in [16, 64, 256] {
        let first = state.capture_scope();
        let second = state.capture_scope();
        let shared = first.clone();
        let weak = Rc::downgrade(first.plan.as_ref().unwrap());
        for index in 0..count {
            first.record_annotation_start(UnitId::ENTRY, index);
            second.record_annotation_start(UnitId::ENTRY, count + index);
            assert_eq!(
                shared.plan.as_ref().unwrap().borrow().annotation_starts[&UnitId::ENTRY],
                index
            );
            assert_eq!(
                second.plan.as_ref().unwrap().borrow().annotation_starts[&UnitId::ENTRY],
                count + index
            );
        }
        drop(first);
        assert!(weak.upgrade().is_some());
        drop(shared);
        assert!(weak.upgrade().is_none());
        assert_eq!(
            second
                .plan
                .as_ref()
                .unwrap()
                .borrow()
                .annotation_starts
                .len(),
            1
        );
    }
    let disabled = VerificationSnapshotState::default().capture_scope();
    disabled.record_annotation_start(UnitId::ENTRY, usize::MAX);
    assert!(disabled.plan.is_none());
}
