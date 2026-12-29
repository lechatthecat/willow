//! Projected scalar references share ownership identities and completion proofs
//! with whole-object loans. Classification visits each address edge once; the
//! conflict sweep indexes active loans instead of comparing each use to them.
use super::*;
use std::collections::{BTreeSet, HashMap};
use std::ops::Bound::{Excluded, Unbounded};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Key {
    Whole,
    Field(usize),
    Index(i128),
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Access {
    key: Key,
    pub read: bool,
}

impl Access {
    pub(super) fn whole(read: bool) -> Self {
        Self {
            key: Key::Whole,
            read,
        }
    }
}

#[derive(Default)]
pub(super) struct Projections {
    fields: HashMap<String, usize>,
    navigation: IdMap<ExprId, Access>,
    address_starts: IdMap<ExprId, Span>,
    pub use_spans: HashMap<Span, Span>,
    pub accesses: HashMap<Span, Access>,
    references: IdMap<ExprId, (usize, Access)>,
    pub ranges: Vec<Range>,
    has_loans: bool,
}

pub(super) struct Range {
    pub root: usize,
    pub task: usize,
    pub start: usize,
    pub end: usize,
    pub span: Span,
    pub elsewhere: bool,
    pub access: Access,
}

impl Projections {
    fn field(&mut self, name: &str, read: bool) -> Access {
        let next = self.fields.len();
        let key = *self.fields.entry(name.to_owned()).or_insert(next);
        Access {
            key: Key::Field(key),
            read,
        }
    }

    fn index(index: &Expr, read: bool) -> Access {
        Access {
            key: match index.kind {
                ExprKind::Integer { value } => Key::Index(value),
                _ => Key::Whole,
            },
            read,
        }
    }

    fn annotate(&mut self, expr: &Expr, access: Access) {
        self.navigation.insert(expr.id(), access);
        self.accesses.insert(expr.span(), access);
    }
}

impl TypeChecker {
    fn scalar_projection(&self, expr: &Expr) -> bool {
        self.expr_types
            .get(&expr.id())
            .is_some_and(super::super::send_sync::is_value_type)
    }

    pub(super) fn enter_projected_access(&self, state: &mut OwnershipState, event: AstEvent<'_>) {
        match event {
            AstEvent::Expr(expr) => {
                let inherited = state.projected.navigation.get(&expr.id()).copied();
                let read = !self
                    .reference_arg_modes
                    .get(&expr.id())
                    .is_some_and(|mode| mode.mutable);
                let (owner, access) = match &expr.kind {
                    ExprKind::FieldAccess { object, field } => {
                        let access = inherited.or_else(|| {
                            self.scalar_projection(expr)
                                .then(|| state.projected.field(field, read))
                        });
                        (object.as_ref(), access)
                    }
                    ExprKind::Index { array, index } => {
                        let access = inherited.or_else(|| {
                            self.scalar_projection(expr)
                                .then(|| Projections::index(index, read))
                        });
                        (array.as_ref(), access)
                    }
                    _ => return,
                };
                if let Some(access) = access {
                    state.projected.annotate(expr, access);
                    // Propagate only along the address, never into an index
                    // computation or arguments of an owner-producing call.
                    state.projected.annotate(owner, access);
                }
            }
            AstEvent::Stmt(Stmt::FieldAssign(assign)) if self.scalar_projection(&assign.value) => {
                let access = state.projected.field(&assign.field, false);
                state.projected.annotate(&assign.object, access);
            }
            AstEvent::Stmt(Stmt::IndexAssign(assign)) if self.scalar_projection(&assign.value) => {
                let access = Projections::index(&assign.index, false);
                state.projected.annotate(&assign.array, access);
            }
            _ => {}
        }
    }

    pub(super) fn exit_projected_access(&self, state: &mut OwnershipState, expr: &Expr) {
        let owner = match &expr.kind {
            ExprKind::FieldAccess { object, .. } => object,
            ExprKind::Index { array, .. } => array,
            _ => return,
        };
        // Expression spans name the suffix (`.field` or `[index]`). Reuse the
        // already visited receiver's start to identify the full source use
        // without rescanning a nested address for each projection.
        let start = state
            .projected
            .address_starts
            .get(&owner.id())
            .copied()
            .unwrap_or(owner.span());
        state.projected.address_starts.insert(expr.id(), start);
        if !self.scalar_projection(expr) {
            return;
        }
        let Some(&value) = state.graph.values.get(&owner.id()) else {
            return;
        };
        let Some(&access) = state.projected.navigation.get(&expr.id()) else {
            return;
        };
        state.projected.use_spans.insert(
            expr.span(),
            Span {
                end: start.end.max(expr.span().end),
                ..start
            },
        );
        state
            .graph
            .uses
            .push((value, state.graph.ticks, expr.span()));
        if self.reference_arg_modes.contains_key(&expr.id()) {
            // Snapshot the evaluated owner, not its binding at invocation.
            // A later argument may replace that binding with another object.
            state
                .projected
                .references
                .insert(expr.id(), (value, access));
        }
    }

    pub(super) fn lend_projected_arguments(
        &self,
        state: &mut OwnershipState,
        args: Option<&[CallArg]>,
        task: Option<usize>,
    ) -> bool {
        let mut lent = false;
        for arg in args.into_iter().flatten() {
            let Some(&(value, access)) = state.projected.references.get(&arg.expr.id()) else {
                continue;
            };
            // References remain in use until invocation. Copied scalar values
            // do not: their storage was read at argument evaluation instead.
            state
                .graph
                .uses
                .push((value, state.graph.ticks, arg.expr.span()));
            if !self
                .reference_arg_modes
                .get(&arg.expr.id())
                .is_some_and(|mode| mode.retained)
            {
                continue;
            }
            let Some(task) = task else {
                continue;
            };
            state.projected.has_loans = true;
            lent = true;
            state.loan_exprs.insert(arg.expr.span(), arg.expr.id());
            state.recovery.insert(state.loans.len());
            state.loans.push(Loan {
                value,
                task,
                start: state.graph.ticks,
                span: arg.expr.span(),
                loop_id: state.graph.loop_id,
                region: state.region(),
                shared: false,
                recovery_exit: usize::MAX,
                projection: Some(access),
            });
            if state.deferred > 0 {
                state
                    .loan_errors
                    .push((arg.expr.span(), OwnershipReason::LoanDefer));
            }
        }
        lent
    }
}

/// Entries are ordered by task first so ignoring the current task costs one
/// successor lookup, even when that task captured thousands of aliases.
#[derive(Default)]
struct Active {
    all: BTreeSet<(usize, usize)>,
    writes: BTreeSet<(usize, usize)>,
}

impl Active {
    fn update(&mut self, id: usize, range: &Range, add: bool) {
        let entry = (range.task, id);
        if add {
            self.all.insert(entry);
            if !range.access.read {
                self.writes.insert(entry);
            }
        } else {
            self.all.remove(&entry);
            if !range.access.read {
                self.writes.remove(&entry);
            }
        }
    }

    fn witness(&self, read: bool, task: Option<usize>) -> Option<usize> {
        let entries = if read { &self.writes } else { &self.all };
        let &(first_task, first) = entries.first()?;
        if task == Some(first_task) {
            entries
                .range((Excluded((first_task, usize::MAX)), Unbounded))
                .next()
                .map(|&(_, id)| id)
        } else {
            Some(first)
        }
    }
}

#[derive(Default)]
struct Component {
    total: Active,
    whole: Active,
    keys: HashMap<Key, Active>,
}

impl Component {
    fn update(&mut self, id: usize, range: &Range, add: bool) {
        self.total.update(id, range, add);
        let active = if range.access.key == Key::Whole {
            &mut self.whole
        } else {
            self.keys.entry(range.access.key).or_default()
        };
        active.update(id, range, add);
    }

    fn witness(&self, access: Access, task: Option<usize>) -> Option<usize> {
        if access.key == Key::Whole {
            self.total.witness(access.read, task)
        } else {
            self.whole.witness(access.read, task).or_else(|| {
                self.keys
                    .get(&access.key)
                    .and_then(|active| active.witness(access.read, task))
            })
        }
    }
}

/// Equal-tick events end loans, check operands, then start new loans. A call's
/// operands can therefore share one task while still conflicting with others.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum EventKind {
    End,
    Use,
    Start,
}

