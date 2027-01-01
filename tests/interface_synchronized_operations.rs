#![allow(
    clippy::unwrap_used,
    reason = "Regression setup and diagnostic parsing must fail loudly"
)]

use std::{fs, path::PathBuf, process::Command};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("willow-interface-sync-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        Self(root)
    }
    fn write(&self, file: &str, source: &str) {
        fs::write(self.0.join(file), source).unwrap();
    }
    fn check(&self, cached: bool) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_willow"))
            .current_dir(&self.0)
            .args(["check", "main.wi", "--format", "ndjson"])
            .env("WILLOW_COMPILER_OWNER", "0")
            .env("WILLOW_QUERY_CACHE", if cached { "1" } else { "0" })
            .env("WILLOW_QUERY_CACHE_DIR", self.0.join("cache"))
            .output()
            .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn imported_interface_sync_cache_and_diagnostic_locations() {
    let fixture = Fixture::new();
    fixture.write("api.wi", "pub interface Counter { fn run(self); }");
    fixture.write("worker.wi", "import std::collections::Array;import api; pub class Worker implements api::Counter { pub items:Channel<Array<i64>>;pub fn run(self) { select {self.items.send([0])=>{}}let v=self.items.recv();v[0]=1;v.push(2);v.pop(); } }");
    fixture.write("main.wi", "import std::collections::Array;import api;import worker;fn observe(c:api::Counter){c.run();}fn observe_ref(c:&api::Counter){c.run();}fn first(c:Array<api::Counter>){c[0].run();}fn main(){let c:api::Counter=new worker::Worker(Channel<Array<i64>>::new());observe(c);observe_ref(&c);first([c]);}");
    for cached in [false, true, true] {
        let out = fixture.check(cached);
        assert!(out.status.success(), "{out:?}");
    }
    // Changing an imported implementation must invalidate the retained proof.
    fixture.write("api.wi", "pub class Item{pub n:i64;pub fn change(&mut self){self.n=2;}} pub interface Counter { fn run(self,x:Item); }");
    fixture.write("worker.wi", "import api;\npub class Worker implements api::Counter {\n pub fn run(self,x:api::Item) {\n  let c=Channel<api::Item>::new();\n  select {c.send(x)=>{}}\n }\n}\n");
    fixture.write(
        "main.wi",
        "import api;import worker;fn observe(c:api::Counter,x:&api::Item){c.run(x);}fn main(){}\n",
    );
    let mut baseline = None;
    for cached in [false, true, true] {
        let out = fixture.check(cached);
        assert!(!out.status.success(), "{out:?}");
        let diagnostics: Vec<serde_json::Value> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|event| event["event"] == "diagnostic" && event["code"] == "E2408")
            .map(|event| event["data"].clone())
            .collect();
        assert!(!diagnostics.is_empty(), "{out:?}");
        assert!(
            diagnostics
                .iter()
                .any(|d| d["labels"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|label| label["message"]
                        == "the implementation exposes the borrowed data here"
                        && label["span"]["line"] == 5
                        && label["path"]
                            .as_str()
                            .is_some_and(|p| p.ends_with("worker.wi")))),
            "{diagnostics:?}"
        );
        assert!(!format!("{diagnostics:?}").contains("array data"));
        if let Some(expected) = &baseline {
            assert_eq!(&diagnostics, expected);
        } else {
            baseline = Some(diagnostics);
        }
    }
}
