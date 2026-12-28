use super::*;
use willow_compiler::ai::verify::semantic_diff::contracts::{self, Policy};
use willow_compiler::ai::verify::semantic_diff::{
    Format, Options, SemanticDiff, resolve_base, verify_rendered,
};
pub(super) struct VerifyEdit {
    options: Options,
    json: bool,
    explain: bool,
    policy: Option<Policy>,
}
pub(super) fn parse(args: Args<'_, '_>) -> Result<VerifyEdit> {
    let mut policy = Policy::default();
    let mut v2 = false;
    let mut policy_seen = false;
    let mut options = Options {
        root: PathBuf::from("."),
        entry: None,
        project: false,
        base: String::new(),
        fail_on_growth: false,
        fail_on_contract_removal: false,
        fail_on_result_change: false,
    };
    let mut json = false;
    let mut explain = false;
    let mut seen = std::collections::BTreeSet::new();
    while let Some(key) = args.next() {
        anyhow::ensure!(seen.insert(key), "duplicate option: {key}");
        if key == "--write-contracts-lock" {
            policy.write_lock = true;
            policy_seen = true;
            continue;
        }
        if key == "--explain" {
            explain = true;
            continue;
        }
        if key == "--project" {
            options.project = true;
            continue;
        }
        let value = args.next().context("missing option value")?;
        match key.as_str() {
            "--schema" => {
                anyhow::ensure!(
                    matches!(value.as_str(), "v3" | "v4"),
                    "schema must be v3 or v4"
                );
                v2 = value == "v4";
            }
            "--protected-base" => {
                policy.protected_base = Some(value.clone());
                policy_seen = true;
            }
            "--approval-evidence" => {
                policy.approval_evidence = Some(value.into());
                policy_seen = true;
            }
            "--approval-verifier" => {
                policy.approval_verifier = Some(value.into());
                policy_seen = true;
            }
            "--base" => options.base.clone_from(value),
            "--root" => options.root = value.into(),
            "--entry" => {
                options.entry = Some(value.into());
            }
            "--format" => {
                anyhow::ensure!(
                    matches!(value.as_str(), "json" | "text"),
                    "format must be json or text"
                );
                json = value == "json";
            }
            "--fail-on" => match value.as_str() {
                "result-change" => options.fail_on_result_change = true,
                "effect-growth" => options.fail_on_growth = true,
                "contract-removal" => options.fail_on_contract_removal = true,
                _ => anyhow::bail!(
                    "fail-on must be effect-growth, contract-removal or result-change"
                ),
            },
            _ => anyhow::bail!("unknown option: {key}"),
        }
    }
    anyhow::ensure!(!options.base.is_empty(), "--base is required");
    if let Some(entry) = &options.entry {
        anyhow::ensure!(
            !entry.as_os_str().is_empty()
                && entry
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_))),
            "entry must be workspace-relative"
        );
    }
    options.base = resolve_base(&options.root, &options.base).context("invalid base revision")?;
    anyhow::ensure!(
        !policy_seen || v2,
        "contract policy options require --schema v4"
    );
    anyhow::ensure!(
        policy.approval_evidence.is_some() == policy.approval_verifier.is_some(),
        "approval evidence and verifier must be supplied together"
    );
    Ok(VerifyEdit {
        options,
        json,
        explain,
        policy: v2.then_some(policy),
    })
}
pub(super) const HELP: &str = "Usage: willow verify-edit --base REV [--root DIR] [--entry FILE] [--project] [--format json|text] [--explain] [--fail-on effect-growth|contract-removal|result-change] [--schema v3|v4] [--protected-base COMMIT] [--approval-evidence FILE --approval-verifier EXTERNAL_EXECUTABLE] [--write-contracts-lock]\nDefault text summarizes changes and violations. --explain restores full detail; --format json keeps the structured report.";

pub(super) fn run(parsed: Result<VerifyEdit>) -> Result<i32> {
    let VerifyEdit {
        options,
        json,
        explain,
        policy,
    } = match parsed {
        Ok(value) => value,
        Err(error) => {
            eprintln!("verify-edit: {error:#}");
            return Ok(2);
        }
    };
    // The parsed policy selects a concrete report type. Rendering never needs
    // to inspect its schema string, and neither report needs boxing or copying.
    let format = if json {
        Format::Json
    } else if explain {
        Format::Explain
    } else {
        Format::Text
    };
    let (output, exit_code) = match verify_rendered(&options, policy.as_ref(), format) {
        Ok(result) => result,
        Err(error) => match policy {
            Some(_) => {
                let report = contracts::incomplete(format!("{error:#}"));
                let output = if json {
                    format!("{}\n", serde_json::to_string(&report)?)
                } else if explain {
                    format!("{}\n", serde_json::to_string_pretty(&report)?)
                } else {
                    report.human_summary()
                };
                (output, report.exit_code())
            }
            None => {
                let report = SemanticDiff::incomplete(format!("{error:#}"));
                let output = if json {
                    format!("{}\n", serde_json::to_string(&report)?)
                } else {
                    report.human(explain)
                };
                (output, report.exit_code())
            }
        },
    };
    use std::io::Write;
    if std::io::stdout()
        .lock()
        .write_all(output.as_bytes())
        .is_err()
    {
        return Ok(3);
    }
    Ok(exit_code)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn semantic_diff_contract_removal_cli_option() {
        for schema in ["v3", "v4"] {
            let input = format!("--base HEAD --schema {schema} --fail-on contract-removal");
            let args: Vec<_> = input.split_whitespace().map(String::from).collect();
            let parsed = parse(&mut args.iter()).unwrap();
            assert!(parsed.options.fail_on_contract_removal);
            assert!(!parsed.options.fail_on_growth);
        }
    }

    #[test]
    fn semantic_diff_result_change_cli_option() {
        for schema in ["v3", "v4"] {
            let args: Vec<_> = format!("--base HEAD --schema {schema} --fail-on result-change")
                .split_whitespace()
                .map(String::from)
                .collect();
            let parsed = parse(&mut args.iter()).unwrap();
            assert!(parsed.options.fail_on_result_change);
            assert!(!parsed.options.fail_on_growth && !parsed.options.fail_on_contract_removal);
        }
    }

    #[test]
    fn semantic_diff_invalid_cli_arguments() {
        for input in [
            "",
            "--base",
            "--base HEAD --base HEAD",
            "--base HEAD --format xml",
            "--base HEAD --fail-on anything",
            "--base HEAD --entry ../escape.wi",
            "--base HEAD --entry /absolute.wi",
            "--base HEAD --max-output 1",
            "--base HEAD --unknown value",
        ] {
            let args: Vec<_> = input.split_whitespace().map(String::from).collect();
            assert!(parse(&mut args.iter()).is_err(), "{input}");
        }
    }
}
