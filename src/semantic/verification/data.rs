//! Shared immutable data model for proof and contract comparison.
use super::encode::integer_bounds;
use super::*;
use crate::compiler_db::resident::fields::Query;
use crate::id_collections::IdMap;
use crate::module::UnitId;
use crate::parser::ast::ExprKind;
use crate::semantic::field_writes::FieldWrites;
use crate::semantic::ids::FunctionId;
use error::FailureKind::Unsupported;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

#[derive(Clone)]
pub(super) struct Constructor {
    pub name: String,
    pub fields: Vec<(String, Type)>,
    /// Only an implicit record constructor directly accepts these field values.
    pub memberwise: bool,
}
#[derive(Default)]
pub(super) struct DataTypes<'a> {
    pub symbol_namespace: &'a str,
    pub targets: Option<&'a IdMap<ExprId, String>>,
    pub calls: Option<&'a crate::semantic::intrinsics::BuiltinCalls>,
    pub imports: Vec<Arc<modular::Export>>,
    pub roots: HashMap<String, Vec<Type>>,
    pub field_edges: usize,
    pub type_edges: usize,
    pub definitions: String,
    pub contracts: HashMap<String, Vec<Type>>,
    pub identities: HashMap<String, String>,
    pub public: HashMap<String, String>,
    pub visits: usize,
    pub models: Models,
    pub bindings: Bindings,
}

type Fields = Arc<HashMap<String, (usize, Type)>>;
type Variants = Arc<HashMap<String, usize>>;
type Fragment = (Arc<std::sync::OnceLock<String>>, Arc<[Type]>);

/// Shape and height are frozen with the declaration. The first occurrence
/// suffices for ordering a repeated child's error. Encoding still uses every
/// field in declaration order. Updates share all unaffected paths.
#[derive(Clone, Default)]
struct Slots {
    positions: Arc<HashMap<Type, usize>>,
    errors: im::OrdMap<usize, VerificationError>,
    mutable: im::HashSet<usize>,
}

impl Slots {
    fn update(&mut self, at: usize, error: Option<&VerificationError>, mutable: bool) {
        if let Some(error) = error {
            self.errors.insert(at, error.clone());
        } else {
            self.errors.remove(&at);
        }
        if mutable {
            self.mutable.insert(at);
        } else {
            self.mutable.remove(&at);
        }
    }
    fn failure(&self, t: &Type) -> Option<VerificationError> {
        if let Some((_, error)) = self.errors.get_min() {
            return Some(error.clone());
        }
        (!self.mutable.is_empty()).then(|| {
            Unsupported.error(if frozen_element(t).is_some() {
                "mutable array elements require an unsupported alias model"
            } else {
                "nested mutable records require an unsupported alias model"
            })
        })
    }
}

