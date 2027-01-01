//! Attach result evidence without changing independent effect/contract policy.
use super::*;
use crate::semantic::verification::{
    self,
    comparison::{BehaviorEquivalence, BehaviorResult},
};

pub(super) fn check(
    options: &Options,
    before: &tree::Tree,
    target: &tree::Tree,
    report: &mut SemanticDiff,
) -> Result<()> {
    if !report.changes.iter().any(|c| c.body_changed) {
        return Ok(());
    }
    if report.status == ReportStatus::Incomplete {
        for change in report.changes.iter_mut().filter(|c| c.body_changed) {
            change.result_change = Some("not checked");
            change.behavior_equivalent = Some(BehaviorEquivalence::Unknown);
            change.behavior = Some(BehaviorResult {
                status: BehaviorEquivalence::Unknown,
                reason: Some(
                    "input or implementation verification incomplete; see report uncertainty"
                        .into(),
                ),
                ..Default::default()
            });
        }
        return Ok(());
    }
    if !report.changes.iter().any(|c| {
        c.body_changed
            && c.contract.as_ref().is_some_and(|contract| {
                contract.base.contains("verified") && contract.target.contains("verified")
            })
    }) {
        apply(options, &BTreeMap::new(), &BTreeMap::new(), report);
        return Ok(());
    }
    let entry = resolve_entry(options, before)?;
    if entry != resolve_entry(options, target)? {
        return Ok(());
    }
    let mut cache = verification::ProofCache::default();
    let a = contracts::capture(before, &entry, &mut cache)?;
    let b = contracts::capture(target, &entry, &mut cache)?;
    let (results, _) = verification::comparison::compare_behavior(
        &a,
        &b,
        &verification::Options {
            artifacts: None,
            ..Default::default()
        },
        &mut cache,
    );
    apply(options, &a.source_symbols, &results, report);
    Ok(())
}

pub(super) fn apply(
    options: &Options,
    source_symbols: &BTreeMap<String, String>,
    results: &BTreeMap<String, BehaviorResult>,
    report: &mut SemanticDiff,
) {
    for change in &mut report.changes {
        if !change.body_changed {
            continue;
        }
        let key = change
            .symbol
            .rsplit_once('#')
            .map_or(change.symbol.as_str(), |(key, _)| key);
        let result = source_symbols
            .get(key)
            .and_then(|name| results.get(name))
            .cloned()
            .unwrap_or_default();
        change.result_change = Some(match result.status {
            BehaviorEquivalence::Proven => "none (proven equivalent)",
            BehaviorEquivalence::Different => "yes",
            _ => "not checked",
        });
        if result.status == BehaviorEquivalence::Different && options.fail_on_result_change {
            *report.summary.policy_violations.get_or_insert(0) += 1;
            report
                .summary
                .human_policy
                .entry("result-change")
                .or_default()
                .push(change.symbol.clone());
        }
        if result.status == BehaviorEquivalence::Proven
            && result.contracts_unchanged
            && change.matching == MatchKind::Exact
            && change.public_api == PublicApiChange::Unchanged
            && change
                .effects
                .as_ref()
                .is_some_and(|e| e.added.is_empty() && e.removed.is_empty())
            && change.contract.as_ref().is_some_and(|c| {
                c.change == ContractChange::Unchanged
                    && c.base_violations.is_empty()
                    && c.target_violations.is_empty()
            })
            && change
                .targets
                .as_ref()
                .is_some_and(|t| t.change == TargetChange::Unchanged)
            && change.cause.is_empty()
        {
            change.impacted_callers.clear();
        }
        change.behavior_equivalent = Some(result.status);
        change.behavior = Some(result);
    }
    report.summary.impacted_callers = Some(impact::count(&report.changes));
}

pub(super) fn apply_comparison(
    options: &Options,
    snapshot: &verification::comparison::Snapshot,
    compared: &verification::comparison::Comparison,
    report: &mut SemanticDiff,
) {
    let results = compared
        .changes
        .iter()
        .map(|c| (c.symbol.clone(), c.behavior.clone()))
        .collect();
    apply(options, &snapshot.source_symbols, &results, report);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn verified_result_incomplete_report_retains_reason_and_exit() {
        let mut report = SemanticDiff::incomplete("solver returned UNKNOWN".into());
        let mut change = SymbolChange::ambiguous("main.wi::function::f#0".into());
        change.body_changed = true;
        change
            .impacted_callers
            .push("main.wi::function::caller#0".into());
        report.changes.push(change);
        let options = Options {
            root: ".".into(),
            entry: None,
            project: false,
            base: String::new(),
            fail_on_growth: false,
            fail_on_contract_removal: false,
            fail_on_result_change: true,
        };
        check(
            &options,
            &tree::Tree::new(),
            &tree::Tree::new(),
            &mut report,
        )
        .unwrap();
        assert_eq!(report.exit_code(), 3);
        let evidence = report.changes[0].behavior.as_ref().unwrap();
        assert_eq!(evidence.status, BehaviorEquivalence::Unknown);
        assert!(
            evidence
                .reason
                .as_ref()
                .unwrap()
                .contains("verification incomplete")
        );
        assert_eq!(report.changes[0].impacted_callers.len(), 1);
        assert_eq!(report.summary.policy_violations(), 0);
    }
}
