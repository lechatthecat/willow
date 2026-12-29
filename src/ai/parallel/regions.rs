//! Parameter-relative memory and lexical ownership shared by explanation and suggestion queries.
use super::Work;
use crate::ai::Location;
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(super) enum Root {
    Parameter(usize),
    /// Checked value-array parameter: no caller-visible writes through aliases.
    ReadOnlyParameter(usize),
    /// Allocation identity and its innermost loop, preserved through aliases.
    Fresh(String, Option<usize>),
    Stack(String),
    Field(Box<Root>, String),
    Index(Box<Root>, Option<i128>),
    Immutable,
    Unknown,
}
impl Root {
    pub fn instantiate(&self, arguments: &[Self]) -> Self {
        match self {
            Self::Parameter(i) | Self::ReadOnlyParameter(i) => {
                arguments.get(*i).cloned().unwrap_or(Self::Unknown)
            }
            Self::Field(owner, field) => owner.instantiate(arguments).field(field),
            Self::Index(owner, index) => owner.instantiate(arguments).index(*index),
            other => other.clone(),
        }
    }
    pub fn private(&self) -> bool {
        matches!(self.owner(), Self::Fresh(..) | Self::Stack(_))
    }
    /// Only direct fields of known storage are projected. Nested mutable object
    /// identities require their own proof, never an invented path identity.
    pub fn field(self, field: &str) -> Self {
        match self {
            Self::Parameter(_) | Self::ReadOnlyParameter(_) | Self::Fresh(..) | Self::Stack(_) => {
                Self::Field(Box::new(self), field.into())
            }
            Self::Immutable => Self::Immutable,
            _ => Self::Unknown,
        }
    }
    pub fn index(self, index: Option<i128>) -> Self {
        match self {
            Self::Parameter(_) | Self::ReadOnlyParameter(_) | Self::Fresh(..) | Self::Stack(_) => {
                Self::Index(Box::new(self), index)
            }
            Self::Immutable => Self::Immutable,
            _ => Self::Unknown,
        }
    }
    pub fn owner(&self) -> &Self {
        if let Self::Field(owner, _) | Self::Index(owner, _) = self {
            owner
        } else {
            self
        }
    }
}

