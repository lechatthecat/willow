//! Human-oriented semantic commands; compiler APIs own resolution and queries.

use super::*;
use serde::Serialize;
use serde_json::Value;
#[cfg(test)]
use serde_json::json;
use std::io::Write as _;
use willow_compiler::ai::direct::{DirectCommand, DirectSession, RenameMode, SelectorFilter};
use willow_compiler::ai::evidence::ExplainedEffect;
use willow_compiler::ai::{
    SymbolKind,
    direct::{DirectQueryData, DirectQueryResult, RenamePreviewResult, RenameResult},
    query_result::{QueryData, Status, SymbolInfo},
};

#[derive(Serialize)]
struct CommandOutput {
    schema: u32,
    kind: DirectCommand,
    status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<CommandResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    location: Option<willow_compiler::ai::edit::RejectionLocation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    diagnostics: Option<WarningCounts>,
}
#[derive(Serialize)]
struct WarningCounts {
    warnings: usize,
}
#[derive(Serialize)]
#[serde(untagged)]
enum CommandResult {
    Query(Box<DirectQueryResult>),
    Rename(RenameResult),
    Summary(RenameSummary),
    Diff {
        #[serde(flatten)]
        preview: RenamePreviewResult,
        #[serde(flatten)]
        summary: RenameSummary,
    },
}
#[derive(Serialize)]
struct RenameSummary {
    files: usize,
    edits: usize,
    declarations: usize,
    references: usize,
    collisions: usize,
    unresolved: usize,
}
impl From<&RenamePreviewResult> for RenameSummary {
    fn from(preview: &RenamePreviewResult) -> Self {
        Self {
            files: preview.preview.files_changed,
            edits: preview.edits,
            declarations: preview.declarations_updated,
            references: preview.references_updated,
            collisions: 0,
            unresolved: 0,
        }
    }
}
impl CommandOutput {
    fn new(kind: DirectCommand, status: Status) -> Self {
        Self {
            schema: 1,
            kind,
            status,
            revision: None,
            result: None,
            message: None,
            location: None,
            diagnostics: None,
        }
    }
}

// Includes lexical symbols omitted from the overview's declaration-only list.
const SYMBOL_KINDS: &[&str] = &[
    "module",
    "import",
    "function",
    "const",
    "class",
    "interface",
    "enum",
    "field",
    "static-field",
    "method",
    "constructor",
    "variant",
    "parameter",
    "binding",
    "type-parameter",
];

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct Options {
    command: DirectCommand,
    selector: String,
    format: OutputFormat,
    source: Option<String>,
    project: Option<PathBuf>,
    filter: SelectorFilter,
    all: bool,
    absolute: bool,
    explain: bool,
    show_id: bool,
    new_name: Option<String>,
    dry_run: bool,
    diff: bool,
    verbose: bool,
    warnings: bool,
    max_chars: Option<usize>,
    extended: bool,
    profile: Option<PathBuf>,
}
pub(super) struct Parser<'a> {
    options: Options,
    seen: std::collections::HashSet<&'a str>,
    pending: Option<&'a str>,
    valid_format: bool,
}

impl<'a> Parser<'a> {
    pub(super) fn new(command: &str) -> Self {
        Self {
            options: Options {
                command: DirectCommand::parse(command)
                    .expect("direct command selected by request parser"),
                selector: String::new(),
                format: OutputFormat::Human,
                source: None,
                project: None,
                filter: SelectorFilter::default(),
                all: false,
                absolute: false,
                explain: false,
                show_id: false,
                new_name: None,
                dry_run: false,
                diff: false,
                verbose: false,
                warnings: false,
                max_chars: None,
                extended: false,
                profile: None,
            },
            seen: Default::default(),
            pending: None,
            valid_format: true,
        }
    }

    pub(super) fn push(&mut self, arg: &'a str) -> Result<()> {
        if let Some(key) = self.pending.take() {
            return self.value(key, arg);
        }
        let result = &mut self.options;
        let (key, inline) = super::request::split_option(arg);
        if !key.starts_with('-') {
            if result.selector.is_empty() {
                result.selector = arg.to_owned();
            } else {
                anyhow::ensure!(
                    result.command == DirectCommand::Rename && result.new_name.is_none(),
                    "unexpected positional argument"
                );
                result.new_name = Some(arg.to_owned());
            }
        } else {
            anyhow::ensure!(self.seen.insert(key), "duplicate option {key}");
            match key {
                "--all" | "--absolute-paths" | "--explain" | "--show-id" | "--dry-run"
                | "--verbose" | "--diff" | "--warnings" | "--extended" => {
                    anyhow::ensure!(inline.is_none(), "unexpected value for {key}");
                    match key {
                        "--extended" => result.extended = true,
                        "--all" => result.all = true,
                        "--absolute-paths" => result.absolute = true,
                        "--explain" => result.explain = true,
                        "--diff" => result.diff = true,
                        "--dry-run" => result.dry_run = true,
                        "--verbose" => result.verbose = true,
                        "--warnings" => result.warnings = true,
                        _ => result.show_id = true,
                    }
                }
                "--format" | "--source" | "--project-dir" | "--kind" | "--module" | "--package"
                | "--max-chars" | "--profile" => {
                    if let Some(value) = inline {
                        return self.value(key, value);
                    }
                    self.pending = Some(key);
                }
                _ => anyhow::bail!("unknown option {key}"),
            }
        }
        Ok(())
    }

    fn value(&mut self, key: &str, value: &str) -> Result<()> {
        let result = &mut self.options;
        anyhow::ensure!(
            !value.is_empty() && !value.starts_with("--"),
            "missing option value for {key}"
        );
        match key {
            "--max-chars" => {
                result.max_chars = Some(
                    value
                        .parse()
                        .context("max-chars must be a nonnegative integer")?,
                )
            }
            "--format" => {
                if let Some(format) = OutputFormat::parse(value) {
                    result.format = format;
                } else {
                    self.valid_format = false;
                }
            }
            "--source" => result.source = Some(value.into()),
            "--project-dir" => result.project = Some(value.into()),
            "--kind" => {
                anyhow::ensure!(
                    SYMBOL_KINDS.contains(&value),
                    "invalid --kind '{value}'. Valid symbol kinds: {}. \
                                     --kind filters symbol kinds, not effect names; \
                                     the effects command currently has no effect filter. \
                                     Use willow effects SELECTOR without --kind to inspect effects.",
                    SYMBOL_KINDS.join(", ")
                );
                result.filter.kind = Some(value.into());
            }
            "--profile" => result.profile = Some(value.into()),
            "--module" => result.filter.module = Some(value.into()),
            _ => result.filter.package = Some(value.into()),
        }
        Ok(())
    }

    pub(super) fn finish(self) -> Result<Options> {
        anyhow::ensure!(self.pending.is_none(), "missing option value");
        let result = self.options;
        anyhow::ensure!(!result.selector.is_empty(), "missing selector");
        anyhow::ensure!(
            result.command != DirectCommand::Rename || result.new_name.is_some(),
            "rename requires a new name"
        );
        anyhow::ensure!(
            result.command == DirectCommand::Rename || (!result.dry_run && !result.diff),
            "rename-only option"
        );
        anyhow::ensure!(
            !result.verbose
                || matches!(
                    result.command,
                    DirectCommand::Rename | DirectCommand::Effects
                ),
            "--verbose requires rename or effects"
        );
        anyhow::ensure!(!result.diff || result.dry_run, "--diff requires --dry-run");
        anyhow::ensure!(self.valid_format, "format must be human, json or ndjson");
        anyhow::ensure!(
            result.source.is_none() || result.project.is_none(),
            "--source and --project-dir are mutually exclusive"
        );
        anyhow::ensure!(
            result.max_chars.is_none() || result.command != DirectCommand::Rename || result.dry_run,
            "--max-chars requires --dry-run for rename"
        );
        anyhow::ensure!(
            result.command != DirectCommand::Parallel || result.max_chars.is_none(),
            "parallel uses complete-segment presentation limits; --max-chars is unsupported"
        );
        anyhow::ensure!(
            result.profile.is_none() || result.extended,
            "--profile requires --extended"
        );
        anyhow::ensure!(
            !result.extended || result.command == DirectCommand::Parallel,
            "--extended requires parallel"
        );
        Ok(result)
    }
}
impl Options {
    #[cfg(test)]
    fn parse(args: &[String]) -> Result<Self> {
        let mut parser = Parser::new(&args[0]);
        for arg in &args[1..] {
            parser.push(arg)?;
        }
        parser.finish()
    }

    /// `warnings` counts checker warnings even when analysis or the query
    /// later fails, so every result can report the suppressed total.
    fn execute(&self, warnings: &mut usize) -> Result<CommandOutput> {
        let mut human = willow_compiler::diagnostics::HumanEmitter;
        if let Some(source) = &self.source {
            return self.execute_selected(source, None, warnings, &mut human);
        }
        let directory = self
            .project
            .as_deref()
            .unwrap_or_else(|| std::path::Path::new("."));
        let (result, count) = selection::execute(
            directory,
            selection::Command::Query {
                effects: self.command == DirectCommand::Effects,
            },
            &mut human,
            |entry, root, _, emitter| {
                let mut count = 0;
                let result = self.execute_selected(
                    entry.to_str().context("non UTF-8 entry")?,
                    Some(root),
                    &mut count,
                    emitter,
                );
                Ok((result, count))
            },
        )?;
        *warnings = count;
        result
    }

    fn execute_selected(
        &self,
        entry: &str,
        root: Option<PathBuf>,
        warnings: &mut usize,
        human: &mut dyn willow_compiler::diagnostics::DiagnosticEmitter,
    ) -> Result<CommandOutput> {
        let project = root.is_some();
        let compiler = willow_compiler::CompilerSession::new(
            entry,
            "",
            &CompilerOptions::debug(),
            root.clone(),
        );
        let mut project_emitter;
        let inner: &mut dyn willow_compiler::diagnostics::DiagnosticEmitter = if let Some(root) =
            root.as_deref()
        {
            project_emitter = willow_compiler::diagnostics::ProjectEmitter { root, inner: human };
            &mut project_emitter
        } else {
            human
        };
        // Queries answer about symbols, not project hygiene: checker warnings
        // are counted and shown only on request; errors always pass through.
        let emitter = &mut WarningFilter {
            inner,
            show: self.warnings,
            count: warnings,
        };
        let mut parallel = None;
        if self.command == DirectCommand::Effects
            && self.filter.kind.is_none()
            && self.filter.module.is_none()
            && self.filter.package.is_none()
            && let Some((revision, mut result)) = compiler.cached_effects_with_emitter(
                &self.selector,
                willow_compiler::ai::direct::DirectQueryOptions {
                    all: self.all,
                    verbose: self.verbose,
                },
                self.format == OutputFormat::Human,
                self.absolute,
                emitter,
            )?
        {
            if !(self.explain || self.format == OutputFormat::Human) {
                concise(&mut result);
            }
            let mut output = CommandOutput::new(self.command, result.status);
            output.revision = Some(revision);
            output.result = Some(CommandResult::Query(Box::new(result)));
            return Ok(output);
        }
        let snapshot = if self.command == DirectCommand::Parallel {
            let (snapshot, inputs) = if self.extended {
                compiler.parallel_extended_with_emitter(emitter)?
            } else {
                compiler.parallel_with_emitter(emitter)?
            };
            parallel = Some(inputs);
            snapshot
        } else if self.command == DirectCommand::Rename {
            compiler.analysis_for_edit_with_emitter(emitter)?
        } else {
            compiler.overview_with_emitter(emitter)?
        };
        let mut session = DirectSession::new(snapshot)?;
        session.parallel = parallel;
        self.query_selected(&mut session, entry, project, emitter)
    }

