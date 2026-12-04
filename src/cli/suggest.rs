use super::*;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use willow_compiler::ai::{
    DisplayPosition, Location,
    direct::{DirectSession, Resolution, SelectorFilter},
    parallel::suggest,
};

pub(super) const HELP: &str = "willow suggest parallel [SELECTOR] [--source FILE | --project-dir DIR] [--format human|json|ndjson] [--all] [--include-unknown] [--explain] [--absolute-paths]\nExplicit preparation: add --prepare CANDIDATE_ID [--prepare ID ...] --revision REV. Then use edit preview/validate/apply with the returned transaction. Suggestions never apply edits.";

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
    Ok(options)
}

fn execute(options: Options, warnings: &mut usize) -> Result<Value> {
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
            options.revision.unwrap(),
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
                return Ok(
                    json!({"schema":1,"kind":"suggest.parallel","status": if matches!(resolution, Resolution::Ambiguous{..}) {"ambiguous"} else {"unknown"},"revision":session.snapshot().revision,"result":resolution}),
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
    report.present(options.all, options.unknown, options.explain);
    let mut sources = HashMap::new();
    for candidate in &mut report.candidates {
        for at in candidate.spans.iter_mut().chain(
            candidate
                .obligations
                .iter_mut()
                .flat_map(|o| std::iter::once(&mut o.witness).chain(o.origin.as_mut())),
        ) {
            display(at, &root, options.absolute, &mut sources)?;
        }
    }
    Ok(
        json!({"schema":1,"kind":"suggest.parallel","status":"ok","revision":report.revision,"result":report}),
    )
}

fn display(
    at: &mut Location,
    root: &std::path::Path,
    absolute: bool,
    sources: &mut HashMap<String, willow_compiler::ai::direct::SourceIndex>,
) -> Result<()> {
    // SourceIndex indexes lines once; Unicode columns use the direct CLI rules.
    if !sources.contains_key(&at.path)
        && let Ok(text) = std::fs::read_to_string(&at.path)
    {
        sources.insert(
            at.path.clone(),
            willow_compiler::ai::direct::SourceIndex::new(text),
        );
    }
    if let Some(source) = sources.get(&at.path) {
        let (line, column) = source.position(at.start)?;
        at.display = Some(Box::new(DisplayPosition { line, column }));
    }
    if !absolute && let Ok(relative) = std::path::Path::new(&at.path).strip_prefix(root) {
        at.path = relative
            .to_string_lossy()
            .replace(std::path::MAIN_SEPARATOR, "/");
    }
    Ok(())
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
    let (mut value, exit) = match parse(args) {
        Err(error) => (
            json!({"schema":1,"kind":"suggest.parallel","status":"invalid","message":error.to_string()}),
            2,
        ),
        Ok(options) => match execute(options, &mut warnings) {
            Ok(value) => {
                let exit = i32::from(value["status"] != "ok");
                (value, exit)
            }
            Err(error) => (
                json!({"schema":1,"kind":"suggest.parallel","status":"error","message":format!("{error:#}")}),
                1,
            ),
        },
    };
    value["diagnostics"] = json!({"warnings":warnings});
    if format != OutputFormat::Human {
        println!("{}", serde_json::to_string(&value)?);
    } else if exit != 0 {
        eprintln!("{}", value.get("message").unwrap_or(&value["result"]));
    } else if let Some(candidates) = value["result"]["candidates"].as_array() {
        for identity in ["revision", "compiler", "configuration"] {
            println!("{identity}={}", value["result"][identity].as_str().unwrap());
        }
        for candidate in candidates {
            println!(
                "{} {} [{}] benefit={}",
                candidate["eligibility"].as_str().unwrap(),
                candidate["selector"].as_str().unwrap(),
                candidate["id"].as_str().unwrap(),
                candidate["profitability"].as_str().unwrap()
            );
            for obligation in candidate["obligations"].as_array().unwrap() {
                println!(
                    "  {} {} at {}:{}:{}: {}",
                    obligation["status"].as_str().unwrap(),
                    obligation["reason_code"].as_str().unwrap(),
                    obligation["witness"]["path"].as_str().unwrap(),
                    obligation["witness"]["line"],
                    obligation["witness"]["column"],
                    obligation["detail"].as_str().unwrap()
                );
                if !obligation["origin"].is_null() {
                    println!(
                        "    origin {}:{}:{}",
                        obligation["origin"]["path"].as_str().unwrap(),
                        obligation["origin"]["line"],
                        obligation["origin"]["column"]
                    );
                }
            }
        }
        println!(
            "coverage={} total={} eligible={} shown={} truncated={}",
            value["result"]["coverage"],
            value["result"]["total"],
            value["result"]["eligible"],
            value["result"]["shown"],
            value["result"]["truncated"]
        );
        println!("Assumptions: {}", value["result"]["assumptions"]);
    } else {
        println!("{}", serde_json::to_string_pretty(&value)?);
    }
    Ok(exit)
}
