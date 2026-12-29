use super::*;
use crate::{lexer::Lexer, parser::Parser};

pub(super) fn check(body: &str, extra: &str) -> Vec<Diagnostic> {
    let source = format!(
        "import std::collections::Array; import std::collections::Map; class Box {{ pub n: i64; pub fn set(&mut self, n: i64) {{ self.n = n; }} }} {extra} fn main() {{ {body} }}"
    );
    let (program, errors) = Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
    assert!(errors.is_empty(), "{source}: {errors:?}");
    let mut checker = TypeChecker::new();
    checker.set_enforce_send_sync(true);
    checker.check_program(&program);
    checker
        .errors
        .into_iter()
        .filter(|d| d.severity == Severity::Error)
        .collect()
}

#[test]
fn structured_ownership_reasons_preserve_help_categories() {
    for (reason, help) in [
        (
            OwnershipReason::LoanBorrowed,
            "parameters, fields, globals and results of calls to functions without `@sending` are borrowed; lend a local literal, a `new` value or a `@sending` call result instead, or use FrozenArray/FrozenMap for snapshots or Mutex<Array<T>>/Mutex<Map<K, V>> for shared mutation",
        ),
        (
            OwnershipReason::LoanLoop,
            "create the value inside the loop body so each iteration lends its own value, or share it through Mutex",
        ),
        (
            OwnershipReason::LoanConditionalJoin,
            "join before the lending block exits, directly or in a nested straight-line block, or stop using the value after the call",
        ),
        (OwnershipReason::LoanDefer, "start the task outside `defer`"),
        (
            OwnershipReason::LoanProtected,
            "keep protected references inside the lock, or copy Sync data out of it",
        ),
    ] {
        assert_eq!(loan_help(reason), help);
    }
    for reason in [
        OwnershipReason::LoanUnjoined,
        OwnershipReason::AccessTransferred,
        OwnershipReason::LoanUnknownCallee,
        OwnershipReason::LoanUnknownIdentity,
        OwnershipReason::LoanTransferred,
        OwnershipReason::LoanEscaped,
        OwnershipReason::LoanUnsupported,
        OwnershipReason::LoanOutstanding,
    ] {
        assert_eq!(
            loan_help(reason),
            "join the task before using the value or its aliases again; use FrozenArray/FrozenMap for snapshots or Mutex<Array<T>>/Mutex<Map<K, V>> for shared mutation"
        );
    }
    for (reason, protected) in [
        (OwnershipReason::ProtectedUse, true),
        (OwnershipReason::ProtectedStore, true),
        (OwnershipReason::ProtectedEscape, true),
        (OwnershipReason::TransferBorrowed, false),
        (OwnershipReason::TransferEscaped, false),
    ] {
        assert_eq!(reason.is_protected_escape(), protected);
    }
}

#[test]
fn task_loans_accept_owned_and_reject_alias_hazards() {
    let extra = "fn take(a: Array<i64>) { let observed = a[0]; sleep(0); } fn pair(a: Array<i64>, b: Array<i64>) { let observed = a[0] + b[0]; } fn opaque(a: Array<i64>) { let retained = || a[0]; } class Holder { pub a: Array<i64>; }";
    for (name, body, bad) in [
        (
            "immediate",
            "let a = [1]; (spawn take(a)).join(); println(a[0]);",
            false,
        ),
        ("temporary", "(spawn take([1])).join();", false),
        (
            "multiple arguments",
            "let a = [1]; let b = [2]; pair(a, b); println(a[0]); println(b[0]);",
            false,
        ),
        (
            "same task aliases",
            "let a = [1]; pair(a, a); println(a[0]);",
            false,
        ),
        (
            "parallel",
            "let a = [1]; let b = [2]; let t = spawn take(a); let u = spawn take(b); t.join(); println(a[0]); u.join(); println(b[0]);",
            false,
        ),
        (
            "alias restored",
            "let a = [1]; let b = a; let t = spawn take(a); t.join(); println(b[0]);",
            false,
        ),
        (
            "task alias",
            "let a = [1]; let t = spawn take(a); let u = t; u.join(); println(a[0]);",
            false,
        ),
        (
            "repeat",
            "let a = [1]; (spawn take(a)).join(); (spawn take(a)).join(); println(a[0]);",
            false,
        ),
        (
            "detached move",
            "let a = [1]; let t = spawn take(a);",
            false,
        ),
        (
            "early read",
            "let a = [1]; let t = spawn take(a); println(a[0]); t.join();",
            true,
        ),
        (
            "early write",
            "let a = [1]; let t = spawn take(a); a[0] = 2; t.join();",
            true,
        ),
        (
            "early alias",
            "let a = [1]; let b = a; let t = spawn take(a); println(b[0]); t.join();",
            true,
        ),
        (
            "shared readers",
            "let a = [1]; let t = spawn take(a); let u = spawn take(a); t.join(); u.join();",
            false,
        ),
        (
            "wrong join",
            "let a = [1]; let b = [2]; let t = spawn take(a); let u = spawn take(b); u.join(); println(a[0]); t.join();",
            true,
        ),
        (
            "escaped before",
            "let a = [1]; opaque(a); (spawn take(a)).join();",
            true,
        ),
        (
            "opaque during",
            "let a = [1]; let t = spawn take(a); opaque(a); t.join();",
            true,
        ),
        (
            "mutex before",
            "let a = [1]; let m = Mutex::new(a); (spawn take(a)).join();",
            true,
        ),
        (
            "mutex during",
            "let a = [1]; let t = spawn take(a); let m = Mutex::new(a); t.join();",
            true,
        ),
        (
            "field",
            "let h = new Holder([1]); (spawn take(h.a)).join();",
            false,
        ),
        (
            "contained alias",
            "let a = [1]; let h = new Holder(a); (spawn take(a)).join();",
            false,
        ),
        (
            "conditional join",
            "let a = [1]; let t = spawn take(a); let flag = true; if flag { t.join(); } println(a[0]);",
            true,
        ),
        (
            "conditional loan",
            "let a = [1]; if true { (spawn take(a)).join(); }",
            false,
        ),
        (
            "loop loan",
            "let a = [1]; while false { (spawn take(a)).join(); }",
            true,
        ),
        (
            "deferred alias",
            "let a = [1]; defer { println(a[0]); } let t = spawn take(a); t.join();",
            true,
        ),
        (
            "captured alias",
            "let a = [1]; let f: fn() -> i64 = || a[0]; (spawn take(a)).join();",
            true,
        ),
        (
            "task reassigned",
            "let a = [1]; let mut t = spawn take(a); t = spawn take([2]); t.join(); println(a[0]);",
            true,
        ),
    ] {
        let errors = check(body, extra);
        assert_eq!(!errors.is_empty(), bad, "{name}: {errors:?}");
        if bad {
            assert!(
                errors
                    .iter()
                    .any(|e| matches!(e.code, ErrorCode::E2402 | ErrorCode::E2408)),
                "{name}: {errors:?}"
            );
        }
    }
}

