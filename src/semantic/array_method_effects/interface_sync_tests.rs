use super::*;

#[test]
fn interface_sync_nested_type_depth() {
    for depth in [4, 16, 64] {
        for (owner, read) in [("BlockingCell", "get"), ("BlockingRwCell", "read")] {
            let source = format!(
                "interface I{{fn run(self);}}class Worker implements I{{pub fn run(self){{let h={}AtomicI64::new(0){};h{}.add(1);}}}}",
                format!("{owner}::new(").repeat(depth),
                ")".repeat(depth),
                format!(".{read}()").repeat(depth)
            );
            let (program, ds) =
                crate::parser::Parser::new(crate::lexer::Lexer::new(&source).tokenize().unwrap())
                    .parse();
            assert!(ds.is_empty());
            RECEIVER_RESOLUTIONS.set(0);
            TYPE_NODES.set(0);
            CHILD_SLOTS.set(0);
            let facts = solve(&[("", &program)], &HashMap::new());
            let Item::Interface(i) = &program.items[0] else {
                panic!("interface")
            };
            assert!(!facts[&i.methods[0].span].unknown);
            assert!(RECEIVER_RESOLUTIONS.get() <= 32 * (depth + 1));
            assert!(TYPE_NODES.get() <= 32 * (depth + 1));
            assert!(CHILD_SLOTS.get() <= 32 * (depth + 1));
            println!(
                "nested type owner={owner} depth={depth} resolutions={} type_nodes={} child_slots={}",
                RECEIVER_RESOLUTIONS.get(),
                TYPE_NODES.get(),
                CHILD_SLOTS.get()
            );
        }
    }
}

#[test]
fn interface_sync_constructor_records_one_transfer() {
    for owner in ["Mutex", "RwLock", "BlockingCell", "BlockingRwCell"] {
        let source = format!("fn make(x:Array<i64>){{let unused={owner}::new(x);}}");
        let (program, ds) =
            crate::parser::Parser::new(crate::lexer::Lexer::new(&source).tokenize().unwrap())
                .parse();
        assert!(ds.is_empty());
        let facts = solve(&[("", &program)], &HashMap::new());
        let Item::Function(f) = &program.items[0] else {
            panic!("function")
        };
        let effect = &facts[&f.span];
        assert!(effect.payload_transfers);
        let plan = effect.order.as_ref().expect("constructor transfer replay");
        assert_eq!(
            plan.bodies[plan.root]
                .steps
                .iter()
                .filter(|s| matches!(s, returns::Step::Write(..)))
                .count(),
            1,
            "{owner}: {plan:?}"
        );
    }
}

#[test]
fn interface_sync_summary_depth_and_fanout() {
    for depth in [4, 16, 64] {
        for fanout in [1, 8, 32] {
            let mut source = String::from(
                "interface I{fn run(self);}fn h0(){let c=Channel<i64>::new();c.send(1);let a=AtomicI64::new(0);a.add(1);let r=Channel<Array<i64>>::new();let v=r.recv();v[0]=1;}",
            );
            for i in 1..=depth {
                source.push_str(&format!("fn h{i}(){{h{}();h{}();}}", i - 1, i - 1));
            }
            for i in 0..fanout {
                source.push_str(&format!(
                    "class W{i} implements I{{pub fn run(self){{h{depth}();}}}}"
                ));
            }
            let (program, ds) =
                crate::parser::Parser::new(crate::lexer::Lexer::new(&source).tokenize().unwrap())
                    .parse();
            assert!(ds.is_empty(), "{ds:?}");
            RECEIVER_RESOLUTIONS.set(0);
            TYPE_NODES.set(0);
            CHILD_SLOTS.set(0);
            let (facts, work) = solve_counted(&[("", &program)], &HashMap::new(), None);
            let Item::Interface(interface) = &program.items[0] else {
                panic!("interface")
            };
            let effect = &facts[&interface.methods[0].span];
            assert!(!effect.unknown && effect.write.is_none(), "{effect:?}");
            assert!(work.total() <= 64 * (depth + fanout + 1), "{work:?}");
            assert!(RECEIVER_RESOLUTIONS.get() <= 16 * (depth + fanout + 1));
            assert!(TYPE_NODES.get() <= 16 * (depth + fanout + 1));
            println!(
                "depth={depth} fanout={fanout} facts={} work={work:?} resolutions={} type_nodes={} child_slots={}",
                facts.len(),
                RECEIVER_RESOLUTIONS.get(),
                TYPE_NODES.get(),
                CHILD_SLOTS.get()
            );
        }
    }
}

