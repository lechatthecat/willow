#![allow(clippy::unwrap_used, reason = "Integration fixtures fail loudly")]

use serde_json::Value;
use std::{
    fs,
    path::PathBuf,
    process::{Command, Output},
};

struct Fixture(
    PathBuf,
    #[allow(
        dead_code,
        reason = "Serialize compiler subprocesses for the fixture lifetime"
    )]
    std::sync::MutexGuard<'static, ()>,
);
impl Fixture {
    fn new() -> Self {
        static BUILD: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let guard = BUILD
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "willow-positive-effects-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path, guard)
    }
    fn write(&self, path: &str, source: &str) {
        let path = self.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, source).unwrap();
    }
    fn willow(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_willow"))
            .current_dir(&self.0)
            .args(args)
            .output()
            .unwrap()
    }
    fn git(&self, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(&self.0)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }
    fn baseline(&self) -> String {
        self.baseline_files(&["main.wi"])
    }
    fn baseline_files(&self, files: &[&str]) -> String {
        self.git(&["init", "-q"]);
        self.git(&["config", "user.name", "Fixture"]);
        self.git(&["config", "user.email", "fixture@example.invalid"]);
        let mut args = vec!["add"];
        args.extend_from_slice(files);
        self.git(&args);
        self.git(&["commit", "-qm", "Interaction fixture"]);
        self.git(&["rev-parse", "HEAD"])
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn positive_effect_module_names_and_transfers() {
    let f = Fixture::new();
    f.write("store.wi", "module store; pub effect db; effect hidden; pub fn query()->void uses {db}{} pub fn apply(f:fn()->void)->void uses {|f}{f();} pub fn take(f:fn()->void uses {}){}");
    f.write(
        "mail.wi",
        "module mail; pub effect db; pub fn send()->void uses {db}{}",
    );
    for (name, source, error) in [
        (
            "qualified allow",
            "import store; fn f()->void uses {store::db}{store::query();} fn main(){}",
            None,
        ),
        (
            "qualified reject",
            "import store; fn f()->void uses {}{store::query();} fn main(){}",
            Some("E2610"),
        ),
        (
            "aliased marker",
            "import store::db as query; import store::query as run; fn f()->void uses {query}{run();} fn main(){}",
            None,
        ),
        (
            "distinct modules",
            "import store::db; import mail; @effects(no_db) fn f(){mail::send();} fn main(){}",
            None,
        ),
        (
            "private marker",
            "import store::hidden; fn main(){}",
            Some("E0402"),
        ),
        (
            "callback reject",
            "import store; fn loud()->void uses {console}{} fn f()->void uses {}{store::apply(loud);} fn main(){}",
            Some("E2610"),
        ),
        (
            "callback allow",
            "import store; fn quiet()->void uses {}{} fn f()->void uses {}{store::apply(quiet);} fn main(){}",
            None,
        ),
        (
            "transfer reject",
            "import store; fn loud(){println(1);} fn main(){store::take(loud);}",
            Some("E2610"),
        ),
        (
            "transfer allow",
            "import store; fn quiet(){} fn main(){store::take(quiet);}",
            None,
        ),
    ] {
        f.write("main.wi", source);
        let out = f.willow(&["check", "main.wi"]);
        if let Some(error) = error {
            assert!(
                !out.status.success() && text(&out).contains(error),
                "{name}: {}",
                text(&out)
            );
        } else {
            assert!(out.status.success(), "{name}: {}", text(&out));
        }
    }
    for (contract, suggestion) in [
        ("fn f()->void uses {databse}{}", "did you mean `database`"),
        (
            "@effects(no_databse) fn f(){}",
            "did you mean `no_database`",
        ),
    ] {
        f.write(
            "main.wi",
            &format!("import store::db as database; {contract} fn main(){{}}"),
        );
        let out = f.willow(&["check", "main.wi"]);
        assert!(
            !out.status.success() && text(&out).contains(suggestion),
            "{}",
            text(&out)
        );
    }
}

#[test]
fn positive_effect_queries_and_edit_policies() {
    let f = Fixture::new();
    let original = "effect db; fn entry()->void uses {}{} fn caller(){entry();} fn main(){}";
    f.write("main.wi", original);
    let base = f.baseline();
    f.write("main.wi", &original.replace("uses {}", "uses {db}"));
    let out = f.willow(&[
        "effects", "caller", "--source", "main.wi", "--format", "json",
    ]);
    assert!(out.status.success(), "{}", text(&out));
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        value["result"]["interactions"]["names"],
        serde_json::json!(["db"])
    );
    let out = f.willow(&["effects", "entry", "--source", "main.wi"]);
    assert!(
        out.status.success()
            && text(&out).contains("uses { db }")
            && text(&out).contains("effect db"),
        "{}",
        text(&out)
    );
    for format in ["json", "human"] {
        let out = f.willow(&["impact", "entry", "--source", "main.wi", "--format", format]);
        assert!(
            out.status.success() && text(&out).contains("db"),
            "impact {format}: {}",
            text(&out)
        );
        if format == "json" {
            assert!(text(&out).contains("interactions"), "{}", text(&out));
        }
    }
    let out = f.willow(&[
        "verify-edit",
        "--base",
        &base,
        "--schema",
        "v3",
        "--format",
        "json",
        "--fail-on",
        "effect-growth",
    ]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        value["changes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|change| change["effects"]["added"]
                .as_array()
                .is_some_and(|added| added.iter().any(|effect| effect == "effect:db"))),
        "{value}"
    );
    let out = f.willow(&[
        "verify-edit",
        "--base",
        &base,
        "--schema",
        "v3",
        "--format",
        "text",
        "--fail-on",
        "contract-removal",
    ]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    f.write("main.wi", original);
    let out = f.willow(&[
        "verify-edit",
        "--base",
        &base,
        "--schema",
        "v3",
        "--format",
        "json",
        "--fail-on",
        "effect-growth",
    ]);
    assert!(out.status.success(), "{}", text(&out));
}

#[test]
fn positive_effect_executable_family_sharing() {
    use object::{Object, ObjectSymbol};
    let f = Fixture::new();
    for (index, order) in [
        "let a = identity(quiet); let b = identity(loud);",
        "let b = identity(loud); let a = identity(quiet);",
    ]
    .iter()
    .enumerate()
    {
        f.write("main.wi", &format!("fn identity<T>(x:T)->T{{return x;}} fn quiet()->i64 uses {{}}{{return 3;}} fn loud()->i64 uses {{console}}{{println(4);return 5;}} fn main(){{{order} println(a());println(b());}}"));
        let executable =
            f.0.join(format!("program-{index}{}", std::env::consts::EXE_SUFFIX));
        let out = Command::new(env!("CARGO_BIN_EXE_willow"))
            .current_dir(&f.0)
            .env("WILLOW_KEEP_OBJECT", "1")
            .args(["build", "main.wi", "-o", executable.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out));
        let output = Command::new(&executable).output().unwrap();
        assert!(output.status.success(), "{}", text(&output));
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n"),
            "3\n4\n5\n"
        );
        let bytes =
            fs::read(executable.with_extension(if cfg!(windows) { "obj" } else { "o" })).unwrap();
        let file = object::File::parse(bytes.as_slice()).unwrap();
        let definitions: Vec<_> = file
            .symbols()
            .filter(|symbol| symbol.is_definition() && symbol.kind() == object::SymbolKind::Text)
            .filter_map(|symbol| symbol.name().ok().map(str::to_owned))
            .filter(|name| {
                name.trim_start_matches('_').starts_with("identity$mono$")
                    && name.matches('$').count() == 2
            })
            .collect();
        assert_eq!(
            definitions.len(),
            1,
            "effect-only specialization emitted multiple bodies: {definitions:?}"
        );
    }
}

