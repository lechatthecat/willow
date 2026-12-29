use super::super::tests::check;
use super::*;

const EXTRA: &str = "
class Pair { pub left: i64; pub right: i64; pub fn write(&mut self) { self.left = 3; } }
class Holder { pub left: Pair; pub right: Pair; }
fn write(x: &mut i64) { x = 8; }
fn read(x: &i64) -> i64 { return x; }
fn pair(x: &mut i64, y: &mut i64) { x = 7; y = 9; }
fn replace(x: &mut Pair, y: Pair) -> i64 { x = y; return 0; }
fn use_value(n: i64, x: &mut i64) { x = n; }
fn early(x: &mut i64, n: i64) { x = n; }
";

const PROJECTED_LOAN_CASES: &[(&str, &str, bool)] = &[
    (
        "alias whole writer",
        "let a = new Pair(1,2); let b = a; let t = spawn write(&mut a.left); let u = spawn b.write(); t.join(); u.join();",
        true,
    ),
    (
        "same whole writer",
        "let a = new Pair(1,2); let t = spawn write(&mut a.left); let u = spawn a.write(); t.join(); u.join();",
        true,
    ),
    (
        "reverse whole writer",
        "let a = new Pair(1,2); let b = a; let t = spawn a.write(); let u = spawn write(&mut b.left); t.join(); u.join();",
        true,
    ),
    (
        "alias projected writer",
        "let a = new Pair(1,2); let b = a; let t = spawn write(&mut a.left); let u = spawn write(&mut b.left); t.join(); u.join();",
        true,
    ),
    (
        "distinct allocations",
        "let a = new Pair(1,2); let b = new Pair(3,4); let t = spawn write(&mut a.left); let u = spawn b.write(); t.join(); u.join();",
        false,
    ),
    (
        "distinct fields",
        "let a = new Pair(1,2); let b = a; let t = spawn write(&mut a.left); let u = spawn write(&mut b.right); t.join(); u.join();",
        false,
    ),
    (
        "other field local write",
        "let a = new Pair(1,2); let t = spawn write(&mut a.left); a.right = 9; t.join();",
        false,
    ),
    (
        "same field local write",
        "let a = new Pair(1,2); let b = a; let t = spawn write(&mut a.left); b.left = 9; t.join();",
        true,
    ),
    (
        "same field local read",
        "let a = new Pair(1,2); let b = a; let t = spawn write(&mut a.left); let x = b.left; t.join();",
        true,
    ),
    (
        "other field local read",
        "let a = new Pair(1,2); let t = spawn write(&mut a.left); let x = a.right; t.join();",
        false,
    ),
    (
        "shared scalar reads",
        "let a = new Pair(1,2); let b = a; let t = spawn read(&a.left); let u = spawn read(&b.left); t.join(); u.join();",
        false,
    ),
    (
        "read then write",
        "let a = new Pair(1,2); let b = a; let t = spawn read(&a.left); let u = spawn write(&mut b.left); t.join(); u.join();",
        true,
    ),
    (
        "write then read",
        "let a = new Pair(1,2); let b = a; let t = spawn write(&mut a.left); let u = spawn read(&b.left); t.join(); u.join();",
        true,
    ),
    (
        "read and local read",
        "let a = new Pair(1,2); let b = a; let t = spawn read(&a.left); let x = b.left; t.join();",
        false,
    ),
    (
        "joined alias use",
        "let a = new Pair(1,2); let b = a; let t = spawn write(&mut a.left); t.join(); b.write();",
        false,
    ),
    (
        "task alias join",
        "let a = new Pair(1,2); let t = spawn write(&mut a.left); let u = t; u.join(); a.write();",
        false,
    ),
    (
        "conditional join",
        "let a = new Pair(1,2); let b = a; let t = spawn write(&mut a.left); if a.right == 2 { t.join(); } b.write();",
        true,
    ),
    (
        "cancel is not join",
        "let a = new Pair(1,2); let b = a; let t = spawn write(&mut a.left); t.cancel(); b.write();",
        true,
    ),
    (
        "distinct indices",
        "let a = [1,2]; let b = a; let t = spawn write(&mut a[0]); let u = spawn write(&mut b[1]); t.join(); u.join();",
        false,
    ),
    (
        "same index aliases",
        "let a = [1,2]; let b = a; let t = spawn write(&mut a[0]); let u = spawn write(&mut b[0]); t.join(); u.join();",
        true,
    ),
    (
        "index local write",
        "let a = [1,2]; let b = a; let t = spawn write(&mut a[0]); b[0] = 9; t.join();",
        true,
    ),
    (
        "other index local write",
        "let a = [1,2]; let t = spawn write(&mut a[0]); a[1] = 9; t.join();",
        false,
    ),
    (
        "unknown index",
        "let a = [1,2]; let b = a; let i = 1; let t = spawn write(&mut a[0]); let u = spawn write(&mut b[i]); t.join(); u.join();",
        true,
    ),
    (
        "structural mutation",
        "let a = [1,2]; let b = a; let t = spawn write(&mut a[0]); b.push(3); t.join();",
        true,
    ),
    (
        "structural shrink",
        "let a = [1,2]; let b = a; let t = spawn read(&a[0]); b.pop(); t.join();",
        true,
    ),
    (
        "later argument replacement",
        "let mut a = new Pair(1,2); let b = new Pair(3,4); let t = spawn early(&mut a.left, replace(&mut a,b)); let u = spawn b.write(); t.join(); u.join();",
        false,
    ),
    (
        "earlier argument replacement",
        "let mut a = new Pair(1,2); let b = new Pair(3,4); let t = spawn use_value(replace(&mut a,b), &mut a.left); let u = spawn b.write(); t.join(); u.join();",
        true,
    ),
    (
        "replaced owner",
        "let mut a = new Pair(1,2); let b = new Pair(3,4); replace(&mut a,b); let t = spawn write(&mut a.left); let u = spawn b.write(); t.join(); u.join();",
        true,
    ),
    (
        "contained aliases",
        "let a = new Pair(1,2); let h = new Holder(a,a); let t = spawn write(&mut h.left.left); let u = spawn write(&mut a.left); t.join(); u.join();",
        true,
    ),
    (
        "contained disjoint leaves",
        "let a = new Pair(1,2); let h = new Holder(a,a); let t = spawn write(&mut h.left.left); let u = spawn write(&mut a.right); t.join(); u.join();",
        false,
    ),
    (
        "nested straight join",
        "let a = new Pair(1,2); let t = spawn write(&mut a.left); { t.join(); } a.write();",
        false,
    ),
    (
        "scope completion",
        "let a = new Pair(1,2); let s = TaskScope::new(); s.add(spawn write(&mut a.left)); s.finish().join(); a.write();",
        false,
    ),
    (
        "child scope completion",
        "let a = new Pair(1,2); let s = TaskScope::new(); let c = s.child(); c.add(spawn write(&mut a.left)); s.finish().join(); a.write();",
        false,
    ),
    (
        "scope cancellation",
        "let a = new Pair(1,2); let s = TaskScope::new(); s.add(spawn write(&mut a.left)); s.cancel(); a.write();",
        true,
    ),
    (
        "recovered panic before join",
        "let a = new Pair(1,2); { defer { let info = recover(); } let t = spawn write(&mut a.left); panic(\"stop\"); t.join(); } a.write();",
        true,
    ),
    (
        "recovered panic after join",
        "let a = new Pair(1,2); { defer { let info = recover(); } let t = spawn write(&mut a.left); t.join(); panic(\"stop\"); } a.write();",
        false,
    ),
    (
        "defer task",
        "let a = new Pair(1,2); defer { let t = spawn write(&mut a.left); t.join(); }",
        true,
    ),
    (
        "fresh loop owner",
        "for i in 0..3 { let a = new Pair(i,2); let t = spawn write(&mut a.left); t.join(); }",
        false,
    ),
    (
        "outer loop owner",
        "let a = new Pair(1,2); for i in 0..3 { let t = spawn write(&mut a.left); t.join(); }",
        true,
    ),
    (
        "independent index computation",
        "let a = new Pair(0,1); let b = [1,2]; let t = spawn write(&mut a.left); let u = spawn write(&mut b[a.left]); t.join(); u.join();",
        true,
    ),
    (
        "independent nested reference call",
        "let a = new Pair(0,1); let b = [1,2]; let t = spawn write(&mut a.left); let u = spawn write(&mut b[read(&a.left)]); t.join(); u.join();",
        true,
    ),
    (
        "replace contained owner",
        "let a = new Pair(1,2); let h = new Holder(a,a); let t = spawn write(&mut h.left.left); h.right = new Pair(3,4); t.join();",
        true,
    ),
    (
        "known snapshot before new binding",
        "let mut a = new Pair(1,2); let b = a; let t = spawn write(&mut a.left); a = new Pair(3,4); a.write(); t.join(); b.write();",
        false,
    ),
    (
        "unknown use while projected loan live",
        "let a = new Pair(1,2); let mut b = new Pair(3,4); let t = spawn write(&mut a.left); replace(&mut b,a); b.write(); t.join();",
        true,
    ),
    (
        "same task distinct places",
        "let a = new Pair(1,2); let t = spawn pair(&mut a.left,&mut a.right); t.join(); a.write();",
        false,
    ),
    (
        "other task after multiple captures",
        "let a = new Pair(1,2); let b = a; let t = spawn pair(&mut a.left,&mut a.right); let u = spawn write(&mut b.right); t.join(); u.join();",
        true,
    ),
];