    fn query_selected(
        &self,
        session: &mut DirectSession,
        entry: &str,
        project: bool,
        emitter: &mut dyn willow_compiler::diagnostics::DiagnosticEmitter,
    ) -> Result<CommandOutput> {
        if self.command == DirectCommand::Rename {
            let mut result = session.rename_typed_with_emitter(
                std::path::Path::new(entry),
                project,
                &self.selector,
                &self.filter,
                self.new_name
                    .as_deref()
                    .expect("rename option validation requires a replacement name"),
                if !self.dry_run {
                    RenameMode::Apply
                } else if self.diff {
                    RenameMode::Diff
                } else {
                    RenameMode::Summary
                },
                emitter,
            )?;
            let mut output = CommandOutput::new(self.command, result.status());
            if self.dry_run
                && result.status() == Status::Ok
                && let RenameResult::Preview(preview) = result
            {
                let summary = RenameSummary::from(&preview);
                output.result = Some(if self.diff {
                    CommandResult::Diff { preview, summary }
                } else {
                    CommandResult::Summary(summary)
                });
                return Ok(output);
            }
            if !self.verbose
                && let RenameResult::Applied(applied) = &mut result
            {
                applied.transaction = None;
            }
            output.result = Some(CommandResult::Rename(result));
            return Ok(output);
        }
        let mut result = session.query_typed_with_options(
            self.command,
            &self.selector,
            &self.filter,
            willow_compiler::ai::direct::DirectQueryOptions {
                all: self.all || self.profile.is_some(),
                verbose: self.verbose,
            },
        )?;
        if let Some(path) = &self.profile {
            let DirectQueryData::Parallel(report) = &mut result.data else {
                anyhow::bail!("profile requires a resolved callable");
            };
            let extended = report
                .extended
                .as_mut()
                .context("profile requires extended facts")?;
            extended.with_profile(
                serde_json::from_slice(&std::fs::read(path)?)?,
                session.session.revision(),
            )?;
            report.present(self.all);
        }
        if matches!(self.command, DirectCommand::Effects | DirectCommand::Impact)
            && self.format == OutputFormat::Human
        {
            session.display_function_targets(&mut result, self.absolute)?;
        }
        session.display_query_locations(&mut result, self.absolute)?;
        if !(self.explain
            || self.command == DirectCommand::Effects && self.format == OutputFormat::Human)
        {
            concise(&mut result);
        }
        let mut output = CommandOutput::new(self.command, result.status);
        output.revision = Some(session.session.revision().to_owned());
        output.result = Some(CommandResult::Query(Box::new(result)));
        Ok(output)
    }
}

pub(super) struct WarningFilter<'a> {
    pub(super) inner: &'a mut dyn willow_compiler::diagnostics::DiagnosticEmitter,
    pub(super) show: bool,
    pub(super) count: &'a mut usize,
}
impl willow_compiler::diagnostics::DiagnosticEmitter for WarningFilter<'_> {
    fn emit(
        &mut self,
        diagnostic: &willow_compiler::diagnostics::Diagnostic,
        sources: &dyn willow_compiler::diagnostics::source_map::SourceLookup,
    ) -> std::io::Result<()> {
        if diagnostic.severity != willow_compiler::diagnostics::Severity::Warning {
            return self.inner.emit(diagnostic, sources);
        }
        *self.count += 1;
        if self.show {
            self.inner.emit(diagnostic, sources)?;
        }
        Ok(())
    }
}

fn concise(value: &mut DirectQueryResult) {
    match &mut value.data {
        DirectQueryData::Semantic(QueryData::Symbol {
            symbol: SymbolInfo::Function(function),
            ..
        }) => {
            function.fingerprint = None;
            function.body_fingerprint = None;
            function.callees = None;
        }
        DirectQueryData::Semantic(QueryData::Type(typed)) => {
            if typed.type_display.is_some() {
                typed.ty = None;
            }
        }
        DirectQueryData::Semantic(QueryData::References {
            references,
            unresolved_candidates,
            ..
        }) => {
            for reference in references
                .iter_mut()
                .chain(unresolved_candidates.iter_mut().flatten())
            {
                reference.fingerprint = None;
                reference.flow = None;
                reference.node = None;
                reference.occurrences = None;
            }
        }
        DirectQueryData::Semantic(QueryData::Effects(effects)) => {
            effects.witness = None;
            effects.compiler_witnesses = None;
            if let Some(facts) = &mut effects.effect_evidence {
                for fact in facts {
                    fact.witness = None;
                }
            }
        }
        _ => {}
    }
}

fn location(value: Option<&willow_compiler::ai::Location>) -> String {
    let Some(value) = value else {
        return "?:null:null".into();
    };
    let position = value.display.as_deref();
    format!(
        "{}:{}:{}",
        value.path,
        position.map_or_else(|| "null".into(), |p| p.line.to_string()),
        position.map_or_else(|| "null".into(), |p| p.column.to_string())
    )
}
fn selected_location(value: Option<&willow_compiler::ai::direct::SelectedLocation>) -> String {
    let Some(value) = value else {
        return "?:null:null".into();
    };
    format!(
        "{}:{}:{}",
        value.path,
        value.line.map_or_else(|| "null".into(), |v| v.to_string()),
        value
            .column
            .map_or_else(|| "null".into(), |v| v.to_string())
    )
}
fn counted(n: u64, noun: &str) -> String {
    format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
}
#[cfg(test)]
fn human(value: &CommandOutput, options: &Options) -> String {
    human_items(value, options).join("\n")
}

#[cfg(test)]
fn human_items(value: &CommandOutput, options: &Options) -> Vec<String> {
    let mut lines = Vec::new();
    human_items_with_effects(value, options, true, &mut lines);
    lines
}
#[allow(
    clippy::too_many_lines,
    reason = "One ordered presentation for each typed direct response"
)]
fn human_items_with_effects(
    value: &CommandOutput,
    options: &Options,
    include_effects: bool,
    lines: &mut impl LineSink,
) {
    if let Some(CommandResult::Summary(summary) | CommandResult::Diff { summary, .. }) =
        &value.result
    {
        let mut emitted = false;
        if let Some(CommandResult::Diff { preview, .. }) = &value.result
            && let Some(changes) = &preview.preview.changes
        {
            for change in changes {
                let diff = &change.diff;
                if !diff.is_empty() || !emitted {
                    lines.text(diff.strip_suffix('\n').unwrap_or(diff));
                    emitted = true;
                }
            }
        }
        lines.push(format!(
            "{} / {} ({}, {}) / {} / {} unresolved",
            counted(summary.files as u64, "file"),
            counted(summary.edits as u64, "edit"),
            counted(summary.declarations as u64, "declaration"),
            counted(summary.references as u64, "reference"),
            counted(summary.collisions as u64, "collision"),
            summary.unresolved
        ));
        return;
    }
    if let Some(CommandResult::Rename(RenameResult::Applied(result))) = &value.result {
        let files = counted(result.files_changed as u64, "file");
        let edits = format!(
            "{} ({}, {})",
            counted(result.edits as u64, "edit"),
            counted(result.declarations_updated as u64, "declaration"),
            counted(result.references_updated as u64, "reference")
        );
        let new_name = options
            .new_name
            .as_deref()
            .expect("rename option validation requires a replacement name");
        let mut output = format!(
            "Renamed {} -> {new_name}\n{files} changed\n{edits}\nValidation: passed",
            options.selector
        );
        for warning in result.warnings.iter().flatten() {
            output.push_str(&format!("\nWarning: {warning}"));
        }
        if options.verbose {
            output.push_str(&format!(
                "\nTransaction: {}",
                result.transaction.as_deref().unwrap_or("?")
            ));
        }
        lines.push(output);
        return;
    }
    if let Some(CommandResult::Query(result)) = &value.result
        && let DirectQueryData::Parallel(report) = &result.data
    {
        willow_compiler::ai::parallel::human::visit_report(
            report,
            options.explain,
            options.show_id,
            |line| lines.push(line),
        );
        return;
    }
    lines.push(format!(
        "{} {}: {}",
        options.command,
        options.selector,
        value.status.as_str()
    ));
    if let Some(message) = &value.message {
        lines.push(message.clone());
    }
    let result = match &value.result {
        Some(
            CommandResult::Query(result) | CommandResult::Rename(RenameResult::Resolution(result)),
        ) => result,
        _ => return,
    };
    let reason = result.reason.as_deref().or_else(|| {
        result
            .effects()
            .and_then(|effects| effects.reason.as_deref())
    });
    if let Some(reason) = reason {
        lines.push(reason.into());
    }
    match &result.data {
        DirectQueryData::Ambiguous { candidates } => {
            for candidate in candidates {
                let kind = if candidate.is_static == Some(true) {
                    "static method"
                } else {
                    candidate.kind.as_str()
                };
                let label = match &candidate.qualified_name {
                    Some(name) => format!("  {} ({kind}) [{name}]", candidate.selector),
                    None => format!(
                        "  {} ({kind}) {}",
                        candidate.selector,
                        selected_location(candidate.location.as_ref())
                    ),
                };
                lines.push(format!(
                    "{label}; {}",
                    ambiguity_hint(
                        &candidate.selector,
                        candidate.kind.as_str(),
                        candidate.position_selector.as_deref(),
                    )
                ));
            }
        }
        DirectQueryData::Unknown {
            suggestions,
            suggestion_candidates,
        } => {
            let mut by_selector: std::collections::HashMap<&str, Vec<_>> =
                std::collections::HashMap::new();
            for candidate in suggestion_candidates {
                by_selector
                    .entry(&candidate.selector)
                    .or_default()
                    .push(candidate);
            }
            for suggestion in suggestions {
                let mut described = false;
                for candidate in by_selector.get(suggestion.as_str()).into_iter().flatten() {
                    lines.push(format!("  suggestion: {suggestion} ({})", candidate.kind));
                    described = true;
                }
                if !described {
                    lines.push(format!("  suggestion: {suggestion}"));
                }
            }
        }
        _ => {}
    }
    if let DirectQueryData::Semantic(QueryData::References {
        references,
        coverage,
        unresolved_candidates,
    }) = &result.data
    {
        for reference in references {
            lines.push(format!(
                "  {} {}{}",
                location(Some(&reference.location)),
                reference.role,
                if reference.certainty
                    == Some(willow_compiler::ai::query_result::ReferenceCertainty::PossibleDispatch)
                {
                    " (possible-dispatch)"
                } else {
                    ""
                }
            ));
        }
        lines.push(format!(
            "total={} shown={} truncated={}",
            result.total.unwrap_or(0),
            result.shown.unwrap_or(0),
            result.truncated.unwrap_or(false)
        ));
        lines.push(format!(
            "Coverage: {}",
            coverage.as_deref().unwrap_or("compiler-resolved")
        ));
        for candidate in unresolved_candidates.iter().flatten() {
            lines.push(format!(
                "  {} indirect candidate: {}",
                location(Some(&candidate.location)),
                candidate.reason.as_deref().unwrap_or("unresolved target")
            ));
        }
    }
    let selected = result.selected.as_ref().or(match &result.data {
        DirectQueryData::Resolved { symbol } | DirectQueryData::Impact { symbol, .. } => {
            Some(symbol)
        }
        _ => None,
    });
    if let Some(selected) = selected {
        let name = selected
            .qualified_name
            .as_deref()
            .unwrap_or(&selected.selector);
        let modifier = if selected.is_static == Some(true) {
            "static "
        } else {
            ""
        };
        lines.push(format!("Symbol: {name} ({modifier}{})", selected.kind));
        if result.is_default {
            lines.push(format!(
                "Body: {name} (default) [inherited copies use this declaration]"
            ));
        }
        if selected.location.is_some() {
            lines.push(selected_location(selected.location.as_ref()));
        }
        if options.show_id {
            lines.push(format!("ID: {}", selected.id));
        }
    }
    let (typed, declared) = match &result.data {
        DirectQueryData::Semantic(QueryData::Type(typed)) => (Some(typed), None),
        DirectQueryData::Semantic(QueryData::Symbol {
            symbol: SymbolInfo::Declaration(declared),
            ..
        }) => (None, Some(declared)),
        _ => (None, None),
    };
    if let Some(ty) = result
        .type_display
        .as_deref()
        .or_else(|| typed.and_then(|t| t.type_display.as_deref()))
        .or_else(|| declared.and_then(|d| d.type_display.as_deref()))
    {
        lines.push(format!("Type: {ty}"));
    }
    if let Some(call_form) = selected.and_then(|symbol| symbol.call_form.as_deref()) {
        lines.push(format!("Call: {call_form}(...)"));
    }
    if let Some(payload) = typed
        .map(|t| &t.payload_display)
        .or_else(|| declared.map(|d| &d.payload_display))
        .filter(|p| !p.is_empty())
    {
        lines.push(format!("Payload: ({})", payload.join(", ")));
    }
    if options.command == DirectCommand::Type {
        match result.status {
            Status::Unknown if willow_compiler::ai::direct::split_location(&options.selector).is_none() => lines.push("No symbol matches this selector and its filters. Use a qualified symbol name or file:line:column on an identifier or expression.".into()),
            Status::Unknown => lines.push("No typed expression or declaration was found at this position (keywords, whitespace and comments have no type). Place the cursor on an expression or identifier, or use `willow type QUALIFIED_SYMBOL`.".into()),
            Status::Unanalyzed => lines.push("A semantic expression or declaration was found, but its type is unavailable in this analysis. Run `willow check .` for diagnostics; try a typed expression or declaration identifier.".into()),
            Status::Ambiguous if willow_compiler::ai::direct::split_location(&options.selector).is_none() => lines.push("Multiple semantic candidates match this selector. Use one of the candidate selectors shown above.".into()),
            Status::Ambiguous => lines.push("Multiple semantic candidates overlap this position. Select a declaration identifier or use a candidate selector when shown above.".into()),
            _ => {}
        }
    }
    if include_effects && let Some(effects) = result.effects() {
        if options.explain || options.verbose {
            effect_lines(effects, selected, options.all, options.explain, lines);
        } else {
            short_effect_lines(effects, lines);
        }
    }
    if let DirectQueryData::Impact { impact, symbol } = &result.data {
        use willow_compiler::ai::{ImpactKind, ImpactRelation};
        let nodes = &impact.nodes;
        lines.push(format!("Affected functions: {}", nodes.len()));
        let method = symbol.kind == SymbolKind::Method;
        let group = |node: &willow_compiler::ai::ImpactNode| match node.relation {
            Some(ImpactRelation::Definition) => Some(0),
            Some(ImpactRelation::DirectCaller) => Some(1),
            Some(ImpactRelation::IndirectCaller) => Some(2),
            None => None,
        };
        let mut counts = [0usize; 3];
        for node in nodes {
            if let Some(g) = group(node) {
                counts[g] += 1;
            }
        }
        let mut current = None;
        for node in nodes.iter().take(if options.all { usize::MAX } else { 50 }) {
            if let Some(g) = group(node)
                && current != Some(g)
            {
                current = Some(g);
                lines.push(format!(
                    "{}: {}",
                    match g {
                        0 if method =>
                            "Definitions (the method, its overrides and implementations)",
                        0 => "Definition",
                        1 => "Direct callers",
                        _ => "Indirect callers (only through another affected function)",
                    },
                    counts[g]
                ));
            }
            lines.push(format!(
                "  {}{}{}{}",
                if node.kind == Some(ImpactKind::Lambda) {
                    "lambda "
                } else {
                    ""
                },
                node.selector.as_deref().unwrap_or("unknown symbol"),
                if node.kind == Some(ImpactKind::DefaultMethod) {
                    " (default) [inherited copies use this declaration]"
                } else {
                    ""
                },
                if group(node) == Some(2) {
                    format!(" (distance {})", node.distance)
                } else {
                    String::new()
                }
            ));
            let mut effects = Vec::new();
            effect_state_lines(&node.effects, &mut effects);
            interaction_lines(node.interactions.as_ref(), &mut effects);
            for line in effects {
                lines.push(format!("    {line}"));
            }
        }
        lines.push(format!(
            "total={} shown={} truncated={} unknown={}",
            nodes.len(),
            if options.all {
                nodes.len()
            } else {
                nodes.len().min(50)
            },
            impact.truncated || (!options.all && nodes.len() > 50),
            impact.unknown
        ));
        if let Some(reason) = impact.reason {
            lines.push(reason.into());
        }
    }
    if options.explain
        && options.command == DirectCommand::Type
        && let Some(typed) = typed
        && typed.location.is_some()
    {
        lines.push(format!("Typed at: {}", location(typed.location.as_ref())));
    }
}

