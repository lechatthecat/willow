//! Immutable canonical class layout queries with parent-first evaluation.
//! Composition is iterative; backend symbol allocation is deliberately separate.
use super::query::QueryTable;
use crate::semantic::builtin_types::BuiltinTypeId as Builtin;
use crate::semantic::{ids::TypeId, method_slots::MethodSlots};
use anyhow::Result;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    sync::Arc,
};

type Type = crate::parser::ast::Type<TypeId>;

#[derive(Clone, PartialEq, Eq, serde::Serialize)]
struct ClassLayoutDeclaration {
    base: Option<TypeId>,
    fields: Vec<(String, Type)>,
    methods: Vec<String>,
}

#[derive(Clone, PartialEq)]
struct TrackedLayout {
    fields: Arc<Vec<(String, Type)>>,
    slots: Arc<MethodSlots>,
}
impl Eq for TrackedLayout {}

/// Frozen tracing shape, shared by every allocation of one class.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GcTraceLayout {
    pub(crate) mask: u64,
    pub(crate) bitmap: Vec<u64>,
}
impl GcTraceLayout {
    pub(crate) fn from_fields(
        fields: &[(String, Type)],
        mut managed: impl FnMut(&Type) -> Result<bool>,
    ) -> Result<Self> {
        Self::from_field_slots(fields, |ty| Ok(field_slot_kind(ty, managed(ty)?, false)))
    }

    pub(crate) fn from_field_slots(
        fields: &[(String, Type)],
        mut slot: impl FnMut(&Type) -> Result<willow_abi::SlotKind>,
    ) -> Result<Self> {
        let mut result = Self {
            mask: 0,
            bitmap: Vec::new(),
        };
        let mut next_word = 1;
        for (_, ty) in fields.iter() {
            let slot = slot(ty)?;
            let word = next_word;
            next_word += slot.word_count() as usize;
            if !slot.traces_first_word() {
                continue;
            }
            // Word zero points to a static class descriptor, never a GC object.
            if word < 64 {
                result.mask |= 1 << word;
            } else {
                if result.bitmap.is_empty() {
                    result.bitmap.push(result.mask);
                }
                result.bitmap.resize(word / 64 + 1, 0);
                result.bitmap[word / 64] |= 1 << (word % 64);
            }
        }
        if !result.bitmap.is_empty() {
            result.bitmap.resize(next_word.div_ceil(64), 0);
        }
        Ok(result)
    }
}

fn field_slot_kind(ty: &Type, managed: bool, interface: bool) -> willow_abi::SlotKind {
    use willow_abi::SlotKind;
    if interface {
        SlotKind::InterfacePair
    } else if crate::semantic::builtin_types::is_scalar_pair(ty) {
        SlotKind::ScalarPair
    } else if managed {
        SlotKind::GcRef
    } else {
        SlotKind::Word
    }
}

fn field_type_id(ty: &Type) -> Option<TypeId> {
    match ty {
        Type::Named(id) | Type::Generic(id, _) => Some(*id),
        _ => None,
    }
}

/// One representation rule used by tracing queries and backend root/store lowering.
pub(crate) fn is_gc_managed(ty: &Type, named: impl FnOnce(TypeId) -> bool) -> bool {
    if crate::semantic::builtin_types::is_scalar_pair(ty) {
        return false;
    }
    match ty {
        Type::Named(name) => named(*name),
        // Every function value is a managed object (code word, then captures).
        Type::FixedArray(_, _)
        | Type::Array(_)
        | Type::String
        | Type::Fn(_, _, _)
        | Type::Closure(_, _, _) => true,
        Type::Generic(name, _) => Builtin::from_name(name.name().as_ref()) != Some(Builtin::Future),
        Type::I8
        | Type::I16
        | Type::I32
        | Type::U16
        | Type::U32
        | Type::U64
        | Type::Char
        | Type::U8
        | Type::I64
        | Type::F64
        | Type::Bool
        | Type::Void
        | Type::Reference(_, _)
        | Type::Never => false,
    }
}

struct LayoutProvider;
impl super::tracked::QueryProvider for LayoutProvider {
    fn compute(
        &self,
        table: &super::tracked::TrackedQueryTable,
        node: &super::tracked::QueryNode,
    ) -> Result<super::tracked::QueryOutcome<super::tracked::QueryValue>> {
        use super::tracked::{
            InputNode, QueryNode, QueryOutcome, QueryValue, ResultFingerprint, query_ready,
        };
        if let QueryNode::GcLayout(id) = node {
            let layout = query_ready!(table.evaluate(self, QueryNode::ClassLayout(*id)));
            let layout = layout.get::<TrackedLayout>();
            let trace = GcTraceLayout::from_field_slots(&layout.fields, |ty| {
                let (managed, interface) = match field_type_id(ty) {
                    Some(id) => *table
                        .input(&InputNode::GcNamedType(id))
                        .get::<(bool, bool)>(),
                    None => (false, false),
                };
                Ok(field_slot_kind(
                    ty,
                    is_gc_managed(ty, |_| managed),
                    interface,
                ))
            })?;
            return Ok(QueryOutcome::Ready(QueryValue::new(
                trace,
                ResultFingerprint::bytes(b"gc-trace-layout"),
            )));
        }
        if let QueryNode::InterfaceLayout(id) = node {
            return Ok(QueryOutcome::Ready(
                table.input(&InputNode::InterfaceDeclaration(*id)),
            ));
        }
        let QueryNode::ClassLayout(id) = node else {
            anyhow::bail!("unexpected layout query {node:?}")
        };
        let input = table.input(&InputNode::LayoutDeclaration(*id));
        let declaration = input.get::<ClassLayoutDeclaration>();
        let parent = if let Some(id) = declaration.base {
            Some(query_ready!(
                table.evaluate(self, QueryNode::ClassLayout(id))
            ))
        } else {
            None
        };
        let parent = parent.as_ref().map(|v| v.get::<TrackedLayout>());
        let mut fields = parent.map(|p| (*p.fields).clone()).unwrap_or_default();
        let mut names: HashSet<_> = fields.iter().map(|(name, _)| name.clone()).collect();
        for (name, ty) in &declaration.fields {
            if names.insert(name.clone()) {
                fields.push((name.clone(), ty.clone()));
            }
        }
        let mut slots = parent.map(|p| (*p.slots).clone()).unwrap_or_default();
        for name in &declaration.methods {
            slots.insert(name);
        }
        let fingerprint = ResultFingerprint::bytes(&serde_json::to_vec(&(&fields, &slots))?);
        let result = TrackedLayout {
            fields: Arc::new(fields),
            slots: Arc::new(slots),
        };
        Ok(QueryOutcome::Ready(QueryValue::new(result, fingerprint)))
    }
}

/// One canonical class on one target: the key of every byte-level layout
/// derived from a semantic field list. Two targets with the same pointer width
/// and ABI revision place fields identically; anything else must not share.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) struct TargetLayoutKey {
    pub(crate) ty: TypeId,
    /// Pointer width in bits.
    pub(crate) pointer_width: u8,
    pub(crate) abi_revision: u32,
}

impl TargetLayoutKey {
    pub(crate) fn new(ty: TypeId, pointer_bytes: u32) -> Self {
        Self {
            ty,
            pointer_width: (pointer_bytes * 8) as u8,
            abi_revision: willow_abi::OBJECT_LAYOUT_REVISION,
        }
    }

