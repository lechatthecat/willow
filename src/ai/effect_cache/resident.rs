//! Stable declaration-domain metadata for projecting a changed body. The cold
//! producer builds this once; a projection borrows it without replaying units.
use super::*;
use std::sync::Arc;

#[derive(Default)]
struct Inventory {
    roots: Vec<(UnitId, FunctionId)>,
    lexical: Vec<(FunctionId, String, (UnitId, FunctionId), usize)>,
}
struct CurrentProjection {
    members: HashMap<String, crate::compiler_db::effects::projection::Facts>,
    source: Arc<crate::compiler_db::effects::projection::Facts>,
    by_id: HashMap<
        String,
        crate::semantic::effects::EffectSummary<crate::compiler_db::effects::EffectWitness>,
    >,
}

pub(crate) struct Domain {
    current_projection: std::cell::RefCell<Option<CurrentProjection>>,
    // Keep the implementation key. Its imported target is named in
    // consumer scope, but the location belongs to the declaration unit.
    pub(crate) injected: HashMap<String, (UnitId, FunctionId)>,
    pub(crate) joins: std::collections::HashSet<String>,
    pub(in crate::ai) paths: Arc<HashMap<UnitId, String>>,
    pub(crate) units: HashMap<String, UnitId>,
    pub(in crate::ai) namespaces: Arc<HashMap<String, UnitId>>,
    pub(in crate::ai) bundled: std::collections::HashSet<UnitId>,
    pub(in crate::ai) modules: HashMap<String, ModuleEvidence>,
    // Receiver declarations with no constructor body are terminal evidence.
    // A partial snapshot has no reason to scan the provider's declarations.
    pub(crate) flows: FlowOrigins,
    bodyless: HashMap<(UnitId, TypeId), bool>,
    // An expression's byte position is part of the public lambda ID. Keep
    // a private lexical slot for replacing that ID after length changes.
    lexical: HashMap<FunctionId, String>,
    anchors: HashMap<String, (FunctionId, usize)>,
    buckets: HashMap<String, Vec<String>>,
    bucket_uses: HashMap<String, usize>,
    children: HashMap<(UnitId, FunctionId), Vec<FunctionId>>,
    instances: HashMap<(UnitId, FunctionId), String>,
    source_edges: HashMap<String, Vec<String>>,
    pub(in crate::ai) compiler: String,
    pub(in crate::ai) compatibility: String,
    pub(in crate::ai) workspace: String,
}
pub(crate) struct RegionSources<'a> {
    pub(in crate::ai) domain: &'a Domain,
    pub(in crate::ai) programs: HashMap<UnitId, &'a Program>,
    pub(in crate::ai) source: &'a dyn RegionSource,
}
pub(crate) trait RegionSource {
    fn slice(&self, unit: UnitId, path: &Path) -> Option<SourceSlice<'_>>;
}
#[derive(Clone, Copy)]
pub(crate) struct SourceSlice<'a> {
    pub(crate) text: &'a str,
    pub(crate) text_origin: usize,
    pub(crate) fingerprint: &'a str,
}
// All active specializations contribute to one source-level projection.
// Retire its lexical children together, even when the concrete owner changes.
use crate::semantic::ids::source_callable as lexical_owner;
fn register_declaration(
    unit: UnitId,
    item: &Item,
    instances: &mut HashMap<(UnitId, FunctionId), String>,
    bodyless: &mut HashMap<(UnitId, TypeId), bool>,
) {
    use crate::semantic::ids::specialization_name;
    let mut register = |id| {
        instances.insert((unit, id), lexical_owner(id).to_string());
    };
    match item {
        Item::Function(f) if !specialization_name(&f.name).is_empty() => {
            register(FunctionId::free(&f.name))
        }
        Item::Class(c) => {
            let ty = TypeId::local(&c.name);
            let init = FunctionId::method(ty, "init");
            let generic = !specialization_name(&c.name).is_empty();
            if !c.constructors.is_empty() {
                if generic {
                    register(init);
                }
                bodyless.remove(&(unit, ty));
            } else if !instances.contains_key(&(unit, init)) {
                bodyless.insert((unit, ty), false);
            }
            if generic {
                for m in &c.methods {
                    let id = FunctionId::method(ty, &m.name);
                    instances.insert((unit, id), lexical_owner(id).to_string());
                }
            }
        }
        Item::Enum(e) => {
            bodyless.insert((unit, TypeId::local(&e.name)), true);
        }
        _ => {}
    }
}
impl Snapshot {
    pub(crate) fn retained_domain(
        &self,
        frontend: &crate::Frontend,
        entry: &Path,
        flows: FlowOrigins,
    ) -> Result<Domain> {
        let mut paths = HashMap::from([(UnitId::ENTRY, entry.to_string_lossy().into_owned())]);
        let mut namespaces = HashMap::new();
        let mut bundled = std::collections::HashSet::new();
        for module in &frontend.module_graph.files {
            paths.insert(
                module.id,
                source_path(&module.path)?.to_string_lossy().into_owned(),
            );
            namespaces.insert(module.identity_path().to_owned(), module.id);
            if module.is_bundled() {
                bundled.insert(module.id);
            }
        }
        let mut bodyless = HashMap::new();
        let mut owners = HashMap::new();
        let lambdas = self
            .functions
            .iter()
            .any(|f| f.synthetic_kind == crate::qualified_name::SyntheticKind::Lambda);
        let mut instances = HashMap::new();
        for (unit, program) in std::iter::once((UnitId::ENTRY, &frontend.program)).chain(
            frontend
                .module_graph
                .files
                .iter()
                .map(|m| (m.id, &m.program)),
        ) {
            for item in &program.items {
                if lambdas {
                    match item {
                        Item::Function(f) => {
                            owners.insert(f.body.id, (FunctionId::free(&f.name), f.span.start));
                        }
                        Item::Interface(i) => {
                            for m in &i.methods {
                                if let Some(b) = &m.default_body {
                                    owners.insert(b.id,(crate::semantic::type_checker::interface_default_effect_id(&i.name,&m.name),m.span.start));
                                }
                            }
                        }
                        Item::Class(c) => {
                            for m in &c.methods {
                                owners.insert(
                                    m.body.id,
                                    (
                                        FunctionId::method(TypeId::local(&c.name), &m.name),
                                        m.span.start,
                                    ),
                                );
                            }
                        }
                        _ => {}
                    }
                }
                register_declaration(unit, item, &mut instances, &mut bodyless);
            }
        }
        let mut lexical = HashMap::new();
        let mut children = HashMap::<_, Vec<_>>::new();
        let mut bucket_uses = HashMap::new();
        let mut anchors = HashMap::new();
        let mut buckets = HashMap::<String, Vec<String>>::new();
        for f in &self.functions {
            if f.synthetic_kind == crate::qualified_name::SyntheticKind::Lambda
                && let Some(id) = f.body_id
            {
                let key = FunctionId::lambda(id);
                lexical.insert(key, f.id.clone());
                if let Some(&anchor) = owners.get(&frontend.db.bodies().root_body(id)) {
                    let anchor = (lexical_owner(anchor.0), anchor.1);
                    anchors.insert(f.id.clone(), anchor);
                    if let Some((unit, _)) = frontend.db.bodies().owner(id) {
                        children.entry((unit, anchor.0)).or_default().push(key);
                    }
                }
            }
            for bucket in f
                .callees
                .iter()
                .filter(|k| k.starts_with("$indirect-arity:"))
            {
                buckets
                    .entry(f.id.clone())
                    .or_default()
                    .push(bucket.clone());
                *bucket_uses.entry(bucket.clone()).or_default() += 1;
            }
        }
        let mut source_edges = HashMap::new();
        for f in &self.functions {
            if f.unresolved.iter().any(|reason|matches!(reason,unresolved::UnresolvedReason::Target(name) if name==generics::UNINSTANTIATED)) && !f.callees.is_empty(){
                source_edges.insert(f.id.clone(),f.callees.clone());
            }
        }
        let injected = frontend
            .db
            .effects
            .methods
            .borrow()
            .injected
            .keys()
            .map(|&(unit, id)| (node_id(&paths[&unit], &id.to_string()), (unit, id)))
            .collect();
        let joins = frontend
            .db
            .effects
            .methods
            .borrow()
            .joins
            .iter()
            .filter(|(_, targets)| !targets.is_empty())
            .map(|(&(unit, id), _)| node_id(&paths[&unit], &id.to_string()))
            .collect();
        Ok(Domain {
            current_projection: Default::default(),
            injected,
            joins,
            flows,
            source_edges,
            bodyless,
            lexical,
            buckets,
            children,
            bucket_uses,
            anchors,
            instances,
            units: paths
                .iter()
                .map(|(unit, path)| (path.clone(), *unit))
                .collect(),
            paths: Arc::new(paths),
            namespaces: Arc::new(namespaces),
            bundled,
            modules: self
                .semantic
                .modules
                .iter()
                .map(|module| {
                    (
                        module.path.clone(),
                        ModuleEvidence {
                            path: module.path.clone(),
                            identity: module.identity.clone(),
                            dependencies: Vec::new(),
                        },
                    )
                })
                .collect(),
            compiler: self.compiler.clone(),
            compatibility: self.compatibility.clone(),
            workspace: self.workspace.clone(),
        })
    }
}

