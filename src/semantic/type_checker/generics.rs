//! Concrete instantiations discovered by semantic checking, before persistent
//! body queries are registered. The final pipeline checks the expanded program.
use crate::parser::ast::ExprKind;
mod calls;
mod classes;
mod methods;
pub(super) use methods::GenericMethodCall;
use methods::METHOD_RENAME;

use super::precheck_journal::{JournalContext, Map, Set};
use super::*;
use crate::id_collections::IdMap;
use crate::parser::ownership::NodeMut;
use crate::qualified_name::QualifiedName;
use crate::semantic::symbols::{EnumInfo, FuncInfo, InstantiationType, InterfaceInfo};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::rc::Rc;

type InstantiationKey = (u8, String, Vec<Type>);
type ImportedTypes = Vec<(String, Rc<InstantiationType>)>;
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct InstantiatedClass {
    info: ClassInfo,
    types: ImportedTypes,
}

/// Concrete metadata shared by independently requested method bodies.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct DeferredClass {
    template: String,
    shell: ClassDecl,
    bindings: HashMap<String, Type>,
    /// A non-generic class that owns generic methods: only those methods are
    /// templates, and its ordinary methods are already in its program.
    #[serde(default)]
    generic_methods_only: bool,
}

type StaticView = (Vec<(String, Type)>, Span);

/// One owned template per source declaration across every checker in a build.
pub(crate) struct TemplateRegistry {
    pub(crate) journal: JournalContext,
    pub capture_source_references: bool,
    pub(crate) retained_classes: HashMap<(crate::diagnostics::FileId, String), Rc<ClassDecl>>,
    pub(crate) retained_signatures: HashMap<BodyId, Rc<FunctionDecl>>,
    pub(crate) retained_bindings: Option<HashMap<BodyId, HashMap<String, Type>>>,
    pub module_paths: Rc<Map<crate::diagnostics::FileId, String>>,
    requested: Map<InstantiationKey, ()>,
    nominal_types: Map<String, Rc<InstantiationType>>,
    instantiated_classes: Map<InstantiationKey, Rc<InstantiatedClass>>,
    static_views: Map<(crate::diagnostics::FileId, String), StaticView>,
    requested_methods: Map<(crate::diagnostics::FileId, String, String), ()>,
    deferred_classes: Map<(crate::diagnostics::FileId, String), Rc<DeferredClass>>,
    method_templates: Map<(crate::diagnostics::FileId, String, String), Rc<MethodDecl>>,
    functions: Map<(crate::diagnostics::FileId, String), Rc<FunctionDecl>>,
    // Read-only declaration identities are shared with abstract checking; its
    // speculative instances still use a separate registry.
    classes: Rc<Map<(crate::diagnostics::FileId, String), Rc<ClassDecl>>>,
    /// Generic interfaces with default bodies, by declaring file and name: a
    /// class in another unit receives their defaults.
    interfaces: Map<(crate::diagnostics::FileId, String), Rc<InterfaceDecl>>,
    /// Each concrete instantiation of such an interface, checked once in its
    /// declaring unit and shared by every receiving class.
    interface_instances: Map<InstantiationKey, Rc<InterfaceDecl>>,
    #[cfg(test)]
    interface_specializations: usize,
    #[cfg(test)]
    function_specializations: usize,
    #[cfg(test)]
    class_specializations: usize,
    #[cfg(test)]
    class_requests: usize,
    #[cfg(test)]
    function_copies: usize,
    #[cfg(test)]
    class_copies: usize,
    /// Template provenance of instantiated bodies and field initializers,
    /// instance id -> template id. Revision tracking binds each generated
    /// body to its template's source syntax.
    pub origins: GeneratedOrigins,
    /// Instance segment -> source spelling with concrete type arguments.
    /// Shared across units; keys keep linker identity out of runtime reports.
    pub runtime_names: Map<String, String>,
}
impl Default for TemplateRegistry {
    fn default() -> Self {
        Self::new(&JournalContext::default())
    }
}
impl TemplateRegistry {
    pub(crate) fn new(context: &JournalContext) -> Self {
        Self {
            journal: context.clone(),
            capture_source_references: Default::default(),
            retained_signatures: HashMap::new(),
            retained_classes: HashMap::new(),
            retained_bindings: None,
            module_paths: Rc::new(Map::new("registry.module_paths", context)),
            requested: Map::new("registry.requested", context),
            nominal_types: Map::new("registry.nominal_types", context),
            instantiated_classes: Map::new("registry.instantiated_classes", context),
            static_views: Map::new("registry.static_views", context),
            requested_methods: Map::new("registry.requested_methods", context),
            deferred_classes: Map::new("registry.deferred_classes", context),
            method_templates: Map::new("registry.method_templates", context),
            functions: Map::new("registry.functions", context),
            classes: Rc::new(Map::new("registry.classes", context)),
            interfaces: Map::new("registry.interfaces", context),
            interface_instances: Map::new("registry.interface_instances", context),
            #[cfg(test)]
            interface_specializations: Default::default(),
            #[cfg(test)]
            function_specializations: Default::default(),
            #[cfg(test)]
            class_specializations: Default::default(),
            #[cfg(test)]
            class_requests: Default::default(),
            #[cfg(test)]
            function_copies: Default::default(),
            #[cfg(test)]
            class_copies: Default::default(),
            origins: GeneratedOrigins::new(context),
            runtime_names: Map::new("registry.runtime_names", context),
        }
    }
}

pub(crate) struct GeneratedOrigins {
    pub bodies: Map<BodyId, BodyId>,
    pub initializers: Map<ExprId, ExprId>,
}
impl Default for GeneratedOrigins {
    fn default() -> Self {
        Self::new(&JournalContext::default())
    }
}
impl GeneratedOrigins {
    pub(crate) fn new(context: &JournalContext) -> Self {
        Self {
            bodies: Map::new("origins.bodies", context),
            initializers: Map::new("origins.initializers", context),
        }
    }
}

#[cfg(test)]
impl TemplateRegistry {
    pub(super) fn class_specialization_count(&self) -> usize {
        self.class_specializations
    }
}

impl TemplateRegistry {
    fn reserve(&mut self, key: &InstantiationKey) -> Result<bool, ()> {
        if self.requested.contains_key(key) {
            return Ok(false);
        }
        if self.requested.raw().len() >= 4096 {
            let _ = self.requested.len();
            return Err(());
        }
        self.requested.insert(key.clone(), ());
        Ok(true)
    }

    pub(crate) fn intern_function(&mut self, declaration: &FunctionDecl) -> Rc<FunctionDecl> {
        self.functions
            .entry((declaration.span.file_id, declaration.name.clone()))
            .or_insert_with(|| {
                #[cfg(test)]
                {
                    self.function_copies += 1;
                }
                Rc::new(declaration.clone())
            })
            .clone()
    }

    /// Retain a generic interface whose defaults other units may instantiate.
    pub(crate) fn intern_interface(&mut self, declaration: &InterfaceDecl) {
        self.interfaces
            .entry((declaration.span.file_id, declaration.name.clone()))
            .or_insert_with(|| Rc::new(declaration.clone()));
    }

    /// Retain the generic methods of a non-generic class, with the shell their
    /// copies are checked in. A generic class retains them with
    /// [`Self::intern_class`].
    pub(crate) fn intern_generic_method_owner(&mut self, declaration: &ClassDecl) {
        let key = (declaration.span.file_id, declaration.name.clone());
        if self.deferred_classes.contains_key(&key) {
            return;
        }
        for method in declaration
            .methods
            .iter()
            .filter(|m| !m.type_params.is_empty())
        {
            self.method_templates.insert(
                (
                    declaration.span.file_id,
                    declaration.name.clone(),
                    method.name.clone(),
                ),
                Rc::new(method.clone()),
            );
        }
        self.deferred_classes.insert(
            key,
            Rc::new(DeferredClass {
                template: declaration.name.clone(),
                shell: class_shell(declaration),
                bindings: HashMap::new(),
                generic_methods_only: true,
            }),
        );
    }

    pub(crate) fn intern_class(&mut self, declaration: &ClassDecl) -> Rc<ClassDecl> {
        let key = (declaration.span.file_id, declaration.name.clone());
        if let Some(template) = self.classes.get(&key) {
            return Rc::clone(template);
        }
        for method in &declaration.methods {
            self.method_templates.insert(
                (
                    declaration.span.file_id,
                    declaration.name.clone(),
                    method.name.clone(),
                ),
                Rc::new(method.clone()),
            );
        }
        Rc::make_mut(&mut self.classes)
            .entry(key)
            .or_insert_with(|| {
                #[cfg(test)]
                {
                    self.class_copies += 1;
                }
                Rc::new(declaration.clone())
            })
            .clone()
    }
}

/// The receiver and owner identity of `class`, without fields, members or
/// interfaces: what one queued method fragment is checked in.
pub(super) fn class_shell(class: &ClassDecl) -> ClassDecl {
    ClassDecl {
        abi_storage: class.abi_storage.clone(),
        type_params: Vec::new(),
        bounds: Vec::new(),
        name: class.name.clone(),
        modifiers: class.modifiers,
        base_class: None,
        implements: Vec::new(),
        source_implements_len: 0,
        implements_spans: Vec::new(),
        fields: Vec::new(),
        methods: Vec::new(),
        constructors: Vec::new(),
        span: class.span,
    }
}

/// The bundled receiver may be inferred from a literal without a type
/// spelling. Retained bodies keep its declaration available on demand.
#[derive(Debug)]
pub(crate) struct StorageTemplate {
    pub name: String,
    pub class: Rc<ClassDecl>,
    pub path: Option<String>,
}

// Source-phase facts are distinct from concrete instance facts. In
// particular, an imported target may be opaque here even when the final
// checker has a proof for its implementation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SourceSummary {
    pub interactions: Option<
        std::sync::Arc<
            crate::semantic::effects::EffectSummary<crate::compiler_db::effects::EffectWitness>,
        >,
    >,
    // Keep the local seed separate from the solved bound. A newly local
    // cause can displace an inherited cause without changing the bound.
    pub local_purity: super::purity::PuritySummary,
    pub witnessed: crate::semantic::effects::RuntimeEffects,
    pub purity: super::purity::PuritySummary,
    pub runtime: crate::semantic::effects::RuntimeEffects,
    pub contract: crate::semantic::effects::RuntimeEffects,
}

impl SourceSummary {
    pub(super) fn new(runtime: crate::semantic::effects::RuntimeEffects) -> Self {
        use crate::semantic::effects::RuntimeEffects;
        // Synthetic vertices can lack either proof. Only a solver
        // result can clear these conservative bounds.
        Self {
            interactions: None,
            runtime,
            local_purity: Default::default(),
            witnessed: RuntimeEffects::NONE,
            purity: super::purity::PuritySummary::UNKNOWN,
            contract: RuntimeEffects::ALL.union(RuntimeEffects::MAY_CHECKED_PANIC),
        }
    }
}

