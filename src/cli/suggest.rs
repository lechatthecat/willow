use super::*;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use willow_compiler::ai::{
    direct::{DirectSession, Resolution, SelectorFilter},
    parallel::suggest,
};

pub(super) const HELP: &str = "willow suggest parallel [SELECTOR] [--kind function|method] [--module MODULE] [--source FILE | --project-dir DIR] [--format human|json|ndjson] [--all] [--include-unknown] [--explain] [--absolute-paths] [--profile FILE]\nExplicit preparation: add --prepare CANDIDATE_ID [--prepare ID ...] --revision REV. Then use edit preview/validate/apply with the returned transaction. Suggestions never apply edits.";

#[derive(Default)]
struct Options {
    selector: Option<String>,
    source: Option<PathBuf>,
    project: Option<PathBuf>,
    filter: SelectorFilter,
    all: bool,
    unknown: bool,
    explain: bool,
    absolute: bool,
    prepare: Vec<String>,
    revision: Option<String>,
    warnings: bool,
    profile: Option<PathBuf>,
}

fn parse(args: &[String]) -> Result<Options> {
    anyhow::ensure!(
        args.first().map(String::as_str) == Some("parallel"),
        "suggest requires parallel"
    );
    let mut options = Options::default();
    let mut seen = HashSet::new();
    let mut args = args[1..].iter();
    while let Some(arg) = args.next() {
        let (key, inline) = request::split_option(arg);
        if !key.starts_with('-') {
            anyhow::ensure!(
                options.selector.replace(arg.clone()).is_none(),
                "unexpected positional argument"
            );
            continue;
        }
        anyhow::ensure!(
            key == "--prepare" || seen.insert(key),
            "duplicate option {key}"
        );
        if matches!(
            key,
            "--all" | "--include-unknown" | "--explain" | "--absolute-paths" | "--warnings"
        ) {
            anyhow::ensure!(inline.is_none(), "unexpected value for {key}");
            match key {
                "--all" => options.all = true,
                "--include-unknown" => options.unknown = true,
                "--explain" => options.explain = true,
                "--warnings" => options.warnings = true,
                _ => options.absolute = true,
            }
            continue;
        }
        anyhow::ensure!(
            matches!(
                key,
                "--source"
                    | "--project-dir"
                    | "--format"
                    | "--kind"
                    | "--module"
                    | "--package"
                    | "--prepare"
                    | "--revision"
                    | "--profile"
            ),
            "unknown option {key}"
        );
        let value = inline
            .or_else(|| args.next().map(String::as_str))
            .context("missing option value")?;
        match key {
            "--source" => options.source = Some(value.into()),
            "--project-dir" => options.project = Some(value.into()),
            "--format" => {
                anyhow::ensure!(
                    OutputFormat::parse(value).is_some(),
                    "format must be human, json or ndjson"
                );
            }
            "--kind" => {
                anyhow::ensure!(
                    matches!(value, "function" | "method"),
                    "suggest kind must be function or method"
                );
                options.filter.kind = Some(value.into());
            }
            "--module" => options.filter.module = Some(value.into()),
            "--package" => options.filter.package = Some(value.into()),
            "--profile" => options.profile = Some(value.into()),
            "--prepare" => options.prepare.push(value.into()),
            _ => options.revision = Some(value.into()),
        }
    }
    anyhow::ensure!(
        options.source.is_none() || options.project.is_none(),
        "source and project-dir are mutually exclusive"
    );
    anyhow::ensure!(
        options.prepare.is_empty() == options.revision.is_none(),
        "prepare requires revision; revision requires prepare"
    );
    anyhow::ensure!(
        options.prepare.is_empty()
            || (options.selector.is_none()
                && options.filter.kind.is_none()
                && options.filter.module.is_none()
                && options.filter.package.is_none()),
        "prepare uses candidate IDs; omit selector and symbol filters"
    );
    anyhow::ensure!(
        options.profile.is_none() || options.prepare.is_empty(),
        "profile is query-only"
    );
    Ok(options)
}