#[test]
fn task_loans_borrowed_arguments_cannot_escape() {
    for body in [
        "let m = Mutex::new(a);",
        "let c: Channel<Array<i64>> = Channel::new(); c.send(a);",
        "let c = BlockingCell::new(a);",
        "opaque(a);",
        "let h = new Holder(a); opaque(h.a);",
        "let f: fn() -> i64 = || a[0];",
        "return a;",
    ] {
        let extra = format!(
            "class Holder {{ pub a: Array<i64>; }} fn opaque(a: Array<i64>) {{ let retained = || a[0]; }} fn take(a: Array<i64>) {{}} fn leak(a: Array<i64>) -> Array<i64> {{ {body} return [1]; }}"
        );
        let errors = check("let task = spawn leak([1]); task.join();", &extra);
        assert!(
            errors
                .iter()
                .any(|e| matches!(e.code, ErrorCode::E2402 | ErrorCode::E2408)
                    && !e.message.starts_with("the result of a spawned task")),
            "{body}: {errors:?}"
        );
    }
    // A read-only array parameter may be lent to a joined reader task.
    let errors = check(
        "let task = spawn leak([1]); task.join();",
        "fn take(a: Array<i64>) {} fn leak(a: Array<i64>) -> Array<i64> { let t = spawn take(a); t.join(); return [1]; }",
    );
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn task_loans_later_argument_permanent_transfer() {
    let extra = "fn take(a: Array<i64>, m: Mutex<Array<i64>>) {} fn one(a: Array<i64>) {}";
    for body in [
        "let a = [1]; let t = spawn take(a, Mutex::new(a)); t.join();",
        "let a = [1]; let alias = a; (spawn take(alias, Mutex::new(a))).join();",
        "let a = [1]; let alias = a; (spawn take(a, Mutex::new(alias))).join();",
    ] {
        let errors = check(body, extra);
        assert!(
            errors
                .iter()
                .any(|e| e.code == ErrorCode::E2408
                    && e.message.contains("after permanent transfer")),
            "{body}: {errors:?}"
        );
    }
    // An ordinary call runs `take` in the current task: no task loan, but
    // the permanent transfer into the mutex still rejects the alias.
    for body in [
        "let a = [1]; let alias = a; take(alias, Mutex::new(a));",
        "let a = [1]; let alias = a; take(a, Mutex::new(alias));",
    ] {
        let errors = check(body, extra);
        assert!(
            errors
                .iter()
                .any(|e| matches!(e.code, ErrorCode::E2402 | ErrorCode::E2408)),
            "{body}: {errors:?}"
        );
    }
    for body in [
        "let a = [1]; let b = [2]; (spawn take(a, Mutex::new(b))).join(); println(a[0]);",
        "let a = [1]; (spawn one(a)).join(); let m = Mutex::new(a);",
        "let a = [1]; let b = [2]; take(a, Mutex::new(b)); println(a[0]);",
        "let a = [1]; one(a); let m = Mutex::new(a);",
    ] {
        let errors = check(body, extra);
        assert!(errors.is_empty(), "{body}: {errors:?}");
    }
}

#[test]
fn ordinary_nonretaining_calls_are_uses_not_loans_or_escapes() {
    // `one(x)` runs in the current task and its body retains nothing.
    // The value is free again when the call returns. Borrowed and escaped
    // values need no cross-task loan proof for an ordinary call.
    let extra = "class Bin { pub a: Array<i64>; pub fn bump(&mut self) { self.a[0] = 2; } } fn one(a: Array<i64>) {} fn fwd(a: Array<i64>) { one(a); one(a); } fn sone(a: Array<i64>) { let retained = || a[0]; } fn plain() -> Array<i64> { return [1]; }";
    for body in [
        "let a = [1]; one(a); println(a[0]); one(a);",
        "let a = [1]; one(a); let m = Mutex::new(a);",
        "let a = [1]; one(a); let t = spawn one(a); t.join();",
        "let a = [1]; for i in 0..2 { one(a); }",
        "let d = plain(); one(d);",
        "let a = [1]; let h: Array<Array<i64>> = []; h.push(a); one(a);",
        "let a = [1]; let alias = a; one(a); println(alias[0]);",
        "let b = new Bin([1]); b.bump(); let t = spawn b.bump(); t.join();",
        "fwd([1]);",
    ] {
        let errors = check(body, extra);
        assert!(errors.is_empty(), "{body}: {errors:?}");
    }
    // Spawn checks and genuinely retaining calls still reject unsafe aliases.
    for body in [
        "let a = [1]; sone(a); let t = spawn one(a); t.join();",
        "let d = plain(); let t = spawn one(d); t.join();",
        "let a = [1]; let t = spawn one(a); one(a); t.join();",
        "let a = [1]; for i in 0..2 { let t = spawn one(a); t.join(); }",
    ] {
        let errors = check(body, extra);
        assert!(
            errors.iter().any(|e| e.code == ErrorCode::E2408),
            "{body}: {errors:?}"
        );
    }
}

#[test]
fn ordinary_call_escape_proofs_are_order_independent_and_transitive() {
    for retain in [false, true] {
        let leaf = if retain {
            "fn leaf(a: Array<i64>) { let saved = || a[0]; }"
        } else {
            "fn leaf(a: Array<i64>) { println(a.len()); }"
        };
        for reversed in [false, true] {
            let relay = "fn relay(a: Array<i64>) { leaf(a); }";
            let extra = if reversed {
                format!("{relay} {leaf}")
            } else {
                format!("{leaf} {relay}")
            };
            for boundary in [
                "let m = Mutex::new(a);",
                "let task = spawn take(a); task.join();",
            ] {
                let body = format!("let a = [1]; relay(a); {boundary}");
                let errors = check(
                    &body,
                    &format!("{extra} fn take(a: Array<i64>) {{ println(a[0]); }}"),
                );
                assert_eq!(
                    !errors.is_empty(),
                    retain,
                    "retain={retain}, reverse={reversed}, {boundary}: {errors:?}"
                );
                assert!(
                    errors
                        .iter()
                        .all(|error| matches!(error.code, ErrorCode::E2402 | ErrorCode::E2408)),
                    "{errors:?}"
                );
            }
        }
    }
    // A function value without a resolved target must remain conservative.
    let errors = check(
        "let a = [1]; relay(a, keep); let task = spawn take(a); task.join();",
        "fn keep(a: Array<i64>) { let saved = || a[0]; } fn relay(a: Array<i64>, f: fn(Array<i64>) -> void) { f(a); } fn take(a: Array<i64>) {}",
    );
    assert!(
        errors.iter().any(|error| error.code == ErrorCode::E2408),
        "{errors:?}"
    );
}

#[test]
fn ordinary_call_escape_components_scale_linearly() {
    let mut measured = Vec::new();
    for size in [16usize, 64, 256] {
        let mut body = String::from("let a = [1];");
        for i in 0..size {
            body.push_str(&format!("one(a); let t{i} = spawn one(a); t{i}.join();"));
        }
        body.push_str("let m = Mutex::new(a);");
        TOTAL_COUNTS.with(|counts| counts.set((0, 0, 0)));
        let errors = check(&body, "fn one(a: Array<i64>) { println(a[0]); }");
        assert!(errors.is_empty(), "{errors:?}");
        let counts = TOTAL_COUNTS.with(|counts| counts.get());
        eprintln!(
            "conditional ownership n={size}: events={} nodes={} root_steps={}",
            counts.0, counts.1, counts.2
        );
        measured.push((size, counts));
    }
    // Compare marginal work per added element: a union-find root omits one
    // parent traversal, so total-count ratios alone can reject linear work
    // with a negative constant term.
    let [(n0, c0), (n1, c1), (n2, c2)] = measured.as_slice() else {
        unreachable!();
    };
    for (v0, v1, v2) in [(c0.0, c1.0, c2.0), (c0.1, c1.1, c2.1), (c0.2, c1.2, c2.2)] {
        assert!(
            (v2 - v1) * (n1 - n0) <= (v1 - v0) * (n2 - n1),
            "conditional ownership is superlinear: {measured:?}"
        );
    }
}

#[test]
fn task_loans_owned_classes_and_field_aliases() {
    // Value parameters are read-only. Concurrent readers may share aliases;
    // methods and live parent accesses still exercise exclusive-loan checks.
    let extra = "class Buffer { pub a: Array<i64>; pub fn change(self) { let observed = self.a[0]; sleep(0); } } class Outer { pub b: Buffer; } fn change(b: Buffer) { let observed = b.a[0]; sleep(0); } fn array(a: Array<i64>) { let observed = a[0]; } fn opaque(b: Buffer) { let retained = || b.a[0]; }";
    for (body, bad) in [
        (
            "let b = new Buffer([1]); (spawn change(b)).join(); println(b.a[0]);",
            false,
        ),
        ("(spawn change(new Buffer([1]))).join();", false),
        (
            "let b = new Buffer([1]); let a = b.a; (spawn change(b)).join(); println(a[0]);",
            false,
        ),
        (
            "let b = new Buffer([1]); (spawn array(b.a)).join(); println(b.a[0]);",
            false,
        ),
        (
            "let b = new Buffer([1]); (spawn b.change()).join(); println(b.a[0]);",
            false,
        ),
        (
            "let b = new Buffer([1]); let c = new Buffer([2]); let t = spawn b.change(); let u = spawn change(c); t.join(); println(b.a[0]); u.join(); println(c.a[0]);",
            false,
        ),
        (
            "let o = new Outer(new Buffer([1])); (spawn array(o.b.a)).join(); println(o.b.a[0]);",
            false,
        ),
        (
            "let b = new Buffer([1]); let a = b.a; let t = spawn change(b); println(a[0]); t.join();",
            true,
        ),
        (
            "let b = new Buffer([1]); let t = spawn array(b.a); println(b.a[0]); t.join();",
            true,
        ),
        (
            "let b = new Buffer([1]); let t = spawn b.change(); println(b.a[0]); t.join();",
            true,
        ),
        (
            "let b = new Buffer([1]); let c = b; let t = spawn change(b); let u = spawn change(c); t.join(); u.join();",
            false,
        ),
        (
            "let a = [1]; let b = new Buffer(a); let c = new Buffer(a); let t = spawn change(b); let u = spawn change(c); t.join(); u.join();",
            false,
        ),
        (
            "let b = new Buffer([1]); opaque(b); (spawn change(b)).join();",
            true,
        ),
        (
            "let b = new Buffer([1]); let m = Mutex::new(b); (spawn change(b)).join();",
            true,
        ),
        (
            "let b = new Buffer([1]); let t = spawn change(b); let m = Mutex::new(b.a); t.join();",
            true,
        ),
    ] {
        let errors = check(body, extra);
        assert_eq!(!errors.is_empty(), bad, "{body}: {errors:?}");
        if bad {
            assert!(
                errors.iter().any(|e| e.code == ErrorCode::E2408),
                "{errors:?}"
            );
        }
    }
    for body in [
        "(spawn change(b)).join();",
        "(spawn b.change()).join();",
        "(spawn array(b.a)).join();",
        "let m = Mutex::new(b);",
        "let m = Mutex::new(b.a);",
        "opaque(b);",
        "let c: Channel<Buffer> = Channel::new(); c.send(b);",
        "let f: fn() -> i64 = || b.a[0];",
    ] {
        let errors = check(
            "let task = spawn borrowed(new Buffer([1])); task.join();",
            &format!("{extra} fn borrowed(b: Buffer) {{ {body} }}"),
        );
        assert!(
            errors.iter().any(|e| e.code == ErrorCode::E2408),
            "{body}: {errors:?}"
        );
    }
}

#[test]
fn task_loans_generic_class_and_nested_collections() {
    let errors = check(
        "let mut b = new Generic<i64>(1); change_generic(&mut b); println(b.v); let arrays = [[1]]; nested(arrays); println(arrays[0][0]);",
        "class Generic<T> { pub v: T; pub fn set(&mut self, v: T) { self.v = v; } } fn change_generic(b: &mut Generic<i64>) { b.v = 3; } fn nested(a: Array<Array<i64>>) { let observed = a[0][0]; }",
    );
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn ownership_reassignment_versions_and_guards() {
    // Mutating method receivers establish exclusive task loans.
    let extra = "";
    for body in [
        "let mut a=new Box(1);let b=a;a=new Box(2);let x=spawn a.set(7);let y=spawn b.set(7);x.join();y.join();",
        "let a=new Box(1);let mut b=a;b=new Box(2);let x=spawn a.set(7);let y=spawn b.set(7);x.join();y.join();",
        "let mut a=new Box(1);let b=new Box(2);a=b;a=new Box(3);let x=spawn a.set(7);let y=spawn b.set(7);x.join();y.join();",
        "let mut a=new Box(1);let x=spawn a.set(7);a=new Box(2);let y=spawn a.set(7);x.join();y.join();",
        "let mut a=new Box(1);let f=||a.n;a=new Box(2);let x=spawn a.set(7);x.join();",
    ] {
        assert!(
            check(body, extra).is_empty(),
            "{body}: {:?}",
            check(body, extra)
        );
    }
    for body in [
        "let mut a=new Box(1);let b=new Box(2);a=b;let x=spawn a.set(7);let y=spawn b.set(7);x.join();y.join();",
        "let mut a=new Box(1);let b=new Box(2);if true{a=b;}let x=spawn a.set(7);let y=spawn b.set(7);x.join();y.join();",
        "let mut a=new Box(1);let f=||{a=new Box(2);};a=new Box(3);let x=spawn a.set(7);x.join();",
        "let mut a=new Box(1);let b=new Box(2);let m=Mutex::new(b);a=b;let x=spawn a.set(7);x.join();",
        "let mut a=new Box(1);let m=Mutex::new(new Box(2));lock m as b{a=b;}let x=spawn a.set(7);x.join();",
        "let mut a=new Box(1);let m=Mutex::new(new Box(2));lock m as b{a=b;a=new Box(3);}let x=spawn a.set(7);x.join();",
    ] {
        assert!(!check(body, extra).is_empty(), "{body}");
    }
}

#[test]
fn ownership_reference_replacement_versions_and_guards() {
    let extra = "class Holder{pub item:Box;pub fn replace(self,x:&mut Box){x=self.item;}} fn replace(x:&mut Box,y:Box)->i64{x=y;return 0;} fn early(x:Box,n:i64){let observed=x.n;} fn late(n:i64,x:Box){let observed=x.n;} fn change(x:Box){let observed=x.n;}";
    for body in [
        "let mut a=new Box(1);let b=new Box(2);let t=spawn early(a,replace(&mut a,b));let u=spawn change(b);t.join();u.join();",
        "let mut a=new Box(1);let b=new Box(2);let old=a;let t=spawn early(old,replace(&mut a,b));let u=spawn change(b);t.join();u.join();",
        "let mut a=new Box(1);let b=new Box(2);replace(&mut a,b);a=new Box(3);let t=spawn change(a);let u=spawn change(b);t.join();u.join();",
        "let mut a=new Box(1);let b=new Box(2);replace(&mut a,b);let t=spawn change(b);t.join();println(a.n);",
        "let mut a=new Box(1);let b=new Box(2);let t=spawn early(a,true?replace(&mut a,b):0);let u=spawn change(b);t.join();u.join();",
    ] {
        let errors = check(body, extra);
        assert!(errors.is_empty(), "{body}: {errors:?}");
    }
    for body in [
        "let mut a=new Box(1);let b=new Box(2);let t=spawn late(replace(&mut a,b),a);let u=spawn change(b);t.join();u.join();",
        "let mut a=new Box(1);let b=new Box(2);replace(&mut a,b);let t=spawn change(b);println(a.n);t.join();",
        "let mut a=new Box(1);let b=new Box(2);if true{replace(&mut a,b);}let t=spawn change(a);t.join();",
        "let mut a=new Box(1);let f=||{a=new Box(2);};replace(&mut a,new Box(3));a=new Box(4);let t=spawn change(a);t.join();",
        "let mut a=new Box(1);let m=Mutex::new(new Box(2));lock m as b{replace(&mut a,b);}println(a.n);",
        "let mut a=new Box(1);let b=new Box(2);let f=||{a.n=9;a=new Box(3);};replace(&mut a,b);let t=spawn change(b);f();t.join();",
        "let mut a=new Box(1);let b=new Box(2);replace(&mut a,b);let m=Mutex::new(b);println(a.n);",
        "let mut a=new Box(1);let b=new Box(2);replace(&mut a,b);let alias=a;let f=||{alias.n=9;};let t=spawn change(b);f();t.join();",
        "let h=new Holder(new Box(1));let b=new Box(2);replace(&mut h.item,b);let t=spawn change(b);println(h.item.n);t.join();",
        "let mut a=new Box(1);let m=Mutex::new(new Holder(new Box(2)));lock m as h{h.replace(&mut a);}println(a.n);",
    ] {
        let errors = check(body, extra);
        assert!(!errors.is_empty(), "{body}");
        assert!(
            errors
                .iter()
                .any(|e| matches!(e.code, ErrorCode::E2402 | ErrorCode::E2408)),
            "{errors:?}"
        );
    }
}

#[test]
fn ownership_reference_replacement_witness_tracks_live_loan() {
    let source = "class Cell{pub value:i64;pub fn put(&mut self){self.value=7;}} fn replace(x:&mut Cell,y:Cell){x=y;} fn main(){let mut a=new Cell(1);let b=new Cell(2);let c=new Cell(3);replace(&mut a,b);let first=spawn c.put();let second=spawn b.put();first.join();println(a.value);second.join();}";
    let (program, errors) = Parser::new(Lexer::new(source).tokenize().unwrap()).parse();
    assert!(errors.is_empty(), "{errors:?}");
    let mut checker = TypeChecker::new();
    checker.set_enforce_send_sync(true);
    checker.check_program(&program);
    let expected = source.find("spawn b.put()").unwrap() + "spawn ".len();
    let errors: Vec<_> = checker
        .errors
        .iter()
        .filter(|e| e.severity == Severity::Error)
        .collect();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].code, ErrorCode::E2408);
    assert!(
        errors[0]
            .labels
            .iter()
            .any(|label| label.span.start == expected
                && label.message.contains("earlier ownership boundary")),
        "{errors:?}"
    );
}