    pub(crate) fn pointer_bytes(&self) -> u32 {
        u32::from(self.pointer_width) / 8
    }
}

/// The byte placement of one class's fields on one target: word 0 holds the
/// class descriptor, field `i` the storage word `i + 1`. Field lookup by name
/// is an index, not a scan, because emission asks once per access.
pub(crate) struct ObjectLayout {
    fields: Arc<Vec<(String, Type)>>,
    index: HashMap<String, usize>,
    word_bytes: i64,
    offsets: Vec<usize>,
    words: usize,
    gc: Option<Arc<GcTraceLayout>>,
}

impl ObjectLayout {
    #[cfg(test)]
    pub(crate) fn new(fields: Arc<Vec<(String, Type)>>, pointer_bytes: u32) -> Self {
        Self::with_field_slots(fields, pointer_bytes, |ty| {
            field_slot_kind(ty, false, false)
        })
    }

    pub(crate) fn with_field_slots(
        fields: Arc<Vec<(String, Type)>>,
        pointer_bytes: u32,
        mut slot: impl FnMut(&Type) -> willow_abi::SlotKind,
    ) -> Self {
        let index = fields
            .iter()
            .enumerate()
            .map(|(index, (name, _))| (name.clone(), index))
            .collect();
        let mut words = 1;
        let offsets = fields
            .iter()
            .map(|(_, ty)| {
                let offset = words;
                words += slot(ty).word_count() as usize;
                offset
            })
            .collect();
        Self {
            fields,
            index,
            offsets,
            words,
            word_bytes: i64::from(willow_abi::storage_word_bytes(pointer_bytes)),
            gc: None,
        }
    }

    pub(crate) fn gc_trace(&self) -> Option<&GcTraceLayout> {
        self.gc.as_deref()
    }

    pub(crate) fn fields(&self) -> &Arc<Vec<(String, Type)>> {
        &self.fields
    }

    /// Byte offset of field `index` from the object base.
    pub(crate) fn field_offset(&self, index: usize) -> i64 {
        self.offsets[index] as i64 * self.word_bytes
    }

    /// `(offset, declared type)` of the field named `name`.
    pub(crate) fn field(&self, name: &str) -> Option<(i64, &Type)> {
        let index = *self.index.get(name)?;
        Some((self.field_offset(index), &self.fields[index].1))
    }

    /// Bytes of the object payload: the descriptor word plus one storage word
    /// per field.
    pub(crate) fn size_bytes(&self) -> i64 {
        self.words as i64 * self.word_bytes
    }
}

fn compose_fields(
    parent: Option<&[(String, Type)]>,
    own: &[(String, Type)],
) -> Vec<(String, Type)> {
    let parent = parent.unwrap_or_default();
    let mut fields = parent.to_vec();
    let mut names: HashSet<&str> = parent.iter().map(|(name, _)| name.as_str()).collect();
    for (name, ty) in own {
        if names.insert(name) {
            fields.push((name.clone(), ty.clone()));
        }
    }
    fields
}
fn compose_slots(parent: Option<&MethodSlots>, own: &[String]) -> MethodSlots {
    let mut slots = parent.cloned().unwrap_or_default();
    for name in own {
        slots.insert(name);
    }
    slots
}

pub(crate) struct LayoutQueries {
    tracking: RefCell<Option<std::rc::Rc<RefCell<super::incremental::SyntaxQueries>>>>,
    declarations: RefCell<HashMap<TypeId, ClassLayoutDeclaration>>,
    pending: RefCell<HashSet<TypeId>>,
    completed: RefCell<HashSet<TypeId>>,
    bases: QueryTable<TypeId, Option<TypeId>>,
    runtime_ids: QueryTable<TypeId, i64>,
    registered_runtime_ids: RefCell<HashMap<TypeId, i64>>,
    fields: QueryTable<TypeId, Vec<(String, Type)>>,
    slots: QueryTable<TypeId, MethodSlots>,
    interfaces: QueryTable<TypeId, crate::semantic::symbols::InterfaceInfo<TypeId>>,
    object_layouts: QueryTable<TargetLayoutKey, ObjectLayout>,
    gc_layouts: QueryTable<TypeId, GcTraceLayout>,
    gc_named_types: QueryTable<TypeId, (bool, bool)>,
    #[cfg(test)]
    work: std::cell::Cell<[usize; 4]>,
    #[cfg(test)]
    declaration_visits: std::cell::Cell<usize>,
}

impl Default for LayoutQueries {
    fn default() -> Self {
        let queries = {
            let context = super::query::QueryContext::default();
            Self {
                tracking: Default::default(),
                declarations: Default::default(),
                pending: Default::default(),
                completed: Default::default(),
                bases: QueryTable::in_context("class_base", &context),
                runtime_ids: QueryTable::in_context("runtime_type_id", &context),
                registered_runtime_ids: Default::default(),
                fields: QueryTable::in_context("class_layout", &context),
                slots: QueryTable::in_context("class_vslots", &context),
                interfaces: QueryTable::in_context("interface_composition", &context),
                object_layouts: QueryTable::in_context("object_layout", &context),
                gc_layouts: QueryTable::in_context("gc_trace_layout", &context),
                gc_named_types: QueryTable::in_context("gc_named_type", &context),
                #[cfg(test)]
                work: Default::default(),
                #[cfg(test)]
                declaration_visits: Default::default(),
            }
        };
        // The one builtin class with a field layout but no declaration: a
        // panic handler reads `PanicInfo` fields, while a user class that
        // `extends PanicInfo` inherits nothing from it and no runtime type id
        // is ever allocated for it. Installed outside the declaration tables
        // so it counts as neither a visit nor layout work.
        let panic_info = TypeId::from_source_name("PanicInfo");
        let fields = crate::semantic::builtin_types::panic_info_fields()
            .into_iter()
            .map(|(name, ty)| (name.to_string(), ty.into()))
            .collect::<Vec<_>>();
        queries
            .fields
            .query(panic_info, || Ok(fields))
            .expect("builtin layout");
        queries
            .slots
            .query(panic_info, || Ok(MethodSlots::default()))
            .expect("builtin slots");
        queries.completed.borrow_mut().insert(panic_info);
        queries
    }
}

impl LayoutQueries {
    pub(crate) fn with_query_context(mut self, context: &super::query::QueryContext) -> Self {
        self.bases.set_context(context);
        self.runtime_ids.set_context(context);
        self.fields.set_context(context);
        self.slots.set_context(context);
        self.interfaces.set_context(context);
        self.object_layouts.set_context(context);
        self.gc_layouts.set_context(context);
        self.gc_named_types.set_context(context);
        self
    }

    pub(crate) fn set_tracking(
        &self,
        queries: std::rc::Rc<RefCell<super::incremental::SyntaxQueries>>,
    ) {
        *self.tracking.borrow_mut() = Some(queries);
    }
    pub(crate) fn has_class(&self, id: TypeId) -> bool {
        self.declarations.borrow().contains_key(&id)
    }

    // ── Frozen reads ──────────────────────────────────────────────────────
    //
    // Every accessor below answers from results that already exist: none
    // evaluates, allocates a runtime id, or records a query call, so backend
    // emission reading a layout in any order observes the same answers. A
    // successful read is counted as a `frozen_reads` reuse.

