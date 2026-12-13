//! Concise presentation only: proof facts and full evidence remain in the reports.
use super::{Certainty, Proof, Reason, Report, Segment, suggest::Obligation};
use crate::ai::Location;

/// Keep paths and other source-controlled labels within a single output entry.
pub fn single_line(text: &str) -> String {
    let mut line = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
            line.extend(c.escape_default());
        } else {
            line.push(c);
        }
    }
    line
}

/// Stable, actionable language shared by both command front ends. Never suggest
/// weakening a contract or removing synchronization to obtain a positive verdict.
pub fn message(code: &str, detail: &str) -> &'static str {
    let code = if code == "UNSUPPORTED_PATTERN" {
        detail
    } else {
        code
    };
    match code {
        "data.raw" | "data.war" | "data.waw" | "DATA_DEPENDENCY" => {
            "shared data depends on source order; split the inputs or keep these operations sequential"
        }
        "effect.io" | "IO_ORDER" => {
            "I/O order is observable; move I/O after the independent computation"
        }
        "effect.panic" | "PANIC_ORDER" => {
            "failure order may change; validate inputs before starting independent work"
        }
        "progress.unknown" | "MAY_NOT_TERMINATE" => {
            "termination is unproven; use bounded work before overlapping these calls"
        }
        "analysis.budget" | "ANALYSIS_LIMIT" => {
            "analysis limit reached; split this function into smaller helpers"
        }
        "memory.alias-unknown" | "ALIAS_UNKNOWN" => {
            "inputs may share mutable storage; use separate owned inputs or immutable values"
        }
        "ownership.loan" | "LOAN_CONFLICT" if detail.contains("&mut") => {
            "conflicting &mut array borrow at this site; keep these calls sequential until the write borrow ends"
        }
        "ownership.loan" | "LOAN_CONFLICT" => {
            "exclusive borrow conflicts at the shown access sites; keep these accesses sequential until the borrow ends"
        }
        "ownership.capture" | "TASK_ESCAPE" if detail.contains("direct variable argument") => {
            "this task loan needs a direct array argument; bind the array first and call a reader function"
        }
        "ownership.capture" | "TASK_ESCAPE"
            if detail.contains("Shared array task loan conflicts") =>
        {
            "shared array loan conflicts with the shown borrowed input or capture; keep these calls sequential"
        }
        "ownership.capture" | "TASK_ESCAPE" => {
            "a task may retain borrowed data; pass owned data and join within its lifetime"
        }
        "rewrite.contract" | "CONTRACT_CHANGE" => {
            "overlap would change a caller contract; keep this call sequential within that contract"
        }
        "sync.lock" | "rewrite.lock" | "LOCK_CONTEXT" => {
            "work runs under a lock; extract independent work outside the locked section"
        }
        "cleanup.defer" | "cleanup.resource" | "cleanup.unwind" | "rewrite.cleanup"
        | "LIFETIME_CHANGE" => {
            "cleanup order may change; finish and join independent work before cleanup begins"
        }
        "native.boundary" | "NATIVE_UNKNOWN" => {
            "native effects are unknown; keep the native call sequential and isolate independent Willow work"
        }
        "sync.wait" | "task.join" | "sync.channel" | "sync.atomic" | "task.select"
        | "task.lifetime" | "task.spawn" | "WAIT_PROTOCOL" => {
            "synchronization order must be preserved; keep this boundary sequential and overlap work within each side"
        }
        "control.branch" | "control.loop" | "control.exit" | "CONTROL_FLOW" => {
            "control flow separates the work; place independent calls together within one branch or iteration"
        }
        "map.signature" | "MAP_SIGNATURE" => {
            "map shape is unsupported; use frozen integer input and a fresh ordered destination"
        }
        "map.capture" | "MAPPER_CAPTURE_UNKNOWN" => {
            "mapper captures are unproven; pass immutable inputs to a noncapturing mapper"
        }
        "external.review" | "EXTERNAL_IO_REVIEW" => {
            "external I/O needs review; isolate pure computation from the I/O"
        }
        "dispatch.incomplete" => {
            "call targets are unresolved; use a directly resolved helper for independent work"
        }
        "effect.unknown" => "call effects are unknown; isolate the call from independent work",
        "evaluation.order" => {
            "argument order matters; evaluate arguments sequentially before starting tasks"
        }
        _ => {
            "this form cannot be proven safe to overlap; extract independent work into direct calls"
        }
    }
}