impl RegionSources<'_> {
    pub(in crate::ai) fn attach_packages(
        &self,
        captured: &HashMap<UnitId, CapturedUnit>,
        functions: &mut [Function],
        semantic: &mut SemanticFacts,
    ) {
        if self.domain.modules.is_empty() {
            return;
        }
        let mut paths = std::collections::BTreeSet::new();
        paths.insert(self.domain.paths[&UnitId::ENTRY].as_str());
        paths.extend(functions.iter().map(|function| function.module.as_str()));
        let entry = self.domain.paths[&UnitId::ENTRY].as_str();
        for path in std::iter::once(entry).chain(paths.into_iter().filter(|path| *path != entry)) {
            if let Some(module) = self.domain.modules.get(path) {
                semantic.modules.push(module.clone());
            }
        }
        let paths: HashMap<_, _> = captured
            .keys()
            .map(|unit| (*unit, self.domain.paths[unit].clone()))
            .collect();
        packages::attach_identities(&paths, captured, functions, semantic);
    }
}

pub(crate) fn install_evidence(
    capture: &mut CapturedUnit,
    id: FunctionId,
    seed: &crate::semantic::effects::EffectSummary<crate::compiler_db::effects::EffectWitness>,
    summary: &crate::semantic::effects::EffectSummary<crate::compiler_db::effects::EffectWitness>,
) {
    let bits = capture.own_effects.get(&id).copied().unwrap_or_default();
    capture.direct.insert(
        id,
        bits | seed.effects().intersection(RuntimeEffects::ALL).bits(),
    );
    let local = capture.semantic.witnesses.remove(&id).unwrap_or_default();
    crate::ai::capture_compiler_effects(capture, Some(summary), id, Some(seed));
    // Keep the operation-level refinements added by the syntax
    // walk after seed capture (await types, builtin sites, etc.).
    let solved = capture.semantic.witnesses.entry(id).or_default();
    for fact in local {
        if fact.effect == RuntimeEffects::NO_PREEMPT_REGION.bits() {
            continue;
        }
        if let Some(slot) = solved.iter_mut().find(|item| item.effect == fact.effect) {
            *slot = fact;
        } else {
            solved.push(fact);
        }
    }
    // The ordinary syntax walk orders mixed capability and compiler facts.
    solved.sort_by_key(|fact| fact.effect);
}