pub(super) fn ambiguity_hint(selector: &str, kind: &str, position: Option<&str>) -> String {
    let mut hint = format!("hint: retry with selector `{selector}` --kind {kind}");
    if let Some(position) = position {
        hint.push_str(&format!(
            "; or position selector `{position}` --kind {kind}"
        ));
    }
    hint.push_str(" (keep other arguments)");
    hint
}

fn effect_names(bits: Option<u16>) -> String {
    use willow_abi::RuntimeEffects as E;
    let Some(bits) = bits else {
        return "unavailable".into();
    };
    let names: Vec<_> = [
        (E::MAY_ALLOCATE, "may-allocate"),
        (E::MAY_BLOCK, "may-block"),
        (E::MAY_SUSPEND, "may-suspend"),
        (E::MAY_PREEMPT, "may-preempt"),
        (E::NO_PREEMPT_REGION, "may-run-without-preemption"),
        (E::MAY_PANIC, "may-panic"),
        (E::MAY_IO, "may-io"),
        (E::IO_CONSOLE, "may-io:console"),
        (E::IO_FS_READ, "may-io:fs-read"),
        (E::IO_FS_WRITE, "may-io:fs-write"),
        (E::IO_NET, "may-io:net"),
        (E::IO_PROCESS, "may-io:process"),
        (E::IO_OTHER, "may-io:other"),
    ]
    .into_iter()
    .filter_map(|(effect, name)| (bits & effect.bits() != 0).then_some(name))
    .collect();
    if names.is_empty() {
        "none".into()
    } else {
        names.join(", ")
    }
}

trait LineSink {
    fn push(&mut self, line: String);
    fn text(&mut self, line: &str) {
        self.push(line.to_owned());
    }
    fn push_parts(&mut self, parts: impl IntoIterator<Item = String>) {
        self.push(parts.into_iter().collect());
    }
}
impl LineSink for Vec<String> {
    fn push(&mut self, line: String) {
        Vec::push(self, line);
    }
}
struct WrittenLines<'a, 'b, W> {
    writer: &'a mut StreamOutput<'b, W>,
    error: std::io::Result<()>,
}
impl<W: std::io::Write> LineSink for WrittenLines<'_, '_, W> {
    fn push(&mut self, line: String) {
        self.text(&line);
    }
    fn text(&mut self, line: &str) {
        if self.error.is_ok() {
            self.error = writeln!(self.writer, "{line}");
            self.writer.boundary(0);
        }
    }
    fn push_parts(&mut self, parts: impl IntoIterator<Item = String>) {
        for part in parts {
            if self.error.is_ok() {
                self.error = self.writer.write_all(part.as_bytes());
            }
        }
        if self.error.is_ok() {
            self.error = self.writer.write_all(b"\n");
        }
        self.writer.boundary(0);
    }
}
fn stream_human(
    value: &CommandOutput,
    options: &Options,
    writer: &mut impl std::io::Write,
) -> Result<()> {
    let mut writer = StreamOutput::new(writer, options.max_chars);
    let mut lines = WrittenLines {
        writer: &mut writer,
        error: Ok(()),
    };
    let effects = match &value.result {
        Some(CommandResult::Query(result)) if options.command == DirectCommand::Effects => result
            .effects()
            .map(|effects| (effects, result.selected.as_ref())),
        _ => None,
    };
    human_items_with_effects(value, options, effects.is_none(), &mut lines);
    if let Some((effects, selected)) = effects {
        if options.explain || options.verbose {
            effect_lines(effects, selected, options.all, options.explain, &mut lines);
        } else {
            short_effect_lines(effects, &mut lines);
        }
    }
    lines.error?;
    writer.finish(false)
}

fn effect_state_lines(
    effects: &[willow_compiler::ai::query_result::EffectState],
    lines: &mut impl LineSink,
) {
    use willow_compiler::ai::query_result::{State, UnknownReasonCode};
    for effect in effects {
        let state = match effect.state {
            State::May => "may",
            State::Unknown => "unknown",
            State::None => "none",
        };
        lines.push(format!("{}: {state}", effect_names(Some(effect.effect))));
        if let Some(witness) = &effect.witness {
            lines.push(format!("  Witness: {}", location(Some(&witness.location))));
        }
        for reason in &effect.unknown_reasons {
            let code = match reason.code {
                UnknownReasonCode::IndirectCall => "indirect-call",
                UnknownReasonCode::UnresolvedCallee => "unresolved-callee",
                UnknownReasonCode::IncompleteFlow => "incomplete-flow",
                UnknownReasonCode::MissingBody => "missing-body",
                UnknownReasonCode::ExternalInterop => "external-interop",
                UnknownReasonCode::MissingWitness => "missing-witness",
                UnknownReasonCode::MissingSource => "missing-source",
                UnknownReasonCode::FunctionFlowExternalEscape => "function-flow-external-escape",
                UnknownReasonCode::FunctionFlowUnknownStorage => "function-flow-unknown-storage",
                UnknownReasonCode::FunctionFlowCandidateLimit => "function-flow-candidate-limit",
                UnknownReasonCode::FunctionFlowDepthLimit => "function-flow-depth-limit",
                UnknownReasonCode::FunctionFlowUnresolvedSource => {
                    "function-flow-unresolved-source"
                }
            };
            let mut detail = format!("  Unknown: {code}");
            if let Some(callee) = &reason.callee {
                detail.push_str(&format!(" `{callee}`"));
            }
            if let Some(site) = &reason.location {
                detail.push_str(&format!(" at {}", location(Some(site))));
            }
            lines.push(detail);
        }
    }
}

/// Compact output lists each operation and outcome once with all of its
/// sites; --explain keeps one line per path. One hash lookup per path.
fn builtin_path_lines(
    paths: &[&willow_compiler::ai::evidence::BuiltinPaths],
    explain: bool,
    lines: &mut impl LineSink,
) {
    use willow_compiler::ai::evidence::AllocationPath;
    let allocation = |value: &AllocationPath| match value {
        AllocationPath::May => "may",
        AllocationPath::None => "none",
    };
    let mut groups: Vec<(&str, &str, &str, Vec<String>)> = Vec::new();
    let mut group_index = std::collections::HashMap::new();
    for path in paths {
        let key = (
            path.operation
                .as_ref()
                .map_or("builtin", |operation| operation.as_str()),
            allocation(&path.normal.may_allocate),
            allocation(&path.panic.may_allocate),
        );
        let at = location(path.location.as_ref().and_then(Option::as_ref));
        let index = if explain {
            groups.len()
        } else {
            *group_index.entry(key).or_insert(groups.len())
        };
        if index == groups.len() {
            groups.push((key.0, key.1, key.2, Vec::new()));
        }
        groups[index].3.push(at);
    }
    for (operation, normal, panic, sites) in groups {
        lines.push(format!(
            "  {operation} at {}: normal may-allocate: {normal}; panic may-allocate: {panic}",
            sites.join(", ")
        ));
    }
}