#[test]
fn ownership_reference_replacement_operation_counts() {
    for n in [8, 32, 128] {
        let mut body = String::new();
        for i in 0..n {
            body.push_str(&format!("let mut a{i}=new Box(0);let b{i}=new Box(1);let t{i}=spawn early(a{i},replace(&mut a{i},b{i}));let task_b{i}=spawn change(b{i});t{i}.join();task_b{i}.join();"));
        }
        let errors = check(
            &body,
            "fn replace(x:&mut Box,y:Box)->i64{x=y;return 0;} fn early(x:Box,n:i64){let observed=x.n;} fn change(x:Box){let observed=x.n;}",
        );
        assert!(errors.is_empty(), "{errors:?}");
        let (events, nodes, steps) = COUNTS.with(std::cell::Cell::get);
        assert!(events <= 120 * n + 32, "{events}");
        assert!(nodes <= 24 * n + 8, "{nodes}");
        assert!(steps <= 180 * n + 32, "{steps}");
        eprintln!("reference-ownership n={n} events={events} nodes={nodes} root_steps={steps}");
    }
}

#[test]
fn ownership_constructor_contents_work_scales() {
    for n in [8, 32, 128] {
        let fields = (0..n)
            .map(|i| format!("pub field{i}:i64;"))
            .collect::<String>();
        let stores = (0..n)
            .map(|i| format!("self.field{i}=s.n;"))
            .collect::<String>();
        let extra = format!(
            "class Cell{{{fields}pub init(self,s:&mut Box){{{stores}s.set(2);}}}} fn put(c:Cell){{let observed=c.field0;}}"
        );
        let mut body = String::from("let mut s=new Box(1);");
        for i in 0..n {
            body.push_str(&format!(
                "let c{i}=new Cell(&mut s);let t{i}=spawn put(c{i});"
            ));
        }
        for i in 0..n {
            body.push_str(&format!("t{i}.join();"));
        }
        CONSTRUCTOR_FIELDS.with(|count| count.set(0));
        let errors = check(&body, &extra);
        assert!(errors.is_empty(), "{errors:?}");
        let fields = CONSTRUCTOR_FIELDS.with(std::cell::Cell::get);
        let (events, nodes, roots) = COUNTS.with(std::cell::Cell::get);
        assert!(fields <= n + 1, "{fields}");
        assert!(events <= 80 * n + 32, "{events}");
        assert!(nodes <= 16 * n + 8, "{nodes}");
        assert!(roots <= 60 * n + 16, "{roots}");
        eprintln!(
            "constructor-ownership n={n} field_visits={fields} events={events} nodes={nodes} root_steps={roots}"
        );
    }
}