/// Index owner overlaps once, rather than comparing every pair of fields.
struct Overlaps<'a> {
    exact: &'a BTreeMap<Root, Location>,
    fields: BTreeMap<&'a Root, &'a Location>,
    wildcard: BTreeMap<&'a Root, &'a Location>,
}
impl<'a> Overlaps<'a> {
    fn new(exact: &'a BTreeMap<Root, Location>, work: &mut Work) -> Self {
        let mut fields = BTreeMap::new();
        let mut wildcard = BTreeMap::new();
        for (root, at) in exact {
            work.region_access_visits += 1;
            if let Root::Index(owner, None) = root {
                wildcard.entry(owner.as_ref()).or_insert(at);
            }
            if let Root::Field(owner, _) | Root::Index(owner, _) = root {
                fields.entry(owner.as_ref()).or_insert(at);
            }
        }
        Self {
            exact,
            fields,
            wildcard,
        }
    }
    fn get(&self, root: &Root) -> Option<&'a Location> {
        self.exact
            .get(root)
            .or_else(|| self.exact.get(root.owner()))
            .or_else(|| self.fields.get(root).copied())
            .or_else(|| {
                matches!(root, Root::Index(_, _))
                    .then(|| self.wildcard.get(root.owner()).copied())
                    .flatten()
            })
            .or_else(|| {
                matches!(root, Root::Index(_, None))
                    .then(|| self.fields.get(root.owner()).copied())
                    .flatten()
            })
    }
}
#[derive(Clone, Default)]
pub(super) struct Footprint {
    pub reads: BTreeMap<Root, Location>,
    pub writes: BTreeMap<Root, Location>,
    /// Populated during call-site resolution; never exported as callee effects.
    pub evaluation_reads: BTreeMap<Root, Location>,
    pub evaluation_writes: BTreeMap<Root, Location>,
    /// Declared exclusive loans conflict even when the callee ignores the place.
    pub loans: BTreeMap<Root, Location>,
    pub shared_loans: BTreeMap<Root, Location>,
    /// Non-Sync object loans also forbid parent access, even for a no-op callee.
    pub object_loans: BTreeMap<Root, Location>,
    /// Nested argument calls finish in the parent before this task starts.
    pub evaluation_loans: BTreeMap<Root, Location>,
    pub evaluation_shared_loans: BTreeMap<Root, Location>,
}
impl Footprint {
    /// Binding-only graph facts must not advertise ownership of an unresolved
    /// pointee. Pair analysis can additionally prove concrete private loans.
    pub fn unknown_owner(&self, work: &mut Work) -> bool {
        [
            &self.reads,
            &self.writes,
            &self.evaluation_reads,
            &self.evaluation_writes,
            &self.loans,
            &self.shared_loans,
            &self.object_loans,
            &self.evaluation_loans,
            &self.evaluation_shared_loans,
        ]
        .into_iter()
        .flat_map(|accesses| accesses.keys())
        .any(|root| {
            work.region_access_visits += 1;
            matches!(root.owner(), Root::Parameter(_) | Root::Unknown)
        })
    }
    pub fn instantiate(&mut self, other: &Self, arguments: &[Root], work: &mut Work) {
        for (dst, src) in [
            (&mut self.reads, &other.reads),
            (&mut self.writes, &other.writes),
            (&mut self.evaluation_reads, &other.evaluation_reads),
            (&mut self.evaluation_writes, &other.evaluation_writes),
            (&mut self.loans, &other.loans),
            (&mut self.shared_loans, &other.shared_loans),
            (&mut self.object_loans, &other.object_loans),
            (&mut self.evaluation_loans, &other.evaluation_loans),
            (
                &mut self.evaluation_shared_loans,
                &other.evaluation_shared_loans,
            ),
        ] {
            for (root, at) in src {
                work.footprint_instantiations += 1;
                dst.entry(root.instantiate(arguments))
                    .or_insert_with(|| at.clone());
            }
        }
    }
    pub fn parameters(&mut self) {
        self.reads.retain(|r, _| {
            matches!(
                r.owner(),
                Root::Parameter(_) | Root::ReadOnlyParameter(_) | Root::Unknown
            )
        });
        self.writes.retain(|r, _| {
            matches!(
                r.owner(),
                Root::Parameter(_) | Root::ReadOnlyParameter(_) | Root::Unknown
            )
        });
        self.evaluation_reads.clear();
        self.evaluation_writes.clear();
        self.loans.clear();
        self.shared_loans.clear();
        self.object_loans.clear();
        self.evaluation_loans.clear();
        self.evaluation_shared_loans.clear();
    }
}

/// Resolve at one call site, preserving local value dependencies separately.
pub(super) fn resolve(
    raw: &super::capture::RawOperation,
    summaries: &std::collections::HashMap<String, super::graph::Summary>,
    work: &mut Work,
) -> Footprint {
    let mut footprint = raw.regions.clone();
    // Direct expression accesses belong to parent evaluation. Callee summaries
    // separately union all accesses inside a body, regardless of these phases.
    footprint.evaluation_reads = std::mem::take(&mut footprint.reads);
    footprint.evaluation_writes = std::mem::take(&mut footprint.writes);
    for read in &raw.value.footprint.reads {
        if read.kind != "address" {
            footprint
                .evaluation_reads
                .entry(Root::Stack(read.memory.clone()))
                .or_insert_with(|| read.location.clone());
        }
    }
    for call in &raw.calls {
        if let Some(summary) = summaries.get(&call.target) {
            let (reads, writes) = if call.task_body {
                (&mut footprint.reads, &mut footprint.writes)
            } else {
                (
                    &mut footprint.evaluation_reads,
                    &mut footprint.evaluation_writes,
                )
            };
            for (dst, src) in [
                (reads, &summary.regions.reads),
                (writes, &summary.regions.writes),
            ] {
                for root in src.keys() {
                    work.footprint_instantiations += 1;
                    dst.entry(root.instantiate(&call.arguments))
                        .or_insert_with(|| call.location.clone());
                }
            }
        }
    }
    footprint
}

