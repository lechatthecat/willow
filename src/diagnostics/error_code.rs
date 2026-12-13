/// Stable diagnostic codes (`E####` errors, `W####` warnings).
///
/// SINGLE SOURCE OF TRUTH: the `error_codes!` invocation below lists every
/// code once and generates the `ErrorCode` enum, `as_str` (the variant name),
/// `rule` (the general rule), and `ErrorCode::ALL` (used by exhaustive tests).
macro_rules! error_codes {
    ($($variant:ident => $rule:literal),* $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
        pub enum ErrorCode {
            $(#[doc = $rule] $variant),*
        }

        impl ErrorCode {
            /// The textual code (e.g. `E0201`), identical to the variant name.
            pub fn as_str(self) -> &'static str {
                match self {
                    $(ErrorCode::$variant => stringify!($variant)),*
                }
            }

            /// The general rule represented by this code. Diagnostic messages,
            /// labels and evidence describe the particular failed obligation.
            pub fn rule(self) -> &'static str {
                match self {
                    $(ErrorCode::$variant => $rule),*
                }
            }

            /// Every defined code, for exhaustive tests.
            #[cfg(test)]
            pub const ALL: &'static [ErrorCode] = &[$(ErrorCode::$variant),*];
        }
    };
}

error_codes! {
    E0001 => "Unclassified infrastructure failures retain their caller-provided explanation.",
    E0050 => "Every source token must have valid spelling, delimiters and scalar or byte contents.",
    E0052 => "A numeric literal must fit its lexical and contextual numeric domain.",
    E0056 => "Source bytes must be valid UTF-8 before tokenization.",
    E0102 => "Syntax must match the grammar of its expression, statement or declaration role.",
    E0109 => "Constants require an initializer in the supported literal evaluation domain.",
    E0201 => "Supplied types, signatures and arities must satisfy the required value contract.",
    E0202 => "An operator must be defined for its operands and their statically known values.",
    E0205 => "Every completing path of a value-returning function must provide its result.",
    E0301 => "Writing or lending mutable access requires a writable place or value.",
    E0350 => "A referenced name must resolve in its lexical, member or module scope.",
    E0351 => "A declaration must have a unique identity within its scope.",
    E0401 => "An imported module must load with one unambiguous source identity.",
    E0402 => "A resolved declaration must be visible from the accessing context.",
    E0403 => "Module dependencies must be acyclic.",
    E0415 => "A conforming class must supply every required public interface method.",
    E0421 => "Interfaces describe methods, not instance storage.",
    E0423 => "Type inheritance must be acyclic.",
    E0425 => "Inherited default implementations must resolve unambiguously.",
    E0427 => "Interface inheritance must use the supported non-instantiated superinterface representation.",
    E0550 => "Receiver and Self expressions require the corresponding instance or type context.",
    E0700 => "Compilation, linking and artifact operations must complete successfully.",
    E0701 => "Extending a class or overriding a method requires an open declaration.",
    E0702 => "An override declaration must identify an inherited method.",
    E0705 => "Source declarations must not claim reserved runtime ABI symbols.",
    E0706 => "Distinct source declarations must map to distinct linker symbols.",
    E0800 => "Compiler phases must preserve their internal invariants and required semantic facts.",
    E0810 => "Task execution requires provable preemptibility at otherwise unmodeled calls.",
    E0835 => "Member access must use the appropriate namespace, type or instance receiver kind.",
    E0836 => "Interface members must use the supported instance dispatch model.",
    E0838 => "Static initialization dependencies must have a supported acyclic evaluation order.",
    E0842 => "Storage must be definitely initialized before it is read or exposed.",
    E0848 => "A subclass constructor must initialize its base exactly once in the required order.",
    E0904 => "Control transfer requires an available enclosing target.",
    E0905 => "Deferred cleanup must use supported operations without transferring enclosing control flow.",
    E0906 => "A consumed native resource must not be used again.",
    E1001 => "Context must determine concrete type arguments and callable signatures.",
    E1202 => "A match must cover every possible value of its scrutinee domain.",
    E1212 => "A let-else failure branch must diverge before successful bindings are used.",
    E1213 => "A plain let pattern must be irrefutable.",
    E1301 => "An executable entry point must satisfy the supported entry ABI signature.",
    E1303 => "An executable must declare its required entry point.",
    E1401 => "A format specification must be a supported literal with matching placeholders.",
    E1402 => "A value used for display must support the requested display conversion.",
    E1702 => "An argument must use the value or reference mode required by its parameter.",
    E1704 => "Assignment and reference operands must denote addressable places.",
    E1706 => "Live mutable borrows must not overlap conflicting access to the same storage.",
    E1707 => "A task borrow must have a supported backing-place and retained-reference representation.",
    E1708 => "Borrowed task storage must remain live through completion in its originating block.",
    E2005 => "User namespaces must respect the reserved standard-library root and import boundary.",
    E2011 => "A module declaration must match the identity under which it is loaded.",
    E2012 => "A project manifest must satisfy the supported configuration schema.",
    E2401 => "Only the compiler may establish structural Send and Sync marker implementations.",
    E2402 => "Types crossing a task or sharing boundary must satisfy its structural Send and Sync requirements.",
    E2408 => "Exclusive ownership, restricted provenance and lexical handles must not escape or be reused illegally.",
    E2604 => "An operation executed while holding a lock must satisfy the implicit no-wait obligation.",
    E2605 => "Held locks must have provably distinct identities and an acyclic acquisition order.",
    E2607 => "A supported task or channel wait graph must not contain a proven permanent wait.",
    E2610 => "A callable must establish every declared effect or purity obligation.",
    E2611 => "An overriding implementation must not weaken inherited effect guarantees.",
    E2630 => "Verification obligations must hold and their preconditions must be satisfiable.",
    E2631 => "Verification requires supported expressions, declarations and proof prerequisites.",
    E2632 => "A verification attempt must obtain conclusive solver evidence within a valid budget.",
    W0206 => "Unconditional self-recursion is reported as a control-flow advisory.",
    W0801 => "Large task continuation frames are reported as a memory-cost advisory.",
    W0802 => "Unobserved task results are reported unless explicitly detached.",
    W0906 => "Owned native resources should be closed or escaped before leaving their scope.",
    W1201 => "Unreachable or redundant match patterns are reported as a coverage advisory.",
    W2002 => "Repeated imports resolving to the same binding are redundant.",
    W2003 => "Imported bindings should be used.",
    W2407 => "Mutable static storage restricts task execution to a single worker.",
    W2613 => "Effect evidence relying on reviewed foreign assumptions must remain visible.",
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn canonical_codes_have_unique_documented_rules_and_roundtrip() {
        let docs = include_str!("../../DIAGNOSTICS.md");
        let mut codes = HashSet::new();
        let mut rules = HashSet::new();
        for &code in ErrorCode::ALL {
            let name = code.as_str();
            assert_eq!(name.len(), 5);
            assert!(name.starts_with(['E', 'W']));
            assert!(name.as_bytes()[1..].iter().all(u8::is_ascii_digit));
            assert!(codes.insert(name), "duplicate code {name}");
            assert!(rules.insert(code.rule()), "duplicate rule for {name}");
            let row = format!("| {name} | {} |", code.rule());
            assert_eq!(docs.lines().filter(|line| *line == row).count(), 1, "{row}");
            let json = serde_json::to_string(&code).unwrap();
            assert_eq!(json, format!("\"{name}\""));
            assert_eq!(serde_json::from_str::<ErrorCode>(&json).unwrap(), code);
        }
        assert_eq!(ErrorCode::ALL.len(), 72);
        let active = docs.split("## Removed codes").next().unwrap();
        assert_eq!(
            active
                .lines()
                .filter(|line| line.starts_with("| E") || line.starts_with("| W"))
                .count(),
            codes.len()
        );
    }

    #[test]
    fn removed_codes_are_documented_and_cannot_deserialize() {
        let docs = include_str!("../../DIAGNOSTICS.md");
        let removed = docs.split("## Removed codes").nth(1).unwrap();
        let mut seen = HashSet::new();
        for row in removed
            .lines()
            .filter(|line| line.starts_with("| E") || line.starts_with("| W"))
        {
            let code = row.split('|').nth(1).unwrap().trim();
            assert!(seen.insert(code), "duplicate migration for {code}");
            assert!(
                serde_json::from_str::<ErrorCode>(&format!("\"{code}\"")).is_err(),
                "{code} is still active"
            );
        }
        // 119 removed enum slots plus the earlier comment-only retirement.
        assert_eq!(seen.len(), 120);
    }
}
