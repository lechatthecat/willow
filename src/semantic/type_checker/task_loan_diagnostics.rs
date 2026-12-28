//! Combine ownership and solved retention findings without changing loan facts.
use std::collections::{HashMap, HashSet};

use crate::diagnostics::label::LabelKind;
use crate::diagnostics::{Diagnostic, ErrorCode, Span};

#[cfg(test)]
thread_local! {
    pub(super) static ITEMS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Each loan argument/receiver has its own source span, including distinct
/// arguments in one call. Origins are assigned by the ownership graph, so an
/// unrelated E2402 at the same location never participates in cascade recovery.
/// Expected O(diagnostics + diagnostic text) time and space; no all-pairs scans.
pub(super) fn coalesce(errors: &mut Vec<Diagnostic>) {
    #[cfg(test)]
    ITEMS.with(|n| n.set(0));
    let failed: HashSet<_> = errors
        .iter()
        .inspect(|_| {
            #[cfg(test)]
            ITEMS.with(|n| n.set(n.get() + 1));
        })
        .filter(|d| d.code == ErrorCode::E2408)
        .filter_map(|d| {
            d.task_loan_origin
                .filter(|origin| Some(*origin) == d.primary_span())
        })
        .collect();
    let mut groups = HashMap::<Span, usize>::new();
    let mut texts = HashSet::new();
    let mut labels = HashSet::new();
    let mut fixes = HashSet::new();
    let mut output: Vec<Diagnostic> = Vec::with_capacity(errors.len());
    for mut diagnostic in std::mem::take(errors) {
        #[cfg(test)]
        ITEMS.with(|n| n.set(n.get() + 1));
        let Some((origin, span)) = diagnostic
            .task_loan_origin
            .zip(diagnostic.primary_span())
            .filter(|_| diagnostic.code == ErrorCode::E2408)
        else {
            output.push(diagnostic);
            continue;
        };
        if origin != span && failed.contains(&origin) {
            continue;
        }
        let index = *groups.entry(origin).or_insert(output.len());
        if index == output.len() {
            for note in &diagnostic.notes {
                #[cfg(test)]
                ITEMS.with(|n| n.set(n.get() + 1));
                texts.insert((index, 0, note.clone()));
            }
            for help in &diagnostic.helps {
                #[cfg(test)]
                ITEMS.with(|n| n.set(n.get() + 1));
                texts.insert((index, 1, help.clone()));
            }
            for label in &diagnostic.labels {
                #[cfg(test)]
                ITEMS.with(|n| n.set(n.get() + 1));
                labels.insert((index, label.clone()));
            }
            for fix in &diagnostic.fix_suggestions {
                #[cfg(test)]
                ITEMS.with(|n| n.set(n.get() + 1));
                fixes.insert((index, fix.clone()));
            }
            output.push(diagnostic);
            continue;
        }
        let primary = &mut output[index];
        if diagnostic.message != primary.message {
            diagnostic.notes.insert(0, diagnostic.message);
        }
        for note in diagnostic.notes {
            #[cfg(test)]
            ITEMS.with(|n| n.set(n.get() + 1));
            if texts.insert((index, 0, note.clone())) {
                primary.notes.push(note);
            }
        }
        for help in diagnostic.helps {
            #[cfg(test)]
            ITEMS.with(|n| n.set(n.get() + 1));
            if texts.insert((index, 1, help.clone())) {
                primary.helps.push(help);
            }
        }
        // The first primary remains the headline. Additional primary reasons
        // occur in notes; retain subsequent use locations as secondary witnesses.
        let primary_span = primary.primary_span();
        for label in diagnostic.labels {
            #[cfg(test)]
            ITEMS.with(|n| n.set(n.get() + 1));
            let mut label = label;
            if label.kind == LabelKind::Primary && Some(label.span) != primary_span {
                label.kind = LabelKind::Secondary;
                label.message = "another use affected by the same task loan".into();
            }
            if label.kind == LabelKind::Secondary && labels.insert((index, label.clone())) {
                primary.labels.push(label);
            }
        }
        for fix in diagnostic.fix_suggestions {
            #[cfg(test)]
            ITEMS.with(|n| n.set(n.get() + 1));
            if fixes.insert((index, fix.clone())) {
                primary.fix_suggestions.push(fix);
            }
        }
    }
    *errors = output;
}

/// Canonicalize only explicit overlapping-loan edges, not arbitrary ownership
/// witnesses (which can cross successful joins or permanent transfers).
/// Iterative memoization visits each edge once, including cyclic recovery data.
pub(super) fn canonical_origins(edges: &[(Span, Span)]) -> HashMap<Span, Span> {
    let parents: HashMap<_, _> = edges.iter().copied().collect();
    let mut roots = HashMap::new();
    let mut path = Vec::new();
    for &(start, _) in edges {
        let mut current = start;
        let root = loop {
            if let Some(&root) = roots.get(&current) {
                break root;
            }
            // A temporary self-root also terminates cycles in recovery data.
            roots.insert(current, current);
            #[cfg(test)]
            ITEMS.with(|n| n.set(n.get() + 1));
            path.push(current);
            match parents.get(&current) {
                Some(&parent) => current = parent,
                None => break current,
            }
        };
        for node in path.drain(..) {
            roots.insert(node, root);
        }
    }
    roots
}