fn execute(
    options: Options,
    warnings: &mut usize,
    hidden_flags: &mut Vec<&'static str>,
) -> Result<Value> {
    let (entry, root, project) = if let Some(source) = options.source {
        let entry = std::fs::canonicalize(source)?;
        let root = entry
            .parent()
            .context("source has no parent")?
            .to_path_buf();
        (entry, root, false)
    } else {
        let (manifest, root) = project::find_project_manifest(
            options
                .project
                .as_deref()
                .unwrap_or(std::path::Path::new(".")),
        )
        .context("no project.toml found; use --source for a standalone file")?;
        let manifest = project::ProjectManifest::load(&manifest)?;
        (manifest.entry_point(&root), root, true)
    };
    let mut emitter = super::direct::WarningFilter {
        inner: &mut willow_compiler::diagnostics::HumanEmitter,
        show: options.warnings,
        count: warnings,
    };
    if !options.prepare.is_empty() {
        // Prepare is intentionally distinct from query and always reanalyzes.
        let workspace = willow_compiler::ai::edit::Workspace::open(&root)?;
        let prepared = workspace.prepare_parallel(
            &entry,
            project,
            options
                .revision
                .expect("option validation requires a revision whenever preparation is requested"),
            options.prepare,
            willow_compiler::ai::edit::ChangeFormat::Diff,
            &mut emitter,
        )?;
        return Ok(json!({"schema":1,"kind":"suggest.parallel","status":"ok","result":prepared}));
    }
    let (snapshot, mut inputs) = willow_compiler::CompilerSession::new(
        entry.to_str().context("non UTF-8 source")?,
        "",
        &CompilerOptions::debug(),
        project.then_some(root.clone()),
    )
    .suggest_parallel_with_emitter(&mut emitter)?;
    let mut session = DirectSession::new(snapshot)?;
    let selected = if let Some(selector) = &options.selector {
        match session.resolve_typed(selector, &options.filter)? {
            Resolution::Ok { symbol } => {
                anyhow::ensure!(
                    session
                        .snapshot()
                        .functions
                        .iter()
                        .any(|f| f.id == symbol.id && !f.synthetic),
                    "selector is not a callable body"
                );
                Some(HashSet::from([symbol.id]))
            }
            resolution => {
                let mut result = willow_compiler::ai::direct::DirectQueryResult::from(resolution);
                session.display_query_locations(&mut result, options.absolute)?;
                return Ok(
                    json!({"schema":1,"kind":"suggest.parallel","status":result.status,"revision":session.snapshot().workspace_revision()?,"result":result}),
                );
            }
        }
    } else {
        Some(
            session
                .callable_symbols(&options.filter)
                .into_iter()
                .map(|(id, _)| id)
                .collect(),
        )
    };
    let mut report = suggest::query(session.snapshot(), &mut inputs, selected.as_ref())?;
    let names: HashMap<_, _> = session
        .callable_symbols(&SelectorFilter::default())
        .into_iter()
        .collect();
    for candidate in &mut report.candidates {
        if let Some(name) = names.get(&candidate.function) {
            candidate.selector.clone_from(name);
        }
    }
    if let Some(path) = options.profile {
        use std::io::Read;
        let mut bytes = Vec::new();
        std::fs::File::open(path)?
            .take(1_048_577)
            .read_to_end(&mut bytes)?;
        anyhow::ensure!(bytes.len() <= 1_048_576, "profile exceeds 1 MiB");
        report.with_profile(
            serde_json::from_slice(&bytes)?,
            &session.snapshot().workspace_revision()?,
        )?;
    }
    *hidden_flags = report.present(options.all, options.unknown, options.explain);
    let mut result = serde_json::to_value(report)?;
    let mut unavailable_sources = HashMap::new();
    for candidate in result["candidates"]
        .as_array_mut()
        .expect("serialized suggestion reports contain a candidates array")
    {
        for at in candidate["spans"]
            .as_array_mut()
            .expect("serialized suggestion candidates contain a spans array")
        {
            display(
                at,
                &root,
                options.absolute,
                &mut session,
                &mut unavailable_sources,
            );
        }
        for obligation in candidate["obligations"]
            .as_array_mut()
            .expect("serialized suggestion candidates contain an obligations array")
        {
            for key in ["witness", "origin"] {
                if !obligation[key].is_null() {
                    display(
                        &mut obligation[key],
                        &root,
                        options.absolute,
                        &mut session,
                        &mut unavailable_sources,
                    );
                }
            }
        }
    }
    let mut value =
        json!({"schema":1,"kind":"suggest.parallel","status":"ok","revision":result["revision"]});
    value["result"] = result;
    Ok(value)
}

