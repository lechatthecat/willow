//! Solved array-method effects of one program revision.
//!
//! The solver keys an effect by its declaration. A cold check reads bodies in
//! the coordinates they were solved in. A retained check moves the bodies it
//! edits, so it also maps each body to its declaration and to the coordinates
//! its evidence was solved in.

use super::array_method_effects::{CallableInput, Effect};
use crate::diagnostics::Span;
use crate::parser::ast::BodyId;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

/// The declaration one body belongs to, and where its evidence lies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Anchor {
    /// Identity of the declaration: its span when the program was captured.
    pub(crate) key: Span,
    /// Span of the same declaration in the coordinates of its evidence.
    pub(crate) base: Span,
}

/// Where the bodies of a retained check belong. A declaration without a base
/// still has its evidence where it was captured.
#[derive(Clone, Debug, Default)]
pub(crate) struct Anchors {
    pub(crate) keys: im::HashMap<BodyId, Span>,
    pub(crate) bases: im::HashMap<Span, Span>,
    /// Bodies a revision made for known declarations. They are forgotten
    /// with the revision unless a table keeps them.
    pub(crate) provisional: Vec<BodyId>,
}

impl Anchors {
    pub(crate) fn base(&self, key: Span) -> Span {
        self.bases.get(&key).copied().unwrap_or(key)
    }

    /// Name the declaration of a body that the capture did not see.
    pub(crate) fn name(&mut self, body: BodyId, key: Span) {
        self.keys.insert(body, key);
        self.provisional.push(body);
    }

    fn anchor(&self, body: BodyId) -> Option<Anchor> {
        let key = *self.keys.get(&body)?;
        let base = self.base(key);
        Some(Anchor { key, base })
    }
}

/// The body whose check reads evidence, relative to the syntax being checked.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Reader {
    pub(crate) anchor: Anchor,
    /// The declaration's span in the checked syntax.
    pub(crate) current: Span,
}

impl Reader {
    /// A location of the checked syntax in evidence coordinates.
    fn locate(reader: Option<&Self>, mut span: Span) -> Span {
        if let Some(reader) = reader
            && reader.current != reader.anchor.base
            && reader.current.contains(span)
        {
            crate::compiler_db::resident::rebase(reader.current, reader.anchor.base, &mut span);
        }
        span
    }
}

/// What a body may assume about its own parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct BodyContract {
    /// Parameters with local capability demand. `None` keeps every origin.
    pub(crate) demand: Option<Vec<usize>>,
    pub(crate) invokes: bool,
    /// Callers check what the body publishes from its parameters.
    pub(crate) publication: bool,
}

impl BodyContract {
    fn of(effect: &Effect) -> Self {
        Self {
            demand: effect.local_capability_demand.clone(),
            invokes: effect.invokes && effect.callable_obligations.unwrap_or(true),
            publication: effect.order.is_some()
                || !effect.unknown && !effect.unbounded_store && !effect.payload_transfers,
        }
    }
}

/// Keys of the declarations that read a fact. `None` reads belong to no
/// single declaration, such as a replayed query.
pub(crate) type Readers = HashSet<Option<Span>>;

/// One answer of a table. A body needs little of its own effect, so it does
/// not depend on what else its callees add to it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum Fact {
    /// The effect of a declaration, as its callers use it.
    Method(Span),
    /// How a body is checked, apart from its parameters.
    Contract(Span),
    /// Which of its own parameters a body has to track.
    Demand(Span),
    /// The callables every caller passes to a declaration.
    Inputs(Span),
    /// Both verdicts about a lambda.
    Closure(Span),
}

/// Which bodies used which facts.
#[derive(Debug, Default)]
pub(crate) struct Reads {
    pub(crate) facts: HashMap<Fact, Readers>,
    readers: HashMap<Span, HashSet<Fact>>,
    /// Reads of the current revision of a retained check.
    pub(crate) recent: HashSet<(Fact, Span)>,
    /// Reads that only the current revision has. A cold check keeps no list.
    added: Option<Vec<(Fact, Option<Span>)>>,
}

impl Reads {
    pub(crate) fn insert(&mut self, fact: Fact, reader: Option<Span>) {
        let new = self.facts.entry(fact).or_default().insert(reader);
        if let Some(reader) = reader {
            self.readers.entry(reader).or_default().insert(fact);
        }
        if new && let Some(added) = &mut self.added {
            added.push((fact, reader));
        }
    }

    fn remove(&mut self, fact: Fact, reader: Option<Span>) {
        if let Some(readers) = self.facts.get_mut(&fact) {
            readers.remove(&reader);
            if readers.is_empty() {
                self.facts.remove(&fact);
            }
        }
        if let Some(reader) = reader
            && let Some(facts) = self.readers.get_mut(&reader)
        {
            facts.remove(&fact);
            if facts.is_empty() {
                self.readers.remove(&reader);
            }
        }
    }