#[test]
fn positive_effect_generic_classes_and_captures() {
    use object::{Object, ObjectSymbol};
    for (name, prefix, expression, expected, selected, count) in [
        (
            "class",
            "class Box<T>{pub value:T; pub fn get(self)->T{return self.value;} pub fn other(self)->T{return self.value;}}",
            "let a=new Box(quiet);let b=new Box(loud);let af=a.get();let bf=b.other();println(af());println(bf());",
            "3\n4\n5\n",
            "Box$mono$",
            1usize,
        ),
        (
            "capture",
            "fn wrap<T>(v:T)->fn()->T{return || v;}",
            "let a=wrap(quiet);let b=wrap(loud);let af=a();let bf=b();println(af());println(bf());",
            "3\n4\n5\n",
            "wrap$mono$",
            1usize,
        ),
        (
            "nested capture",
            "fn wrap<T>(v:T)->fn()->fn()->T{return || || v;}",
            "let a=wrap(quiet);let b=wrap(loud);let aa=a();let bb=b();let af=aa();let bf=bb();println(af());println(bf());",
            "3\n4\n5\n",
            "wrap$mono$",
            1usize,
        ),
    ] {
        let f = Fixture::new();
        f.write("main.wi", &format!("{prefix} fn quiet()->i64 uses {{}}{{return 3;}} fn loud()->i64 uses {{console}}{{println(4);return 5;}} fn main(){{{expression}}}"));
        let executable = f.0.join(format!("program{}", std::env::consts::EXE_SUFFIX));
        let out = Command::new(env!("CARGO_BIN_EXE_willow"))
            .current_dir(&f.0)
            .env("WILLOW_KEEP_OBJECT", "1")
            .args(["build", "main.wi", "-o", executable.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(out.status.success(), "{name}: {}", text(&out));
        let output = Command::new(&executable).output().unwrap();
        assert!(output.status.success(), "{name}: {}", text(&output));
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n"),
            expected,
            "{name}"
        );
        let bytes =
            fs::read(executable.with_extension(if cfg!(windows) { "obj" } else { "o" })).unwrap();
        let file = object::File::parse(bytes.as_slice()).unwrap();
        let definitions: Vec<_> = file
            .symbols()
            .filter(|symbol| symbol.is_definition())
            .filter_map(|symbol| symbol.name().ok().map(str::to_owned))
            .filter(|symbol| {
                symbol.trim_start_matches('_').starts_with(selected)
                    && if name == "class" {
                        symbol.ends_with("$descriptor")
                    } else {
                        symbol.matches('$').count() == 2
                    }
            })
            .collect();
        assert_eq!(definitions.len(), count, "{name}: {definitions:?}");
    }
}

#[test]
fn positive_effect_shared_static_invariance() {
    let f = Fixture::new();
    for (name, field, rejected) in [
        ("compatible", "pub static count:i64=0;", false),
        ("incompatible", "pub static values:Array<T>=[];", true),
    ] {
        for order in [
            "let a=new Cell<fn()->i64 uses {}>();let b=new Cell<fn()->i64 uses {console}>();",
            "let b=new Cell<fn()->i64 uses {console}>();let a=new Cell<fn()->i64 uses {}>();",
        ] {
            f.write(
                "main.wi",
                &format!(
                    "import std::collections::Array; class Cell<T>{{{field}}} fn main(){{{order}}}"
                ),
            );
            let out = f.willow(&["check", "main.wi"]);
            if rejected {
                assert!(
                    !out.status.success()
                        && text(&out).contains("incompatible views of shared static storage"),
                    "{name}: {}",
                    text(&out)
                );
            } else {
                assert!(out.status.success(), "{name}: {}", text(&out));
            }
        }
    }
}

#[test]
fn positive_effect_package_and_rust_boundaries() {
    let f = Fixture::new();
    f.write(
        "project.toml",
        "[project]\nname='app'\nversion='0.1.0'\n[dependencies]\nexternal={path='dependency'}\n",
    );
    f.write(
        "dependency/project.toml",
        "[willow]\nmanifest-version=1\n[project]\nname='dependency'\nversion='0.1.0'\n",
    );
    f.write(
        "dependency/src/store.wi",
        "module store; pub effect db; pub fn query()->void uses {db}{}",
    );
    f.write("src/native.rs", "pub fn answer() -> i64 { 42 }");
    f.write(
        "src/wrapper.wi",
        "module wrapper; import native; pub fn answer()->i64{return native::answer();}",
    );
    for (name, source, rejected) in [
        (
            "package allowed",
            "import external::store; fn f()->void uses {store::db}{store::query();} fn main(){}",
            false,
        ),
        (
            "package prohibited",
            "import external::store; fn f()->void uses {}{store::query();} fn main(){}",
            true,
        ),
        (
            "Rust unknown positive",
            "import native; fn f()->i64 uses {}{return native::answer();} fn main(){}",
            true,
        ),
        (
            "Rust unknown named negative",
            "import native; effect db; @effects(no_db) fn f()->i64{return native::answer();} fn main(){}",
            true,
        ),
        (
            "Rust transitive named negative",
            "import wrapper; effect db; @effects(no_db) fn f()->i64{return wrapper::answer();} fn main(){}",
            true,
        ),
        (
            "Rust unbounded",
            "import native; fn f()->i64{return native::answer();} fn main(){}",
            false,
        ),
    ] {
        f.write("src/main.wi", source);
        let out = f.willow(&["check", "."]);
        if rejected {
            assert!(
                !out.status.success() && text(&out).contains("E2610"),
                "{name}: {}",
                text(&out)
            );
        } else {
            assert!(out.status.success(), "{name}: {}", text(&out));
        }
    }
}

#[test]
fn positive_effect_abstract_contract_queries() {
    let f = Fixture::new();
    let original = "effect db; interface Reader {fn read(self)->void uses {};} fn main(){}";
    f.write("main.wi", original);
    let base = f.baseline();
    f.write("main.wi", &original.replace("uses {}", "uses {db}"));
    let out = f.willow(&[
        "effects",
        "Reader::read",
        "--source",
        "main.wi",
        "--format",
        "json",
    ]);
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        value["result"]["interactions"]["declared"]["markers"],
        serde_json::json!(["db"]),
        "{}",
        text(&out)
    );
    let out = f.willow(&[
        "verify-edit",
        "--base",
        &base,
        "--schema",
        "v3",
        "--format",
        "json",
        "--fail-on",
        "contract-removal",
    ]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
}

#[test]
fn positive_effect_removal_policies() {
    for (name, before, after, policy) in [
        (
            "upper bound removed",
            "fn f()->void uses {}{} fn main(){}",
            "fn f()->void {} fn main(){}",
            "effect-growth",
        ),
        (
            "named prohibition removed",
            "effect db; @effects(no_db) fn f(){} fn main(){}",
            "effect db; fn f(){} fn main(){}",
            "contract-removal",
        ),
        (
            "entry marker removed",
            "effect db; fn f()->void uses {db}{} fn main(){}",
            "effect db; fn f()->void{} fn main(){}",
            "contract-removal",
        ),
        (
            "mixed guarantee directions",
            "@effects(no_alloc) fn f()->void uses {console}{} fn main(){}",
            "fn f()->void uses {}{} fn main(){}",
            "contract-removal",
        ),
    ] {
        let f = Fixture::new();
        f.write("main.wi", before);
        let base = f.baseline();
        f.write("main.wi", after);
        for format in ["json", "text"] {
            let out = f.willow(&[
                "verify-edit",
                "--base",
                &base,
                "--schema",
                "v3",
                "--format",
                format,
                "--fail-on",
                policy,
            ]);
            assert_eq!(
                out.status.code(),
                Some(1),
                "{name} {format}: {}",
                text(&out)
            );
            if name == "mixed guarantee directions" && format == "json" {
                let value: Value = serde_json::from_slice(&out.stdout).unwrap();
                assert!(
                    value["changes"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|change| change["contract"]["change"] == "changed"),
                    "{value}"
                );
            }
        }
    }
    let f = Fixture::new();
    f.write("main.wi", "effect db; fn main(){}");
    let base = f.baseline();
    f.write("main.wi", "fn main(){}");
    let out = f.willow(&[
        "verify-edit",
        "--base",
        &base,
        "--schema",
        "v3",
        "--format",
        "json",
    ]);
    assert!(
        out.status.success() && text(&out).contains("removed") && text(&out).contains("effect"),
        "{}",
        text(&out)
    );
}

#[test]
fn positive_effect_imported_generic_default_runs() {
    let f = Fixture::new();
    f.write("callbacks.wi","module callbacks; pub interface Runner<T>{fn copy(self,v:T)->T{return v;}} pub class Box<T> implements Runner<T>{}");
    for order in [
        "let a=new Box<fn()->i64 uses {}>();let b=new Box<fn()->i64 uses {console}>();",
        "let b=new Box<fn()->i64 uses {console}>();let a=new Box<fn()->i64 uses {}>();",
    ] {
        f.write("main.wi",&format!("import callbacks::Box; fn quiet()->i64 uses {{}}{{return 3;}} fn loud()->i64 uses {{console}}{{println(4);return 5;}} fn main(){{{order} let af=a.copy(quiet);let bf=b.copy(loud);println(af());println(bf());}}"));
        let out = f.willow(&["run", "main.wi"]);
        assert!(out.status.success(), "{}", text(&out));
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n"),
            "3\n4\n5\n"
        );
    }
}

