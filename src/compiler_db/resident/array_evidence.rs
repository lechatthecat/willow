//! Array-method evidence of a retained check.
//!
//! The cold check solves the evidence of the whole program twice: over the
//! source templates and over the expanded program. A retained check keeps the
//! solver inputs of both tables. An edit replaces the inputs of the bodies it
//! changes and solves again, so an edited body is checked with current facts.
//! Bodies the edit does not check keep their answers. The revision is only
//! usable when every fact such a body read is unchanged, wherever it moved.
use super::*;
use crate::parser::ast::{ClassDecl, Type};
use crate::semantic::array_evidence::{Anchors, ArrayEvidence, Fact, Readers};
use crate::semantic::array_method_effects::{Effect, Raw, solve_with_dependencies};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet};

/// Evidence of an edited declaration lies outside every real line, so a moved
/// or longer body can never be mistaken for the text that follows it.
const EDITED: usize = 40;

fn edited(span: Span) -> bool {
    span.line >> EDITED != 0
}

#[cfg(test)]
mod owner_index_tests {
    use super::*;

    #[test]
    fn retiring_copies_preserves_other_owners_and_declarations() {
        for count in [1, 8, 64, 256] {
            let source: String = (0..count).map(|i| format!("fn owner{i}(){{}}")).collect();
            let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
            let (mut program, errors) = crate::parser::Parser::new(tokens).parse();
            assert!(errors.is_empty(), "{errors:?}");
            let key = callable_span(&program.items[0]);
            for item in &mut program.items {
                let Item::Function(function) = item else {
                    unreachable!()
                };
                function.span = key;
            }
            let mut anchors = Anchors::default();
            let mut table = Table::new(
                vec![(String::new(), program)],
                &HashMap::new(),
                Rc::new(ArrayEvidence::new(HashMap::new())),
                &mut anchors,
            );
            let keys = HashSet::from([key]);
            assert_eq!(table.owners(&keys).len(), count);
            let evens: HashSet<_> = (0..count)
                .step_by(2)
                .map(|i| FunctionId::free(format!("owner{i}")))
                .collect();
            let gone = table.retire(&HashMap::from([(0, evens)]), &mut anchors);
            assert_eq!(gone.is_empty(), count > 1);
            let remaining = table.owners(&keys);
            assert_eq!(remaining.len(), count / 2);
            assert_eq!(table.raws.len(), count / 2);
            assert_eq!(anchors.keys.len(), count / 2);
            assert_eq!(
                remaining
                    .iter()
                    .map(|(_, _, id)| *id)
                    .collect::<HashSet<_>>(),
                (1..count)
                    .step_by(2)
                    .map(|i| FunctionId::free(format!("owner{i}")))
                    .collect(),
            );
            let rest = remaining.into_iter().map(|(_, _, id)| id).collect();
            table.retire(&HashMap::from([(0, rest)]), &mut anchors);
            assert!(table.owners(&keys).is_empty());
            assert!(table.bodies.is_empty());
            assert!(table.raws.is_empty());
            assert!(anchors.keys.is_empty());
        }
    }
}

/// One executable declaration, with its identity in the solver.
struct Body<'a> {
    key: Span,
    id: FunctionId,
    block: &'a crate::parser::ast::Block,
    /// Checked for every instance or receiver instead of once.
    template: bool,
}