pub(super) fn reasons(
    left: &Footprint,
    right: &Footprint,
    escaped: &std::collections::HashSet<Root>,
    work: &mut Work,
) -> Vec<super::Reason> {
    use super::{Certainty, Reason};
    let mut reasons = Vec::new();
    for (is_right, footprint) in [(false, left), (true, right)] {
        // First arguments precede both tasks. Second arguments overlap only the
        // first task. No cross-product or reordering of parent evaluations.
        let overlap = is_right
            && (!left.reads.is_empty()
                || !left.writes.is_empty()
                || !left.loans.is_empty()
                || !left.shared_loans.is_empty());
        for (root, at) in footprint
            .reads
            .iter()
            .chain(&footprint.writes)
            .chain(&footprint.loans)
            .chain(&footprint.shared_loans)
            .chain(
                footprint
                    .evaluation_reads
                    .iter()
                    .chain(&footprint.evaluation_writes)
                    .chain(&footprint.evaluation_loans)
                    .chain(&footprint.evaluation_shared_loans)
                    .take(if overlap { usize::MAX } else { 0 }),
            )
        {
            work.region_access_visits += 1;
            if !root.private()
                && !matches!(root.owner(), Root::Immutable | Root::ReadOnlyParameter(_))
                || escaped.contains(root.owner())
            {
                let mut reason =
                    Reason::new("memory.alias-unknown", Certainty::Unknown, at.clone());
                reason.detail = Some("Storage is borrowed, escaped, or has no proven private identity; distinct names do not prove disjointness or stability.".into());
                reasons.push(reason);
                break;
            }
        }
    }
    let left_reads = Overlaps::new(&left.reads, work);
    let left_writes = Overlaps::new(&left.writes, work);
    let left_loans = Overlaps::new(&left.loans, work);
    let left_shared = Overlaps::new(&left.shared_loans, work);
    for (reads, writes) in [
        (&right.reads, &right.writes),
        (&right.evaluation_reads, &right.evaluation_writes),
    ] {
        for (root, at) in reads {
            work.region_access_visits += 1;
            if !matches!(root, Root::Unknown)
                && let Some(origin) = left_writes.get(root)
            {
                let mut reason = Reason::new("data.raw", Certainty::Known, at.clone());
                reason.origin = Some(origin.clone());
                reasons.push(reason);
            }
        }
        for (root, at) in writes {
            work.region_access_visits += 1;
            if !matches!(root, Root::Unknown)
                && let Some(origin) = left_writes.get(root).or_else(|| left_reads.get(root))
            {
                let code = if left_writes.get(root).is_some() {
                    "data.waw"
                } else {
                    "data.war"
                };
                let mut reason = Reason::new(code, Certainty::Known, at.clone());
                reason.origin = Some(origin.clone());
                reasons.push(reason);
            }
        }
    }
    let left_objects = Overlaps::new(&left.object_loans, work);
    for (root, at) in right
        .evaluation_reads
        .iter()
        .chain(&right.evaluation_writes)
    {
        work.region_access_visits += 1;
        if !matches!(root, Root::Unknown)
            && let Some(origin) = left_objects.get(root).or_else(|| left_shared.get(root))
        {
            let mut reason = Reason::new("ownership.loan", Certainty::Policy, at.clone());
            reason.origin = Some(origin.clone());
            reason.detail =
                Some("A parent access overlaps a live task loan before its join.".into());
            reasons.push(reason);
        }
    }
    for (accesses, exclusive) in [
        (&right.loans, true),
        (&right.shared_loans, false),
        (&right.evaluation_loans, true),
        (&right.evaluation_shared_loans, false),
    ] {
        for (root, at) in accesses {
            work.region_access_visits += 1;
            if !matches!(root, Root::Unknown)
                && let Some(origin) = left_loans
                    .get(root)
                    .or_else(|| exclusive.then(|| left_shared.get(root)).flatten())
            {
                let mut reason = Reason::new("ownership.loan", Certainty::Policy, at.clone());
                reason.origin = Some(origin.clone());
                reason.detail = Some(
                    "An exclusive task loan overlaps another loan of the same storage before either join.".into(),
                );
                reasons.push(reason);
            }
        }
    }
    reasons
}