#[test]
fn ownership_reassignment_operation_counts() {
    for n in [8, 32, 128] {
        let mut body = String::from("let mut a=new Box(0);");
        for i in 0..n {
            body.push_str(&format!(
                "let old{i}=a;a=new Box(0);let t{i}=spawn change(old{i});t{i}.join();"
            ));
        }
        assert!(check(&body, "fn change(b:Box){let observed=b.n;}").is_empty());
        let (events, nodes, steps) = COUNTS.with(|counts| counts.get());
        assert!(events <= 70 * n + 32, "{events}");
        assert!(nodes <= 12 * n + 8, "{nodes}");
        assert!(steps <= 50 * n + 16, "{steps}");
        eprintln!("reassignment n={n} events={events} nodes={nodes} root_steps={steps}");
    }
}

#[test]
fn task_loans_linear_operation_counts() {
    for shape in [
        "functions",
        "aliases",
        "tasks",
        "free_join",
        "class_tasks",
        "field_aliases",
    ] {
        for size in [16, 64, 256] {
            let mut body = String::new();
            let mut extra = String::from("fn take(a: Array<i64>) { println(a[0]); }");
            if matches!(shape, "class_tasks" | "field_aliases") {
                extra.push_str("class LoanBuffer { pub a: Array<i64>; pub fn change(self) { let observed = self.a[0]; } }");
            }
            match shape {
                "class_tasks" => {
                    for i in 0..size {
                        body.push_str(&format!(
                            "let b{i} = new LoanBuffer([1]); let t{i} = spawn b{i}.change();"
                        ));
                    }
                    for i in 0..size {
                        body.push_str(&format!("t{i}.join(); println(b{i}.a[0]);"));
                    }
                }
                "field_aliases" => {
                    body.push_str("let b = new LoanBuffer([1]); let a0 = b.a;");
                    for i in 1..size {
                        body.push_str(&format!("let a{i} = a{};", i - 1));
                    }
                    body.push_str("let t = spawn b.change(); t.join();");
                    for i in 0..size {
                        body.push_str(&format!("println(a{i}[0]);"));
                    }
                }
                "functions" => {
                    for i in 0..size {
                        extra.push_str(&format!(
                            "fn work{i}() {{ let a = [1]; (spawn take(a)).join(); println(a[0]); }}"
                        ));
                    }
                }
                "aliases" => {
                    body.push_str("let a = [1]; let b0 = a;");
                    for i in 1..size {
                        body.push_str(&format!("let b{i} = b{};", i - 1));
                    }
                    body.push_str("let t = spawn take(a); t.join();");
                    for i in 0..size {
                        body.push_str(&format!("println(b{i}[0]);"));
                    }
                }
                _ => {
                    for i in 0..size {
                        body.push_str(&format!("let a{i} = [1]; let t{i} = spawn take(a{i});"));
                    }
                    if shape == "free_join" {
                        body.push_str("join(");
                        for i in 0..size {
                            if i != 0 {
                                body.push(',');
                            }
                            body.push_str(&format!("t{i}"));
                        }
                        body.push_str(");");
                    }
                    for i in 0..size {
                        if shape != "free_join" {
                            body.push_str(&format!("t{i}.join();"));
                        }
                        body.push_str(&format!("println(a{i}[0]);"));
                    }
                }
            }
            TOTAL_COUNTS.with(|c| c.set((0, 0, 0)));
            let errors = check(&body, &extra);
            assert!(errors.is_empty(), "{errors:?}");
            let (ticks, nodes, roots) = TOTAL_COUNTS.with(|c| c.get());
            eprintln!(
                "task loans {shape} n={size}: events={ticks} nodes={nodes} root_steps={roots}"
            );
            assert!(
                ticks <= 80 * size + 100 && nodes <= 20 * size + 20 && roots <= 80 * size + 100
            );
        }
    }
}