fn interaction_lines(
    facts: Option<&willow_compiler::ai::query_result::InteractionFacts>,
    lines: &mut impl LineSink,
) {
    let Some(facts) = facts else {
        return;
    };
    if let Some(bound) = &facts.declaration {
        lines.push(format!("Declared interactions: {bound}"));
    }
    for name in &facts.names {
        lines.push(format!("effect {name}: may"));
    }
    if facts.unknown {
        lines.push("Named interactions: unknown".into());
    }
}

/// Use the already selected first witness; do not traverse evidence chains.
fn short_effect_lines(
    result: &willow_compiler::ai::query_result::EffectResult,
    lines: &mut impl LineSink,
) {
    interaction_lines(result.interactions.as_deref(), lines);
    use willow_compiler::ai::query_result::State;
    for effect in &result.effects {
        let state = match effect.state {
            State::None => continue,
            State::May => "may",
            State::Unknown => "unknown",
        };
        let at = effect
            .witness
            .as_ref()
            .map(|witness| &witness.location)
            .or_else(|| {
                effect
                    .unknown_reasons
                    .iter()
                    .find_map(|reason| reason.location.as_ref())
            });
        lines.push(format!(
            "{}: {state} at {}",
            effect_names(Some(effect.effect)),
            at.map_or_else(|| "location unavailable".into(), |at| location(Some(at)))
        ));
    }
}

fn effect_lines(
    result: &willow_compiler::ai::query_result::EffectResult,
    selected: Option<&willow_compiler::ai::direct::SelectedSymbol>,
    all: bool,
    explain: bool,
    lines: &mut impl LineSink,
) {
    interaction_lines(result.interactions.as_deref(), lines);
    effect_state_lines(&result.effects, lines);
    if let Some(causes) = &result.unknown_causes {
        for cause in causes.iter().take(if all { usize::MAX } else { 50 }) {
            lines.push(format!("Incomplete effect summary: {}", cause.name));
            for site in cause.call_sites.iter().flatten() {
                lines.push(format!(
                    "  Unresolved call `{}` at {}",
                    site.operation,
                    location(Some(&site.location))
                ));
            }
            for loc in &cause.locations {
                lines.push(format!("  {}", location(Some(loc))));
            }
            if cause.locations.is_empty() {
                lines.push("  No declaration source is available.".into());
                if let Some(caller) = &cause.caller_location {
                    lines.push(format!(
                        "  Referenced from caller at {}",
                        location(Some(caller))
                    ));
                }
            }
        }
        if !all && causes.len() > 50 {
            lines.push(format!(
                "  {} unknown causes omitted; use --all",
                causes.len() - 50
            ));
        }
    }
    if explain {
        lines.push(format!(
            "Conservative runtime bounds: {}",
            effect_names(result.bounds.as_ref().map(|bounds| bounds.runtime))
        ));
        lines.push(format!(
            "Compiler bounds: {}",
            effect_names(result.bounds.as_ref().and_then(|bounds| bounds.compiler))
        ));
    }
    if explain
        && result.bounds.as_ref().is_some_and(|bounds| {
            (bounds.runtime | bounds.compiler.unwrap_or(0))
                & willow_abi::RuntimeEffects::NO_PREEMPT_REGION.bits()
                != 0
        })
    {
        lines.push("Preemption evidence is conservative (for example, a loop or recursion); it does not mean the entire function disables preemption.".into());
    }
    let target = selected.map_or("selected function", |symbol| symbol.selector.as_str());
    if let Some(Some(proof)) = &result.no_panic {
        lines.push(format!(
            "no_panic: {} ({}; runtime checks retained)",
            proof.status.as_str(),
            proof.basis.as_str()
        ));
    }
    let paths: Vec<_> = result
        .effect_evidence
        .iter()
        .flatten()
        .filter_map(|fact| fact.paths.as_ref())
        .collect();
    if !paths.is_empty() {
        lines.push(
            "Builtin allocation paths (operation only; aggregate bounds include panic):".into(),
        );
        let shown = if all {
            paths.len()
        } else {
            paths.len().min(50)
        };
        builtin_path_lines(&paths[..shown], explain, lines);
        let omitted = result
            .builtin_path_count
            .as_ref()
            .map_or(paths.len() - shown, |count| count.omitted);
        if omitted > 0 {
            lines.push(format!("  {omitted} builtin paths omitted; use --all"));
        }
    }
    if !explain {
        compact_effect_evidence(result, target, all, lines);
        return;
    }
    let mut seen = std::collections::HashSet::new();
    for (label, facts) in [
        ("Runtime evidence", result.effect_evidence.as_deref()),
        (
            "Local evidence (compiler facts and runtime capabilities)",
            result
                .compiler_witnesses
                .as_ref()
                .and_then(|facts| facts.as_deref()),
        ),
    ] {
        let evidence: Vec<_> = facts
            .into_iter()
            .flatten()
            .filter(|fact| fact.paths.is_none())
            .filter(|fact| {
                let Some(witness) = &fact.witness else {
                    return true;
                };
                let Some(at) = witness.location() else {
                    return true;
                };
                // Chain/via are provenance, not a second source occurrence.
                seen.insert((fact.effect, witness.operation(), at))
            })
            .collect();
        lines.push(format!("{label} for {target}: {}", evidence.len()));
        let shown = if all {
            evidence.len()
        } else {
            evidence.len().min(50)
        };
        for fact in &evidence[..shown] {
            let witness = fact.witness.as_ref();
            let cause = witness.and_then(|witness| witness.cause.as_ref());
            let mut detail = format!(
                "  {}: {}",
                effect_names(Some(fact.effect)),
                fact.status
                    .as_ref()
                    .map(|status| status.as_str())
                    .or_else(|| witness.map(|witness| witness.kind.as_str()))
                    .unwrap_or("unavailable")
            );
            let locked = locked_label(cause);
            let chain = effect_call_chain(fact);
            for (name, value) in [
                ("chain", chain.as_deref()),
                ("via", fact.via_function.as_deref()),
                (
                    "target",
                    witness.and_then(|witness| witness.target.as_deref()),
                ),
                (
                    "owner",
                    witness.and_then(|witness| witness.owner.as_deref()),
                ),
                ("operation", cause.map(|cause| cause.operation.as_str())),
                ("locked", locked.as_deref()),
                (
                    "reason",
                    fact.reason
                        .as_deref()
                        .or_else(|| witness.and_then(|witness| witness.reason.as_deref())),
                ),
            ] {
                if let Some(value) = value {
                    detail.push_str(&format!("; {name}={value}"));
                }
            }
            if let Some(task) = task_relationship_label(fact) {
                detail.push_str(&format!("; {task}"));
            }
            if let Some(at) = cause.and_then(|cause| cause.location()) {
                detail.push_str(&format!(" at {}", location(Some(at))));
            }
            lines.push(detail);
        }
        if shown < evidence.len() {
            lines.push(format!(
                "{} omitted; use --all to show all evidence",
                evidence.len() - shown
            ));
        }
    }
    lines.push(result.meaning.unwrap_or("").into());
}

fn task_relationship_label(
    fact: &willow_compiler::ai::evidence::ExplainedEffect,
) -> Option<String> {
    use willow_compiler::ai::evidence::TaskKind;
    let task = fact.task_relationship.as_ref()?;
    let kind = match task.kind {
        TaskKind::Spawn => "spawn",
        TaskKind::Await => "await",
    };
    if task.location.as_ref() == fact.witness.as_ref().and_then(|witness| witness.location()) {
        Some(format!("task={kind}"))
    } else {
        Some(format!(
            "task={kind}; task-site={}",
            location(task.location.as_ref())
        ))
    }
}

/// Source operand and displayed lock type, retaining the read/write mode.
fn locked_label(cause: Option<&willow_compiler::ai::evidence::Cause>) -> Option<String> {
    let lock = cause?.lock.as_ref()?;
    let mut label = match (lock.expression.as_deref(), lock.type_display.as_deref()) {
        (Some(expression), Some(ty)) => format!("{expression}: {ty}"),
        (Some(expression), None) => expression.to_owned(),
        (None, Some(ty)) => ty.to_owned(),
        (None, None) => "unknown".to_owned(),
    };
    if let Some(mode) = lock.mode.qualifier() {
        label.push_str(&format!(" ({mode})"));
    }
    Some(label)
}

fn effect_call_chain(fact: &willow_compiler::ai::evidence::ExplainedEffect) -> Option<String> {
    fact.call_chain
        .as_ref()
        .filter(|chain| chain.len() > 1)
        .map(|chain| chain.join(" -> "))
}

// Preserve input order while indexing typed site identities and reasons: O(input bytes).
fn compact_effect_evidence(
    result: &willow_compiler::ai::query_result::EffectResult,
    target: &str,
    all: bool,
    lines: &mut impl LineSink,
) {
    use std::collections::{HashMap, HashSet};
    use willow_compiler::ai::evidence::WitnessKind;
    const KEYS: [&str; 9] = [
        "status",
        "kind",
        "via",
        "target",
        "owner",
        "operation",
        "locked",
        "task",
        "chain",
    ];
    #[derive(Default)]
    struct Entry {
        bits: u16,
        fields: [Vec<String>; KEYS.len()],
        location: Option<String>,
        reasons: Vec<usize>,
        seen: HashSet<(usize, String)>,
        seen_reasons: HashSet<usize>,
        chains: Vec<willow_compiler::ai::evidence::CallChain>,
        seen_chains: HashSet<willow_compiler::ai::evidence::CallChain>,
    }
    let mut identities = HashMap::new();
    let mut entries: Vec<Entry> = Vec::new();
    let mut reason_ids = HashMap::new();
    let mut reasons = Vec::new();
    let explained = result
        .effect_evidence
        .iter()
        .flatten()
        .fold(0, |bits, fact| bits | fact.effect);
    for fact in result
        .effect_evidence
        .iter()
        .flatten()
        .chain(result.compiler_witnesses.iter().flatten().flatten())
    {
        if fact.paths.is_some() {
            continue;
        }
        let witness = fact.witness.as_ref();
        if witness.is_some_and(|witness| witness.kind == WitnessKind::Unavailable)
            && fact.effect & !explained == 0
        {
            continue;
        }
        let cause = witness.and_then(|witness| witness.cause.as_ref());
        let index = if let Some(cause) = cause
            && let Some(at) = cause.location()
        {
            *identities.entry((&cause.operation, at)).or_insert_with(|| {
                entries.push(Entry::default());
                entries.len() - 1
            })
        } else {
            entries.push(Entry::default());
            entries.len() - 1
        };
        if !all && index >= 50 {
            continue;
        }
        let entry = &mut entries[index];
        entry.bits |= fact.effect;
        let locked = locked_label(cause);
        if let Some(chain) = &fact.call_chain
            && chain.len() > 1
            && entry.seen_chains.insert(chain.clone())
        {
            entry.chains.push(chain.clone());
        }
        let task = task_relationship_label(fact);
        for (key, value) in [
            fact.status.as_ref().map(|status| status.as_str()),
            witness.map(|witness| witness.kind.as_str()),
            fact.via_function.as_deref(),
            witness.and_then(|witness| witness.target.as_deref()),
            witness.and_then(|witness| witness.owner.as_deref()),
            cause.map(|cause| cause.operation.as_str()),
            locked.as_deref(),
            task.as_deref()
                .map(|label| label.trim_start_matches("task=")),
            None,
        ]
        .into_iter()
        .enumerate()
        {
            if let Some(value) = value
                && entry.seen.insert((key, value.to_owned()))
            {
                entry.fields[key].push(value.to_owned());
            }
        }
        if entry.location.is_none()
            && let Some(at) = cause.and_then(|cause| cause.location())
        {
            entry.location = Some(location(Some(at)));
        }
        for reason in [
            fact.reason.as_deref(),
            witness.and_then(|witness| witness.reason.as_deref()),
        ]
        .into_iter()
        .flatten()
        {
            let id = *reason_ids.entry(reason).or_insert_with(|| {
                reasons.push(reason);
                reasons.len()
            });
            if entry.seen_reasons.insert(id) {
                entry.reasons.push(id);
            }
        }
    }
    lines.push(format!("Evidence for {target}: {}", entries.len()));
    let shown = if all {
        entries.len()
    } else {
        entries.len().min(50)
    };
    for entry in &entries[..shown] {
        let details: Vec<String> = KEYS
            .iter()
            .zip(&entry.fields)
            .filter(|(_, values)| !values.is_empty())
            .map(|(key, values)| format!("{key}={}", values.join(", ")))
            .collect();
        let prefix = format!(
            "  {}: {}",
            effect_names(Some(entry.bits)),
            details.join("; ")
        );
        let chain_prefix = (!entry.chains.is_empty())
            .then(|| format!("{}chain=", if details.is_empty() { "" } else { "; " }));
        let chains = entry
            .chains
            .iter()
            .enumerate()
            .flat_map(|(chain_index, chain)| {
                let separator = (chain_index > 0).then(|| ", ".to_owned());
                separator
                    .into_iter()
                    .chain(chain.iter().enumerate().flat_map(|(index, name)| {
                        (index > 0)
                            .then(|| " -> ".to_owned())
                            .into_iter()
                            .chain(std::iter::once(name.clone()))
                    }))
            });
        let has_details = !details.is_empty() || !entry.chains.is_empty();
        let tail: Vec<_> = entry
            .location
            .iter()
            .map(|at| format!("at {at}"))
            .chain(entry.reasons.iter().map(|id| format!("reason=[{id}]")))
            .collect();
        let tail = tail.into_iter().enumerate().map(|(index, part)| {
            format!("{}{part}", if has_details || index > 0 { "; " } else { "" })
        });
        lines.push_parts(
            std::iter::once(prefix)
                .chain(chain_prefix)
                .chain(chains)
                .chain(tail),
        );
    }
    if shown < entries.len() {
        lines.push(format!(
            "{} omitted; use --all to show all evidence",
            entries.len() - shown
        ));
    }
    for (index, reason) in reasons.iter().enumerate() {
        lines.push(format!("  [{}] {reason}", index + 1));
    }
}