    /// Whether `id` has a completed (inheritance-resolved) field layout.
    pub(crate) fn has_layout(&self, id: TypeId) -> bool {
        self.fields.is_ready(&id)
    }

    /// The completed field layout of `id`, parent fields first.
    pub(crate) fn fields(&self, id: TypeId) -> Option<Arc<Vec<(String, Type)>>> {
        self.fields.ready(&id)
    }

    /// The completed virtual slot order of `id`.
    pub(crate) fn slots(&self, id: TypeId) -> Option<Arc<MethodSlots>> {
        self.slots.ready(&id)
    }

    /// The frozen direct base of `id`, if it was registered with one.
    pub(crate) fn base(&self, id: TypeId) -> Option<TypeId> {
        self.bases.ready(&id).and_then(|base| *base)
    }

    /// The runtime type id allocated for `id` at its declaration.
    pub(crate) fn runtime_id(&self, id: TypeId) -> Option<i64> {
        self.registered_runtime_ids.borrow().get(&id).copied()
    }

    /// Every class with a runtime type id, in no particular order.
    pub(crate) fn runtime_classes(&self) -> Vec<(TypeId, i64)> {
        self.registered_runtime_ids
            .borrow()
            .iter()
            .map(|(id, runtime_id)| (*id, *runtime_id))
            .collect()
    }

    /// The frozen composition of interface `id`.
    pub(crate) fn interface(
        &self,
        id: TypeId,
    ) -> Option<Arc<crate::semantic::symbols::InterfaceInfo<TypeId>>> {
        self.interfaces.ready(&id)
    }

    pub(crate) fn has_interface(&self, id: TypeId) -> bool {
        self.interfaces.is_ready(&id)
    }

    /// The byte layout of `key.ty` on `key`'s target, derived once from its
    /// completed field layout. `None` until that layout is complete.
    pub(crate) fn object_layout(&self, key: TargetLayoutKey) -> Option<Arc<ObjectLayout>> {
        if let Some(layout) = self.object_layouts.ready(&key) {
            return Some(layout);
        }
        let fields = self.fields(key.ty)?;
        self.object_layouts
            .query(key, || {
                let mut object =
                    ObjectLayout::with_field_slots(fields, key.pointer_bytes(), |ty| {
                        let interface = field_type_id(ty).is_some_and(|id| self.has_interface(id));
                        field_slot_kind(ty, false, interface)
                    });
                object.gc = self.gc_layouts.ready(&key.ty);
                Ok(object)
            })
            .ok()
    }

    /// Prepare tracing metadata at declaration time; emission only reads it.
    pub(crate) fn prepare_gc_layouts(
        &self,
        classes: &[TypeId],
        named: impl Fn(TypeId) -> bool,
    ) -> Result<()> {
        use super::tracked::{InputNode, QueryNode, QueryValue, ResultFingerprint};
        let classify_named = |id| {
            *self
                .gc_named_types
                .query(id, || Ok((named(id), self.has_interface(id))))
                .expect("frozen named representation")
        };
        let mut named_types = HashSet::new();
        for &id in classes {
            if self.gc_layouts.is_ready(&id) {
                continue;
            }
            let fields = self
                .fields(id)
                .ok_or_else(|| anyhow::anyhow!("missing class fields {id}"))?;
            let trace = if let Some(queries) = self.tracking.borrow().as_ref() {
                for (_, ty) in fields.iter() {
                    if let Some(name) = field_type_id(ty)
                        && named_types.insert(name)
                    {
                        queries.borrow_mut().capture_input(
                            InputNode::GcNamedType(name),
                            QueryValue::new(
                                classify_named(name),
                                ResultFingerprint::bytes(b"gc-named-type"),
                            ),
                        )?;
                    }
                }
                queries
                    .borrow()
                    .read_with(&LayoutProvider, QueryNode::GcLayout(id))?
                    .get::<GcTraceLayout>()
                    .clone()
            } else {
                GcTraceLayout::from_field_slots(&fields, |ty| {
                    let (managed, interface) = field_type_id(ty)
                        .map(classify_named)
                        .unwrap_or((false, false));
                    Ok(field_slot_kind(
                        ty,
                        is_gc_managed(ty, |_| managed),
                        interface,
                    ))
                })?
            };
            self.gc_layouts.seed(id, trace);
        }
        Ok(())
    }

    /// Registration freezes own declarations, never provisional inherited data.
    /// Re-registration requests another consumer view of the same frozen result.
    pub(crate) fn register_class(
        &self,
        id: TypeId,
        base: Option<TypeId>,
        fields: Vec<(String, Type)>,
        methods: Vec<String>,
    ) {
        self.declarations
            .borrow_mut()
            .entry(id)
            .or_insert(ClassLayoutDeclaration {
                base,
                fields,
                methods,
            });
        self.pending.borrow_mut().insert(id);
    }

    /// Evaluate only requested declarations and their unfinished ancestors.
    /// Both field and virtual-slot queries use the same topological traversal;
    /// all methods are known before any backend method symbols are allocated.
    /// Returns every requested class, in completion order; their layouts are
    /// read back through [`Self::fields`] and [`Self::slots`].
    pub(crate) fn complete_pending_classes(&self) -> Result<Vec<TypeId>> {
        if self.tracking.borrow().is_none() && super::parallel::workers() > 1 {
            return self.complete_parallel_classes();
        }
        // Keep requests pending on errors so a repeated query cannot turn a
        // diagnosed cycle into a successful empty completion.
        let mut pending = self.pending.borrow().clone();
        let declarations = self.declarations.borrow();
        let mut completed = self.completed.borrow_mut();
        let mut path = Vec::new();
        let mut visiting = HashSet::new();
        let mut results = Vec::with_capacity(pending.len());
        let starts: Vec<_> = pending.iter().copied().collect();
        for start in starts {
            if !pending.contains(&start) {
                continue;
            }
            let mut current = start;
            while !completed.contains(&current) {
                anyhow::ensure!(
                    visiting.insert(current),
                    "cyclic class layout inheritance at {current}"
                );
                let declaration = &declarations[&current];
                #[cfg(test)]
                self.declaration_visits
                    .set(self.declaration_visits.get() + 1);
                path.push(current);
                let Some(base) = declaration
                    .base
                    .filter(|base| declarations.contains_key(base))
                else {
                    break;
                };
                current = base;
            }
            while let Some(id) = path.pop() {
                let declaration = &declarations[&id];
                // Missing/non-class parents never contribute a synthetic builtin
                // layout, matching the backend's previous declared-parent filter.
                let parent = declaration
                    .base
                    .filter(|base| declarations.contains_key(base));
                if let Some(queries) = self.tracking.borrow().as_ref() {
                    use super::tracked::{InputNode, QueryNode, QueryValue, ResultFingerprint};
                    let mut captured = declaration.clone();
                    captured.base = parent;
                    let fingerprint = ResultFingerprint::bytes(&serde_json::to_vec(&captured)?);
                    queries.borrow_mut().capture_input(
                        InputNode::LayoutDeclaration(id),
                        QueryValue::new(captured, fingerprint),
                    )?;
                    let value = queries
                        .borrow()
                        .read_with(&LayoutProvider, QueryNode::ClassLayout(id))?;
                    let value = value.get::<TrackedLayout>();
                    self.fields.seed_shared(id, Arc::clone(&value.fields));
                    self.slots.seed_shared(id, Arc::clone(&value.slots));
                    completed.insert(id);
                    visiting.remove(&id);
                    pending.remove(&id);
                    results.push(id);
                    continue;
                }
                let parent_fields = parent
                    .map(|base| {
                        self.fields
                            .query(base, || anyhow::bail!("unfinished parent layout {base}"))
                    })
                    .transpose()?;
                let parent_slots = parent
                    .map(|base| {
                        self.slots
                            .query(base, || anyhow::bail!("unfinished parent slots {base}"))
                    })
                    .transpose()?;
                self.class_layout(
                    id,
                    parent_fields.as_deref().map(Vec::as_slice),
                    &declaration.fields,
                )?;
                self.class_vslots(id, parent_slots.as_deref(), &declaration.methods)?;
                completed.insert(id);
                visiting.remove(&id);
                pending.remove(&id);
                results.push(id);
            }
            // A previously evaluated declaration re-requested by a later unit
            // is complete already, without traversing its ancestors again.
            if pending.remove(&start) {
                anyhow::ensure!(
                    self.fields.is_ready(&start) && self.slots.is_ready(&start),
                    "missing completed layout {start}"
                );
                results.push(start);
            }
        }
        self.pending.borrow_mut().clear();
        Ok(results)
    }

