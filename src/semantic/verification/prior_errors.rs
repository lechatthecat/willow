//! Attribute checked errors once, before proof scheduling. Unknown/global errors
//! still fail closed; errors inside a function invalidate only it and its callers.
use super::*;
use crate::diagnostics::diagnostic::DiagnosticCause;

#[cfg(test)]
thread_local! {
    pub(super) static EDGES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
#[derive(Default)]
pub(super) struct PriorErrors {
    all: bool,
    global: Option<DiagnosticCause>,
    owners: HashMap<String, Span>,
    causes: HashMap<Span, DiagnosticCause>,
}
impl PriorErrors {
    pub fn all(all: bool) -> Self {
        Self {
            all,
            ..Self::default()
        }
    }
    pub fn new(program: &Program, diagnostics: &[Diagnostic]) -> Self {
        let mut result = Self::default();
        if !diagnostics.iter().any(|d| d.severity == Severity::Error) {
            return result;
        }
        let mut ranges = Vec::new();
        for item in &program.items {
            match item {
                Item::Function(f) => {
                    let mut span = f.span;
                    for contract in &f.effect_contracts {
                        span.start = span.start.min(contract.span.start);
                    }
                    // Specializations can share a source range. Store its cause
                    // once and let every corresponding function consult it.
                    result.owners.insert(f.name.clone(), span);
                    ranges.push(span);
                }
                Item::Class(c) => {
                    // Method/constructor bodies cannot supply scalar proof
                    // summaries. Their errors do not invalidate unrelated proofs;
                    // signature/field errors still conservatively block the unit.
                    ranges.extend(c.methods.iter().map(|m| m.body.span));
                    ranges.extend(c.constructors.iter().map(|c| c.body.span));
                }
                Item::Interface(i) => ranges.extend(
                    i.methods
                        .iter()
                        .filter_map(|m| m.default_body.as_ref().map(|b| b.span)),
                ),
                _ => {}
            }
        }
        ranges.sort_unstable_by_key(|s| (s.file_id, s.start, s.end));
        ranges.dedup();
        for diagnostic in diagnostics.iter().filter(|d| d.severity == Severity::Error) {
            let Some(span) = diagnostic.primary_span() else {
                result.all = true;
                continue;
            };
            let cause = diagnostic.cause.unwrap_or(DiagnosticCause {
                code: diagnostic.code,
                span,
            });
            let end = ranges.partition_point(|s| {
                #[cfg(test)]
                LOOKUPS.with(|n| n.set(n.get() + 1));
                (s.file_id, s.start) <= (span.file_id, span.start)
            });
            if let Some(owner) = end.checked_sub(1).map(|i| ranges[i])
                && owner.contains(span)
            {
                result.causes.entry(owner).or_insert(cause);
            } else {
                result.global.get_or_insert(cause);
            }
        }
        result
    }
    pub fn any(&self) -> bool {
        self.all || self.global.is_some() || !self.causes.is_empty()
    }
    pub fn cause(&self, name: &str) -> Option<DiagnosticCause> {
        self.global.or_else(|| {
            self.owners
                .get(name)
                .and_then(|span| self.causes.get(span))
                .copied()
        })
    }
    pub fn blocks(&self, name: &str) -> bool {
        self.all || self.cause(name).is_some()
    }
}