#[test]
fn ownership_transfer_twenty_four_perspectives() {
    let cases = [
        ("fresh mutex", "let m = Mutex::new(new Box(0));", "", false),
        (
            "owned local",
            "let b = new Box(0); let m = Mutex::new(b);",
            "",
            false,
        ),
        (
            "mutex source reuse",
            "let b = new Box(0); let m = Mutex::new(b); b.set(1);",
            "",
            true,
        ),
        (
            "mutex alias reuse",
            "let b = new Box(0); let a = b; let m = Mutex::new(b); a.set(1);",
            "",
            true,
        ),
        (
            "channel source reuse",
            "let c: Channel<Box> = Channel::new(); let b = new Box(0); c.send(b); b.set(1);",
            "",
            true,
        ),
        (
            "channel owned",
            "let c: Channel<Box> = Channel::new(); let b = new Box(0); c.send(b);",
            "",
            false,
        ),
        (
            "channel alias",
            "let c: Channel<Box> = Channel::new(); let b = new Box(0); let a = b; c.send(a); b.set(1);",
            "",
            true,
        ),
        (
            "double transfer",
            "let b = new Box(0); let m = Mutex::new(b); let n = Mutex::new(b);",
            "",
            true,
        ),
        (
            "borrowed parameter",
            "",
            "fn wrap(b: Box) -> Mutex<Box> { return Mutex::new(b); }",
            true,
        ),
        (
            "borrowed channel",
            "",
            "fn put(c: Channel<Box>, b: Box) { c.send(b); }",
            true,
        ),
        (
            "scalar copies",
            "let b = 1; let m = Mutex::new(b); let n = Mutex::new(b); println(b);",
            "",
            false,
        ),
        (
            "string copies",
            "let b = \"x\"; let m = Mutex::new(b); println(b);",
            "",
            false,
        ),
        (
            "lock scalar extraction",
            "let m = Mutex::new(1); let mut x = 0; lock m as b { x = b; } println(x);",
            "",
            false,
        ),
        (
            "lock escape",
            "let m = Mutex::new(new Box(0)); let mut x = new Box(1); lock m as b { x = b; } x.set(2);",
            "",
            true,
        ),
        (
            "lock return",
            "",
            "fn bad(m: Mutex<Box>) -> Box { lock m as b { return b; } }",
            true,
        ),
        (
            "lock alias escape",
            "let m = Mutex::new(new Box(0)); let mut x = new Box(1); lock m as b { let a = b; x = a; }",
            "",
            true,
        ),
        (
            "lock field mutation",
            "let m = Mutex::new(new Box(0)); lock m as b { b.n = 2; println(b.n); }",
            "",
            false,
        ),
        (
            "lock call escape",
            "let m = Mutex::new(new Box(0)); lock m as b { keep(b); }",
            "fn keep(b: Box) { let retained = || b.n; }",
            true,
        ),
        (
            "outer loop move",
            "let b = new Box(0); for i in 0..2 { let m = Mutex::new(b); }",
            "",
            true,
        ),
        (
            "fresh loop move",
            "for i in 0..2 { let b = new Box(0); let m = Mutex::new(b); }",
            "",
            false,
        ),
        (
            "branch reuse",
            "let b = new Box(0); if true { let m = Mutex::new(b); } b.set(1);",
            "",
            true,
        ),
        (
            "nested array alias",
            "let b = new Box(0); let a = [b]; let m = Mutex::new(a); b.set(1);",
            "",
            true,
        ),
        (
            "escaped local",
            "let b = new Box(0); keep(b); let m = Mutex::new(b);",
            "fn keep(b: Box) { let retained = || b.n; }",
            true,
        ),
        (
            "shadowed local",
            "let b = new Box(0); let m = Mutex::new(b); if true { let b = new Box(2); b.n = 3; }",
            "",
            false,
        ),
    ];
    for (name, body, extra, reject) in cases {
        let errors = check(body, extra);
        if reject {
            assert!(
                errors.iter().any(|d| d.code == ErrorCode::E2408),
                "{name}: {errors:?}"
            );
            assert!(
                errors.iter().all(|d| d.code == ErrorCode::E2408),
                "{name}: {errors:?}"
            );
        } else {
            assert!(errors.is_empty(), "{name}: {errors:?}");
        }
    }
}
#[test]
fn ownership_transfer_adverse_paths() {
    for (name, body, extra, reject) in [
        (
            "setter under lock",
            "let m = Mutex::new(new Box(0)); lock m as b { b.set(1); }",
            "",
            false,
        ),
        (
            "setter before transfer",
            "let b = new Box(0); b.set(1); let m = Mutex::new(b);",
            "",
            false,
        ),
        (
            "explicit isolated constructor",
            "let c = new C(0); let m = Mutex::new(c); lock m as c { c.n = 2; }",
            "class C { pub n: i64; pub init(self, n: i64) { self.n = n; } }",
            false,
        ),
        (
            "lock aggregate return",
            "",
            "fn bad(m: Mutex<Box>) -> Array<Box> { lock m as b { return [b]; } }",
            true,
        ),
        (
            "lock iterator escape",
            "let m = Mutex::new([new Box(0)]); let mut x = new Box(1); lock m as bs { for b in bs { x = b; } }",
            "",
            true,
        ),
        (
            "lock closure",
            "let m = Mutex::new(new Box(0)); lock m as b { let f: fn() -> i64 = || b.n; }",
            "",
            true,
        ),
        (
            "captured source",
            "let b = new Box(0); let f: fn() -> i64 = || b.n; let m = Mutex::new(b);",
            "",
            true,
        ),
        (
            "deferred source",
            "let b = new Box(0); defer b.set(2); let m = Mutex::new(b);",
            "",
            true,
        ),
        (
            "transfer in lambda",
            "let f: fn(Box) -> Mutex<Box> = |b: Box| Mutex::new(b);",
            "",
            true,
        ),
        (
            "blocking reuse",
            "let b = new Box(0); let m = BlockingCell::new(b); b.set(1);",
            "",
            true,
        ),
        (
            "blocking extraction",
            "let m = BlockingCell::new(new Box(0)); let b = m.get(); b.set(1);",
            "",
            true,
        ),
        (
            "blocking replace",
            "let m = BlockingCell::new(new Box(0)); let b = new Box(1); m.set(b); b.set(2);",
            "",
            true,
        ),
        (
            "blocking scalar",
            "let m = BlockingCell::new(0); m.set(2); println(m.get());",
            "",
            false,
        ),
        (
            "receive owned",
            "let c: Channel<Box> = Channel::new(); c.send(new Box(0)); let b = c.recv(); let m = Mutex::new(b);",
            "",
            false,
        ),
        (
            "select reuse",
            "let c: Channel<Box> = Channel::new(); let b = new Box(0); select { c.send(b) => { b.set(1); } }",
            "",
            true,
        ),
        (
            "borrowed factory result",
            "let b = make(); let m = Mutex::new(b);",
            "fn make() -> Box { return new Box(0); }",
            true,
        ),
    ] {
        let errors = check(body, extra);
        if reject {
            assert!(
                errors.iter().any(|d| d.code == ErrorCode::E2408),
                "{name}: {errors:?}"
            );
        } else {
            assert!(errors.is_empty(), "{name}: {errors:?}");
        }
        assert!(
            errors.iter().all(|d| d.code == ErrorCode::E2408),
            "{name}: {errors:?}"
        );
    }
}

