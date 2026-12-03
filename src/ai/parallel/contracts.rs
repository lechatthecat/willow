//! Restrictions on adding spawn/join, propagated over the existing compiler graph.
use super::*;
use crate::parser::ast::EffectContractKind as Contract;
use crate::semantic::intrinsics::Intrinsic;
use std::collections::{HashMap, HashSet, VecDeque};
use willow_abi::RuntimeEffects as Effects;

const CLEANUP_SLOT: usize = Effects::BIT_COUNT as usize + 2;

#[derive(Default)]
pub(super) struct ScopedRestrictions {
    locked: HashMap<String, Reason>,
    cleanup: HashMap<String, Reason>,
}

pub(super) fn capture(
    snapshot: &Snapshot,
    bodies: &HashMap<String, capture::Body>,
    scoped: ScopedRestrictions,
    work: &mut Work,
) -> HashMap<String, Vec<Reason>> {
    // In addition to the join suspension point, lowering creates task/tuple
    // storage and retains the join's failure guard, even for nonpanicking workers.
    let introduced = crate::semantic::intrinsics::builtin_contract_effects(
        &Intrinsic::TaskJoin.function_id(),
        &HashMap::new(),
    )
    .unwrap_or(Effects::ALL)
    .union(Effects::MAY_ALLOCATE)
    .union(Effects::MAY_PANIC)
    .union(Effects::MAY_CHECKED_PANIC);
    let indices: HashMap<_, _> = snapshot
        .functions
        .iter()
        .enumerate()
        .map(|(i, f)| (f.id.as_str(), i))
        .collect();
    let spawned = crate::ai::semantic::spawn_only_edges(snapshot);
    work.contract_nodes += snapshot.functions.len();
    let mut edges = vec![Vec::new(); snapshot.functions.len()];
    for (caller, function) in snapshot.functions.iter().enumerate() {
        for target in &function.callees {
            work.contract_edges += 1;
            if let Some(&callee) = indices.get(target.as_str()) {
                edges[caller].push(callee);
            }
        }
    }
    let mut seeds = Vec::new();
    for symbol in &snapshot.semantic.symbols {
        let Some(&node) = indices.get(symbol.id.as_str()) else {
            continue;
        };
        let Some(location) = &symbol.location else {
            continue;
        };
        for kind in [
            Contract::Pure,
            Contract::Verified,
            Contract::NoWait,
            Contract::NoBlock,
            Contract::NoSuspend,
            Contract::NoIo,
            Contract::NoPanic,
            Contract::NoAlloc,
        ] {
            if !symbol
                .details
                .effect_contracts
                .iter()
                .any(|name| name == kind.name())
            {
                continue;
            }
            let bits = kind.forbidden().intersection(introduced).bits();
            let pure = matches!(kind, Contract::Pure | Contract::Verified);
            if bits == 0 && !pure {
                continue;
            }
            let mut reason = Reason::new("rewrite.contract", Certainty::Policy, location.clone());
            reason.origin = Some(location.clone());
            reason.detail = Some(format!(
                "spawn_join conflicts with {} on {}",
                kind.name(),
                symbol.name
            ));
            // One multi-source traversal per introduced effect, plus purity.
            for bit in 0..Effects::BIT_COUNT {
                if bits & Effects::from_bit(bit).bits() != 0 {
                    seeds.push((node, bit as usize, reason.clone()));
                }
            }
            if pure {
                seeds.push((node, Effects::BIT_COUNT as usize, reason));
            }
        }
    }
    for (id, body) in bodies {
        if body.inherited_contracts
            && let Some(&node) = indices.get(id.as_str())
        {
            let mut reason = Reason::new(
                "rewrite.contract",
                Certainty::Unknown,
                body.location.clone(),
            );
            reason.origin = Some(body.location.clone());
            reason.detail = Some("Effective inherited callable obligations are not available to this proof; spawn_join legality is unknown.".into());
            seeds.push((node, Effects::BIT_COUNT as usize + 1, reason));
        }
    }
    for (restrictions, slot) in [
        (
            scoped.locked,
            Effects::MAY_SUSPEND.bits().trailing_zeros() as usize,
        ),
        (scoped.cleanup, CLEANUP_SLOT),
    ] {
        for (target, reason) in restrictions {
            if let Some(&node) = indices.get(target.as_str()) {
                seeds.push((node, slot, reason));
            }
        }
    }
    seeds.sort_by(|a, b| {
        (
            &a.2.location.path,
            a.2.location.start,
            a.2.location.end,
            a.0,
            a.1,
        )
            .cmp(&(
                &b.2.location.path,
                b.2.location.start,
                b.2.location.end,
                b.0,
                b.1,
            ))
    });
    let mut facts = vec![vec![None::<Reason>; CLEANUP_SLOT + 1]; edges.len()];
    let mut queue = VecDeque::new();
    for (node, bit, reason) in seeds {
        if let Some(old) = &mut facts[node][bit] {
            old.evidence_truncated = true;
        } else {
            facts[node][bit] = Some(reason);
            queue.push_back((node, bit));
        }
    }
    while let Some((caller, bit)) = queue.pop_front() {
        work.contract_nodes += 1;
        for &callee in &edges[caller] {
            work.contract_edges += 1;
            if (bit == CLEANUP_SLOT
                || (bit < Effects::BIT_COUNT as usize
                    && Effects::from_bit(bit as u32) == Effects::MAY_SUSPEND))
                && spawned.contains(&(caller, callee))
            {
                continue;
            }
            if facts[callee][bit].is_none() {
                let mut reason = facts[caller][bit].as_ref().expect("queued fact").clone();
                // Intermediate caller sites are deliberately bounded to the
                // original declaration and the candidate site; disclose this.
                reason.evidence_truncated = true;
                facts[callee][bit] = Some(reason);
                queue.push_back((callee, bit));
            }
        }
    }
    snapshot
        .functions
        .iter()
        .zip(facts)
        .filter_map(|(f, facts)| {
            let reasons: Vec<_> = facts.into_iter().flatten().collect();
            (!reasons.is_empty()).then(|| (f.id.clone(), reasons))
        })
        .collect()
}