#[test]
fn interface_sync_constructor_shadow_is_not_intrinsic() {
    for owner in ["Channel", "Mutex", "RwLock", "AtomicI64", "AtomicBool"] {
        let source = format!(
            "enum {owner}{{new(i64)}}interface I{{fn run(self);}}class Worker implements I{{pub fn run(self){{let value={owner}::new(0);value.send(1);}}}}"
        );
        let (program, ds) =
            crate::parser::Parser::new(crate::lexer::Lexer::new(&source).tokenize().unwrap())
                .parse();
        assert!(ds.is_empty(), "{ds:?}");
        let facts = solve(&[("", &program)], &HashMap::new());
        let Item::Interface(interface) = &program.items[1] else {
            panic!("interface")
        };
        assert!(facts[&interface.methods[0].span].unknown, "{owner}");
    }
}

#[test]
fn interface_sync_summary_controls() {
    for source in [
        "class Item{pub n:i64;pub fn change(&mut self){self.n=2;}}class Sink{pub static mut item:Item=new Item(0);}interface I{fn run(self,x:Item);}class Worker implements I{pub fn run(self,x:Item){Sink::item=x;}}",
        "interface I{fn run(self);}class Worker implements I{pub h:Channel<i64>;pub fn run(self){let h=self.h;h.send(1);h.recv();}}",
        "interface I{fn run(self);}class Worker implements I{pub fn run(self){let h=Mutex::new([0]);lock h as mut a {a[0]=1;}}}",
        "class Item{pub n:i64;}interface I{fn run(self,x:Item);}class Worker implements I{pub fn run(self,x:Item){let c=Channel<Item>::new();c.send(x);}}",
    ] {
        let (program, ds) =
            crate::parser::Parser::new(crate::lexer::Lexer::new(source).tokenize().unwrap())
                .parse();
        assert!(ds.is_empty());
        let facts = solve(&[("", &program)], &HashMap::new());
        for item in &program.items {
            if let Item::Class(c) = item {
                for m in &c.methods {
                    let e = &facts[&m.span];
                    assert!(!e.unknown, "{source}: {e:?}");
                    if !m.params.is_empty() {
                        assert!(e.payload_transfers || e.unbounded_store);
                        assert!(
                            e.local_capability_demand
                                .as_ref()
                                .is_none_or(|d| d.contains(&0))
                        );
                        assert!(e.order.is_some());
                    }
                }
            }
        }
    }
}

#[test]
fn interface_sync_select_send_case_scaling() {
    use returns::Step;
    use storage::Boundary;
    for cases in [1, 8, 32, 128] {
        let mut source = String::from("fn send(c:Channel<Array<i64>>){select {");
        for i in 0..cases {
            source.push_str(&format!("c.send([{i}])=>{{}}"));
        }
        source.push_str("}}");
        let (program, ds) =
            crate::parser::Parser::new(crate::lexer::Lexer::new(&source).tokenize().unwrap())
                .parse();
        assert!(ds.is_empty(), "{ds:?}");
        RECEIVER_RESOLUTIONS.set(0);
        FRESH_RETURN_EVENTS.set(0);
        let (facts, work) = solve_counted(&[("", &program)], &HashMap::new(), None);
        let Item::Function(f) = &program.items[0] else {
            panic!("function")
        };
        let effect = &facts[&f.span];
        assert!(!effect.unknown, "{effect:?}");
        let order = effect.order.as_ref().expect("send replay");
        let body = &order.bodies[order.root];
        let mut sends = 0;
        let mut arms = 0;
        for step in &body.steps {
            match step {
                Step::Control(Boundary::Arm) => arms += 1,
                Step::Write(_, _, _, Some(span)) => {
                    assert_eq!(arms, sends, "one transfer on its own arm: {:?}", body.steps);
                    assert!(source[span.start..span.end].starts_with("c.send("));
                    sends += 1;
                }
                _ => {}
            }
        }
        assert_eq!(sends, cases);
        assert!(body.nodes.len() <= 16 * cases + 8);
        assert!(body.steps.len() <= 16 * cases + 8);
        assert!(FRESH_RETURN_EVENTS.get() <= 32 * cases + 16);
        assert!(RECEIVER_RESOLUTIONS.get() <= 16 * cases + 8);
        assert!(work.total() <= 64 * cases + 16);
        println!(
            "select cases={cases} sends={sends} nodes={} steps={} events={} resolutions={} work={work:?}",
            body.nodes.len(),
            body.steps.len(),
            FRESH_RETURN_EVENTS.get(),
            RECEIVER_RESOLUTIONS.get()
        );
    }
}

