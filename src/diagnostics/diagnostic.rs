use super::error_code::ErrorCode;
use super::label::{FixSuggestion, Label};
use super::span::Span;

#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Severity {
    Error,
    Warning,
}

impl Severity {
    pub fn as_str(&self) -> &'static str {
        match self {
            Severity::Error => "error",
            Severity::Warning => "warning",
        }
    }
}

/// Production phase, independent of the general rule identified by a code.
/// Unspecified covers diagnostics outside lexing/parsing; it must not imply a
/// syntax failure merely because a shared code originated in the frontend.
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum DiagnosticPhase {
    #[default]
    Unspecified,
    Lexing,
    Parsing,
}

impl DiagnosticPhase {
    fn is_unspecified(&self) -> bool {
        *self == Self::Unspecified
    }
}

/// Location of the one capture witness, retained across cached diagnostic replay.
/// Diagnostic construction appends labels/notes; only this owner removes its entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
enum CaptureWitness {
    Label(usize),
    Note(usize),
}

/// Stable identity of a semantic root within a diagnostic batch. Source coordinates
/// are remapped with the containing diagnostic during incremental cache replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct DiagnosticCause {
    pub code: ErrorCode,
    pub span: Span,
}

/// `production` is checker-internal routing metadata. It is excluded from
/// `Debug`, `PartialEq` and `Hash` (see the impls below) like it is from
/// serialization, so identical reports compare equal whichever producer or
/// cache replay made them.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Diagnostic {
    #[serde(skip)]
    pub(crate) production: super::checking::Production,
    /// Cached provenance; public views deliberately omit implementation metadata.
    #[serde(default, skip_serializing_if = "DiagnosticPhase::is_unspecified")]
    pub(crate) phase: DiagnosticPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<DiagnosticCause>,
    pub severity: Severity,
    pub code: ErrorCode,
    pub message: String,
    /// The reported property could not be determined, rather than disproven.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub undetermined: bool,
    /// Semantic classification carried from method resolution into AI verification.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) invalid_join: bool,
    /// Proof comparison consumes purity obligations separately from other effects.
    /// This is evidence metadata, not another diagnostic code.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) purity_obligation: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    capture_witness: Option<CaptureWitness>,
    /// Loan start causing this ownership diagnostic. Equal to the primary span
    /// for a failed start; otherwise a causal edge for a later unavailable use.
    /// Kept in caches (including coordinate remapping), never in public output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) task_loan_origin: Option<Span>,
    /// A callee write witness in array-evidence coordinates. Other labels
    /// were produced from the current syntax, including task-loan locations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) array_evidence_witness: Option<Span>,
    pub labels: Vec<Label>,
    pub notes: Vec<String>,
    pub helps: Vec<String>,
    pub fix_suggestions: Vec<FixSuggestion>,
}

/// Every field except `production`, borrowed. Named `Diagnostic` so its
/// derived `Debug` output matches the public type's. Destructuring in
/// `observed` makes a new field a compile error until it is added here.
mod observed {
    use super::*;

    #[derive(Debug, PartialEq, Eq, Hash)]
    pub(super) struct Diagnostic<'a> {
        phase: &'a DiagnosticPhase,
        cause: &'a Option<DiagnosticCause>,
        severity: &'a Severity,
        code: &'a ErrorCode,
        message: &'a String,
        undetermined: &'a bool,
        invalid_join: &'a bool,
        purity_obligation: &'a bool,
        capture_witness: &'a Option<CaptureWitness>,
        task_loan_origin: &'a Option<Span>,
        array_evidence_witness: &'a Option<Span>,
        labels: &'a Vec<Label>,
        notes: &'a Vec<String>,
        helps: &'a Vec<String>,
        fix_suggestions: &'a Vec<FixSuggestion>,
    }

    pub(super) fn observed(diagnostic: &super::Diagnostic) -> Diagnostic<'_> {
        let super::Diagnostic {
            production: _,
            phase,
            cause,
            severity,
            code,
            message,
            undetermined,
            invalid_join,
            purity_obligation,
            capture_witness,
            task_loan_origin,
            array_evidence_witness,
            labels,
            notes,
            helps,
            fix_suggestions,
        } = diagnostic;
        Diagnostic {
            phase,
            cause,
            severity,
            code,
            message,
            undetermined,
            invalid_join,
            purity_obligation,
            capture_witness,
            task_loan_origin,
            array_evidence_witness,
            labels,
            notes,
            helps,
            fix_suggestions,
        }
    }
}