// A boundary ends a complete human entry or JSON field/array element.
// Offsets are bytes for slicing; budgets count Unicode scalar values.
struct Boundary {
    end: usize,
    chars: usize,
    closing: usize,
}

fn marker(json: bool, omitted: usize, has_items: bool) -> String {
    if json {
        format!(
            "{}\"truncated\":true,\"omitted\":{omitted}}}\n",
            if has_items { "," } else { "{" }
        )
    } else {
        format!("... {omitted} more\n")
    }
}

#[cfg(test)]
fn capped_prefix(text: &str, boundaries: &[Boundary], limit: usize, json: bool) -> Result<String> {
    capped_prefix_count(text, boundaries, boundaries.len(), limit, json)
}
fn capped_prefix_count(
    text: &str,
    boundaries: &[Boundary],
    total: usize,
    limit: usize,
    json: bool,
) -> Result<String> {
    if text.chars().count() <= limit {
        return Ok(text.to_owned());
    }
    let empty = marker(json, total, false);
    anyhow::ensure!(
        empty.chars().count() <= limit,
        "--max-chars {limit} cannot fit omission metadata (requires at least {} characters)",
        empty.chars().count()
    );
    let mut chosen = None;
    let marker_base = marker(json, 0, true).len() - 1;
    for (index, boundary) in boundaries.iter().enumerate() {
        let omitted = total - index - 1;
        let digits = omitted.checked_ilog10().unwrap_or(0) as usize + 1;
        // JSON's marker supplies the root closing brace; human entries include newline.
        let needed = boundary.chars + boundary.closing.saturating_sub(1) + marker_base + digits;
        if needed > limit {
            break;
        }
        chosen = Some((index, boundary));
    }
    let Some((index, boundary)) = chosen else {
        return Ok(empty);
    };
    let mut output = text[..boundary.end].to_owned();
    if json {
        // Recover only the selected prefix's open containers, without retaining
        // a copy of the nesting stack for every item (which would cost O(items * depth)).
        let mut closing = Vec::new();
        let mut quoted = false;
        let mut escaped = false;
        for byte in output.bytes() {
            if quoted {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    quoted = false;
                }
            } else {
                match byte {
                    b'"' => quoted = true,
                    b'{' => closing.push('}'),
                    b'[' => closing.push(']'),
                    b'}' | b']' => {
                        closing.pop();
                    }
                    _ => {}
                }
            }
        }
        // Keep the root open for the truncation metadata.
        for close in closing.into_iter().skip(1).rev() {
            output.push(close);
        }
    }
    output.push_str(&marker(json, total - index - 1, true));
    Ok(output)
}

#[cfg(test)]
fn json_items(
    value: &Value,
    text: &mut String,
    boundaries: &mut Vec<Boundary>,
    chars: &mut usize,
    depth: usize,
) {
    let start = text.len();
    match value {
        Value::Object(fields) if !fields.is_empty() => {
            text.push('{');
            *chars += 1;
            for (index, (key, value)) in fields.iter().enumerate() {
                let start = text.len();
                if index > 0 {
                    text.push(',');
                }
                text.push_str(
                    &serde_json::to_string(key)
                        .expect("a JSON object key is a serializable string"),
                );
                text.push(':');
                *chars += text[start..].chars().count();
                json_items(value, text, boundaries, chars, depth + 1);
            }
            text.push('}');
            *chars += 1;
        }
        Value::Array(items) if !items.is_empty() => {
            text.push('[');
            *chars += 1;
            for (index, item) in items.iter().enumerate() {
                let start = text.len();
                if index > 0 {
                    text.push(',');
                }
                text.push_str(
                    &serde_json::to_string(item)
                        .expect("JSON values can always be serialized back to JSON"),
                );
                *chars += text[start..].chars().count();
                boundaries.push(Boundary {
                    end: text.len(),
                    chars: *chars,
                    closing: depth + 1,
                });
            }
            text.push(']');
            *chars += 1;
        }
        _ => {
            text.push_str(
                &serde_json::to_string(value)
                    .expect("JSON values can always be serialized back to JSON"),
            );
            *chars += text[start..].chars().count();
            boundaries.push(Boundary {
                end: text.len(),
                chars: *chars,
                closing: depth,
            });
        }
    }
}

struct StreamOutput<'a, W> {
    writer: &'a mut W,
    limit: Option<usize>,
    prefix: Vec<u8>,
    boundaries: Vec<Boundary>,
    total_boundaries: usize,
    bytes: usize,
    chars: usize,
}
impl<'a, W: std::io::Write> StreamOutput<'a, W> {
    fn new(writer: &'a mut W, limit: Option<usize>) -> Self {
        Self {
            writer,
            limit,
            prefix: Vec::new(),
            boundaries: Vec::new(),
            total_boundaries: 0,
            bytes: 0,
            chars: 0,
        }
    }
    fn boundary(&mut self, closing: usize) {
        self.total_boundaries += 1;
        if self.limit.is_some_and(|limit| self.chars <= limit) {
            self.boundaries.push(Boundary {
                end: self.bytes,
                chars: self.chars,
                closing,
            });
        }
    }
    fn finish(self, json: bool) -> Result<()> {
        if let Some(limit) = self.limit {
            let text = std::str::from_utf8(&self.prefix)?;
            let output =
                capped_prefix_count(text, &self.boundaries, self.total_boundaries, limit, json)?;
            self.writer.write_all(output.as_bytes())?;
        }
        Ok(())
    }
}
impl<W: std::io::Write> std::io::Write for StreamOutput<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if let Some(limit) = self.limit {
            for &byte in bytes {
                if byte & 0xc0 != 0x80 {
                    self.chars += 1;
                }
                if self.chars <= limit.saturating_add(1) {
                    self.prefix.push(byte);
                }
            }
            self.bytes += bytes.len();
            Ok(bytes.len())
        } else {
            self.writer.write(bytes)
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.writer.flush()
    }
}

// Keep bulk semantic lists outside the metadata tree. Emit one record and one
// lazy path at a time, preserving the canonical JSON field order of Value.
#[derive(Default)]
struct JsonLists {
    references: Option<Vec<willow_compiler::ai::query_result::ReferenceRecord>>,
    unresolved: Option<Vec<willow_compiler::ai::query_result::ReferenceRecord>>,
    nodes: Option<Vec<willow_compiler::ai::ImpactNode>>,
    changes: Option<Vec<willow_compiler::ai::edit::DiffChange>>,
    candidates: Option<Vec<willow_compiler::ai::direct::SelectedSymbol>>,
    suggestions: Option<Vec<String>>,
    suggestion_candidates: Option<Vec<willow_compiler::ai::direct::SelectedSymbol>>,
    locations: Option<Vec<willow_compiler::ai::Location>>,
    callees: Option<Vec<String>>,
    function_unresolved: Option<Vec<String>>,
    resolved_symbols: Option<Vec<willow_compiler::ai::query_result::SymbolRecord>>,
    segments: Option<Vec<willow_compiler::ai::parallel::Segment>>,
    opportunities: Option<Vec<willow_compiler::ai::parallel::extended::Opportunity>>,
    scopes: Option<Vec<willow_compiler::ai::parallel::extended::Scope>>,
    protocols: Option<Vec<willow_compiler::ai::parallel::extended::Protocol>>,
}

fn stream_json_items<T: Serialize>(
    writer: &mut StreamOutput<impl std::io::Write>,
    records: &[T],
    depth: usize,
) -> Result<()> {
    writer.write_all(b"[")?;
    for (index, record) in records.iter().enumerate() {
        if index != 0 {
            writer.write_all(b",")?;
        }
        serde_json::to_writer(&mut *writer, &serde_json::to_value(record)?)?;
        writer.boundary(depth + 1);
    }
    writer.write_all(b"]")?;
    if records.is_empty() {
        writer.boundary(depth);
    }
    Ok(())
}

