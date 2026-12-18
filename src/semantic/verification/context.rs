//! Assemble the same proof context from local and imported exports. Iterative
//! postorder emits each selected definition once, before its consumers.
use super::*;
use std::collections::HashSet;

#[derive(Default)]
pub(super) struct ProofInputs {
    prefix: Option<CachedPrefix>,
    exports: HashMap<String, Arc<modular::Export>>,
    pub definition_bytes: usize,
    pub datatype_bytes: usize,
    pub context_bytes: usize,
    pub contexts: usize,
    pub edges: usize,
}

// Within a comparison, consecutive cache hits can share the accounting
// for an identical declaration prefix. New obligations get a fresh context.
struct CachedPrefix {
    dependencies: Vec<String>,
    roots: Vec<Type>,
    prefix_bytes: usize,
}

impl ProofInputs {
    pub fn add(&mut self, export: Arc<modular::Export>) {
        self.exports.insert(export.function.name.clone(), export);
    }

    pub fn get(&self, name: &str) -> VerificationResult<&modular::Export> {
        self.exports.get(name).map(Arc::as_ref).ok_or_else(|| {
            FailureKind::Infrastructure.error(format!("missing proof dependency {name}"))
        })
    }

    pub fn begin(
        &mut self,
        solver: &mut solver::Solver,
        options: &Options,
        data: &DataTypes,
        report: &Report,
        body: &str,
        cached: bool,
    ) -> VerificationResult<bool> {
        solver.available()?;
        let owner = &report.function;
        let dependencies = &report.dependencies;
        let direct = data.roots.get(owner).map_or(&[][..], Vec::as_slice);
        // Exports and datatypes are immutable within this schedule. Account
        // for the full would-be command even when no replay is necessary.
        if cached
            && let Some(prefix) = &self.prefix
            && prefix.dependencies == *dependencies
            && prefix.roots == direct
        {
            solver.charge(prefix.prefix_bytes + body.len())?;
            return Ok(false);
        }
        self.prefix = None;
        let mut edges = dependencies.len();
        let mut pending: Vec<_> = dependencies
            .iter()
            .rev()
            .map(|name| (name, false))
            .collect();
        let mut seen = HashSet::new();
        let mut order = Vec::new();
        while let Some((name, exit)) = pending.pop() {
            if exit {
                order.push(self.get(name)?);
            } else if seen.insert(name) {
                let export = self.get(name)?;
                pending.push((name, true));
                edges += export.dependencies.len();
                pending.extend(export.dependencies.iter().rev().map(|name| (name, false)));
            }
        }
        let roots = data
            .roots
            .get(owner)
            .into_iter()
            .flatten()
            .chain(order.iter().flat_map(|e| &e.roots));
        let mut context = String::new();
        let mut generated = 0;
        let mut emitted = HashSet::new();
        let mut types = Vec::new();
        for root in roots {
            types.push((root, false));
            while let Some((ty, exit)) = types.pop() {
                // As in encoding, unsupported types may appear in unused
                // expressions. A required unsupported type fails data.check.
                if data.errors.contains_key(ty) {
                    continue;
                }
                let (cached, children) = data.fragments.get(ty).ok_or_else(|| {
                    FailureKind::Infrastructure.error("missing registered datatype definition")
                })?;
                if exit {
                    let generate = cached.get().is_none();
                    let fragment = data.fragment(ty)?;
                    if generate {
                        generated += fragment.len();
                    }
                    context.push_str(fragment);
                } else if emitted.insert(ty) {
                    types.push((ty, true));
                    edges += children.len();
                    types.extend(children.iter().rev().map(|child| (child, false)));
                }
            }
        }
        let bytes = context.len();
        for export in order {
            context += &export.definitions;
        }
        context += body;
        self.contexts += 1;
        self.edges += edges;
        self.definition_bytes += generated;
        self.datatype_bytes += bytes;
        self.context_bytes += context.len();
        let before = solver.position();
        solver.begin_proof(options, &context)?;
        if cached {
            self.prefix = Some(CachedPrefix {
                dependencies: dependencies.clone(),
                roots: direct.to_vec(),
                prefix_bytes: solver.position() - before - body.len(),
            });
        }
        Ok(true)
    }
}