#[test]
fn ownership_transfer_pattern_and_operand_order() {
    for (body, extra) in [
        (
            "let b = new C(0); b.touch(Mutex::new(b));",
            "class C { pub n: i64; pub fn touch(&mut self, m: Mutex<C>) { self.n = 1; } }",
        ),
        (
            "let m = Mutex::new(Option::Some(new Box(0))); let mut out = new Box(1); lock m as opt { match opt { Option::Some(b) => { out = b; }, Option::None => {} } }",
            "",
        ),
        (
            "let b = new Box(0); let m = Mutex::new(Option::Some(b)); b.set(1);",
            "",
        ),
    ] {
        let extra = format!("enum Option<T> {{ Some(T), None }} {extra}");
        let errors = check(body, &extra);
        assert!(
            errors.iter().any(|d| d.code == ErrorCode::E2408),
            "{body}: {errors:?}"
        );
        assert!(
            errors.iter().all(|d| d.code == ErrorCode::E2408),
            "{body}: {errors:?}"
        );
    }
}

#[test]
fn ownership_transfer_operation_counts() {
    for size in [16, 64, 256] {
        for shape in ["chain", "fanout", "independent"] {
            let mut body = String::from("let b = new Box(0);");
            for i in 0..size {
                match shape {
                    "chain" => body.push_str(&format!(
                        "let a{i} = {};",
                        if i == 0 {
                            "b".into()
                        } else {
                            format!("a{}", i - 1)
                        }
                    )),
                    "fanout" => body.push_str(&format!("let a{i} = b;")),
                    _ => body.push_str(&format!(
                        "let b{i} = new Box(0); let m{i} = Mutex::new(b{i});"
                    )),
                }
            }
            body.push_str("let m = Mutex::new(b);");
            assert!(check(&body, "").is_empty());
            let (events, nodes, steps) = COUNTS.with(|counts| counts.get());
            eprintln!(
                "ownership {shape} n={size}: events={events} nodes={nodes} root_steps={steps}"
            );
            assert!(events <= 24 * size + 32, "{events}");
            assert!(nodes <= 5 * size + 8, "{nodes}");
            assert!(steps <= 12 * size + 16, "{steps}");
        }
    }
}
#[test]
fn ownership_transfer_select_binding_identity_and_counts() {
    for size in [16, 64, 256] {
        let mut body = String::from("let c: Channel<Box> = Channel::new();");
        for _ in 0..size {
            body.push_str("select { let b = c.recv() => { let m = Mutex::new(b); } }");
        }
        assert!(check(&body, "").is_empty());
        let (events, nodes, steps) = COUNTS.with(|counts| counts.get());
        eprintln!(
            "ownership select receives n={size}: events={events} nodes={nodes} root_steps={steps}"
        );
        assert!(events <= 40 * size + 40, "{events}");
        assert!(nodes <= 5 * size + 8, "{nodes}");
        assert!(steps <= 6 * size + 16, "{steps}");
    }
}
#[test]
fn ownership_transfer_callback_escape_counts() {
    for size in [16, 64, 256] {
        let mut body =
            String::from("let m = Mutex::new(Option::Some(new Box(0))); lock m as value {");
        for index in 0..size {
            body.push_str(&format!("let ignored{index} = value.map(keep);"));
        }
        body.push('}');
        let errors = check(
            &body,
            "enum Option<T> { Some(T), None } fn keep(b: Box) -> i64 { return 0; }",
        );
        assert_eq!(errors.len(), size);
        assert!(errors.iter().all(|d| d.code == ErrorCode::E2408));
        let (events, nodes, steps) = COUNTS.with(|counts| counts.get());
        eprintln!("ownership callbacks n={size}: events={events} nodes={nodes} root_steps={steps}");
        assert!(events <= 20 * size + 40, "{events}");
        assert!(nodes <= 3 * size + 8, "{nodes}");
        // Component retention adds a constant number of root queries per callback.
        assert!(steps <= 8 * size + 16, "{steps}");
    }
}