pub(crate) type SourceSummaries = HashMap<FunctionId, SourceSummary>;

#[derive(Debug, Default)]
pub(crate) struct TemplateFacts {
    // Only the isolated region needs to request missing witness steps.
    pub witnesses: Vec<(FunctionId, Witness)>,
    pub summaries: HashMap<FunctionId, SourceSummary>,
    pub calls: HashMap<FunctionId, Vec<FunctionId>>,
    pub roots: HashSet<FunctionId>,
}

// Preserve the producer's selection. Purity and runtime obligations
// have independent evidence, even when both report the same diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Witness {
    Purity(super::purity::PuritySummary),
    Effect(crate::semantic::effects::RuntimeEffects),
}

impl Witness {
    pub(crate) fn needs(self, summary: &SourceSummary) -> bool {
        match self {
            Self::Purity(bit) => summary.purity.contains(bit),
            Self::Effect(bits) => summary.contract.intersects(bits),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum TemplatePass<'a> {
    Unit,
    Declaration,
    Region(&'a dyn Fn(FunctionId) -> Option<SourceSummary>),
}

// Only isolated source solves use these boundary facts. They never
// substitute for a provider proof in the final concrete pass.
#[derive(Default)]
pub(super) struct ContractInputs {
    pub summaries: SourceSummaries,
    pub refreshed: SourceSummaries,
    pub obligations: HashMap<FunctionId, Vec<EffectContract>>,
}

impl Generics {
    pub(crate) fn source_boundary(&mut self, summaries: SourceSummaries) {
        self.contract_inputs = Some(Box::new(ContractInputs {
            summaries,
            ..Default::default()
        }));
    }

    pub(crate) fn take_source_summaries(&mut self) -> SourceSummaries {
        self.contract_inputs.take().expect("source solve").refreshed
    }

    pub(super) fn captured_summaries(&mut self, templates: bool) -> Option<&mut SourceSummaries> {
        if templates {
            self.template_facts
                .as_mut()
                .map(|facts| &mut facts.summaries)
        } else {
            self.contract_inputs
                .as_mut()
                .map(|inputs| &mut inputs.refreshed)
        }
    }
}

pub(crate) struct Generics {
    pub(crate) inferred_storage: Option<Rc<StorageTemplate>>,
    pub(crate) source_uses: Option<Box<crate::compiler_db::resident::ImportUses>>,
    pub(crate) template_facts: Option<Box<TemplateFacts>>,
    pub(super) contract_inputs: Option<Box<ContractInputs>>,
    pub(crate) template_contracts: HashMap<FunctionId, Vec<EffectContract>>,
    pub registry: Rc<RefCell<TemplateRegistry>>,
    pub abstract_check: bool,
    /// Opaque parameters of the template currently being validated.
    pub parameter_names: HashSet<String>,
    /// A generic method's own type parameters while its signature is
    /// normalized: a generic class applied to one of them (`Box<U>`) stays a
    /// written type until a call binds `U`.
    pub method_params: Vec<String>,
    /// Interface bounds of those parameters (`T: Comparable<T>`), normalized
    /// in the template's scope. A method call on a bounded parameter resolves
    /// against these interfaces; a nested generic use is satisfied by them.
    pub parameter_bounds: HashMap<String, Vec<Type>>,
    /// Source calls rejected on an opaque declaration parameter. Concrete
    /// checking reuses the rejection instead of exposing specialization types.
    pub rejected_parameter_methods: Set<Span>,
    /// Bound obligations at sites of a template body, discharged once by its
    /// abstract check: the parameter's own bounds imply them for every
    /// instance, so concrete checking reuses the outcome at the same span.
    pub abstract_bound_sites: Set<Span>,
    /// The subset of `abstract_bound_sites` whose abstract check failed.
    pub rejected_bound_sites: Set<Span>,
    pub source_symbols: crate::semantic::analysis_symbols::Facts,
    pub functions: Map<String, std::rc::Rc<FunctionDecl>>,
    pub classes: Map<String, std::rc::Rc<ClassDecl>>,
    pub instances: Map<InstantiationKey, String>,
    pub pending: std::collections::VecDeque<Instantiation>,
    pub imported_types: Map<String, Rc<InstantiationType>>,
    pub emitted: Vec<Item>,
    pub logical_types: Map<String, Type>,
    /// Instantiation nominal aliases (`$type$mono$...`) to the module-qualified
    /// identity they hash, so analysis can spell an instance's types.
    pub nominal_aliases: Rc<Map<String, String>>,
    pub active_class_depth: usize,
    pub calls: Map<ExprId, String>,
    pub function_paths: Map<String, String>,
    pub class_paths: Map<String, String>,
    pub objects: Map<ExprId, String>,
    /// Interface defaults this checker's classes received from a generic
    /// interface another unit declares, by (class, method): each is replaced
    /// by the default at that method index of the instance checked in that
    /// unit.
    pub default_copies: Map<String, HashMap<String, (Rc<InterfaceDecl>, usize)>>,
    /// Signatures of generic method instances by owner instance and copy
    /// name: the declaring file, local class name, copy name and substituted
    /// method, so expansion can add each copy to that class's nominal
    /// snapshots.
    pub method_copies: Map<String, (crate::diagnostics::FileId, String, String, MethodInfo)>,
}
impl Default for Generics {
    fn default() -> Self {
        Self::new(&JournalContext::default())
    }
}
impl Generics {
    pub(crate) fn bind_class(&mut self, name: &str, class: &Rc<ClassDecl>, path: Option<&String>) {
        self.registry.borrow_mut().intern_class(class);
        self.classes.insert(name.to_owned(), class.clone());
        if let Some(origin) = path {
            self.class_paths.insert(name.to_owned(), origin.clone());
        }
    }

    pub(super) fn bind_inferred_storage(&mut self) {
        if let Some(storage) = self.inferred_storage.take()
            && !self.classes.contains_key(&storage.name)
        {
            self.bind_class(&storage.name, &storage.class, storage.path.as_ref());
            crate::query_stats::query_cache(|| {
                serde_json::json!({"template_bindings":{
                    "functions":0, "classes":1, "visits":1, "inferred_storage":1
                }})
                .to_string()
            });
        }
    }

    pub(crate) fn new(context: &JournalContext) -> Self {
        Self {
            inferred_storage: None,
            source_uses: None,
            template_facts: None,
            contract_inputs: None,
            template_contracts: HashMap::new(),
            registry: Rc::new(RefCell::new(TemplateRegistry::new(context))),
            abstract_check: Default::default(),
            parameter_names: Default::default(),
            method_params: Default::default(),
            parameter_bounds: Default::default(),
            rejected_parameter_methods: Set::new("generic.rejected_parameter_methods", context),
            abstract_bound_sites: Set::new("generic.abstract_bound_sites", context),
            rejected_bound_sites: Set::new("generic.rejected_bound_sites", context),
            source_symbols: Default::default(),
            functions: Map::new("generic.functions", context),
            classes: Map::new("generic.classes", context),
            instances: Map::new("generic.instances", context),
            pending: Default::default(),
            imported_types: Map::new("generic.imported_types", context),
            emitted: Default::default(),
            logical_types: Map::new("generic.logical_types", context),
            nominal_aliases: Rc::new(Map::new("generic.nominal_aliases", context)),
            active_class_depth: Default::default(),
            calls: Map::new("generic.calls", context),
            function_paths: Map::new("generic.function_paths", context),
            class_paths: Map::new("generic.class_paths", context),
            objects: Map::new("generic.objects", context),
            default_copies: Map::new("generic.default_copies", context),
            method_copies: Map::new("generic.method_copies", context),
        }
    }
}

impl Generics {
    /// Each generic class template this checker can name, by spelling, to its
    /// declaration span. Analysis needs it after expansion drops templates.
    pub(crate) fn class_template_spans(&self) -> HashMap<String, Span> {
        self.classes
            .iter()
            .map(|(name, template)| (name.clone(), template.span))
            .collect()
    }
}

#[cfg(test)]
mod name_provenance_replay_tests;

enum InstantiationTypeRef<'a> {
    Class(&'a ClassInfo),
    Enum(&'a EnumInfo),
    Interface(&'a InterfaceInfo),
}

#[cfg(test)]
thread_local! {
    pub(super) static GENERIC_ENUM_ARGUMENT_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static GENERIC_CALL_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static GENERIC_NEW_INFERENCES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static EXPECTED_RESULT_HINTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static CONTEXTUAL_NEW_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static INSTANTIATION_METADATA_COPIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl InstantiationTypeRef<'_> {
    fn identity(&self) -> (&str, Span) {
        match self {
            Self::Class(info) => (&info.name, info.declaration_span),
            Self::Enum(info) => (&info.name, info.declaration_span),
            Self::Interface(info) => (&info.name, info.declaration_span),
        }
    }

    fn into_owned(self) -> InstantiationType {
        #[cfg(test)]
        INSTANTIATION_METADATA_COPIES.with(|copies| copies.set(copies.get() + 1));
        match self {
            Self::Class(info) => InstantiationType::Class(info.clone()),
            Self::Enum(info) => InstantiationType::Enum(info.clone()),
            Self::Interface(info) => InstantiationType::Interface(info.clone()),
        }
    }
}

#[cfg(test)]
thread_local! {
    static CONSTRAINED_BODY_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod template_registry_tests;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Instantiation {
    pub item: Item,
    pub classes: ImportedTypes,
    #[serde(default)]
    pub kind: InstanceKind,
}

/// What a queued instantiation produces.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum InstanceKind {
    #[default]
    Function,
    /// A class signature, fields and constructors; its methods follow as
    /// [`InstanceKind::MethodBody`] fragments when used.
    Class,
    Interface,
    /// A class item containing one requested method of a class instance,
    /// without a declaration header. Its class signature is registered by an
    /// earlier queue item.
    MethodBody,
    /// One copy of a generic method for concrete method type arguments,
    /// shaped like [`InstanceKind::MethodBody`]: the owner's shell plus the
    /// method under its mangled name.
    GenericMethod,
}

impl InstanceKind {
    /// A shell class carrying exactly one method.
    pub(crate) fn is_method_fragment(self) -> bool {
        matches!(self, Self::MethodBody | Self::GenericMethod)
    }

    /// Deduplication tag shared by every build loop.
    pub(crate) fn tag(self) -> u8 {
        match self {
            Self::Function => 0,
            Self::Class => 1,
            Self::Interface => 2,
            Self::MethodBody | Self::GenericMethod => 3,
        }
    }
}

/// Bounds the distinct instantiations one build may create: a polymorphically
/// recursive template would otherwise expand forever. A method body of an
/// already counted class instance is not new code shape and is not counted;
/// a generic method copy is.
#[derive(Default)]
pub(crate) struct InstanceBudget {
    count: usize,
}

impl InstanceBudget {
    pub(crate) const LIMIT: usize = 4096;

    pub(crate) fn admit(&mut self, kind: InstanceKind) -> bool {
        self.count += usize::from(kind != InstanceKind::MethodBody);
        self.count <= Self::LIMIT
    }
}

#[derive(Default)]
pub(crate) struct FreshIds {
    bodies: HashMap<BodyId, BodyId>,
    expressions: IdMap<ExprId, ExprId>,
    patterns: IdMap<PatternId, PatternId>,
}
impl FreshIds {
    /// Original id -> fresh id of every renumbered block.
    pub(crate) fn bodies(&self) -> &HashMap<BodyId, BodyId> {
        &self.bodies
    }
    /// Original id -> fresh id of every renumbered expression.
    pub(crate) fn expressions(&self) -> &IdMap<ExprId, ExprId> {
        &self.expressions
    }
    fn record_bodies(&self, origins: &mut GeneratedOrigins) {
        origins.bodies.extend(
            self.bodies
                .iter()
                .map(|(&template, &instance)| (instance, template)),
        );
    }
    fn body(&mut self, id: BodyId) -> BodyId {
        *self.bodies.entry(id).or_insert_with(BodyId::fresh)
    }
    fn expr(&mut self, id: ExprId) -> ExprId {
        *self.expressions.entry(id).or_insert_with(ExprId::fresh)
    }
    fn pattern(&mut self, id: PatternId) -> PatternId {
        *self.patterns.entry(id).or_insert_with(PatternId::fresh)
    }
}

/// Abstract class use needs field/method signatures, never executable bodies.
pub(crate) fn class_signature(class: &ClassDecl) -> ClassDecl {
    let empty = |body: &Block| Block {
        id: body.id,
        stmts: Vec::new(),
        span: body.span,
    };
    ClassDecl {
        abi_storage: class.abi_storage.clone(),
        type_params: class.type_params.clone(),
        bounds: class.bounds.clone(),
        name: class.name.clone(),
        modifiers: class.modifiers,
        base_class: class.base_class.clone(),
        implements: class.implements.clone(),
        source_implements_len: class.source_implements_len,
        implements_spans: class.implements_spans.clone(),
        span: class.span,
        fields: class
            .fields
            .iter()
            .map(|f| FieldDecl {
                static_constant: f.is_static_constant(),
                name: f.name.clone(),
                ty: f.ty.clone(),
                modifiers: f.modifiers,
                initializer: None,
                span: f.span,
            })
            .collect(),
        methods: class
            .methods
            .iter()
            .map(|m| MethodDecl {
                receiver_mutable: m.receiver_mutable,
                effect_contracts: m.effect_contracts.clone(),
                array_body_optimization: m.array_body_optimization,
                constraint: m.constraint.clone(),
                type_params: m.type_params.clone(),
                bounds: m.bounds.clone(),
                name: m.name.clone(),
                modifiers: m.modifiers,
                params: m.params.clone(),
                return_type: m.return_type.clone(),
                body: empty(&m.body),
                span: m.span,
                is_default_injected: m.is_default_injected,
                is_interface_default: m.is_interface_default,
            })
            .collect(),
        constructors: class
            .constructors
            .iter()
            .map(|c| ConstructorDecl {
                modifiers: c.modifiers,
                params: c.params.clone(),
                body: empty(&c.body),
                span: c.span,
            })
            .collect(),
    }
}

pub(in crate::semantic) fn uses_parameters(ty: &Type, parameters: &HashSet<&str>) -> bool {
    mentions(ty, |name| parameters.contains(name))
}

/// Whether any name in `ty`, a generic head included, satisfies `matches`.
pub(super) fn mentions(ty: &Type, matches: impl Fn(&str) -> bool) -> bool {
    let mut pending = vec![ty];
    while let Some(ty) = pending.pop() {
        match ty {
            Type::Named(name) if matches(name) => return true,
            Type::Array(element) | Type::FixedArray(element, _) | Type::Reference(element, _) => {
                pending.push(element)
            }
            Type::Generic(name, args) => {
                if matches(name) {
                    return true;
                }
                pending.extend(args);
            }
            Type::Fn(args, result, _) | Type::Closure(args, result, _) => {
                pending.extend(args);
                pending.push(result);
            }
            _ => {}
        }
    }
    false
}

fn symbol(name: &str, args: &[Type]) -> String {
    let mut digest = Sha256::new();
    digest.update(serde_json::to_vec(args).expect("type serialization"));
    let suffix = format!("{:x}", crate::hex::Hex(&digest.finalize()));
    let spelling = format!("{name}$mono${suffix}");
    crate::semantic::ids::register_monomorph_name(&spelling, name, &suffix);
    spelling
}

/// Full semantic keys retain normalized interaction rows. The separate
/// executable spelling recursively erases those rows and nominal aliases.
fn interaction_symbol(name: &str, args: &[Type], enabled: bool) -> String {
    if !enabled {
        return symbol(name, args);
    }
    let canonical: Vec<_> = args
        .iter()
        .map(|ty| {
            ty.map_effect_clauses(|clause| {
                let mut canonical = (**clause).clone();
                canonical.span = Span::dummy();
                for name in canonical.names.iter_mut().chain(&mut canonical.callbacks) {
                    name.span = Span::dummy();
                }
                if canonical.resolved.is_some() {
                    canonical.names.clear();
                    canonical.callbacks.clear();
                }
                std::sync::Arc::new(canonical)
            })
        })
        .collect();
    let semantic = symbol(name, &canonical);
    let executable_args: Vec<_> = canonical
        .iter()
        .map(|ty| {
            ty.executable_type_with(|name| crate::semantic::ids::executable_name(name), |_| None)
        })
        .collect();
    let executable = symbol(
        &crate::semantic::ids::executable_name(name),
        &executable_args,
    );
    crate::semantic::ids::register_executable_name(&semantic, &executable);
    semantic
}

/// Recreate only provenance owned by the changed journal rows. A warm checker
/// can restore an instance without executing its original creation path; its
/// typed instantiation key retains the template and arguments needed by that
/// same constructor. Never copy or scan the session's complete name registry.
fn restore_name_provenance(
    key: &super::precheck_journal::Key,
    value: &serde_json::Value,
) -> anyhow::Result<()> {
    let monomorph = matches!(
        key.field.as_str(),
        "generic.instances" | "registry.instantiated_classes" | "registry.interface_instances"
    );
    if !monomorph && key.field != "generic.nominal_aliases" {
        return Ok(());
    }
    let restore = |encoded: &serde_json::Value, value: &serde_json::Value| {
        if monomorph {
            let (_, declaration, args): InstantiationKey = serde_json::from_value(encoded.clone())?;
            let (_, source) = QualifiedName::new(&declaration)
                .split_first()
                .ok_or_else(|| anyhow::anyhow!("invalid generic declaration identity"))?;
            interaction_symbol(source, &args, true);
        } else {
            let alias = encoded
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("invalid nominal alias key"))?;
            let canonical = value
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("invalid nominal alias target"))?;
            crate::semantic::ids::register_synthetic_name(
                alias,
                canonical,
                crate::qualified_name::SyntheticKind::NominalAlias,
            );
        }
        #[cfg(test)]
        REPLAYED_NAME_ROWS.set(REPLAYED_NAME_ROWS.get() + 1);
        Ok::<_, anyhow::Error>(())
    };
    if let Some(encoded) = &key.key {
        if value.get(0) == Some(&serde_json::Value::Bool(true)) {
            restore(encoded, &value[1])?;
        }
    } else {
        let rows = value
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("invalid generic journal rows"))?;
        for row in rows {
            restore(&row[0], &row[1])?;
        }
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    static REPLAYED_NAME_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[willow_continuations::checker]
impl TypeChecker {
    fn check_instantiation_size(&mut self, args: &[Type], span: Span) -> bool {
        let mut nodes = 0usize;
        let mut pending: Vec<_> = args.iter().collect();
        while let Some(ty) = pending.pop() {
            nodes += 1;
            if nodes > 4096 {
                self.generic_error(
                    span,
                    "generic type argument size exceeded (possible non-finite recursive expansion)",
                );
                return false;
            }
            match ty {
                Type::Array(element)
                | Type::FixedArray(element, _)
                | Type::Reference(element, _) => pending.push(element),
                Type::Generic(_, args) => pending.extend(args),
                Type::Fn(args, result, _) | Type::Closure(args, result, _) => {
                    pending.extend(args);
                    pending.push(result);
                }
                _ => {}
            }
        }
        true
    }

    fn reserve_instantiation(&mut self, key: &InstantiationKey, span: Span) -> Option<bool> {
        let result = self.generics.registry.borrow_mut().reserve(key);
        match result {
            Ok(fresh) => Some(fresh),
            Err(()) => {
                self.generic_error(span, "generic instantiation limit exceeded (possible non-finite recursive expansion)");
                None
            }
        }
    }

    fn generic_type_identity(&self, name: &str) -> String {
        let identity = self
            .symbols
            .lookup_class(name)
            .map(|i| (i.name.as_str(), i.declaration_span))
            .or_else(|| {
                self.symbols
                    .lookup_enum(name)
                    .map(|i| (i.name.as_str(), i.declaration_span))
            })
            .or_else(|| {
                self.symbols
                    .lookup_interface(name)
                    .map(|i| (i.name.as_str(), i.declaration_span))
            })
            .or_else(|| {
                self.generics
                    .classes
                    .get(name)
                    .map(|i| (i.name.as_str(), i.span))
            });
        let Some((name, span)) = identity else {
            return name.to_string();
        };
        self.generic_nominal_identity(name, span)
    }

    fn generic_nominal_identity(&self, name: &str, span: Span) -> String {
        self.generics
            .registry
            .borrow()
            .module_paths
            .get(&span.file_id)
            .map_or_else(
                || name.to_string(),
                |module| QualifiedName::join(module, QualifiedName::new(&name).last_segment()),
            )
    }

    fn instantiation_bindings(
        &mut self,
        span: Span,
        bindings: &HashMap<String, Type>,
    ) -> (HashMap<String, Type>, ImportedTypes) {
        let mut classes = HashMap::new();
        let bindings = bindings
            .iter()
            .map(|(param, ty)| {
                let ty = self.normalize_type(ty, span);
                let ty = ty.map_names(|name| {
                    // Builtins have stable identities in every unit. Aliasing
                    // Option/Result would hide their intrinsic methods when
                    // the concrete signature is checked again.
                    if matches!(
                        crate::semantic::builtin_types::BuiltinTypeId::from_name(name),
                        Some(
                            crate::semantic::builtin_types::BuiltinTypeId::Option
                                | crate::semantic::builtin_types::BuiltinTypeId::Result
                        )
                    ) {
                        return name.clone();
                    }
                    let Some(info) = self
                        .symbols
                        .lookup_class(name)
                        .map(InstantiationTypeRef::Class)
                        .or_else(|| {
                            self.symbols
                                .lookup_enum(name)
                                .map(InstantiationTypeRef::Enum)
                        })
                        .or_else(|| {
                            self.symbols
                                .lookup_interface(name)
                                .map(InstantiationTypeRef::Interface)
                        })
                    else {
                        return name.clone();
                    };
                    let (identity, declaration_span) = info.identity();
                    // Cached signatures can be consumed outside their owner.
                    // Carry every nominal argument through the shared type
                    // table instead of leaving an owner-local bare name.
                    let canonical = self.generic_nominal_identity(identity, declaration_span);
                    let alias = interaction_symbol(
                        "$type",
                        &[Type::Named(canonical.clone())],
                        self.symbols.interactions_enabled,
                    );
                    crate::semantic::ids::register_synthetic_name(
                        &alias,
                        &canonical,
                        crate::qualified_name::SyntheticKind::NominalAlias,
                    );
                    // The alias hashes `canonical`, so every unit records the
                    // same module-qualified value for it.
                    if !self.generics.nominal_aliases.contains_key(&alias) {
                        Rc::make_mut(&mut self.generics.nominal_aliases)
                            .insert(alias.clone(), canonical);
                    }
                    classes.entry(alias.clone()).or_insert_with(|| {
                        let mut registry = self.generics.registry.borrow_mut();
                        if let Some(existing) = registry.nominal_types.get(&alias) {
                            return Rc::clone(existing);
                        }
                        let value = Rc::new(info.into_owned());
                        registry
                            .nominal_types
                            .insert(alias.clone(), Rc::clone(&value));
                        value
                    });
                    alias
                });
                (param.clone(), ty)
            })
            .collect();
        (bindings, classes.into_iter().collect())
    }

    pub(crate) fn register_instantiation_types(&mut self, types: &[(String, InstantiationType)]) {
        for (alias, info) in types {
            if self.generics.imported_types.contains_key(alias) {
                self.merge_instantiation_methods(alias, info);
            } else {
                self.register_instantiation_type(alias, Rc::new(info.clone()));
            }
        }
    }

    fn register_shared_instantiation_types(&mut self, types: &ImportedTypes) {
        for (alias, info) in types {
            if self.generics.imported_types.contains_key(alias) {
                self.merge_instantiation_methods(alias, info);
            } else {
                self.register_instantiation_type(alias, Rc::clone(info));
            }
        }
    }

    /// Every unit snapshots the classes it instantiates with, and a snapshot
    /// holds the generic method copies only of the checker that took it. One
    /// alias seen from several units therefore keeps the union of their
    /// methods: a copy requested in one unit stays callable through a
    /// snapshot taken in another. Snapshots without copies merge nothing.
    fn merge_instantiation_methods(&mut self, alias: &str, incoming: &InstantiationType) {
        let InstantiationType::Class(incoming) = incoming else {
            return;
        };
        let Some(InstantiationType::Class(current)) =
            self.generics.imported_types.get(alias).map(Rc::as_ref)
        else {
            return;
        };
        if incoming
            .methods
            .keys()
            .all(|name| current.methods.contains_key(name))
        {
            return;
        }
        let mut merged = current.clone();
        for (name, method) in &incoming.methods {
            merged
                .methods
                .entry(name.clone())
                .or_insert_with(|| method.clone());
        }
        self.symbols.define_class(alias.to_string(), merged.clone());
        self.generics
            .imported_types
            .insert(alias.to_string(), Rc::new(InstantiationType::Class(merged)));
    }

    fn register_instantiation_type(&mut self, alias: &str, info: Rc<InstantiationType>) {
        // Provider and final checkers did not necessarily create the binding.
        // Carry its display name too, once per alias, so diagnostics need only
        // a name lookup rather than reading full declaration metadata.
        let canonical = self.generic_nominal_identity(info.name(), info.declaration_span());
        if self.generics.nominal_aliases.get(alias) != Some(&canonical) {
            Rc::make_mut(&mut self.generics.nominal_aliases).insert(alias.to_owned(), canonical);
        }
        match info.as_ref() {
            InstantiationType::Class(info) => {
                self.symbols.define_class(alias.to_string(), info.clone())
            }
            InstantiationType::Enum(info) => {
                self.symbols.define_enum(alias.to_string(), info.clone());
            }
            InstantiationType::Interface(info) => self
                .symbols
                .define_interface(alias.to_string(), info.clone()),
        }
        self.generics.imported_types.insert(alias.to_string(), info);
    }

    /// A type in generic-inference form: nominal names by declaration
    /// identity, remembering the first spelling of each so bindings can be
    /// reported back in the caller's terms.
    fn canonical_generic_type(&self, ty: &Type, spellings: &mut HashMap<String, String>) -> Type {
        // Inference compares declaration shapes without instantiating symbolic
        // user classes. Source-backed ABI declarations must nevertheless use
        // the same storage shape as checked values. Their declaration owns
        // this substitution; source access was checked at the written type site.
        // Checked method signatures can contain compiled instance names while
        // actual arguments already carry their logical generic structure.
        // Compare both through the same representation before matching shapes.
        let mut storage =
            ty.substitute_names(|name| self.generics.logical_types.get(name).cloned());
        let mut pending = vec![&mut storage];
        while let Some(node) = pending.pop() {
            if let Type::Generic(name, args) = node {
                let template = self.generics.classes.get(name).or_else(|| {
                    let resolved = self.resolve_static_call_class_quiet(name)?;
                    self.generics.classes.get(&QualifiedName::from_segments([
                        "$std",
                        "collections",
                        &resolved,
                    ]))
                });
                if let Some(template) = template
                    && let Some(Type::Array(element)) = &template.abi_storage
                    && let Type::Named(parameter) = element.as_ref()
                    && args.len() == template.type_params.len()
                    && let Some(index) = template
                        .type_params
                        .iter()
                        .position(|name| name == parameter)
                {
                    // Move the subtree: cloning it at each nested source array
                    // would make normalization quadratic in nesting depth.
                    *node = Type::Array(Box::new(args.swap_remove(index)));
                }
            }
            match node {
                Type::Array(element)
                | Type::FixedArray(element, _)
                | Type::Reference(element, _) => pending.push(element),
                Type::Generic(_, args) => pending.extend(args.iter_mut()),
                Type::Fn(args, result, _) | Type::Closure(args, result, _) => {
                    pending.extend(args.iter_mut());
                    pending.push(result);
                }
                _ => {}
            }
        }
        let storage = if self.symbols.interactions_enabled {
            storage.map_effect_clauses(|clause| {
                if clause.resolved.is_some() || clause.inferred.is_some() {
                    return clause.clone();
                }
                let mut resolved = (**clause).clone();
                resolved.resolved = Some(self.interaction_row(clause));
                std::sync::Arc::new(resolved)
            })
        } else {
            storage
        };
        storage.map_names(|name| {
            let identity = self.generic_type_identity(name);
            spellings
                .entry(identity.clone())
                .or_insert_with(|| name.clone());
            identity
        })
    }

    fn record_runtime_instance_name(&self, symbol: &str, source: &str, args: &[Type]) {
        let symbol = crate::semantic::ids::executable_name(symbol);
        if self
            .generics
            .registry
            .borrow()
            .runtime_names
            .contains_key(&symbol)
        {
            return;
        }
        let args = args
            .iter()
            .map(|arg| {
                let logical =
                    arg.substitute_names(|name| self.generics.logical_types.get(name).cloned());
                let canonical = logical.map_names(|name| {
                    let name = self.generics.nominal_aliases.get(name).unwrap_or(name);
                    self.generic_type_identity(name)
                });
                let canonical = if self.symbols.interactions_enabled {
                    canonical.without_effects()
                } else {
                    canonical
                };
                self.diagnostic_type_name(&canonical)
            })
            .collect::<Vec<_>>()
            .join(", ");
        self.generics
            .registry
            .borrow_mut()
            .runtime_names
            .insert(symbol.to_owned(), format!("{source}<{args}>"));
    }

    /// Query the shared declaration index without scanning or instantiating a body.
    pub(super) fn template_has_instance_method(&self, name: &str, method: &str) -> bool {
        let Some(template) = self.generics.classes.get(name) else {
            return false;
        };
        self.generics
            .registry
            .borrow()
            .method_templates
            .get(&(
                template.span.file_id,
                template.name.clone(),
                method.to_owned(),
            ))
            .is_some_and(|declaration| !declaration.is_static())
    }

    /// Restore source types and nominal aliases only in type slots of diagnostics.
    pub(super) fn diagnostic_type_name(&self, ty: &Type) -> String {
        let logical = ty.substitute_names(|name| self.generics.logical_types.get(name).cloned());
        type_name_with(&logical, |name| {
            self.generics.nominal_aliases.get(name).unwrap_or(name)
        })
    }

    /// Display a class using its declared generic parameters, so a diagnostic
    /// in a template body has the same spelling in every concrete instance.
    /// Only class-name slots use this helper; member names and fix text must
    /// retain their original spelling even when they match a generic class.
    pub(super) fn diagnostic_class_name(&self, name: &str) -> String {
        if let Some(canonical) = self.generics.nominal_aliases.get(name) {
            return canonical.clone();
        }
        let source = crate::semantic::ids::source_name(name);
        let source = source.as_str();
        if let Some(template) = self.generics.classes.get(source) {
            return format!("{source}<{}>", template.type_params.join(", "));
        }
        // A shared instance may carry the canonical defining-module spelling
        // rather than this checker's import alias. Resolve by declaration file
        // and source name, without searching every template or import.
        if let Some(class) = self.symbols.lookup_class(name) {
            let local = QualifiedName::new(&source).last_segment();
            let registry = self.generics.registry.borrow();
            if let Some(template) = registry
                .classes
                .get(&(class.declaration_span.file_id, local.to_owned()))
            {
                return format!("{source}<{}>", template.type_params.join(", "));
            }
        }
        name.to_owned()
    }

    fn abstract_checker(&self) -> TypeChecker {
        // Abstract checking has a separate symbol/output epoch: no symbolic
        // type or speculative body can escape into the concrete artifact set.
        let mut checker = TypeChecker::with_journal(&self.symbols.journal);
        checker.generics.registry = Rc::new(RefCell::new(TemplateRegistry::new(
            &self.generics.registry.borrow().journal,
        )));
        checker.capture_call_sites = self.generics.registry.borrow().capture_source_references;
        *checker.symbols = self.symbols.clone();
        checker.resolution = self.resolution.clone();
        checker.generics.functions = self.generics.functions.clone();
        checker.generics.classes = self.generics.classes.clone();
        checker.generics.function_paths = self.generics.function_paths.clone();
        checker.generics.class_paths = self.generics.class_paths.clone();
        // Symbols carry caller-owned nominal aliases. Their normalization map
        // must accompany them into the isolated checker; otherwise enum aliases
        // collapse to caller-local names that the provider cannot resolve.
        checker.generics.nominal_aliases = Rc::clone(&self.generics.nominal_aliases);
        checker.generics.registry.borrow_mut().module_paths =
            Rc::clone(&self.generics.registry.borrow().module_paths);
        checker.generics.registry.borrow_mut().classes =
            Rc::clone(&self.generics.registry.borrow().classes);
        checker.generics.abstract_check = true;
        checker.prechecks = self.prechecks.clone();
        checker.precheck_state = self.precheck_state.fork_context();
        // Declaration-scoped storage evidence is equally valid for symbolic
        // bodies. Dropping it makes generic callers lose known callback plans.
        checker.field_writes = self.field_writes.clone();
        checker.array_evidence = std::rc::Rc::clone(&self.array_evidence);
        checker
    }

    pub(crate) fn register_receiver_signature(&mut self, class: &ClassDecl) {
        self.register_class(class, None);
    }

    /// Reinstall the same deferred member bindings as a fresh class request.
    /// The queued bodies are hydrated lazily by the source owner.
    pub(crate) fn restore_receiver(
        &mut self,
        fragment: &ClassDecl,
        template: &ClassDecl,
        bindings: &HashMap<String, Type>,
    ) {
        let mut signature = class_signature(template);
        signature.name = fragment.name.clone();
        signature.type_params.clear();
        signature.bounds.clear();
        signature.methods.retain(|m| {
            m.constraint.as_ref().is_none_or(|bound| {
                bindings
                    .get(&bound.parameter)
                    .is_some_and(|arg| bound.alternatives.contains(arg))
            })
        });
        for m in &mut signature.methods {
            m.constraint = None;
        }
        let mut item = Item::Class(signature);
        substitute_item(&mut item, bindings);
        let Item::Class(mut shell) = item else {
            unreachable!()
        };
        self.register_receiver_signature(&shell);
        shell.fields.clear();
        shell.methods.clear();
        shell.constructors.clear();
        let mut registry = self.generics.registry.borrow_mut();
        registry.intern_class(template);
        registry.deferred_classes.insert(
            (fragment.span.file_id, fragment.name.clone()),
            Rc::new(DeferredClass {
                template: template.name.clone(),
                shell,
                bindings: bindings.clone(),
                generic_methods_only: false,
            }),
        );
    }

    pub(crate) fn receiver_template(
        &self,
        class: &ClassDecl,
    ) -> Option<(String, HashMap<String, Type>)> {
        let registry = self.generics.registry.borrow();
        let entry = registry
            .deferred_classes
            .get(&(class.span.file_id, class.name.clone()))?;
        Some((entry.template.clone(), entry.bindings.clone()))
    }

    #[cfg(test)]
    pub(crate) fn validate_generic_templates(
        &mut self,
        file: crate::diagnostics::FileId,
        program: &Program,
    ) {
        self.validate_template_owners(file, program, None, None, TemplatePass::Unit)
    }

    // Expansion owns type diagnostics and import uses. Contracts are
    // checked jointly, before expansion, against the same source revision.
    pub(crate) fn validate_template_region(
        &mut self,
        file: crate::diagnostics::FileId,
        program: &Program,
        selected: Option<Span>,
    ) {
        self.validate_template_owners(file, program, selected, None, TemplatePass::Declaration);
    }

    pub(crate) fn check_template_contract_region(
        &mut self,
        file: crate::diagnostics::FileId,
        program: &Program,
        lookup: &dyn Fn(FunctionId) -> Option<SourceSummary>,
    ) -> Box<TemplateFacts> {
        self.closed_world = Some(self.closed_world_unit());
        self.effect_queries = None;
        self.template_precheck = true;
        let hierarchy = self.effect_index.hierarchy.clone();
        self.prepare_effect_region(program, Some(hierarchy));
        for item in &program.items {
            match item {
                Item::Function(f) if f.type_params.is_empty() => self.check_function(f),
                Item::Class(c) if c.type_params.is_empty() => self.check_class(c),
                Item::Interface(i) if i.type_params.is_empty() => self.check_interface(i, None),
                _ => {}
            }
        }
        self.errors.clear();
        self.validate_template_owners(file, program, None, None, TemplatePass::Region(lookup));
        self.generics
            .template_facts
            .take()
            .expect("region evidence")
    }

    fn template_checker(&self, program: &Program, pass: TemplatePass<'_>) -> (TypeChecker, bool) {
        let mut checker = self.abstract_checker();
        let contracts = matches!(pass, TemplatePass::Region(_))
            || !matches!(pass, TemplatePass::Declaration)
                && program.items.iter().any(|item| match item {
                    Item::Function(f) => {
                        !f.type_params.is_empty() && !f.effect_contracts.is_empty()
                    }
                    Item::Class(c) => {
                        !c.type_params.is_empty()
                            && (c.base_class.is_some()
                                || !c.implements.is_empty()
                                || c.methods.iter().any(|m| !m.effect_contracts.is_empty()))
                    }
                    Item::Interface(i) => {
                        !i.type_params.is_empty()
                            && !i.template_checked
                            && (!i.extends.is_empty()
                                || i.methods.iter().any(|m| !m.effect_contracts.is_empty()))
                    }
                    _ => false,
                });
        if contracts {
            // Abstract effect evidence must be collected, not replayed from the
            // diagnostic-only template cache. It stays in this isolated checker.
            checker.prechecks = None;
            checker.effect_index = self.effect_index.clone();
            checker.effect_queries = self.effect_queries.clone();
            checker.indirect_lock = self.indirect_lock.clone();
            checker.expr_types = self.expr_types.clone();
            checker.resolved_calls = self.resolved_calls.clone();
            checker.effect_inputs.direct = self.effect_inputs.direct.clone();
            checker.effect_inputs.edges = self.effect_inputs.edges.clone();
            checker.closed_world = Some(self.closed_world_unit());
        }
        (checker, contracts)
    }

    fn validate_template_contracts(
        &mut self,
        checker: &mut TypeChecker,
        program: &Program,
        pass: TemplatePass<'_>,
    ) {
        use crate::semantic::call_graph::{CallGraph, CallSites};
        let mut graph = CallGraph::default();
        for &id in &checker.effect_index.callables {
            graph.merge(id, CallSites::default());
        }
        for (&id, sites) in &checker.resolved_calls {
            graph.merge(id, sites.clone());
        }
        for (&id, targets) in &checker.effect_inputs.edges {
            graph.merge(
                id,
                CallSites {
                    targets: targets.iter().copied().collect(),
                    ..Default::default()
                },
            );
        }
        // Abstract template bodies are judged by the same parameterized
        // summary as concrete bodies, without recording resident flow state.
        checker.refine_function_flow(program, &mut graph, false);
        let capture = matches!(pass, TemplatePass::Region(_))
            || self.generics.registry.borrow().retained_bindings.is_some();
        if let TemplatePass::Region(lookup) = pass {
            let mut inputs = HashMap::new();
            for (_, sites) in graph.iter() {
                for &target in &sites.targets {
                    if graph.get(&target).is_none()
                        && let Some(summary) = lookup(target)
                    {
                        inputs.insert(target, summary);
                    }
                }
            }
            checker.generics.contract_inputs = Some(Box::new(ContractInputs {
                summaries: inputs,
                refreshed: HashMap::new(),
                obligations: std::mem::take(&mut self.generics.template_contracts),
            }));
        }
        let effects = crate::compiler_db::effects::solve_unit(
            program,
            &graph,
            &checker.expr_types,
            None,
            &checker.effect_index.callables,
            &checker.effect_inputs.direct,
            |target| {
                if let Some(input) = checker
                    .generics
                    .contract_inputs
                    .as_ref()
                    .and_then(|m| m.summaries.get(target))
                {
                    return input.runtime;
                }
                self.effect_queries.as_ref().map_or_else(
                    || {
                        crate::compiler_db::effects::intrinsic_effects(target)
                            .unwrap_or(crate::semantic::effects::RuntimeEffects::MAY_PANIC)
                    },
                    |(queries, unit)| queries.external(*unit, target, &self.effect_index.imports),
                )
            },
        );
        if capture {
            let mut result = TemplateFacts::default();
            for (&id, sites) in graph.iter() {
                if !sites.targets.is_empty() {
                    result
                        .calls
                        .insert(id, sites.targets.iter().copied().collect());
                }
            }
            checker.generics.template_facts = Some(Box::new(result));
        }
        checker.report_effect_contracts(program, &graph, &effects.facts, true);
        self.generics.template_facts = checker.generics.template_facts.take();
    }

    /// The generic methods of a non-generic class are templates too: check
    /// each abstractly, once per owning class.
    fn validate_generic_method_templates(
        checker: &mut TypeChecker,
        file: crate::diagnostics::FileId,
        program: &Program,
        selected: Option<Span>,
    ) {
        for decl in program.items.iter().filter_map(|item| match item {
            Item::Class(c)
                if c.type_params.is_empty()
                    && c.span.file_id == file
                    && c.methods.iter().any(|m| {
                        !m.type_params.is_empty() && selected.is_none_or(|s| s == m.span)
                    }) =>
            {
                Some(c)
            }
            _ => None,
        }) {
            checker.generics.parameter_names.clear();
            checker.local.declared_type_params = Default::default();
            let receiver = decl.receiver_type();
            checker.precheck_operation(
                format!("abstract_method:{}:{}", file.0, decl.name),
                BodyId::fresh(),
                crate::compiler_db::syntax::input(decl),
                |state| {
                    if let Some(cache) = &state.prechecks {
                        cache.templates.set(cache.templates.get() + 1);
                    }
                    for m in decl.methods.iter().filter(|m| {
                        !m.type_params.is_empty() && selected.is_none_or(|span| span == m.span)
                    }) {
                        state.check_generic_method_template(m, decl, &receiver);
                    }
                    state.generics.pending.clear();
                },
            );
        }
    }

    pub(super) fn validate_template_owners(
        &mut self,
        file: crate::diagnostics::FileId,
        program: &Program,
        selected: Option<Span>,
        mut contributions: Option<&mut crate::compiler_db::resident::ImportUses>,
        pass: TemplatePass<'_>,
    ) {
        let (mut checker, contracts) = self.template_checker(program, pass);
        // The owning program supplies declaration order (including ties).
        // Lookup by the declared name excludes import aliases. A retained
        // edit supplies only its fragment and the full signature in the map.
        let mut checked_functions = HashSet::new();
        for item in &program.items {
            let Item::Function(decl) = item else { continue };
            if decl.type_params.is_empty() || decl.span.file_id != file {
                continue;
            }
            let Some(f) = self.generics.functions.get(&decl.name).cloned() else {
                continue;
            };
            if f.span != decl.span
                || selected.is_some_and(|span| span != f.span)
                || !checked_functions.insert((f.span, &decl.name))
            {
                continue;
            }
            checker.generics.parameter_names = f.type_params.iter().cloned().collect();
            checker.local.declared_type_params = f.type_params.iter().cloned().collect();
            let fixed = contributions
                .as_ref()
                .map(|_| checker.take_region_imports());
            checker.precheck_operation(
                format!("abstract_function:{}:{}", file.0, f.name),
                f.body.id,
                crate::compiler_db::syntax::input(&f),
                |state| {
                    if let Some(cache) = &state.prechecks {
                        cache.templates.set(cache.templates.get() + 1);
                    }
                    for name in &f.type_params {
                        if name == &f.name
                            || state.symbols.lookup_class(name).is_some()
                            || state.symbols.lookup_enum(name).is_some()
                            || state.symbols.lookup_interface(name).is_some()
                            || state.generics.classes.contains_key(name)
                        {
                            state.generic_error(
                        f.span,
                        format!("type parameter `{name}` shadows an existing type or declaration"),
                    );
                        }
                    }
                    state.generics.parameter_bounds = state.validate_declared_bounds(&f.bounds);
                    state.check_function(&f);
                    state.generics.parameter_bounds.clear();
                    state.generics.pending.clear();
                },
            );
            if let (Some(uses), Some(fixed)) = (&mut contributions, fixed) {
                uses.record(
                    FunctionId::free(&f.name),
                    std::mem::replace(&mut checker.analysis_symbols.used_imports, fixed),
                );
            }
        }
        let mut checked_classes = HashSet::new();
        for item in &program.items {
            let Item::Class(decl) = item else { continue };
            if decl.type_params.is_empty() || decl.span.file_id != file {
                continue;
            }
            let Some(c) = self.generics.classes.get(&decl.name).cloned() else {
                continue;
            };
            if !checked_classes.insert((c.span, &decl.name)) {
                continue;
            }
            checker.generics.parameter_names = c.type_params.iter().cloned().collect();
            checker.local.declared_type_params = c.type_params.iter().cloned().collect();
            checker.precheck_operation(
                format!("abstract_class:{}:{}", file.0, c.name),
                BodyId::fresh(),
                crate::compiler_db::syntax::input(&c),
                |state| {
                    if let Some(cache) = &state.prechecks {
                        cache.templates.set(cache.templates.get() + 1);
                    }
                    for name in &c.type_params {
                        if name == &c.name
                            || state.symbols.lookup_class(name).is_some()
                            || state.symbols.lookup_enum(name).is_some()
                            || state.symbols.lookup_interface(name).is_some()
                            || state.generics.classes.contains_key(name)
                        {
                            state.generic_error(
                        c.span,
                        format!("type parameter `{name}` shadows an existing type or declaration"),
                    );
                        }
                    }
                    state.generics.parameter_bounds = state.validate_declared_bounds(&c.bounds);
                    state.register_class(&c, None);
                    if contracts {
                        for m in &decl.methods {
                            if selected.is_none_or(|span| m.span == span) {
                                state
                                    .effect_index
                                    .callables
                                    .insert(FunctionId::method(TypeId::local(&c.name), &m.name));
                            }
                        }
                    }
                    if matches!(pass, TemplatePass::Region(_)) {
                        state.check_class(decl);
                    } else if let Some(span) = selected {
                        let mut region = c.as_ref().clone();
                        region.methods.retain(|m| m.span == span);
                        region.constructors.retain(|ctor| ctor.span == span);
                        state.check_class(&region);
                    } else {
                        state.check_class_with_imports(&c, contributions.as_deref_mut());
                    }
                    state.generics.parameter_bounds.clear();
                    state.generics.pending.clear();
                },
            );
        }
        Self::validate_generic_method_templates(&mut checker, file, program, selected);
        // Annotated generic defaults need checking even without an instance.
        // Check their sibling defaults too, so self-helper edges retain evidence.
        for interface in program.items.iter().filter_map(|item| match item {
            Item::Interface(i)
                if !i.type_params.is_empty()
                    && !i.template_checked
                    && i.span.file_id == file
                    && (matches!(pass, TemplatePass::Region(_))
                        || !i.extends.is_empty()
                        || i.methods.iter().any(|m| {
                            m.default_body.is_some() && !m.effect_contracts.is_empty()
                        })) =>
            {
                Some(i)
            }
            _ => None,
        }) {
            checker.generics.parameter_names = interface.type_params.iter().cloned().collect();
            checker.local.declared_type_params = interface.type_params.iter().cloned().collect();
            // Declaration diagnostics belong to `check_interface_header`.
            checker.generics.parameter_bounds = checker
                .symbols
                .lookup_interface(&interface.name)
                .map(|info| {
                    info.bounds.iter().cloned().fold(
                        HashMap::<String, Vec<Type>>::new(),
                        |mut map, (parameter, bounds)| {
                            map.entry(parameter).or_default().extend(bounds);
                            map
                        },
                    )
                })
                .unwrap_or_default();
            for method in &interface.methods {
                if method.default_body.is_some() {
                    let id = interface_default_effect_id(&interface.name, &method.name);
                    checker.effect_index.callables.insert(id);
                    checker
                        .effect_inputs
                        .edges
                        .entry(FunctionId::method(
                            TypeId::from_source_name(&interface.name),
                            &method.name,
                        ))
                        .or_default()
                        .insert(id);
                }
            }
            for method in &interface.methods {
                if method.default_body.is_some() {
                    checker.check_interface_default_body(method, interface);
                    checker.generics.pending.clear();
                }
            }
        }
        if contracts {
            if matches!(pass, TemplatePass::Region(_)) {
                checker.errors.clear();
            }
            self.validate_template_contracts(&mut checker, program, pass);
            self.generics
                .template_contracts
                .extend(std::mem::take(&mut checker.generics.template_contracts));
        } else {
            // The declaration producer has established an empty obligation
            // set. Retain that fact even when no abstract effect solve is needed.
            self.retain_contract_obligations(program, true, &[]);
        }
        self.analysis_symbols
            .used_imports
            .extend(std::mem::take(&mut checker.analysis_symbols.used_imports));
        if checker.capture_call_sites {
            self.generics
                .source_symbols
                .extend(checker.analysis_symbols);
        }
        self.generics
            .rejected_parameter_methods
            .extend(checker.generics.rejected_parameter_methods);
        self.generics
            .abstract_bound_sites
            .extend(checker.generics.abstract_bound_sites);
        self.generics
            .rejected_bound_sites
            .extend(checker.generics.rejected_bound_sites);
        self.errors.extend(checker.errors);
    }

    pub(crate) fn register_instance_signature(&mut self, f: &FunctionDecl) {
        let params = self.normalize_param_types(&f.params);
        let param_infos = self.normalize_param_infos(&f.params);
        let return_type = self.normalize_type(
            &f.return_type,
            f.return_type_span.as_deref().copied().unwrap_or(f.span),
        );
        self.symbols.define_func(
            f.name.clone(),
            FuncInfo {
                effect_contracts: f.effect_contracts.clone(),
                pure: f
                    .effect_contracts
                    .iter()
                    .any(|a| a.kind == EffectContractKind::Pure),
                native: None,
                foreign: false,
                sending: false,
                params,
                param_infos,
                return_type,
                public: f.public(),
                declaration_span: f.span,
                module_path: None,
                constant: None,
                bounds: Vec::new(),
            },
        );
    }
    pub(crate) fn check_generic_instance(&mut self, instance: Instantiation) {
        if let Some(cache) = self.prechecks.clone()
            && !self.symbols.journal.is_active()
        {
            let (name, file, id) = match &instance.item {
                Item::Effect(_) => unreachable!("markers are never generic instances"),
                Item::Function(f) => (f.name.clone(), f.span.file_id, f.body.id),
                Item::Class(c) => (
                    if instance.kind.is_method_fragment() {
                        QualifiedName::join(&c.name, &c.methods[0].name)
                    } else {
                        c.name.clone()
                    },
                    c.span.file_id,
                    c.methods.first().map_or_else(BodyId::fresh, |m| m.body.id),
                ),
                Item::Interface(i) => (i.name.clone(), i.span.file_id, BodyId::fresh()),
                Item::Enum(_) => unreachable!(),
            };
            let syntax = crate::compiler_db::syntax::identified_input(&instance);
            self.precheck_operation(
                format!("instance:{}:{name}", file.0),
                id,
                syntax,
                |checker| {
                    cache.instances.set(cache.instances.get() + 1);
                    checker.check_generic_instance(instance);
                },
            );
            return;
        }

        self.register_shared_instantiation_types(&instance.classes);
        let item = instance.item;
        match &item {
            Item::Effect(_) => {}
            Item::Function(f) => {
                self.register_instance_signature(f);
                self.check_function(f);
            }
            Item::Class(c) if instance.kind.is_method_fragment() => {
                let receiver = c.receiver_type();
                let method = &c.methods[0];
                let foreign_default = self
                    .generics
                    .default_copies
                    .get(&c.name)
                    .is_some_and(|copies| copies.contains_key(&method.name));
                if !foreign_default && !method.is_default_injected {
                    self.check_method(method, c, &receiver);
                }
            }
            Item::Class(c) => {
                self.register_class(c, None);
                let receiver = self.cached_class_validation(c);
                self.check_static_property_initializers(c);
                self.cached_class_defaults(c);
                for method in &c.methods {
                    if !method.is_static() && (method.is_open() || method.is_override()) {
                        self.request_class_method(&c.name, &method.name);
                    }
                }
                for ctor in &c.constructors {
                    self.check_constructor(ctor, c, &receiver);
                }
            }
            Item::Interface(i) => {
                self.register_interface(i, None);
                self.check_interface(i, None);
            }
            Item::Enum(_) => unreachable!(),
        }
        let mut item = item;
        if !instance.kind.is_method_fragment()
            && let Item::Class(class) = &mut item
        {
            class.methods.clear();
        }
        self.generics.emitted.push(item);
    }

    /// Nominal snapshots of a class predate its generic method copies: add
    /// each copy's signature to the snapshots of its class.
    fn add_method_copies_to_snapshots(&self, program: &mut Program) {
        if self.generics.method_copies.is_empty() {
            return;
        }
        let mut copies: HashMap<(crate::diagnostics::FileId, &str), Vec<(&String, &MethodInfo)>> =
            HashMap::new();
        for (_, (file, local, name, info)) in self.generics.method_copies.iter() {
            copies
                .entry((*file, local.as_str()))
                .or_default()
                .push((name, info));
        }
        for (_, ty) in &mut program.instantiation_types {
            let InstantiationType::Class(class) = ty else {
                continue;
            };
            let local = QualifiedName::new(&class.name).last_segment().to_string();
            if let Some(methods) = copies.get(&(class.declaration_span.file_id, local.as_str())) {
                for (name, info) in methods {
                    class.methods.insert((*name).clone(), (*info).clone());
                }
            }
        }
    }

    pub(crate) fn expand_generics(&mut self, program: &mut Program, ids: &mut FreshIds) {
        let mut imports = Vec::new();
        let mut modules = HashSet::new();
        for import in std::mem::take(&mut program.imports) {
            let local = import
                .alias
                .as_deref()
                .unwrap_or_else(|| QualifiedName::new(&import.path).last_segment());
            let path = self
                .generics
                .function_paths
                .get(local)
                .or_else(|| self.generics.class_paths.get(local));
            if let Some(path) = path
                && let Some((module, _)) = QualifiedName::new(&import.path).split_last()
            {
                if modules.insert(path.clone()) {
                    imports.push(ImportDecl {
                        path: module.to_string(),
                        alias: Some(path.clone()),
                        span: import.span,
                    });
                }
            } else {
                imports.push(import);
            }
        }
        program.imports = imports;
        program.items.retain(|item| match item {
            Item::Function(f) => f.type_params.is_empty(),
            Item::Class(c) => c.type_params.is_empty(),
            _ => true,
        });
        // A generic method's copies are ordinary methods of its owner; the
        // template itself was checked abstractly and is not lowered. An
        // interface's generic requirement was checked against its
        // implementations here and is satisfied by the copies' templates, so
        // the monomorphic program keeps neither.
        let mut classes = HashMap::new();
        for (index, item) in program.items.iter_mut().enumerate() {
            match item {
                Item::Class(c) if c.has_generic_methods() => {
                    c.methods.retain(|m| m.type_params.is_empty());
                    classes.insert(c.name.clone(), index);
                }
                Item::Interface(i) => i.methods.retain(|m| m.type_params.is_empty()),
                _ => {}
            }
        }
        // Generic interfaces stay as declarations, but the templates their
        // defaults call are gone: their abstract check already ran.
        for item in &mut program.items {
            if let Item::Interface(i) = item
                && !i.type_params.is_empty()
            {
                i.template_checked = true;
            }
        }
        // A signature item precedes its body fragments in the work queue.
        // Merge once with an index, never scan all classes for each method.
        for item in std::mem::take(&mut self.generics.emitted) {
            if let Item::Class(mut class) = item {
                if let Some(&index) = classes.get(&class.name) {
                    let Item::Class(existing) = &mut program.items[index] else {
                        unreachable!()
                    };
                    existing.methods.append(&mut class.methods);
                } else {
                    classes.insert(class.name.clone(), program.items.len());
                    program.items.push(Item::Class(class));
                }
            } else {
                program.items.push(item);
            }
        }
        if !self.generics.default_copies.is_empty() {
            for item in &mut program.items {
                let Item::Class(c) = item else { continue };
                let Some(copies) = self.generics.default_copies.get(&c.name) else {
                    continue;
                };
                for m in &mut c.methods {
                    let Some((instance, index)) = copies.get(&m.name) else {
                        continue;
                    };
                    let Some(body) = instance.methods[*index].default_body.as_ref() else {
                        continue;
                    };
                    // The copy now shares the instance's body, checked and
                    // lowered in the interface's unit.
                    m.body = body.clone();
                    m.is_default_injected = true;
                }
            }
        }
        program.instantiation_types = self
            .generics
            .imported_types
            .iter()
            .map(|(name, info)| (name.clone(), info.as_ref().clone()))
            .collect();
        program.instantiation_types.sort_by(|a, b| a.0.cmp(&b.0));
        self.add_method_copies_to_snapshots(program);
        for item in &mut program.items {
            visit_item(
                item,
                &mut |ty| {
                    let Some(normalized) = self.normalized_types.get(ty) else {
                        return ty.clone();
                    };
                    // The final checker needs the original qualification even
                    // when the first pass resolved a module alias to a builtin.
                    let mut qualified = HashMap::new();
                    ty.map_names(|name| {
                        let path = QualifiedName::new(name);
                        if let Some((module, item)) = path.split_last()
                            && (module == "std::collections"
                                || self
                                    .imported_std_modules
                                    .get(module)
                                    .is_some_and(|m| m.module == "collections"))
                        {
                            qualified
                                .entry(item.to_owned())
                                .or_insert_with(|| name.clone());
                        }
                    });
                    if qualified.is_empty() {
                        return normalized.clone();
                    }
                    normalized.map_names(|name| qualified.get(name).unwrap_or(name).clone())
                },
                &mut |expr| {
                    if let Some(name) = self.generics.calls.get(&expr.id())
                        && let Some(method) = name.strip_prefix(METHOD_RENAME)
                    {
                        rename_generic_method_call(expr, method);
                    } else if let Some(name) = self.generics.calls.get(&expr.id()) {
                        if let Expr {
                            kind: ExprKind::Call { data: c },
                            span: _c_span,
                            id: _c_id,
                            ..
                        } = expr
                        {
                            if let Some((class, method)) = QualifiedName::new(&name).split_last() {
                                *expr = Expr {
                                    kind: ExprKind::StaticCall {
                                        data: Box::new(StaticCallExpr {
                                            spawn: c.spawn,
                                            class: class.into(),
                                            method: method.into(),
                                            type_args: Vec::new(),
                                            method_type_args: Vec::new(),
                                            args: std::mem::take(&mut c.args),
                                            method_span: _c_span.to_owned(),
                                        }),
                                    },
                                    span: _c_span.to_owned(),
                                    id: _c_id.to_owned(),
                                };
                            } else {
                                c.callee = name.clone();
                                c.type_args.clear();
                            }
                        } else if let Expr {
                            kind: ExprKind::StaticCall { data: c },
                            ..
                        } = expr
                            && let Some((class, method)) = QualifiedName::new(&name).split_last()
                        {
                            c.class = class.into();
                            c.method = method.into();
                            c.type_args.clear();
                        }
                    }
                    if let Some(name) = self.generics.objects.get(&expr.id()) {
                        match expr {
                            Expr {
                                kind: ExprKind::ObjectLiteral { data: c },
                                ..
                            } => {
                                c.class = name.clone();
                                c.type_args.clear();
                            }
                            Expr {
                                kind: ExprKind::New { data: c },
                                ..
                            } => {
                                c.class_name = name.clone();
                                c.type_args.clear();
                            }
                            Expr {
                                kind: ExprKind::StaticCall { data: c },
                                ..
                            } => {
                                c.class = name.clone();
                                c.type_args.clear();
                            }
                            _ => {}
                        }
                    }
                },
                true,
                false,
                None,
                ids,
            );
        }
    }
}

/// Point a generic method call at its concrete copy `method`.
fn rename_generic_method_call(expr: &mut Expr, method: &str) {
    match &mut expr.kind {
        ExprKind::MethodCall { data } => {
            data.method = method.to_string().into();
            data.type_args.clear();
        }
        ExprKind::StaticCall { data } => {
            data.method = method.to_string();
            data.method_type_args.clear();
        }
        ExprKind::Call { data } => {
            let class = QualifiedName::new(&data.callee)
                .qualifier()
                .unwrap_or_default()
                .to_string();
            let call = StaticCallExpr {
                spawn: data.spawn,
                class,
                method: method.to_string(),
                type_args: Vec::new(),
                method_type_args: Vec::new(),
                args: std::mem::take(&mut data.args),
                method_span: expr.span,
            };
            expr.kind = ExprKind::StaticCall {
                data: Box::new(call),
            };
        }
        _ => {}
    }
}

pub(crate) fn substitute_item(item: &mut Item, bindings: &HashMap<String, Type>) -> FreshIds {
    let mut ids = FreshIds::default();
    visit_item(
        item,
        &mut |ty| crate::semantic::generic_inference::substitute(ty, bindings),
        &mut |_| {},
        true,
        true,
        None,
        &mut ids,
    );
    ids
}

fn visit_item(
    item: &mut Item,
    ty: &mut impl FnMut(&Type) -> Type,
    expr: &mut impl FnMut(&mut Expr),
    fresh: bool,
    preserve_interface_defaults: bool,
    static_receiver: Option<(&str, &str)>,
    ids: &mut FreshIds,
) {
    let mut blocks = Vec::new();
    let mut initializers = Vec::new();
    match item {
        Item::Effect(_) => {}
        Item::Function(f) => {
            for p in &mut f.params {
                p.ty = ty(&p.ty);
            }
            f.return_type = ty(&f.return_type);
            initializers.extend(f.requires.iter_mut().chain(&mut f.ensures));
            blocks.push(&mut f.body);
        }
        Item::Class(c) => {
            if let Some(storage) = &mut c.abi_storage {
                *storage = ty(storage);
            }
            for t in &mut c.implements {
                *t = ty(t);
            }
            for f in &mut c.fields {
                f.ty = ty(&f.ty);
                if let Some(e) = &mut f.initializer {
                    initializers.push(e);
                }
            }
            for m in &mut c.methods {
                // Nongeneric interface defaults retain their defining body and scope.
                // The final program-wide ID pass remaps all shared copies together.
                for p in &mut m.params {
                    p.ty = ty(&p.ty);
                }
                m.return_type = ty(&m.return_type);
                if !(preserve_interface_defaults && m.is_default_injected) {
                    blocks.push(&mut m.body);
                }
            }
            for c in &mut c.constructors {
                for p in &mut c.params {
                    p.ty = ty(&p.ty);
                }
                blocks.push(&mut c.body);
            }
        }
        Item::Enum(e) => {
            for v in &mut e.variants {
                for t in &mut v.payload {
                    *t = ty(t);
                }
            }
        }
        Item::Interface(i) => {
            if let Some(t) = &mut i.instance_of {
                *t = ty(t);
            }
            for m in &mut i.methods {
                for p in &mut m.params {
                    p.ty = ty(&p.ty);
                }
                m.return_type = ty(&m.return_type);
                if let Some(b) = &mut m.default_body {
                    blocks.push(b);
                }
            }
        }
    }
    let mut nodes: Vec<_> = initializers.into_iter().map(NodeMut::Expr).collect();
    for b in blocks {
        if fresh {
            b.id = ids.body(b.id);
        }
        nodes.extend(b.stmts.iter_mut().map(NodeMut::Stmt));
    }
    while let Some(node) = nodes.pop() {
        match node {
            NodeMut::Expr(e) => {
                expr(e);
                match e {
                    Expr {
                        kind: ExprKind::Call { data: c },
                        ..
                    } => {
                        for t in &mut c.type_args {
                            *t = ty(t);
                        }
                    }
                    Expr {
                        kind: ExprKind::StaticCall { data: c },
                        ..
                    } => {
                        if c.type_args.is_empty()
                            && let Some((template, receiver)) = static_receiver
                            && c.class == template
                        {
                            c.class = receiver.to_string();
                        }
                        for t in c.type_args.iter_mut().chain(&mut c.method_type_args) {
                            *t = ty(t);
                        }
                    }
                    Expr {
                        kind: ExprKind::MethodCall { data: c },
                        ..
                    } => {
                        for t in &mut c.type_args {
                            *t = ty(t);
                        }
                    }
                    Expr {
                        kind: ExprKind::StaticField { data: c },
                        ..
                    } => {
                        if let Some((template, receiver)) = static_receiver
                            && c.class == template
                        {
                            c.class = receiver.to_string();
                        }
                    }
                    Expr {
                        kind: ExprKind::New { data: c },
                        ..
                    } => {
                        for t in &mut c.type_args {
                            *t = ty(t);
                        }
                    }
                    Expr {
                        kind: ExprKind::ObjectLiteral { data: c },
                        ..
                    } => {
                        for t in &mut c.type_args {
                            *t = ty(t);
                        }
                    }
                    Expr {
                        kind: ExprKind::Lambda { data: l },
                        ..
                    } => {
                        for p in &mut l.params {
                            if let Some(t) = &mut p.ty {
                                *t = ty(t);
                            }
                        }
                        if let Some(t) = &mut l.return_type {
                            *t = ty(t);
                        }
                        if fresh && let LambdaBody::Block(b) = &mut l.body {
                            b.id = ids.body(b.id);
                        }
                    }
                    _ => {}
                }
                if fresh {
                    fresh_expr(e, ids);
                }
                NodeMut::Expr(e).for_each_child(|n| nodes.push(n));
            }
            NodeMut::Stmt(s) => {
                if let Stmt::StaticFieldAssign(assign) = s
                    && let Some((template, receiver)) = static_receiver
                    && assign.class == template
                {
                    assign.class = receiver.to_string();
                }
                if let Stmt::Let(l) = s
                    && let Some(t) = &mut l.ty
                {
                    *t = ty(t);
                }
                if fresh {
                    match s {
                        Stmt::If(v) => {
                            v.then_block.id = ids.body(v.then_block.id);
                            if let Some(b) = &mut v.else_block {
                                b.id = ids.body(b.id);
                            }
                        }
                        Stmt::While(v) => v.body.id = ids.body(v.body.id),
                        Stmt::For(v) => v.body.id = ids.body(v.body.id),
                        Stmt::Lock(v) => v.body.id = ids.body(v.body.id),
                        Stmt::Defer(v) => {
                            if let DeferBody::Block(b) = &mut v.body {
                                b.id = ids.body(b.id);
                            }
                        }
                        _ => {}
                    }
                }
                NodeMut::Stmt(s).for_each_child(|n| nodes.push(n));
            }
        }
    }
}
fn fresh_expr(e: &mut Expr, ids: &mut FreshIds) {
    match &mut e.kind {
        ExprKind::Select { data: v } => {
            for c in &mut v.cases {
                c.body.id = ids.body(c.body.id);
            }
        }
        ExprKind::Match { data: v } => {
            for a in &mut v.arms {
                let id = match &mut a.pattern {
                    Pattern::Wildcard(_, id)
                    | Pattern::LiteralBool(_, _, id)
                    | Pattern::LiteralString(_, _, id)
                    | Pattern::LiteralChar(_, _, id)
                    | Pattern::LiteralInt(_, _, id)
                    | Pattern::Binding { id, .. }
                    | Pattern::EnumVariant { id, .. }
                    | Pattern::EnumVariantTuple { id, .. }
                    | Pattern::ClassDowncast { id, .. } => id,
                };
                *id = ids.pattern(*id);
                if let MatchBody::Block(b) = &mut a.body {
                    b.id = ids.body(b.id);
                }
            }
        }
        _ => {}
    }
    e.id = ids.expr(e.id);
}

#[cfg(test)]
mod semantic_fact_identity_tests;

impl Generics {
    pub(super) fn journal_value(
        &self,
        key: &super::precheck_journal::Key,
        raw: bool,
    ) -> serde_json::Value {
        // Read through the journal, or its raw output for snapshots.
        macro_rules! value {
            ($map:expr) => {
                if raw {
                    $map.output_value(key)
                } else {
                    $map.read_value(key)
                }
            };
        }
        let registry = self.registry.borrow();
        match key.field.as_str() {
            "generic.rejected_parameter_methods" => value!(self.rejected_parameter_methods),
            "generic.abstract_bound_sites" => value!(self.abstract_bound_sites),
            "generic.rejected_bound_sites" => value!(self.rejected_bound_sites),
            "registry.module_paths" => value!(registry.module_paths),
            "registry.requested" => value!(registry.requested),
            "registry.nominal_types" => value!(registry.nominal_types),
            "registry.requested_methods" => value!(registry.requested_methods),
            "registry.deferred_classes" => value!(registry.deferred_classes),
            "registry.method_templates" => value!(registry.method_templates),
            "registry.instantiated_classes" => value!(registry.instantiated_classes),
            "registry.static_views" => value!(registry.static_views),
            "registry.functions" => value!(registry.functions),
            "registry.classes" => value!(registry.classes),
            "registry.interfaces" => value!(registry.interfaces),
            "registry.interface_instances" => value!(registry.interface_instances),
            "registry.runtime_names" => value!(registry.runtime_names),
            "origins.bodies" => value!(registry.origins.bodies),
            "origins.initializers" => value!(registry.origins.initializers),
            "generic.functions" => value!(self.functions),
            "generic.classes" => value!(self.classes),
            "generic.instances" => value!(self.instances),
            "generic.imported_types" => value!(self.imported_types),
            "generic.logical_types" => value!(self.logical_types),
            "generic.nominal_aliases" => value!(self.nominal_aliases),
            "generic.calls" => value!(self.calls),
            "generic.function_paths" => value!(self.function_paths),
            "generic.class_paths" => value!(self.class_paths),
            "generic.objects" => value!(self.objects),
            "generic.default_copies" => value!(self.default_copies),
            "generic.method_copies" => value!(self.method_copies),
            _ => serde_json::Value::Null,
        }
    }
    pub(super) fn validate_journal_key(
        &self,
        key: &super::precheck_journal::Key,
    ) -> anyhow::Result<()> {
        let registry = self.registry.borrow();
        match key.field.as_str() {
            "generic.rejected_parameter_methods" => {
                self.rejected_parameter_methods.validate_key(key)
            }
            "generic.abstract_bound_sites" => self.abstract_bound_sites.validate_key(key),
            "generic.rejected_bound_sites" => self.rejected_bound_sites.validate_key(key),
            "registry.module_paths" => registry.module_paths.validate_key(key),
            "registry.requested" => registry.requested.validate_key(key),
            "registry.nominal_types" => registry.nominal_types.validate_key(key),
            "registry.requested_methods" => registry.requested_methods.validate_key(key),
            "registry.deferred_classes" => registry.deferred_classes.validate_key(key),
            "registry.method_templates" => registry.method_templates.validate_key(key),
            "registry.instantiated_classes" => registry.instantiated_classes.validate_key(key),
            "registry.static_views" => registry.static_views.validate_key(key),
            "registry.functions" => registry.functions.validate_key(key),
            "registry.classes" => registry.classes.validate_key(key),
            "registry.interfaces" => registry.interfaces.validate_key(key),
            "registry.interface_instances" => registry.interface_instances.validate_key(key),
            "registry.runtime_names" => registry.runtime_names.validate_key(key),
            "origins.bodies" => registry.origins.bodies.validate_key(key),
            "origins.initializers" => registry.origins.initializers.validate_key(key),
            "generic.functions" => self.functions.validate_key(key),
            "generic.classes" => self.classes.validate_key(key),
            "generic.instances" => self.instances.validate_key(key),
            "generic.imported_types" => self.imported_types.validate_key(key),
            "generic.logical_types" => self.logical_types.validate_key(key),
            "generic.nominal_aliases" => self.nominal_aliases.validate_key(key),
            "generic.calls" => self.calls.validate_key(key),
            "generic.function_paths" => self.function_paths.validate_key(key),
            "generic.class_paths" => self.class_paths.validate_key(key),
            "generic.objects" => self.objects.validate_key(key),
            "generic.default_copies" => self.default_copies.validate_key(key),
            "generic.method_copies" => self.method_copies.validate_key(key),
            _ => anyhow::bail!("unknown generic dependency field"),
        }
    }
    pub(super) fn replay_budget_allows(
        &self,
        writes: &[(super::precheck_journal::Key, serde_json::Value)],
    ) -> bool {
        let registry = self.registry.borrow();
        let extra = writes
            .iter()
            .filter(|(key, value)| {
                key.field == "registry.requested"
                    && value.get(0) == Some(&serde_json::Value::Bool(true))
            })
            .filter(|(key, _)| {
                key.key
                    .as_ref()
                    .and_then(|k| serde_json::from_value::<InstantiationKey>(k.clone()).ok())
                    .is_some_and(|key| !registry.requested.raw().contains_key(&key))
            })
            .count();
        registry.requested.raw().len() + extra <= 4096
    }
    pub(super) fn restore_journal(
        &mut self,
        key: &super::precheck_journal::Key,
        value: serde_json::Value,
    ) -> anyhow::Result<()> {
        restore_name_provenance(key, &value)?;
        let mut registry = self.registry.borrow_mut();
        match key.field.as_str() {
            "generic.rejected_parameter_methods" => {
                self.rejected_parameter_methods.restore_value(key, value)?
            }
            "generic.abstract_bound_sites" => {
                self.abstract_bound_sites.restore_value(key, value)?
            }
            "generic.rejected_bound_sites" => {
                self.rejected_bound_sites.restore_value(key, value)?
            }
            "registry.module_paths" => {
                Rc::make_mut(&mut registry.module_paths).restore_value(key, value)?
            }
            "registry.requested" => registry.requested.restore_value(key, value)?,
            "registry.nominal_types" => registry.nominal_types.restore_value(key, value)?,
            "registry.instantiated_classes" => {
                registry.instantiated_classes.restore_value(key, value)?
            }
            "registry.static_views" => registry.static_views.restore_value(key, value)?,
            "registry.deferred_classes" => registry.deferred_classes.restore_value(key, value)?,
            "registry.method_templates" => registry.method_templates.restore_value(key, value)?,
            "registry.requested_methods" => registry.requested_methods.restore_value(key, value)?,
            "registry.functions" => registry.functions.restore_value(key, value)?,
            "registry.classes" => Rc::make_mut(&mut registry.classes).restore_value(key, value)?,
            "registry.interfaces" => registry.interfaces.restore_value(key, value)?,
            "registry.interface_instances" => {
                registry.interface_instances.restore_value(key, value)?
            }
            "registry.runtime_names" => registry.runtime_names.restore_value(key, value)?,
            "origins.bodies" => registry.origins.bodies.restore_value(key, value)?,
            "origins.initializers" => registry.origins.initializers.restore_value(key, value)?,
            "generic.functions" => self.functions.restore_value(key, value)?,
            "generic.classes" => self.classes.restore_value(key, value)?,
            "generic.instances" => self.instances.restore_value(key, value)?,
            "generic.imported_types" => self.imported_types.restore_value(key, value)?,
            "generic.logical_types" => self.logical_types.restore_value(key, value)?,
            "generic.nominal_aliases" => {
                Rc::make_mut(&mut self.nominal_aliases).restore_value(key, value)?
            }
            "generic.calls" => self.calls.restore_value(key, value)?,
            "generic.function_paths" => self.function_paths.restore_value(key, value)?,
            "generic.class_paths" => self.class_paths.restore_value(key, value)?,
            "generic.objects" => self.objects.restore_value(key, value)?,
            "generic.default_copies" => self.default_copies.restore_value(key, value)?,
            "generic.method_copies" => self.method_copies.restore_value(key, value)?,
            _ => anyhow::bail!("unknown generic replay field"),
        }
        Ok(())
    }
}

#[cfg(test)]
mod carried_enum_tests;