#[test]
fn projected_task_loans_preserve_aliases_and_disjoint_scalar_places() {
    let mut failures = Vec::new();
    for &(name, body, bad) in PROJECTED_LOAN_CASES {
        let errors = check(body, EXTRA);
        if errors.iter().any(|error| error.code == ErrorCode::E2408) != bad
            || (!bad && !errors.is_empty())
        {
            failures.push(format!("{name}: {errors:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn projected_active_witness_ignores_only_the_current_task() {
    let span = Span::dummy();
    let ranges = [
        Range {
            root: 0,
            task: 1,
            start: 0,
            end: 3,
            span,
            elsewhere: false,
            access: Access::whole(false),
        },
        Range {
            root: 0,
            task: 1,
            start: 0,
            end: 7,
            span,
            elsewhere: false,
            access: Access::whole(false),
        },
        Range {
            root: 0,
            task: 2,
            start: 1,
            end: 9,
            span,
            elsewhere: false,
            access: Access::whole(false),
        },
    ];
    let mut active = Component::default();
    for (id, range) in ranges.iter().enumerate() {
        active.update(id, range, true);
    }
    assert_eq!(active.witness(Access::whole(false), Some(1)), Some(2));
    active.update(0, &ranges[0], false);
    assert_eq!(active.witness(Access::whole(false), None), Some(1));
    active.update(1, &ranges[1], false);
    assert_eq!(active.witness(Access::whole(false), None), Some(2));
    assert_eq!(active.witness(Access::whole(false), Some(2)), None);
}

#[test]
fn projected_task_loans_scale_by_depth_and_fanout() {
    use std::fmt::Write;
    for depth in [false, true] {
        for n in [16, 64, 256] {
            let mut extra = String::from(EXTRA);
            let mut body = String::from("let base = new Pair(1,2); ");
            if depth {
                for i in 0..n {
                    let child = if i == 0 {
                        "Pair".to_owned()
                    } else {
                        format!("Layer{}", i - 1)
                    };
                    let value = if i == 0 {
                        "base".to_owned()
                    } else {
                        format!("v{}", i - 1)
                    };
                    write!(extra, "class Layer{i} {{ pub child: {child}; }} ").unwrap();
                    write!(body, "let v{i} = new Layer{i}({value}); ").unwrap();
                }
                write!(
                    body,
                    "let t = spawn write(&mut v{}.{}left); t.join();",
                    n - 1,
                    "child.".repeat(n)
                )
                .unwrap();
            } else {
                for i in 0..n {
                    write!(
                        body,
                        "let v{i} = new Pair(1,2); let t{i} = spawn write(&mut v{i}.left); "
                    )
                    .unwrap();
                }
                for i in 0..n {
                    write!(body, "t{i}.join(); ").unwrap();
                }
            }
            WORK.with(|work| work.set((0, 0, 0)));
            let errors = check(&body, &extra);
            assert!(errors.is_empty(), "depth={depth} n={n}: {errors:?}");
            let (events, navigation, loans) = WORK.with(std::cell::Cell::get);
            let (ticks, nodes, roots) = COUNTS.with(std::cell::Cell::get);
            eprintln!(
                "projected depth={depth} n={n} events={events} navigation={navigation} loans={loans} ticks={ticks} nodes={nodes} root_steps={roots}"
            );
            assert!(events > 0 && events <= 20 * n + 100);
            assert!(navigation > 0 && navigation <= 4 * n + 10);
            assert_eq!(loans, if depth { 1 } else { n });
            assert!(ticks <= 80 * n + 100 && nodes <= 20 * n + 100 && roots <= 300 * n + 200);
        }
    }
}

#[test]
fn projected_task_loans_merge_possible_borrowed_aliases() {
    for (signature, body, bad) in [
        (
            "a: &mut Pair, b: &mut Pair",
            "let t = spawn write(&mut a.left); let u = spawn write(&mut b.left); t.join(); u.join();",
            true,
        ),
        (
            "a: &mut Pair, b: &mut Pair",
            "let t = spawn write(&mut a.left); let u = spawn write(&mut b.right); t.join(); u.join();",
            false,
        ),
        (
            "a: Pair, b: Pair",
            "let t = spawn read(&a.left); let u = spawn read(&b.left); t.join(); u.join();",
            false,
        ),
        (
            "a: &mut Pair, b: Pair",
            "let t = spawn write(&mut a.left); let u = spawn read(&b.left); t.join(); u.join();",
            true,
        ),
    ] {
        let errors = check(
            "",
            &format!("{EXTRA} fn borrowed({signature}) {{ {body} }}"),
        );
        assert_eq!(
            errors.iter().any(|e| e.code == ErrorCode::E2408),
            bad,
            "{signature}: {errors:?}"
        );
        if !bad {
            assert!(errors.is_empty(), "{signature}: {errors:?}");
        }
    }
}