fn display(
    at: &mut Value,
    root: &std::path::Path,
    absolute: bool,
    session: &mut DirectSession,
    unavailable_sources: &mut HashMap<String, String>,
) {
    let path = at["path"]
        .as_str()
        .expect("serialized source locations contain a string path");
    let start = at["start"]
        .as_u64()
        .expect("serialized source locations contain an unsigned start offset")
        as usize;
    // Reuse the direct CLI's revision-checked embedded source mapping and Unicode
    // index. Cache failed loads too, so repeated evidence never repeats file I/O.
    let position = if let Some(reason) = unavailable_sources.get(path) {
        Err(reason.clone())
    } else {
        match session.source(path) {
            Ok(source) => source.position(start).map_err(|error| error.to_string()),
            Err(error) => {
                let reason = format!("{error:#}");
                unavailable_sources.insert(path.to_owned(), reason.clone());
                Err(reason)
            }
        }
    };
    if !absolute && let Ok(relative) = std::path::Path::new(path).strip_prefix(root) {
        at["path"] = json!(
            relative
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "/")
        );
    }
    match position {
        Ok((line, column)) => {
            at["line"] = json!(line);
            at["column"] = json!(column);
        }
        Err(reason) => {
            at["line"] = Value::Null;
            at["column"] = Value::Null;
            at["unavailable_reason"] = json!(reason);
        }
    }
}

fn human_location(at: &Value) -> String {
    let path = at["path"]
        .as_str()
        .expect("serialized source locations contain a string path");
    match (at["line"].as_u64(), at["column"].as_u64()) {
        (Some(line), Some(column)) => format!("{path}:{line}:{column}"),
        _ => format!(
            "{path} (position unavailable: {})",
            at["unavailable_reason"]
                .as_str()
                .unwrap_or("source position was not resolved")
        ),
    }
}

fn human_candidate(
    candidate: &Value,
    explain: bool,
    assumptions: &Value,
    revision: &Value,
) -> String {
    use willow_compiler::ai::parallel::human::{priority, reason_message, single_line};
    let verdict = candidate["eligibility"]
        .as_str()
        .expect("candidate verdict");
    let obligations = candidate["obligations"]
        .as_array()
        .expect("candidate obligations");
    let reason = obligations
        .iter()
        .filter(|o| o["status"] != "DISCHARGED")
        .min_by_key(|o| {
            priority(
                o["reason_code"].as_str().expect("obligation code"),
                o["status"] == "FAILED",
            )
        });
    let reason = reason.map_or_else(
        || "independent work; can overlap with ordered joins".into(),
        |o| {
            let mut text = format!(
                "{} at {}",
                reason_message(
                    o["reason_code"].as_str().expect("obligation code"),
                    o["detail"].as_str().unwrap_or_default(),
                    o["origin"]["line"].as_u64().map(|line| line as usize),
                ),
                human_location(&o["witness"])
            );
            if !o["origin"].is_null() {
                text.push_str(&format!("; origin {}", human_location(&o["origin"])));
            }
            text
        },
    );
    let locations = candidate["spans"]
        .as_array()
        .expect("candidate spans")
        .iter()
        .map(human_location)
        .collect::<Vec<_>>()
        .join(", ");
    let benefit = if verdict == "ELIGIBLE" {
        willow_compiler::ai::parallel::human::benefit(
            candidate["profitability"].as_str().unwrap_or("UNKNOWN"),
        )
    } else {
        ""
    };
    let id = if verdict == "ELIGIBLE" {
        format!(" [{}]", candidate["id"].as_str().expect("candidate ID"))
    } else {
        String::new()
    };
    let mut text = format!("{locations}: {verdict}{id} — {reason}{benefit}");
    if verdict == "ELIGIBLE"
        && let Some(revision) = revision.as_str()
    {
        text.push_str(&format!("; --revision {revision}"));
    }
    if explain {
        text.push_str("; facts: ");
        for (i, o) in obligations.iter().enumerate() {
            if i > 0 {
                text.push_str("; ");
            }
            text.push_str(&format!(
                "{} {}: {} at {}",
                o["kind"].as_str().unwrap_or("safety"),
                o["status"]
                    .as_str()
                    .expect("obligation status")
                    .to_ascii_lowercase(),
                o["detail"].as_str().unwrap_or_default(),
                human_location(&o["witness"])
            ));
            if !o["origin"].is_null() {
                text.push_str(&format!("; origin {}", human_location(&o["origin"])));
            }
        }
        text.push_str("; assumptions: ");
        text.push_str(
            &assumptions
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", "),
        );
    }
    single_line(&text)
}

