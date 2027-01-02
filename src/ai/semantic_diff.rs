//! Git revision semantic verification, independent of legacy edit JSON.
use super::*;
use crate::semantic::param_effects::{Certainty as JudgedCertainty, Judged};
#[path = "semantic_diff_contracts.rs"]
pub mod contracts;
#[path = "semantic_diff_tree.rs"]
mod tree;
pub use tree::resolve_base;
#[path = "semantic_diff_behavior.rs"]
mod behavior;
#[path = "semantic_diff_impact.rs"]
mod impact;
#[path = "semantic_diff_locations.rs"]
mod locations;
#[path = "semantic_diff_matching.rs"]
mod matching;
#[path = "semantic_diff_state.rs"]
mod state;
#[path = "semantic_diff_text.rs"]
mod text;

#[derive(Debug)]
pub struct Options {
    pub root: std::path::PathBuf,
    /// None selects the default independently from each captured manifest.
    pub entry: Option<std::path::PathBuf>,
    pub project: bool,
    pub base: String,
    pub fail_on_growth: bool,
    pub fail_on_contract_removal: bool,
    pub fail_on_result_change: bool,
}
macro_rules! wire_enum {
    ($name:ident { $($variant:ident => $wire:literal),+ $(,)? }) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
        pub enum $name {
            $(#[serde(rename = $wire)] $variant),+
        }
        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(match self { $(Self::$variant => $wire),+ })
            }
        }
    };
}
wire_enum!(ReportStatus { Complete => "complete", Incomplete => "incomplete" });
wire_enum!(MatchKind {
    Ambiguous => "ambiguous", Renamed => "renamed", Added => "added",
    Removed => "removed", SignatureChanged => "signature-changed", Exact => "exact",
});
wire_enum!(ContractChange {
    Unchanged => "unchanged", Added => "added", Removed => "removed",
    Equivalent => "equivalent", Strengthened => "strengthened", Weakened => "weakened",
    Changed => "changed",
});
wire_enum!(PublicApiChange {
    Unknown => "unknown", Unchanged => "unchanged", Removed => "removed",
    Added => "added", Renamed => "renamed", SignatureChanged => "signature-changed",
});
wire_enum!(TargetChange { Changed => "changed", Unchanged => "unchanged" });
wire_enum!(Side { Base => "base", Target => "target" });

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CauseCertainty {
    MissingSource,
    ConservativeBound,
    CompilerProven,
    /// The judged summary keeps the bit only through an unresolved world.
    Unknown,
    Other(String),
}
impl CauseCertainty {
    fn as_str(&self) -> &str {
        match self {
            Self::MissingSource => "missing-source",
            Self::ConservativeBound => "conservative-bound",
            Self::CompilerProven => "compiler-proven",
            Self::Unknown => "unknown",
            Self::Other(value) => value,
        }
    }
}
impl From<&str> for CauseCertainty {
    fn from(value: &str) -> Self {
        match value {
            "missing-source" => Self::MissingSource,
            "conservative-bound" => Self::ConservativeBound,
            "compiler-proven" => Self::CompilerProven,
            "unknown" => Self::Unknown,
            _ => Self::Other(value.to_owned()),
        }
    }
}
impl Serialize for CauseCertainty {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}
impl std::fmt::Display for CauseCertainty {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RevisionDescription {
    pub digest: String,
    pub revision: String,
}
#[derive(Debug, Clone, Serialize)]
pub struct Sides<T> {
    pub base: T,
    pub target: T,
}
#[derive(Debug, Clone, Serialize)]
pub struct EffectDifference {
    pub added: Vec<String>,
    pub base: Vec<String>,
    pub removed: Vec<String>,
    pub target: Vec<String>,
}
#[derive(Debug, Clone, Serialize)]
pub struct ContractDifference {
    pub base: BTreeSet<String>,
    pub base_violations: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interaction_bounds: Option<Sides<Option<crate::parser::ast::InteractionRow>>>,
    pub change: ContractChange,
    pub target: BTreeSet<String>,
    pub target_violations: Vec<String>,
}
#[derive(Debug, Clone, Serialize)]
pub struct TargetDifference {
    pub base: Option<Vec<String>>,
    pub change: TargetChange,
    pub target: Option<Vec<String>>,
}
impl TargetDifference {
    fn new(base: Option<Vec<String>>, target: Option<Vec<String>>, changed: bool) -> Self {
        Self {
            base,
            target,
            change: if changed {
                TargetChange::Changed
            } else {
                TargetChange::Unchanged
            },
        }
    }
}
#[derive(Debug, Clone, Serialize)]
pub struct Cause {
    pub certainty: CauseCertainty,
    pub chain: Vec<String>,
    pub effect: Vec<String>,
    pub location: Option<super::super::Location>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub side: Option<Side>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
struct CauseLeaf {
    certainty: CauseCertainty,
    location: Option<super::super::Location>,
}
#[derive(Debug, Clone, Serialize)]
pub struct SymbolChange {
    /// Token-level source body edit, not evidence of changed results.
    pub body_changed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_change: Option<&'static str>,
    pub behavior: Option<crate::semantic::verification::comparison::BehaviorResult>,
    pub behavior_equivalent: Option<crate::semantic::verification::comparison::BehaviorEquivalence>,
    pub cause: Vec<Cause>,
    pub contract: Option<ContractDifference>,
    pub effects: Option<EffectDifference>,
    pub impacted_callers: Vec<String>,
    /// A direct self-call exists on either side; self appears once in callers.
    pub recursive: bool,
    /// Compiler forwarding evidence, not an independent source body.
    pub forwarding: bool,
    #[serde(rename = "match")]
    pub matching: MatchKind,
    pub public_api: PublicApiChange,
    /// Ambiguous records omit this field; matched records retain explicit null.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub renamed_to: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<Sides<Option<DeclarationSignature>>>,
    pub symbol: String,
    pub targets: Option<TargetDifference>,
}
impl SymbolChange {
    fn ambiguous(stem: String) -> Self {
        Self {
            body_changed: false,
            result_change: None,
            behavior: None,
            behavior_equivalent: None,
            symbol: stem,
            matching: MatchKind::Ambiguous,
            effects: None,
            cause: vec![],
            impacted_callers: vec![],
            recursive: false,
            forwarding: false,

            contract: None,
            public_api: PublicApiChange::Unknown,
            targets: None,
            renamed_to: None,
            signature: None,
        }
    }
    fn human_body(&self, text: &mut String) {
        if self.body_changed {
            text.push_str(&format!(
                "  body changed\n  Result change: {}\n",
                self.result_change.unwrap_or("not checked")
            ));
            if let Some(result) = &self.behavior {
                if let Some(reason) = &result.reason {
                    text.push_str(&format!("    Reason: {reason}\n"));
                }
                if let Some(model) = &result.counterexample {
                    text.push_str(&format!(
                        "    Inputs: {:?}\n    counterexample: {model}\n",
                        result.input_symbols
                    ));
                }
            }
            if self
                .effects
                .as_ref()
                .is_some_and(|e| e.added.is_empty() && e.removed.is_empty())
            {
                text.push_str("  Effects: unchanged\n");
            }
        }
    }
}

type AssumptionEvidence = BTreeMap<String, BTreeMap<String, super::super::assumptions::Assumption>>;

#[derive(Debug, Default, Clone, Serialize)]
pub struct ReportSummary {
    /// Presentation evidence recorded where each existing policy is decided.
    #[serde(skip)]
    human_policy: BTreeMap<&'static str, Vec<String>>,
    /// Source declaration context also disambiguates unchanged names.
    #[serde(skip)]
    human_names: std::sync::Arc<Vec<String>>,
    #[serde(skip)]
    human_graph: std::sync::Arc<text::SourceGraph>,
    /// Source expressions not represented by callable body fingerprints.
    pub unchecked: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assumptions: Option<Sides<AssumptionEvidence>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contract_violations: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostics: Option<Sides<Vec<DiagnosticFact>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effect_growth: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub impacted_callers: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub no_panic: Option<Sides<BTreeMap<String, crate::semantic::type_checker::PanicEvidence>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy_violations: Option<usize>,
    pub uncertainty: Vec<String>,
    /// Sorted positions classified from diagnostic facts before rendering.
    /// Uncertainty is append-only until the contract policy consumes this list.
    #[serde(skip)]
    contract_diagnostic_positions: Vec<usize>,
}
pub trait SummaryCounts {
    fn contract_violations(&self) -> usize;
    fn policy_violations(&self) -> usize;
}
impl SummaryCounts for ReportSummary {
    fn contract_violations(&self) -> usize {
        self.contract_violations.unwrap_or(0)
    }
    fn policy_violations(&self) -> usize {
        self.policy_violations.unwrap_or(0)
    }
}

// Legacy JSON objects used lexical key order. Sort only while serializing the
// wire result; the analysis and human renderer retain concrete records.
fn serialize_wire<S: serde::Serializer, T: Serialize>(
    value: &T,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serde_json::to_value(value)
        .map_err(serde::ser::Error::custom)?
        .serialize(serializer)
}
#[derive(Debug, Serialize)]
#[serde(bound(serialize = "C: Serialize, S: Serialize"))]
pub struct SemanticDiff<C = SymbolChange, S = ReportSummary> {
    #[serde(skip)]
    display_names: DisplayNames,
    #[serde(skip)]
    human_locations: locations::HumanLocations,
    pub schema: &'static str,
    pub status: ReportStatus,
    pub base: Option<RevisionDescription>,
    pub target: Option<RevisionDescription>,
    #[serde(serialize_with = "serialize_wire")]
    pub changes: Vec<C>,
    #[serde(serialize_with = "serialize_wire")]
    pub summary: S,
}
impl<C, S: SummaryCounts> SemanticDiff<C, S> {
    pub fn exit_code(&self) -> i32 {
        if self.status == ReportStatus::Incomplete {
            3
        } else if self.summary.contract_violations() != 0 || self.summary.policy_violations() != 0 {
            1
        } else {
            0
        }
    }
}
impl SemanticDiff {
    pub fn incomplete(reason: String) -> Self {
        Self {
            display_names: Default::default(),
            human_locations: Default::default(),
            schema: "willow.semantic-diff.v3",
            status: ReportStatus::Incomplete,
            base: None,
            target: None,
            changes: vec![],
            summary: ReportSummary {
                uncertainty: vec![reason],
                ..Default::default()
            },
        }
    }
    fn human_evidence(&self, text: &mut String) {
        if let Some(base) = &self.base {
            text.push_str(&format!("Base digest: {}\n", base.digest));
        }
        if let Some(target) = &self.target {
            text.push_str(&format!("Target digest: {}\n", target.digest));
        }
        if let Some(evidence) = &self.summary.no_panic {
            for (side, evidence) in [
                (Side::Base, &evidence.base),
                (Side::Target, &evidence.target),
            ] {
                for (name, proof) in evidence {
                    if proof.status == crate::semantic::type_checker::PanicStatus::Proven {
                        text.push_str(&format!(
                            "no_panic {side} {}: {}\n",
                            matching::human_name(name, &self.display_names),
                            proof.basis.as_str()
                        ));
                    }
                }
            }
        }
        if let Some(functions) = &self.summary.assumptions {
            for (side, functions) in [
                (Side::Base, &functions.base),
                (Side::Target, &functions.target),
            ] {
                for (function, contracts) in functions {
                    for (contract, evidence) in contracts {
                        text.push_str(&format!(
                            "{contract} {side} {}: assumption at {}\n",
                            matching::human_name(function, &self.display_names),
                            self.human_locations.format(
                                Some(side),
                                evidence.location.as_ref().and_then(|location| {
                                    Some((location.path.as_deref()?, location.start, location.end))
                                }),
                            ),
                        ));
                    }
                }
            }
        }
    }

