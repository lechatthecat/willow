use super::*;

#[test]
fn interface_sync_access_depth_and_fanout() {
    for depth in [4, 16, 64] {
        for fanout in [1, 8, 32] {
            let mut source = String::from(
                "interface I{fn run(self);}fn h0(){let c=Channel<i64>::new();c.send(1);let a=AtomicI64::new(0);a.add(1);}",
            );
            for i in 1..=depth {
                source.push_str(&format!("fn h{i}(){{h{}();h{}();}}", i - 1, i - 1));
            }
            for i in 0..fanout {
                source.push_str(&format!("class W{i} implements I{{pub fn run(self){{println(0);h{depth}();println(1);}}}}"));
            }
            source.push_str("fn observe(i:I){i.run();}");
            super::super::ACCESS_PEAK.set(0);
            let ds = interface_errors(&source);
            assert!(ds.is_empty(), "depth={depth} fanout={fanout}: {ds:?}");
            let peak = super::super::ACCESS_PEAK.get();
            assert!(
                peak > 0 && peak <= 128 * (depth + fanout + 1),
                "depth={depth} fanout={fanout} peak={peak}"
            );
            println!("interface access depth={depth} fanout={fanout} peak={peak}");
        }
    }
}

#[test]
fn interface_sync_local_field_and_parameter_matrix() {
    for (ty, init, operation) in [
        ("Mutex<i64>", "Mutex::new(0)", "lock h as mut n {n=1;}"),
        (
            "RwLock<i64>",
            "RwLock::new(0)",
            "lock write h as mut n {n=1;}",
        ),
        ("Channel<i64>", "Channel<i64>::new()", "h.send(1);h.recv();"),
        (
            "Channel<i64>",
            "Channel<i64>::new()",
            "select {h.send(1)=>{}}",
        ),
        (
            "Channel<i64>",
            "Channel<i64>::new()",
            "select {let n=h.recv()=>{println(n);}}",
        ),
        (
            "Channel<i64>",
            "Channel<i64>::with_capacity(2)",
            "h.send(1);h.recv();",
        ),
        ("AtomicI64", "AtomicI64::new(0)", "h.add(1);h.load();"),
        (
            "AtomicBool",
            "AtomicBool::new(false)",
            "h.store(true);h.load();",
        ),
    ] {
        for origin in ["local", "field", "parameter"] {
            for helper in [false, true] {
                for annotation in [false, true] {
                    let setup = match origin {
                        "local" => format!(
                            "let h{}={init};",
                            if annotation {
                                format!(":{ty}")
                            } else {
                                String::new()
                            }
                        ),
                        "field" => "let h=self.h;".into(),
                        _ => String::new(),
                    };
                    let params = if origin == "parameter" {
                        format!(",h:{ty}")
                    } else {
                        String::new()
                    };
                    let fields = if origin == "field" {
                        format!("pub h:{ty};")
                    } else {
                        String::new()
                    };
                    let body = if helper { "helper(h);" } else { operation };
                    let args = if origin == "parameter" { init } else { "" };
                    for (input, receiver) in [("I", "i"), ("&I", "i"), ("Array<I>", "i[0]")] {
                        let source = format!(
                            "fn helper(h:{ty}){{{operation}}} interface I{{fn run(self{params});}} class Worker implements I{{{fields}pub fn run(self{params}){{println(0);{setup}{body}println(1);}}}}fn run(i:{input}){{{receiver}.run({args});}}"
                        );
                        let ds = interface_errors(&source);
                        assert!(
                            ds.is_empty(),
                            "{origin} helper={helper} annotation={annotation}: {source}: {ds:?}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn interface_sync_original_bodies_and_dispatch_variants() {
    for body in [
        "let c=Channel<i64>::new();c.recv();",
        "let c=Channel<i64>::new();c.recv_opt();",
        "let c=Channel<i64>::new();c.send(1);",
        "let c=AtomicI64::new(0);c.add(1);c.load();",
        "make_and_send();",
        "let c=Channel<i64>::new();send(c);",
        "let c=Channel<i64>::new();select {c.send(1)=>{}}",
        "let c=Channel<i64>::new();select {let x=c.recv()=>{println(x);}}",
        "let c=Channel<i64>::new();let alias=c;alias.send(1);",
        "let c=true?Channel<i64>::new():Channel<i64>::with_capacity(2);c.send(1);",
        "let c=Factory::make();c.send(1);",
        "let a=[0];a.push(1);println(a[0]);",
    ] {
        for implementation in [
            format!(
                "interface I{{fn run(self);}}class Worker implements I{{pub fn run(self){{{body}}}}}"
            ),
            format!("interface I{{fn run(self){{{body}}}}}class Worker implements I{{}}"),
            format!(
                "interface I{{fn run(self);}}open class Base{{pub fn run(self){{{body}}}}}class Worker extends Base implements I{{}}"
            ),
        ] {
            let source = format!(
                "fn make_and_send(){{let c=Channel<i64>::new();c.send(1);}}fn send(c:Channel<i64>){{c.send(1);}}class Factory{{pub static fn make()->Channel<i64>{{Channel<i64>::new()}}}}{implementation}fn run(i:I){{i.run();}}fn main(){{run(new Worker());}}"
            );
            let ds = interface_errors(&source);
            assert!(ds.is_empty(), "{source}: {ds:?}");
        }
    }
    for ty in ["i64", "bool"] {
        let value = if ty == "i64" { "1" } else { "true" };
        let source = format!(
            "interface I<T>{{fn run(self,v:T);}}class Worker implements I<{ty}>{{pub fn run(self,v:{ty}){{let c=Channel<{ty}>::new();c.send(v);c.recv();}}}}fn run(i:I<{ty}>){{i.run({value});}}fn main(){{run(new Worker());}}"
        );
        let ds = interface_errors(&source);
        assert!(ds.is_empty(), "{source}: {ds:?}");
    }
}

#[test]
fn interface_sync_mixed_targets_preserve_ordinary_writes() {
    for reverse in [false, true] {
        let synchronized =
            "class Shared implements I{pub h:AtomicI64;pub fn run(&mut self){self.h.add(1);}}";
        let ordinary = "class Ordinary implements I{pub n:i64;pub fn run(&mut self){self.n=1;}}";
        let implementations = if reverse {
            format!("{ordinary}{synchronized}")
        } else {
            format!("{synchronized}{ordinary}")
        };
        for input in ["I", "&I", "Array<I>"] {
            let receiver = if input == "Array<I>" { "i[0]" } else { "i" };
            let source = format!(
                "interface I{{fn run(&mut self);}}{implementations}fn reject(i:{input}){{{receiver}.run();}}"
            );
            let ds = interface_errors(&source);
            assert!(
                ds.iter().any(|d| d.code == ErrorCode::E0301),
                "{source}: {ds:?}"
            );
        }
    }
    for body in ["self.h.add(1);self.n=1;", "self.n=1;self.h.add(1);"] {
        let source = format!(
            "interface I{{fn run(&mut self);}}class Worker implements I{{pub h:AtomicI64;pub n:i64;pub fn run(&mut self){{{body}}}}}fn reject(i:I){{i.run();}}"
        );
        let ds = interface_errors(&source);
        assert!(
            ds.iter().any(|d| d.code == ErrorCode::E0301),
            "{source}: {ds:?}"
        );
    }
}

#[test]
fn interface_sync_preserves_negative_controls_and_witnesses() {
    for (declarations, body, witness) in [
        (
            "interface I{fn run(&mut self);} class Worker implements I{pub n:i64;pub fn run(&mut self){self.n=1;}}",
            "fn reject(i:I){i.run();}",
            "self.n=1",
        ),
        (
            "class Item{pub n:i64;pub fn change(&mut self){self.n=2;}}interface I{fn run(self,x:Item);}class Worker implements I{pub fn run(self,x:Item){let c=Channel<Item>::new();c.send(x);}}",
            "fn reject(i:I,x:&Item){i.run(x);}",
            "c.send(x)",
        ),
        (
            "class Item{pub n:i64;pub fn change(&mut self){self.n=2;}}class Sink{pub static mut item:Item=new Item(0);}interface I{fn run(self,x:Item);}class Worker implements I{pub fn run(self,x:Item){Sink::item=x;}}",
            "fn reject(i:I,x:&Item){i.run(x);}",
            "Sink::item=x",
        ),
        (
            "class Item{pub n:i64;pub fn change(&mut self){self.n=2;}}interface I{fn run(self);}class Worker implements I{pub item:Item;pub fn run(self){let c=Channel<Item>::new();c.send(self.item);}}",
            "fn reject(i:&I){i.run();}",
            "c.send(self.item)",
        ),
    ] {
        let source = format!("{declarations}{body}");
        let ds = interface_errors(&source);
        assert!(
            ds.iter()
                .any(|d| matches!(d.code, ErrorCode::E0301 | ErrorCode::E2408)),
            "{source}: {ds:?}"
        );
        let full = format!("import std::collections::Array; {source}");
        let at = full.find(witness).unwrap();
        assert!(
            ds.iter().any(|d| d
                .labels
                .iter()
                .any(|l| l.span.start < at + witness.len() && l.span.end > at)),
            "missing implementation witness {witness}: {ds:?}"
        );
        assert!(
            ds.iter().all(|d| !format!("{d:?}").contains("array data")),
            "{ds:?}"
        );
    }
}

#[test]
fn interface_sync_nested_handles_and_payload_controls() {
    for body in [
        "let h=AtomicI64::new(0);let a=[h];a[0].add(1);",
        "let h=Mutex::new([0]);lock h as mut a {a[0]=1;}",
        "let h=RwLock::new([0]);lock write h as mut a {a[0]=1;}",
        "let h=Mutex::new(AtomicI64::new(0));lock h as a {a.add(1);}",
        "let h=Mutex::new(Channel<i64>::new());lock h as c {c.close();}",
        "let h:Channel<i64>=Channel::new();h.send(1);",
        "let h=BlockingCell::new(0);h.set(1);h.get();",
        "let h=BlockingRwCell::new(0);h.write(1);h.read();",
    ] {
        let source = format!(
            "interface I{{fn run(self);}}class Worker implements I{{pub fn run(self){{{body}}}}}fn run(i:I){{i.run();}}"
        );
        let ds = interface_errors(&source);
        assert!(ds.is_empty(), "{source}: {ds:?}");
    }
    for input in ["I", "&I", "Array<I>"] {
        let receiver = if input == "Array<I>" { "i[0]" } else { "i" };
        let declarations = "class Item{pub n:i64;pub fn change(&mut self){self.n=2;}}interface I{fn expose(self)->Item;}class Worker implements I{pub item:Item;pub fn expose(self)->Item{self.item}}";
        let source = format!("{declarations}fn reject(i:{input}){{{receiver}.expose().n=1;}}");
        let ds = interface_errors(&source);
        assert!(
            ds.iter().any(|d| d.code == ErrorCode::E0301),
            "{source}: {ds:?}"
        );
        let source = format!("{declarations}fn read(i:{input})->i64{{{receiver}.expose().n}}");
        let ds = interface_errors(&source);
        assert!(ds.is_empty(), "{source}: {ds:?}");
    }
    for transfer in ["c.send(x);", "select {c.send(x)=>{}}", "send(c,x);"] {
        let source = format!(
            "class Item{{pub n:i64;pub fn change(&mut self){{self.n=2;}}}}fn send(c:Channel<Item>,x:Item){{c.send(x);}}interface I{{fn run(self,x:Item);}}class Worker implements I{{pub fn run(self,x:Item){{let c=Channel<Item>::new();{transfer}}}}}fn reject(i:I,x:&Item){{i.run(x);}}"
        );
        let ds = interface_errors(&source);
        assert!(
            ds.iter().any(|d| d.code == ErrorCode::E2408),
            "{source}: {ds:?}"
        );
    }
    let source = "interface I{fn run(&mut self);}class Worker implements I{pub n:i64;pub fn run(&mut self){self.n=1;}}fn allowed(i:&mut I){i.run();}";
    let ds = interface_errors(source);
    assert!(ds.is_empty(), "{ds:?}");
}

#[test]
fn interface_sync_wait_lock_and_effect_contracts() {
    for body in [
        "let c=Channel<i64>::new();c.recv();",
        "let c=Channel<i64>::new();select {let n=c.recv()=>{}}",
    ] {
        let decl = format!(
            "interface I{{fn run(self);}}class Worker implements I{{pub fn run(self){{{body}}}}}"
        );
        let source =
            format!("{decl}fn reject(i:I){{let m=Mutex::new(0);lock m as n {{i.run();}}}}");
        let ds = interface_errors(&source);
        assert!(
            ds.iter().any(|d| d.code == ErrorCode::E2604),
            "{source}: {ds:?}"
        );
        assert!(!ds.iter().any(|d| d.code == ErrorCode::E2408), "{ds:?}");
        let source = format!("{decl}@effects(no_wait) fn reject(i:I){{i.run();}}");
        let ds = interface_errors(&source);
        assert!(
            ds.iter().any(|d| d.code == ErrorCode::E2610),
            "{source}: {ds:?}"
        );
    }
    let source = "interface I{fn run(self);}class Worker implements I{pub fn run(self){let a=AtomicI64::new(0);a.add(1);}}fn allowed(i:I){let m=Mutex::new(0);lock m as n {i.run();}}";
    let ds = interface_errors(source);
    assert!(ds.is_empty(), "{ds:?}");
}

#[test]
fn interface_sync_cell_aliases_and_unused_constructor_transfers() {
    for (owner, read) in [("BlockingCell", "get"), ("BlockingRwCell", "read")] {
        let helpers = format!(
            "fn get(c:{owner}<Array<i64>>)->Array<i64>{{c.{read}()}}interface I{{fn get(self)->Array<i64>;}}class Worker implements I{{pub c:{owner}<Array<i64>>;pub fn get(self)->Array<i64>{{self.c.{read}()}}}}"
        );
        for body in [format!("c.{read}()[0]=2;"), "get(c)[0]=2;".into()] {
            let source = format!("{helpers}fn reject(c:&{owner}<Array<i64>>){{{body}}}");
            let ds = interface_errors(&source);
            assert!(
                ds.iter().any(|d| d.code == ErrorCode::E0301),
                "{source}: {ds:?}"
            );
        }
        let source = format!("{helpers}fn reject(i:I){{i.get()[0]=2;}}");
        let ds = interface_errors(&source);
        assert!(
            ds.iter().any(|d| d.code == ErrorCode::E0301),
            "{source}: {ds:?}"
        );
        let source = format!("{helpers}fn allowed(){{let c={owner}::new([0]);get(c)[0]=2;}}");
        let ds = interface_errors(&source);
        assert!(ds.is_empty(), "{source}: {ds:?}");
    }
    for owner in ["Mutex", "RwLock", "BlockingCell", "BlockingRwCell"] {
        for body in [
            format!("let unused={owner}::new(x);"),
            "make(x);".to_owned(),
        ] {
            let source = format!(
                "fn make(x:Array<i64>){{let unused={owner}::new(x);}}fn reject(x:&Array<i64>){{{body}}}"
            );
            let ds = interface_errors(&source);
            assert!(
                ds.iter().any(|d| d.code == ErrorCode::E2408),
                "{source}: {ds:?}"
            );
        }
    }
}

#[test]
fn interface_sync_received_collection_matrix() {
    for (ty, operation) in [
        ("Array<i64>", "v[0]=1;"),
        ("Array<i64>", "v.push(1);"),
        ("Array<i64>", "v.pop();"),
        ("Map<i64,i64>", "v.insert(0,1);"),
    ] {
        for origin in ["local", "field", "parameter", "helper"] {
            for receive in ["recv", "helper", "recv_opt", "select"] {
                for style in ["direct", "default", "inherited"] {
                    let setup = match origin {
                        "local" => format!("let c=Channel<{ty}>::new();"),
                        "field" => "let c=self.inbox();".into(),
                        "helper" => "let c=make();".into(),
                        _ => String::new(),
                    };
                    let params = if origin == "parameter" {
                        format!(",c:Channel<{ty}>")
                    } else {
                        String::new()
                    };
                    let body = match receive {
                        "recv" => format!("let v=c.recv();{operation}"),
                        "helper" => format!("let v=receive(c);{operation}"),
                        "recv_opt" => {
                            format!("match c.recv_opt(){{Some(v)=>{{{operation}}},None=>{{}}}}")
                        }
                        _ => format!("select {{let v=c.recv()=>{{{operation}}}}}"),
                    };
                    let method = format!("fn run(self{params}){{{setup}{body}}}");
                    let interface = if style == "default" {
                        format!("interface I{{fn inbox(self)->Channel<{ty}>;{method}}}")
                    } else {
                        format!(
                            "interface I{{fn inbox(self)->Channel<{ty}>;fn run(self{params});}}"
                        )
                    };
                    let implementation = match style {
                        "default" => String::new(),
                        _ => format!("pub {method}"),
                    };
                    let owner = if style == "inherited" {
                        "open class Base"
                    } else {
                        "class Worker implements I"
                    };
                    let subclass = if style == "inherited" {
                        "class Worker extends Base implements I{}"
                    } else {
                        ""
                    };
                    let argument = if origin == "parameter" {
                        format!("Channel<{ty}>::new()")
                    } else {
                        String::new()
                    };
                    let source = format!(
                        "import std::collections::Map;fn receive(c:Channel<{ty}>)->{ty}{{c.recv()}}fn make()->Channel<{ty}>{{Channel<{ty}>::new()}}{interface}{owner}{{pub c:Channel<{ty}>;pub fn inbox(self)->Channel<{ty}>{{self.c}}{implementation}}}{subclass}fn observe(i:I){{i.run({argument});}}"
                    );
                    let ds = interface_errors(&source);
                    assert!(
                        ds.is_empty(),
                        "{origin}/{receive}/{style}: {source}: {ds:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn interface_sync_external_collection_witnesses() {
    for (storage, operation) in [
        ("Array<i64>=[0]", "Sink::row[0]=1;"),
        ("Array<i64>=[0]", "Sink::row.push(1);"),
        ("Array<i64>=[0]", "Sink::row.pop();"),
        ("Map<i64,i64>=Map<i64,i64>::new()", "Sink::row.insert(0,1);"),
    ] {
        for style in ["direct", "default", "inherited"] {
            for unrelated in ["", "let c=Channel<Array<i64>>::new();c.send([0]);"] {
                let method = format!("fn run(self){{{unrelated}{operation}}}");
                let declarations = match style {
                    "default" => format!("interface I{{{method}}}class Worker implements I{{}}"),
                    "inherited" => format!(
                        "interface I{{fn run(self);}}open class Base{{pub {method}}}class Worker extends Base implements I{{}}"
                    ),
                    _ => format!(
                        "interface I{{fn run(self);}}class Worker implements I{{pub {method}}}"
                    ),
                };
                let source = format!(
                    "import std::collections::Map;class Sink{{pub static mut row:{storage};}}{declarations}fn observe(i:I){{i.run();}}"
                );
                let ds = interface_errors(&source);
                if !unrelated.is_empty() {
                    assert!(ds.is_empty(), "{source}: {ds:?}");
                    continue;
                }
                let start =
                    "import std::collections::Array; ".len() + source.find(operation).unwrap();
                let d = ds
                    .iter()
                    .find(|d| d.code == ErrorCode::E2408)
                    .unwrap_or_else(|| panic!("{source}: {ds:?}"));
                assert_eq!(
                    d.message,
                    "cannot establish independence of static storage from a read-only parameter"
                );
                assert_eq!(
                    d.labels[0].message,
                    "this call may write static storage that aliases the parameter"
                );
                assert!(d.labels.iter().any(|l| l.message
                    == "the implementation writes static storage here"
                    && l.span.start >= start
                    && l.span.start < start + operation.len()));
                assert_eq!(
                    d.helps,
                    [
                        "use storage whose independence from the read-only parameter can be established"
                    ]
                );
                assert!(
                    d.array_evidence_witness
                        .is_some_and(|s| s.start >= start && s.start < start + operation.len())
                );
            }
        }
    }
}

#[test]
fn interface_sync_acquired_payload_keeps_borrowed_controls() {
    for body in [
        "let v=flag?c.recv():a;v[0]=1;",
        "let v=c.recv();v[0]=1;Sink::row=a;",
    ] {
        let source = format!(
            "class Sink{{pub static mut row:Array<i64>=[0];}}interface I{{fn run(self,c:Channel<Array<i64>>,a:&Array<i64>,flag:bool);}}class Worker implements I{{pub fn run(self,c:Channel<Array<i64>>,a:&Array<i64>,flag:bool){{{body}}}}}fn observe(i:I,c:Channel<Array<i64>>,a:&Array<i64>){{i.run(c,a,true);}}"
        );
        let ds = interface_errors(&source);
        assert!(
            ds.iter()
                .any(|d| matches!(d.code, ErrorCode::E0301 | ErrorCode::E2408)),
            "{source}: {ds:?}"
        );
    }
    let source = "interface I{fn run(self,c:Channel<Array<Array<i64>>>,a:&Array<i64>);}class Worker implements I{pub fn run(self,c:Channel<Array<Array<i64>>>,a:&Array<i64>){let v=c.recv();v.push(a);}}fn observe(i:I,c:Channel<Array<Array<i64>>>,a:&Array<i64>){i.run(c,a);}";
    let ds = interface_errors(source);
    assert!(ds.iter().any(|d| d.code == ErrorCode::E2408), "{ds:?}");
}

#[test]
fn interface_sync_static_and_acquired_dispatch_orders() {
    for reverse in [false, true] {
        let good = "class Good implements I{pub c:Channel<Array<i64>>;pub fn run(self){let v=self.c.recv();v.push(1);}}";
        let bad = "class Bad implements I{pub h:AtomicI64;pub fn run(self){self.h.add(1);Sink::row.push(1);}}";
        let members = if reverse {
            format!("{bad}{good}")
        } else {
            format!("{good}{bad}")
        };
        let source = format!(
            "class Sink{{pub static mut row:Array<i64>=[0];}}interface I{{fn run(self);}}{members}fn observe(i:I){{i.run();}}"
        );
        let ds = interface_errors(&source);
        let start =
            "import std::collections::Array; ".len() + source.find("Sink::row.push(1)").unwrap();
        assert!(
            ds.iter().any(|d| d
                .array_evidence_witness
                .is_some_and(|s| s.start >= start && s.start < start + 17)),
            "{source}: {ds:?}"
        );
    }
}

#[test]
fn interface_sync_ordered_static_receiver_argument_equivalence() {
    for prefix in [
        "let t=new T(0);t.n=1;",
        "let c=Channel<Array<i64>>::new();c.send([0]);",
    ] {
        for operation in ["Sink::row[0]=1;", "Sink::row.push(1);", "Sink::row.pop();"] {
            let source = format!(
                "class Sink{{pub static mut row:Array<i64>=[0];}}class T{{pub n:i64;}}interface I{{fn log(self);}}class W implements I{{pub rows:Array<i64>;pub fn log(self){{{prefix}{operation}}}pub fn forward(self){{self.log();}}}}fn helper(w:W){{{prefix}{operation}}}fn forwarded(w:W){{helper(w);}}fn direct(w:W){{w.log();w.forward();helper(w);forwarded(w);}}fn dispatch(i:I){{i.log();}}fn inline(w:W){{{operation}}}"
            );
            let ds = interface_errors(&source);
            assert!(ds.is_empty(), "{source}: {ds:?}");
        }
    }
    for source_body in ["self.rows", "a"] {
        for forward in [false, true] {
            let call = if forward {
                "w.forward(&a);"
            } else {
                "w.log(&a);"
            };
            let source = format!(
                "class Sink{{pub static mut row:Array<Array<i64>>=[];}}class T{{pub n:i64;}}interface I{{fn log(self,a:&Array<i64>);fn forward(self,a:&Array<i64>);}}class W implements I{{pub rows:Array<i64>;pub fn log(self,a:&Array<i64>){{let t=new T(0);t.n=1;Sink::row.push({source_body});}}pub fn forward(self,a:&Array<i64>){{self.log(&a);}}}}fn reject(w:&I,a:&Array<i64>){{{call}}}"
            );
            let ds = interface_errors(&source);
            assert!(
                ds.iter().any(|d| d.code == ErrorCode::E2408),
                "{source}: {ds:?}"
            );
        }
    }
    let source = "class Sink{pub static mut row:Array<Array<i64>>=[];}class T{pub n:i64;}fn helper(a:&Array<i64>){let t=new T(0);t.n=1;Sink::row.push(a);}fn forwarded(a:&Array<i64>){helper(&a);}fn reject(a:&Array<i64>){forwarded(&a);}";
    let ds = interface_errors(source);
    assert!(ds.iter().any(|d| d.code == ErrorCode::E2408), "{ds:?}");
}

#[test]
fn interface_sync_static_publication_keeps_conditional_installations() {
    for reverse in [false, true] {
        for forwarded in [false, true] {
            let operations = if reverse {
                "Global::numbers.push(1);Global::row=a;"
            } else {
                "Global::row=a;Global::numbers.push(1);"
            };
            let call = if forwarded {
                "forward(a);"
            } else {
                "helper(a);"
            };
            let source = format!(
                "class Global{{pub static mut row:Array<i64>=[];pub static mut numbers:Array<i64>=[];}}fn helper(a:Array<i64>){{{operations}}}fn forward(a:Array<i64>){{helper(a);}}fn test(a:Array<i64>){{{call}}}"
            );
            let ds = interface_errors(&source);
            assert!(ds.is_empty(), "{source}: {ds:?}");
        }
    }
    for (ty, operation) in [
        ("Array<Array<i64>>", "dest.push(a);"),
        ("Array<Array<i64>>", "dest[0]=a;"),
        ("Map<i64,Array<i64>>", "dest.insert(0,a);"),
    ] {
        for reverse in [false, true] {
            let operations = if reverse {
                format!("Global::numbers.push(1);{operation}")
            } else {
                format!("{operation}Global::numbers.push(1);")
            };
            let source = format!(
                "import std::collections::Map;class Global{{pub static mut numbers:Array<i64>=[];}}fn helper(dest:&mut {ty},a:Array<i64>){{{operations}}}fn forward(dest:&mut {ty},a:Array<i64>){{helper(&mut dest,a);}}"
            );
            let ds = interface_errors(&source);
            assert!(ds.is_empty(), "{source}: {ds:?}");
        }
    }
    for target in ["Global::rows", "alias", "get()"] {
        let source = format!(
            "class Global{{pub static mut rows:Array<Array<i64>>=[];}}fn get()->Array<Array<i64>>{{Global::rows}}fn test(a:Array<i64>){{let alias=Global::rows;{target}.push(a);}}"
        );
        let ds = interface_errors(&source);
        assert!(
            ds.iter().any(|d| d.code == ErrorCode::E2408),
            "{source}: {ds:?}"
        );
    }
}

#[test]
fn interface_sync_publication_diagnostic_priorities() {
    let at = Span::new(1, 2, 1, 1);
    let origin = Span::new(3, 4, 1, 3);
    let other = Span::new(5, 6, 1, 5);
    for same in [false, true] {
        for (reason, definite) in [
            (AccessReason::ElementWrite, true),
            (AccessReason::MutatingInterface("W".into()), false),
            (AccessReason::MutableReference, false),
            (AccessReason::UnprovenCall, false),
            (AccessReason::StaticWrite(at), false),
        ] {
            let mut ds = vec![
                (at, origin, AccessReason::CollectionStore(Some(at))),
                (at, if same { origin } else { other }, reason),
            ];
            let mut shared = ds.clone();
            AccessReason::prioritize_mutations(&mut shared, &HashSet::from([origin]));
            assert_eq!(shared.len(), 2);
            AccessReason::prioritize_mutations(&mut ds, &HashSet::new());
            assert_eq!(ds.len(), if same && definite { 1 } else { 2 });
        }
    }
}

const SELECT_SEND_CONTEXTS: [(&str, &str); 7] = [
    ("", ""),
    ("let t=new Item(0);t.n=1;", ""),
    ("", "let t=new Item(0);t.n=1;"),
    ("let extra=Channel<Array<i64>>::new();extra.send([0]);", ""),
    ("", "let extra=Channel<Array<i64>>::new();extra.send([0]);"),
    ("for n in 0..1 {defer println(n);}", ""),
    ("", "for n in 0..1 {defer println(n);}"),
];

#[test]
fn interface_sync_select_send_payload_matrix() {
    for (ty, value) in [
        ("Array<i64>", "[1]"),
        ("Map<i64,i64>", "Map<i64,i64>::new()"),
        ("Item", "new Item(1)"),
        ("Array<Mutex<Array<i64>>>", "[Mutex::new([1])]"),
        ("Mutex<Array<AtomicI64>>", "Mutex::new([AtomicI64::new(1)])"),
    ] {
        for origin in ["local", "field", "parameter", "helper"] {
            for style in ["direct", "default", "inherited"] {
                for (before, after) in SELECT_SEND_CONTEXTS {
                    for select in [false, true] {
                        let setup = match origin {
                            "local" => format!("let c=Channel<{ty}>::new();"),
                            "field" => "let c=self.inbox();".into(),
                            "helper" => "let c=make();".into(),
                            _ => String::new(),
                        };
                        let params = if origin == "parameter" {
                            format!(",c:Channel<{ty}>")
                        } else {
                            String::new()
                        };
                        let send = if select {
                            format!("select {{c.send({value})=>{{}}}} ")
                        } else {
                            format!("c.send({value});")
                        };
                        let method =
                            format!("fn run(self{params}){{{setup}{before}{send}{after}}}");
                        let interface = if style == "default" {
                            format!("interface I{{fn inbox(self)->Channel<{ty}>;{method}}}")
                        } else {
                            format!(
                                "interface I{{fn inbox(self)->Channel<{ty}>;fn run(self{params});}}"
                            )
                        };
                        let implementation = if style == "default" {
                            String::new()
                        } else {
                            format!("pub {method}")
                        };
                        let owner = if style == "inherited" {
                            "open class Base"
                        } else {
                            "class Worker implements I"
                        };
                        let subclass = if style == "inherited" {
                            "class Worker extends Base implements I{}"
                        } else {
                            ""
                        };
                        let argument = if origin == "parameter" {
                            format!("Channel<{ty}>::new()")
                        } else {
                            String::new()
                        };
                        let source = format!(
                            "import std::collections::Map;class Item{{pub n:i64;pub fn change(&mut self){{self.n=2;}}}}fn make()->Channel<{ty}>{{Channel<{ty}>::new()}}{interface}{owner}{{pub c:Channel<{ty}>;pub fn inbox(self)->Channel<{ty}>{{self.c}}{implementation}}}{subclass}fn observe(i:I){{i.run({argument});}}fn observe_ref(i:&I){{i.run({argument});}}fn observe_first(i:Array<I>){{i[0].run({argument});}}"
                        );
                        let ds = interface_errors(&source);
                        assert!(
                            ds.is_empty(),
                            "{origin}/{style}/select={select}: {source}: {ds:?}"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn interface_sync_select_send_borrowed_witnesses() {
    for receiver in [false, true] {
        for style in ["direct", "default", "inherited"] {
            for (before, after) in SELECT_SEND_CONTEXTS {
                let params = if receiver { "" } else { ",x:Item" };
                let payload = if !receiver {
                    "x"
                } else if style == "default" {
                    "self.item()"
                } else {
                    "self.value"
                };
                let method = format!(
                    "fn run(self{params}){{let c=Channel<Item>::new();{before}select {{c.send({payload})=>{{}}}}{after}}}"
                );
                let interface = if style == "default" {
                    format!("interface I{{fn item(self)->Item;{method}}}")
                } else {
                    format!("interface I{{fn item(self)->Item;fn run(self{params});}}")
                };
                let implementation = if style == "default" {
                    String::new()
                } else {
                    format!("pub {method}")
                };
                let owner = if style == "inherited" {
                    "open class Base"
                } else {
                    "class Worker implements I"
                };
                let subclass = if style == "inherited" {
                    "class Worker extends Base implements I{}"
                } else {
                    ""
                };
                let call = if receiver {
                    "fn reject(i:&I){i.run();}"
                } else {
                    "fn reject(i:I,x:&Item){i.run(x);}"
                };
                let source = format!(
                    "class Item{{pub n:i64;pub fn change(&mut self){{self.n=2;}}}}{interface}{owner}{{pub value:Item;pub fn item(self)->Item{{self.value}}{implementation}}}{subclass}{call}"
                );
                let ds = interface_errors(&source);
                let full = format!("import std::collections::Array; {source}");
                let at = full.find(&format!("c.send({payload})")).unwrap();
                let call_at = full.rfind("i.run(").unwrap();
                assert!(
                    ds.iter().any(|d| d.code == ErrorCode::E2408
                        && d.message.contains("transfer")
                        && d.labels.iter().any(|l| l.span.start >= call_at)
                        && d.labels
                            .iter()
                            .any(|l| l.span.start <= at && l.span.end > at)
                        && !format!("{d:?}").contains("array data")),
                    "{source}: {ds:?}"
                );
            }
        }
    }
}

#[test]
fn interface_sync_select_send_multiple_and_nested_arms() {
    for body in [
        "select {a.send([1])=>{} b.send(new Item(2))=>{} c.send(Map<i64,i64>::new())=>{} d.send([Mutex::new([3])])=>{}}",
        "select {a.send([1])=>{select {b.send(new Item(2))=>{} default=>{}}} sleep(0)=>{} default=>{}}",
        "select {make(a).send(fresh(b))=>{} b.send(new Item(2))=>{}}",
    ] {
        let source = format!(
            "import std::collections::Map;class Item{{pub n:i64;pub fn change(&mut self){{self.n=2;}}}}fn make(a:Channel<Array<i64>>)->Channel<Array<i64>>{{a.send([0]);a}}fn fresh(b:Channel<Item>)->Array<i64>{{b.send(new Item(0));[1]}}interface I{{fn run(self);}}class Worker implements I{{pub fn run(self){{let a=Channel<Array<i64>>::new();let b=Channel<Item>::new();let c=Channel<Map<i64,i64>>::new();let d=Channel<Array<Mutex<Array<i64>>>>::new();{body}}}}}fn observe(i:I){{i.run();}}"
        );
        let ds = interface_errors(&source);
        assert!(ds.is_empty(), "{source}: {ds:?}");
    }
}