#[test]
fn positive_effect_instance_count_does_not_multiply_executable_families() {
    use object::{Object, ObjectSymbol};
    let f = Fixture::new();
    let mut baseline_helpers = None;
    for instances in [1, 4, 16] {
        let mut source = String::from("fn wrap<T>(value:T)->fn()->T{return ||value;} ");
        let mut body = String::new();
        for i in 0..instances {
            source.push_str(&format!(
                "effect e{i}; fn f{i}()->i64 uses {{e{i}}}{{return {i};}} "
            ));
            body.push_str(&format!(
                "let w{i}=wrap(f{i});let g{i}=w{i}();println(g{i}());"
            ));
        }
        source.push_str(&format!("fn main(){{{body}}}"));
        f.write("main.wi", &source);
        let executable = f.0.join(format!(
            "scaled-{instances}{}",
            std::env::consts::EXE_SUFFIX
        ));
        let out = Command::new(env!("CARGO_BIN_EXE_willow"))
            .current_dir(&f.0)
            .env("WILLOW_KEEP_OBJECT", "1")
            .args(["build", "main.wi", "-o", executable.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out));
        let out = Command::new(&executable).output().unwrap();
        assert!(out.status.success(), "{}", text(&out));
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n"),
            (0..instances).map(|i| format!("{i}\n")).collect::<String>()
        );
        let bytes =
            fs::read(executable.with_extension(if cfg!(windows) { "obj" } else { "o" })).unwrap();
        let file = object::File::parse(bytes.as_slice()).unwrap();
        let symbols: Vec<_> = file
            .symbols()
            .filter(|s| s.is_definition() && s.kind() == object::SymbolKind::Text)
            .filter_map(|s| s.name().ok())
            .collect();
        let roots = symbols
            .iter()
            .filter(|n| {
                n.trim_start_matches('_').starts_with("wrap$mono$") && n.matches('$').count() == 2
            })
            .count();
        let lambdas = symbols
            .iter()
            .filter(|n| {
                n.trim_start_matches('_').starts_with("$lambda.") && n.matches('$').count() == 1
            })
            .count();
        let lambda_helpers = symbols
            .iter()
            .filter(|n| n.contains("$lambda.") && n.matches('$').count() > 1)
            .count();
        assert_eq!(roots, 1, "{symbols:?}");
        assert_eq!(lambdas, 1, "{symbols:?}");
        assert_eq!(
            lambda_helpers,
            *baseline_helpers.get_or_insert(lambda_helpers),
            "{symbols:?}"
        );
        eprintln!(
            "positive executable semantic_instances={instances} roots={roots} lambdas={lambdas} lambda_helpers={lambda_helpers}"
        );
    }
}