    pub fn human(&self, explain: bool) -> String {
        if !explain {
            return text::render(self);
        }
        fn list<'a>(
            items: impl IntoIterator<Item = &'a String>,
            display_names: &DisplayNames,
        ) -> String {
            let text = items
                .into_iter()
                .map(|item| matching::human_name(item, display_names))
                .collect::<Vec<_>>()
                .join(", ");
            if text.is_empty() { "none".into() } else { text }
        }
        let mut text = format!("Semantic verification: {}\n", self.status);
        for scope in &self.summary.unchecked {
            text.push_str(&format!("Not checked: {scope}\n"));
        }
        self.human_evidence(&mut text);
        for change in &self.changes {
            text.push_str(&format!(
                "{}{}: {}\n",
                matching::human_name(&change.symbol, &self.display_names),
                if change.forwarding {
                    " (forwarding summary)"
                } else {
                    ""
                },
                change.matching
            ));
            change.human_body(&mut text);
            if let Some(Some(target)) = &change.renamed_to {
                text.push_str(&format!(
                    "  Renamed to: {}\n",
                    matching::human_name(target, &self.display_names)
                ));
            }

            text.push_str(&format!(
                "  Effects added: {}; removed: {}\n",
                list(
                    change.effects.iter().flat_map(|effects| &effects.added),
                    &self.display_names
                ),
                list(
                    change.effects.iter().flat_map(|effects| &effects.removed),
                    &self.display_names
                ),
            ));

            let contract_change = change
                .contract
                .as_ref()
                .map_or_else(|| "unknown".into(), |contract| contract.change.to_string());
            text.push_str(&format!(
                "  Contract {contract_change}: {} -> {}\n",
                list(
                    change.contract.iter().flat_map(|contract| &contract.base),
                    &self.display_names
                ),
                list(
                    change.contract.iter().flat_map(|contract| &contract.target),
                    &self.display_names
                ),
            ));

            text.push_str(&format!(
                "  Contract violations: base {}; target {}\n",
                list(
                    change
                        .contract
                        .iter()
                        .flat_map(|contract| &contract.base_violations),
                    &self.display_names,
                ),
                list(
                    change
                        .contract
                        .iter()
                        .flat_map(|contract| &contract.target_violations),
                    &self.display_names,
                ),
            ));

            if change.public_api != PublicApiChange::Unchanged {
                text.push_str(&format!("  Public API: {}\n", change.public_api));
            }
            if let Some(targets) = &change.targets
                && targets.change == TargetChange::Changed
            {
                text.push_str(&format!(
                    "  Call targets: {} -> {}\n",
                    list(targets.base.iter().flatten(), &self.display_names),
                    list(targets.target.iter().flatten(), &self.display_names),
                ));
            }

            for cause in &change.cause {
                let chain = cause
                    .chain
                    .iter()
                    .map(|name| matching::human_name(name, &self.display_names))
                    .collect::<Vec<_>>()
                    .join(" -> ");
                let side = cause
                    .side
                    .map_or_else(|| "?".into(), |side| side.to_string());
                text.push_str(&format!(
                    "  cause: {side} {} via {chain} ({})\n",
                    list(&cause.effect, &self.display_names),
                    cause.certainty
                ));
                if let Some(location) = &cause.location {
                    text.push_str(&format!(
                        "    {}\n",
                        self.human_locations.format(
                            cause.side,
                            Some((&location.path, location.start, location.end)),
                        )
                    ));
                }
            }
            let callers: Vec<_> = change
                .impacted_callers
                .iter()
                .map(|name| {
                    let mut display = matching::human_name(name, &self.display_names);
                    if change.recursive && name == &change.symbol {
                        display.push_str(" (recursive)");
                    }
                    display
                })
                .collect();
            text.push_str(&format!(
                "  Impacted callers: {}\n",
                if callers.is_empty() {
                    "none".into()
                } else {
                    callers.join(", ")
                }
            ));
        }
        text.push_str(&format!(
            "Contract violations: {}; policy violations: {}\n",
            self.summary.contract_violations(),
            self.summary.policy_violations(),
        ));
        for reason in &self.summary.uncertainty {
            text.push_str(&format!(
                "Incomplete: {}\n",
                matching::human_name(reason, &self.display_names)
            ));
        }
        text
    }
}
type DisplayNames = (im::OrdMap<String, String>, im::OrdMap<String, String>);

#[derive(Clone, Debug, PartialEq, Eq)]
struct NameKind {
    symbol: SymbolKind,
    synthetic: crate::qualified_name::SyntheticKind,
}
impl From<SymbolKind> for NameKind {
    fn from(symbol: SymbolKind) -> Self {
        Self {
            symbol,
            synthetic: crate::qualified_name::SyntheticKind::Source,
        }
    }
}
#[derive(Clone)]
pub(crate) struct Capture {
    baseline: Baseline,
    io_direct: im::OrdMap<String, BTreeSet<super::super::io_effects::IoOperation>>,
    interactions: im::OrdMap<String, super::super::effect_states::InteractionFacts>,
    interaction_declarations: im::OrdMap<String, crate::parser::ast::InteractionRow>,
    io_categories: im::OrdMap<String, u16>,
    io_facts: im::OrdMap<String, BTreeSet<String>>,
    io_index: Option<Node>,
    io_edge_visits: usize,
    shapes: im::OrdMap<String, String>,
    kinds: im::OrdMap<String, NameKind>,
    display_names: im::OrdMap<String, String>,
    lambda_owners: im::OrdMap<String, im::OrdSet<String>>,
    retained: state::ReportState,
    fact_updates: usize,
    witness_updates: usize,
    witness_edges: usize,
    witness_queue: usize,
    graph_edges: usize,
    coordinate_updates: usize,
    contracts: im::OrdMap<String, BTreeSet<String>>,
    causes: CausePaths,
    ambiguous: im::OrdSet<String>,
    contract_index: Option<Node>,
    panic_evidence: im::OrdMap<String, crate::semantic::type_checker::PanicEvidence>,
    assumption_evidence: AssumptionEvidence,
    violations: im::OrdSet<String>,
}
#[derive(Clone, Default)]
struct CausePaths {
    next: im::OrdMap<(String, u16), String>,
    leaves: im::OrdMap<(String, u16), CauseLeaf>,
    unknown: im::OrdSet<String>,
    locations: im::OrdMap<(String, usize, String, u16), usize>,
    /// The compiler's judged summary per stable key: it decides the certainty
    /// of every bit it covers, as `check` and `willow effects` report it.
    judged: im::OrdMap<String, Judged>,
}
impl CausePaths {
    fn render(&self, key: &str, bit: u16) -> Cause {
        let mut chain = vec![key.to_owned()];
        let mut cursor = key;
        while let Some(target) = self.next.get(&(cursor.to_owned(), bit)) {
            chain.push(target.clone());
            cursor = target;
        }
        let address = (cursor.to_owned(), bit);
        let leaf = self.leaves.get(&address);
        let judged = self
            .judged
            .get(key)
            .and_then(|judged| judged.certainty(bit));
        Cause {
            effect: effect_names(bit),
            chain,
            location: leaf.and_then(|leaf| leaf.location.clone()),
            certainty: judged.map_or_else(
                || self.leaf_certainty(key, leaf),
                |certainty| match certainty {
                    JudgedCertainty::Proven => CauseCertainty::CompilerProven,
                    JudgedCertainty::Bound => CauseCertainty::ConservativeBound,
                    JudgedCertainty::Unknown => CauseCertainty::Unknown,
                },
            ),
            side: None,
        }
    }
    fn leaf_certainty(&self, key: &str, leaf: Option<&CauseLeaf>) -> CauseCertainty {
        {
            leaf.map_or_else(
                || {
                    if self.unknown.contains(key) {
                        CauseCertainty::MissingSource
                    } else {
                        CauseCertainty::ConservativeBound
                    }
                },
                |leaf| leaf.certainty.clone(),
            )
        }
    }
}
/// The effect bits one function contributes to verify-edit, and the bits its
/// judged summary decides. Cold capture and retained updates both read this,
/// so the comparison sees the same summary `check` and `willow effects` do.
pub(super) fn summary_bits(
    semantic: &super::super::semantic::SemanticFacts,
    f: &Function,
) -> (u16, u16) {
    let waiting = RuntimeEffects::MAY_BLOCK
        .union(RuntimeEffects::MAY_SUSPEND)
        .bits();
    let mut bits = semantic
        .compiler_effects
        .get(&f.id)
        .map_or(f.runtime_effects, |checked| {
            (f.runtime_effects & !waiting) | (checked & waiting)
        });
    if semantic
        .panic_evidence
        .get(&f.id)
        .is_some_and(|e| e.status == crate::semantic::type_checker::PanicStatus::Proven)
    {
        bits &= !RuntimeEffects::MAY_PANIC
            .union(RuntimeEffects::MAY_CHECKED_PANIC)
            .bits();
    }
    match semantic.descriptive_judged(&f.id) {
        Some(judged) => ((bits & !Judged::BITS) | judged.may(), Judged::BITS),
        None => (bits, 0),
    }
}
/// A function's effect state: a bit its judged summary decides is never an
/// unknown bound, whatever the monomorphic graph reached.
pub(super) fn effect_state(may: u16, decided: u16, unknown: bool) -> EffectState {
    EffectState {
        may,
        unknown: if unknown {
            RuntimeEffects::ALL.bits() & !may & !decided
        } else {
            0
        },
    }
}
fn effect_names(bits: u16) -> Vec<String> {
    (0..RuntimeEffects::BIT_COUNT)
        .filter_map(|i| {
            let bit = RuntimeEffects::from_bit(i);
            (bits & bit.bits() != 0).then(|| {
                [
                    "may-allocate",
                    "may-block",
                    "may-suspend",
                    "may-preempt",
                    "no-preempt-region",
                    "may-panic",
                    "may-io",
                    "may-checked-panic",
                    "may-io:console",
                    "may-io:fs-read",
                    "may-io:fs-write",
                    "may-io:net",
                    "may-io:process",
                    "may-io:other",
                ][i as usize]
                    .to_owned()
            })
        })
        .collect()
}
fn lost_effect_contracts(report: &SemanticDiff) -> usize {
    lost_effect_contract_symbols(report).count()
}

fn lost_effect_contract_symbols(report: &SemanticDiff) -> impl Iterator<Item = &String> {
    report
        .changes
        .iter()
        .filter(|change| {
            change.contract.as_ref().is_some_and(|contract| {
                contract_guarantees(&contract.base) & !contract_guarantees(&contract.target) != 0
                    || named_guarantees(&contract.base)
                        .difference(&named_guarantees(&contract.target))
                        .next()
                        .is_some()
                    || contract.interaction_bounds.as_ref().is_some_and(|bounds| {
                        bound_grows(bounds.base.as_ref(), bounds.target.as_ref())
                    })
            })
        })
        .map(|change| &change.symbol)
}

fn named_guarantees(contracts: &BTreeSet<String>) -> BTreeSet<&str> {
    contracts
        .iter()
        .filter(|name| {
            name.starts_with("no_") && contract_guarantees(&BTreeSet::from([(*name).clone()])) == 0
        })
        .map(String::as_str)
        .collect()
}
fn bound_grows(
    base: Option<&crate::parser::ast::InteractionRow>,
    target: Option<&crate::parser::ast::InteractionRow>,
) -> bool {
    base.is_some_and(|base| target.is_none_or(|target| !target.is_subset(base)))
}

// Relative guarantees are not runtime masks: callback effects remain observable.
fn contract_guarantees(contracts: &BTreeSet<String>) -> u16 {
    let bits = contract_bits(contracts);
    bits | if bits & RuntimeEffects::MAY_IO.bits() != 0
        || contracts.contains("no_io_except_callbacks")
    {
        1 << 14
    } else {
        0
    }
}

fn contract_bits(contracts: &BTreeSet<String>) -> u16 {
    crate::parser::ast::EffectContractKind::normalize_forbidden(contracts.iter().fold(
        0,
        |bits, c| {
            bits | match c.as_str() {
                "no_wait" => RuntimeEffects::MAY_BLOCK
                    .union(RuntimeEffects::MAY_SUSPEND)
                    .bits(),
                "no_block" => RuntimeEffects::MAY_BLOCK.bits(),
                "no_suspend" => RuntimeEffects::MAY_SUSPEND.bits(),
                "no_io" => RuntimeEffects::MAY_IO
                    .union(RuntimeEffects::IO_CATEGORIES)
                    .bits(),
                "no_fs_write" => RuntimeEffects::IO_FS_WRITE.bits(),
                "no_fs_read" => RuntimeEffects::IO_FS_READ.bits(),
                "no_console" => RuntimeEffects::IO_CONSOLE.bits(),
                "no_net" => RuntimeEffects::IO_NET.bits(),
                "no_process" => RuntimeEffects::IO_PROCESS.bits(),
                "no_other_io" => RuntimeEffects::IO_OTHER.bits(),

                "no_panic" => RuntimeEffects::MAY_PANIC
                    .union(RuntimeEffects::MAY_CHECKED_PANIC)
                    .bits(),
                "no_alloc" => RuntimeEffects::MAY_ALLOCATE.bits(),
                _ => 0,
            }
        },
    ))
}
impl Capture {
    fn from_snapshot(snapshot: &Snapshot, diagnostics: Vec<DiagnosticFact>) -> Result<Self> {
        let (mut baseline, names) = Baseline::from_snapshot_with_names(snapshot, diagnostics)?;
        let super::SnapshotNames {
            type_names,
            ids,
            ambiguous,
            contracts,
        } = names;
        // Keep the kind chosen by the stable-key producer alongside each key.
        // Function-only records use the producer's function namespace even when
        // their internal identity describes a lambda or dispatch summary.
        let mut kinds = im::OrdMap::new();
        for symbol in &snapshot.semantic.symbols {
            if matches!(
                symbol.kind,
                SymbolKind::Function
                    | SymbolKind::Method
                    | SymbolKind::Constructor
                    | SymbolKind::Class
                    | SymbolKind::Interface
                    | SymbolKind::Enum
                    | SymbolKind::Variant
                    | SymbolKind::Field
                    | SymbolKind::StaticField
                    | SymbolKind::Const
            ) && let Some(key) = ids.get(&symbol.id)
            {
                kinds.insert(key.clone(), NameKind::from(symbol.kind.clone()));
            }
        }
        let mut display_names = im::OrdMap::new();
        for function in &snapshot.functions {
            let key = &ids[&function.id];
            kinds
                .entry(key.clone())
                .or_insert_with(|| NameKind::from(SymbolKind::Function))
                .synthetic = function.synthetic_kind;
            if let Some(display) = matching::display_name(key, function) {
                display_names.insert(key.clone(), display);
            }
        }
        // Compiler waiting summaries apply async transmission masks. Legacy
        // graph aggregation is intentionally unchanged; use those summaries
        // here so merely creating a Task does not introduce a wait.
        // Candidate sets sharing a stable key keep the union of their effects,
        // as the baseline and the retained update do, whatever their order.
        let mut shared_sets: HashMap<&str, (u16, bool, u16)> = HashMap::new();
        for f in &snapshot.functions {
            if let Some(fact) = baseline.facts.get_mut(&ids[&f.id]).map(Arc::make_mut) {
                let (mut bits, mut decided) = summary_bits(&snapshot.semantic, f);
                let mut unknown = f.unknown;
                if state::is_candidate_set(f) {
                    let union = shared_sets
                        .entry(&ids[&f.id])
                        .or_insert((0, false, Judged::BITS));
                    union.0 |= bits;
                    union.1 |= f.unknown;
                    union.2 &= decided;
                    (bits, unknown, decided) = *union;
                }
                let effects = Some(effect_state(bits, decided, unknown));
                if fact.effects != effects {
                    fact.effects = effects;
                    baseline.refresh_effect_fact_index(&ids[&f.id])?;
                }
            }
        }
        let panic_evidence: im::OrdMap<_, _> = snapshot
            .semantic
            .panic_evidence
            .iter()
            .filter_map(|(id, e)| ids.get(id).map(|key| (key.clone(), e.clone())))
            .collect();
        let assumptions = super::super::assumptions::Analysis::new(snapshot);
        let assumption_evidence = snapshot
            .functions
            .iter()
            .enumerate()
            .filter_map(|(i, f)| {
                let output = assumptions.typed_output(i);
                let contracts = contracts.get(&ids[&f.id])?;
                let mut evidence = BTreeMap::new();
                for (contract, assumption) in [
                    ("no_block", output.no_block),
                    ("no_io", output.no_io),
                    ("no_wait", output.no_wait),
                ] {
                    if contracts.contains(contract)
                        && let Some(assumption) = assumption
                    {
                        let mut assumption = assumption.clone();
                        if let Some(path) = assumption
                            .location
                            .as_mut()
                            .and_then(|location| location.path.as_mut())
                        {
                            *path = relative(path, &snapshot.workspace);
                        }
                        if let Some(function) = ids.get(&assumption.function) {
                            assumption.function = function.clone();
                        }
                        evidence.insert(contract.to_owned(), assumption);
                    }
                }
                (!evidence.is_empty()).then(|| (ids[&f.id].clone(), evidence))
            })
            .collect();
        let mut causes = CausePaths::default();
        let mut retained = state::ReportState::new(snapshot, ids, type_names);
        retained.replace_leaves(snapshot, &mut causes);
        let affected = retained.functions.keys().cloned().collect();
        let (witness_updates, witness_edges, witness_queue) =
            retained.repair_causes(&affected, &mut causes);
        // Reuse the baseline fact index; only contracts need an extra index.
        // Empty contracts are the default, so unrelated declarations cost no
        // additional index storage or hashing here.
        let mut entries = Vec::new();
        let mut violations = im::OrdSet::new();
        for (key, contract) in &contracts {
            let bits = baseline
                .facts
                .get(key)
                .and_then(|f| f.effects.as_ref())
                .map_or(0, |e| e.may | e.unknown);
            if bits & contract_bits(contract) != 0 {
                violations.insert(key.clone());
            }
            entries.push((
                hash(key),
                key.clone(),
                hash_serialized(&(contract, panic_evidence.get(key)))?,
            ));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let contract_index = Node::build(&entries);
        let mut shapes = im::OrdMap::new();
        let mut lambda_owners = im::OrdMap::new();
        matching::update_shapes(&mut shapes, &mut lambda_owners, snapshot, &retained.ids)?;
        let mut capture = Self {
            interaction_declarations: snapshot
                .semantic
                .interactions
                .iter()
                .filter_map(|(id, facts)| {
                    Some((retained.ids.get(id)?.clone(), facts.declared.clone()?))
                })
                .chain(snapshot.semantic.symbols.iter().filter_map(|symbol| {
                    Some((
                        retained.ids.get(&symbol.id)?.clone(),
                        symbol.details.interaction_bound.clone()?,
                    ))
                }))
                .collect(),
            interactions: snapshot
                .semantic
                .interactions
                .iter()
                .map(|(id, facts)| (id.clone(), facts.clone()))
                .collect(),
            io_direct: snapshot
                .semantic
                .io_operations
                .iter()
                .map(|(id, ops)| (id.clone(), ops.clone()))
                .collect(),
            io_categories: Default::default(),
            io_facts: Default::default(),
            io_index: None,
            io_edge_visits: 0,
            shapes,
            kinds,
            display_names,
            lambda_owners,
            fact_updates: snapshot.functions.len(),
            witness_updates,
            witness_edges,
            witness_queue,
            graph_edges: 0,
            coordinate_updates: 0,
            retained,
            contract_index,
            panic_evidence,
            assumption_evidence,
            violations,
            baseline,
            contracts,
            causes,
            ambiguous,
        };
        capture.repair_io(&affected)?;
        Ok(capture)
    }
}
fn resolve_entry(options: &Options, inputs: &tree::Tree) -> Result<std::path::PathBuf> {
    let entry = if let Some(entry) = &options.entry {
        entry.clone()
    } else if let Some(bytes) = inputs.get("project.toml") {
        let manifest: crate::project::ProjectManifest =
            toml::from_str(std::str::from_utf8(bytes)?)?;
        manifest.validate()?;
        manifest
            .project
            .entry
            .unwrap_or_else(|| "src/main.wi".into())
            .into()
    } else {
        "main.wi".into()
    };
    ensure!(
        !entry.as_os_str().is_empty()
            && entry
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_))),
        "entry must be workspace-relative"
    );
    Ok(entry)
}
fn analyze(
    options: &Options,
    scratch: &tree::Scratch,
    revision: &mut crate::compiler_db::revision::AnalysisRevision,
    entry: &Path,
) -> Result<Capture> {
    let entry = scratch.0.join(entry);
    // Both the resolved entry and discovery belong to this captured tree.
    // --project can explicitly require project discovery.
    let project = options.project || scratch.0.join("project.toml").is_file();
    let mut compiler_options = crate::CompilerOptions::debug();
    compiler_options.offline = project;
    compiler_options.locked = project && scratch.0.join("project.lock").is_file();
    let run = |revision: &mut crate::compiler_db::revision::AnalysisRevision,
               diagnostics: &mut Diagnostics| {
        let session = crate::CompilerSession::new(
            entry.to_str().context("non UTF-8 entry")?,
            "",
            &compiler_options,
            project.then(|| scratch.0.clone()),
        );
        revision.analyze_verification_delta(session, diagnostics)
    };
    let mut diagnostics = Diagnostics::default();
    let result = match run(revision, &mut diagnostics) {
        Ok(crate::ai::SnapshotOutcome::Retry(retry)) => {
            match retry {
                // Duplicate identities cannot safely key reusable compiler facts.
                crate::ai::SnapshotRetry::ColdCompilation => *revision = Default::default(),
                crate::ai::SnapshotRetry::FullCapture => {
                    revision.snapshot_state = Default::default()
                }
            }
            diagnostics = Diagnostics::default();
            run(revision, &mut diagnostics)
        }
        result => result,
    };
    let mut update = result
        .and_then(|outcome| match outcome {
            crate::ai::SnapshotOutcome::Done(update) => Ok(update),
            crate::ai::SnapshotOutcome::Retry(retry) => anyhow::bail!("{retry}"),
        })
        .map_err(|error| {
            let messages = diagnostics
                .facts
                .iter()
                .map(|d| format!("{}: {}", d.code, d.message))
                .collect::<Vec<_>>()
                .join("; ");
            anyhow::anyhow!("{error:#}: {messages}")
        })?;
    let capture_result = (|| -> Result<Capture> {
        let snapshot = match &mut update {
            crate::ai::VerificationSnapshotUpdate::Full(snapshot) => snapshot,
            crate::ai::VerificationSnapshotUpdate::Delta { patch, .. } => patch,
        };
        for path in snapshot.sources.keys() {
            ensure!(
                Path::new(path).starts_with(&scratch.0)
                    || super::super::bundled_source(path).is_some(),
                "dependency outside captured inputs"
            );
        }
        // Standalone analysis uses the entry's parent for compiler resolution.
        // Evidence, including baseline identities and diagnostics, uses --root.
        snapshot.workspace = scratch
            .0
            .to_str()
            .context("non UTF-8 captured root")?
            .to_owned();
        let capture = match &update {
            crate::ai::VerificationSnapshotUpdate::Full(snapshot) => {
                Capture::from_snapshot(snapshot, diagnostics.facts)?
            }
            crate::ai::VerificationSnapshotUpdate::Delta {
                patch,
                removed_functions,
                removed_symbols,
                relocations,
            } => revision
                .verification_capture
                .as_ref()
                .context("retained report baseline")?
                .update(
                    patch,
                    removed_functions,
                    removed_symbols,
                    relocations,
                    diagnostics.facts,
                )?,
        };
        Ok(capture)
    })();
    let capture = match capture_result {
        Ok(capture) => capture,
        Err(error) => {
            revision.snapshot_state = crate::ai::VerificationSnapshotState::default();
            revision.verification_capture = None;
            return Err(error);
        }
    };
    revision.incremental_stats["report_io_edges_visited"] = json!(capture.io_edge_visits);
    revision.incremental_stats["report_facts_rebuilt"] = json!(capture.fact_updates);
    revision.incremental_stats["report_witness_owners_visited"] = json!(capture.witness_updates);
    revision.incremental_stats["report_witness_edges_visited"] = json!(capture.witness_edges);
    revision.incremental_stats["report_witness_queue_operations"] = json!(capture.witness_queue);
    revision.incremental_stats["report_dependency_edges_visited"] = json!(capture.graph_edges);
    revision.incremental_stats["report_coordinate_leaves_visited"] =
        json!(capture.coordinate_updates);
    revision.verification_capture = Some(capture.clone());
    Ok(capture)
}
fn comparison_keys(before: &Capture, after: &Capture, work: &mut Work) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    Node::difference(
        before.baseline.index.as_ref(),
        after.baseline.index.as_ref(),
        &mut keys,
        work,
    );
    Node::difference(
        before.contract_index.as_ref(),
        after.contract_index.as_ref(),
        &mut keys,
        work,
    );
    Node::difference(
        before.io_index.as_ref(),
        after.io_index.as_ref(),
        &mut keys,
        work,
    );
    // Existing violations remain evidence even when their summaries are equal.
    keys.extend(
        before
            .violations
            .iter()
            .chain(after.violations.iter())
            .cloned(),
    );
    work.compared_symbols = keys.len();
    keys
}
fn compare(before: &Capture, after: &Capture, fail_on_growth: bool) -> Result<SemanticDiff> {
    let keys = comparison_keys(before, after, &mut Work::default());
    compare_keys(before, after, fail_on_growth, keys)
}
fn symbol_pairs<'a>(
    old: &Baseline,
    new: &Baseline,
    keys: &'a BTreeSet<String>,
    renames: &'a BTreeMap<String, String>,
) -> Vec<(Option<&'a String>, Option<&'a String>)> {
    let renamed_targets: BTreeSet<_> = renames.values().collect();
    // Source and target identities are separate namespaces: a displaced lambda
    // may consume a key which is also the source of another correspondence.
    let mut comparisons = Vec::new();
    for key in keys {
        if old.facts.contains_key(key) {
            let target = renames.get(key).or_else(|| {
                (!matching::is_lambda(key) && new.facts.contains_key(key)).then_some(key)
            });
            comparisons.push((Some(key), target));
        }
        if new.facts.contains_key(key)
            && !renamed_targets.contains(key)
            && (matching::is_lambda(key) || !old.facts.contains_key(key))
        {
            comparisons.push((None, Some(key)));
        }
    }
    comparisons
}