impl Resident {
    pub(crate) fn refresh_source(&mut self, path: &Path, fingerprint: &str) -> Result<()> {
        self.revision
            .update(path.to_str().context("source path")?, fingerprint)?;
        self.header.revision = self.revision.value()?;
        Ok(())
    }
}
impl Domain {
    pub(crate) fn anchor(&self, key: &str) -> Option<(FunctionId, usize)> {
        self.anchors.get(key).copied()
    }
    pub(crate) fn path(&self, unit: UnitId) -> &Path {
        Path::new(&self.paths[&unit])
    }
    fn prepare_patch(
        &mut self,
        records: &mut Resident,
        snapshot: Snapshot,
        inventory: Inventory,
        ids: &mut std::collections::HashSet<String>,
    ) -> Result<Resident> {
        let Inventory { roots, lexical } = inventory;
        let old_children = roots
            .iter()
            .flat_map(|owner| self.children.get(owner).into_iter().flatten())
            .filter_map(|id| self.lexical.get(id).cloned());
        let mut replaced: std::collections::HashSet<_> = old_children.collect();
        replaced.extend(ids.iter().cloned());
        let mut buckets = HashMap::<String, Vec<String>>::new();
        for f in &snapshot.functions {
            if !ids.contains(&f.id) {
                continue;
            }
            for key in f
                .callees
                .iter()
                .filter(|k| k.starts_with("$indirect-arity:"))
            {
                buckets.entry(f.id.clone()).or_default().push(key.clone());
            }
        }
        ids.extend(buckets.values().flatten().cloned());
        let Some(patch) = Resident::project(snapshot, Some(&records.selectors), Some(ids))? else {
            anyhow::bail!("unsupported retained effects projection");
        };
        ensure!(
            ids.iter().all(|id| patch.functions.contains_key(id)),
            "missing effect projection"
        );
        // Flow buckets are content addressed and may have other readers.
        // Retire their dense slots only after the final edge disappears.
        let mut retired = Vec::new();
        for id in replaced {
            self.remove_buckets(&id, &mut retired);
        }
        for key in buckets.values().flatten() {
            *self.bucket_uses.entry(key.clone()).or_default() += 1;
        }
        self.buckets.extend(buckets);
        for body in roots
            .into_iter()
            .flat_map(|owner| self.children.remove(&owner).into_iter().flatten())
        {
            if let Some(old) = self.lexical.remove(&body) {
                self.anchors.remove(&old);
                retired.push(old);
            }
        }
        for (body, key, owner, origin) in lexical {
            self.children.entry(owner).or_default().push(body);
            self.anchors.insert(key.clone(), (owner.1, origin));
            self.lexical.insert(body, key);
        }
        for key in retired {
            if !ids.contains(&key)
                && let Some(slot) = records.functions.remove(&key)
            {
                records.shards[slot] = None;
                records.free_slots.push(slot);
            }
        }
        Ok(patch)
    }
    fn remove_buckets(&mut self, id: &str, retired: &mut Vec<String>) {
        for key in self.buckets.remove(id).into_iter().flatten() {
            let count = self
                .bucket_uses
                .get_mut(&key)
                .expect("flow bucket reference");
            *count -= 1;
            if *count == 0 {
                self.bucket_uses.remove(&key);
                self.flows.lexical.remove(&key);
                retired.push(key);
            }
        }
    }
    pub(crate) fn retire_instance(
        &mut self,
        records: &mut Resident,
        unit: UnitId,
        id: FunctionId,
        last: bool,
        receiver_retired: bool,
    ) -> Result<()> {
        if receiver_retired && let Some(ty) = id.owner_type() {
            self.bodyless.remove(&(unit, ty));
        }
        let key = self.id(unit, id);
        self.instances.remove(&(unit, id));
        if last {
            let mut retired = Vec::new();
            self.remove_buckets(&key, &mut retired);
            for body in self
                .children
                .remove(&(unit, lexical_owner(id)))
                .into_iter()
                .flatten()
            {
                if let Some(child) = self.lexical.remove(&body) {
                    self.anchors.remove(&child);
                    self.remove_buckets(&child, &mut retired);
                    retired.push(child);
                }
            }
            for retired in retired {
                if let Some(slot) = records.functions.remove(&retired) {
                    records.shards[slot] = None;
                    records.free_slots.push(slot);
                }
            }
            if records.constructors.contains_key(&key) {
                if let Some(slot) = records.functions.remove(&key) {
                    records.shards[slot] = None;
                    records.free_slots.push(slot);
                }
                return Ok(());
            }
            // The source selector remains addressable without a concrete
            // instance, but it no longer carries any solved evidence.
            let slot = *records
                .functions
                .get(&key)
                .context("missing specialization slot")?;
            let record = records.shards[slot]
                .as_ref()
                .context("missing specialization")?;
            let mut shard: Shard = record.payload.decode()?;
            if let Some(edges) = self.source_edges.get(&key) {
                shard.function.callees.clone_from(edges);
            } else {
                shard.function.callees.retain(|id| {
                    records
                        .functions
                        .get(id)
                        .and_then(|&slot| records.shards[slot].as_ref())
                        .and_then(|r| r.target().ok().map(|t| t.function))
                        .is_some_and(|f| !f.synthetic)
                });
            }
            shard.function.unknown = true;
            shard.function.runtime_effects = RuntimeEffects::ALL.bits();
            shard.function.unresolved = vec![generics::UNINSTANTIATED.into()];
            shard.requires_context = false;
            shard.judged = None;
            shard.current_judged = None;
            shard.current_revision = None;
            shard.complete = None;
            shard.witnesses = None;
            shard.compiler = None;
            shard.panic = None;
            shard.calls.clear();
            shard.unresolved.clear();
            records.shards[slot] = Some(Record::new(shard)?);
        }
        Ok(())
    }
    fn restore_symbols(
        records: &Resident,
        snapshot: &mut Snapshot,
        generic: &std::collections::HashSet<String>,
        read: &std::cell::Cell<usize>,
    ) -> Result<()> {
        if !generic.is_empty() {
            // The source signature is immutable across body edits. A scoped
            // snapshot only sees concrete declarations, so supply the
            // canonical source symbol from the original merged record.
            snapshot
                .semantic
                .symbols
                .retain(|symbol| !generic.contains(&symbol.id));
            for f in &snapshot.functions {
                if !generic.contains(&f.id) {
                    continue;
                }
                let Some(&slot) = records.functions.get(&f.id) else {
                    continue;
                };
                let payload = &records.shards[slot]
                    .as_ref()
                    .context("vacant slot")?
                    .payload;
                read.set(read.get() + payload.len());
                let mut prior = payload.decode::<Shard>()?;
                if let (Some(old), Some(new)) = (
                    prior.function.locations.first().cloned(),
                    f.locations.first(),
                ) {
                    prior.relocate(&old, new);
                }
                if let Some(mut symbol) = prior.symbol {
                    if let Some((name, is_static)) = prior.method {
                        symbol.source_name = Some(name);
                        symbol.details.is_static = is_static;
                    }
                    snapshot.semantic.symbols.push(symbol);
                }
            }
        }
        Ok(())
    }
    pub(in crate::ai) fn instance_dispatch(
        &self,
        unit: UnitId,
        method: FunctionId,
        key: &str,
    ) -> Option<crate::ai::dispatch::Class> {
        let source = self.instances.get(&(unit, method))?;
        let (name, member) = source.rsplit_once("::")?;
        Some(crate::ai::dispatch::Class {
            key: key.to_owned(),
            base: None,
            module: self.paths[&unit].clone(),
            name: name.to_owned(),
            methods: vec![(member.to_owned(), self.id(unit, method))],
        })
    }
    // A declaration fragment does not see the full recursive component.
    // Use solved equations for every captured owner, including methods and
    // lexical children. A joint fragment can cover several components.
    fn restore_components(
        frontend: &crate::Frontend,
        unit: UnitId,
        capture: &mut CapturedUnit,
    ) -> Result<std::collections::HashSet<usize>> {
        let effects = &frontend.db.effects;
        let recursive: Vec<_> = capture
            .declarations
            .keys()
            .copied()
            .filter(|&id| effects.is_recursive(unit, id))
            .collect();
        let mut ranks = std::collections::HashSet::new();
        for id in recursive {
            ranks.insert(
                effects
                    .component_rank(unit, id)
                    .context("recursive component")?,
            );
            let seed = effects.effect_seed(unit, id).context("recursive seed")?;
            let summary = effects
                .effect_evidence(unit, id)
                .context("recursive summary")?;
            install_evidence(capture, id, &seed, &summary);
        }
        Ok(ranks)
    }