pub(super) fn apply(report: &mut Report, restrictions: Option<&Vec<Reason>>) {
    let Some(restrictions) = restrictions else {
        return;
    };
    let complete = restrictions
        .iter()
        .all(|r| r.certainty != Certainty::Unknown);
    report.coverage.complete &= complete;
    for segment in &mut report.segments {
        if let Segment::Region {
            groups,
            operations,
            complete: region_complete,
            ..
        } = segment
        {
            *region_complete &= complete;
            let locations: HashMap<_, _> = operations
                .iter()
                .map(|o| (o.id.as_str(), &o.location))
                .collect();
            for group in groups {
                let site = locations[group.operations[0].as_str()];
                for restriction in restrictions {
                    let mut reason = restriction.clone();
                    reason.location = site.clone();
                    group.reasons.push(reason);
                }
                if restrictions
                    .iter()
                    .any(|r| r.certainty != Certainty::Unknown)
                {
                    group.rewrite_safety = Proof::Blocked;
                } else if group.rewrite_safety == Proof::Proven {
                    group.rewrite_safety = Proof::Unknown;
                }
                group.complete &= restrictions
                    .iter()
                    .all(|r| r.certainty != Certainty::Unknown);
                group.recommendation = "sequential";
            }
        }
    }
}

/// Join legality depends on the lexical call scope, not merely caller effects.
/// Resolve targets from existing compiler call facts; walk each AST node once.
pub(super) struct ScopeCalls<'a> {
    calls: HashMap<(&'a str, usize, usize), Vec<&'a crate::ai::semantic::EffectCall>>,
    locked: HashMap<String, HashSet<(usize, usize)>>,
    deferred: HashMap<String, HashSet<(usize, usize)>>,
}
impl<'a> ScopeCalls<'a> {
    pub fn new(snapshot: &'a Snapshot) -> Self {
        let mut calls: HashMap<_, Vec<_>> = HashMap::new();
        for call in snapshot.semantic.effect_calls.values().flatten() {
            calls
                .entry((
                    call.location.path.as_str(),
                    call.location.start,
                    call.location.end,
                ))
                .or_default()
                .push(call);
        }
        Self {
            calls,
            locked: HashMap::new(),
            deferred: HashMap::new(),
        }
    }
    pub fn program(&mut self, program: &crate::parser::ast::Program, path: &str, work: &mut Work) {
        use crate::parser::{
            ast::*,
            iter::{AstEvent, AstWalk},
        };
        let locked = self.locked.entry(path.to_owned()).or_default();
        let deferred = self.deferred.entry(path.to_owned()).or_default();
        let mut pending: Vec<_> = crate::ai::capture_body_roots(program, None)
            .into_iter()
            .map(|(_, _, _, root)| root)
            .collect();
        // Static field initializers can contain lambdas with their own locks.
        for item in &program.items {
            if let Item::Class(class) = item {
                pending.extend(
                    class
                        .fields
                        .iter()
                        .filter_map(|f| f.initializer.as_ref())
                        .map(AstEvent::Expr),
                );
            }
        }
        while let Some(root) = pending.pop() {
            let mut locks = Vec::new();
            let mut defer_depth = 0;
            let mut walk = AstWalk::new(root);
            while let Some(event) = walk.next() {
                work.contract_scope_events += 1;
                match event {
                    AstEvent::Stmt(Stmt::Defer(_)) => defer_depth += 1,
                    AstEvent::ExitStmt(Stmt::Defer(_)) => defer_depth -= 1,
                    AstEvent::Stmt(Stmt::Lock(lock)) => locks.push(lock.body.span),
                    AstEvent::ExitStmt(Stmt::Lock(_)) => {
                        locks.pop();
                    }
                    AstEvent::Lambda(lambda) => {
                        pending.push(match &lambda.body {
                            LambdaBody::Block(body) => AstEvent::Block(body),
                            LambdaBody::Expr(expr) => AstEvent::Expr(expr),
                        });
                        walk.skip_children();
                    }
                    AstEvent::Expr(expr) => {
                        let span = expr.span();
                        if self.calls.contains_key(&(path, span.start, span.end)) {
                            // A nested lock's target is evaluated before that
                            // lock is acquired, but under its immediate parent.
                            if locks
                                .iter()
                                .rev()
                                .take(2)
                                .any(|lock| lock.start <= span.start && span.end <= lock.end)
                            {
                                locked.insert((span.start, span.end));
                            }
                            // A deferred body may run during panic propagation.
                            // Recovery/order facts are not exported by this
                            // snapshot, so absence of an active panic is unknown.
                            if defer_depth > 0 {
                                deferred.insert((span.start, span.end));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    pub fn finish(self, work: &mut Work) -> ScopedRestrictions {
        let mut restrictions = ScopedRestrictions::default();
        // Instantiations can share source spans. Joining each recorded call
        // once avoids multiplying call facts by copies of the same AST body.
        for ((path, start, end), calls) in self.calls {
            let locked = self
                .locked
                .get(path)
                .is_some_and(|spans| spans.contains(&(start, end)));
            let deferred = self
                .deferred
                .get(path)
                .is_some_and(|spans| spans.contains(&(start, end)));
            if !locked && !deferred {
                continue;
            }
            for call in calls {
                work.contract_edges += 1;
                // Child tasks do not inherit the parent's lock or unwind state.
                if call.task_site.is_some() {
                    continue;
                }
                for (active, target, code, certainty, detail) in [
                    (
                        locked,
                        &mut restrictions.locked,
                        "rewrite.contract",
                        Certainty::Policy,
                        "spawn_join introduces a wait into a helper called while holding a Willow lock",
                    ),
                    (
                        deferred,
                        &mut restrictions.cleanup,
                        "cleanup.unwind",
                        Certainty::Unknown,
                        "spawn_join introduces a wait into deferred cleanup; suspension safety during panic unwinding or recovery is not established",
                    ),
                ] {
                    if !active {
                        continue;
                    }
                    let mut reason = Reason::new(code, certainty, call.location.clone());
                    reason.origin = Some(call.location.clone());
                    reason.detail = Some(detail.into());
                    target
                        .entry(call.target.clone())
                        .and_modify(|old| {
                            let truncated = old.origin != reason.origin || old.evidence_truncated;
                            if (
                                &reason.location.path,
                                reason.location.start,
                                reason.location.end,
                            ) < (&old.location.path, old.location.start, old.location.end)
                            {
                                *old = reason.clone();
                            }
                            old.evidence_truncated = truncated;
                        })
                        .or_insert(reason);
                }
            }
        }
        restrictions
    }
}