/// Executable declarations in the order of the solver.
fn each_body(items: &[Item], mut visit: impl FnMut(Body<'_>)) {
    for item in items {
        match item {
            Item::Effect(_) => {}
            Item::Function(f) => visit(Body {
                key: f.span,
                id: FunctionId::free(&f.name),
                block: &f.body,
                template: !f.type_params.is_empty(),
            }),
            Item::Class(c) => {
                let class = crate::semantic::ids::TypeId::local(&c.name);
                let generic = !c.type_params.is_empty();
                for method in &c.methods {
                    visit(Body {
                        key: method.span,
                        id: FunctionId::method(class, &method.name),
                        block: &method.body,
                        template: generic || !method.type_params.is_empty(),
                    });
                }
                for init in &c.constructors {
                    visit(Body {
                        key: init.span,
                        id: FunctionId::method(class, "init"),
                        block: &init.body,
                        template: generic,
                    });
                }
            }
            Item::Interface(i) => {
                for method in &i.methods {
                    if let Some(block) = &method.default_body {
                        visit(Body {
                            key: method.span,
                            id: crate::semantic::type_checker::interface_default_effect_id(
                                &i.name,
                                &method.name,
                            ),
                            block,
                            template: true,
                        });
                    }
                }
            }
            Item::Enum(_) => {}
        }
    }
}

/// One solved table and the inputs that produced it.
struct Table {
    /// Declarations without bodies, by the unit's checking order.
    programs: Vec<(String, Program)>,
    raws: HashMap<BodyId, Raw>,
    /// Bodies by declaration: instances and default copies share one.
    bodies: HashMap<Span, Vec<BodyId>>,
    owners: HashMap<Span, Vec<(usize, FunctionId)>>,
    /// Declarations of this table that are checked abstractly.
    templates: HashSet<Span>,
    evidence: Rc<ArrayEvidence>,
}

/// What an edit replaced in one table.
struct Before {
    evidence: Rc<ArrayEvidence>,
    raws: Vec<(BodyId, Option<Raw>)>,
    /// Bodies added to a declaration, and shells added to a unit or replaced.
    bodies: Vec<Span>,
    shells: Vec<(usize, Option<(usize, Item)>)>,
}

impl Table {
    fn new(
        programs: Vec<(String, Program)>,
        recorded: &HashMap<BodyId, Raw>,
        evidence: Rc<ArrayEvidence>,
        anchors: &mut Anchors,
    ) -> Self {
        let mut raws = HashMap::new();
        let mut bodies = HashMap::<_, Vec<_>>::new();
        let mut owners = HashMap::<_, Vec<_>>::new();
        let mut templates = HashSet::new();
        for (unit, (_, program)) in programs.iter().enumerate() {
            each_body(&program.items, |body| {
                let id = body.block.id;
                bodies.entry(body.key).or_default().push(id);
                owners.entry(body.key).or_default().push((unit, body.id));
                anchors.keys.insert(id, body.key);
                if body.template {
                    templates.insert(body.key);
                }
                let raw = recorded.get(&id).cloned();
                raws.insert(id, raw.unwrap_or_else(|| Raw::collect(body.block)));
            });
        }
        Self {
            programs,
            raws,
            bodies,
            owners,
            templates,
            evidence,
        }
    }

    fn checkpoint(&self) -> Before {
        Before {
            evidence: Rc::clone(&self.evidence),
            raws: Vec::new(),
            bodies: Vec::new(),
            shells: Vec::new(),
        }
    }

    fn restore(&mut self, before: Before) {
        self.evidence = before.evidence;
        for (body, raw) in before.raws.into_iter().rev() {
            match raw {
                Some(raw) => self.raws.insert(body, raw),
                None => self.raws.remove(&body),
            };
        }
        for key in before.bodies.into_iter().rev() {
            let bodies = self.bodies.get_mut(&key).expect("staged array body");
            bodies.pop();
            if bodies.is_empty() {
                self.bodies.remove(&key);
            }
            let owners = self.owners.get_mut(&key).expect("staged array owner");
            owners.pop();
            if owners.is_empty() {
                self.owners.remove(&key);
            }
        }
        for (unit, old) in before.shells.into_iter().rev() {
            let items = &mut self.programs[unit].1.items;
            match old {
                Some((slot, item)) => items[slot] = item,
                None => drop(items.pop()),
            }
        }
    }

    /// Replace the inputs of one declaration. A default copy that no edited
    /// item covers follows the copy whose old input was the same.
    fn replace(
        &mut self,
        key: Span,
        new: &HashMap<BodyId, Raw>,
        before: &mut Before,
    ) -> Result<()> {
        let bodies = &self.bodies[&key];
        let mut copies = Vec::new();
        for body in bodies {
            if new.contains_key(body) {
                continue;
            }
            let old = self.raws.get(body);
            let source = bodies
                .iter()
                .find(|peer| new.contains_key(peer) && self.raws.get(peer) == old)
                .ok_or_else(|| topology_change("array evidence of an uncovered copy"))?;
            copies.push((*body, new[source].clone()));
        }
        for (body, raw) in new.iter().map(|(b, r)| (*b, r.clone())).chain(copies) {
            before.raws.push((body, self.raws.insert(body, raw)));
        }
        Ok(())
    }

    /// Inputs of bodies that did not exist before.
    fn add(&mut self, new: HashMap<BodyId, Raw>, before: &mut Before) {
        for (body, raw) in new {
            before.raws.push((body, self.raws.insert(body, raw)));
        }
    }

    /// Drop instances that no body uses any more, and return the
    /// declarations without any other body. Their inputs can only have made
    /// answers more careful, so the next solve may notice.
    fn retire(
        &mut self,
        instances: &HashMap<usize, HashSet<FunctionId>>,
        anchors: &mut Anchors,
    ) -> Vec<Span> {
        let mut dropped = Vec::new();
        for (&unit, ids) in instances {
            let items = &mut self.programs[unit].1.items;
            let mut keep = |id, key, body| {
                let keep = !ids.contains(&id);
                if !keep {
                    dropped.push((key, body));
                }
                keep
            };
            items.retain_mut(|item| match item {
                Item::Effect(_) => true,
                Item::Function(f) => keep(FunctionId::free(&f.name), f.span, f.body.id),
                Item::Class(c) => {
                    let class = crate::semantic::ids::TypeId::local(&c.name);
                    c.methods.retain(|method| {
                        let id = FunctionId::method(class, &method.name);
                        keep(id, method.span, method.body.id)
                    });
                    c.constructors.retain(|init| {
                        let id = FunctionId::method(class, "init");
                        keep(id, init.span, init.body.id)
                    });
                    true
                }
                Item::Interface(_) | Item::Enum(_) => true,
            });
        }
        let mut gone = Vec::new();
        let mut retired = HashMap::<_, HashSet<_>>::new();
        for (key, body) in dropped {
            self.raws.remove(&body);
            anchors.keys.remove(&body);
            retired.entry(key).or_default().insert(body);
        }
        for (key, retired) in retired {
            if let Some(owners) = self.owners.get_mut(&key) {
                owners.retain(|(unit, id)| instances.get(unit).is_none_or(|ids| !ids.contains(id)));
                if owners.is_empty() {
                    self.owners.remove(&key);
                }
            }
            if let Some(bodies) = self.bodies.get_mut(&key) {
                bodies.retain(|body| !retired.contains(body));
                if bodies.is_empty() {
                    self.bodies.remove(&key);
                    gone.push(key);
                }
            }
        }
        gone
    }

    /// The checked bodies of some declarations, by the index of their unit.
    fn owners(&self, keys: &HashSet<Span>) -> Vec<(Span, usize, FunctionId)> {
        let mut owners = Vec::new();
        if keys.is_empty() {
            return owners;
        }
        for &key in keys {
            for &(unit, id) in self.owners.get(&key).into_iter().flatten() {
                owners.push((key, unit, id));
            }
        }
        owners
    }

    /// Solve the current inputs and return the evidence they replace.
    fn solve(&mut self, dependencies: &Dependencies) -> Rc<ArrayEvidence> {
        let inventory: Vec<_> = self
            .programs
            .iter()
            .map(|(name, program)| (name.as_str(), program))
            .collect();
        #[cfg(test)]
        SOLVES.set(SOLVES.get() + 1);
        let methods = solve_with_dependencies(&inventory, &self.raws, Some(dependencies));
        let next = Rc::new(self.evidence.revise(methods));
        std::mem::replace(&mut self.evidence, next)
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static SOLVES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Default)]
struct PhaseReads {
    /// Declarations scheduled for this phase; publish only after completion.
    checked: HashSet<Span>,
    /// Readers whose current-phase evidence has not been acknowledged.
    stale: HashSet<Span>,
}

struct Undo {
    source: Option<Before>,
    concrete: Before,
    anchors: Anchors,
    source_reads: PhaseReads,
    concrete_reads: PhaseReads,
    /// Source templates that must be checked before this revision is usable.
    pending_source: HashSet<Span>,
    /// Declarations of which the edit does not name every body.
    partial: HashSet<Span>,
    /// Declarations whose input changed, with their former and new bases.
    moved: HashMap<Span, (Span, Span)>,
    /// Declarations whose expanded input was replaced as well.
    expanded: HashSet<Span>,
}

struct Tables {
    /// Absent when no unit needs a source precheck.
    source: Option<Table>,
    concrete: Table,
    anchors: Rc<RefCell<Anchors>>,
    /// Evidence coordinates are never used twice, so an answer about an older
    /// text cannot look like one about the current text.
    slots: usize,
    undo: Option<Undo>,
}

pub(super) struct Index(RefCell<Tables>);

/// Positions relative to the edited declarations that contain them. Two
/// revisions agree when equal positions stay equal.
struct Positions {
    edited: HashMap<usize, Span>,
    original: BTreeMap<(crate::diagnostics::FileId, usize), (usize, Span)>,
    seen: RefCell<HashMap<Span, usize>>,
}

impl Positions {
    fn new(bases: impl Iterator<Item = (Span, Span)>) -> Self {
        let mut positions = Self {
            edited: HashMap::new(),
            original: BTreeMap::new(),
            seen: Default::default(),
        };
        for (key, base) in bases {
            if edited(base) {
                positions.edited.insert(base.line >> EDITED, key);
            } else {
                positions
                    .original
                    .insert((base.file_id, base.start), (base.end, key));
            }
        }
        positions
    }

    fn owner(&self, span: Span) -> Option<Span> {
        if edited(span) {
            return self.edited.get(&(span.line >> EDITED)).copied();
        }
        let (_, &(end, key)) = self
            .original
            .range(..=(span.file_id, span.start))
            .next_back()?;
        // The declaration's own span is its identity in every revision.
        (key.file_id == span.file_id && span.end <= end && span != key).then_some(key)
    }

    fn map(&self, span: Span) -> Option<Span> {
        let Some(key) = self.owner(span) else {
            return Some(span);
        };
        let mut seen = self.seen.borrow_mut();
        let next = seen.len();
        Some(Span {
            file_id: crate::diagnostics::FileId(u32::MAX),
            start: *seen.entry(span).or_insert(next),
            end: 0,
            line: key.start,
            col: key.file_id.0 as usize,
        })
    }

    fn fingerprint(&self, effects: impl Iterator<Item = Option<Effect>>) -> serde_json::Value {
        crate::semantic::array_method_effects::returns::located_fingerprint(effects, &|span| {
            self.map(span)
        })
    }
}

/// Declarations outside `checked` that read an answer the new table changed.
fn stale(
    old: &ArrayEvidence,
    new: &ArrayEvidence,
    moved: &HashMap<Span, (Span, Span)>,
    checked: &HashSet<Span>,
) -> Result<HashSet<Span>> {
    let reads = old.reads();
    let outside = |readers: &Readers| {
        readers
            .iter()
            .any(|reader| reader.is_none_or(|key| !checked.contains(&key)))
    };
    let mut located = Vec::new();
    let mut changed = Vec::new();
    for (&fact, readers) in &reads.facts {
        if old.answers_alike(new, fact) || !outside(readers) {
            continue;
        }
        match (old.located(fact), new.located(fact)) {
            (Some(before), Some(after)) => located.push((fact, before, after)),
            _ => changed.push(fact),
        }
    }
    located.sort_by_key(|(fact, ..)| *fact);
    let before = || Positions::new(moved.iter().map(|(&key, &(base, _))| (key, base)));
    let after = || Positions::new(moved.iter().map(|(&key, &(_, base))| (key, base)));
    let agree = |answers: &[&(Fact, Effect, Effect)]| {
        let old = answers.iter().map(|(_, old, _)| Some(old.clone()));
        let new = answers.iter().map(|(_, _, new)| Some(new.clone()));
        before().fingerprint(old) == after().fingerprint(new)
    };
    if !agree(&located.iter().collect::<Vec<_>>()) {
        let (same, different): (Vec<_>, Vec<_>) =
            located.iter().partition(|&answer| agree(&[answer]));
        changed.extend(different.iter().map(|(fact, ..)| *fact));
        // Each answer kept its shape, but they may not mean the same places.
        if !agree(&same) {
            changed.extend(same.iter().map(|(fact, ..)| *fact));
        }
    }
    let mut stale = HashSet::new();
    for fact in changed {
        for reader in &reads.facts[&fact] {
            // A replayed query has no body that could be checked again.
            let key = reader
                .ok_or_else(|| topology_change("array method evidence has no recorded reader"))?;
            if !checked.contains(&key) {
                stale.insert(key);
            }
        }
    }
    Ok(stale)
}

/// A new instance of a generic class, without its methods.
fn receiver(
    member: &ClassDecl,
    template: &ClassDecl,
    bindings: &HashMap<String, Type>,
) -> Result<ClassDecl> {
    if !template.implements.is_empty() || template.base_class.is_some() {
        // Its inherited bodies are only known to a cold expansion.
        return Err(topology_change("array evidence of a new receiver"));
    }
    let mut class = crate::semantic::type_checker::generics::class_signature(template);
    class.name.clone_from(&member.name);
    class.type_params.clear();
    class.bounds.clear();
    class.methods.clear();
    class.constructors.clear();
    let mut item = Item::Class(class);
    crate::semantic::type_checker::generics::substitute_item(&mut item, bindings);
    let Item::Class(class) = item else {
        unreachable!()
    };
    Ok(class)
}

/// The solver input of one callable, in the coordinates of `base`.
fn raw(item: &Item, base: Span) -> Result<Raw> {
    let program = Program::single_item(item.clone());
    let moved = source::move_owner(&program, callable_span(item), base)
        .context("array evidence of a declaration")?;
    Ok(Raw::collect(callable_block(&moved)))
}

type Dependencies = crate::compiler_db::dependencies::ModuleDependencies;

impl Tables {
    fn key(&self, body: BodyId) -> Option<Span> {
        self.anchors.borrow().keys.get(&body).copied()
    }

    /// Give an edited declaration coordinates no other text can have.
    fn relocate(&mut self, key: Span, current: Span) -> Result<Span> {
        self.slots += 1;
        if self.slots >> (usize::BITS as usize - EDITED) != 0 {
            return Err(topology_change("array evidence coordinates are used up"));
        }
        let base = Span {
            end: key.start + (current.end - current.start),
            line: key.line + (self.slots << EDITED),
            ..key
        };
        let old = self.anchors.borrow().base(key);
        self.anchors.borrow_mut().bases.insert(key, base);
        let undo = self.undo.as_mut().expect("staged array evidence");
        undo.moved.insert(key, (old, base));
        Ok(base)
    }

    /// Queue the readers of every answer that the new evidence changed.
    fn supersede(
        old: &ArrayEvidence,
        new: &ArrayEvidence,
        moved: &HashMap<Span, (Span, Span)>,
        phase: &mut PhaseReads,
    ) -> Result<()> {
        let stale = stale(old, new, moved, &phase.checked)?;
        phase.checked.extend(&stale);
        phase.stale.extend(stale);
        Ok(())
    }

    fn stage_source(
        &mut self,
        edits: Vec<(Span, &Item)>,
        dependencies: &Dependencies,
    ) -> Result<()> {
        let mut changed = false;
        for (key, item) in edits {
            let Some(bodies) = self
                .source
                .as_ref()
                .and_then(|source| source.bodies.get(&key))
                .cloned()
            else {
                continue;
            };
            let base = self.anchors.borrow().base(key);
            let same = raw(item, base)?;
            let source = self.source.as_ref().expect("source evidence");
            if bodies.iter().all(|body| source.raws[body] == same) {
                continue;
            }
            let next = raw(item, self.relocate(key, callable_span(item))?)?;
            let raws = bodies.iter().map(|&body| (body, next.clone())).collect();
            let undo = self.undo.as_mut().expect("staged array evidence");
            self.source.as_mut().expect("source evidence").replace(
                key,
                &raws,
                undo.source.as_mut().expect("source checkpoint"),
            )?;
            changed = true;
        }
        if changed {
            let source = self.source.as_mut().expect("source evidence");
            let old = source.solve(dependencies);
            let undo = self.undo.as_mut().expect("staged array evidence");
            Self::supersede(&old, &source.evidence, &undo.moved, &mut undo.source_reads)?;
            undo.pending_source.extend(
                undo.source_reads
                    .stale
                    .iter()
                    .filter(|key| source.templates.contains(key))
                    .copied(),
            );
        }
        Ok(())
    }

    /// Declare an instance the edit adds to `unit`.
    fn declare(
        &mut self,
        unit: usize,
        key: Span,
        item: &Item,
        receivers: &HashMap<String, templates::Receiver>,
    ) -> Result<()> {
        let body = instance_key(item).1;
        let undo = &mut self.undo.as_mut().expect("staged array evidence").concrete;
        let items = &mut self.concrete.programs[unit].1.items;
        let declared = items.iter().position(|old| match (old, item) {
            (Item::Function(old), Item::Function(new)) => old.name == new.name,
            (Item::Class(old), Item::Class(new)) => old.name == new.name,
            _ => false,
        });
        match item {
            Item::Function(f) => {
                if declared.is_none() {
                    let mut shell = f.clone();
                    shell.body.stmts = Vec::new();
                    shell.span = key;
                    items.push(Item::Function(shell));
                    undo.shells.push((unit, None));
                }
            }
            Item::Class(member) => {
                let mut class = match declared {
                    Some(slot) => {
                        let Item::Class(class) = &items[slot] else {
                            unreachable!()
                        };
                        class.clone()
                    }
                    None => {
                        let (template, bindings) = receivers
                            .get(&member.name)
                            .ok_or_else(|| topology_change("array evidence of a new receiver"))?;
                        receiver(member, template, bindings)?
                    }
                };
                let mut member = member.clone();
                let (span, block) = member.member_mut();
                *span = key;
                block.stmts = Vec::new();
                class.methods.append(&mut member.methods);
                class.constructors.append(&mut member.constructors);
                match declared {
                    Some(slot) => {
                        let old = std::mem::replace(&mut items[slot], Item::Class(class));
                        undo.shells.push((unit, Some((slot, old))));
                    }
                    None => {
                        items.push(Item::Class(class));
                        undo.shells.push((unit, None));
                    }
                }
            }
            _ => return Err(topology_change("array evidence of a new receiver")),
        }
        self.concrete.bodies.entry(key).or_default().push(body);
        self.concrete
            .owners
            .entry(key)
            .or_default()
            .push((unit, instance_key(item).0));
        undo.bodies.push(key);
        Ok(())
    }

    fn stage_concrete(
        &mut self,
        edits: &[(usize, &Program, &HashMap<String, templates::Receiver>)],
        dependencies: &Dependencies,
    ) -> Result<bool> {
        let mut groups = Vec::<(Span, Vec<&Item>)>::new();
        let mut slots = HashMap::new();
        let mut changed = false;
        for &(unit, program, receivers) in edits {
            for item in &program.items {
                let body = instance_key(item).1;
                let key = self
                    .key(body)
                    .ok_or_else(|| topology_change("array evidence of an unknown declaration"))?;
                let known = self.concrete.bodies.get(&key);
                if !known.is_some_and(|bodies| bodies.contains(&body)) {
                    self.declare(unit, key, item, receivers)?;
                    changed = true;
                }
                let slot = *slots.entry(key).or_insert_with(|| {
                    groups.push((key, Vec::new()));
                    groups.len() - 1
                });
                groups[slot].1.push(item);
            }
        }
        for (key, items) in groups {
            let undo = self.undo.as_mut().expect("staged array evidence");
            undo.expanded.insert(key);
            let named: HashSet<_> = items.iter().map(|item| instance_key(item).1).collect();
            if !self.concrete.bodies[&key]
                .iter()
                .all(|body| named.contains(body))
            {
                undo.partial.insert(key);
            }
            let mut base = self.anchors.borrow().base(key);
            let mut moved = undo.moved.contains_key(&key);
            if !moved {
                let mut same = true;
                for item in &items {
                    let old = self.concrete.raws.get(&instance_key(item).1);
                    same &= match old {
                        Some(old) => *old == raw(item, base)?,
                        None => true,
                    };
                }
                if !same {
                    if self
                        .source
                        .as_ref()
                        .is_some_and(|source| source.bodies.contains_key(&key))
                    {
                        // The precheck of this declaration would differ too.
                        return Err(topology_change("array evidence of an expanded copy"));
                    }
                    base = self.relocate(key, callable_span(items[0]))?;
                    moved = true;
                }
            }
            let mut raws = HashMap::new();
            for item in items {
                let body = instance_key(item).1;
                if !moved && self.concrete.raws.contains_key(&body) {
                    continue;
                }
                let next = raw(item, base)?;
                if raws
                    .insert(body, next.clone())
                    .is_some_and(|raw| raw != next)
                {
                    return Err(topology_change("array evidence of instances in one body"));
                }
            }
            if raws.is_empty() {
                continue;
            }
            changed = true;
            let undo = self.undo.as_mut().expect("staged array evidence");
            if moved {
                self.concrete.replace(key, &raws, &mut undo.concrete)?;
            } else {
                self.concrete.add(raws, &mut undo.concrete);
            }
        }
        if changed {
            let old = self.concrete.solve(dependencies);
            let undo = self.undo.as_mut().expect("staged array evidence");
            // Every instance is checked again, so no template is excluded.
            Self::supersede(
                &old,
                &self.concrete.evidence,
                &undo.moved,
                &mut undo.concrete_reads,
            )?;
        }
        Ok(changed)
    }

    /// An ordinary declaration is only checked with the expanded evidence. A
    /// cold check also reads the source evidence, so both must agree.
    fn settle_source_reads(&self, undo: &Undo) -> Result<()> {
        let Some(source) = &self.source else {
            return Ok(());
        };
        let mut reads = source.evidence.reads_mut();
        let prechecked: HashSet<_> = reads.recent.iter().map(|(_, reader)| *reader).collect();
        let positions = Positions::new(std::iter::empty());
        let print = |effect| positions.fingerprint(std::iter::once(effect));
        let concrete = &self.concrete.evidence;
        for &(fact, reader) in &concrete.reads().recent {
            if prechecked.contains(&reader)
                || source.templates.contains(&reader)
                || !undo.source_reads.checked.contains(&reader) && reads.contains(fact, reader)
            {
                continue;
            }
            // Both tables give a declaration the same coordinates.
            if !source.evidence.answers_alike(concrete, fact)
                && (source.evidence.located(fact).is_none()
                    || print(source.evidence.located(fact)) != print(concrete.located(fact)))
            {
                return Err(topology_change("array evidence of a source declaration"));
            }
            reads.insert(fact, Some(reader));
            reads.recent.insert((fact, reader));
        }
        Ok(())
    }

    /// Whether evidence that `span` may come from still has its location.
    /// Answers about unedited text keep the coordinates of the first capture.
    fn locates(
        &self,
        span: Span,
        current: &dyn Fn(usize, &FunctionId, Span) -> Option<Span>,
    ) -> bool {
        if edited(span) {
            return false;
        }
        let owners: HashSet<_> = self
            .concrete
            .bodies
            .keys()
            .filter(|key| key.contains(span))
            .copied()
            .collect();
        let mut settled = owners.clone();
        for (key, unit, id) in self.concrete.owners(&owners) {
            if current(unit, &id, key)
                .is_some_and(|now| (now.start, now.line, now.col) == (key.start, key.line, key.col))
            {
                settled.remove(&key);
            }
        }
        settled.is_empty()
    }
}

/// Name the declarations of bodies about to be checked. The copy for an
/// instance has a body of its own, but its evidence is the declaration's.
pub(super) fn anchor(
    anchors: &RefCell<Anchors>,
    sources: &HashMap<UnitId, source::SourceIndex>,
    items: &[Item],
) {
    let mut anchors = anchors.borrow_mut();
    each_body(items, |body| {
        let unit = crate::module::ModuleId(body.key.file_id.0);
        if !anchors.keys.contains_key(&body.block.id)
            && let Some(key) = sources.get(&unit).and_then(|s| s.captured(body.id))
        {
            anchors.name(body.block.id, key);
        }
    });
}

impl Index {
    /// Keep the declarations and evidence of an accepted cold check. Must run
    /// before the provider syntax is released.
    pub(super) fn capture(frontend: &mut Frontend) -> Result<Self> {
        let artifacts = frontend
            .module_graph
            .artifacts
            .as_mut()
            .context("retained source artifacts")?;
        let recorded = artifacts.take_array_methods();
        let source = artifacts.source_arrays.take();
        let declarations = |program: &mut Program| Program {
            interaction_syntax: false,
            items: std::mem::take(&mut program.items),
            imports: std::mem::take(&mut program.imports),
            module: program.module.clone(),
            instantiation_types: Vec::new(),
            type_uses: Vec::new(),
        };
        let programs = frontend
            .module_graph
            .files
            .iter_mut()
            .map(|m| (m.identity_path().to_string(), declarations(&mut m.program)))
            .collect::<Vec<_>>()
            .into_iter()
            .chain([(String::new(), declarations(&mut frontend.program))])
            .collect();
        let mut anchors = Anchors::default();
        let evidence = frontend.db.field_writes.arrays();
        let concrete = Table::new(programs, &recorded, evidence, &mut anchors);
        let source = source
            .map(|source| Table::new(source.programs, &recorded, source.evidence, &mut anchors));
        let anchors = Rc::new(RefCell::new(anchors));
        for table in source.iter().chain([&concrete]) {
            table.evidence.retain(&anchors);
        }
        Ok(Self(RefCell::new(Tables {
            source,
            concrete,
            anchors,
            slots: 0,
            undo: None,
        })))
    }

    /// See `anchor`.
    pub(super) fn anchor(&self, sources: &HashMap<UnitId, source::SourceIndex>, program: &Program) {
        anchor(&self.0.borrow().anchors, sources, &program.items);
    }

    /// The evidence a source declaration is checked with before expansion.
    pub(super) fn precheck(&self, checker: &mut TypeChecker) {
        if let Some(source) = &self.0.borrow().source {
            checker.use_array_evidence(Rc::clone(&source.evidence));
        }
    }
}

impl RetainedFrontend {
    /// Replace the inputs of the edited source declarations, before any of
    /// them is checked.
    pub(super) fn stage_source_arrays(&self, owners: &[(UnitId, source::Edit)]) -> Result<()> {
        let tables = &mut *self.arrays.0.borrow_mut();
        let mut undo = Undo {
            source: tables.source.as_ref().map(Table::checkpoint),
            concrete: tables.concrete.checkpoint(),
            anchors: tables.anchors.borrow().clone(),
            source_reads: PhaseReads::default(),
            concrete_reads: PhaseReads::default(),
            pending_source: HashSet::new(),
            partial: HashSet::new(),
            moved: HashMap::new(),
            expanded: HashSet::new(),
        };
        for table in tables.source.iter().chain([&tables.concrete]) {
            table.evidence.reads_mut().begin();
            table.evidence.take_unanchored();
        }
        let mut edits = Vec::new();
        for (unit, edit) in owners {
            let item = &edit.program.items[0];
            let index = &self.sources[unit];
            let key = index
                .captured(index.source_id(edit))
                .ok_or_else(|| topology_change("array evidence of an unknown declaration"))?;
            undo.source_reads.checked.insert(key);
            undo.concrete_reads.checked.insert(key);
            edits.push((key, item));
        }
        tables.undo = Some(undo);
        tables.stage_source(edits, self.frontend.db.dependencies())
    }

    /// Snapshot source readers whose evidence changed, without consuming their
    /// obligation. The abstract checker acknowledges only completed owners.
    pub(super) fn pending_source_arrays(&self) -> Result<HashMap<UnitId, HashSet<FunctionId>>> {
        let tables = self.arrays.0.borrow();
        let undo = tables.undo.as_ref().context("staged source evidence")?;
        let units = self.units();
        let mut readers: HashMap<UnitId, HashSet<FunctionId>> = HashMap::new();
        for key in &undo.pending_source {
            let owners = tables
                .source
                .as_ref()
                .context("source evidence")?
                .owners
                .get(key)
                .context("array source reader identity")?;
            for &(unit, id) in owners {
                readers.entry(units[unit]).or_default().insert(id);
            }
        }
        Ok(readers)
    }

    pub(super) fn acknowledge_source_arrays(
        &self,
        checked: &HashSet<(UnitId, FunctionId)>,
    ) -> Result<()> {
        let tables = &mut *self.arrays.0.borrow_mut();
        let units = self.units();
        let completed: Vec<_> = tables
            .undo
            .as_ref()
            .context("staged source evidence")?
            .source_reads
            .stale
            .iter()
            .filter(|key| {
                tables
                    .source
                    .as_ref()
                    .and_then(|table| table.owners.get(key))
                    .is_some_and(|owners| {
                        owners
                            .iter()
                            .all(|&(unit, id)| checked.contains(&(units[unit], id)))
                    })
            })
            .copied()
            .collect();
        let undo = tables.undo.as_mut().expect("staged source evidence");
        for key in completed {
            undo.pending_source.remove(&key);
            undo.source_reads.stale.remove(&key);
        }
        Ok(())
    }

    /// Replace the inputs of the edited expanded declarations. Returns the
    /// other bodies that read a changed answer and need another check.
    pub(super) fn stage_arrays<'a>(
        &self,
        edits: impl Iterator<Item = (UnitId, &'a source::Edit)>,
    ) -> Result<Vec<(UnitId, FunctionId)>> {
        let mut programs = Vec::new();
        for (unit, edit) in edits {
            programs.push((self.unit_order[&unit], &edit.program, &edit.receivers));
            for foreign in &edit.foreign {
                programs.push((
                    self.unit_order[&foreign.unit],
                    &foreign.program,
                    &foreign.receivers,
                ));
            }
        }
        for (_, program, _) in &programs {
            self.arrays.anchor(&self.sources, program);
        }
        let tables = &mut *self.arrays.0.borrow_mut();
        if tables.stage_concrete(&programs, self.frontend.db.dependencies())? {
            let evidence = Rc::clone(&tables.concrete.evidence);
            self.frontend.db.field_writes.set_arrays(evidence);
        }
        let undo = tables.undo.as_mut().expect("staged array evidence");
        let stale = undo
            .source_reads
            .stale
            .union(&undo.concrete_reads.stale)
            .copied()
            .collect::<HashSet<_>>();
        if stale.is_empty() {
            return Ok(Vec::new());
        }
        let units = self.units();
        Ok(tables
            .concrete
            .owners(&stale)
            .into_iter()
            .map(|(_, unit, id)| (units[unit], id))
            .collect())
    }

    /// A queued reader is complete only after every concrete copy was checked.
    /// The source obligation also requires agreement with the concrete answers.
    pub(super) fn acknowledge_concrete_arrays(
        &self,
        completed: &HashSet<(UnitId, FunctionId)>,
    ) -> Result<()> {
        let tables = &mut *self.arrays.0.borrow_mut();
        let undo = tables.undo.as_ref().context("staged array evidence")?;
        let pending: HashSet<_> = undo
            .source_reads
            .stale
            .union(&undo.concrete_reads.stale)
            .copied()
            .collect();
        let units = self.units();
        let mut checked = HashSet::new();
        let mut missing = HashSet::new();
        for (key, unit, id) in tables.concrete.owners(&pending) {
            if completed.contains(&(units[unit], id)) {
                checked.insert(key);
            } else {
                missing.insert(key);
            }
        }
        checked.retain(|key| !missing.contains(key));
        tables.settle_source_reads(undo)?;
        let undo = tables.undo.as_mut().expect("staged array evidence");
        for key in checked {
            undo.concrete_reads.checked.insert(key);
            undo.concrete_reads.stale.remove(&key);
            // Source templates must run their own abstract checker.
            if !undo.pending_source.contains(&key) {
                undo.source_reads.checked.insert(key);
                undo.source_reads.stale.remove(&key);
            }
        }
        Ok(())
    }

    /// Units by their checking order.
    fn units(&self) -> Vec<UnitId> {
        let mut units: Vec<_> = self.unit_order.iter().map(|(&u, &i)| (i, u)).collect();
        units.sort_unstable();
        units.into_iter().map(|(_, unit)| unit).collect()
    }

    /// Whether the checks of this revision may stand for a cold check.
    pub(super) fn arrays_settled(&self) -> Result<()> {
        let tables = &*self.arrays.0.borrow();
        let Some(undo) = &tables.undo else {
            return Ok(());
        };
        let mut unknown = tables.concrete.evidence.take_unanchored();
        if let Some(source) = &tables.source {
            unknown |= source.evidence.take_unanchored();
        }
        if unknown {
            return Err(topology_change("array evidence of an unknown body"));
        }
        if !undo.pending_source.is_empty() {
            return Err(topology_change(
                "array evidence of an unchecked source template",
            ));
        }
        if !undo.source_reads.stale.is_empty() || !undo.concrete_reads.stale.is_empty() {
            return Err(topology_change("array method readers were not rechecked"));
        }
        let units = std::cell::OnceCell::new();
        let current = |unit: usize, id: &FunctionId, key: Span| {
            let unit = units.get_or_init(|| self.units())[unit];
            if unit.file_id() != key.file_id {
                return None;
            }
            let mut span = self.sources.get(&unit)?.span(*id)?;
            match self.shift.filter(|_| self.shifts.is_empty()) {
                Some(shift) if shift.file == span.file_id => shift.relocate(&mut span),
                Some(_) => {}
                None => self.shifts.relocate(&mut span),
            }
            Some(span)
        };
        let diagnostics = self
            .diagnostics
            .iter()
            .flat_map(|batch| &batch.items)
            .chain(&self.proof_errors);
        for diagnostic in diagnostics {
            // Syntax labels already belong to the checked revision. Only an
            // explicit callee witness can still carry array-evidence coordinates.
            let mut spans = (diagnostic.labels.iter().map(|label| label.span))
                .chain(diagnostic.fix_suggestions.iter().map(|fix| fix.span))
                .chain(diagnostic.cause.iter().map(|cause| cause.span))
                .chain(diagnostic.task_loan_origin)
                .chain(diagnostic.array_evidence_witness);
            let located = !spans.any(edited)
                && diagnostic
                    .array_evidence_witness
                    .is_none_or(|span| tables.locates(span, &current));
            if !located {
                return Err(topology_change("array diagnostic of a revised program"));
            }
        }
        if self.rejected.is_none()
            && undo
                .moved
                .keys()
                .any(|key| !undo.expanded.contains(key) && tables.concrete.bodies.contains_key(key))
        {
            return Err(topology_change("array evidence of an unexpanded edit"));
        }
        tables.settle_source_reads(undo)
    }

    pub(super) fn accept_arrays(&self) {
        let tables = &mut *self.arrays.0.borrow_mut();
        let Some(undo) = tables.undo.take() else {
            return;
        };
        let mut anchors = tables.anchors.borrow_mut();
        let mut retired = HashMap::<_, HashSet<_>>::new();
        for &(unit, id) in &self.retired_instances {
            retired
                .entry(self.unit_order[&unit])
                .or_default()
                .insert(id);
        }
        let gone = tables.concrete.retire(&retired, &mut anchors);
        for body in std::mem::take(&mut anchors.provisional) {
            let known = |table: &Table| table.raws.contains_key(&body);
            if !known(&tables.concrete) && !tables.source.as_ref().is_some_and(known) {
                anchors.keys.remove(&body);
            }
        }
        for (table, phase) in tables
            .source
            .iter()
            .map(|table| (table, &undo.source_reads))
            .chain([(&tables.concrete, &undo.concrete_reads)])
        {
            let mut reads = table.evidence.reads_mut();
            for &reader in &phase.checked {
                let live = anchors.base(reader).line >> EDITED;
                reads.supersede(reader, |fact| {
                    // Another body of the declaration may still read it, but
                    // not a lambda of a former text.
                    undo.partial.contains(&reader)
                        && !matches!(fact, Fact::Closure(span)
                            if edited(span) && span.line >> EDITED != live)
                });
            }
        }
        let mut reads = tables.concrete.evidence.reads_mut();
        for reader in gone {
            reads.supersede(reader, |_| false);
        }
    }

    /// Return to the evidence of the last accepted revision.
    pub(super) fn restore_arrays(&self) {
        let tables = &mut *self.arrays.0.borrow_mut();
        let Some(undo) = tables.undo.take() else {
            return;
        };
        if let (Some(source), Some(before)) = (&mut tables.source, undo.source) {
            source.restore(before);
        }
        tables.concrete.restore(undo.concrete);
        tables.anchors.replace(undo.anchors);
        for table in tables.source.iter().chain([&tables.concrete]) {
            table.evidence.reads_mut().abandon();
        }
        self.frontend
            .db
            .field_writes
            .set_arrays(Rc::clone(&tables.concrete.evidence));
    }
}