    /// Freeze the dependency schedule before dispatch. Only declaration edges
    /// are visited here; workers compose field/slot values exactly once and
    /// release children after publishing both results. Already completed parents
    /// do not enter the schedule or get traversed again.
    fn complete_parallel_classes(&self) -> Result<Vec<TypeId>> {
        let pending = self.pending.borrow();
        let declarations = self.declarations.borrow();
        let declarations = &*declarations;
        let mut completed = self.completed.borrow_mut();
        let mut scheduled = HashMap::new();
        let mut work = Vec::new();
        let mut path = Vec::new();
        let mut visiting = HashSet::new();
        let mut repeats = Vec::new();
        for &start in pending.iter() {
            if completed.contains(&start) {
                repeats.push(start);
                continue;
            }
            let mut current = start;
            while !completed.contains(&current) && !scheduled.contains_key(&current) {
                anyhow::ensure!(
                    visiting.insert(current),
                    "cyclic class layout inheritance at {current}"
                );
                let declaration = &declarations[&current];
                path.push(current);
                let Some(parent) = declaration
                    .base
                    .filter(|base| declarations.contains_key(base))
                else {
                    break;
                };
                current = parent;
            }
            while let Some(id) = path.pop() {
                visiting.remove(&id);
                let parent = declarations[&id]
                    .base
                    .filter(|base| declarations.contains_key(base));
                let predecessor = parent.and_then(|parent| scheduled.get(&parent).copied());
                scheduled.insert(id, work.len());
                let methods: Vec<_> = declarations[&id]
                    .methods
                    .iter()
                    .map(|name| crate::semantic::method_slots::MethodId::new(name))
                    .collect();
                work.push(((id, parent, methods), predecessor));
            }
        }
        #[cfg(test)]
        self.declaration_visits
            .set(self.declaration_visits.get() + work.len());
        let (fields, slots) = (&self.fields, &self.slots);
        let results = super::parallel::map_after(work, |(id, parent, methods)| -> Result<_> {
            let parent_fields = parent
                .map(|parent| fields.query(parent, || anyhow::bail!("unfinished parent layout")))
                .transpose()?;
            let parent_slots = parent
                .map(|parent| slots.query(parent, || anyhow::bail!("unfinished parent slots")))
                .transpose()?;
            let own = &declarations[&id];
            fields.query(id, || {
                Ok(compose_fields(
                    parent_fields.as_deref().map(Vec::as_slice),
                    &own.fields,
                ))
            })?;
            slots.query(id, || {
                let mut slots = parent_slots.as_deref().cloned().unwrap_or_default();
                for (method, name) in methods.into_iter().zip(&own.methods) {
                    slots.insert_id(method, name);
                }
                Ok(slots)
            })?;
            let counts = [
                parent_fields.as_ref().map_or(0, |p| p.len()),
                own.fields.len(),
                parent_slots.as_ref().map_or(0, |p| p.len()),
                own.methods.len(),
            ];
            Ok((id, counts))
        });
        let mut ids = Vec::with_capacity(results.len() + repeats.len());
        for result in results {
            let (id, _counts) = result?;
            #[cfg(test)]
            self.work.set(std::array::from_fn(|index| {
                self.work.get()[index] + _counts[index]
            }));
            completed.insert(id);
            ids.push(id);
        }
        ids.extend(repeats);
        drop(pending);
        self.pending.borrow_mut().clear();
        Ok(ids)
    }

    /// Freeze the resolved direct base with the canonical declaration. A base
    /// identity does not require its layout to have been evaluated yet.
    pub(crate) fn class_base(
        &self,
        id: TypeId,
        resolve: impl FnOnce() -> Option<TypeId>,
    ) -> Result<Option<TypeId>> {
        self.bases.query(id, || Ok(resolve())).map(|base| *base)
    }

    /// Allocate only at canonical class declaration time, in declaration order.
    pub(crate) fn register_runtime_type(&self, id: TypeId) -> Result<i64> {
        let mut registered = self.registered_runtime_ids.borrow_mut();
        let count = registered.len();
        if let std::collections::hash_map::Entry::Vacant(entry) = registered.entry(id) {
            let runtime_id = willow_abi::runtime_type_ids::generated_type_id(count)
                .ok_or_else(|| anyhow::anyhow!("generated runtime type ID range exhausted"))?;
            entry.insert(i64::from(runtime_id));
        }
        drop(registered);
        self.runtime_type_id(id)
    }

    /// Reading a runtime identity cannot allocate or depend on query order.
    /// Check registration before entering the table so an early invalid request
    /// cannot poison the eventual declaration with a cached query error.
    pub(crate) fn runtime_type_id(&self, id: TypeId) -> Result<i64> {
        let runtime_id = self
            .registered_runtime_ids
            .borrow()
            .get(&id)
            .copied()
            .ok_or_else(|| anyhow::anyhow!("runtime type requested before declaration: {id}"))?;
        self.runtime_ids.query(id, || Ok(runtime_id)).map(|id| *id)
    }

    /// Desugaring has already composed inherited methods in declaration order.
    /// Freeze the canonical semantic record once; aliases and backend consumers
    /// share it instead of converting and retaining separate method tables.
    pub(crate) fn interface_composition(
        &self,
        id: TypeId,
        compute: impl FnOnce() -> crate::semantic::symbols::InterfaceInfo<TypeId>,
    ) -> Result<Arc<crate::semantic::symbols::InterfaceInfo<TypeId>>> {
        self.interfaces.query(id, || {
            let info = compute();
            anyhow::ensure!(info.name == id, "interface query identity mismatch");
            if let Some(queries) = self.tracking.borrow().as_ref() {
                use super::tracked::{InputNode, QueryNode, QueryValue, ResultFingerprint};
                // The composed header includes inherited member signatures.
                // Keep current spans in the frozen record, but exclude them
                // from semantic query equality, as for class declarations.
                let value = super::syntax::semantic(&info);
                let fingerprint = ResultFingerprint::bytes(&serde_json::to_vec(&value)?);
                queries.borrow_mut().capture_input(
                    InputNode::InterfaceDeclaration(id),
                    QueryValue::new(value, fingerprint),
                )?;
                queries
                    .borrow()
                    .read_with(&LayoutProvider, QueryNode::InterfaceLayout(id))?;
            }
            Ok(info)
        })
    }