fn contract_difference(
    base: &BTreeSet<String>,
    target: &BTreeSet<String>,
    base_violations: u16,
    target_violations: u16,
) -> ContractDifference {
    let change = if base == target {
        ContractChange::Unchanged
    } else if base.is_empty() {
        ContractChange::Added
    } else if target.is_empty() {
        ContractChange::Removed
    } else {
        let base_bits = contract_guarantees(base);
        let target_bits = contract_guarantees(target);
        let base_names = named_guarantees(base);
        let target_names = named_guarantees(target);
        if base_bits == target_bits && base_names == target_names {
            ContractChange::Equivalent
        } else if base_bits & !target_bits == 0 && base_names.is_subset(&target_names) {
            ContractChange::Strengthened
        } else if target_bits & !base_bits == 0 && target_names.is_subset(&base_names) {
            ContractChange::Weakened
        } else {
            ContractChange::Changed
        }
    };
    ContractDifference {
        interaction_bounds: None,
        change,
        base: base.clone(),
        target: target.clone(),
        base_violations: effect_names(base_violations),
        target_violations: effect_names(target_violations),
    }
}

#[derive(Clone, Copy)]
struct ComparisonSide<'a> {
    capture: &'a Capture,
    key: &'a str,
    bits: u16,
    side: Side,
}