// Ordered borrowed views keep the common graph/reference rows allocation-free.
// Only rich nested facts use Value to preserve their independently defined
// canonical key order; they are serialized one fact at a time.
struct CanonicalJson<T>(T);
impl<T: Serialize> Serialize for CanonicalJson<T> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serde_json::to_value(&self.0)
            .map_err(serde::ser::Error::custom)?
            .serialize(serializer)
    }
}
struct CanonicalItems<'a, T>(&'a [T]);
impl<T: Serialize> Serialize for CanonicalItems<'_, T> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut items = serializer.serialize_seq(Some(self.0.len()))?;
        for item in self.0 {
            items.serialize_element(&CanonicalJson(item))?;
        }
        items.end()
    }
}
// Identity schemas are fixed and small, so keep their canonical key order
// directly rather than cloning three nested maps for every output record.
#[derive(Serialize)]
struct SymbolIdentityJson<'a> {
    module: &'a str,
    package: PackageIdentityJson<'a>,
    symbol: &'a str,
}
impl<'a> From<&'a willow_compiler::ai::SymbolIdentity> for SymbolIdentityJson<'a> {
    fn from(identity: &'a willow_compiler::ai::SymbolIdentity) -> Self {
        Self {
            module: &identity.module,
            package: PackageIdentityJson::from(&identity.package),
            symbol: &identity.symbol,
        }
    }
}
#[derive(Serialize)]
struct PackageIdentityJson<'a> {
    name: &'a str,
    revision: &'a Option<String>,
    source: PackageSourceJson<'a>,
    version: &'a str,
}
impl<'a> From<&'a willow_compiler::package::PackageIdentity> for PackageIdentityJson<'a> {
    fn from(identity: &'a willow_compiler::package::PackageIdentity) -> Self {
        Self {
            name: &identity.name,
            revision: &identity.revision,
            source: PackageSourceJson(&identity.source),
            version: &identity.version,
        }
    }
}
struct PackageSourceJson<'a>(&'a willow_compiler::package::PackageSourceIdentity);
impl Serialize for PackageSourceJson<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        use willow_compiler::package::PackageSourceIdentity;
        match self.0 {
            PackageSourceIdentity::Path { path } => {
                let mut row = serializer.serialize_struct("PackageSourceIdentity", 2)?;
                row.serialize_field("kind", "path")?;
                row.serialize_field("path", path)?;
                row.end()
            }
            PackageSourceIdentity::Git { url } => {
                let mut row = serializer.serialize_struct("PackageSourceIdentity", 2)?;
                row.serialize_field("kind", "git")?;
                row.serialize_field("url", url)?;
                row.end()
            }
            PackageSourceIdentity::GitSubdirectory { url, path } => {
                let mut row = serializer.serialize_struct("PackageSourceIdentity", 3)?;
                row.serialize_field("kind", "git_subdirectory")?;
                row.serialize_field("path", path)?;
                row.serialize_field("url", url)?;
                row.end()
            }
        }
    }
}

// These complete schema literals are independent of every project and
// request. Reuse their encoding, not query results or evidence, so the common
// proven-absent state does not repeatedly escape the same six field names.
static ABSENT_EFFECT_JSON: std::sync::LazyLock<[Box<serde_json::value::RawValue>; 14]> =
    std::sync::LazyLock::new(|| {
        std::array::from_fn(|bit| {
            use willow_compiler::ai::query_result::{EffectState, EvidenceKind, State};
            let value: EffectState = EffectState {
                assumption: None,
                effect: 1u16 << bit,
                evidence_kind: EvidenceKind::CompilerProven,
                state: State::None,
                unknown_reasons: Vec::new(),
                witness: None,
            };
            serde_json::value::to_raw_value(&EffectJsonFields(&value))
                .expect("the fixed absent-effect schema is JSON serializable")
        })
    });

fn absent_effect_json(
    value: &willow_compiler::ai::query_result::EffectState,
) -> Option<&'static serde_json::value::RawValue> {
    use willow_compiler::ai::query_result::{EvidenceKind, State};
    (value.effect.is_power_of_two()
        && value.effect.trailing_zeros() < willow_abi::RuntimeEffects::BIT_COUNT
        && value.state == State::None
        && value.evidence_kind == EvidenceKind::CompilerProven
        && value.assumption.is_none()
        && value.witness.is_none()
        && value.unknown_reasons.is_empty())
    .then(|| ABSENT_EFFECT_JSON[value.effect.trailing_zeros() as usize].as_ref())
}

#[cfg(test)]
struct EffectJson<'a>(&'a willow_compiler::ai::query_result::EffectState);
#[cfg(test)]
impl Serialize for EffectJson<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        if let Some(raw) = absent_effect_json(self.0) {
            return raw.serialize(serializer);
        }
        EffectJsonFields(self.0).serialize(serializer)
    }
}

struct EffectJsonFields<'a>(&'a willow_compiler::ai::query_result::EffectState);
impl Serialize for EffectJsonFields<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let value = self.0;
        let mut row = serializer.serialize_struct("EffectState", 6)?;
        row.serialize_field("assumption", &value.assumption.as_ref().map(CanonicalJson))?;
        row.serialize_field("effect", &value.effect)?;
        row.serialize_field("evidence_kind", &value.evidence_kind)?;
        row.serialize_field("state", &value.state)?;
        row.serialize_field("unknown_reasons", &CanonicalItems(&value.unknown_reasons))?;
        row.serialize_field("witness", &value.witness.as_ref().map(CanonicalJson))?;
        row.end()
    }
}
#[cfg(test)]
struct EffectJsons<'a>(&'a [willow_compiler::ai::query_result::EffectState]);
#[cfg(test)]
impl Serialize for EffectJsons<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut items = serializer.serialize_seq(Some(self.0.len()))?;
        for item in self.0 {
            items.serialize_element(&EffectJson(item))?;
        }
        items.end()
    }
}
#[cfg(test)]
struct ImpactJson<'a>(&'a willow_compiler::ai::ImpactNode);
#[cfg(test)]
impl Serialize for ImpactJson<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let value = self.0;
        let len = 6
            + usize::from(value.interactions.is_some())
            + usize::from(value.kind.is_some())
            + usize::from(value.relation.is_some())
            + usize::from(value.selector.is_some());
        let mut row = serializer.serialize_struct("ImpactNode", len)?;
        row.serialize_field("distance", &value.distance)?;
        row.serialize_field("effects", &EffectJsons(&value.effects))?;
        row.serialize_field("graph_distance", &value.graph_distance)?;
        row.serialize_field("id", &value.id)?;
        row.serialize_field(
            "identity",
            &value.identity.as_ref().map(SymbolIdentityJson::from),
        )?;
        if let Some(interactions) = &value.interactions {
            row.serialize_field("interactions", interactions)?;
        }
        if let Some(kind) = value.kind {
            row.serialize_field("kind", &kind)?;
        }
        row.serialize_field("level", &value.level)?;
        if let Some(relation) = value.relation {
            row.serialize_field("relation", &relation)?;
        }
        if let Some(selector) = &value.selector {
            row.serialize_field("selector", selector)?;
        }
        row.end()
    }
}
// Schema keys are trusted literals; every dynamic value still goes through
// serde escaping. Keep one bounded row buffer and the canonical rich-fact path.
fn encode_impact_row(row: &mut Vec<u8>, value: &willow_compiler::ai::ImpactNode) -> Result<()> {
    row.extend_from_slice(b"{\"distance\":");
    serde_json::to_writer(&mut *row, &value.distance)?;
    row.extend_from_slice(b",\"effects\":[");
    for (index, state) in value.effects.iter().enumerate() {
        if index != 0 {
            row.push(b',');
        }
        if let Some(raw) = absent_effect_json(state) {
            row.extend_from_slice(raw.get().as_bytes());
        } else {
            serde_json::to_writer(&mut *row, &EffectJsonFields(state))?;
        }
    }
    row.extend_from_slice(b"],\"graph_distance\":");
    serde_json::to_writer(&mut *row, &value.graph_distance)?;
    row.extend_from_slice(b",\"id\":");
    serde_json::to_writer(&mut *row, &value.id)?;
    row.extend_from_slice(b",\"identity\":");
    if let Some(identity) = &value.identity {
        encode_identity(row, identity)?;
    } else {
        row.extend_from_slice(b"null");
    }
    if let Some(interactions) = &value.interactions {
        row.extend_from_slice(b",\"interactions\":");
        serde_json::to_writer(&mut *row, interactions)?;
    }
    if let Some(kind) = value.kind {
        row.extend_from_slice(b",\"kind\":");
        serde_json::to_writer(&mut *row, &kind)?;
    }
    row.extend_from_slice(b",\"level\":");
    serde_json::to_writer(&mut *row, &value.level)?;
    if let Some(relation) = value.relation {
        row.extend_from_slice(b",\"relation\":");
        serde_json::to_writer(&mut *row, &relation)?;
    }
    if let Some(selector) = &value.selector {
        row.extend_from_slice(b",\"selector\":");
        serde_json::to_writer(&mut *row, selector)?;
    }
    row.push(b'}');
    Ok(())
}

fn encode_identity(
    row: &mut Vec<u8>,
    identity: &willow_compiler::ai::SymbolIdentity,
) -> Result<()> {
    use willow_compiler::package::PackageSourceIdentity;
    row.extend_from_slice(b"{\"module\":");
    serde_json::to_writer(&mut *row, &identity.module)?;
    row.extend_from_slice(b",\"package\":{\"name\":");
    serde_json::to_writer(&mut *row, &identity.package.name)?;
    row.extend_from_slice(b",\"revision\":");
    serde_json::to_writer(&mut *row, &identity.package.revision)?;
    row.extend_from_slice(b",\"source\":{\"kind\":");
    match &identity.package.source {
        PackageSourceIdentity::Path { path } => {
            row.extend_from_slice(b"\"path\",\"path\":");
            serde_json::to_writer(&mut *row, path)?;
        }
        PackageSourceIdentity::Git { url } => {
            row.extend_from_slice(b"\"git\",\"url\":");
            serde_json::to_writer(&mut *row, url)?;
        }
        PackageSourceIdentity::GitSubdirectory { url, path } => {
            row.extend_from_slice(b"\"git_subdirectory\",\"path\":");
            serde_json::to_writer(&mut *row, path)?;
            row.extend_from_slice(b",\"url\":");
            serde_json::to_writer(&mut *row, url)?;
        }
    }
    row.extend_from_slice(b"},\"version\":");
    serde_json::to_writer(&mut *row, &identity.package.version)?;
    row.extend_from_slice(b"},\"symbol\":");
    serde_json::to_writer(&mut *row, &identity.symbol)?;
    row.push(b'}');
    Ok(())
}

#[derive(Serialize)]
struct LocationJson<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    column: Option<usize>,
    end: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<usize>,
    path: &'a str,
    start: usize,
}
impl<'a> From<&'a willow_compiler::ai::Location> for LocationJson<'a> {
    fn from(value: &'a willow_compiler::ai::Location) -> Self {
        Self {
            column: value.display.as_ref().map(|v| v.column),
            end: value.end,
            line: value.display.as_ref().map(|v| v.line),
            path: &value.path,
            start: value.start,
        }
    }
}
struct ReferenceJson<'a>(&'a willow_compiler::ai::query_result::ReferenceRecord);
impl Serialize for ReferenceJson<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let value = self.0;
        let mut row = serializer.serialize_map(None)?;
        if let Some(v) = &value.certainty {
            row.serialize_entry("certainty", v)?;
        }
        if let Some(v) = &value.fingerprint {
            row.serialize_entry("fingerprint", v)?;
        }
        if let Some(v) = &value.flow {
            row.serialize_entry("flow", v)?;
        }
        if let Some(v) = &value.function {
            row.serialize_entry("function", v)?;
        }
        row.serialize_entry(
            "identity",
            &value.identity.as_ref().map(SymbolIdentityJson::from),
        )?;
        row.serialize_entry("location", &LocationJson::from(&value.location))?;
        if let Some(v) = &value.node {
            row.serialize_entry("node", v)?;
        }
        if let Some(v) = &value.occurrences {
            row.serialize_entry("occurrences", v)?;
        }
        if let Some(v) = &value.operation {
            row.serialize_entry("operation", &CanonicalJson(v))?;
        }
        if let Some(v) = &value.reason {
            row.serialize_entry("reason", v)?;
        }
        row.serialize_entry("role", &value.role)?;
        row.serialize_entry("target", &value.target)?;
        if let Some(v) = &value.ty {
            row.serialize_entry("ty", &CanonicalJson(v))?;
        }
        row.end()
    }
}
fn stream_json_borrowed<T: Serialize>(
    writer: &mut StreamOutput<impl std::io::Write>,
    records: impl ExactSizeIterator<Item = T>,
    depth: usize,
) -> Result<()> {
    stream_json_rows(writer, records, depth, |row, record| {
        serde_json::to_writer(row, &record).map_err(Into::into)
    })
}