impl PartialEq for Diagnostic {
    fn eq(&self, other: &Self) -> bool {
        observed::observed(self) == observed::observed(other)
    }
}

impl Eq for Diagnostic {}

impl std::hash::Hash for Diagnostic {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        observed::observed(self).hash(state);
    }
}

impl std::fmt::Debug for Diagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        observed::observed(self).fmt(f)
    }
}

impl Diagnostic {
    /// Public diagnostic payload. Direct serialization of `Diagnostic` is for
    /// compiler caches and retains semantic metadata needed during replay.
    /// Borrow an explicit field set so new cache fields cannot leak into output.
    pub fn public_view(&self) -> impl serde::Serialize + '_ {
        #[derive(serde::Serialize)]
        struct PublicDiagnostic<'a> {
            severity: &'a Severity,
            code: &'a ErrorCode,
            message: &'a str,
            #[serde(skip_serializing_if = "std::ops::Not::not")]
            undetermined: bool,
            labels: &'a [Label],
            notes: &'a [String],
            helps: &'a [String],
            fix_suggestions: &'a [FixSuggestion],
        }

        PublicDiagnostic {
            severity: &self.severity,
            code: &self.code,
            message: &self.message,
            undetermined: self.undetermined,
            labels: &self.labels,
            notes: &self.notes,
            helps: &self.helps,
            fix_suggestions: &self.fix_suggestions,
        }
    }

    pub fn new(severity: Severity, code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            production: Default::default(),
            phase: DiagnosticPhase::Unspecified,
            cause: None,
            severity,
            code,
            message: message.into(),
            undetermined: false,
            invalid_join: false,
            purity_obligation: false,
            capture_witness: None,
            task_loan_origin: None,
            array_evidence_witness: None,
            labels: Vec::new(),
            notes: Vec::new(),
            helps: Vec::new(),
            fix_suggestions: Vec::new(),
        }
    }

    pub(crate) fn with_array_evidence_witness(mut self, span: Span) -> Self {
        self.array_evidence_witness = Some(span);
        self
    }

    pub fn with_phase(mut self, phase: DiagnosticPhase) -> Self {
        self.phase = phase;
        self
    }

    /// A failure actually raised while reading tokens or parsing source.
    /// Error codes identify rules and cannot identify the producing phase.
    pub fn is_syntax_error(&self) -> bool {
        self.severity == Severity::Error
            && matches!(
                self.phase,
                DiagnosticPhase::Lexing | DiagnosticPhase::Parsing
            )
    }

    /// Convenience constructor: simple error with a primary label on `span`.
    /// Backward-compatible with all existing call sites.
    pub fn error(message: impl Into<String>, span: Span) -> Self {
        let msg: String = message.into();
        let mut d = Self::new(Severity::Error, ErrorCode::E0001, msg);
        d.labels.push(Label::primary(span, ""));
        d
    }

    /// Called only when resolution proves that this method does not exist.
    pub(crate) fn with_missing_method(mut self, method: &str) -> Self {
        self.invalid_join = matches!(method, "join" | "join_result");
        self
    }

    pub(crate) fn with_purity_obligation(mut self) -> Self {
        self.purity_obligation = true;
        self
    }

    pub(crate) fn has_capture_witness(&self) -> bool {
        self.capture_witness.is_some()
    }

    pub(crate) fn clear_capture_witness(&mut self) {
        match self.capture_witness.take() {
            Some(CaptureWitness::Label(index)) => {
                self.labels.remove(index);
            }
            Some(CaptureWitness::Note(index)) => {
                self.notes.remove(index);
            }
            None => {}
        }
    }

    pub(crate) fn set_capture_witness(&mut self, cause: &Label) {
        self.clear_capture_witness();
        let Some(primary) = self.primary_span() else {
            return;
        };
        self.capture_witness = Some(if cause.span.file_id == primary.file_id {
            let index = self.labels.len();
            self.labels.push(cause.clone());
            CaptureWitness::Label(index)
        } else {
            let index = self.notes.len();
            self.notes.push(cause.message.clone());
            CaptureWitness::Note(index)
        });
    }

    pub fn with_undetermined(mut self, undetermined: bool) -> Self {
        self.undetermined = undetermined;
        self
    }

    pub fn with_label(mut self, label: Label) -> Self {
        self.labels.push(label);
        self
    }

    pub fn with_note(mut self, note: impl Into<String>) -> Self {
        self.notes.push(note.into());
        self
    }

    pub fn with_help(mut self, help: impl Into<String>) -> Self {
        self.helps.push(help.into());
        self
    }

    pub fn with_fix(mut self, fix: FixSuggestion) -> Self {
        self.fix_suggestions.push(fix);
        self
    }

    /// Project names only at the emission boundary; cached diagnostics and
    /// semantic identities retain their exact compiler spelling.
    pub(crate) fn with_source_names(
        &self,
        packages: &std::collections::HashMap<String, String>,
    ) -> Self {
        let mut result = self.clone();
        result.message = source_names(result.message, packages);
        for label in &mut result.labels {
            label.message = source_names(std::mem::take(&mut label.message), packages);
        }
        for text in result.notes.iter_mut().chain(&mut result.helps) {
            *text = source_names(std::mem::take(text), packages);
        }
        for fix in &mut result.fix_suggestions {
            fix.message = source_names(std::mem::take(&mut fix.message), packages);
        }
        result
    }

    /// Returns the primary label's span, if any.
    pub fn primary_span(&self) -> Option<Span> {
        use super::label::LabelKind;
        self.labels
            .iter()
            .find(|l| l.kind == LabelKind::Primary)
            .map(|l| l.span)
    }
}