#[test]
fn interface_sync_select_send_unresolved_channel_is_opaque() {
    for source in [
        "fn send(c:Missing){c.send([1]);}",
        "fn send(c:Missing){let x=Channel<Array<i64>>::new();x.send([0]);c.send([1]);}",
        "fn send(c:Missing){select {c.send([1])=>{}}}",
        "fn send(c:Missing){let x=Channel<Array<i64>>::new();x.send([0]);select {c.send([1])=>{}}}",
    ] {
        let (program, ds) =
            crate::parser::Parser::new(crate::lexer::Lexer::new(source).tokenize().unwrap())
                .parse();
        assert!(ds.is_empty(), "{ds:?}");
        let facts = solve(&[("", &program)], &HashMap::new());
        let Item::Function(f) = &program.items[0] else {
            panic!("function")
        };
        assert!(facts[&f.span].unknown);
        assert!(facts[&f.span].order.is_none());
    }
}

#[test]
fn interface_sync_range_iteration_keeps_scalar_evidence() {
    for (setup, iterable) in [
        ("", "0..2"),
        ("", "(0..2)"),
        ("let r=0..2;", "r"),
        ("let r=range();", "r"),
        ("", "r"),
    ] {
        for body in ["println(i);", "for j in 0..i {defer println(j);}"] {
            let source = format!(
                "fn range()->Range<i64>{{return 0..2;}}fn work(r:Range<i64>){{{setup}for i in {iterable}{{{body}}}}}"
            );
            let (program, ds) =
                crate::parser::Parser::new(crate::lexer::Lexer::new(&source).tokenize().unwrap())
                    .parse();
            assert!(ds.is_empty(), "{ds:?}");
            let Item::Function(f) = &program.items[1] else {
                panic!("work")
            };
            for cached in [false, true] {
                let stored = if cached {
                    program
                        .items
                        .iter()
                        .filter_map(|item| match item {
                            Item::Function(f) => Some((f.body.id, Raw::collect(&f.body))),
                            _ => None,
                        })
                        .collect()
                } else {
                    HashMap::new()
                };
                let facts = solve(&[("", &program)], &stored);
                assert!(!facts[&f.span].unknown, "cached={cached}: {source}");
            }
        }
    }
}

#[test]
fn interface_sync_recovery_fields_use_the_builtin_catalog() {
    for field in ["message", "file", "line", "column"] {
        for body in [
            format!("defer match recover(){{Some(info)=>println(info.{field}),None=>{{}}}}"),
            format!(
                "defer {{let result=recover();match result{{Some(info)=>println(info.{field}),None=>{{}}}}}}"
            ),
        ] {
            let source = format!("fn work(){{{body}}}");
            let (program, ds) =
                crate::parser::Parser::new(crate::lexer::Lexer::new(&source).tokenize().unwrap())
                    .parse();
            assert!(ds.is_empty(), "{ds:?}");
            let Item::Function(f) = &program.items[0] else {
                panic!("work")
            };
            for cached in [false, true] {
                let stored = if cached {
                    HashMap::from([(f.body.id, Raw::collect(&f.body))])
                } else {
                    HashMap::new()
                };
                let facts = solve(&[("", &program)], &stored);
                assert!(!facts[&f.span].unknown, "cached={cached}: {source}");
            }
        }
    }
}