#[test]
fn positive_effect_compatible_static_cell_is_shared_at_runtime() {
    let f = Fixture::new();
    for imported in [false, true] {
        let class = "fn seed()->i64{println(99);return 0;} pub class Cell<T>{pub static mut count:i64=seed();pub fn bump(self)->i64{Cell::count=Cell::count+1;return Cell::count;}}";
        let prefix = if imported {
            f.write("cells.wi", &format!("module cells; {class}"));
            "import cells::Cell;"
        } else {
            class
        };
        f.write("main.wi", &format!("{prefix} fn main(){{let a=new Cell<fn()->i64 uses {{}}>();let b=new Cell<fn()->i64 uses {{console}}>();println(a.bump());println(b.bump());println(a.bump());}}"));
        let out = f.willow(&["run", "main.wi"]);
        assert!(out.status.success(), "imported={imported}: {}", text(&out));
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n"),
            "99\n1\n2\n3\n"
        );
    }
}

#[test]
fn positive_effect_shared_static_invariance_across_modules() {
    let f = Fixture::new();
    f.write("cells.wi","module cells; import std::collections::Array; pub class Cell<T>{pub static values:Array<T>=[];}");
    f.write(
        "left.wi",
        "module left; import cells::Cell; pub fn make(){let a=new Cell<fn()->i64 uses {}>();}",
    );
    f.write("right.wi","module right; import cells::Cell; pub fn make(){let b=new Cell<fn()->i64 uses {console}>();}");
    for imports in ["import left; import right;", "import right; import left;"] {
        f.write(
            "main.wi",
            &format!("{imports} fn main(){{left::make();right::make();}}"),
        );
        let out = f.willow(&["check", "main.wi"]);
        assert!(
            !out.status.success()
                && text(&out).contains("incompatible views of shared static storage"),
            "{}",
            text(&out)
        );
    }
}

