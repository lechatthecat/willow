//! Import usage is a contribution of each checked function. Declaration,
//! template and non-editable uses keep a permanent vote in this revision.
use super::*;
use std::collections::HashSet;

#[derive(Debug, Default)]
pub(crate) struct ImportUses {
    bodies: HashMap<FunctionId, HashSet<String>>,
    counts: HashMap<String, usize>,
}

impl ImportUses {
    pub(super) fn take_body(&mut self, id: FunctionId) -> HashSet<String> {
        self.bodies.remove(&id).unwrap_or_default()
    }
    pub(crate) fn record(&mut self, id: FunctionId, names: HashSet<String>) {
        if !names.is_empty() {
            self.bodies.insert(id, names);
        }
    }
    // Type annotations are collected after checking bodies. Lazily index
    // source ranges only for units with an imported type annotation.
    pub(crate) fn annotation(
        &mut self,
        program: &Program,
        editable: &mut Option<Vec<(Span, FunctionId)>>,
        span: Span,
        name: &str,
        fixed: &mut HashSet<String>,
    ) {
        let functions = editable.get_or_insert_with(|| {
            let mut functions = Vec::new();
            for item in &program.items {
                match item {
                    Item::Function(f) => functions.push((f.body.span, FunctionId::free(&f.name))),
                    Item::Interface(i) => {
                        for m in &i.methods {
                            if let Some(b) = &m.default_body {
                                functions.push((
                                    b.span,
                                    crate::semantic::type_checker::interface_default_effect_id(
                                        &i.name, &m.name,
                                    ),
                                ));
                            }
                        }
                    }
                    Item::Class(c) => {
                        let owner = crate::semantic::ids::TypeId::local(&c.name);
                        functions.extend(
                            c.constructors
                                .iter()
                                .map(|ctor| (ctor.body.span, FunctionId::method(owner, "init"))),
                        );
                        functions.extend(
                            c.methods
                                .iter()
                                .filter(|m| !m.is_interface_default)
                                .map(|m| (m.body.span, FunctionId::method(owner, &m.name))),
                        );
                    }
                    _ => {}
                }
            }
            functions.sort_by_key(|(s, _)| (s.file_id.0, s.start));
            functions
        });
        let end = functions
            .partition_point(|(s, _)| (s.file_id.0, s.start) <= (span.file_id.0, span.start));
        let names =
            if let Some(&(_, id)) = functions[..end].last().filter(|(s, _)| s.contains(span)) {
                self.bodies.entry(id).or_default()
            } else {
                fixed
            };
        if !names.contains(name) {
            names.insert(name.to_owned());
        }
    }

    pub(crate) fn finish(&mut self, fixed: &mut HashSet<String>) {
        for name in fixed.iter() {
            self.counts.insert(name.clone(), 1);
        }
        for names in self.bodies.values() {
            for name in names {
                *self.counts.entry(name.clone()).or_default() += 1;
                fixed.insert(name.clone());
            }
        }
    }
    pub(crate) fn empty(&self) -> bool {
        self.counts.is_empty()
    }

    // A late failure can expose the successful import-checking phase.
    // Compute its changes against the accepted counts without mutating them.
    // Net the votes before deciding visibility. Moving the last use
    // between two edited owners must neither add nor remove a warning.
    pub(super) fn preview_many(
        &self,
        updates: &[(FunctionId, HashSet<String>)],
        index: &source::SourceIndex,
        changes: &mut ImportWarnings,
    ) {
        let mut delta = HashMap::<&String, isize>::new();
        for (id, names) in updates {
            for name in self.bodies.get(id).into_iter().flatten() {
                *delta.entry(name).or_default() -= 1;
            }
            for name in names {
                *delta.entry(name).or_default() += 1;
            }
        }
        for (name, change) in delta {
            let count = self.counts.get(name).copied().unwrap_or_default() as isize;
            if change == 0 {
                continue;
            }
            if let Some(import) = index.import(name) {
                if count == 0 {
                    changes.remove.insert(import.span);
                } else if count + change == 0 {
                    changes
                        .add
                        .push(TypeChecker::unused_import_warning(import, name));
                }
            }
        }
    }

    fn replace(&mut self, id: FunctionId, names: HashSet<String>) {
        let old = self.bodies.remove(&id).unwrap_or_default();
        for name in old.difference(&names) {
            let count = self
                .counts
                .get_mut(name)
                .expect("recorded import contribution");
            *count -= 1;
            if *count == 0 {
                self.counts.remove(name);
            }
        }
        for name in names.difference(&old) {
            *self.counts.entry(name.clone()).or_default() += 1;
        }
        self.record(id, names);
    }
}

impl RetainedFrontend {
    pub(super) fn finish_imports<U>(
        &mut self,
        contributions: impl IntoIterator<Item = (UnitId, U)>,
        accepted: bool,
    ) where
        U: AsRef<[(FunctionId, HashSet<String>)]>
            + IntoIterator<Item = (FunctionId, HashSet<String>)>,
    {
        let mut uses = self.frontend.db.effects.import_uses.borrow_mut();
        let empty = ImportUses::default();
        let suppressed: HashSet<_> = if accepted {
            HashSet::new()
        } else {
            self.diagnostics
                .iter()
                .filter(|d| d.suppresses_imports(self.frontend.db.source_imports_checked))
                .map(|d| d.span.file_id)
                .collect()
        };
        for (unit, updates) in contributions {
            if suppressed.contains(&unit.file_id()) {
                continue;
            }
            let old = uses.get(&unit).unwrap_or(&empty);
            old.preview_many(
                updates.as_ref(),
                &self.sources[&unit],
                &mut self.import_warnings,
            );
            if accepted {
                for (id, names) in updates {
                    if !names.is_empty() || uses.contains_key(&unit) {
                        uses.entry(unit).or_default().replace(id, names);
                    }
                }
            }
        }
    }
}

#[derive(Default)]
pub(super) struct ImportWarnings {
    pub(super) add: Vec<Diagnostic>,
    pub(super) remove: HashSet<crate::diagnostics::Span>,
}