    pub(crate) fn publish(
        &mut self,
        records: &mut Resident,
        frontend: &crate::Frontend,
        unit: UnitId,
        program: &Program,
        mut capture: CapturedUnit,
        source: &dyn RegionSource,
    ) -> Result<()> {
        for item in &program.items {
            // Ordinary receiver shells can omit their constructor. Their
            // declaration was indexed in full and remains frozen.
            if !matches!(item, Item::Class(c) if crate::semantic::ids::specialization_name(&c.name).is_empty())
            {
                register_declaration(unit, item, &mut self.instances, &mut self.bodyless);
            }
        }
        let recursive = Self::restore_components(frontend, unit, &mut capture)?;
        let mut ids = std::collections::HashSet::new();
        let mut inventory = Inventory::default();
        let mut sources = HashMap::<UnitId, generics::Source>::new();
        let mut generic = std::collections::HashSet::new();
        for &id in capture.declarations.keys() {
            let key = if let Some(name) = capture.lambda_names.get(&id) {
                let owner = capture.lambda_owners[&id];
                let origin = capture.declarations[&owner][0].0.start;
                let key = if let Some(parent) = self.instances.get(&(unit, owner)) {
                    let (span, body) = capture.declarations[&id][0];
                    let projected = crate::ai::lambda_name(parent, span.start, span.end);
                    let key = node_id(&self.paths[&unit], &projected);
                    sources.entry(unit).or_default().callables.insert(
                        span,
                        (
                            projected,
                            body,
                            crate::qualified_name::SyntheticKind::Lambda,
                        ),
                    );
                    key
                } else {
                    node_id(&self.paths[&unit], name)
                };
                inventory
                    .lexical
                    .push((id, key.clone(), (unit, lexical_owner(owner)), origin));
                key
            } else {
                inventory.roots.push((unit, lexical_owner(id)));
                let key = self.id(unit, id);
                if self.instances.contains_key(&(unit, id)) {
                    generic.insert(key.clone());
                }
                key
            };
            ids.insert(key);
        }
        let scope = RegionSources {
            domain: self,
            programs: HashMap::from([(unit, program)]),
            source,
        };
        let read = std::cell::Cell::new(0);
        let fixed = std::cell::RefCell::new(std::collections::HashSet::new());
        let target_by_id = |key: &str| {
            let shard = records.shards[*records.functions.get(key)?].as_ref()?;
            if shard.boundary.is_none() {
                read.set(read.get() + shard.payload.len());
            }
            let Target {
                function: mut target,
                resolved,
            } = shard.target().ok()?;
            // The projection deliberately omits outgoing boundary edges.
            // A synthetic terminal here is already resolved by the owner.
            if target.synthetic {
                fixed.borrow_mut().insert(key.to_owned());
            }
            // A later edit of one implementation changes what a union reaches
            // without republishing its callers. The caller keeps the edge; the
            // query closes it over the implementations it then selects.
            if resolved
                && (target.synthetic_kind == crate::qualified_name::SyntheticKind::Dispatch
                    || self.joins.contains(key))
            {
                target.runtime_effects = 0;
                target.unknown = false;
            }
            Some(target)
        };
        let bodyless = |unit, target: FunctionId| {
            crate::ai::constructor_effects(
                *self.bodyless.get(&(unit, target.owner_type()?))?,
                target,
            )
        };
        let lookup = |provider, id| {
            let mut target = target_by_id(&self.id(provider, id))?;
            // Dependencies publish first. Their source-level bounds include
            // operations (e.g. object allocation) absent from codegen facts.
            // Only peers inside the same SCC can still have an old boundary.
            if provider == unit
                && !recursive.is_empty()
                && frontend
                    .db
                    .effects
                    .component_rank(provider, id)
                    .is_some_and(|rank| recursive.contains(&rank))
                && let Some(cap) = frontend.db.effects.effect_capabilities(provider, id)
            {
                target.runtime_effects = cap.runtime.intersection(RuntimeEffects::ALL).bits();
            }
            Some(target)
        };
        *frontend.db.effects.analysis.borrow_mut() = Some(HashMap::from([(unit, capture)]));

        let flows = std::cell::RefCell::default();
        let mut snapshot = snapshot_with_boundary(
            frontend,
            Path::new(&self.paths[&UnitId::ENTRY]),
            "",
            None,
            SnapshotBoundary {
                scoped: Some(&scope),
                flow_origins: Some(&flows),
                generics: (!generic.is_empty()).then_some(&sources),
                retained: Some(&lookup),
                retained_id: Some(&target_by_id),
                fixed_ids: Some(&fixed),
                bodyless: Some(&bodyless),
                ..Default::default()
            },
        )?;
        for f in &snapshot.functions {
            if f.synthetic_kind == crate::qualified_name::SyntheticKind::Dispatch
                && !records.functions.contains_key(&f.id)
            {
                ids.insert(f.id.clone());
            }
        }
        // Boundary call targets carry locations in provider modules. Admit
        // exactly those source identities for validation, without reading the
        // provider files again or publishing them as changed sources.
        for path in snapshot
            .functions
            .iter()
            .flat_map(|function| function.locations.iter().map(|location| &location.path))
            .chain(snapshot.semantic.modules.iter().map(|module| &module.path))
        {
            if !snapshot.sources.contains_key(path) {
                let fingerprint = records
                    .revision
                    .fingerprint(path)
                    .context("missing retained source identity")?;
                snapshot
                    .sources
                    .insert(path.clone(), fingerprint.to_owned());
            }
        }
        Self::restore_symbols(records, &mut snapshot, &generic, &read)?;
        let mut patch = self.prepare_patch(records, snapshot, inventory, &mut ids)?;
        let origins = flows.into_inner();
        self.flows.lexical.extend(origins.lexical);
        self.flows.values.extend(origins.values);
        let count = ids.len();
        let mut encoded = 0;
        for id in ids {
            let slot = *records.functions.entry(id.clone()).or_insert_with(|| {
                records.free_slots.pop().unwrap_or_else(|| {
                    records.shards.push(None);
                    records.shards.len() - 1
                })
            });
            let changed = *patch
                .functions
                .get(&id)
                .context("missing changed effect record")?;
            if let Some(names) = records.omitted.remove(&id) {
                for name in names {
                    let count = records
                        .blockers
                        .get_mut(&name)
                        .expect("indexed omitted selector");
                    count.remove(&id);
                    if count.is_empty() {
                        records.blockers.remove(&name);
                    }
                }
            }
            if let Some(names) = patch.omitted.get(&id) {
                for name in names {
                    let symbols = patch
                        .blockers
                        .get_mut(name)
                        .and_then(|set| set.remove(&id))
                        .expect("indexed collision");
                    records
                        .blockers
                        .entry(name.clone())
                        .or_default()
                        .insert(id.clone(), symbols);
                }
                records.omitted.insert(id.clone(), names.clone());
            }
            encoded += patch.shards[changed]
                .as_ref()
                .context("vacant patch")?
                .payload
                .len();
            std::mem::swap(&mut records.shards[slot], &mut patch.shards[changed]);
        }
        for (path, fingerprint) in patch.revision.sources() {
            if records.revision.fingerprint(path) != Some(fingerprint) {
                records.revision.update(path, fingerprint)?;
            }
        }
        records.header.revision = records.revision.value()?;
        crate::query_stats::query_cache(|| {
            serde_json::json!({"resident_projection":{"records_published":count,"memory_bytes_read":read.get(),"memory_bytes_written":encoded,"disk_bytes_written":0}}).to_string()
        });
        Ok(())
    }
    pub(crate) fn invalidate_context(
        &self,
        records: &mut Resident,
        unit: UnitId,
        id: FunctionId,
        fingerprint: &str,
    ) -> Result<()> {
        let path = &self.paths[&unit];
        records.revision.update(path, fingerprint)?;
        records.header.revision = records.revision.value()?;
        if let Some(&slot) = records.functions.get(&self.id(unit, id)) {
            let mut shard: Shard = records.shards[slot]
                .as_ref()
                .context("vacant slot")?
                .payload
                .decode()?;
            if !shard.requires_context {
                shard.requires_context = true;
                records.shards[slot] = Some(Record::new(shard)?);
            }
        }
        Ok(())
    }
    /// A selection closes retained caller edges against this revision. Its
    /// descriptive proof must use those same current producers, even when the
    /// caller's own provider contract and source record did not change.
    pub(crate) fn refine_current_contracts(
        &self,
        snapshot: &mut Snapshot,
        queries: &crate::compiler_db::effects::EffectQueries,
    ) -> Result<()> {
        let source = queries.current_contract_effects();
        let mut cached = self.current_projection.borrow_mut();
        let cache = cached.get_or_insert_with(|| CurrentProjection {
            source: Arc::default(),
            members: HashMap::new(),
            by_id: HashMap::new(),
        });
        if !Arc::ptr_eq(&cache.source, &source) {
            let mut changed = std::collections::HashSet::new();
            for key in crate::compiler_db::effects::projection::changed_keys(&cache.source, &source)
            {
                let id = self.id(key.0, key.1);
                let members = cache.members.entry(id.clone()).or_default();
                if let Some(summary) = source.get(&key) {
                    members.insert(key, summary.clone());
                } else {
                    members.remove(&key);
                }
                changed.insert(id);
            }
            for id in changed {
                let members = &cache.members[&id];
                if members.is_empty() {
                    cache.members.remove(&id);
                    cache.by_id.remove(&id);
                    continue;
                }
                let mut projected = crate::semantic::effects::EffectSummary::default();
                for summary in members.values() {
                    for bit in crate::semantic::effects::witnessed_effects() {
                        if summary.intersects(bit) {
                            projected.add_effect(bit, summary.witness(bit));
                        }
                    }
                }
                cache.by_id.insert(id, projected);
            }
            cache.source = source;
        }
        let current = &cached.as_ref().expect("current projection installed").by_id;
        snapshot.semantic.current_judged.clear();
        for (id, &original) in &snapshot.semantic.judged {
            if let Some(projected) = current.get(id) {
                snapshot.semantic.current_judged.insert(
                    id.clone(),
                    crate::compiler_db::effects::projection::refine(original, projected),
                );
            }
        }
        // Selection leaves the payload unsealed so the checksum covers the
        // final refinement exactly once, including an empty refinement.
        snapshot.revision = snapshot.digest()?;
        Ok(())
    }