fn at(location: &Location) -> String {
    match &location.display {
        Some(p) => format!("{}:{}:{}", location.path, p.line, p.column),
        None => format!("{}:{}..{}", location.path, location.start, location.end),
    }
}
fn evidence(message: &str, location: &Location, origin: Option<&Location>) -> String {
    let mut text = format!("{message} at {}", at(location));
    if let Some(origin) = origin {
        text.push_str(&format!("; origin {}", at(origin)));
    }
    text
}
fn obligation(obligations: &[Obligation]) -> String {
    obligations
        .iter()
        .find(|o| o.status == "FAILED")
        .or_else(|| obligations.iter().find(|o| o.status == "UNKNOWN"))
        .map_or_else(
            || "independent work; can overlap with ordered joins".into(),
            |o| {
                evidence(
                    message(o.reason_code, &o.detail),
                    &o.witness,
                    o.origin.as_ref(),
                )
            },
        )
}
fn reason(reasons: &[Reason]) -> Option<&Reason> {
    reasons
        .iter()
        .find(|r| r.certainty != Certainty::Unknown)
        .or_else(|| reasons.first())
}
fn reason_text(reason: &Reason) -> String {
    evidence(
        message(reason.code, reason.detail.as_deref().unwrap_or("")),
        &reason.location,
        reason.origin.as_ref(),
    )
}
fn verdict(proof: Proof) -> &'static str {
    match proof {
        Proof::Proven => "ELIGIBLE",
        Proof::Blocked => "BLOCKED",
        Proof::Unknown => "UNKNOWN",
    }
}

/// Benefit is independent of eligibility; static estimates are not measurements.
pub fn benefit(profitability: &str) -> &'static str {
    match profitability {
        "LIKELY_BENEFICIAL" => "; likely beneficial (static work estimate)",
        "LIKELY_NOT_BENEFICIAL" => "; likely not beneficial (static work estimate)",
        _ => "",
    }
}

fn span_key(location: &Location) -> (&str, usize, usize) {
    (&location.path, location.start, location.end)
}

