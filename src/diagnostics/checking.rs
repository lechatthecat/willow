//! The checker emits one ordered stream per unit. Retained checks replace
//! contributions in that stream, using the same phase boundaries as cold
//! checking. This metadata never enters the public diagnostic protocol.
use super::{Diagnostic, Severity, Span};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Stage {
    #[default]
    Declaration,
    Body,
    // Concrete bodies are appended by expansion after ordinary declarations.
    ConcreteBody,
    Template,
    LockOrder,
    Task,
    Contract,
    Wait,
    PermanentWait,
    Imports,
    Instance,
    Concurrency,
    Borrow,
    Build,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Origin {
    #[default]
    Syntax,
    SharedStatic,
    TaskLoan(crate::semantic::ids::FunctionId),
    /// A waiting witness selected by actual arguments. A coarse effect seed
    /// cannot reconstruct it; retained checks must reissue its path proof.
    ArgumentWait,
    WaitCause {
        owner: crate::semantic::ids::FunctionId,
        label: usize,
    },
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Production {
    pub origin: Origin,
    pub verification: Option<crate::semantic::verification::FailureKind>,
    pub checker_error: bool,
    /// Set by producers which run only after template expansion.
    pub final_only: bool,
    pub early_only: bool,
    pub callable: Option<crate::semantic::ids::FunctionId>,
    pub stage: Stage,
    pub owner: Option<usize>,
    pub ordinal: usize,
}

impl Diagnostic {
    // Only errors with an independently reissuable producer may seed
    // provisional body checking. The resident index must resolve each site.
    pub(crate) fn recheckable(&self) -> bool {
        self.verification_unavailable()
            || matches!(
                self.production.stage,
                Stage::Task
                    | Stage::Concurrency
                    | Stage::Borrow
                    | Stage::Template
                    | Stage::Instance
                    | Stage::LockOrder
                    | Stage::Wait
                    | Stage::PermanentWait
            ) && self.primary_span().is_some()
            || matches!(
                self.production.stage,
                Stage::Body | Stage::ConcreteBody | Stage::Contract
            ) && self.production.callable.is_some()
    }

    pub(crate) fn extend_retry_sites(&self, sites: &mut Vec<Span>) {
        if self.severity == Severity::Error {
            match self.production.stage {
                Stage::Task
                | Stage::Concurrency
                | Stage::Borrow
                | Stage::Instance
                | Stage::Template
                | Stage::Wait
                | Stage::PermanentWait => sites.extend(self.primary_span()),
                Stage::LockOrder => sites.extend(self.labels.iter().map(|label| label.span)),
                _ => (),
            }
        }
    }

    pub(crate) fn with_contract_owner(mut self, id: crate::semantic::ids::FunctionId) -> Self {
        self.production.callable = Some(id);
        self
    }

    pub(crate) fn needs_path(&self, joint: bool) -> bool {
        self.production.stage.needs_path(joint)
            || matches!(
                self.production.origin,
                Origin::TaskLoan(_) | Origin::ArgumentWait
            )
    }

    pub(crate) fn verification_unavailable(&self) -> bool {
        self.production.verification
            == Some(crate::semantic::verification::FailureKind::Infrastructure)
    }

    pub(crate) fn with_wait_cause(
        mut self,
        label: super::Label,
        owner: Option<crate::semantic::ids::FunctionId>,
    ) -> Self {
        if let Some(owner) = owner {
            self.production.origin = Origin::WaitCause {
                owner,
                label: self.labels.len(),
            };
        }
        self.with_label(label)
    }
}

impl Production {
    pub fn source_visible(self, failed: bool) -> bool {
        !self.final_only
            && (self.stage <= Stage::LockOrder
                || self.stage == Stage::Instance
                || (failed && self.stage <= Stage::PermanentWait))
    }
    pub fn suppresses_imports(self, prechecked: bool) -> bool {
        self.checker_error
            && !matches!(self.stage, Stage::Template | Stage::Instance)
            && (!prechecked
                || self.source_visible(self.early_only)
                || self.stage == Stage::PermanentWait)
    }
}

impl Stage {
    pub fn defer_effects(precheck: bool, errors: bool) -> bool {
        precheck && !errors
    }
    pub fn deferred(self) -> bool {
        matches!(self, Self::Task | Self::Contract | Self::Wait)
    }

    // Ownership transfer failures preserve resolved identities. Other
    // failures can invalidate the input to the permanent wait proof.
    pub fn permits_wait<'a>(items: impl IntoIterator<Item = &'a Diagnostic>) -> bool {
        items
            .into_iter()
            .all(|d| d.severity != Severity::Error || d.code == super::ErrorCode::E2408)
    }

    pub fn body(
        items: &mut [Diagnostic],
        span: Span,
        name: &str,
        callable: impl FnOnce() -> crate::semantic::ids::FunctionId,
    ) {
        if items.is_empty() {
            return;
        }
        let phase = if crate::semantic::ids::specialization_name(name).is_empty() {
            Self::Body
        } else {
            Self::ConcreteBody
        };
        phase.stamp(items, Some(span));
        let id = callable();
        for diagnostic in items {
            diagnostic.production.callable = Some(id);
        }
    }

    pub fn stamp(self, items: &mut [Diagnostic], owner: Option<Span>) {
        for (ordinal, item) in items.iter_mut().enumerate() {
            item.production = Production {
                checker_error: item.production.checker_error
                    || (item.severity == Severity::Error
                        && matches!(self, Self::LockOrder | Self::PermanentWait)),
                stage: self,
                owner: owner.map(|s| s.start),
                ordinal,
                ..item.production
            };
        }
    }

    pub fn append(self, output: &mut Vec<Diagnostic>, mut items: Vec<Diagnostic>) {
        self.stamp(&mut items, None);
        output.append(&mut items);
    }

    // Contracts explain a path. Waits already name their exact cause and
    // only need a new proof when jointly edited edges change the path.
    pub fn needs_path(self, joint: bool) -> bool {
        self == Self::Contract || (joint && self == Self::Wait)
    }

    // The source checker defers effect reporting until concrete checking,
    // except when this unit has already failed before contracts.
    pub fn aborts_template(item: &Diagnostic) -> bool {
        item.severity == Severity::Error
            && (item.production.stage <= Self::LockOrder
                || matches!(item.production.stage, Self::Instance | Self::PermanentWait))
    }

    pub fn check_build(errors: usize) -> bool {
        errors == 0
    }
}