    /// Canonical identities and their parent/own declarations are immutable for
    /// this query table's lifetime. Repeated requests return the same allocation.
    pub(crate) fn class_layout(
        &self,
        id: TypeId,
        parent: Option<&[(String, Type)]>,
        own: &[(String, Type)],
    ) -> Result<Arc<Vec<(String, Type)>>> {
        self.fields.query(id, || {
            #[cfg(test)]
            {
                let mut work = self.work.get();
                work[0] += parent.map_or(0, <[_]>::len);
                work[1] += own.len();
                self.work.set(work);
            }
            Ok(compose_fields(parent, own))
        })
    }

    /// Inherited virtual slots keep their indices; new methods append in source
    /// order. The canonical class identity has the same immutable-input contract.
    pub(crate) fn class_vslots(
        &self,
        id: TypeId,
        parent: Option<&MethodSlots>,
        own: &[String],
    ) -> Result<Arc<MethodSlots>> {
        self.slots.query(id, || {
            #[cfg(test)]
            {
                let mut work = self.work.get();
                work[2] += parent.map_or(0, MethodSlots::len);
                work[3] += own.len();
                self.work.set(work);
            }
            Ok(compose_slots(parent, own))
        })
    }

    /// Test-only work counters: copied parent fields, own fields, copied
    /// parent slots, own methods.
    #[cfg(test)]
    pub(crate) fn work(&self) -> [usize; 4] {
        self.work.get()
    }

    /// Test-only count of declarations visited by `complete_pending_classes`.
    #[cfg(test)]
    pub(crate) fn declaration_visits(&self) -> usize {
        self.declaration_visits.get()
    }
}