    /// Start to record the reads of the next revision.
    pub(crate) fn begin(&mut self) {
        self.recent.clear();
        self.added = Some(Vec::new());
    }

    /// Forget what an abandoned revision read.
    pub(crate) fn abandon(&mut self) {
        for (fact, reader) in self.added.take().into_iter().flatten() {
            self.remove(fact, reader);
        }
        self.recent.clear();
    }

    pub(crate) fn contains(&self, fact: Fact, reader: Span) -> bool {
        self.readers
            .get(&reader)
            .is_some_and(|facts| facts.contains(&fact))
    }

    /// A body checked again depends on what it read this time, and on the
    /// earlier facts that `keep` selects.
    pub(crate) fn supersede(&mut self, reader: Span, keep: impl Fn(Fact) -> bool) {
        let Some(facts) = self.readers.get_mut(&reader) else {
            return;
        };
        let recent = &self.recent;
        facts.retain(|&fact| {
            let live = recent.contains(&(fact, reader)) || keep(fact);
            if !live && let Some(readers) = self.facts.get_mut(&fact) {
                readers.remove(&Some(reader));
                if readers.is_empty() {
                    self.facts.remove(&fact);
                }
            }
            live
        });
    }
}

type Verdicts = HashMap<Span, (bool, Vec<Span>)>;

/// The part of an effect that callers use. The rest is about the parameters
/// and lambdas of the body itself, and each has a fact of its own.
fn for_callers(effect: &Effect) -> Effect {
    Effect {
        local_capability_demand: None,
        callable_obligations: None,
        callbacks: BTreeMap::new(),
        non_rebinding_closures: Vec::new(),
        obligation_free_closures: Vec::new(),
        ..effect.clone()
    }
}

#[derive(Debug, Default, Clone)]
pub(crate) struct ArrayEvidence {
    methods: HashMap<Span, Effect>,
    non_rebinding_closures: Verdicts,
    obligation_free_closures: Verdicts,
    /// Present in a retained check only, and shared by all its tables.
    anchors: RefCell<Option<Rc<RefCell<Anchors>>>>,
    /// A retained body had no anchor, so its evidence is unknown.
    unanchored: Cell<bool>,
    reads: Rc<RefCell<Reads>>,
}

/// Reads are bookkeeping about the evidence, not part of it.
impl PartialEq for ArrayEvidence {
    fn eq(&self, other: &Self) -> bool {
        self.methods == other.methods
            && self.non_rebinding_closures == other.non_rebinding_closures
            && self.obligation_free_closures == other.obligation_free_closures
    }
}
impl Eq for ArrayEvidence {}

fn index_closure_verdicts(effects: impl Iterator<Item = (Span, Span, bool)>) -> Verdicts {
    let mut index = Verdicts::new();
    for (owner, span, verdict) in effects {
        let entry = index.entry(span).or_insert((true, Vec::new()));
        entry.0 &= verdict;
        entry.1.push(owner);
    }
    for (_, owners) in index.values_mut() {
        owners.sort();
        owners.dedup();
    }
    index
}

impl ArrayEvidence {
    pub(crate) fn new(methods: HashMap<Span, Effect>) -> Self {
        let non_rebinding_closures =
            index_closure_verdicts(methods.iter().flat_map(|(&owner, effect)| {
                effect
                    .non_rebinding_closures
                    .iter()
                    .map(move |&(span, verdict)| (owner, span, verdict))
            }));
        let obligation_free_closures =
            index_closure_verdicts(methods.iter().flat_map(|(&owner, effect)| {
                let mut certificates = HashMap::<Span, bool>::new();
                for &(span, verdict) in &effect.obligation_free_closures {
                    *certificates.entry(span).or_insert(true) &= verdict;
                }
                // The source occurrence inventory also includes contexts
                // with absent or older serialized demand evidence.
                effect
                    .non_rebinding_closures
                    .iter()
                    .map(move |&(span, complete)| {
                        (
                            owner,
                            span,
                            complete && certificates.get(&span).copied().unwrap_or(false),
                        )
                    })
            }));
        Self {
            methods,
            non_rebinding_closures,
            obligation_free_closures,
            ..Default::default()
        }
    }

    /// The evidence of the next revision of the same retained check.
    pub(crate) fn revise(&self, methods: HashMap<Span, Effect>) -> Self {
        Self {
            anchors: self.anchors.clone(),
            reads: Rc::clone(&self.reads),
            ..Self::new(methods)
        }
    }

    /// Tell a retained check where the bodies it reads belong.
    pub(crate) fn retain(&self, anchors: &Rc<RefCell<Anchors>>) {
        self.anchors.replace(Some(Rc::clone(anchors)));
    }

    pub(crate) fn anchors(&self) -> Option<Rc<RefCell<Anchors>>> {
        self.anchors.borrow().clone()
    }