impl<'a> ComparisonSide<'a> {
    fn base(capture: &'a Capture, key: &'a str, bits: u16) -> Self {
        Self {
            capture,
            key,
            bits,
            side: Side::Base,
        }
    }
    fn target(capture: &'a Capture, key: &'a str, bits: u16) -> Self {
        Self {
            capture,
            key,
            bits,
            side: Side::Target,
        }
    }
}

fn comparison_causes(
    sides: [ComparisonSide<'_>; 2],
    emitted_hops: &mut usize,
) -> Result<Vec<Cause>> {
    let mut causes = Vec::new();
    for i in 0..RuntimeEffects::BIT_COUNT {
        let bit = RuntimeEffects::from_bit(i).bits();
        for ComparisonSide {
            capture,
            key,
            bits,
            side,
        } in sides
        {
            if bits & bit != 0 {
                let mut cause = capture.causes.render(key, bit);
                *emitted_hops += cause.chain.len();
                ensure!(
                    *emitted_hops <= 1_000_000,
                    "witness evidence exceeds output limit"
                );
                cause.side = Some(side);
                causes.push(cause);
            }
        }
    }
    Ok(causes)
}

fn append_diagnostic_uncertainty(
    uncertainty: &mut Vec<String>,
    old: &Baseline,
    new: &Baseline,
) -> Vec<usize> {
    let mut contract_diagnostic_positions = Vec::new();
    for (side, baseline) in [("base", old), ("target", new)] {
        for diagnostic in &baseline.diagnostics {
            if diagnostic.severity == "error"
                && !(diagnostic.code == "E2610"
                    && !diagnostic.purity_obligation
                    && !diagnostic.undetermined)
            {
                if diagnostic.code == "E2630"
                    || (diagnostic.purity_obligation && !diagnostic.undetermined)
                {
                    contract_diagnostic_positions.push(uncertainty.len());
                }
                uncertainty.push(format!(
                    "{side}: {}: {}",
                    diagnostic.code, diagnostic.message
                ));
            }
        }
    }
    contract_diagnostic_positions
}

impl ReportSummary {
    fn contract_uncertainty(&self) -> Vec<String> {
        let mut resolved = self.contract_diagnostic_positions.iter().peekable();
        self.uncertainty
            .iter()
            .enumerate()
            .filter(|(index, _)| {
                if resolved.peek() == Some(&index) {
                    resolved.next();
                    false
                } else {
                    true
                }
            })
            .map(|(_, reason)| reason.clone())
            .collect()
    }
}

impl EffectDifference {
    fn with_runtime(self, base: u16, target: u16) -> Self {
        // Category names also occur in direct-operation evidence. Emit the
        // shared fact once, preserving runtime-first display order.
        let merge = |bits, additional: Vec<String>| {
            let mut seen = std::collections::HashSet::new();
            effect_names(bits)
                .into_iter()
                .chain(additional)
                .filter(|name| seen.insert(name.clone()))
                .collect()
        };
        Self {
            added: merge(target & !base, self.added),
            removed: merge(base & !target, self.removed),
            base: merge(base, self.base),
            target: merge(target, self.target),
        }
    }
}

fn io_difference(
    before: &Capture,
    after: &Capture,
    base_key: Option<&String>,
    new_key: Option<&String>,
    renames: &BTreeMap<String, String>,
) -> EffectDifference {
    let empty = BTreeSet::new();
    let io_a: BTreeSet<_> = base_key
        .and_then(|key| before.io_facts.get(key))
        .into_iter()
        .flatten()
        .map(|value| {
            if let Some(callee) = value.strip_prefix("io-callee:") {
                format!(
                    "io-callee:{}",
                    renames.get(callee).map_or(callee, String::as_str)
                )
            } else {
                value.clone()
            }
        })
        .collect();
    let io_b = new_key
        .and_then(|key| after.io_facts.get(key))
        .unwrap_or(&empty);
    let io_added: Vec<_> = io_b.difference(&io_a).cloned().collect();
    let io_removed: Vec<_> = io_a.difference(io_b).cloned().collect();
    EffectDifference {
        added: io_added,
        removed: io_removed,
        base: io_a.into_iter().collect(),
        target: io_b.iter().cloned().collect(),
    }
}

fn compare_interaction_contracts(
    mut contract: ContractDifference,
    bound_a: Option<&crate::parser::ast::InteractionRow>,
    bound_b: Option<&crate::parser::ast::InteractionRow>,
    bound_growth: bool,
) -> ContractDifference {
    if bound_a.is_some() || bound_b.is_some() {
        contract.interaction_bounds = Some(Sides {
            base: bound_a.cloned(),
            target: bound_b.cloned(),
        });
        if bound_a != bound_b {
            let weakened = bound_growth
                || matches!(
                    contract.change,
                    ContractChange::Removed | ContractChange::Weakened | ContractChange::Changed
                );
            let strengthened = bound_grows(bound_b, bound_a)
                || matches!(
                    contract.change,
                    ContractChange::Added | ContractChange::Strengthened | ContractChange::Changed
                );
            contract.change = match (weakened, strengthened) {
                (true, false) => ContractChange::Weakened,
                (false, true) => ContractChange::Strengthened,
                (true, true) => ContractChange::Changed,
                _ => ContractChange::Equivalent,
            };
        }
    }
    contract
}

fn comparison_uncertainty(before: &Capture, after: &Capture) -> (Vec<SymbolChange>, Vec<String>) {
    let mut changes = Vec::new();
    let mut uncertainty = Vec::new();
    for stem in before.ambiguous.clone().union(after.ambiguous.clone()) {
        uncertainty.push(format!("ambiguous symbol: {stem}"));
        changes.push(SymbolChange::ambiguous(stem));
    }
    for key in before
        .causes
        .unknown
        .clone()
        .union(after.causes.unknown.clone())
    {
        uncertainty.push(format!("missing-source: {key}"));
    }
    (changes, uncertainty)
}

fn compare_keys(
    before: &Capture,
    after: &Capture,
    fail_on_growth: bool,
    keys: BTreeSet<String>,
) -> Result<SemanticDiff> {
    let old = &before.baseline;
    let new = &after.baseline;
    let legacy = old.compare(new)?;
    let (renames, keys) = matching::pairs(before, after, &keys)?;
    let empty = BTreeSet::new();
    let (mut changes, mut uncertainty) = comparison_uncertainty(before, after);
    let mut old_panic = BTreeMap::new();
    let mut new_panic = BTreeMap::new();
    let mut growth = 0;
    let mut growth_symbols = Vec::new();
    let mut emitted_hops = 0usize;
    let comparisons = symbol_pairs(old, new, &keys, &renames);
    for (base_key, new_key) in comparisons {
        let key = base_key.or(new_key).expect("comparison identity");
        let target_key = new_key.unwrap_or(key);
        let a = base_key.and_then(|key| old.facts.get(key));
        let renamed = target_key != key && a.is_some_and(|f| f.signature.is_some());
        let b = new_key.and_then(|key| new.facts.get(key));
        let ca = base_key
            .and_then(|key| before.contracts.get(key))
            .unwrap_or(&empty);
        let cb = new_key
            .and_then(|key| after.contracts.get(key))
            .unwrap_or(&empty);
        let ae = a
            .and_then(|f| f.effects.as_ref())
            .map_or(0, |e| e.may | e.unknown);
        let be = b
            .and_then(|f| f.effects.as_ref())
            .map_or(0, |e| e.may | e.unknown);
        let added = be & !ae;
        let removed = ae & !be;
        let av = ae & contract_bits(ca);
        let bv = be & contract_bits(cb);
        let signature_a = a.and_then(|f| f.signature.as_ref());
        let signature_b = b.and_then(|f| f.signature.as_ref());
        let effects_changed =
            a.and_then(|f| f.effects.as_ref()) != b.and_then(|f| f.effects.as_ref());
        let io = io_difference(before, after, base_key, new_key, &renames);
        let bound_a = base_key.and_then(|key| before.interaction_declarations.get(key));
        let bound_b = new_key.and_then(|key| after.interaction_declarations.get(key));
        let bound_growth = bound_grows(bound_a, bound_b);
        let summary_changed = !io.added.is_empty()
            || !io.removed.is_empty()
            || signature_a != signature_b
            || effects_changed
            || bound_a != bound_b
            || ca != cb
            || av != 0
            || bv != 0;
        let raw_targets_changed = a.map(|f| &f.callees) != b.map(|f| &f.callees);
        let body_changed = a.map(|f| &f.body) != b.map(|f| &f.body)
            && a.into_iter().chain(b).any(|f| !f.body.is_empty());
        // Body-only edits still carry proof evidence. Visiting an identical
        // owner during matching or a full comparison must not add evidence.
        if base_key != new_key
            || summary_changed
            || raw_targets_changed
            || body_changed
            || base_key.and_then(|key| before.panic_evidence.get(key))
                != new_key.and_then(|key| after.panic_evidence.get(key))
        {
            old_panic.extend(base_key.and_then(|key| before.panic_evidence.get_key_value(key)));
            new_panic.extend(new_key.and_then(|key| after.panic_evidence.get_key_value(key)));
        }
        let stem = key.rsplit_once('#').map_or(key.as_str(), |(stem, _)| stem);
        if before.ambiguous.contains(stem) || after.ambiguous.contains(stem) {
            continue;
        }
        growth += usize::from(added != 0 || !io.added.is_empty() || bound_growth);
        if fail_on_growth && (added != 0 || !io.added.is_empty() || bound_growth) {
            growth_symbols.push(key.clone());
        }
        let targets_b = b.map(|f| &f.callees);
        let targets_changed = if renames.is_empty() {
            raw_targets_changed
        } else {
            a.map(|f| matching::targets(&f.callees, &renames)).as_ref() != targets_b
        };
        if !summary_changed && !targets_changed && !renamed && !body_changed {
            continue;
        }
        let matching = if renamed {
            MatchKind::Renamed
        } else if a.is_none() {
            MatchKind::Added
        } else if b.is_none() {
            MatchKind::Removed
        } else if signature_a != signature_b {
            MatchKind::SignatureChanged
        } else {
            MatchKind::Exact
        };
        let contract = compare_interaction_contracts(
            contract_difference(ca, cb, av, bv),
            bound_a,
            bound_b,
            bound_growth,
        );
        let causes = comparison_causes(
            [
                ComparisonSide::base(before, key, removed | av),
                ComparisonSide::target(after, target_key, added | bv),
            ],
            &mut emitted_hops,
        )?;
        let public_api = match (public_signature(signature_a), public_signature(signature_b)) {
            (true, false) => PublicApiChange::Removed,
            (false, true) => PublicApiChange::Added,
            (true, true) if renamed => PublicApiChange::Renamed,
            (true, true) if signature_a != signature_b => PublicApiChange::SignatureChanged,
            _ => PublicApiChange::Unchanged,
        };
        changes.push(SymbolChange {
            body_changed,
            result_change: body_changed.then_some("not checked"),
            behavior: None,
            behavior_equivalent: None,
            symbol: key.clone(),
            matching,
            renamed_to: Some(
                (base_key.is_some() && new_key.is_some() && target_key != key)
                    .then(|| target_key.clone()),
            ),
            signature: Some(Sides {
                base: signature_a.cloned(),
                target: signature_b.cloned(),
            }),
            effects: Some(io.with_runtime(ae, be)),
            cause: causes,
            impacted_callers: vec![],
            recursive: false,
            forwarding: false,

            contract: Some(contract),
            public_api,
            targets: Some(TargetDifference::new(
                a.map(|f| f.callees.clone()),
                targets_b.cloned(),
                targets_changed,
            )),
        });
    }
    impact::assign(&mut changes, before, after)?;
    let impacted_count = impact::count(&changes);
    let violations = old
        .diagnostics
        .iter()
        .chain(&new.diagnostics)
        .filter(|d| d.code == "E2610" && !d.purity_obligation && !d.undetermined)
        .count();
    let contract_diagnostic_positions = append_diagnostic_uncertainty(&mut uncertainty, old, new);
    let status = if legacy.complete && uncertainty.is_empty() {
        ReportStatus::Complete
    } else {
        ReportStatus::Incomplete
    };
    Ok(SemanticDiff {
        display_names: (before.display_names.clone(), after.display_names.clone()),
        human_locations: Default::default(),
        schema: "willow.semantic-diff.v3",
        status,
        base: None,
        target: None,
        changes,
        summary: ReportSummary {
            human_policy: [("effect-growth", growth_symbols)].into(),
            human_names: text::source_names(old, new),
            human_graph: std::sync::Arc::new(text::SourceGraph::capture(before, after)),
            unchecked: vec!["static field initializer expressions".into()],
            contract_violations: Some(violations),
            policy_violations: Some(if fail_on_growth { growth } else { 0 }),
            effect_growth: Some(growth),
            impacted_callers: Some(impacted_count),
            uncertainty,
            contract_diagnostic_positions,
            no_panic: Some(Sides {
                base: old_panic
                    .into_iter()
                    .map(|(key, proof)| (key.clone(), proof.clone()))
                    .collect(),
                target: new_panic
                    .into_iter()
                    .map(|(key, proof)| (key.clone(), proof.clone()))
                    .collect(),
            }),
            assumptions: Some(Sides {
                base: before.assumption_evidence.clone(),
                target: after.assumption_evidence.clone(),
            }),
            diagnostics: Some(Sides {
                base: old.diagnostics.clone(),
                target: new.diagnostics.clone(),
            }),
        },
    })
}
pub fn verify(options: &Options) -> Result<SemanticDiff> {
    Ok(verify_effects(options, None)?.0)
}
#[derive(Clone, Copy)]
pub enum Format {
    Json,
    Text,
    Explain,
}
impl Format {
    fn render(self, report: &SemanticDiff) -> Result<String> {
        Ok(match self {
            Self::Json => format!("{}\n", serde_json::to_string(report)?),
            _ => report.human(matches!(self, Self::Explain)),
        })
    }
}
pub fn verify_rendered(
    options: &Options,
    policy: Option<&contracts::Policy>,
    format: Format,
) -> Result<(String, i32)> {
    if let Some(policy) = policy {
        return contracts::rendered(options, policy, format);
    }
    let (report, output) = verify_effects(options, Some(format))?;
    Ok((output.expect("rendered effects"), report.exit_code()))
}
fn verify_effects(
    options: &Options,
    format: Option<Format>,
) -> Result<(SemanticDiff, Option<String>)> {
    let request = crate::semantic::verification::service::Scope::begin();
    let root = std::fs::canonicalize(&options.root)?;
    let object = tree::resolve_base(&root, &options.base)?;
    let before = tree::base(&root, &object)?;
    let target = tree::target(&root)?;
    let mut report = verify_effects_in(options, &before, &target)?;
    behavior::check(options, &before, &target, &mut report)?;
    let mut output = format.map(|f| f.render(&report)).transpose()?;
    if !request.scope.receipt().current()
        || std::fs::canonicalize(&options.root)? != root
        || tree::target(&root)? != target
    {
        report =
            SemanticDiff::incomplete("verification inputs changed before report release".into());
        output = format.map(|f| f.render(&report)).transpose()?;
    }
    Ok((report, output))
}
fn verify_effects_in(
    options: &Options,
    before: &tree::Tree,
    target: &tree::Tree,
) -> Result<SemanticDiff> {
    let before_digest = hash_serialized(before)?;
    let target_digest = hash_serialized(target)?;
    let scratch = tree::Scratch::new()?;
    scratch.write(&BTreeMap::new(), before)?;
    let mut revision = crate::compiler_db::revision::AnalysisRevision::default();
    let incomplete = |error: anyhow::Error, before: Option<&Capture>, after: Option<&Capture>| {
        let mut report = SemanticDiff::incomplete(
            format!("{error:#}").replace(&scratch.0.to_string_lossy().to_string(), "."),
        );
        let old = before.map_or(&[][..], |c| c.baseline.diagnostics.as_slice());
        let new = after.map_or(&[][..], |c| c.baseline.diagnostics.as_slice());
        report.summary.diagnostics = Some(Sides {
            base: old.to_vec(),
            target: new.to_vec(),
        });
        report.summary.contract_violations = Some(
            old.iter()
                .chain(new)
                .filter(|d| d.code == "E2610" && !d.purity_obligation && !d.undetermined)
                .count(),
        );
        report
    };
    let base_analysis = resolve_entry(options, before).and_then(|entry| {
        analyze(options, &scratch, &mut revision, &entry).map(|capture| (entry, capture))
    });
    let mut report = match base_analysis {
        Err(error) => incomplete(error, None, None),
        Ok((base_entry, a)) => match resolve_entry(options, target) {
            Err(error) => incomplete(error, Some(&a), None),
            Ok(target_entry)
                if before.contains_key("project.toml") != target.contains_key("project.toml")
                    || base_entry != target_entry =>
            {
                incomplete(
                    anyhow::anyhow!("project analysis scope changed between captured trees"),
                    Some(&a),
                    None,
                )
            }
            Ok(target_entry) => match scratch
                .write(before, target)
                .and_then(|()| analyze(options, &scratch, &mut revision, &target_entry))
            {
                Err(error) => incomplete(error, Some(&a), None),
                Ok(b) => compare(&a, &b, options.fail_on_growth)
                    .unwrap_or_else(|error| incomplete(error, Some(&a), Some(&b))),
            },
        },
    };
    report.base = Some(RevisionDescription {
        revision: options.base.clone(),
        digest: before_digest,
    });
    report.target = Some(RevisionDescription {
        revision: "working-tree".into(),
        digest: target_digest.clone(),
    });
    if options.fail_on_contract_removal {
        let lost: Vec<_> = lost_effect_contract_symbols(&report).cloned().collect();
        report.summary.policy_violations = Some(report.summary.policy_violations() + lost.len());
        report.summary.human_policy.insert("contract-removal", lost);
    }
    report.human_locations = locations::HumanLocations::new(&report, before, target);

    Ok(report)
}
#[cfg(test)]
fn check_target(report: &mut SemanticDiff, root: &Path, digest: &str) -> Result<()> {
    if hash_serialized(&tree::target(root)?)? != digest {
        report.status = ReportStatus::Incomplete;
        report
            .summary
            .uncertainty
            .push("snapshot changed during verification".into());
    }
    Ok(())
}

#[cfg(test)]
#[path = "semantic_diff_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "semantic_diff_projection_tests.rs"]
mod projection_tests;