#[test]
fn positive_effect_shared_family_preserves_callback_hazards() {
    let f = Fixture::new();
    for order in [
        "let q=relay(quiet,use_quiet);let h=relay(fail,use_broad);",
        "let h=relay(fail,use_broad);let q=relay(quiet,use_quiet);",
    ] {
        f.write("main.wi", &format!("fn relay<T>(x:T,f:fn(T)->i64)->i64{{return f(x);}} fn quiet()->i64 uses {{}}{{return 3;}} fn fail()->i64 uses {{console}}{{panic(\"expected callback panic\");}} fn use_quiet(f:fn()->i64 uses {{}})->i64{{return f();}} fn use_broad(f:fn()->i64 uses {{console}})->i64{{return f();}} fn main(){{{order} println(q+h);}}"));
        let executable = f.0.join(format!("hazards{}", std::env::consts::EXE_SUFFIX));
        let out = f.willow(&["build", "main.wi", "-o", executable.to_str().unwrap()]);
        assert!(out.status.success(), "{}", text(&out));
        let out = Command::new(&executable).output().unwrap();
        assert!(
            !out.status.success() && text(&out).contains("expected callback panic"),
            "{}",
            text(&out)
        );
    }
}

#[test]
fn positive_effect_negative_alias_identity() {
    for (declaration, body) in [
        ("@effects(no_selected) fn f(){}", ""),
        ("class C{@effects(no_selected) pub fn f(self){}}", ""),
        ("interface I{@effects(no_selected) fn f(self);}", ""),
        ("@effects(no_selected) fn f<T>(x:T){}", "f(1);"),
        (
            "class C<T>{@effects(no_selected) pub fn f(self,x:T){}}",
            "new C<i64>().f(1);",
        ),
        (
            "interface I<T>{@effects(no_selected) fn f(self,x:T);} class D implements I<i64>{pub fn f(self,x:i64){}}",
            "new D().f(1);",
        ),
    ] {
        for rebind in [false, true] {
            let f = Fixture::new();
            for name in ["a", "b"] {
                f.write(
                    &format!("{name}.wi"),
                    &format!("module {name}; pub effect db;"),
                );
            }
            let before = format!("import a::db as selected; {declaration} fn main(){{{body}}}");
            f.write("main.wi", &before);
            let base = f.baseline_files(&["main.wi", "a.wi", "b.wi"]);
            let after = if rebind {
                before.replace("a::db", "b::db")
            } else {
                before.replace("selected", "renamed")
            };
            f.write("main.wi", &after);
            let out = f.willow(&[
                "verify-edit",
                "--base",
                &base,
                "--schema",
                "v3",
                "--format",
                "json",
                "--fail-on",
                "contract-removal",
            ]);
            assert_eq!(
                out.status.code(),
                Some(i32::from(rebind)),
                "{declaration} rebind={rebind}: {}",
                text(&out)
            );
            let report: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_ne!(report["status"], "incomplete", "{}", text(&out));
            let changes = report["changes"].as_array().unwrap();
            if rebind {
                assert!(
                    changes.iter().any(|change| {
                        let contract = &change["contract"];
                        contract["base"].as_array().is_some_and(|names| {
                            names
                                .iter()
                                .any(|name| name.as_str().is_some_and(|n| n.ends_with("::a::db")))
                        }) && contract["target"].as_array().is_some_and(|names| {
                            names
                                .iter()
                                .any(|name| name.as_str().is_some_and(|n| n.ends_with("::b::db")))
                        }) && contract["change"] != "unchanged"
                    }),
                    "missing canonical prohibition change: {}",
                    text(&out)
                );
            } else {
                assert!(
                    changes
                        .iter()
                        .all(|change| change["contract"]["change"] == "unchanged"),
                    "alias rename changed a contract: {}",
                    text(&out)
                );
            }
        }
    }
}