/// Persistent checked views. A fork shares all unchanged slots and encodings.
/// Checker tables, reports, query roots and solver buffers are request-local.
#[derive(Clone, Default)]
pub(crate) struct Models {
    pub(super) constructors: im::HashMap<Type, Arc<Vec<Constructor>>>,
    pub(super) fragments: im::HashMap<Type, Fragment>,
    pub(super) fields: im::HashMap<Type, Fields>,
    pub(super) variants: im::HashMap<Type, Variants>,
    pub(super) errors: im::HashMap<Type, VerificationError>,
    pub(super) mutable_records: im::HashSet<Type>,
    versions: im::HashMap<Type, (String, usize)>,
    records: im::HashMap<Type, (String, usize)>,
    slots: im::HashMap<Type, Slots>,
}
impl Models {
    /// A direct field vote changes heap eligibility, but leaves the
    /// constructor encoding intact. Only enclosing models need rederivation.
    pub(crate) fn adjust_writes(&mut self, t: &Type, delta: isize) -> Option<bool> {
        let (_, count) = self.records.get_mut(t)?;
        let before = *count;
        *count = before.checked_add_signed(delta)?;
        if (before == 0) == (*count == 0) {
            return Some(false);
        }
        if *count == 0 {
            self.mutable_records.remove(t);
        } else {
            self.mutable_records.insert(t.clone());
        }
        self.refresh(t)
    }
    pub(crate) fn version(&self, t: &Type) -> Option<&str> {
        self.versions.get(t).map(|(version, _)| version.as_str())
    }
    pub(crate) fn height(&self, t: &Type) -> Option<usize> {
        self.versions.get(t).map(|(_, h)| *h)
    }
    pub(crate) fn change_child(&mut self, parent: &Type, child: &Type) -> Option<bool> {
        let Some(slots) = self.slots.get_mut(parent) else {
            // An intrinsically unsupported shape (including a recursive
            // component) cannot become structurally valid via a write.
            return self.errors.contains_key(parent).then_some(false);
        };
        slots.update(
            *slots.positions.get(child)?,
            self.errors.get(child),
            self.mutable_records.contains(child),
        );
        self.refresh(parent)
    }
    fn refresh(&mut self, t: &Type) -> Option<bool> {
        let (shape, _) = self.records.get(t)?;
        let mut next = match self.slots.get(t).and_then(|s| s.failure(t)) {
            Some(error) => {
                let identity = digest(&format!("unsupported:{}:{}", type_key(t), error.message));
                self.errors.insert(t.clone(), error);
                identity
            }
            None => {
                if self.constructors.contains_key(t) {
                    self.errors.remove(t);
                }
                shape.clone()
            }
        };
        if self.mutable_records.contains(t) {
            next = digest(&format!("mutable:{next}"));
        }
        let version = &mut self.versions.get_mut(t)?.0;
        let changed = next != *version;
        *version = next;
        Some(changed)
    }
    pub(crate) fn invalidate(&mut self, t: &Type) {
        self.records.remove(t);
        self.slots.remove(t);
        self.constructors.remove(t);
        self.fragments.remove(t);
        self.fields.remove(t);
        self.variants.remove(t);
        self.errors.remove(t);
        self.mutable_records.remove(t);
        self.versions.remove(t);
    }
}
impl std::ops::Deref for DataTypes<'_> {
    type Target = Models;
    fn deref(&self) -> &Models {
        &self.models
    }
}
pub(super) fn type_key(ty: &Type) -> String {
    digest(&serde_json::to_string(ty).expect("type serialization"))[7..].to_owned()
}
pub(super) fn frozen_element(ty: &Type) -> Option<&Type> {
    if let Type::Generic(name, args) = ty
        && name == "FrozenArray"
        && args.len() == 1
    {
        Some(&args[0])
    } else {
        None
    }
}
pub(super) fn scalar_option(ty: &Type) -> Option<&Type> {
    if let Type::Generic(name, args) = ty
        && name == "Option"
        && let [inner] = args.as_slice()
        && inner.scalar_layout().is_some()
    {
        Some(inner)
    } else {
        None
    }
}
pub(super) fn sort(ty: &Type) -> VerificationResult<String> {
    match ty {
        Type::I8
        | Type::I16
        | Type::I32
        | Type::U16
        | Type::U32
        | Type::U64
        | Type::Char
        | Type::U8
        | Type::I64 => Ok("Int".into()),
        Type::Bool | Type::Void => Ok("Bool".into()),
        Type::String => Ok("String".into()),
        Type::Named(_) => Ok(format!("D{}", type_key(ty))),
        _ if frozen_element(ty).is_some() || scalar_option(ty).is_some() => {
            Ok(format!("D{}", type_key(ty)))
        }
        _ => Err(Unsupported.error("mutable or unsupported verification type")),
    }
}
pub(super) fn domain(ty: &Type, value: &str) -> String {
    match ty {
        ty if ty.integer_layout().is_some() => integer_bounds(
            value,
            ty.integer_layout()
                .expect("the guarded numeric type has an integer layout"),
        ),
        Type::Char => format!(
            "(or (and (<= 0 {value}) (<= {value} 55295)) (and (<= 57344 {value}) (<= {value} 1114111)))"
        ),
        Type::Void => format!("(= {value} false)"),
        Type::Bool => "true".into(),
        // Literals map one byte to one SMT character. Symbolic strings use a
        // larger alphabet: a conservative superset for equality and length.
        // Restricting that alphabet is unnecessary for sound proofs here and
        // can exhaust the solver budget on otherwise simple loop invariants.
        Type::String => format!("(<= (str.len {value}) 9223372036854775807)"),
        _ => format!("(valid_{} {value})", type_key(ty)),
    }
}
pub(super) fn default_value(ty: &Type) -> String {
    match ty {
        Type::I8
        | Type::I16
        | Type::I32
        | Type::U16
        | Type::U32
        | Type::U64
        | Type::Char
        | Type::U8
        | Type::I64 => "0".into(),
        Type::Bool | Type::Void => "false".into(),
        Type::String => "\"\"".into(),
        _ => format!("default_{}", type_key(ty)),
    }
}
pub(super) fn constructor(ty: &Type, index: usize) -> String {
    format!("make_{}_{index}", type_key(ty))
}
pub(super) fn selector(ty: &Type, variant: usize, field: usize) -> String {
    format!("field_{}_{variant}_{field}", type_key(ty))
}
/// Stable inputs for the datatype producer. A retained unit keeps only
/// declaration shapes and the original field identities, never a verdict
/// about a constructor whose validity depends on another record.
#[derive(Clone, Default)]
pub(super) struct Catalog(im::HashMap<String, Arc<Shape>>, pub Bindings);