/// Request-local equivalence of generic diagnostics after display projection.
/// Keep complete payloads in the key: equal locations alone must not hide
/// distinct type-dependent errors, secondary labels, or actionable fixes.
#[derive(Default)]
pub(crate) struct SourceDiagnosticSet(std::collections::HashSet<Diagnostic>);

impl SourceDiagnosticSet {
    pub(crate) fn insert(
        &mut self,
        diagnostic: &Diagnostic,
        packages: &std::collections::HashMap<String, String>,
    ) -> Option<Diagnostic> {
        let source = diagnostic.with_source_names(packages);
        // Diagnostics without a real primary location cannot be attributed to
        // repeated checks of the same source expression.
        if source.primary_span().is_none_or(|span| span.line == 0) {
            return Some(source);
        }
        if !self.0.insert(source.clone()) {
            return None;
        }
        Some(source)
    }
}

/// Remove only canonical declaration namespaces from prose, never from identities
/// or fix replacement text. Scan once so messages with many types stay linear.
pub(crate) fn source_names(
    text: String,
    packages: &std::collections::HashMap<String, String>,
) -> String {
    crate::semantic::ids::project_source_names(&text, packages)
}

#[cfg(test)]
mod source_name_tests {
    use super::*;
    use crate::qualified_name::SyntheticKind;
    use crate::semantic::ids::{register_monomorph_name, register_synthetic_name};

    #[test]
    fn registered_monomorph_names_hide_specializations() {
        let hash = "a".repeat(64);
        register_synthetic_name("$local", "", SyntheticKind::LocalNamespace);
        register_monomorph_name(&format!("id$mono${hash}"), "id", &hash);
        register_monomorph_name(&format!("Box$mono${hash}"), "Box", &hash);
        let text = format!("`$local::boxes::id$mono${hash}` and Box$mono${hash}::get; 日本語");
        assert_eq!(
            source_names(text, &Default::default()),
            "`boxes::id` and Box::get; 日本語"
        );
        for text in ["id$mono$", "id$mono$short", "id$mono$abc"] {
            assert_eq!(source_names(text.into(), &Default::default()), text);
        }
    }

    #[test]
    fn standalone_namespace_is_display_only_and_scans_mixed_names() {
        register_synthetic_name("$local", "", SyntheticKind::LocalNamespace);
        let text = "expected $local::a::Cell, got $local.b.Cell; $localish::Keep; $other";
        assert_eq!(
            source_names(text.into(), &Default::default()),
            "expected a::Cell, got b.Cell; $localish::Keep; $other"
        );
        let d = Diagnostic::error("$local::a::Cell", Span::dummy());
        assert_eq!(d.with_source_names(&Default::default()).message, "a::Cell");
        assert_eq!(d.message, "$local::a::Cell");
    }