#[test]
fn shared_array_task_loans_preserve_write_exclusion() {
    let extra = "fn read(xs:Array<i64>)->i64{return xs.len();} fn write(xs:&mut Array<i64>){xs[0]=2;} class Holder{pub xs:Array<i64>;}";
    for (name, body, valid) in [
        (
            "readers",
            "let xs=[1];let a=spawn read(xs);let b=spawn read(xs);a.join();b.join();",
            true,
        ),
        (
            "aliases",
            "let xs=[1];let ys=xs;let a=spawn read(xs);let b=spawn read(ys);a.join();b.join();",
            true,
        ),
        (
            "reverse_joins",
            "let xs=[1];let a=spawn read(xs);let b=spawn read(xs);b.join();a.join();",
            true,
        ),
        (
            "write_after_all",
            "let mut xs=[1];let a=spawn read(xs);let b=spawn read(xs);a.join();b.join();write(&mut xs);",
            true,
        ),
        (
            "scope_discharge",
            "let mut xs=[1];if true{let a=spawn read(xs);let b=spawn read(xs);}write(&mut xs);",
            true,
        ),
        (
            "write_while_live",
            "let mut xs=[1];let a=spawn read(xs);write(&mut xs);a.join();",
            false,
        ),
        (
            "alias_write",
            "let xs=[1];let ys=xs;let a=spawn read(xs);ys[0]=2;a.join();",
            false,
        ),
        (
            "method_write",
            "let xs=[1];let a=spawn read(xs);xs.push(2);a.join();",
            false,
        ),
        (
            "one_reader_remains",
            "let xs=[1];let a=spawn read(xs);let b=spawn read(xs);a.join();xs[0]=2;b.join();",
            false,
        ),
        (
            "reverse_one_remains",
            "let xs=[1];let a=spawn read(xs);let b=spawn read(xs);b.join();xs[0]=2;a.join();",
            false,
        ),
        (
            "mutating_task_receiver",
            "let xs=[1];let a=spawn read(xs);let b=spawn xs.push(2);a.join();b.join();",
            false,
        ),
        ("mutable_source", "let mut xs=[1];bad(&mut xs);", false),
        (
            "field_source",
            "let h=new Holder([1]);let xs=h.xs;let a=spawn read(xs);let b=spawn read(xs);a.join();b.join();",
            false,
        ),
        (
            "retained_capture",
            "let xs=[1];let f=||xs.len();let a=spawn read(xs);let b=spawn read(xs);a.join();b.join();",
            false,
        ),
        (
            "rebound_handle",
            "let xs=[1];let ys=[2];let mut a=spawn read(xs);a=spawn read(ys);a.join();xs[0]=2;",
            false,
        ),
    ] {
        let source = format!(
            "{extra} fn bad(xs:&mut Array<i64>){{let a=spawn read(xs);let b=spawn read(xs);a.join();b.join();}}"
        );
        // Only the mutable-source perspective includes its intentionally invalid helper.
        let declarations = if name == "mutable_source" {
            source.as_str()
        } else {
            extra
        };
        let found = check(body, declarations);
        assert_eq!(found.is_empty(), valid, "{name}: {found:?}");
    }
}

#[test]
fn shared_array_task_loans_reject_external_writers_and_locked_cleanup() {
    for source in [
        "fn bad(xs:Array<i64>,h:Holder){let a=spawn read(xs);h.xs[0]=2;a.join();}",
        "fn bad(xs:Array<i64>,ys:&mut Array<i64>){let a=spawn read(xs);ys[0]=2;a.join();}",
        "fn bad(xs:Array<i64>,h:Holder){let a=spawn read(xs);let b=spawn read(h.xs);a.join();b.join();}",
    ] {
        let errors = check(
            "",
            &format!(
                "class Holder{{pub xs:Array<i64>;}}fn read(xs:Array<i64>)->i64{{return xs.len();}}{source}"
            ),
        );
        assert!(
            errors.iter().any(|d| d.code == ErrorCode::E2408),
            "{source}: {errors:?}"
        );
    }
    for body in [
        "let m=Mutex::new(0);lock m as n {let xs=[1];let a=spawn read(xs);}",
        "let m=Mutex::new(0);lock m as n {hidden();}",
    ] {
        let errors = check(
            body,
            "fn read(xs:Array<i64>)->i64{return xs.len();}fn hidden(){let xs=[1];let a=spawn read(xs);}",
        );
        assert!(
            errors.iter().any(|d| d.code == ErrorCode::E2604),
            "{body}: {errors:?}"
        );
    }
}

#[test]
fn shared_array_task_loan_operation_counts() {
    for size in [8, 32, 128] {
        let mut body = "let xs=[1];".to_owned();
        for i in 0..size {
            body.push_str(&format!("let t{i}=spawn read(xs);"));
        }
        for i in (0..size).rev() {
            body.push_str(&format!("t{i}.join();"));
        }
        body.push_str("xs[0]=2;");
        let errors = check(&body, "fn read(xs:Array<i64>)->i64{return xs.len();}");
        assert!(errors.is_empty(), "{errors:?}");
        let (events, nodes, steps) = COUNTS.with(|counts| counts.get());
        eprintln!("shared loans n={size}: events={events}, nodes={nodes}, root_steps={steps}");
        assert!(events <= 50 * size + 32);
        assert!(nodes <= 8 * size + 8);
        assert!(steps <= 30 * size + 32);
    }
}