pub(super) fn check(state: &mut OwnershipState) {
    if !state.projected.has_loans {
        return;
    }
    let mut events = Vec::with_capacity(state.projected.ranges.len() * 2 + state.graph.uses.len());
    for (id, range) in state.projected.ranges.iter().enumerate() {
        events.push((range.start, EventKind::Start, id));
        events.push((range.end, EventKind::End, id));
    }
    for (id, &(_, tick, _)) in state.graph.uses.iter().enumerate() {
        events.push((tick, EventKind::Use, id));
    }
    events.sort_unstable();
    let mut components = HashMap::<usize, Component>::new();
    #[cfg(test)]
    WORK.with(|work| {
        work.set((
            events.len(),
            state.projected.navigation.len(),
            state.projected.ranges.len(),
        ))
    });
    for (_, kind, id) in events {
        match kind {
            EventKind::End => {
                let range = &state.projected.ranges[id];
                components
                    .entry(range.root)
                    .or_default()
                    .update(id, range, false);
            }
            EventKind::Start => {
                let range = &state.projected.ranges[id];
                let component = components.entry(range.root).or_default();
                if let Some(witness) = component.witness(range.access, Some(range.task)) {
                    state
                        .witnesses
                        .entry(range.span)
                        .or_insert(state.projected.ranges[witness].span);
                    state
                        .loan_errors
                        .push((range.span, OwnershipReason::LoanOutstanding));
                }
                component.update(id, range, true);
            }
            EventKind::Use => {
                let (value, _, span) = state.graph.uses[id];
                let root = state.graph.root(value);
                let access = state
                    .projected
                    .accesses
                    .get(&span)
                    .copied()
                    .unwrap_or_else(|| Access::whole(state.shared_reads.contains(&span)));
                if let Some(witness) = components.get(&root).and_then(|c| c.witness(access, None)) {
                    let range = &state.projected.ranges[witness];
                    state.witnesses.entry(span).or_insert(range.span);
                    state.loan_errors.push((
                        span,
                        if range.elsewhere {
                            OwnershipReason::LoanConditionalJoin
                        } else {
                            OwnershipReason::LoanUnjoined
                        },
                    ));
                }
            }
        }
    }
}

#[cfg(test)]
thread_local! { static WORK: std::cell::Cell<(usize, usize, usize)> = const { std::cell::Cell::new((0, 0, 0)) }; }

#[cfg(test)]
mod tests;