#[derive(Clone, Default)]
pub(super) struct Bindings(im::HashMap<crate::diagnostics::FileId, Arc<HashMap<String, String>>>);
impl Bindings {
    fn resolve(&self, span: Span, name: &str) -> String {
        let Some(names) = self.0.get(&span.file_id) else {
            return name.to_owned();
        };
        let (head, tail) = name
            .split_once("::")
            .map_or((name, None), |(a, b)| (a, Some(b)));
        let Some(path) = names.get(head) else {
            return name.to_owned();
        };
        if let Some(tail) = tail {
            format!("{path}::{tail}")
        } else {
            path.clone()
        }
    }
    pub(super) fn named(&self, span: Span, name: &str) -> Type {
        Type::Named(self.resolve(span, name))
    }
    fn ty(&self, span: Span, t: &Type) -> Type {
        if self.0.contains_key(&span.file_id) {
            t.map_names(|n| self.resolve(span, n))
        } else {
            t.clone()
        }
    }
    pub(super) fn signature(&self, f: &mut FunctionDecl) {
        if !self.0.contains_key(&f.span.file_id) {
            return;
        }
        for p in &mut f.params {
            p.ty = self.ty(f.span, &p.ty);
        }
        f.return_type = self.ty(f.span, &f.return_type);
    }
}

struct Shape {
    constructors: Vec<Constructor>,
    // None denotes an enum. A fieldless record still has a declaration.
    record: Option<Vec<(Span, bool)>>,
}

impl Catalog {
    pub fn capture(program: &Program, writes: &FieldWrites) -> Self {
        let mut catalog = Self::default();
        catalog.extend(program, writes);
        catalog
    }
    pub(super) fn declare(
        &mut self,
        program: &Program,
        writes: &FieldWrites,
        unit: UnitId,
        namespace: &str,
    ) {
        let mut names = HashMap::new();
        for import in &program.imports {
            let local = import
                .alias
                .as_deref()
                .unwrap_or_else(|| import.path.rsplit("::").next().unwrap_or_default());
            if local != import.path {
                names.insert(local.to_owned(), import.path.clone());
            }
        }
        if !namespace.is_empty() {
            for item in &program.items {
                let n = match item {
                    Item::Class(c) => &c.name,
                    Item::Enum(e) => &e.name,
                    _ => continue,
                };
                names.insert(n.clone(), format!("{namespace}::{n}"));
            }
        }
        if !names.is_empty() {
            self.1.0.insert(unit.file_id(), Arc::new(names));
        }
        self.extend(program, writes);
    }
    fn extend(&mut self, program: &Program, writes: &FieldWrites) {
        for item in &program.items {
            match item {
                Item::Class(c)
                    if !c.is_open()
                        && c.base_class.is_none()
                        && c.type_params.is_empty()
                        && c.abi_storage.is_none() =>
                {
                    let (fields, record) = c
                        .fields
                        .iter()
                        .filter(|f| !f.is_static())
                        .map(|f| {
                            (
                                (f.name.clone(), self.1.ty(c.span, &f.ty)),
                                (f.span, writes.is_reassigned(&f.name, f.span)),
                            )
                        })
                        .unzip();
                    self.0.insert(
                        self.1.resolve(c.span, &c.name),
                        Arc::new(Shape {
                            constructors: vec![Constructor {
                                name: self.1.resolve(c.span, &c.name),
                                memberwise: c.constructors.is_empty(),
                                fields,
                            }],
                            record: Some(record),
                        }),
                    );
                }
                Item::Enum(e) if e.type_params.is_empty() => {
                    let constructors = e
                        .variants
                        .iter()
                        .map(|v| Constructor {
                            name: v.name.clone(),
                            memberwise: false,
                            fields: v
                                .payload
                                .iter()
                                .enumerate()
                                .map(|(i, t)| (i.to_string(), self.1.ty(e.span, t)))
                                .collect(),
                        })
                        .collect();
                    self.0.insert(
                        self.1.resolve(e.span, &e.name),
                        Arc::new(Shape {
                            constructors,
                            record: None,
                        }),
                    );
                }
                _ => {}
            }
        }
    }
}

