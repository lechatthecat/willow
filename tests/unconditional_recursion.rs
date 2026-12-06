#![allow(
    clippy::unwrap_used,
    reason = "Integration test helpers intentionally fail on invalid fixtures"
)]

use std::{fs, process::Command};

#[test]
fn unconditional_recursion_cli_warnings_survive_module_cache() {
    let root =
        std::env::temp_dir().join(format!("willow-recursion-warning-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("main.wi"),
        "import helper; fn main() { let f = helper::recurse; println(0); }\n",
    )
    .unwrap();
    for (body, expected) in [
        ("pub fn recurse() -> i64 { return recurse(); }", 2),
        ("pub fn recurse() -> i64 { return 1; }", 1),
    ] {
        fs::write(root.join("helper.wi"), format!("{body}\nfn generic<T>(x: T) -> T {{ return generic(x); }}\nfn instantiate() -> i64 {{ let flag = generic(true); return generic(1); }}\n")).unwrap();
        for format in ["human", "ndjson", "human", "ndjson"] {
            let output = Command::new(env!("CARGO_BIN_EXE_willow"))
                .current_dir(&root)
                .args(["check", "main.wi", "--format", format])
                .output()
                .unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(output.status.success(), "{text}");
            assert_eq!(text.matches("W0206").count(), expected, "{text}");
            assert!(
                text.contains("function cannot return without recursing"),
                "{text}"
            );
            assert!(text.contains("helper.wi"), "{text}");
        }
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn unconditional_recursion_generic_methods_warn_once_per_source() {
    let root =
        std::env::temp_dir().join(format!("willow-generic-recursion-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    let declaration = "pub class C<T> { pub fn f(self) -> i64 { return self.f(); } }";
    for imported in [false, true] {
        fs::write(root.join("helper.wi"), declaration).unwrap();
        let prefix = if imported {
            "import helper::C;"
        } else {
            declaration
        };
        for main in [
            "fn main() {}",
            "fn main() { let c = new C<i64>(); println(c.f()); }",
            "fn main() { let a = new C<i64>(); let b = new C<bool>(); println(a.f()); println(b.f()); }",
        ] {
            fs::write(root.join("main.wi"), format!("{prefix}\n{main}")).unwrap();
            for format in ["human", "ndjson", "human", "ndjson"] {
                let output = Command::new(env!("CARGO_BIN_EXE_willow"))
                    .current_dir(&root)
                    .args(["check", "main.wi", "--format", format])
                    .output()
                    .unwrap();
                let text = format!(
                    "{}{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                assert!(output.status.success(), "{text}");
                assert_eq!(text.matches("W0206").count(), 1, "{text}");
                assert!(
                    text.contains(if imported { "helper.wi" } else { "main.wi" }),
                    "{text}"
                );
            }
        }
    }
    fs::remove_dir_all(root).unwrap();
}