fn stream_json_rows<T>(
    writer: &mut StreamOutput<impl std::io::Write>,
    records: impl ExactSizeIterator<Item = T>,
    depth: usize,
    mut encode: impl FnMut(&mut Vec<u8>, T) -> Result<()>,
) -> Result<()> {
    let empty = records.len() == 0;
    // Reuse one row allocation. Serde's small field writes terminate at Vec,
    // rather than crossing the capped writer and transport buffer each time.
    // Capacity is bounded by the largest record, independently of row count.
    let mut row = Vec::new();
    writer.write_all(b"[")?;
    for (index, record) in records.enumerate() {
        if index != 0 {
            writer.write_all(b",")?;
        }
        row.clear();
        encode(&mut row, record)?;
        writer.write_all(&row)?;
        writer.boundary(depth + 1);
    }
    writer.write_all(b"]")?;
    if empty {
        writer.boundary(depth);
    }
    Ok(())
}

fn stream_json_changes(
    writer: &mut StreamOutput<impl std::io::Write>,
    records: &[willow_compiler::ai::edit::DiffChange],
    depth: usize,
) -> Result<()> {
    writer.write_all(b"[")?;
    for (index, record) in records.iter().enumerate() {
        if index != 0 {
            writer.write_all(b",")?;
        }
        writer.write_all(b"{\"diff\":")?;
        serde_json::to_writer(&mut *writer, &record.diff)?;
        writer.write_all(b",\"path\":")?;
        serde_json::to_writer(&mut *writer, &record.path)?;
        writer.write_all(b"}")?;
        writer.boundary(depth + 1);
    }
    writer.write_all(b"]")?;
    if records.is_empty() {
        writer.boundary(depth);
    }
    Ok(())
}

fn stream_json_facts(
    writer: &mut StreamOutput<impl std::io::Write>,
    facts: &[ExplainedEffect],
    depth: usize,
) -> Result<()> {
    writer.write_all(b"[")?;
    for (index, fact) in facts.iter().enumerate() {
        if index != 0 {
            writer.write_all(b",")?;
        }
        let mut record = fact.clone();
        let chain = record.call_chain.take();
        let Value::Object(mut fields) = serde_json::to_value(record)? else {
            unreachable!()
        };
        if chain.is_some() {
            fields.insert("call_chain".into(), Value::Null);
        }
        writer.write_all(b"{")?;
        for (index, (key, value)) in fields.iter().enumerate() {
            if index != 0 {
                writer.write_all(b",")?;
            }
            serde_json::to_writer(&mut *writer, key)?;
            writer.write_all(b":")?;
            if key == "call_chain" {
                serde_json::to_writer(&mut *writer, &chain)?;
            } else {
                serde_json::to_writer(&mut *writer, value)?;
            }
        }
        writer.write_all(b"}")?;
        writer.boundary(depth + 1);
    }
    writer.write_all(b"]")?;
    if facts.is_empty() {
        writer.boundary(depth);
    };
    Ok(())
}

fn stream_json_value(
    writer: &mut StreamOutput<impl std::io::Write>,
    value: &Value,
    path: &mut Vec<String>,
    evidence: &Option<Vec<ExplainedEffect>>,
    compiler: &Option<Vec<ExplainedEffect>>,
    lists: &JsonLists,
) -> Result<()> {
    match path.as_slice() {
        [result, field] if result == "result" && field == "references" => {
            if let Some(records) = &lists.references {
                return stream_json_borrowed(writer, records.iter().map(ReferenceJson), path.len());
            }
        }
        [result, field] if result == "result" && field == "unresolved_candidates" => {
            if let Some(records) = &lists.unresolved {
                return stream_json_borrowed(writer, records.iter().map(ReferenceJson), path.len());
            }
        }
        [result, impact, field] if result == "result" && impact == "impact" && field == "nodes" => {
            if let Some(records) = &lists.nodes {
                return stream_json_rows(writer, records.iter(), path.len(), encode_impact_row);
            }
        }
        _ => {}
    }
    match path.as_slice() {
        [result, field] if result == "result" && field == "segments" => {
            if let Some(records) = &lists.segments {
                return stream_json_items(writer, records, path.len());
            }
        }
        [result, extended, field] if result == "result" && extended == "extended" => {
            match field.as_str() {
                "opportunities" => {
                    if let Some(records) = &lists.opportunities {
                        return stream_json_items(writer, records, path.len());
                    }
                }
                "scopes" => {
                    if let Some(records) = &lists.scopes {
                        return stream_json_items(writer, records, path.len());
                    }
                }
                "protocols" => {
                    if let Some(records) = &lists.protocols {
                        return stream_json_items(writer, records, path.len());
                    }
                }
                _ => {}
            }
        }
        _ => {}
    }
    if let [result, field] = path.as_slice()
        && result == "result"
    {
        match field.as_str() {
            "changes" => {
                if let Some(records) = &lists.changes {
                    return stream_json_changes(writer, records, path.len());
                }
            }
            "candidates" => {
                if let Some(records) = &lists.candidates {
                    return stream_json_items(writer, records, path.len());
                }
            }
            "suggestions" => {
                if let Some(records) = &lists.suggestions {
                    return stream_json_items(writer, records, path.len());
                }
            }
            _ => {}
        }
    }
    match path.as_slice() {
        [result, field] if result == "result" => match field.as_str() {
            "suggestion_candidates" => {
                if let Some(records) = &lists.suggestion_candidates {
                    return stream_json_items(writer, records, path.len());
                }
            }
            "resolved_symbols" => {
                if let Some(records) = &lists.resolved_symbols {
                    return stream_json_items(writer, records, path.len());
                }
            }
            _ => {}
        },
        [result, symbol, field] if result == "result" && symbol == "symbol" => {
            match field.as_str() {
                "locations" => {
                    if let Some(records) = &lists.locations {
                        return stream_json_items(writer, records, path.len());
                    }
                }
                "callees" => {
                    if let Some(records) = &lists.callees {
                        return stream_json_items(writer, records, path.len());
                    }
                }
                "unresolved" => {
                    if let Some(records) = &lists.function_unresolved {
                        return stream_json_items(writer, records, path.len());
                    }
                }
                _ => {}
            }
        }
        _ => {}
    }
    let records = match path.as_slice() {
        [result, field] if result == "result" && field == "effect_evidence" => evidence.as_deref(),
        [result, field] if result == "result" && field == "compiler_witnesses" => {
            compiler.as_deref()
        }
        _ => None,
    };
    if let Some(records) = records {
        return stream_json_facts(writer, records, path.len());
    }
    match value {
        Value::Object(fields) if !fields.is_empty() => {
            writer.write_all(b"{")?;
            for (index, (key, value)) in fields.iter().enumerate() {
                if index != 0 {
                    writer.write_all(b",")?;
                }
                serde_json::to_writer(&mut *writer, key)?;
                writer.write_all(b":")?;
                path.push(key.clone());
                stream_json_value(writer, value, path, evidence, compiler, lists)?;
                path.pop();
            }
            writer.write_all(b"}")?;
        }
        Value::Array(items) if !items.is_empty() => {
            writer.write_all(b"[")?;
            for (index, item) in items.iter().enumerate() {
                if index != 0 {
                    writer.write_all(b",")?;
                }
                serde_json::to_writer(&mut *writer, item)?;
                writer.boundary(path.len() + 1);
            }
            writer.write_all(b"]")?;
        }
        _ => {
            serde_json::to_writer(&mut *writer, value)?;
            writer.boundary(path.len());
        }
    }
    Ok(())
}

fn stream_json(
    value: &mut CommandOutput,
    writer: &mut impl std::io::Write,
    limit: Option<usize>,
) -> Result<()> {
    let mut writer = StreamOutput::new(writer, limit);

    let mut lists = JsonLists::default();
    if let Some(
        CommandResult::Diff { preview, .. } | CommandResult::Rename(RenameResult::Preview(preview)),
    ) = &mut value.result
        && let Some(changes) = &mut preview.preview.changes
    {
        lists.changes = Some(std::mem::take(changes));
    }
    if let Some(
        CommandResult::Query(query) | CommandResult::Rename(RenameResult::Resolution(query)),
    ) = &mut value.result
    {
        match &mut query.data {
            DirectQueryData::Semantic(QueryData::References {
                references,
                unresolved_candidates,
                ..
            }) => {
                lists.references = Some(std::mem::take(references));
                if let Some(items) = unresolved_candidates {
                    lists.unresolved = Some(std::mem::take(items));
                }
            }
            DirectQueryData::Impact { impact, .. } => {
                lists.nodes = Some(std::mem::take(&mut impact.nodes));
            }
            DirectQueryData::Semantic(QueryData::Symbol {
                symbol,
                resolved_symbols,
            }) => {
                if let Some(records) = resolved_symbols {
                    lists.resolved_symbols = Some(std::mem::take(records));
                }
                if let SymbolInfo::Function(function) = symbol {
                    lists.locations = Some(std::mem::take(&mut function.locations));
                    lists.function_unresolved = Some(std::mem::take(&mut function.unresolved));
                    if let Some(records) = &mut function.callees {
                        lists.callees = Some(std::mem::take(records));
                    }
                }
            }
            DirectQueryData::Ambiguous { candidates } => {
                lists.candidates = Some(std::mem::take(candidates));
            }
            DirectQueryData::Unknown {
                suggestions,
                suggestion_candidates,
            } => {
                lists.suggestions = Some(std::mem::take(suggestions));
                lists.suggestion_candidates = Some(std::mem::take(suggestion_candidates));
            }
            DirectQueryData::Parallel(report) => {
                lists.segments = Some(std::mem::take(&mut report.segments));
                if let Some(extended) = &mut report.extended {
                    lists.opportunities = Some(std::mem::take(&mut extended.opportunities));
                    lists.scopes = Some(std::mem::take(&mut extended.scopes));
                    lists.protocols = Some(std::mem::take(&mut extended.protocols));
                }
            }
            _ => {}
        }
    }

    let mut evidence = None;
    let mut compiler = None;
    if let Some(CommandResult::Query(result)) = &mut value.result
        && let Some(effects) = result.effects_mut()
    {
        if let Some(facts) = &mut effects.effect_evidence {
            evidence = Some(std::mem::take(facts));
        }
        if let Some(Some(facts)) = &mut effects.compiler_witnesses {
            compiler = Some(std::mem::take(facts));
        }
    }

    let mut metadata = serde_json::to_value(&*value)?;
    if lists
        .suggestion_candidates
        .as_ref()
        .is_some_and(|items| !items.is_empty())
        && let Some(Value::Object(result)) = metadata.get_mut("result")
    {
        result.insert("suggestion_candidates".into(), Value::Array(Vec::new()));
    }
    let result = stream_json_value(
        &mut writer,
        &metadata,
        &mut Vec::new(),
        &evidence,
        &compiler,
        &lists,
    )
    .and_then(|()| {
        writer.write_all(b"\n")?;
        Ok(())
    });
    if let Some(CommandResult::Query(query)) = &mut value.result
        && let Some(effects) = query.effects_mut()
    {
        if evidence.is_some() {
            effects.effect_evidence = evidence;
        }
        if compiler.is_some() {
            effects.compiler_witnesses = Some(compiler);
        }
    }
    if let Some(
        CommandResult::Diff { preview, .. } | CommandResult::Rename(RenameResult::Preview(preview)),
    ) = &mut value.result
        && let Some(changes) = lists.changes
    {
        preview.preview.changes = Some(changes);
    }
    if let Some(
        CommandResult::Query(query) | CommandResult::Rename(RenameResult::Resolution(query)),
    ) = &mut value.result
    {
        match &mut query.data {
            DirectQueryData::Semantic(QueryData::References {
                references,
                unresolved_candidates,
                ..
            }) => {
                if let Some(items) = lists.references {
                    *references = items;
                }
                if let Some(items) = lists.unresolved {
                    *unresolved_candidates = Some(items);
                }
            }
            DirectQueryData::Impact { impact, .. } => {
                if let Some(nodes) = lists.nodes {
                    impact.nodes = nodes;
                }
            }
            DirectQueryData::Semantic(QueryData::Symbol {
                symbol,
                resolved_symbols,
            }) => {
                if let Some(records) = lists.resolved_symbols {
                    *resolved_symbols = Some(records);
                }
                if let SymbolInfo::Function(function) = symbol {
                    if let Some(records) = lists.locations {
                        function.locations = records;
                    }
                    if let Some(records) = lists.function_unresolved {
                        function.unresolved = records;
                    }
                    if let Some(records) = lists.callees {
                        function.callees = Some(records);
                    }
                }
            }
            DirectQueryData::Ambiguous { candidates } => {
                if let Some(items) = lists.candidates {
                    *candidates = items;
                }
            }
            DirectQueryData::Unknown {
                suggestions,
                suggestion_candidates,
            } => {
                if let Some(records) = lists.suggestion_candidates {
                    *suggestion_candidates = records;
                }
                if let Some(items) = lists.suggestions {
                    *suggestions = items;
                }
            }
            DirectQueryData::Parallel(report) => {
                if let Some(segments) = lists.segments {
                    report.segments = segments;
                }
                if let Some(extended) = &mut report.extended {
                    if let Some(items) = lists.opportunities {
                        extended.opportunities = items;
                    }
                    if let Some(items) = lists.scopes {
                        extended.scopes = items;
                    }
                    if let Some(items) = lists.protocols {
                        extended.protocols = items;
                    }
                }
            }
            _ => {}
        }
    }
    result?;
    writer.finish(true)
}