    #[test]
    fn copied_default_receiver_shows_its_own_name() {
        register_synthetic_name("$receiver", "", SyntheticKind::ForeignReceiver);
        let text = "the method `me` on a `$receiver::A`; $receiverish::B";
        assert_eq!(
            source_names(text.into(), &Default::default()),
            "the method `me` on a `A`; $receiverish::B"
        );
    }

    #[test]
    fn backend_names_hide_package_hashes() {
        let package = "$pkg0123456789abcdef0123456789abcdef";
        register_synthetic_name(package, "", SyntheticKind::PackageNamespace);
        assert_eq!(
            source_names(
                format!("function `{package}.graph.empty` has invalid lowered IR"),
                &Default::default()
            ),
            "function `graph.empty` has invalid lowered IR"
        );
        assert_eq!(
            source_names(
                format!("{package}.graph.empty"),
                &[(package.into(), "dep::".into())].into()
            ),
            "dep::graph.empty"
        );
    }

    #[test]
    fn dependency_names_remain_distinct_from_root_types() {
        let root = "$pkg0123456789abcdef0123456789abcdef";
        let dep = "$pkgfedcba9876543210fedcba9876543210";
        register_synthetic_name(root, "", SyntheticKind::PackageNamespace);
        register_synthetic_name(dep, "", SyntheticKind::PackageNamespace);
        let packages = [
            (root.into(), String::new()),
            (dep.into(), "ledger::".into()),
        ]
        .into();
        let text = format!("expected {root}::bank::Bank, found {dep}::bank::Bank");
        assert_eq!(
            source_names(text, &packages),
            "expected bank::Bank, found ledger::bank::Bank"
        );
    }

    #[test]
    fn diagnostic_prose_hides_internal_names_without_changing_fixes() {
        register_synthetic_name(
            "$pkg0123456789abcdef0123456789abcdef",
            "",
            SyntheticKind::PackageNamespace,
        );
        let internal = "$pkg0123456789abcdef0123456789abcdef::bank::Bank";
        let message = format!("expected Array<{internal}>, found fn({internal}) -> {internal}");
        let span = Span::new(0, 1, 1, 1);
        let d = Diagnostic::new(Severity::Error, ErrorCode::E2402, &message)
            .with_label(Label::primary(span, &message))
            .with_note(&message)
            .with_help(&message)
            .with_fix(FixSuggestion::new(span, internal, "replacement"))
            .with_source_names(&Default::default());
        for text in [&d.message, &d.labels[0].message, &d.notes[0], &d.helps[0]] {
            assert!(!text.contains("$pkg"));
            assert_eq!(text.matches("bank::Bank").count(), 3);
        }
        assert_eq!(d.fix_suggestions[0].replacement, internal);
        for text in [
            "$pkgshort::Name",
            "$pkg0123456789abcdef0123456789abcdeg::Name",
            "ordinary::Name",
            "日本語",
        ] {
            assert_eq!(source_names(text.into(), &Default::default()), text);
        }
    }

    #[test]
    fn unregistered_valid_looking_names_are_not_reclassified_by_rendering() {
        let symbols = crate::semantic::ids::SymbolInterner::new();
        let _scope = symbols.enter();
        let hash = "b".repeat(64);
        let package = "$pkg11111111111111111111111111111111";
        for text in [
            format!("expected {package}::Cell"),
            format!("no method on User$mono${hash}"),
            format!("{package}.graph.empty"),
        ] {
            assert_eq!(source_names(text.clone(), &Default::default()), text);
        }
    }
}

#[cfg(test)]
mod generic_diagnostic_tests {
    use super::*;
    use crate::semantic::ids::register_monomorph_name;

    fn error() -> Diagnostic {
        Diagnostic::new(Severity::Error, ErrorCode::E0350, "no method on Heap")
            .with_label(Label::primary(Span::new(10, 14, 2, 1), "missing"))
    }