    pub(crate) fn reads(&self) -> std::cell::Ref<'_, Reads> {
        self.reads.borrow()
    }

    pub(crate) fn reads_mut(&self) -> std::cell::RefMut<'_, Reads> {
        self.reads.borrow_mut()
    }

    /// Whether a body was checked without knowing its declaration.
    pub(crate) fn take_unanchored(&self) -> bool {
        self.unanchored.take()
    }

    pub(crate) fn get(&self, declaration: Span) -> Option<&Effect> {
        self.methods.get(&declaration)
    }

    pub(crate) fn declares(&self, declaration: Span) -> bool {
        self.methods.contains_key(&declaration)
    }

    /// Identify the body about to be checked at `current`.
    pub(crate) fn reader(&self, body: BodyId, current: Span) -> Reader {
        let cold = Anchor {
            key: current,
            base: current,
        };
        let anchor = match &*self.anchors.borrow() {
            None => cold,
            Some(anchors) => anchors.borrow().anchor(body).unwrap_or_else(|| {
                self.unanchored.set(true);
                cold
            }),
        };
        Reader { anchor, current }
    }

    fn record(&self, fact: Fact, reader: Option<Span>) {
        let mut reads = self.reads.borrow_mut();
        reads.insert(fact, reader);
        if let Some(reader) = reader
            && self.anchors.borrow().is_some()
        {
            reads.recent.insert((fact, reader));
        }
    }

    pub(crate) fn read(&self, declaration: Span, reader: Option<Span>) -> Option<&Effect> {
        self.record(Fact::Method(declaration), reader);
        self.get(declaration)
    }

    /// What a body may assume. `parameters` tells whether it has any.
    pub(crate) fn contract(&self, reader: &Reader, parameters: bool) -> BodyContract {
        let key = reader.anchor.key;
        self.record(Fact::Contract(key), Some(key));
        if parameters {
            self.record(Fact::Demand(key), Some(key));
        }
        self.get(key).map(BodyContract::of).unwrap_or_default()
    }

    /// The callables every caller passes to `declaration`.
    pub(crate) fn inputs(
        &self,
        declaration: Span,
        reader: Option<Span>,
    ) -> Option<&BTreeMap<usize, Vec<CallableInput>>> {
        self.record(Fact::Inputs(declaration), reader);
        self.get(declaration).map(|effect| &effect.callbacks)
    }

    /// Whether two tables answer a fact with the same words. Locations are
    /// compared as they are.
    pub(crate) fn answers_alike(&self, other: &Self, fact: Fact) -> bool {
        match fact {
            Fact::Method(key) => {
                let (old, new) = (self.get(key), other.get(key));
                old == new || old.map(for_callers) == new.map(for_callers)
            }
            Fact::Contract(key) => {
                let of = |table: &Self| {
                    let contract = table.get(key).map(BodyContract::of);
                    contract.map(|c| (c.invokes, c.publication))
                };
                of(self) == of(other)
            }
            Fact::Demand(key) => {
                let of = |effect: &Effect| effect.local_capability_demand.clone();
                self.get(key).map(of) == other.get(key).map(of)
            }
            Fact::Inputs(key) => {
                self.get(key).map(|e| &e.callbacks) == other.get(key).map(|e| &e.callbacks)
            }
            Fact::Closure(key) => self.closure_verdicts(key) == other.closure_verdicts(key),
        }
    }

    /// The located part of an answer, for a comparison across revisions.
    pub(crate) fn located(&self, fact: Fact) -> Option<Effect> {
        match fact {
            Fact::Method(key) => self.get(key).map(for_callers),
            Fact::Inputs(key) => self.get(key).map(|effect| Effect {
                callbacks: effect.callbacks.clone(),
                ..Default::default()
            }),
            Fact::Contract(_) | Fact::Demand(_) | Fact::Closure(_) => None,
        }
    }

    pub(crate) fn non_rebinding(&self, lambda: Span, reader: Option<&Reader>) -> Verdict<'_> {
        self.verdict(&self.non_rebinding_closures, lambda, reader)
    }

    pub(crate) fn obligation_free(&self, lambda: Span, reader: Option<&Reader>) -> Verdict<'_> {
        self.verdict(&self.obligation_free_closures, lambda, reader)
    }

    fn verdict<'a>(
        &'a self,
        verdicts: &'a Verdicts,
        lambda: Span,
        reader: Option<&Reader>,
    ) -> Verdict<'a> {
        let lambda = Reader::locate(reader, lambda);
        self.record(Fact::Closure(lambda), reader.map(|r| r.anchor.key));
        verdicts
            .get(&lambda)
            .map(|(verdict, owners)| (*verdict, owners.as_slice()))
    }

    /// Both verdicts about one lambda, without the contexts that gave them.
    fn closure_verdicts(&self, lambda: Span) -> [Option<bool>; 2] {
        [&self.non_rebinding_closures, &self.obligation_free_closures]
            .map(|index| index.get(&lambda).map(|(verdict, _)| *verdict))
    }
}

/// The verdict about a lambda and the declarations that contributed to it.
pub(crate) type Verdict<'a> = Option<(bool, &'a [Span])>;