// A walk of a constructor records the exact child and field inputs used,
// including those consumed on the way to an unsupported result. Multiple
// proof owners can then reuse the resolution without losing their edges.
#[derive(Default)]
struct Inputs<'a> {
    children: Vec<&'a Type>,
    fields: Vec<(&'a str, Span)>,
    written: usize,
    version: String,
    height: usize,
}

fn function_roots(
    f: &FunctionDecl,
    expr_types: Option<&IdMap<ExprId, Type>>,
    contract_only: bool,
    bindings: &Bindings,
) -> Vec<Type> {
    let mut roots: HashSet<_> = f
        .params
        .iter()
        .map(|p| &p.ty)
        .chain(std::iter::once(&f.return_type))
        .filter(|ty| matches!(ty, Type::Named(_) | Type::Generic(..)))
        .cloned()
        .collect();
    // Observe resolved expression types as well as signatures. Inferred
    // values need not have a local annotation or occur in any signature.
    // The standalone verifier also accepts syntax without a checker table.
    use crate::parser::iter::{AstEvent, AstWalk};
    for event in (!contract_only)
        .then(|| AstWalk::new(AstEvent::Block(&f.body)))
        .into_iter()
        .flatten()
        .chain(
            f.requires
                .iter()
                .chain(&f.ensures)
                .flat_map(|expr| AstWalk::new(AstEvent::Expr(expr))),
        )
    {
        if let AstEvent::Expr(expr) = &event
            && let Some(ty) = expr_types.and_then(|types| types.get(&expr.id()))
            && (matches!(ty, Type::Named(_))
                || scalar_option(ty).is_some()
                || frozen_element(ty).is_some())
        {
            roots.insert(bindings.ty(f.span, ty));
            continue;
        }
        let ty = match event {
            AstEvent::Expr(Expr {
                kind: ExprKind::MethodCall { data: call },
                ..
            }) => {
                if let crate::semantic::intrinsics::MethodName::CheckedConvert(target) =
                    call.method.kind()
                {
                    Some(Type::Generic("Option".into(), vec![target.ty()]))
                } else {
                    None
                }
            }
            AstEvent::Stmt(Stmt::Let(local))
                if local
                    .ty
                    .as_ref()
                    .is_some_and(|ty| scalar_option(ty).is_some()) =>
            {
                local.ty.clone()
            }
            AstEvent::Expr(Expr {
                kind: ExprKind::New { data: c },
                ..
            }) if has(f, EffectContractKind::VerificationHeap) => {
                Some(Type::Named(c.class_name.clone()))
            }
            _ => None,
        };
        if let Some(ty) = ty {
            roots.insert(bindings.ty(f.span, &ty));
        }
    }
    let mut roots: Vec<_> = roots.into_iter().collect();
    roots.sort_by_cached_key(type_key);
    roots
}

fn scalar(ty: &Type) -> bool {
    matches!(
        ty,
        Type::Void
            | Type::I8
            | Type::I16
            | Type::I32
            | Type::U16
            | Type::U32
            | Type::U64
            | Type::Char
            | Type::U8
            | Type::I64
            | Type::Bool
            | Type::String
    )
}