pub(super) fn run(args: &[String]) -> Result<i32> {
    let format = args
        .iter()
        .enumerate()
        .find_map(|(i, a)| {
            let (key, inline) = request::split_option(a);
            (key == "--format")
                .then(|| inline.or_else(|| args.get(i + 1).map(String::as_str)))
                .flatten()
        })
        .and_then(OutputFormat::parse)
        .unwrap_or_default();
    let mut warnings = 0;
    let mut hidden_flags = Vec::new();
    let mut explain = false;
    let (mut value, exit) = match parse(args) {
        Err(error) => (
            json!({"schema":1,"kind":"suggest.parallel","status":"invalid","message":error.to_string()}),
            2,
        ),
        Ok(options) => {
            explain = options.explain;
            match execute(options, &mut warnings, &mut hidden_flags) {
                Ok(value) => {
                    let exit = i32::from(value["status"] != "ok");
                    (value, exit)
                }
                Err(error) => (
                    json!({"schema":1,"kind":"suggest.parallel","status":"error","message":format!("{error:#}")}),
                    1,
                ),
            }
        }
    };
    value["diagnostics"] = json!({"warnings":warnings});
    if format != OutputFormat::Human {
        println!("{}", serde_json::to_string(&value)?);
    } else if value["status"] == "ambiguous" {
        eprintln!("suggest parallel: ambiguous");
        for candidate in value["result"]["candidates"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let selector = candidate["selector"]
                .as_str()
                .expect("selected symbol has a selector");
            let kind = candidate["kind"]
                .as_str()
                .expect("selected symbol has a kind");
            // Suggestions accept only callable kind filters. Inspect other
            // declarations with symbol rather than offering an invalid retry.
            let context = if matches!(kind, "function" | "method") {
                ""
            } else {
                "not a callable body; inspect with willow symbol: "
            };
            eprintln!(
                "  {context}{}",
                super::direct::ambiguity_hint(
                    selector,
                    kind,
                    candidate["position_selector"].as_str()
                )
            );
        }
    } else if exit != 0 {
        eprintln!("{}", value.get("message").unwrap_or(&value["result"]));
    } else if let Some(candidates) = value["result"]["candidates"].as_array() {
        if candidates.is_empty() {
            println!("No parallel candidates.");
        }
        for candidate in candidates {
            println!(
                "{}",
                human_candidate(
                    candidate,
                    explain,
                    &value["result"]["assumptions"],
                    &value["revision"]
                )
            );
        }
        if !hidden_flags.is_empty() {
            println!("More candidates available; use {}.", hidden_flags.join(" "));
        }
    } else {
        println!("{}", serde_json::to_string_pretty(&value)?);
    }
    Ok(exit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_human_suggestion_primary_reason_and_escaped_paths() {
        let at = json!({"path":"猫\n.wi", "start":0, "end":3, "line":2, "column":4});
        let origin = json!({"path":"helper.wi", "start":4, "end":9, "line":3, "column":5});
        let unknown = json!({"status":"UNKNOWN", "reason_code":"NATIVE_UNKNOWN", "witness":at, "origin":origin, "detail":"native.boundary"});
        let failed = json!({"status":"FAILED", "reason_code":"IO_ORDER", "witness":at, "origin":origin, "detail":"effect.io"});
        for (verdict, obligations, expected) in [
            ("ELIGIBLE", json!([]), "independent work"),
            (
                "UNKNOWN",
                json!([unknown.clone()]),
                "native effects are unknown",
            ),
            (
                "BLOCKED",
                json!([unknown, failed]),
                "I/O order is observable",
            ),
        ] {
            let candidate = json!({"spans":[at.clone(), origin.clone()], "eligibility":verdict,
                "obligations": obligations, "id":"hidden-id", "profile":{"speedup":2.0}});
            let before = candidate.clone();
            let line = human_candidate(&candidate, false, &Value::Null, &Value::Null);
            assert_eq!(line.lines().count(), 1);
            assert!(
                line.contains("猫\\n.wi:2:4") && line.contains("helper.wi:3:5"),
                "{line}"
            );
            assert!(line.contains(verdict) && line.contains(expected), "{line}");
            assert_eq!(line.contains("hidden-id"), verdict == "ELIGIBLE");
            assert!(!line.contains("speedup"));
            if verdict != "ELIGIBLE" {
                assert!(line.contains("origin helper.wi:3:5"));
            }
            assert_eq!(before, candidate);
        }
    }

    fn snapshot() -> willow_compiler::ai::Snapshot {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/example/parallel_stdlib_origins.wi"
        );
        willow_compiler::CompilerSession::new(path, "", &CompilerOptions::debug(), None)
            .suggest_parallel_with_emitter(&mut willow_compiler::diagnostics::HumanEmitter)
            .unwrap()
            .0
    }

    #[test]
    fn suggestion_positions_unavailable_are_explicit_and_cached() {
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let fixture = Fixture(std::env::temp_dir().join(format!(
            "willow-suggestion-positions-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        )));
        std::fs::create_dir(&fixture.0).unwrap();
        let path = fixture.0.join("main.wi");
        let original = "fn main() {}";
        std::fs::write(&path, original).unwrap();
        let snapshot = willow_compiler::CompilerSession::new(
            path.to_str().unwrap(),
            "",
            &CompilerOptions::debug(),
            None,
        )
        .suggest_parallel_with_emitter(&mut willow_compiler::diagnostics::HumanEmitter)
        .unwrap()
        .0;
        let path = std::fs::canonicalize(path).unwrap();
        let root = PathBuf::from(&snapshot.workspace);
        for (kind, reason) in [
            ("unknown", "outside the analyzed workspace"),
            ("missing", ""),
            ("stale", "stale: source changed"),
        ] {
            for repeats in [8, 32, 128] {
                std::fs::write(&path, "changed after analysis").unwrap();
                if kind == "missing" {
                    std::fs::remove_file(&path).unwrap();
                }
                let target = if kind == "unknown" {
                    "<std>/missing.wi"
                } else {
                    path.to_str().unwrap()
                };
                let mut session = DirectSession::new(snapshot.clone()).unwrap();
                let mut failed = HashMap::new();
                for i in 0..repeats {
                    let mut at = json!({"path":target,"start":0,"end":1});
                    display(&mut at, &root, true, &mut session, &mut failed);
                    assert!(at["line"].is_null() && at["column"].is_null());
                    let explanation = at["unavailable_reason"].as_str().unwrap();
                    assert!(!explanation.is_empty() && explanation.contains(reason));
                    let human = human_location(&at);
                    assert!(human.contains("position unavailable") && human.contains(explanation));
                    assert!(!human.contains("null:null"));
                    let round_trip: Value =
                        serde_json::from_str(&serde_json::to_string(&at).unwrap()).unwrap();
                    assert_eq!(at, round_trip);
                    // Repairing the file after the first attempt proves subsequent
                    // witnesses reuse the cached failure instead of loading again.
                    if i == 0 {
                        std::fs::write(&path, original).unwrap();
                    }
                }
                assert_eq!(failed.len(), 1);
                println!(
                    "unavailable-source kind={kind} witnesses={repeats} cached_failures={}",
                    failed.len()
                );
            }
        }
    }

    #[test]
    fn suggestion_positions_validate_offsets_and_preserve_valid_siblings() {
        let snapshot = snapshot();
        let root = PathBuf::from(&snapshot.workspace);
        let path = std::fs::canonicalize(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/example/parallel_stdlib_origins.wi"
        ))
        .unwrap();
        let source = std::fs::read_to_string(&path).unwrap();
        let unicode = source.find('日').unwrap();
        let mut session = DirectSession::new(snapshot).unwrap();
        let mut failed = HashMap::new();
        for start in [unicode + 1, source.len() + 1, usize::MAX] {
            let mut at = json!({"path":path,"start":start,"end":start});
            display(&mut at, &root, false, &mut session, &mut failed);
            assert!(at["line"].is_null() && at["column"].is_null());
            assert!(
                at["unavailable_reason"]
                    .as_str()
                    .unwrap()
                    .contains("byte is out of range")
            );
            assert!(!human_location(&at).contains("null:null"));
        }
        // Invalid spans must not poison the file's valid source index.
        assert!(failed.is_empty());
        for start in [0, unicode, source.len()] {
            let mut at = json!({"path":path,"start":start,"end":start});
            display(&mut at, &root, false, &mut session, &mut failed);
            let prefix = &source[..start];
            let line = prefix.bytes().filter(|b| *b == b'\n').count() + 1;
            let column = prefix.rsplit('\n').next().unwrap().chars().count() + 1;
            assert_eq!(at["line"], line);
            assert_eq!(at["column"], column);
            assert!(at.get("unavailable_reason").is_none());
            assert_eq!(at["path"], "parallel_stdlib_origins.wi");
            assert_eq!(
                human_location(&at),
                format!("parallel_stdlib_origins.wi:{line}:{column}")
            );
        }
    }
}