pub(super) fn report(report: &Report, show_id: bool) -> Vec<String> {
    let mut lines = Vec::new();
    let mut pairs = std::collections::HashSet::new();
    let mut covered = std::collections::HashSet::new();
    if let Some(extended) = &report.extended {
        for candidate in &extended.opportunities {
            covered.extend(candidate.spans.iter().map(span_key));
            if let [first, second] = candidate.spans.as_slice() {
                pairs.insert((span_key(first), span_key(second)));
            }
            let locations = candidate
                .spans
                .iter()
                .map(at)
                .collect::<Vec<_>>()
                .join(", ");
            let id = if show_id {
                format!(" [{}]", candidate.id)
            } else {
                String::new()
            };
            lines.push(single_line(&format!(
                "{locations}: {}{id} — {}{}",
                verdict(candidate.rewrite_safety),
                obligation(&candidate.obligations),
                if candidate.rewrite_safety == Proof::Proven {
                    benefit(candidate.profitability)
                } else {
                    ""
                }
            )));
        }
    }
    // Avoid printing the same two-operation candidate again as a graph group.
    // Index spans once rather than scanning all opportunities for each group.
    let segments = report.segments.iter().chain(
        report
            .extended
            .iter()
            .flat_map(|e| &e.scopes)
            .flat_map(|s| &s.segments),
    );
    for segment in segments {
        match segment {
            Segment::Barrier {
                location, reasons, ..
            } => {
                // The checked candidate already explains this operation, including
                // barriers discharged by its private-region proof.
                if covered.contains(&span_key(location)) {
                    continue;
                }
                let (status, text) = reason(reasons).map_or(
                    (
                        "UNKNOWN",
                        "cannot analyze this boundary; extract independent work into direct calls"
                            .into(),
                    ),
                    |r| {
                        (
                            if r.certainty == Certainty::Unknown {
                                "UNKNOWN"
                            } else {
                                "BLOCKED"
                            },
                            reason_text(r),
                        )
                    },
                );
                lines.push(single_line(&format!("{}: {status} — {text}", at(location))));
            }
            Segment::Region {
                operations, groups, ..
            } => {
                if groups.is_empty() {
                    continue;
                }
                let locations: std::collections::HashMap<_, _> = operations
                    .iter()
                    .map(|o| (o.id.as_str(), &o.location))
                    .collect();
                for group in groups {
                    let spans: Vec<_> = group
                        .operations
                        .iter()
                        .filter_map(|id| locations.get(id.as_str()).copied())
                        .collect();
                    if let [first, second] = spans.as_slice()
                        && pairs.contains(&(span_key(first), span_key(second)))
                    {
                        continue;
                    }
                    let locations = spans.into_iter().map(at).collect::<Vec<_>>().join(", ");
                    let text = reason(&group.reasons).map(reason_text).unwrap_or_else(|| {
                        if group.rewrite_safety == Proof::Proven {
                            "independent work; snapshot inputs and join in source order".into()
                        } else {
                            "overlap safety is unproven; extract independent work into direct calls"
                                .into()
                        }
                    });
                    let id = if show_id {
                        format!(" [{}]", group.id)
                    } else {
                        String::new()
                    };
                    lines.push(single_line(&format!(
                        "{locations}: {}{id} — {text}",
                        verdict(group.rewrite_safety)
                    )));
                }
            }
        }
    }
    if lines.is_empty() {
        lines.push("No parallel candidates.".into());
    }
    if report.coverage.truncated
        || report
            .extended
            .as_ref()
            .is_some_and(|e| e.coverage.truncated)
    {
        lines.push("More results available; use --all.".into());
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_human_actionable_reason_perspectives() {
        let cases = [
            ("data.raw", "split the inputs"),
            ("data.war", "split the inputs"),
            ("data.waw", "split the inputs"),
            ("effect.io", "move I/O"),
            ("effect.panic", "validate inputs"),
            ("progress.unknown", "use bounded work"),
            ("analysis.budget", "smaller helpers"),
            ("memory.alias-unknown", "separate owned inputs"),
            ("ownership.loan", "exclusive borrow conflicts"),
            ("ownership.capture", "pass owned data"),
            ("rewrite.contract", "keep this call sequential"),
            ("sync.lock", "outside the locked section"),
            ("cleanup.defer", "before cleanup begins"),
            ("cleanup.resource", "before cleanup begins"),
            ("cleanup.unwind", "before cleanup begins"),
            ("native.boundary", "keep the native call sequential"),
            ("sync.wait", "keep this boundary sequential"),
            ("task.join", "keep this boundary sequential"),
            ("sync.channel", "keep this boundary sequential"),
            ("sync.atomic", "keep this boundary sequential"),
            ("task.select", "keep this boundary sequential"),
            ("control.branch", "within one branch or iteration"),
            ("control.loop", "within one branch or iteration"),
            ("control.exit", "within one branch or iteration"),
            ("map.signature", "frozen integer input"),
            ("map.capture", "noncapturing mapper"),
            ("external.review", "isolate pure computation"),
            ("dispatch.incomplete", "directly resolved helper"),
            ("effect.unknown", "isolate the call"),
            ("evaluation.order", "evaluate arguments sequentially"),
            ("new.unknown", "extract independent work"),
        ];
        let at = Location {
            path: "猫.wi".into(),
            start: 10,
            end: 20,
            display: None,
        };
        for (code, action) in cases {
            let mut r = Reason::new(code, Certainty::Policy, at.clone());
            r.origin = Some(Location {
                display: Some(Box::new(crate::ai::DisplayPosition { line: 3, column: 5 })),
                ..at.clone()
            });
            let text = reason_text(&r);
            assert!(text.contains(action), "{code}: {text}");
            assert!(
                text.contains("猫.wi:10..20") && text.contains("origin 猫.wi:3:5"),
                "{text}"
            );
            assert!(
                !text.contains(code) && !text.contains("certainty"),
                "{text}"
            );
            let category = super::super::suggest::code(&r);
            assert_eq!(message(category, code), message(code, ""), "{code}");
        }
    }

    #[test]
    fn parallel_human_paths_cannot_inject_rows_or_terminal_controls() {
        assert_eq!(
            single_line("猫.wi\n:1\r\t\u{1b}[31m\u{2028}\u{2029}"),
            "猫.wi\\n:1\\r\\t\\u{1b}[31m\\u{2028}\\u{2029}"
        );
    }
}