impl DataTypes<'_> {
    pub fn new(program: &Program, writes: &FieldWrites) -> Self {
        Self::for_proofs(
            program,
            &Catalog::capture(program, writes),
            None,
            None,
            Vec::new(),
        )
    }

    pub fn for_proofs(
        program: &Program,
        catalog: &Catalog,
        expr_types: Option<&IdMap<ExprId, Type>>,
        fields: Option<(UnitId, &Query, &HashMap<String, String>)>,
        imports: Vec<Arc<modular::Export>>,
    ) -> Self {
        let mut model = Self {
            imports,
            bindings: catalog.1.clone(),
            ..Self::default()
        };
        let mut roots = BTreeMap::new();
        for item in &program.items {
            let Item::Function(f) = item else { continue };
            if !has(f, EffectContractKind::Pure) && !has(f, EffectContractKind::Verified) {
                continue;
            }
            let direct = function_roots(f, expr_types, false, &catalog.1);
            if direct.is_empty() {
                continue;
            }
            for ty in &direct {
                roots.insert(type_key(ty), ty.clone());
            }
            if has(f, EffectContractKind::Verified) {
                model.contracts.insert(
                    f.name.clone(),
                    function_roots(f, expr_types, true, &catalog.1),
                );
            }
            model.roots.insert(f.name.clone(), direct);
        }
        // A restored summary can mention an intermediate type absent from
        // the consumer's signature. Use only its issued roots, in particular
        // for local pure helpers restored through the modular import path.
        for export in &model.imports {
            for ty in &export.roots {
                roots.entry(type_key(ty)).or_insert_with(|| ty.clone());
            }
        }
        if let Some((_, q, _)) = fields
            && !roots.is_empty()
        {
            model.models = q.models();
        }
        for ty in roots.values() {
            model.register(ty, catalog, fields.map(|(_, q, _)| q));
        }
        if let Some((_, q, _)) = fields
            && model.visits != 0
        {
            q.publish_models(model.models.clone());
        }
        let identity = |roots: &[Type]| {
            let mut hash = Sha256::new();
            for t in roots {
                hash.update(&model.versions[t].0);
            }
            format!("{:x}", crate::hex::Hex(&hash.finalize()))
        };
        let private = model
            .roots
            .iter()
            .map(|(name, direct)| {
                if let Some((unit, q, originals)) = fields {
                    let owner = (unit, FunctionId::free(&originals[name]));
                    q.proof_roots(owner, direct);
                }
                (name.clone(), identity(direct))
            })
            .collect();
        let public = model
            .contracts
            .iter()
            .map(|(name, direct)| (name.clone(), identity(direct)))
            .collect();
        model.identities = private;
        model.public = public;
        model
    }

    fn register_scalar_option(&mut self, ty: &Type, elem: &Type) {
        self.models.constructors.insert(
            ty.clone(),
            Arc::new(vec![
                Constructor {
                    name: "Some".into(),
                    memberwise: false,
                    fields: vec![("0".into(), elem.clone())],
                },
                Constructor {
                    name: "None".into(),
                    memberwise: false,
                    fields: vec![],
                },
            ]),
        );
        self.models.variants.insert(
            ty.clone(),
            Arc::new(HashMap::from([("Some".into(), 0), ("None".into(), 1)])),
        );
    }

    // Depth is a property of the longest path below a type. An explicit
    // stack also keeps a hostile chain off the Rust call stack. The temporary
    // error marks a visiting node, so a cycle cannot yield a valid model.
    fn register<'a>(&mut self, root: &'a Type, declarations: &'a Catalog, fields: Option<&Query>) {
        let mut stack = vec![(root, None)];
        while let Some((ty, exit)) = stack.pop() {
            if let Some(mut read) = exit {
                match self.emit(ty, declarations, &mut read) {
                    Ok(()) => {
                        self.models.errors.remove(ty);
                    }
                    Err(error) => {
                        self.models.errors.insert(ty.clone(), error);
                    }
                }
                if let Some(error) = self.errors.get(ty) {
                    read.version =
                        digest(&format!("unsupported:{}:{}", type_key(ty), error.message));
                }
                self.models
                    .records
                    .insert(ty.clone(), (read.version, read.written));
                self.models
                    .versions
                    .insert(ty.clone(), (String::new(), read.height));
                self.models.refresh(ty).expect("issued shape");
                if fields.is_none() && !self.errors.contains_key(ty) {
                    let fragment = self.models.fragment(ty).expect("checked declaration");
                    self.definitions.push_str(fragment);
                }
                if let Some(q) = fields {
                    self.field_edges += read.children.len() + 2 * read.fields.len();
                    q.proof_node(
                        ty,
                        &read.fields,
                        read.children.iter().copied().filter(|t| !scalar(t)),
                    );
                }
                continue;
            }
            if scalar(ty) || self.errors.contains_key(ty) || self.versions.contains_key(ty) {
                continue;
            }
            self.visits += 1;
            self.models.errors.insert(
                ty.clone(),
                Unsupported.error("recursive or unsupported data type"),
            );
            let mut read = Inputs::default();
            if let Some(elem) = frozen_element(ty) {
                read.children.push(elem);
            } else if let Type::Named(name) = ty
                && let Some(shape) = declarations.0.get(name)
            {
                if let Some(record) = &shape.record {
                    for ((name, _), &(span, initial)) in
                        shape.constructors[0].fields.iter().zip(record)
                    {
                        read.fields.push((name.as_str(), span));
                        if fields.map_or(initial, |q| q.written(name, span, initial)) {
                            read.written += 1;
                            self.models.mutable_records.insert(ty.clone());
                        }
                    }
                }
                read.children.extend(
                    shape
                        .constructors
                        .iter()
                        .flat_map(|c| c.fields.iter().map(|(_, t)| t)),
                );
            }
            self.type_edges += read.fields.len() + read.children.len();
            let pos = stack.len();
            stack.push((ty, None));
            stack.extend(
                read.children
                    .iter()
                    .rev()
                    .copied()
                    .filter(|t| !scalar(t))
                    .map(|t| (t, None)),
            );
            stack[pos].1 = Some(read);
        }
    }

    fn emit(
        &mut self,
        ty: &Type,
        declarations: &Catalog,
        read: &mut Inputs<'_>,
    ) -> VerificationResult<()> {
        let mut slots = Slots::default();
        let mut positions = HashMap::new();
        for (i, &child) in read.children.iter().enumerate() {
            if scalar(child) {
                continue;
            }
            if !self.constructors.contains_key(child) {
                self.check(child)?;
            }
            if let Some((_, height)) = self.versions.get(child) {
                read.height = read.height.max(height + 1);
            }
            if let std::collections::hash_map::Entry::Vacant(entry) = positions.entry(child.clone())
            {
                entry.insert(i);
                slots.update(
                    i,
                    self.errors.get(child),
                    self.mutable_records.contains(child),
                );
            }
        }
        if read.height > 128 {
            return Err(Unsupported.error("data type depth budget exceeded"));
        }
        sort(ty)?;
        if let Some(elem) = scalar_option(ty) {
            self.register_scalar_option(ty, elem);
        } else if frozen_element(ty).is_some() {
            self.models.constructors.insert(ty.clone(), Arc::default());
        } else {
            let Type::Named(n) = ty else {
                return Err(Unsupported.error("unsupported data type"));
            };
            let shape = declarations.0.get(n).ok_or_else(|| {
                Unsupported.error("mutable, open or unavailable data declaration")
            })?;
            let ctors = &shape.constructors;
            if ctors.is_empty() {
                return Err(Unsupported.error("empty data type"));
            }
            self.models.variants.insert(
                ty.clone(),
                Arc::new(
                    ctors
                        .iter()
                        .enumerate()
                        .map(|(i, c)| (c.name.clone(), i))
                        .collect(),
                ),
            );
            if shape.record.is_some() {
                self.models.fields.insert(
                    ty.clone(),
                    Arc::new(
                        ctors[0]
                            .fields
                            .iter()
                            .enumerate()
                            .map(|(i, (name, ty))| (name.clone(), (i, ty.clone())))
                            .collect(),
                    ),
                );
            }
            self.models
                .constructors
                .insert(ty.clone(), Arc::new(ctors.clone()));
        }
        if !positions.is_empty() {
            slots.positions = Arc::new(positions);
            self.models.slots.insert(ty.clone(), slots);
        }
        let mut hash = Sha256::new();
        hash.update(b"willow:shape:v2");
        hash.update(type_key(ty));
        for c in self.constructors[ty].iter() {
            hash.update([u8::from(c.memberwise)]);
            hash.update((c.name.len() as u64).to_le_bytes());
            hash.update(&c.name);
            hash.update((c.fields.len() as u64).to_le_bytes());
            for (field, t) in &c.fields {
                hash.update((field.len() as u64).to_le_bytes());
                hash.update(field);
                hash.update(type_key(t));
            }
        }
        for child in &read.children {
            if let Some((version, _)) = self.models.records.get(child) {
                hash.update(version);
            }
        }
        read.version = format!("{:x}", crate::hex::Hex(&hash.finalize()));
        self.models.fragments.insert(
            ty.clone(),
            (
                Arc::default(),
                read.children
                    .iter()
                    .filter(|t| !scalar(t))
                    .copied()
                    .cloned()
                    .collect(),
            ),
        );
        Ok(())
    }
    pub fn check(&self, ty: &Type) -> VerificationResult<()> {
        if let Some(error) = self.errors.get(ty) {
            Err(error.clone())
        } else if *ty == Type::Void || scalar(ty) || self.constructors.contains_key(ty) {
            Ok(())
        } else {
            Err(Unsupported.error("unsupported verification type"))
        }
    }
}