#[test]
fn positive_effect_flow_slots_stay_out_of_executable_identity() {
    use object::{Object, ObjectSymbol};
    let f = Fixture::new();
    let mut baseline = None;
    for depth in [1, 4, 16] {
        let source = format!(
            "effect marker; fn quiet()->i64{{return 7;}} fn wrap<T>(value:T)->fn()->T{{return ||value;}} fn main(){{let mut f=quiet;{}let w=wrap(f);f=quiet;let g=w();println(g());{}}}",
            "for _ in 0..1 {".repeat(depth),
            "}".repeat(depth)
        );
        f.write("main.wi", &source);
        let executable =
            f.0.join(format!("flow-{depth}{}", std::env::consts::EXE_SUFFIX));
        let out = Command::new(env!("CARGO_BIN_EXE_willow"))
            .current_dir(&f.0)
            .env("WILLOW_KEEP_OBJECT", "1")
            .args(["build", "main.wi", "-o", executable.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out));
        let out = Command::new(&executable).output().unwrap();
        assert!(out.status.success(), "{}", text(&out));
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "7");
        let bytes =
            fs::read(executable.with_extension(if cfg!(windows) { "obj" } else { "o" })).unwrap();
        let file = object::File::parse(bytes.as_slice()).unwrap();
        let symbols: Vec<_> = file
            .symbols()
            .filter(|s| s.is_definition() && s.kind() == object::SymbolKind::Text)
            .filter_map(|s| s.name().ok())
            .collect();
        assert!(symbols.iter().all(|s| !s.contains("$flow")), "{symbols:?}");
        let counts = (
            symbols
                .iter()
                .filter(|n| {
                    n.trim_start_matches('_').starts_with("wrap$mono$")
                        && n.matches('$').count() == 2
                })
                .count(),
            symbols.iter().filter(|n| n.contains("$lambda.")).count(),
        );
        assert_eq!(counts.0, 1, "{symbols:?}");
        assert_eq!(counts, *baseline.get_or_insert(counts));
        eprintln!(
            "flow executable depth={depth} roots={} lambda_symbols={}",
            counts.0, counts.1
        );
    }
}