impl super::retained::Retained for ClassLayoutDeclaration {
    fn heap_bytes(&self) -> usize {
        self.fields.heap_bytes() + self.methods.heap_bytes()
    }
}
impl super::retained::Retained for TrackedLayout {
    fn heap_bytes(&self) -> usize {
        self.fields.retained_bytes() + self.slots.retained_bytes()
    }
}
impl super::retained::Retained for GcTraceLayout {
    fn heap_bytes(&self) -> usize {
        self.bitmap.heap_bytes()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn parallel_layouts_match_serial_for_wide_deep_and_repeated_declarations() {
        for size in [8, 32, 128] {
            let mut expected = None;
            for workers in [1, 2, 4] {
                super::super::parallel::with_workers(workers, || {
                    let queries = LayoutQueries::default();
                    let root = TypeId::local("ParallelRoot");
                    queries.register_class(
                        root,
                        None,
                        vec![("base".into(), Type::String)],
                        vec!["base".into()],
                    );
                    let mut ids = vec![root];
                    for index in 0..size {
                        let id = TypeId::local(format!("ParallelClass{index}"));
                        let parent = if index % 4 == 0 {
                            *ids.last().unwrap()
                        } else {
                            root
                        };
                        queries.register_class(
                            id,
                            Some(parent),
                            vec![(format!("field{index}"), Type::I64)],
                            vec!["base".into(), format!("method{index}")],
                        );
                        ids.push(id);
                    }
                    let done = queries.complete_pending_classes().unwrap();
                    queries.prepare_gc_layouts(&done, |_| true).unwrap();
                    let results: Vec<_> = ids
                        .iter()
                        .map(|&id| {
                            (
                                queries.fields(id).unwrap(),
                                queries.slots(id).unwrap(),
                                queries
                                    .object_layout(TargetLayoutKey::new(id, 8))
                                    .unwrap()
                                    .gc_trace()
                                    .cloned(),
                            )
                        })
                        .collect();
                    if let Some(expected) = &expected {
                        assert_eq!(&results, expected);
                    } else {
                        expected = Some(results);
                    }
                    assert_eq!(queries.declaration_visits(), size + 1);
                    assert!(queries.complete_pending_classes().unwrap().is_empty());
                    queries.register_class(root, None, vec![], vec![]);
                    assert_eq!(queries.complete_pending_classes().unwrap(), [root]);
                    assert_eq!(queries.declaration_visits(), size + 1);
                });
            }
        }
    }

    #[test]
    fn interface_class_fields_share_physical_offsets_and_tracing() {
        use crate::compiler_db::incremental::SyntaxQueries;
        use std::rc::Rc;
        for tracked in [false, true] {
            let mut accepted = SyntaxQueries::default();
            for interface in [false, true, false] {
                let queries = LayoutQueries::default();
                let tracking = Rc::new(RefCell::new(accepted.candidate().unwrap()));
                if tracked {
                    queries.set_tracking(Rc::clone(&tracking));
                }
                let named = TypeId::local("LayoutInterface");
                if interface {
                    queries.interfaces.seed(
                        named,
                        crate::semantic::symbols::InterfaceInfo {
                            bounds: Vec::new(),
                            bound_only: false,
                            name: named,
                            public: false,
                            methods: HashMap::new(),
                            method_order: MethodSlots::default(),
                            type_params: Vec::new(),
                            extends: Vec::new(),
                            declaration_span: crate::diagnostics::Span::dummy(),
                            module_path: None,
                        },
                    );
                }
                let owner = TypeId::local("LayoutOwner");
                let fields = vec![
                    ("plain".into(), Type::Named(named)),
                    ("generic".into(), Type::Generic(named, vec![Type::I64])),
                    (
                        "future".into(),
                        Type::Generic(TypeId::local("Future"), vec![Type::I64]),
                    ),
                    (
                        "scalar".into(),
                        Type::Generic(TypeId::local("Option"), vec![Type::I64]),
                    ),
                    ("string".into(), Type::String),
                ];
                queries.register_class(owner, None, fields, vec![]);
                let completed = queries.complete_pending_classes().unwrap();
                // Fieldless named enum remains untraced; generic builtin rules survive.
                queries.prepare_gc_layouts(&completed, |_| false).unwrap();
                let layout = queries
                    .object_layout(TargetLayoutKey::new(owner, 8))
                    .unwrap();
                let offsets = if interface {
                    [1, 3, 5, 6, 8]
                } else {
                    [1, 2, 3, 4, 6]
                };
                for (index, word) in offsets.into_iter().enumerate() {
                    assert_eq!(layout.field_offset(index), word * 8);
                }
                assert_eq!(layout.size_bytes(), if interface { 72 } else { 56 });
                assert_eq!(
                    layout.gc_trace().unwrap().mask,
                    if interface {
                        (1 << 1) | (1 << 3) | (1 << 8)
                    } else {
                        (1 << 2) | (1 << 6)
                    }
                );
                assert!(Arc::ptr_eq(
                    &layout,
                    &queries
                        .object_layout(TargetLayoutKey::new(owner, 8))
                        .unwrap()
                ));
                drop(queries);
                accepted = Rc::try_unwrap(tracking).unwrap().into_inner();
            }
        }
    }

    #[test]
    fn interface_field_trace_construction_classifies_each_field_once() {
        for count in [1, 32, 64, 256] {
            let fields: Vec<_> = (0..count).map(|i| (format!("f{i}"), Type::I64)).collect();
            let mut visits = 0;
            let trace = GcTraceLayout::from_field_slots(&fields, |_| {
                visits += 1;
                Ok(willow_abi::SlotKind::InterfacePair)
            })
            .unwrap();
            assert_eq!(visits, count);
            for index in 0..count {
                let word = 1 + 2 * index;
                let mask = if word < 64 {
                    trace.mask
                } else {
                    trace.bitmap[word / 64]
                };
                assert_ne!(mask & (1 << (word % 64)), 0);
                if word % 64 < 63 {
                    assert_eq!(mask & (1 << ((word + 1) % 64)), 0);
                }
            }
            if count >= 64 {
                assert_eq!(trace.bitmap.len(), (1 + 2 * count).div_ceil(64));
            }
        }
    }

    #[test]
    fn tracked_interface_layout_ignores_bodies_and_positions_but_tracks_signatures() {
        use crate::compiler_db::incremental::SyntaxQueries;
        use std::rc::Rc;
        let mut accepted = SyntaxQueries::default();
        for (step, source) in [
            "interface I { fn get(self) -> i64 { return 1; } }",
            "\ninterface I { fn get(self) -> i64 { return 2; } }",
            "\n\ninterface I { fn get(self) -> String { return \"new\"; } }",
        ]
        .into_iter()
        .enumerate()
        {
            let (mut program, errors) =
                crate::parser::Parser::new(crate::lexer::Lexer::new(source).tokenize().unwrap())
                    .parse();
            assert!(errors.is_empty());
            assert!(
                crate::desugar::DesugarPass::run(&mut program, &mut [])
                    .diagnostics
                    .is_empty()
            );
            let mut checker = crate::semantic::TypeChecker::new();
            checker.check_program(&program);
            assert!(checker.errors.is_empty(), "{:?}", checker.errors);
            let info = checker.symbols.lookup_interface("I").unwrap().to_semantic();
            let tracking = Rc::new(RefCell::new(accepted.candidate().unwrap()));
            let layouts = LayoutQueries::default();
            layouts.set_tracking(Rc::clone(&tracking));
            let id = TypeId::local("I");
            let frozen = layouts.interface_composition(id, || info.clone()).unwrap();
            assert_eq!(*frozen, info, "current declaration coordinates");
            let stats = tracking.borrow().stats();
            assert_eq!(stats.recomputed, usize::from(step != 1));
            assert_eq!(stats.changed, usize::from(step != 1));
            assert!(Arc::ptr_eq(&frozen, &layouts.interface(id).unwrap()));
            assert_eq!(tracking.borrow().stats(), stats, "frozen emission read");
            drop(layouts);
            accepted = Rc::try_unwrap(tracking).unwrap().into_inner();
        }
    }

    #[test]
    fn tracked_layouts_reuse_and_invalidate_only_inheritance_consumers() {
        use super::*;
        use crate::compiler_db::incremental::SyntaxQueries;
        use std::rc::Rc;
        for size in [16, 64, 256] {
            let mut accepted = SyntaxQueries::default();
            for revision in 0..3 {
                let tracking = Rc::new(RefCell::new(accepted.candidate().unwrap()));
                let layouts = LayoutQueries::default();
                layouts.set_tracking(Rc::clone(&tracking));
                let base = TypeId::local("Base");
                layouts.register_class(
                    base,
                    None,
                    vec![(
                        "value".into(),
                        if revision < 2 {
                            Type::I64
                        } else {
                            Type::String
                        },
                    )],
                    vec!["get".into()],
                );
                let child = TypeId::local("Child");
                layouts.register_class(
                    child,
                    Some(base),
                    vec![],
                    vec!["get".into(), "other".into()],
                );
                for i in 0..size {
                    layouts.register_class(
                        TypeId::local(format!("Unrelated{i}")),
                        None,
                        vec![],
                        vec![],
                    );
                }
                layouts.complete_pending_classes().unwrap();
                let stats = tracking.borrow().stats();
                assert_eq!(
                    stats.recomputed,
                    match revision {
                        0 => size + 2,
                        1 => 0,
                        _ => 2,
                    }
                );
                assert_eq!(layouts.slots(child).unwrap().as_slice(), ["get", "other"]);
                let object = layouts
                    .object_layout(TargetLayoutKey::new(child, 8))
                    .unwrap();
                assert_eq!(object.size_bytes(), 16);
                assert_eq!(object.field("value").unwrap().0, 8);
                assert_eq!(
                    tracking.borrow().stats(),
                    stats,
                    "backend frozen reads record no edges"
                );
                println!(
                    "tracked-layouts unrelated={size} revision={revision} recomputed={} edges={}",
                    stats.recomputed, stats.dependency_edges_visited
                );
                drop(layouts);
                accepted = Rc::try_unwrap(tracking).unwrap().into_inner();
            }
        }
    }
    use super::*;

    #[test]
    fn gc_named_representation_scans_once_across_class_batches() {
        for size in [8, 32, 128] {
            let layouts = LayoutQueries::default();
            let scans = std::cell::Cell::new(0);
            for index in 0..size {
                let id = TypeId::local(format!("C{index}"));
                layouts.register_class(
                    id,
                    None,
                    vec![
                        ("a".into(), Type::Named(TypeId::local("E"))),
                        ("b".into(), Type::Named(TypeId::local("E"))),
                    ],
                    vec![],
                );
                let completed = layouts.complete_pending_classes().unwrap();
                layouts
                    .prepare_gc_layouts(&completed, |_| {
                        scans.set(scans.get() + 1);
                        true
                    })
                    .unwrap();
                assert_eq!(
                    layouts
                        .object_layout(TargetLayoutKey::new(id, 8))
                        .unwrap()
                        .gc_trace()
                        .unwrap()
                        .mask,
                    6
                );
            }
            assert_eq!(scans.get(), 1);
        }
    }

    #[test]
    fn tracked_gc_bitmap_boundaries_and_unrelated_classes_match_cold() {
        use crate::compiler_db::incremental::SyntaxQueries;
        use std::{cell::RefCell, rc::Rc};
        for count in [8, 63, 64, 65, 128] {
            let mut accepted = SyntaxQueries::default();
            for step in 0..4 {
                let tracking = Rc::new(RefCell::new(accepted.candidate().unwrap()));
                let layouts = LayoutQueries::default();
                layouts.set_tracking(Rc::clone(&tracking));
                let id = TypeId::local("C");
                let fields: Vec<_> = (0..count)
                    .map(|i| {
                        (
                            format!("f{i}"),
                            if step % 2 == 1 && (i == 0 || i + 1 == count) {
                                Type::String
                            } else {
                                Type::I64
                            },
                        )
                    })
                    .collect();
                layouts.register_class(id, None, fields.clone(), vec![]);
                let unrelated = TypeId::local("Other");
                layouts.register_class(unrelated, None, vec![("s".into(), Type::String)], vec![]);
                let classes = layouts.complete_pending_classes().unwrap();
                layouts.prepare_gc_layouts(&classes, |_| true).unwrap();
                let before = tracking.borrow().stats();
                for pointer in [4, 8] {
                    let object = layouts
                        .object_layout(TargetLayoutKey::new(id, pointer))
                        .unwrap();
                    let cold =
                        GcTraceLayout::from_fields(&fields, |ty| Ok(matches!(ty, Type::String)))
                            .unwrap();
                    assert_eq!(object.gc_trace().unwrap(), &cold);
                    assert_eq!(
                        object.size_bytes(),
                        (count as i64 + 1) * i64::from(willow_abi::storage_word_bytes(pointer))
                    );
                    if step % 2 == 1 {
                        assert_eq!(cold.mask & 2, 2);
                        assert_eq!(!cold.bitmap.is_empty(), count >= 64);
                        if count >= 64 {
                            assert_ne!(cold.bitmap[count / 64] & (1 << (count % 64)), 0);
                        }
                    }
                }
                assert_eq!(tracking.borrow().stats(), before, "frozen reads");
                assert_eq!(
                    tracking
                        .borrow()
                        .recomputations(&super::super::tracked::QueryNode::GcLayout(unrelated)),
                    usize::from(step == 0)
                );
                drop(layouts);
                accepted = Rc::try_unwrap(tracking).unwrap().into_inner();
            }
        }
    }

    /// The builtin layouts every `LayoutQueries` starts with: `PanicInfo`'s
    /// fields and its (empty) slot table, computed once in `Default`.
    const BUILTIN: usize = 1;

    #[test]
    fn frozen_reads_report_every_reuse_of_a_completed_layout() {
        for reads in [1, 8, 64] {
            let queries = LayoutQueries::default();
            let id = TypeId::local("C");
            queries.register_class(id, None, vec![("f".into(), Type::I64)], vec![]);
            queries.complete_pending_classes().unwrap();
            let key = TargetLayoutKey::new(id, 8);
            let first = queries.object_layout(key).unwrap();
            let before = (queries.fields.stats(), queries.object_layouts.stats());
            for _ in 0..reads {
                assert!(Arc::ptr_eq(&first, &queries.object_layout(key).unwrap()));
                assert!(queries.fields(id).is_some());
            }
            let (fields, objects) = (queries.fields.stats(), queries.object_layouts.stats());
            assert_eq!(objects.computations, 1);
            assert_eq!(objects.frozen_reads - before.1.frozen_reads, reads);
            assert_eq!(fields.frozen_reads - before.0.frozen_reads, reads);
            assert_eq!(
                (objects.calls, objects.hits),
                (before.1.calls, before.1.hits)
            );
            assert_eq!((fields.calls, fields.hits), (before.0.calls, before.0.hits));
        }
    }

    #[test]
    fn frozen_class_layout_queries_visit_only_new_declarations_and_materialized_entries() {
        for size in [8, 32, 128] {
            let queries = LayoutQueries::default();
            for depth in (0..size).rev() {
                let id = TypeId::local(format!("C{depth}"));
                let base = (depth > 0).then(|| TypeId::local(format!("C{}", depth - 1)));
                queries.register_class(
                    id,
                    base,
                    vec![(format!("f{depth}"), Type::I64)],
                    vec![format!("m{depth}")],
                );
            }
            let layouts = queries.complete_pending_classes().unwrap();
            assert_eq!(layouts.len(), size);
            assert_eq!(queries.declaration_visits.get(), size);
            for id in &layouts {
                let depth: usize = id.name().strip_prefix('C').unwrap().parse().unwrap();
                let fields = queries.fields(*id).unwrap();
                let slots = queries.slots(*id).unwrap();
                assert_eq!(fields.len(), depth + 1);
                assert_eq!(slots.len(), depth + 1);
                for index in 0..=depth {
                    assert_eq!(fields[index].0, format!("f{index}"));
                    assert_eq!(slots.slot_of(&format!("m{index}")), Some(index));
                }
            }
            let copied = size * (size - 1) / 2;
            assert_eq!(queries.work.get(), [copied, size, copied, size]);
            for _ in 0..16 {
                assert!(queries.complete_pending_classes().unwrap().is_empty());
            }
            let root = TypeId::local("C0");
            let root_fields = queries.fields(root).unwrap();
            let root_slots = queries.slots(root).unwrap();
            queries.register_class(root, None, vec![], vec![]);
            let repeat = queries.complete_pending_classes().unwrap();
            assert_eq!(repeat, [root]);
            assert!(Arc::ptr_eq(&queries.fields(root).unwrap(), &root_fields));
            assert!(Arc::ptr_eq(&queries.slots(root).unwrap(), &root_slots));
            assert_eq!(queries.declaration_visits.get(), size);
            // Later units add one class; no pass revisits the prior chain.
            for index in 0..size {
                queries.register_class(
                    TypeId::local(format!("Leaf{index}")),
                    Some(root),
                    vec![],
                    vec![],
                );
                assert_eq!(queries.complete_pending_classes().unwrap().len(), 1);
                assert_eq!(queries.declaration_visits.get(), size + index + 1);
            }
            assert_eq!(
                queries.work.get(),
                [copied + size, size, copied + size, size]
            );
        }
    }

    #[test]
    fn frozen_class_layout_queries_preserve_missing_parent_and_reject_cycles() {
        let queries = LayoutQueries::default();
        let a = TypeId::local("A");
        let b = TypeId::local("B");
        queries.register_class(
            a,
            Some(b),
            vec![("own".into(), Type::I64)],
            vec!["own".into()],
        );
        assert_eq!(queries.complete_pending_classes().unwrap(), [a]);
        assert_eq!(queries.fields(a).unwrap().len(), 1);
        assert_eq!(queries.slots(a).unwrap().as_slice(), ["own"]);
        let cyclic = LayoutQueries::default();
        cyclic.register_class(a, Some(b), vec![], vec![]);
        cyclic.register_class(b, Some(a), vec![], vec![]);
        for _ in 0..2 {
            assert!(
                cyclic
                    .complete_pending_classes()
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("cyclic class layout")
            );
        }
    }

    #[test]
    fn class_base_queries_freeze_roots_and_forward_edges_per_session() {
        let child = TypeId::local("Child");
        let root = TypeId::local("Root");
        let other = TypeId::local("Other");
        let queries = LayoutQueries::default();
        assert_eq!(
            queries.class_base(child, || Some(root)).unwrap(),
            Some(root)
        );
        assert_eq!(queries.class_base(root, || None).unwrap(), None);
        for _ in 0..16 {
            assert_eq!(
                queries
                    .class_base(root, || panic!("root recomputed"))
                    .unwrap(),
                None
            );
            assert_eq!(
                queries
                    .class_base(child, || panic!("edge recomputed"))
                    .unwrap(),
                Some(root)
            );
        }
        assert_eq!(queries.bases.stats().computations, 2);
        assert_eq!(queries.bases.stats().hits, 32);
        let next_session = LayoutQueries::default();
        assert_eq!(
            next_session.class_base(child, || Some(other)).unwrap(),
            Some(other)
        );
    }

    #[test]
    fn generated_class_type_ids_reuse_declarations_under_reversed_reads() {
        for count in [1, 16, 64, 256] {
            let queries = LayoutQueries::default();
            let classes: Vec<_> = (0..count).map(|i| TypeId::local(format!("C{i}"))).collect();
            for (i, &class) in classes.iter().enumerate() {
                assert!(queries.runtime_type_id(class).is_err());
                assert_eq!(queries.register_runtime_type(class).unwrap(), i as i64 + 1);
            }
            for _ in 0..8 {
                for (i, &class) in classes.iter().enumerate().rev() {
                    assert_eq!(queries.runtime_type_id(class).unwrap(), i as i64 + 1);
                }
            }
            assert_eq!(queries.registered_runtime_ids.borrow().len(), count);
            assert_eq!(queries.runtime_ids.stats().computations, count);
            assert_eq!(queries.runtime_ids.stats().hits, 8 * count);
        }
    }

    #[test]
    fn interface_composition_is_shared_per_canonical_identity() {
        let source = "interface Base { fn a(self) -> i64; } interface Derived extends Base { fn b(self) -> i64; }";
        let (mut program, errors) =
            crate::parser::Parser::new(crate::lexer::Lexer::new(source).tokenize().unwrap())
                .parse();
        assert!(errors.is_empty());
        let desugared = crate::desugar::DesugarPass::run(&mut program, &mut []);
        assert!(desugared.diagnostics.is_empty());
        let mut checker = crate::semantic::TypeChecker::new();
        checker.check_program(&program);
        assert!(checker.errors.is_empty(), "{:?}", checker.errors);
        let declaration = checker.symbols.lookup_interface("Derived").unwrap();
        for count in [16, 64, 256] {
            let queries = LayoutQueries::default();
            for index in 0..count {
                let id = TypeId::local(format!("Derived{index}"));
                let first = queries
                    .interface_composition(id, || {
                        let mut info = declaration.to_semantic();
                        info.name = id;
                        info
                    })
                    .unwrap();
                assert_eq!(first.method_order.as_slice(), ["a", "b"]);
                assert_eq!(first.method_order.slot_of("a"), Some(0));
                assert_eq!(first.extends, [TypeId::local("Base")]);
                for _ in 0..8 {
                    let again = queries
                        .interface_composition(id, || panic!("recomputed interface"))
                        .unwrap();
                    assert!(Arc::ptr_eq(&first, &again));
                }
            }
            assert_eq!(queries.interfaces.stats().computations, count);
            assert_eq!(queries.interfaces.stats().hits, 8 * count);
        }
    }

    #[test]
    fn inherited_fields_and_slots_preserve_order_and_identity() {
        let queries = LayoutQueries::default();
        let parent_fields = vec![("old".into(), Type::I64), ("base".into(), Type::Bool)];
        let own = vec![
            ("old".into(), Type::F64),
            ("new".into(), Type::F64),
            ("new".into(), Type::Bool),
        ];
        let parent_slots = MethodSlots::from(vec!["old".into(), "base".into()]);
        let methods = vec!["old".into(), "new".into(), "new".into()];
        let id = TypeId::local("Derived");
        let fields = queries
            .class_layout(id, Some(&parent_fields), &own)
            .unwrap();
        let slots = queries
            .class_vslots(id, Some(&parent_slots), &methods)
            .unwrap();
        assert_eq!(
            *fields,
            vec![
                ("old".into(), Type::I64),
                ("base".into(), Type::Bool),
                ("new".into(), Type::F64)
            ]
        );
        assert_eq!(slots.as_slice(), ["old", "base", "new"]);
        assert_eq!(slots.slot_of("old"), Some(0));
        assert_eq!(slots.slot_of("new"), Some(2));
        let work = queries.work.get();
        for _ in 0..16 {
            assert!(Arc::ptr_eq(
                &fields,
                &queries
                    .class_layout(id, Some(&parent_fields), &own)
                    .unwrap()
            ));
            assert!(Arc::ptr_eq(
                &slots,
                &queries
                    .class_vslots(id, Some(&parent_slots), &methods)
                    .unwrap()
            ));
        }
        assert_eq!(queries.work.get(), work);
        assert_eq!(queries.fields.stats().computations, BUILTIN + 1);
        assert_eq!(queries.slots.stats().computations, BUILTIN + 1);
        assert_eq!(queries.fields.stats().hits, 16);
        assert_eq!(queries.slots.stats().hits, 16);
        let other = TypeId::local("Other");
        assert!(queries.class_layout(other, None, &[]).unwrap().is_empty());
        assert!(queries.class_vslots(other, None, &[]).unwrap().is_empty());
        assert_eq!(queries.fields.stats().computations, BUILTIN + 2);
        assert_eq!(queries.slots.stats().computations, BUILTIN + 2);
    }

    #[test]
    fn deep_chains_scale_with_materialized_layout_entries() {
        for size in [16, 64, 256] {
            let queries = LayoutQueries::default();
            let mut parent_fields: Option<Arc<Vec<(String, Type)>>> = None;
            let mut parent_slots: Option<Arc<MethodSlots>> = None;
            let mut materialized = 0;
            for depth in 0..size {
                let id = TypeId::local(format!("Chain{depth}"));
                let own = vec![(format!("f{depth}"), Type::I64)];
                let methods = vec![format!("m{depth}")];
                let fields = queries
                    .class_layout(id, parent_fields.as_deref().map(Vec::as_slice), &own)
                    .unwrap();
                let slots = queries
                    .class_vslots(id, parent_slots.as_deref(), &methods)
                    .unwrap();
                assert_eq!(fields.len(), depth + 1);
                assert_eq!(slots.len(), depth + 1);
                materialized += fields.len();
                for _ in 0..4 {
                    queries
                        .class_layout(id, parent_fields.as_deref().map(Vec::as_slice), &own)
                        .unwrap();
                    queries
                        .class_vslots(id, parent_slots.as_deref(), &methods)
                        .unwrap();
                }
                parent_fields = Some(fields);
                parent_slots = Some(slots);
            }
            let copied = size * (size - 1) / 2;
            assert_eq!(materialized, size * (size + 1) / 2);
            assert_eq!(queries.work.get(), [copied, size, copied, size]);
            assert_eq!(queries.fields.stats().computations, BUILTIN + size);
            assert_eq!(queries.slots.stats().computations, BUILTIN + size);
            eprintln!(
                "layout-chain size={size} materialized={materialized} work={:?}",
                queries.work.get()
            );
        }
    }

    #[test]
    fn fanout_with_overrides_scales_with_output_and_own_declarations() {
        for width in [16, 64, 256, 1024] {
            let queries = LayoutQueries::default();
            let root = TypeId::local("Root");
            let fields = queries
                .class_layout(root, None, &[("base".into(), Type::I64)])
                .unwrap();
            let slots = queries.class_vslots(root, None, &["base".into()]).unwrap();
            let mut materialized = fields.len();
            for child in 0..width {
                let id = TypeId::local(format!("Child{child}"));
                let own = [("base".into(), Type::Bool), ("child".into(), Type::Bool)];
                let methods = ["base".into(), "child".into()];
                let child_fields = queries.class_layout(id, Some(&fields), &own).unwrap();
                let child_slots = queries.class_vslots(id, Some(&slots), &methods).unwrap();
                assert_eq!(child_fields.len(), 2);
                assert_eq!(child_fields[0].1, Type::I64);
                assert_eq!(child_slots.slot_of("child"), Some(1));
                materialized += child_fields.len();
                for _ in 0..4 {
                    queries.class_layout(id, Some(&fields), &own).unwrap();
                    queries.class_vslots(id, Some(&slots), &methods).unwrap();
                }
            }
            assert_eq!(
                queries.work.get(),
                [width, 1 + 2 * width, width, 1 + 2 * width]
            );
            assert_eq!(materialized, 1 + 2 * width);
            assert_eq!(queries.fields.stats().computations, BUILTIN + width + 1);
            assert_eq!(queries.slots.stats().computations, BUILTIN + width + 1);
            eprintln!(
                "layout-fanout width={width} materialized={materialized} work={:?}",
                queries.work.get()
            );
        }
    }
}