impl Models {
    pub(super) fn fragment(&self, ty: &Type) -> VerificationResult<&str> {
        let (cache, _) = self
            .fragments
            .get(ty)
            .ok_or_else(|| Unsupported.error("unregistered datatype"))?;
        if let Some(text) = cache.get() {
            return Ok(text);
        }
        let mut text = String::new();
        let name = sort(ty)?;
        let key = &type_key(ty);
        if let Some(elem) = scalar_option(ty) {
            let some = constructor(ty, 0);
            let none = constructor(ty, 1);
            let field = selector(ty, 0, 0);
            text += &format!(
                "(declare-datatypes () (({name} ({some} ({field} Int)) ({none}))))\n\
                     (define-fun valid_{key} ((x {name})) Bool (=> ((_ is {some}) x) {}))\n\
                     (define-fun tag_{key} ((x {name})) Int (ite ((_ is {some}) x) 0 1))\n",
                domain(elem, &format!("({field} x)"))
            );
        } else if let Some(elem) = frozen_element(ty) {
            let elem_sort = sort(elem)?;
            text += &format!(
                "(declare-datatypes () (({name} (make_{key} (len_{key} Int) (values_{key} (Array Int {elem_sort}))))))\n"
            );
            text += &format!(
                "(define-fun valid_{key} ((x {name})) Bool (and (<= 0 (len_{key} x)) {} (forall ((i Int)) (=> (and (<= 0 i) (< i (len_{key} x))) {}))))\n",
                bounds(&format!("(len_{key} x)")),
                domain(elem, &format!("(select (values_{key} x) i)"))
            );
        } else {
            let ctors = &self.constructors[ty];
            let mut forms = Vec::new();
            let mut valid = Vec::new();
            for (i, c) in ctors.iter().enumerate() {
                let make = constructor(ty, i);
                let mut fields = Vec::new();
                let mut checks = Vec::new();
                for (j, (_, t)) in c.fields.iter().enumerate() {
                    let field = selector(ty, i, j);
                    fields.push(format!("({field} {})", sort(t)?));
                    checks.push(domain(t, &format!("({field} x)")));
                }
                forms.push(format!("({make} {})", fields.join(" ")));
                valid.push(format!(
                    "(=> ((_ is {make}) x) (and true {}))",
                    checks.join(" ")
                ));
            }
            text += &format!(
                "(declare-datatypes () (({name} {})))\n(define-fun valid_{key} ((x {name})) Bool (and {}))\n",
                forms.join(" "),
                valid.join(" ")
            );
            // Share one constructor discriminator per enum across every
            // displayed value. Model projection must not rebuild a V-way
            // selector for each of P values (O(P*V) emitted text).
            if !self.fields.contains_key(ty) {
                use std::fmt::Write;
                write!(text, "(define-fun tag_{key} ((x {name})) Int ")
                    .expect("formatting into a String cannot fail");
                for i in 0..ctors.len() {
                    write!(text, "(ite ((_ is make_{key}_{i}) x) {i} ")
                        .expect("formatting into a String cannot fail");
                }
                text.push_str("(- 1)");
                text.extend(std::iter::repeat_n(')', ctors.len() + 1));
                text.push('\n');
            }
        }
        text += &format!("(declare-const default_{key} {name})\n");
        Ok(cache.get_or_init(|| text))
    }
}