#[test]
fn shared_array_parameter_and_scalar_bookkeeping_scales() {
    for size in [8, 32, 128] {
        let parameters = (0..size)
            .map(|i| format!("xs{i}:Array<i64>"))
            .collect::<Vec<_>>()
            .join(",");
        let mut body = String::new();
        for i in 0..size {
            body.push_str(&format!("let scalar{i}={i};let t{i}=spawn read(xs{i});"));
        }
        for i in 0..size {
            body.push_str(&format!("let n{i}=t{i}.join();println(n{i}+scalar{i});"));
        }
        TOTAL_COUNTS.with(|counts| counts.set((0, 0, 0)));
        let errors = check(
            "",
            &format!(
                "fn read(xs:Array<i64>)->i64{{return xs.len();}}fn scenario({parameters}){{{body}}}"
            ),
        );
        assert!(errors.is_empty(), "{errors:?}");
        let counts = TOTAL_COUNTS.with(std::cell::Cell::get);
        eprintln!("shared parameter loans n={size}: {counts:?}");
        assert!(counts.0 <= 100 * size + 100);
        assert!(counts.1 <= 12 * size + 32);
        assert!(counts.2 <= 60 * size + 100);
    }
}

#[test]
fn shared_array_query_provenance_shares_component_retention_and_scales() {
    for size in [8, 32, 128] {
        for borrowed in [false, true] {
            let mut body = if borrowed {
                String::new()
            } else {
                "let xs=[1];".into()
            };
            for i in 0..size {
                body.push_str(&format!("let alias{i}=xs;let n{i}=read(alias{i});"));
            }
            body.push_str("let keep=||xs.len();");
            let parameter = if borrowed { "xs:Array<i64>" } else { "" };
            let source = format!(
                "import std::collections::Array;fn read(xs:Array<i64>)->i64{{return xs.len();}}fn subject({parameter}){{{body}}}fn main(){{}}"
            );
            let (program, errors) = Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
            assert!(errors.is_empty(), "{errors:?}");
            let mut checker = TypeChecker::new();
            checker.set_enforce_send_sync(true);
            ARRAY_PROVENANCE_VISITS.with(|count| count.set(0));
            checker.check_program(&program);
            assert!(
                checker.errors.iter().all(|d| d.severity != Severity::Error),
                "{:?}",
                checker.errors
            );
            let groups = &checker.array_loan_provenance;
            // The lambda has its own independently checked component. Inspect
            // the parent component containing all generated aliases.
            let blocked: Vec<_> = groups
                .iter()
                .filter(|g| g.blocked && g.expressions.len() >= 2 * size)
                .collect();
            assert_eq!(blocked.len(), 1, "{groups:?}");
            assert_eq!(
                blocked[0].retainers.len(),
                1,
                "one shared callee entry, not one per expression"
            );
            assert!(blocked[0].expressions.len() >= 2 * size);
            let work = ARRAY_PROVENANCE_VISITS.with(std::cell::Cell::get);
            assert!(work <= 30 * size + 100, "{work}");
            eprintln!(
                "array provenance borrowed={borrowed} n={size}: visits={work} expressions={} retainers={}",
                blocked[0].expressions.len(),
                blocked[0].retainers.len()
            );
        }
    }
}

#[test]
fn readonly_collection_task_loans_share_and_exclude_writes() {
    let extra = "fn read(m:Map<i64,i64>)->i64{m.len()} fn write(m:&mut Map<i64,i64>){m.insert(0,1);} fn borrowed(m:Map<i64,i64>){let a=spawn read(m);let b=spawn read(m);a.join();b.join();}";
    for (body, valid) in [
        (
            "let m=Map<i64,i64>::new();let a=spawn read(m);let b=spawn read(m);a.join();b.join();",
            true,
        ),
        (
            "let mut m=Map<i64,i64>::new();let a=spawn read(m);a.join();write(&mut m);",
            true,
        ),
        (
            "let mut m=Map<i64,i64>::new();let a=spawn read(m);write(&mut m);a.join();",
            false,
        ),
        (
            "let m=Map<i64,i64>::new();let alias=m;let a=spawn read(m);alias.insert(0,1);a.join();",
            false,
        ),
    ] {
        let diagnostics = check(body, extra);
        assert_eq!(diagnostics.is_empty(), valid, "{body}: {diagnostics:?}");
    }
}

#[test]
fn shared_task_loan_cleanup_waits_through_helpers() {
    for depth in [0, 1, 4] {
        for (task, waits) in [
            ("let task = spawn read(xs);", true),
            ("let task = spawn read(xs); task.join();", true),
            ("spawn read(xs);", false),
            ("if false { let task = spawn read(xs); }", false),
        ] {
            let mut extra = format!(
                "fn read(xs: Array<i64>) -> i64 {{ return xs.len(); }} fn leaf() {{ let xs = [1]; {task} }}"
            );
            let mut callee = "leaf".to_owned();
            for i in 0..depth {
                extra.push_str(&format!("fn relay{i}() {{ {callee}(); }}"));
                callee = format!("relay{i}");
            }
            let found = check(
                &format!("let m = Mutex::new(0); lock m as n {{ {callee}(); }}"),
                &extra,
            );
            assert_eq!(
                found.iter().any(|d| d.code == ErrorCode::E2604),
                waits,
                "depth={depth} {task}: {found:?}"
            );
        }
    }
}

#[test]
fn lock_escape_use_counts_merge_containment_without_merging_causes() {
    use crate::diagnostics::FileId;
    for cause in [false, true] {
        for copies in [1, 2, 8, 32] {
            for reverse in [false, true] {
                let mut spans = Vec::new();
                for file in [FileId(0), FileId(1)] {
                    for i in 0..copies {
                        for (start, end) in [(10, 20), (10, 11), (12, 15), (20, 24)] {
                            let mut span = Span::new(100 * i + start, 100 * i + end, 1, 1);
                            span.file_id = file;
                            spans.push(span);
                        }
                    }
                }
                if reverse {
                    spans.reverse();
                }
                let mut escapes = LockEscapes::default();
                let reason = OwnershipReason::LoanUnknownIdentity;
                if cause {
                    escapes.add(0, Span::new(0, 1, 1, 1), true, reason);
                }
                for span in spans {
                    escapes.add(0, span, false, reason);
                }
                let result = escapes.primaries(&mut HashSet::new());
                assert_eq!(result.len(), 1);
                assert_eq!(result[0].2, copies * 4 - usize::from(!cause));
            }
        }
    }
    let mut escapes = LockEscapes::default();
    let reason = OwnershipReason::LoanUnknownIdentity;
    for (root, start, end, cause) in [
        (0, 0, 2, true),
        (0, 1, 2, true),
        (0, 10, 20, false),
        (0, 15, 25, false),
        (1, 30, 35, true),
    ] {
        escapes.add(root, Span::new(start, end, 1, 1), cause, reason);
    }
    let result = escapes.primaries(&mut HashSet::new());
    assert_eq!(result.len(), 3);
    assert_eq!(result[0].2, 2);
}