#[test]
fn positive_effect_imported_storage_and_future_domains() {
    let f = Fixture::new();
    f.write("boxes.wi", "module boxes; pub class Box<T>{pub value:T;pub fn get(self)->T{return self.value;}} pub fn factory<T>(seed:T)->fn(T)->T{return |x:T|x;} pub class Factory{pub fn make<T>(self,seed:T)->fn(T)->T{return |x:T|x;}}");
    for (imports, constructor) in [
        ("import boxes::Box as Holder;", "Holder"),
        ("import boxes;", "boxes::Box"),
    ] {
        for marker in ["", "effect unused;"] {
            f.write("main.wi", &format!("{imports}{marker}fn quiet(){{}}fn loud(){{println(1);}}fn main(){{let b=new {constructor}(quiet);b.value=loud;let f=b.get();}}"));
            let out = f.willow(&["check", "main.wi"]);
            assert!(out.status.success(), "{}", text(&out));
        }
    }
    for (body, rejected) in [
        ("let b=new Box(quiet);b.value=loud;take(b.get());", true),
        (
            "let b=new Box<fn()->void uses {}>(bounded);take(b.get());",
            false,
        ),
        (
            "let b=new Box<fn()->void uses {}>(bounded);b.value=loud;",
            true,
        ),
        ("let id=factory(quiet);take(id(loud));", true),
        ("let id=factory(bounded);take(id(bounded));", false),
        (
            "let maker=new Factory();let id=maker.make(quiet);take(id(loud));",
            true,
        ),
        (
            "let maker=new Factory();let id=maker.make(bounded);take(id(bounded));",
            false,
        ),
        (
            "let a:Items<fn()->void uses {}>=[bounded];take(a[0]);",
            false,
        ),
        ("let a:Items<fn()->void uses {}>=[bounded];a[0]=loud;", true),
    ] {
        f.write("main.wi", &format!("import boxes::Box;
import boxes::factory;import boxes::Factory;import std::collections::Array as Items;fn quiet(){{}} fn bounded()->void uses {{}}{{}} fn loud(){{println(1);}}fn take(f:fn()->void uses {{}}){{}}fn main(){{{body}}}"));
        for _ in 0..2 {
            let out = f.willow(&["check", "main.wi"]);
            assert_eq!(out.status.success(), !rejected, "{body}: {}", text(&out));
            if rejected {
                assert!(
                    text(&out).contains("E0201") || text(&out).contains("E2610"),
                    "{}",
                    text(&out)
                );
            }
        }
    }
}

#[test]
fn positive_effect_field_transfer_producer_survives_rechecking() {
    let f = Fixture::new();
    f.write(
        "storage.wi",
        "module storage;pub class Box<T>{pub value:T;}",
    );
    for (declaration, class) in [
        ("class Box<T>{pub value:T;}", "Box"),
        ("import storage::Box as Holder;", "Holder"),
        ("import storage;", "storage::Box"),
    ] {
        for marker in ["", "effect unused;"] {
            for nested in [false, true] {
                for (value, valid) in [("quiet", true), ("loud", false)] {
                    let (ty, initial, assigned) = if nested {
                        (
                            "Maybe<fn()->void uses {}>",
                            "Maybe::Some(quiet)",
                            format!("Maybe::Some({value})"),
                        )
                    } else {
                        ("fn()->void uses {}", "quiet", value.to_owned())
                    };
                    f.write("main.wi", &format!("{declaration}{marker}enum Maybe<T>{{Some(T),None}}fn quiet(){{}}fn loud(){{println(1);}}fn main(){{let b=new {class}<{ty}>({initial});b.value={assigned};}}"));
                    for _ in 0..2 {
                        let out = f.willow(&["check", "main.wi"]);
                        assert_eq!(
                            out.status.success(),
                            valid,
                            "{class} {marker} {nested} {value}: {}",
                            text(&out)
                        );
                        if !valid {
                            assert!(text(&out).contains("E2610"), "{}", text(&out));
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn positive_effect_failed_guard_imported_callbacks() {
    let f = Fixture::new();
    for marked in [false, true] {
        let loud = if marked {
            "pub effect db; pub fn loud()->void uses {db}{}"
        } else {
            "pub fn loud(){println(1);}"
        };
        f.write("callbacks.wi", &format!("pub fn quiet(){{}}{loud}"));
        for guard in ["change()", "let Some(1) = change_o()", "true && change()"] {
            for (write, valid) in [("quiet", true), ("loud", false), ("quiet", true)] {
                f.write("main.wi", &format!("import callbacks;fn take(f:fn()->void uses {{}}){{f();}}fn main(){{let mut value=callbacks::quiet;let change=||{{value=callbacks::{write};return false;}};let change_o=||{{value=callbacks::{write};return Option::Some(0);}};match 0{{_ if {guard}=>{{return;}},_=>{{take(value);}}}}}}"));
                let out = f.willow(&["check", "main.wi"]);
                assert_eq!(out.status.success(), valid, "{}", text(&out));
                if valid {
                    let out = f.willow(&["run", "main.wi"]);
                    assert!(out.status.success(), "{}", text(&out));
                    assert!(out.stdout.is_empty(), "{}", text(&out));
                } else {
                    assert!(text(&out).contains("E2610"), "{}", text(&out));
                    assert!(text(&out).contains("loud"), "{}", text(&out));
                }
            }
        }
    }
}
