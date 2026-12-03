use super::*;
use std::cell::RefCell;
use std::rc::Rc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Counts {
    pub polls: usize,
    pub links: usize,
    pub cancels: usize,
    pub max_work: usize,
}
thread_local! {
    static COUNTS: Cell<Counts> = const { Cell::new(Counts {
        polls: 0, links: 0, cancels: 0, max_work: 0,
    }) };
}
pub(super) fn record(update: impl FnOnce(&mut Counts)) {
    let mut counts = COUNTS.get();
    update(&mut counts);
    COUNTS.set(counts);
}

fn tree(depth: usize, width: usize, fail: bool) -> Continuation<'static, usize> {
    continuation(async move {
        let mut nodes = 1;
        if depth == 0 {
            assert!(!fail, "cancel tree");
        } else {
            for _ in 0..width {
                nodes += tree(depth - 1, width, fail).await;
            }
        }
        nodes
    })
}

#[test]
fn scheduler_counts_are_linear_for_chains_fanout_and_repeated_children() {
    for (depth, width) in [
        (0, 0),
        (16, 1),
        (64, 1),
        (256, 1),
        (3, 2),
        (3, 4),
        (3, 8),
        (1, 1024),
    ] {
        COUNTS.set(Counts::default());
        let nodes = run(tree(depth, width, false));
        let counts = COUNTS.get();
        assert_eq!(counts.polls, 2 * nodes - 1);
        assert_eq!(counts.links, 0);
        assert_eq!(counts.cancels, 0);
        assert_eq!(counts.max_work, depth + 1);
        eprintln!("depth={depth} width={width} nodes={nodes} {counts:?}");
    }
}

#[test]
fn cancellation_counts_are_linear_in_active_depth() {
    for depth in [16, 64, 256] {
        COUNTS.set(Counts::default());
        assert!(std::panic::catch_unwind(|| run(tree(depth, 4, true))).is_err());
        let counts = COUNTS.get();
        assert_eq!(counts.polls, depth + 1);
        assert_eq!(counts.links, depth);
        assert_eq!(counts.cancels, depth);
        assert_eq!(counts.max_work, depth + 1);
        assert!(CHILD.get().is_none());
        eprintln!("cancel depth={depth} {counts:?}");
    }
}

#[test]
fn nested_run_preserves_a_child_already_registered_by_outer_poll() {
    let mut child = continuation(async { 42 });
    let mut nested = false;
    let result = run(continuation(std::future::poll_fn(move |cx| {
        let result = Pin::new(&mut child).poll(cx);
        if !nested {
            nested = true;
            assert!(result.is_pending());
            assert_eq!(run(tree(2, 2, false)), 7);
        }
        result
    })));
    assert_eq!(result, 42);
    assert!(CHILD.get().is_none());
}

#[test]
fn nested_panic_preserves_a_child_already_registered_by_outer_poll() {
    let mut child = continuation(async { 42 });
    let mut nested = false;
    let result = run(continuation(std::future::poll_fn(move |cx| {
        let result = Pin::new(&mut child).poll(cx);
        if !nested {
            nested = true;
            assert!(std::panic::catch_unwind(|| run(tree(3, 1, true))).is_err());
        }
        result
    })));
    assert_eq!(result, 42);
    assert!(CHILD.get().is_none());
}

#[test]
fn a_destructor_can_run_continuations_during_cancellation() {
    struct Reenter(Rc<Cell<usize>>);
    impl Drop for Reenter {
        fn drop(&mut self) {
            self.0.set(run(tree(3, 1, false)));
        }
    }
    let observed = Rc::new(Cell::new(0));
    let dropped = observed.clone();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run(continuation(async move {
            let _guard = Reenter(dropped);
            tree(4, 1, true).await;
        }));
    }));
    assert!(result.is_err());
    assert_eq!(observed.get(), 4);
    assert!(CHILD.get().is_none());
}

#[test]
fn returned_borrows_and_non_copy_results_keep_their_lifetimes() {
    let mut value = String::from("borrowed");
    let borrowed = run(continuation(async {
        continuation(async { &mut value }).await
    }));
    borrowed.push_str(" result");
    assert_eq!(value, "borrowed result");

    struct DropCount(Rc<Cell<usize>>);
    impl Drop for DropCount {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }
    let drops = Rc::new(Cell::new(0));
    let result = run(continuation(async {
        continuation(async { DropCount(drops.clone()) }).await
    }));
    assert_eq!(drops.get(), 0);
    drop(result);
    assert_eq!(drops.get(), 1);
}

#[test]
fn unpolled_futures_drop_their_captures_without_entering_a_run() {
    struct Capture(Rc<Cell<bool>>);
    impl Drop for Capture {
        fn drop(&mut self) {
            self.0.set(true);
        }
    }
    let dropped = Rc::new(Cell::new(false));
    let capture = Capture(dropped.clone());
    let future = continuation(async move { drop(capture) });
    drop(future);
    assert!(dropped.get());
    assert!(CHILD.get().is_none());
}

#[test]
fn external_suspension_and_polling_outside_run_are_rejected() {
    assert!(std::panic::catch_unwind(|| run(continuation(std::future::pending::<()>()))).is_err());
    assert!(
        std::panic::catch_unwind(|| {
            let mut child = continuation(async { 7 });
            let _ = Pin::new(&mut child).poll(&mut Context::from_waker(Waker::noop()));
        })
        .is_err()
    );
    assert!(CHILD.get().is_none());
    assert_eq!(run(continuation(async { 42 })), 42);
}

#[test]
fn multiple_registered_children_are_rejected_before_scheduling() {
    let result = std::panic::catch_unwind(|| {
        let mut first = continuation(async { 1 });
        let mut second = continuation(async { 2 });
        run(continuation(std::future::poll_fn(move |cx| {
            assert!(Pin::new(&mut first).poll(cx).is_pending());
            let _ = Pin::new(&mut second).poll(cx);
            Poll::<()>::Pending
        })))
    });
    assert!(result.is_err());
    assert!(CHILD.get().is_none());
    assert_eq!(run(tree(2, 1, false)), 3);
}

#[test]
fn thread_local_registrations_are_independent() {
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let workers: Vec<_> = (0..2)
        .map(|id| {
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                run(continuation(async move {
                    barrier.wait();
                    continuation(async move { id }).await
                }))
            })
        })
        .collect();
    let results: Vec<_> = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect();
    assert_eq!(results, [0, 1]);
}

#[test]
fn destructors_observe_leaf_to_root_order_on_panic() {
    struct Mark(usize, Rc<RefCell<Vec<usize>>>);
    impl Drop for Mark {
        fn drop(&mut self) {
            self.1.borrow_mut().push(self.0);
        }
    }
    fn descend(depth: usize, events: Rc<RefCell<Vec<usize>>>) -> Continuation<'static, ()> {
        continuation(async move {
            let _mark = Mark(depth, events.clone());
            if depth == 0 {
                panic!("drop chain");
            }
            descend(depth - 1, events).await;
        })
    }
    let events = Rc::new(RefCell::new(Vec::new()));
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(descend(64, events.clone()));
        }))
        .is_err()
    );
    assert_eq!(*events.borrow(), (0..=64).collect::<Vec<_>>());
}