    #[test]
    fn generic_diagnostic_identity_preserves_distinct_payloads() {
        for perspective in 0..16 {
            let first = error();
            let mut second = first.clone();
            match perspective {
                0 => second.labels[0].span.file_id = super::super::FileId(1),
                1 => second.labels[0].span.start += 1,
                2 => second.labels[0].span.end += 1,
                3 => second.code = ErrorCode::E0402,
                4 => second.severity = Severity::Warning,
                5 => second.message.push_str(" different type"),
                6 => second.labels[0].message.push_str(" different label"),
                7 => second
                    .labels
                    .push(Label::secondary(Span::new(30, 40, 3, 1), "definition")),
                8 => second.notes.push("note".into()),
                9 => second.helps.push("help".into()),
                10 => second.fix_suggestions.push(FixSuggestion::new(
                    Span::new(10, 14, 2, 1),
                    "fix",
                    "replace",
                )),
                11 => {
                    second.labels.clear();
                }
                12 => second.labels[0].span = Span::dummy(),
                13 => second.undetermined = true,
                14 => second.purity_obligation = true,
                15 => second.phase = DiagnosticPhase::Parsing,
                _ => unreachable!(),
            }
            let mut seen = SourceDiagnosticSet::default();
            assert!(seen.insert(&first, &Default::default()).is_some());
            assert!(
                seen.insert(&second, &Default::default()).is_some(),
                "perspective {perspective}"
            );
            assert!(seen.insert(&first, &Default::default()).is_none());
        }
    }

    #[test]
    fn generic_diagnostic_projection_covers_all_prose_preserves_replacements() {
        let original = error();
        let mut first = original.clone();
        let hash = format!("{:064x}", 1);
        let name = format!("Heap$mono${hash}");
        register_monomorph_name(&name, "Heap", &hash);
        first.message = name.clone();
        first.labels[0].message = name.clone();
        first.notes.push(name.clone());
        first.helps.push(name.clone());
        first
            .fix_suggestions
            .push(FixSuggestion::new(Span::dummy(), &name, &name));
        let source = first.with_source_names(&Default::default());
        for text in [
            &source.message,
            &source.labels[0].message,
            &source.notes[0],
            &source.helps[0],
            &source.fix_suggestions[0].message,
        ] {
            assert_eq!(text, "Heap");
        }
        assert_eq!(source.fix_suggestions[0].replacement, name);
        assert_eq!(first.message, name);
        let mut seen = SourceDiagnosticSet::default();
        assert!(seen.insert(&first, &Default::default()).is_some());
        let mut other = first.clone();
        other.fix_suggestions[0].replacement.push('x');
        assert!(seen.insert(&other, &Default::default()).is_some());
    }

    #[test]
    fn generic_diagnostic_unlocated_errors_are_not_collapsed() {
        for dummy in [false, true] {
            let mut diagnostic = error();
            if dummy {
                diagnostic.labels[0].span = Span::dummy();
            } else {
                diagnostic.labels.clear();
            }
            let mut seen = SourceDiagnosticSet::default();
            for _ in 0..2 {
                assert!(seen.insert(&diagnostic, &Default::default()).is_some());
            }
        }
    }

    #[test]
    fn generic_diagnostic_scaling_counts() {
        for locations in [1, 16, 64] {
            for instances in [1, 16, 64] {
                let mut seen = SourceDiagnosticSet::default();
                let mut visits = 0;
                let mut emitted = 0;
                for instance in 0..instances {
                    let hash = format!("{instance:064x}");
                    register_monomorph_name(&format!("Heap$mono${hash}"), "Heap", &hash);
                    for location in 0..locations {
                        let mut diagnostic = error();
                        diagnostic.message = format!("no method on Heap$mono${instance:064x}");
                        diagnostic.labels[0].span.start += location;
                        diagnostic.labels[0].span.end += location;
                        visits += 1;
                        emitted +=
                            usize::from(seen.insert(&diagnostic, &Default::default()).is_some());
                    }
                }
                assert_eq!(visits, instances * locations);
                assert_eq!(emitted, locations);
                assert_eq!(seen.0.len(), locations);
                eprintln!(
                    "generic diagnostics: locations={locations} instances={instances} visits={visits} emitted={emitted} retained={}",
                    seen.0.len()
                );
            }
        }
    }
}

#[cfg(test)]
mod undetermined_tests {
    use super::*;

    #[test]
    fn undetermined_round_trip_and_legacy_default() {
        let known = Diagnostic::new(Severity::Error, ErrorCode::E2610, "UNKNOWN is a name");
        assert!(!known.undetermined);
        let legacy = serde_json::to_value(&known).unwrap();
        assert!(legacy.get("undetermined").is_none());
        assert_eq!(serde_json::from_value::<Diagnostic>(legacy).unwrap(), known);
        let unknown = known.clone().with_undetermined(true);
        let encoded = serde_json::to_value(&unknown).unwrap();
        assert_eq!(encoded["undetermined"], true);
        assert_eq!(
            serde_json::from_value::<Diagnostic>(encoded).unwrap(),
            unknown
        );
        assert!(unknown.with_source_names(&Default::default()).undetermined);
        assert!(!unknown.with_undetermined(false).undetermined);
    }
}