#[cfg(test)]
fn render_json(value: &Value, limit: Option<usize>) -> Result<String> {
    let Some(limit) = limit else {
        return Ok(format!("{}\n", serde_json::to_string(value)?));
    };
    let mut text = String::new();
    let mut boundaries = Vec::new();
    let mut chars = 0;
    json_items(value, &mut text, &mut boundaries, &mut chars, 0);
    text.push('\n');
    capped_prefix(&text, &boundaries, limit, true)
}
#[cfg(test)]
fn render(value: &CommandOutput, options: &Options) -> Result<String> {
    if options.format != OutputFormat::Human {
        return render_json(&serde_json::to_value(value)?, options.max_chars);
    }
    let Some(limit) = options.max_chars else {
        return Ok(format!("{}\n", human(value, options)));
    };
    let mut text = String::new();
    let mut boundaries = Vec::new();
    let mut chars = 0;
    for item in human_items(value, options) {
        chars += item.chars().count() + 1;
        text.push_str(&item);
        text.push('\n');
        boundaries.push(Boundary {
            end: text.len(),
            chars,
            closing: 0,
        });
    }
    capped_prefix(&text, &boundaries, limit, false)
}

fn query_output(command: DirectCommand, result: Result<CommandOutput>) -> (CommandOutput, i32) {
    match result {
        Ok(value) => {
            let code = i32::from(value.status != Status::Ok);
            (value, code)
        }
        Err(error) => {
            let mut value = CommandOutput::new(command, Status::Error);
            value.message = Some(format!("{error:#}"));
            if let Some(rejection) = error.downcast_ref::<willow_compiler::ai::edit::Rejection>() {
                let l = &rejection.location;
                value.location = Some(willow_compiler::ai::edit::RejectionLocation {
                    path: l.path.clone(),
                    start: l.start,
                    end: l.end,
                    line: l.line,
                    column: l.column,
                });
            }
            (value, 1)
        }
    }
}

fn write_output(
    mut value: CommandOutput,
    code: i32,
    warnings: usize,
    options: &Options,
    output: &mut dyn std::io::Write,
    errors: &mut dyn std::io::Write,
) -> Result<i32> {
    if warnings > 0 {
        value.diagnostics = Some(WarningCounts { warnings });
    }
    let rendered = {
        let mut output = std::io::BufWriter::new(output);
        let result = if options.format == OutputFormat::Human {
            stream_human(&value, options, &mut output)
        } else {
            stream_json(&mut value, &mut output, options.max_chars)
        };
        result.and_then(|()| {
            output.flush()?;
            Ok(())
        })
    };
    if let Err(error) = rendered {
        writeln!(errors, "{error:#}")?;
        return Ok(2);
    }
    if warnings > 0 && !options.warnings && options.format == OutputFormat::Human {
        writeln!(
            errors,
            "note: {} suppressed; rerun with --warnings to show them",
            counted(warnings as u64, "checker warning")
        )?;
    }
    Ok(code)
}

#[derive(serde::Serialize, serde::Deserialize)]
struct RemoteRequest {
    family: String,
    source: String,
    project: Option<PathBuf>,
    options: Options,
}

impl Options {
    fn remote(&self) -> Result<Option<i32>> {
        // Effects already has its selected-summary transport. Once the owner
        // accepts a semantic request, transport failure must never rerun it.
        if self.command == DirectCommand::Effects || !willow_abi::settings::compiler_owner() {
            return Ok(None);
        }
        let selected = (|| -> Result<_> {
            if let Some(source) = &self.source {
                let source = std::path::Path::new(source);
                let source = if source.is_absolute() {
                    source.to_path_buf()
                } else {
                    std::env::current_dir()?.join(source)
                };
                std::fs::canonicalize(&source)?;
                return Ok((source, None));
            }
            let directory = self
                .project
                .as_deref()
                .unwrap_or_else(|| std::path::Path::new("."));
            let (path, root) =
                project::find_project_manifest(directory).context("project manifest")?;
            let manifest = project::ProjectManifest::load(&path)?;
            Ok((
                manifest.entry_point(&root),
                Some(std::fs::canonicalize(root)?),
            ))
        })();
        let Ok((source, project)) = selected else {
            return Ok(None);
        };
        let Some(source) = source.to_str() else {
            return Ok(None);
        };
        let mut options = serde_json::to_value(self)?;
        if let Some(profile) = &self.profile {
            let profile = if profile.is_absolute() {
                profile.clone()
            } else {
                std::env::current_dir()?.join(profile)
            };
            options["profile"] = serde_json::to_value(profile)?;
        }
        willow_compiler::compiler_db::owner::semantic::query(
            source,
            project.as_deref(),
            serde_json::json!({"family":"direct", "source":source, "project":project, "options":options}),
        )
    }
}

pub(super) fn serve(
    payload: Value,
    cache: &mut willow_compiler::SemanticCache,
    output: &mut dyn std::io::Write,
    errors: &mut dyn std::io::Write,
) -> Result<i32> {
    use willow_compiler::SemanticMode;
    let request: RemoteRequest = serde_json::from_value(payload)?;
    let options = request.options;
    let mode = match options.command {
        DirectCommand::Rename => SemanticMode::Edit,
        DirectCommand::Parallel if options.extended => SemanticMode::Extended,
        DirectCommand::Parallel => SemanticMode::Parallel,
        _ => SemanticMode::Overview,
    };
    struct Diagnostics<'a, 'b>(
        &'a std::cell::RefCell<&'b mut dyn std::io::Write>,
        Option<(&'a str, &'a str)>,
    );
    impl willow_compiler::diagnostics::DiagnosticEmitter for Diagnostics<'_, '_> {
        fn emit(
            &mut self,
            diagnostic: &willow_compiler::diagnostics::Diagnostic,
            sources: &dyn willow_compiler::diagnostics::source_map::SourceLookup,
        ) -> std::io::Result<()> {
            use willow_compiler::diagnostics::{ErrorCode, FileId, SourceMap};
            if diagnostic.code == ErrorCode::E0056
                && let Some((access, display)) = self.1
                && let Some(map) = sources.get(FileId::ENTRY)
                && map.path == access
            {
                let mut shown = SourceMap::new(&map.path, &map.source);
                shown.display = Some(display.to_owned());
                return willow_compiler::diagnostics::reporter::emit_with(
                    diagnostic,
                    &shown,
                    &mut *self.0.borrow_mut(),
                );
            }
            willow_compiler::diagnostics::reporter::emit_with(
                diagnostic,
                sources,
                &mut *self.0.borrow_mut(),
            )
        }
    }
    let errors = std::cell::RefCell::new(errors);
    let spelling = options
        .source
        .as_deref()
        .map(|display| (request.source.as_str(), display));
    let mut human = Diagnostics(&errors, spelling);
    let mut project_emitter;
    let inner: &mut dyn willow_compiler::diagnostics::DiagnosticEmitter =
        if let Some(root) = &request.project {
            project_emitter = willow_compiler::diagnostics::ProjectEmitter {
                root,
                inner: &mut human,
            };
            &mut project_emitter
        } else {
            &mut human
        };
    let mut warnings = 0;
    let mut query_warnings = 0;
    let result = cache.with_session(
        &request.source,
        request.project.clone(),
        mode,
        &mut WarningFilter {
            inner,
            show: options.warnings,
            count: &mut warnings,
        },
        |session| {
            let mut human = Diagnostics(&errors, spelling);
            let mut project_emitter;
            let inner: &mut dyn willow_compiler::diagnostics::DiagnosticEmitter =
                if let Some(root) = &request.project {
                    project_emitter = willow_compiler::diagnostics::ProjectEmitter {
                        root,
                        inner: &mut human,
                    };
                    &mut project_emitter
                } else {
                    &mut human
                };
            options.query_selected(
                session,
                &request.source,
                request.project.is_some(),
                &mut WarningFilter {
                    inner,
                    show: options.warnings,
                    count: &mut query_warnings,
                },
            )
        },
    );
    let (mut value, code) = query_output(options.command, result);
    if let Some((access, display)) = spelling
        && let Some(message) = &mut value.message
    {
        let prefix = format!("cannot read {access}:");
        if message.starts_with(&prefix) {
            message.replace_range(..prefix.len(), &format!("cannot read {display}:"));
        }
    }
    write_output(
        value,
        code,
        warnings + query_warnings,
        &options,
        output,
        &mut *errors.borrow_mut(),
    )
}

pub(super) fn run(command: &str, parsed: Result<Options>, human_errors: bool) -> Result<i32> {
    if let Ok(options) = &parsed {
        if let Some(code) = options.remote()? {
            return Ok(code);
        }
        let mut warnings = 0;
        let (value, code) = query_output(options.command, options.execute(&mut warnings));
        return write_output(
            value,
            code,
            warnings,
            options,
            &mut std::io::stdout().lock(),
            &mut std::io::stderr().lock(),
        );
    }
    let error = parsed.err().expect("invalid arguments");
    let mut value = CommandOutput::new(
        DirectCommand::parse(command).expect("direct dispatch validates command"),
        Status::InvalidArguments,
    );
    value.message = Some(format!("{error:#}"));
    if human_errors {
        eprintln!(
            "{}",
            value.message.as_deref().unwrap_or("invalid arguments")
        );
    } else {
        println!("{}", serde_json::to_string(&serde_json::to_value(&value)?)?);
    }
    Ok(2)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod kind_tests {
    use super::*;

    #[test]
    fn direct_kind_accepts_every_symbol_kind() {
        for kind in SYMBOL_KINDS {
            for inline in [false, true] {
                let mut args = vec!["effects".to_owned(), "main::parallel".to_owned()];
                if inline {
                    args.push(format!("--kind={kind}"));
                } else {
                    args.extend(["--kind".to_owned(), (*kind).to_owned()]);
                }
                let options = Options::parse(&args).unwrap();
                assert_eq!(
                    options.filter.kind.as_ref().map(SymbolKind::as_str),
                    Some(*kind)
                );
            }
        }
    }
}
