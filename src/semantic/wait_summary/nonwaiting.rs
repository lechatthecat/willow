//! Argument-independent absence proofs over a completed waiting program.
//!
//! Propagate every unsupported or waiting operation to its callers. The
//! remaining controls are safe for every argument, including pure call cycles.
//! This does not change the argument evaluator's conservative recursion rule.

use super::{Control, FunctionId, HashMap, HashSet, Scalar, Summary, Term, TermId};

pub(crate) struct Certificate {
    ranges: HashMap<FunctionId, (usize, usize)>,
    unsafe_nodes: Vec<bool>,
    edges: usize,
    propagated: usize,
    term_visits: usize,
}

impl Certificate {
    pub(crate) fn new(
        summaries: &HashMap<FunctionId, Summary>,
        opaque: &HashSet<FunctionId>,
    ) -> Self {
        let mut count = 0;
        let ranges: HashMap<_, _> = summaries
            .iter()
            .map(|(&owner, summary)| {
                let start = count;
                count += summary.controls.len();
                (owner, (start, summary.controls.len()))
            })
            .collect();
        let mut proof = Self {
            ranges,
            unsafe_nodes: vec![false; count],
            edges: 0,
            propagated: 0,
            term_visits: 0,
        };
        let mut readers = vec![Vec::new(); count];
        let mut pending = Vec::new();
        for (&owner, summary) in summaries {
            let start = proof.ranges[&owner].0;
            let constants = constant_targets(summary);
            proof.term_visits += constants.len();
            for (node, control) in summary.controls.iter().enumerate() {
                let index = start + node;
                let mut unsafe_node =
                    opaque.contains(&owner) || summary.entry >= summary.controls.len();
                let mut edge = |target: Option<usize>| {
                    if let Some(target) = target {
                        readers[target].push(index);
                        proof.edges += 1;
                    } else {
                        unsafe_node = true;
                    }
                };
                let local = |node| (node < summary.controls.len()).then(|| start + node);
                let callee = |owner| {
                    let target = summaries.get(&owner)?;
                    let &(base, count) = proof.ranges.get(&owner)?;
                    (target.entry < count).then(|| base + target.entry)
                };
                match control {
                    Control::Safe => {}
                    Control::Wait => unsafe_node = true,
                    Control::Return(term) => unsafe_node |= !valid_term(summary, *term),
                    Control::Sequence(nodes) => {
                        for &node in nodes {
                            edge(local(node));
                        }
                    }
                    Control::Branch { condition, yes, no } => {
                        edge(local(*yes));
                        edge(local(*no));
                        unsafe_node |= !valid_term(summary, *condition);
                    }
                    Control::Call { target, arguments } => {
                        if let Some(targets) = constants.get(target.0).copied().flatten() {
                            for target in targets {
                                edge(callee(target.owner));
                            }
                        } else {
                            unsafe_node = true;
                        }
                        unsafe_node |= arguments.iter().any(|&term| !valid_term(summary, term));
                    }
                    Control::Dispatch { targets, arguments } => {
                        for &target in targets {
                            edge(callee(target));
                        }
                        unsafe_node |= targets.is_empty()
                            || arguments.iter().any(|&term| !valid_term(summary, term));
                    }
                }
                if unsafe_node {
                    proof.unsafe_nodes[index] = true;
                    pending.push(index);
                }
            }
        }
        while let Some(target) = pending.pop() {
            proof.propagated += 1;
            for &reader in &readers[target] {
                if !proof.unsafe_nodes[reader] {
                    proof.unsafe_nodes[reader] = true;
                    pending.push(reader);
                }
            }
        }
        proof
    }

    fn index(&self, owner: FunctionId, node: usize) -> Option<usize> {
        let &(start, count) = self.ranges.get(&owner)?;
        (node < count).then(|| start + node)
    }

    pub(crate) fn proves_safe(&self, owner: FunctionId, node: usize) -> bool {
        self.index(owner, node)
            .is_some_and(|index| !self.unsafe_nodes[index])
    }

    pub(crate) fn statistics(&self) -> (usize, usize, usize, usize) {
        (
            self.unsafe_nodes.len(),
            self.edges,
            self.propagated,
            self.term_visits,
        )
    }
}

fn valid_term(summary: &Summary, term: TermId) -> bool {
    term.0 < summary.terms.nodes.len()
}

fn constant_targets(summary: &Summary) -> Vec<Option<&[super::Callable]>> {
    let mut constants = Vec::with_capacity(summary.terms.nodes.len());
    for term in &summary.terms.nodes {
        let targets = match term {
            Term::Constant(value @ (Scalar::Callable(_) | Scalar::Callables(_))) => {
                value.callables().filter(|targets| {
                    !targets.is_empty() && targets.iter().all(|target| target.captures.is_none())
                })
            }
            // Scalar aliases preserve identity; only aggregates depend on the
            // sealed flag. A fallback never supplies a closure certificate.
            Term::Local(primary, _) | Term::CallableFallback(primary, _) => {
                constants.get(primary.0).copied().flatten()
            }
            _ => None,
        };
        constants.push(targets);
    }
    constants
}

#[cfg(test)]
mod tests;