#[cfg(test)]
mod structured_reason_tests {
    use super::*;

    #[test]
    fn public_diagnostic_view_excludes_metadata_and_preserves_cache_replay() {
        for invalid_join in [false, true] {
            for witness in [None, Some(false), Some(true)] {
                for undetermined in [false, true] {
                    let span = Span::new(1, 2, 1, 1);
                    let mut d = Diagnostic::new(Severity::Error, ErrorCode::E0201, "rephrased")
                        .with_undetermined(undetermined)
                        .with_label(Label::primary(span, "primary"))
                        .with_note("note")
                        .with_help("help")
                        .with_fix(FixSuggestion::new(span, "replacement", "fix"));
                    d.invalid_join = invalid_join;
                    if let Some(cross_file) = witness {
                        let mut origin = Span::new(3, 4, 2, 1);
                        if cross_file {
                            origin.file_id = crate::diagnostics::FileId(1);
                        }
                        d.set_capture_witness(&Label::secondary(origin, "rephrased origin"));
                    }
                    let stored = serde_json::to_value(&d).unwrap();
                    assert_eq!(stored.get("invalid_join").is_some(), invalid_join);
                    assert_eq!(stored.get("capture_witness").is_some(), witness.is_some());
                    let restored: Diagnostic = serde_json::from_value(stored).unwrap();
                    assert_eq!(restored, d);

                    let mut expected = serde_json::json!({
                        "severity": "Error", "code": "E0201", "message": "rephrased",
                        "labels": d.labels, "notes": d.notes, "helps": d.helps,
                        "fix_suggestions": d.fix_suggestions,
                    });
                    if undetermined {
                        expected["undetermined"] = true.into();
                    }
                    assert_eq!(
                        serde_json::to_value(restored.public_view()).unwrap(),
                        expected
                    );
                    assert_eq!(restored.invalid_join, invalid_join);
                    assert_eq!(restored.has_capture_witness(), witness.is_some());
                }
            }
        }
    }

    #[test]
    fn capture_witness_rephrasing_replay_and_replacement_preserve_unrelated_text() {
        for cross_file in [false, true] {
            let primary = Span::new(1, 2, 1, 1);
            let mut origin = Span::new(10, 11, 2, 1);
            if cross_file {
                origin.file_id = crate::diagnostics::FileId(1);
            }
            let mut d = Diagnostic::new(Severity::Error, ErrorCode::E2402, "boundary")
                .with_label(Label::primary(primary, "primary"))
                .with_label(Label::secondary(primary, "captured variable `lookalike`"))
                .with_note("captured variable `lookalike`");
            let original = d.clone();
            d.set_capture_witness(&Label::secondary(origin, "rephrased origin"));
            d = serde_json::from_value(serde_json::to_value(&d).unwrap()).unwrap();
            d = d.with_source_names(&Default::default());
            assert!(d.has_capture_witness());
            d.set_capture_witness(&Label::secondary(origin, "replacement origin"));
            assert_eq!(
                d.labels.len(),
                original.labels.len() + usize::from(!cross_file)
            );
            assert_eq!(
                d.notes.len(),
                original.notes.len() + usize::from(cross_file)
            );
            d.clear_capture_witness();
            assert_eq!(d, original);
        }
    }

    #[test]
    fn missing_join_classification_survives_rephrasing_and_serialization() {
        for (method, expected) in [
            ("join", true),
            ("join_result", true),
            ("try_join", false),
            ("other", false),
        ] {
            let mut d = Diagnostic::new(Severity::Error, ErrorCode::E0350, "old wording")
                .with_missing_method(method);
            d.message = "completely revised wording".into();
            let restored: Diagnostic =
                serde_json::from_value(serde_json::to_value(&d).unwrap()).unwrap();
            assert_eq!(restored.invalid_join, expected);
            assert_eq!(restored, d);
        }
        assert!(
            !Diagnostic::new(
                Severity::Error,
                ErrorCode::E0201,
                "no method `join` on type `i64`"
            )
            .invalid_join
        );
    }
}