    fn id(&self, unit: UnitId, function: FunctionId) -> String {
        if function.is_lambda()
            && let Some(key) = self.lexical.get(&function)
        {
            return key.clone();
        }
        if let Some(name) = self.instances.get(&(unit, function)) {
            return node_id(&self.paths[&unit], name);
        }
        hash_serialized(&(
            self.paths.get(&unit).map(String::as_str).unwrap_or(""),
            function.to_string(),
        ))
        .expect("string identity serialization")
    }
}

/// Workspace identity depends on the checked compiler/configuration and
/// source contents. It is separate from Snapshot's complete payload checksum:
/// a selected answer does not serialize unrelated semantic records for a token.
pub(crate) struct Revision {
    domain: String,
    // Paths arrive sorted. Pack spellings and fingerprints once, with
    // offsets shared by freshness, serialization and selector reads.
    text: String,
    positions: Vec<(std::ops::Range<usize>, std::ops::Range<usize>)>,
    leaves: usize,
    tree: Vec<RevisionHash>,
}
// Keep the serialized SHA-256 spelling inline. This preserves the
// checkpoint encoding without an allocation per internal tree node.
#[derive(Clone, Copy)]
struct RevisionHash([u8; 64]);
impl RevisionHash {
    fn new(value: String) -> Self {
        Self(value.as_bytes().try_into().expect("hex SHA-256"))
    }
    fn text(&self) -> &str {
        std::str::from_utf8(&self.0).expect("hex digest")
    }
}
impl Revision {
    pub(crate) fn new(snapshot: &Snapshot) -> Result<Self> {
        let domain = hash_serialized(&(
            "workspace-inputs-v1",
            snapshot.version,
            &snapshot.compiler,
            &snapshot.compatibility,
            &snapshot.workspace,
        ))?;
        let leaves = snapshot.sources.len().max(1).next_power_of_two();
        let mut result = Self {
            domain,
            text: String::new(),
            positions: Vec::with_capacity(snapshot.sources.len()),
            leaves,
            tree: vec![RevisionHash::new(hash([])); 2 * leaves],
        };
        for (index, (path, fingerprint)) in snapshot.sources.iter().enumerate() {
            let start = result.text.len();
            result.text.push_str(path);
            let middle = result.text.len();
            result.text.push_str(fingerprint);
            result
                .positions
                .push((start..middle, middle..result.text.len()));
            result.tree[leaves + index] = RevisionHash::new(hash_serialized(&(path, fingerprint))?);
        }
        for index in (1..leaves).rev() {
            result.parent(index)?;
        }
        Ok(result)
    }
    fn parent(&mut self, index: usize) -> Result<()> {
        self.tree[index] = RevisionHash::new(hash_serialized(&(
            self.tree[index * 2].text(),
            self.tree[index * 2 + 1].text(),
        ))?);
        Ok(())
    }
    fn position(&self, path: &str) -> Option<usize> {
        self.positions
            .binary_search_by(|(name, _)| self.text[name.clone()].cmp(path))
            .ok()
    }
    pub(super) fn sources(&self) -> impl Iterator<Item = (&str, &str)> {
        self.positions
            .iter()
            .map(|(path, key)| (&self.text[path.clone()], &self.text[key.clone()]))
    }
    pub(super) fn fingerprint(&self, path: &str) -> Option<&str> {
        Some(&self.text[self.positions[self.position(path)?].1.clone()])
    }
    fn update(&mut self, path: &str, fingerprint: &str) -> Result<()> {
        let slot = self
            .position(path)
            .context("new source requires structural revision")?;
        let range = self.positions[slot].1.clone();
        ensure!(
            range.len() == fingerprint.len(),
            "incompatible source fingerprint"
        );
        self.text.replace_range(range, fingerprint);
        let mut index = self.leaves + slot;
        self.tree[index] = RevisionHash::new(hash_serialized(&(path, fingerprint))?);
        while index > 1 {
            index /= 2;
            self.parent(index)?;
        }
        Ok(())
    }
    pub(crate) fn value(&self) -> Result<String> {
        hash_serialized(&(&self.domain, self.tree[1].text()))
    }
}
