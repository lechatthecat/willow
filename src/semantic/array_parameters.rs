//! Infer one concrete signature per local function before bodies are offloaded.
//! Calls forwarding an omitted Array parameter impose equality. A concrete
//! argument supplies the component's candidate. Normal checking validates every
//! call and the body against that signature, including conflicting candidates.
use super::builtin_constructors::BuiltinConstructor;
use super::builtin_types::BuiltinTypeId as B;
use super::field_writes::{BodyRef, for_each_body};
use super::intrinsics::{AdtMethod, FreeBuiltin};
use super::scopes::Scopes;
use crate::parser::ast::*;
use crate::parser::iter::{AstEvent, AstWalk};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;

// An index removes one dimension and an array literal adds one. Keep this
// offset on edges, so neither nested expressions nor forwarding chains need
// to construct intermediate type trees. Only final signatures own a copy.
struct Base {
    // Method lookup uses the canonical head. Signatures retain the source
    // spelling so an alias cannot silently become a different declaration.
    ty: Type,
    spelling: Option<String>,
    payload: Option<Shape>,
    parts: Vec<Shape>,
}

#[derive(Clone)]
struct Shape {
    literal: bool,
    base: Rc<Base>,
    depth: usize,
}

impl Shape {
    // Only provisional integer leaves adapt. Keep the first witness
    // for every other component, including a concrete Result sibling.
    // Declared types are borrowed, and symbolic children remain shared
    // until a leaf actually changes.
    fn contextualize(&mut self, target: &Shape, names: &CollectionNames) {
        if self.depth == target.depth && !(target.literal && Rc::ptr_eq(&self.base, &target.base)) {
            self.refine_integer(&target.base.ty, Some(target), !target.literal, names);
        }
    }

    fn refine_integer(
        &mut self,
        ty: &Type,
        target: Option<&Shape>,
        fixed: bool,
        names: &CollectionNames,
    ) -> bool {
        if !self.literal {
            return false;
        }
        let children = self
            .base
            .payload
            .as_ref()
            .map(std::slice::from_ref)
            .unwrap_or(&self.base.parts);
        if children.is_empty() {
            if !fixed
                || !matches!(
                    ty,
                    Type::I8
                        | Type::I16
                        | Type::I32
                        | Type::I64
                        | Type::U8
                        | Type::U16
                        | Type::U32
                        | Type::U64
                )
            {
                return false;
            }
            let Value::Known(t) = Value::known(ty.clone(), self.depth, names) else {
                unreachable!()
            };
            *self = t;
            return true;
        }
        let head = match &self.base.ty {
            Type::Named(n) | Type::Generic(n, _) => n,
            _ => return false,
        };
        let declared = match ty {
            Type::Generic(n, parts) if n == head => parts.as_slice(),
            Type::Named(n) if n == head => &[],
            _ => return false,
        };
        let mut changed = None;
        for (i, child) in children.iter().enumerate().filter(|(_, c)| c.literal) {
            let mut next = child.clone();
            let updated = if let Some(other) =
                target.and_then(|s| s.base.payload.as_ref().or_else(|| s.base.parts.get(i)))
            {
                child.depth == other.depth
                    && next.refine_integer(
                        &other.base.ty,
                        Some(other),
                        fixed || !other.literal,
                        names,
                    )
            } else if let Some(t) = declared.get(i) {
                let (leaf, depth) = names.component_type(t);
                child.depth == depth && next.refine_integer(leaf, None, true, names)
            } else {
                false
            };
            if updated {
                changed.get_or_insert_with(|| children.to_vec())[i] = next;
            }
        }
        let Some(mut parts) = changed else {
            return false;
        };
        self.literal = parts.iter().any(|t| t.literal);
        let payload = self.base.payload.is_some().then(|| parts.remove(0));
        self.base = Rc::new(Base {
            ty: self.base.ty.clone(),
            spelling: self.base.spelling.clone(),
            payload,
            parts,
        });
        true
    }

    fn shifted(&self, delta: isize) -> Option<Self> {
        Some(Self {
            literal: self.literal,
            base: self.base.clone(),
            depth: self.depth.checked_add_signed(delta)?,
        })
    }

    fn leaf(&self, name: &str) -> Type {
        if let Type::Generic(head, _) = &self.base.ty
            && !self.base.parts.is_empty()
        {
            #[cfg(test)]
            EMITTED_PARTS.set(EMITTED_PARTS.get() + self.base.parts.len());
            if head == "$fn" {
                let (result, inputs) = self.base.parts.split_last().expect("callable result");
                // Match the source-level fn signature. No shareability
                // proof is implied by a callable's parameter or result types.
                return Type::Closure(
                    inputs.iter().map(|s| s.signature(name)).collect(),
                    Box::new(result.signature(name)),
                );
            }
            return Type::Generic(
                head.clone(),
                self.base.parts.iter().map(|s| s.signature(name)).collect(),
            );
        }
        let Some(payload) = &self.base.payload else {
            return self.base.ty.clone();
        };
        #[cfg(test)]
        WRAPPER_MATERIALIZATIONS.set(WRAPPER_MATERIALIZATIONS.get() + 1);
        B::Option.apply(vec![payload.signature(name)])
    }

    fn materialize(&self, names: &CollectionNames) -> Type {
        self.signature(names.array_name.as_deref().unwrap_or("Array"))
    }

    fn signature(&self, name: &str) -> Type {
        let mut ty = self.leaf(name);
        if let Type::Generic(base, _) = &mut ty
            && let Some(name) = &self.base.spelling
        {
            base.clone_from(name);
        }
        if self.depth == 0 {
            return ty;
        }
        for _ in 1..self.depth {
            ty = Type::Array(Box::new(ty));
        }
        Type::Generic(name.to_owned(), vec![ty])
    }
}

pub(super) fn is_integer_literal(expr: &Expr) -> bool {
    matches!(
        expr,
        Expr {
            kind: ExprKind::Integer { .. },
            ..
        }
    ) || matches!(expr, Expr { kind: ExprKind::Unary { data: unary },   .. } if unary.op == UnaryOp::Neg
                    && matches!(unary.expr, Expr { kind: ExprKind::Integer { .. }, .. }))
}
#[derive(Clone)]
enum Value {
    Slot(usize, isize),
    Known(Shape),
}

impl Value {
    // Context can type a literal expression but cannot retype a value
    // already evaluated without that context, including an indexed row.
    fn bound(mut self, slots: &mut [Slot]) -> Self {
        match &mut self {
            Self::Known(t) => t.literal = false,
            Self::Slot(id, _) => {
                let mut pending = vec![*id];
                while let Some(id) = pending.pop() {
                    if std::mem::replace(&mut slots[id].bound, true) || !slots[id].grounded {
                        continue;
                    }
                    // Freeze only values already present at this binding.
                    // Later call-site evidence may still constrain an
                    // unresolved formal, but cannot retype these literals.
                    let slot = &mut slots[id];
                    for value in slot
                        .incoming
                        .iter_mut()
                        .chain(slot.composite.iter_mut().flat_map(|form| &mut form.parts))
                    {
                        match value {
                            Self::Known(shape) => shape.literal = false,
                            Self::Slot(child, _) => pending.push(*child),
                        }
                    }
                }
            }
        }
        self
    }

    fn grounded(&self, slots: &[Slot]) -> bool {
        match self {
            Self::Known(_) => true,
            Self::Slot(id, _) => slots[*id].grounded,
        }
    }

    fn integer_literal(names: &CollectionNames) -> Self {
        let Self::Known(mut shape) = Self::known(Type::I64, 0, names) else {
            unreachable!()
        };
        shape.literal = true;
        Self::Known(shape)
    }

    fn declared(mut ty: &Type, names: &CollectionNames) -> Self {
        let mut depth = 0;
        while let Some(t) = element(ty, names) {
            ty = t;
            depth += 1;
        }
        Self::known(ty.clone(), depth, names)
    }

    fn known(mut ty: Type, depth: usize, names: &CollectionNames) -> Self {
        let mut spelling = None;
        if let Type::Generic(n, _) = &mut ty
            && let Some(id @ (B::Map | B::FrozenMap | B::FrozenArray)) = collection(n, names)
            && n != id.source_name()
        {
            spelling = Some(std::mem::replace(n, id.source_name().into()));
        }
        Self::Known(Shape {
            literal: false,
            base: Rc::new(Base {
                ty,
                spelling,
                payload: None,
                parts: Vec::new(),
            }),
            depth,
        })
    }

    fn shifted(self, delta: isize) -> Option<Self> {
        match self {
            Self::Slot(id, d) => Some(Self::Slot(id, d + delta)),
            Self::Known(t) => t.shifted(delta).map(Self::Known),
        }
    }
}

#[derive(Default)]
struct Slot {
    // Delta at which this value is a function. Array construction and
    // projection change the delta without copying the signature.
    callable: Option<(isize, Rc<ClosureSignature>)>,
    // Element depth and original constructor for nested callable components.
    // Joins and projections share the same part slots as the constructor.
    aggregate: Option<Value>,
    // Constructors and intrinsic transforms establish a wrapper head
    // before the payload is concrete. Keep its origin and selection depth.
    variant: Option<(usize, isize, B)>,
    // Identity error propagation is a fallback. A concrete source
    // error may implement Into for a different enclosing error type.
    error_default: Option<Shape>,
    bound: bool,
    // Evidence available when this expression is constructed, before later
    // reverse constraints can connect unknown parameters or method results.
    grounded: bool,
    // Additional guaranteed dimensions above the one used by every slot.
    // A join adds a synthetic dimension even for scalar alternatives.
    nested: usize,
    incoming: Vec<Value>,
    composite: Option<Composite>,
    dependents: Vec<usize>,
    missing: usize,
    derived: Option<(usize, usize)>,
    links: Vec<(usize, isize)>,
    methods: Vec<PendingMethod>,
    shape: Option<Shape>,
}

// Projected slots can denote either a scalar or another Array. Resolve
// each method once, when the receiver acquires a concrete witness.
struct PendingMethod {
    delta: isize,
    method: String,
    arity: usize,
    output: usize,
}

type MethodCache = std::cell::RefCell<
    HashMap<(*const Base, usize, bool, String, usize), (Rc<Base>, Option<Value>)>,
>;
type FixedComponents = std::cell::RefCell<HashMap<*const Base, (Rc<Base>, Value)>>;
#[derive(Default)]
struct CollectionNames {
    projections: MethodCache,
    // Each mapped variant has one payload slot, shared by all uses.
    transform_payloads: std::cell::RefCell<HashMap<(usize, bool), usize>>,
    fixed_components: FixedComponents,
    callables: std::cell::RefCell<HashMap<*const Base, DeclaredSignature>>,
    signature_pairs: SignaturePairs,
    component_pairs: std::cell::RefCell<HashSet<(usize, usize)>>,
    component_types: std::cell::RefCell<HashMap<(usize, *const Base), Rc<Base>>>,
    imports: HashMap<String, B>,
    array_name: Option<String>,
    members: HashMap<String, Members>,
    // Intern a method name once, independently of the number of arguments.
    next_parameter: usize,
    parameters: HashMap<String, Vec<String>>,
    inherited: std::cell::RefCell<HashMap<(String, String), Option<String>>>,
}

impl CollectionNames {
    fn parameter_keys(&mut self, key: &str, n: usize) -> &[String] {
        // A declared method can share a spelling with an intrinsic in
        // another class. Preserve the spelling until receiver resolution.
        let fixed = super::intrinsics::MethodName::classify(key).fixed_spelling();
        let base = self.next_parameter;
        let keys = self.parameters.entry(key.to_owned()).or_default();
        self.next_parameter += n.saturating_sub(keys.len());
        keys.extend((keys.len()..n).enumerate().map(|(i, pos)| match fixed {
            Some(method) => format!("@{pos}:{method}"),
            None => format!("@{}", base + i),
        }));
        keys
    }
    // Cache the declaring owner independently of instantiated arguments.
    fn owner(&self, name: &str, key: &str) -> Option<&Members> {
        // Match IfaceComposition::merge. Own declarations override all
        // parents, otherwise the last parent providing the member wins.
        // Desugaring diagnoses unrelated default implementations.
        let mut cache = self.inherited.borrow_mut();
        let lookup = |n: &str| (n.to_owned(), key.to_owned());
        let mut work = vec![(name, false)];
        while let Some((current, done)) = work.pop() {
            let k = lookup(current);
            if !done && cache.contains_key(&k) {
                continue;
            }
            let Some(m) = self.members.get(current) else {
                continue;
            };
            if done {
                let owner = m
                    .bases
                    .iter()
                    .rev()
                    .find_map(|b| cache.get(&lookup(b)).cloned().flatten());
                cache.insert(k, owner);
            } else if m.types.contains_key(key) {
                cache.insert(k, Some(current.to_owned()));
            } else {
                // A pending declaration breaks cycles until the ordinary
                // inheritance check can report the invalid graph.
                cache.insert(k, None);
                work.push((current, true));
                work.extend(m.bases.iter().map(|b| (b.as_str(), false)));
            }
        }
        let owner = cache.get(&lookup(name))?.as_ref()?;
        let members = self.members.get(owner)?;
        // `Members::bases` records each base by name only, without the type
        // arguments a base clause may write. The receiver's arguments are
        // positions of the derived declaration, so an inherited member of a
        // generic owner has no known substitution and gives no inference.
        (owner == name || members.params.is_empty()).then_some(members)
    }
}
struct Members {
    bases: Vec<String>,
    params: HashMap<String, usize>,
    types: HashMap<String, (usize, Type)>,
}
impl Members {
    fn result(
        &self,
        key: &str,
        args: &[Type],
        arity: usize,
        names: &CollectionNames,
    ) -> Option<Value> {
        let (n, ty) = self.types.get(key)?;
        if *n != arity || (!self.params.is_empty() && args.len() != self.params.len()) {
            return None;
        }
        let ty = ty.substitute_names(|name| self.params.get(name).map(|&i| args[i].clone()));
        Some(Value::declared(&ty, names))
    }
}

fn collection(name: &str, names: &CollectionNames) -> Option<B> {
    standard_collection(name).or_else(|| names.imports.get(name).copied())
}

fn standard_collection(name: &str) -> Option<B> {
    match name {
        "std::collections::Array" => Some(B::Array),
        "std::collections::Map" => Some(B::Map),
        "std::collections::FrozenArray" => Some(B::FrozenArray),
        "std::collections::FrozenMap" => Some(B::FrozenMap),
        _ => None,
    }
}

fn collection_names(program: &Program) -> CollectionNames {
    let mut names: HashMap<_, _> = crate::prelude::COLLECTION_TYPES
        .iter()
        .filter_map(|name| B::from_name(name).map(|id| ((*name).to_owned(), id)))
        .collect();
    for import in &program.imports {
        // An explicit local binding takes precedence over the implicit prelude.
        if let Some(local) = import
            .alias
            .as_deref()
            .or_else(|| import.path.rsplit("::").next())
        {
            names.remove(local);
        }
        if import.path == "std::collections" {
            if import.alias.is_none() {
                for id in [B::Array, B::Map] {
                    names.insert(id.source_name().into(), id);
                }
            }
            let module = import.alias.as_deref().unwrap_or("collections");
            for id in [B::Array, B::Map, B::FrozenMap, B::FrozenArray] {
                names.insert(format!("{module}::{}", id.source_name()), id);
            }
        } else if let Some(id) = standard_collection(&import.path) {
            names.insert(
                import
                    .alias
                    .as_deref()
                    .unwrap_or(id.source_name())
                    .to_owned(),
                id,
            );
        }
    }
    let mut index = CollectionNames {
        imports: names,
        ..Default::default()
    };
    for class in super::field_writes::classes(program) {
        if class.abi_storage.is_none() {
            index.imports.remove(&class.name);
        }
    }
    for item in &program.items {
        match item {
            Item::Enum(decl) => {
                index.imports.remove(&decl.name);
            }
            Item::Interface(decl) => {
                index.imports.remove(&decl.name);
            }
            _ => {}
        }
    }
    // Materializing an intermediate Map or frozen element also needs a
    // visible Array head. Resolve it once, with deterministic alias choice.
    if index.imports.get("Array") != Some(&B::Array) {
        index.array_name = index
            .imports
            .iter()
            .filter(|(_, id)| **id == B::Array)
            .map(|(name, _)| name)
            .min()
            .cloned()
            .or_else(|| Some("std::collections::Array".into()));
    }
    index
}

fn element<'a>(ty: &'a Type, names: &CollectionNames) -> Option<&'a Type> {
    match ty {
        Type::Array(t) => Some(t),
        Type::Generic(name, args) if collection(name, names) == Some(B::Array) => args.first(),
        _ => None,
    }
}

fn constrain(slots: &mut [Slot], id: usize, value: Option<Value>) {
    // A diverging expression contributes effects, but supplies no value.
    if matches!(&value, Some(Value::Known(s)) if s.base.ty == Type::Never) {
        return;
    }
    if let Some(v) = &value {
        slots[id].incoming.push(v.clone());
    }
    if let Some(Value::Slot(other, delta)) = value {
        slots[id].links.push((other, -delta));
        slots[other].links.push((id, delta));
    }
}

fn link_value(slots: &mut [Slot], value: Option<&Value>, target: &Value) {
    if let Some(Value::Slot(id, delta)) = value {
        constrain(slots, *id, target.clone().shifted(-delta));
    }
}

// A deferred receiver can still be either standard ADT. The context
// edge checks the actual head when it becomes known.
fn transforms(
    owner: &Value,
    op: AdtMethod,
) -> impl Iterator<Item = super::intrinsics::AdtTransform> {
    let known = match owner {
        Value::Known(s) => super::builtin_types::resolve(&s.base.ty).map(|r| r.id),
        Value::Slot(..) => None,
    };
    [B::Option, B::Result]
        .into_iter()
        .filter(move |b| known.is_none_or(|id| id == *b))
        .filter_map(move |b| op.transform(b))
}

enum Transform {
    // All intrinsic transforms keep their receiver's ADT head. Validate
    // reverse constraints against that head independently of payloads.
    Result(AdtMethod, Value),
    Context(AdtMethod),
}

// Keep component references even when the aggregate is not grounded.
// Projecting a tuple member need not wait for an unrelated member.
struct Composite {
    transform: Option<Transform>,
    head: String,
    // Only a resolved contract (including a freeze result) establishes
    // collection roles. User constructors may have the same source name.
    collection: Option<B>,
    parts: Vec<Value>,
}
fn composite(head: &str, parts: Vec<Option<Value>>, slots: &mut Vec<Slot>) -> Value {
    compose(head, None, parts, slots)
}
fn compose(
    head: &str,
    collection: Option<B>,
    parts: Vec<Option<Value>>,
    slots: &mut Vec<Slot>,
) -> Value {
    let parts: Vec<_> = parts
        .into_iter()
        .map(|part| {
            part.unwrap_or_else(|| {
                let child = slots.len();
                slots.push(Slot::default());
                Value::Slot(child, -1)
            })
        })
        .collect();
    let id = slots.len();
    let mut missing = 0;
    for v in &parts {
        if let Value::Slot(src, _) = v {
            slots[*src].dependents.push(id);
            missing += 1;
        }
    }
    // Keep unresolved components addressable in both directions. The
    // expected type of a tuple, frozen collection or other constructor
    // may be the only source of evidence for one of its children.
    let symbolic = head != "$fn"
        && (missing != 0
            || parts.iter().any(|v| match v {
                Value::Known(t) => matches!(t.base.ty, Type::Closure(..) | Type::Fn(..)),
                Value::Slot(..) => false,
            }));
    let grounded = parts.iter().all(|v| v.grounded(slots));
    slots.push(Slot {
        grounded,
        aggregate: symbolic.then_some(Value::Slot(id, 1)),
        composite: Some(Composite {
            transform: None,
            head: head.to_owned(),
            collection,
            parts,
        }),
        missing,
        ..Slot::default()
    });
    Value::Slot(id, -1)
}
fn composite_shape(slots: &[Slot], id: usize, names: &CollectionNames) -> Option<Shape> {
    let form = slots[id].composite.as_ref()?;
    let parts = form
        .parts
        .iter()
        .map(|v| {
            let s = match v {
                Value::Known(t) => t.clone(),
                Value::Slot(src, d) => slots[*src].shape.as_ref()?.shifted(*d)?,
            };
            Some(s)
        })
        .collect::<Option<Vec<_>>>()?;
    if let Some(direction) = &form.transform {
        let (Transform::Result(method, _) | Transform::Context(method)) = direction;
        let [receiver, output] = parts.as_slice() else {
            return None;
        };
        if receiver.depth != 0 {
            return None;
        }
        let Some(contract) =
            super::builtin_types::resolve(&receiver.base.ty).and_then(|r| method.transform(r.id))
        else {
            // A deferred receiver can turn out to own a user method.
            if matches!(direction, Transform::Context(_)) {
                return None;
            }
            let Value::Known(result) =
                resolved_method(Value::Known(receiver.clone()), &form.head, 1, names)?
            else {
                return None;
            };
            return result.shifted(1);
        };
        if matches!(direction, Transform::Context(_)) {
            return output.shifted(1);
        }
        let Some(wrap) = contract.wrap else {
            return output.shifted(1);
        };
        let result = match wrap {
            "Some" => resolved_method(Value::Known(output.clone()), "$Some", 1, names)?,
            _ => {
                let other = resolved_method(
                    Value::Known(receiver.clone()),
                    if wrap == "Ok" { "unwrap_err" } else { "unwrap" },
                    0,
                    names,
                )?;
                let Value::Known(other) = other else {
                    return None;
                };
                let mut fields = vec![output.clone(), other];
                if wrap == "Err" {
                    fields.reverse();
                }
                return Some(Shape {
                    depth: 1,
                    literal: false,
                    base: Rc::new(Base {
                        ty: Type::Generic("Result".into(), vec![]),
                        parts: fields,
                        payload: None,
                        spelling: None,
                    }),
                });
            }
        };
        let Value::Known(result) = result else {
            return None;
        };
        return result.shifted(1);
    }
    // A chain of inferred constructors retains one child handle per
    // edge. Materialize only the type that reaches a declaration.
    let Value::Known(mut shape) =
        Value::known(Type::Generic(form.head.clone(), Vec::new()), 1, names)
    else {
        unreachable!()
    };
    #[cfg(test)]
    SHARED_PARTS.set(SHARED_PARTS.get() + parts.len());
    shape.literal =
        matches!(form.head.as_str(), "Option" | "Result") && parts.iter().any(|t| t.literal);
    Rc::get_mut(&mut shape.base).expect("new shape").parts = parts;
    Some(shape)
}
fn seed(slots: &mut [Slot], names: &CollectionNames) {
    let mut seen = vec![false; slots.len()];
    for start in 0..slots.len() {
        if seen[start] {
            continue;
        }
        let mut stack = vec![(start, false)];
        while let Some((id, exit)) = stack.pop() {
            if exit {
                // Untyped integer literals default only after looking for a
                // concrete integer context. Preserve the first unrelated
                // witness so the normal checker diagnoses conflicts in order.
                let mut candidates = slots[id].incoming.iter().filter_map(|v| {
                    match v {
                        Value::Known(s) => Some(s.clone()),
                        Value::Slot(other, d) => slots[*other].shape.as_ref()?.shifted(*d),
                    }
                    .filter(|s| s.depth > 0)
                });
                let mut first = candidates.next();
                if let Some(t) = &mut first {
                    for context in candidates {
                        if !t.literal {
                            break;
                        }
                        t.contextualize(&context, names);
                    }
                }
                slots[id].shape = first.or_else(|| composite_shape(slots, id, names));
                if let Some((from, i)) = slots[id].derived {
                    let edge = &slots[from].methods[i];
                    if let Some(v) = slots[from]
                        .shape
                        .as_ref()
                        .and_then(|s| s.shifted(edge.delta))
                        && let Some(Value::Known(out)) =
                            resolved_method(Value::Known(v), &edge.method, edge.arity, names)
                                .and_then(|v| v.shifted(1))
                    {
                        slots[id].shape = Some(out);
                    }
                }
                if slots[id].bound
                    && let Some(shape) = &mut slots[id].shape
                {
                    shape.literal = false;
                }
            } else if !std::mem::replace(&mut seen[id], true) {
                stack.push((id, true));
                if let Some(form) = &slots[id].composite {
                    for part in &form.parts {
                        if let Value::Slot(src, _) = part {
                            stack.push((*src, false));
                        }
                    }
                }
                if let Some((from, _)) = slots[id].derived {
                    stack.push((from, false));
                }
                for v in slots[id].incoming.iter().rev() {
                    if let Value::Slot(other, _) = v {
                        stack.push((*other, false));
                    }
                }
            }
        }
    }
}

fn index_members(program: &Program, names: &mut CollectionNames) {
    for method in [
        "push",
        "fill",
        "concat",
        "content_equals",
        "contains",
        "index_of",
        "unwrap_or",
        "remove",
        "get",
        "join",
        "expect",
        "send",
    ] {
        names
            .parameters
            .insert(method.into(), vec![format!("@0:{method}")]);
    }
    for method in ["insert", "slice", "swap"] {
        names.parameters.insert(
            method.into(),
            vec![format!("@0:{method}"), format!("@1:{method}")],
        );
    }
    for class in super::field_writes::classes(program) {
        let params = class
            .type_params
            .iter()
            .enumerate()
            .map(|(i, p)| (p.clone(), i))
            .collect();
        let mut types = HashMap::new();
        for field in &class.fields {
            types.insert(format!(".{}", field.name), (0, field.ty.clone()));
        }
        if let [ctor] = class.constructors.as_slice() {
            let n = ctor.params.len();
            for (key, p) in names.parameter_keys("$new", n).iter().zip(&ctor.params) {
                types.insert(key.clone(), (n, p.ty.clone()));
            }
        } else if class.constructors.is_empty() && class.base_class.is_none() {
            let fields: Vec<_> = class.fields.iter().filter(|f| !f.is_static()).collect();
            let n = fields.len();
            for (key, field) in names.parameter_keys("$new", n).iter().zip(fields) {
                types.insert(key.clone(), (n, field.ty.clone()));
            }
        }
        for m in &class.methods {
            let key = if m.is_static() {
                format!("::{}", m.name)
            } else {
                m.name.clone()
            };
            for (key, p) in names
                .parameter_keys(&key, m.params.len())
                .iter()
                .zip(&m.params)
            {
                types.insert(key.clone(), (m.params.len(), p.ty.clone()));
            }
            types.insert(key, (m.params.len(), m.return_type.clone()));
        }
        names.members.insert(
            class.name.clone(),
            Members {
                params,
                types,
                bases: class
                    .base_class
                    .iter()
                    .map(|b| b.name().to_owned())
                    .collect(),
            },
        );
    }

    for item in &program.items {
        if let Item::Interface(iface) = item {
            let mut types = HashMap::new();
            for method in &iface.methods {
                let n = method.params.len();
                for (key, p) in names
                    .parameter_keys(&method.name, n)
                    .iter()
                    .zip(&method.params)
                {
                    types.insert(key.clone(), (n, p.ty.clone()));
                }
                types.insert(method.name.clone(), (n, method.return_type.clone()));
            }
            names.members.insert(
                iface.name.clone(),
                Members {
                    params: iface
                        .type_params
                        .iter()
                        .enumerate()
                        .map(|(i, n)| (n.clone(), i))
                        .collect(),
                    types,
                    bases: iface.extends.clone(),
                },
            );
        }
        let Item::Enum(e) = item else { continue };
        let params = e
            .type_params
            .iter()
            .enumerate()
            .map(|(i, p)| (p.clone(), i))
            .collect();
        let result = if e.type_params.is_empty() {
            Type::Named(e.name.clone())
        } else {
            Type::Generic(
                e.name.clone(),
                e.type_params.iter().cloned().map(Type::Named).collect(),
            )
        };
        let mut types = HashMap::new();
        for variant in &e.variants {
            types.insert(
                format!("::{}", variant.name),
                (variant.payload.len(), result.clone()),
            );
            let keys = names.parameter_keys(&format!("::{}", variant.name), variant.payload.len());
            for (i, t) in variant.payload.iter().enumerate() {
                types.insert(format!("?{i}:{}", variant.name), (0, t.clone()));
                types.insert(keys[i].clone(), (variant.payload.len(), t.clone()));
            }
        }
        names.members.insert(
            e.name.clone(),
            Members {
                bases: Vec::new(),
                params,
                types,
            },
        );
    }
}

pub(crate) fn infer(program: &mut Program) {
    let mut names = collection_names(program);
    let mut slots = Vec::new();
    let mut by_param = HashMap::new();

    let mut results = HashMap::new();
    for item in &mut program.items {
        let Item::Function(f) = item else { continue };
        let declared = std::cell::OnceCell::new();
        let omitted = |ty: &Type| {
            matches!(ty, Type::Named(n) if collection(n, &names)==Some(B::Array)
            && !declared.get_or_init(|| f.type_params.iter().collect::<HashSet<_>>()).contains(n))
        };
        if omitted(&f.return_type) {
            f.modifiers.insert(Modifiers::INFERRED_ARRAY);
            results.insert(f.body.id, slots.len());
            slots.push(Slot::default());
        }
        for p in &f.params {
            if omitted(&p.ty) {
                by_param.insert(p.span, slots.len());
                f.modifiers.insert(Modifiers::INFERRED_ARRAY);
                slots.push(Slot::default());
            }
        }
    }
    if slots.is_empty() {
        return;
    }
    index_members(program, &mut names);
    collect_constraints(program, &mut slots, &by_param, &results, &names);
    connect_payloads(&mut slots, &names);
    connect_components(&mut slots, &names);
    seed(&mut slots, &names);
    // Preserve source order among equally direct witnesses, so later
    // conflicting calls are diagnosed against the first concrete call.
    let mut work: VecDeque<_> = slots
        .iter()
        .enumerate()
        .filter_map(|(id, slot)| slot.shape.as_ref().map(|_| id))
        .collect();
    let mut defaults_pending = true;
    loop {
        let Some(id) = work.pop_front() else {
            if !defaults_pending {
                break;
            }
            defaults_pending = false;
            for (i, slot) in slots.iter_mut().enumerate() {
                if slot.shape.is_none() && slot.error_default.is_some() {
                    slot.shape = slot.error_default.take();
                    work.push_back(i);
                }
            }
            continue;
        };
        for next in std::mem::take(&mut slots[id].dependents) {
            slots[next].missing -= 1;
            if slots[next].missing == 0
                && slots[next].shape.is_none()
                && let Some(shape) = composite_shape(&slots, next, &names)
            {
                slots[next].shape = Some(shape);
                work.push_back(next);
            }
        }
        for edge in std::mem::take(&mut slots[id].methods) {
            #[cfg(test)]
            METHODS.with(|c| c.set(c.get() + 1));
            if slots[edge.output].shape.is_none()
                && let Some(receiver) = slots[id].shape.as_ref().and_then(|s| s.shifted(edge.delta))
                && let Some(Value::Known(shape)) =
                    resolved_method(Value::Known(receiver), &edge.method, edge.arity, &names)
                        .and_then(|v| v.shifted(1))
            {
                slots[edge.output].shape = Some(shape);
                work.push_back(edge.output);
            }
        }
        for (next, delta) in std::mem::take(&mut slots[id].links) {
            #[cfg(test)]
            LINKS.with(|c| c.set(c.get() + 1));
            if slots[next].shape.is_none()
                && let Some(shape) = slots[id].shape.as_ref().and_then(|t| t.shifted(delta))
                && shape.depth > 0
            {
                slots[next].shape = Some(shape);
                work.push_back(next);
            }
        }
    }
    for item in &mut program.items {
        let Item::Function(f) = item else { continue };
        if let Some(&index) = results.get(&f.body.id)
            && let Some(t) = &slots[index].shape
            && let Type::Named(name) = &f.return_type
        {
            f.return_type = t.signature(name);
        }
        for param in &mut f.params {
            if let Some(&index) = by_param.get(&param.span)
                && let Some(t) = &slots[index].shape
                && let Type::Named(name) = &param.ty
            {
                param.ty = t.signature(name);
            }
        }
    }
}

fn variant_input(slots: &[Slot], origin: usize) -> (usize, usize, usize) {
    let (parent, edge) = slots[origin].derived.expect("constructor input");
    let role = match slots[parent].methods[edge].method.as_str() {
        "$Some" | "$Ok" | "$task" => 0,
        "$Err" => 1,
        _ => unreachable!("constructor"),
    };
    (role, parent, edge)
}

// A wrapper and all of its projections share one set of component
// witnesses. Signed offsets account for intervening array construction
// and indexing. Joining two wrappers can in turn join two still partial
// payloads, so close the graph before allowing integer defaults.
struct Components {
    parent: Vec<(usize, isize)>,
    size: Vec<usize>,
    depth: Vec<isize>,
    head: Vec<Option<(B, isize)>>,
    // Unprocessed members form an intrusive queue. Concatenation
    // during union takes constant time even for wide sibling matches.
    pending: Vec<Option<(usize, usize)>>,
    next: Vec<Option<usize>>,
    ports: Vec<[Option<(usize, isize)>; 2]>,
}

impl Components {
    fn connect_collection(
        &mut self,
        i: usize,
        slots: &mut [Slot],
        queue: &mut Vec<usize>,
        snapshots: &mut Vec<(usize, isize, usize)>,
        names: &CollectionNames,
    ) {
        for j in 0..slots[i].methods.len() {
            let m = &slots[i].methods[j];
            let (root, offset) = self.find(i);
            if self.depth[root] + offset + m.delta <= 0 {
                continue;
            }
            let (output, delta) = (m.output, m.delta);
            let mut link = |slots: &mut [Slot], out, shift: isize| {
                self.unify((i, shift), (out, 0), queue);
                constrain(slots, i, Some(Value::Slot(out, -shift)));
            };
            if let Some(shift) = array_relation(&m.method, m.arity) {
                link(slots, output, delta + shift);
            } else if m.method == "freeze" && m.arity == 0 {
                // A frozen snapshot shares its element type, while
                // retaining a distinct outer collection identity.
                snapshots.push((i, delta, output));
            } else if m.method == "join" && m.arity == 1 {
                constrain(
                    slots,
                    i,
                    Value::declared(&Type::String, names).shifted(1 - delta),
                );
            }
        }
    }

    fn connect_snapshots(
        &mut self,
        slots: &mut [Slot],
        snapshots: &[(usize, isize, usize)],
        queue: &mut Vec<usize>,
    ) {
        // Index selections by the receiver component and its signed depth.
        // An alias or a containing literal can move the selection arbitrarily
        // far from freeze. Equate only elements, never the two containers.
        if !snapshots.is_empty() {
            let mut selections = HashMap::new();
            for (id, slot) in slots.iter().enumerate() {
                for edge in &slot.methods {
                    if matches!(edge.method.as_str(), "$element" | "$iteration") {
                        let (root, d) = self.find(id);
                        selections
                            .entry((root, d + edge.delta))
                            .or_insert(edge.output);
                    }
                }
            }
            let mut pairs = Vec::new();
            for &(i, delta, output) in snapshots {
                let (root, d) = self.find(output);
                if let Some(&out) = selections.get(&(root, d - 1)) {
                    constrain(slots, i, Some(Value::Slot(out, -delta)));
                    pairs.push(((i, delta), (out, 0)));
                }
            }
            for (input, out) in pairs {
                self.unify(input, out, queue);
            }
        }
    }

    fn find(&mut self, id: usize) -> (usize, isize) {
        let (p, d) = self.parent[id];
        if p == id {
            return (p, d);
        }
        let (root, offset) = self.find(p);
        self.parent[id] = (root, d + offset);
        self.parent[id]
    }

    // depth(b) = depth(a) + delta
    fn join(&mut self, a: usize, b: usize, delta: isize) -> Option<(usize, usize)> {
        let (mut x, l) = self.find(a);
        let (mut y, r) = self.find(b);
        if x == y {
            return None;
        }
        let mut d = l + delta - r;
        if self.size[x] < self.size[y] {
            std::mem::swap(&mut x, &mut y);
            d = -d;
        }
        self.parent[y] = (x, d);
        self.size[x] += self.size[y];
        self.depth[x] = self.depth[x].max(self.depth[y] - d);
        if self.head[x].is_none() {
            self.head[x] = self.head[y].map(|(owner, depth)| (owner, depth - d));
        }
        if let Some((first, last)) = self.pending[y].take() {
            if let Some((_, tail)) = &mut self.pending[x] {
                self.next[*tail] = Some(first);
                *tail = last;
            } else {
                self.pending[x] = Some((first, last));
            }
        }
        Some((x, y))
    }

    // Merging two established groups also equates the corresponding
    // children. Each successful union retires exactly one set of ports.
    fn link(&mut self, group: usize, role: usize, child: (usize, isize), queue: &mut Vec<usize>) {
        let root = self.find(group).0;
        let Some(other) = self.ports[root][role].replace(child) else {
            return;
        };
        self.unify(child, other, queue);
    }

    fn unify(&mut self, child: (usize, isize), other: (usize, isize), queue: &mut Vec<usize>) {
        let mut pairs = vec![(child, other)];
        while let Some(((a, l), (b, r))) = pairs.pop() {
            let Some((parent, old)) = self.join(a, b, l - r) else {
                continue;
            };
            for k in 0..2 {
                if let Some(v) = self.ports[old][k].take()
                    && let Some(u) = self.ports[parent][k].replace(v)
                {
                    pairs.push((v, u));
                }
            }
            if self.head[parent].is_some() && self.pending[parent].is_some() {
                queue.push(parent);
            }
        }
    }
}

fn contextualize_components(
    slots: &mut [Slot],
    groups: &mut Components,
    contexts: &HashMap<usize, (Shape, isize)>,
    names: &CollectionNames,
) {
    // Concrete reverse evidence reaches every signed projection before
    // provisional literal shapes are selected by the seed traversal.
    for (i, slot) in slots.iter_mut().enumerate() {
        let (root, d) = groups.find(i);
        if !slot.bound
            && let Some((shape, offset)) = contexts.get(&root)
            && let Some(context) = shape.shifted(d - offset)
        {
            for value in &mut slot.incoming {
                if let Value::Known(candidate) = value {
                    candidate.contextualize(&context, names);
                }
            }
        }
    }
}

fn connect_components(slots: &mut Vec<Slot>, names: &CollectionNames) {
    fn constructor(slot: &Slot, names: &CollectionNames) -> Option<B> {
        let form = slot.composite.as_ref()?;
        if form.transform.is_some() || names.members.contains_key(&form.head) {
            return None;
        }
        B::from_name(&form.head).filter(|b| matches!(b, B::Option | B::Result))
    }
    // Unary constructors can be deferred method edges. Their synthetic
    // projection is a port just like a composite child. A forwarded head
    // carries its signed array depth, even across a partial Result.
    let head = |s: &Slot| {
        constructor(s, names).map(|b| (b, 1)).or_else(|| {
            let (_, depth, owner) = s.variant?;
            matches!(owner, B::Option | B::Result).then_some((owner, depth))
        })
    };
    let n = slots.len();
    let mut groups = Components {
        parent: (0..n).map(|i| (i, 0)).collect(),
        size: vec![1; n],
        depth: slots.iter().map(|s| 1 + s.nested as isize).collect(),
        head: slots.iter().map(head).collect(),
        pending: (0..n).map(|i| Some((i, i))).collect(),
        next: vec![None; n],
        ports: vec![[None; 2]; n],
    };
    for (id, slot) in slots.iter().enumerate() {
        for &(other, d) in &slot.links {
            groups.join(id, other, d);
        }
        for m in &slot.methods {
            if matches!(m.method.as_str(), "$element" | "$iteration" | "$comparator") {
                groups.join(id, m.output, m.delta);
            }
        }
    }
    // A projection is evidence only once the owner has been identified
    // by a constructor or qualified pattern. Consume it exactly once.
    let mut queue: Vec<_> = (0..n)
        .filter(|&i| groups.parent[i].0 == i && groups.head[i].is_some())
        .collect();
    let mut inputs = vec![Vec::new(); n];
    let mut methods = 0;
    let mut snapshots = Vec::new();
    let mut linked_snapshots = false;
    loop {
        // Process collection contracts in dependency order once the
        // receiver ports have been connected. New equalities can in turn
        // reveal a nested wrapper before the next projection.
        let Some(id) = queue.pop() else {
            if methods == n {
                if linked_snapshots {
                    break;
                }
                groups.connect_snapshots(slots, &snapshots, &mut queue);
                linked_snapshots = true;
                if queue.is_empty() {
                    break;
                }
                continue;
            }
            let i = methods;
            methods += 1;
            groups.connect_collection(i, slots, &mut queue, &mut snapshots, names);
            continue;
        };
        let root = groups.find(id).0;
        let Some((owner, _)) = groups.head[root] else {
            continue;
        };
        let mut cursor = groups.pending[root].take().map(|(first, _)| first);
        while let Some(i) = cursor {
            cursor = groups.next[i];
            #[cfg(test)]
            STRUCTURAL_VISITS.set(STRUCTURAL_VISITS.get() + 1);
            let edges = &mut inputs[i];
            let (parent, offset) = groups.find(i);
            let d = groups.head[parent].expect("known wrapper").1 + offset;
            if d == 1 && constructor(&slots[i], names) == Some(owner) {
                let form = slots[i].composite.as_ref().expect("constructor");
                for (role, v) in form.parts.iter().enumerate() {
                    edges.push((role, v.clone()));
                }
            }
            // A callback depends on the wrapper *head*, not on a
            // materialized receiver. Equate its input, returned component
            // and bypassed component before choosing literal defaults.
            for k in 0..slots[i].dependents.len() {
                let next = slots[i].dependents[k];
                let Some(form) = &slots[next].composite else {
                    continue;
                };
                let Some(Transform::Context(op) | Transform::Result(op, _)) = form.transform else {
                    continue;
                };
                let [Value::Slot(src, shift), value] = form.parts.as_slice() else {
                    continue;
                };
                if *src != i || d + shift != 0 || op.transform(owner).is_none() {
                    continue;
                }
                if matches!(form.transform, Some(Transform::Context(_))) {
                    let equality = value.clone().shifted(1);
                    if let Some(Value::Slot(other, delta)) = equality {
                        groups.unify((other, delta), (next, 0), &mut queue);
                    }
                    constrain(slots, next, equality);
                } else {
                    let (group, offset) = groups.find(next);
                    if groups.head[group].is_none() {
                        groups.head[group] = Some((owner, 1 - offset));
                        queue.push(group);
                    }
                }
            }
            for m in &slots[i].methods {
                if d + m.delta == 0
                    && let Some(role) = payload_index(Some(owner), &m.method, m.arity)
                {
                    edges.push((role, Value::Slot(m.output, -1)));
                }
            }
            for &(role, ref value) in edges.iter() {
                if let Value::Slot(child, shift) = *value {
                    groups.link(i, role, (child, shift), &mut queue);
                }
            }
        }
    }
    // Preserve source order when concrete witnesses disagree.
    let mut witnesses = vec![None::<[Vec<Value>; 2]>; n];
    for (id, edges) in inputs.into_iter().enumerate() {
        for (role, value) in edges {
            witnesses[groups.find(id).0].get_or_insert_default()[role].push(value);
        }
    }
    // A typed use may constrain an entire match or array containing
    // the projection. Route its witness to the shared component before
    // any derived receiver can supply an integer default.
    let mut contexts = HashMap::new();
    for (i, slot) in slots.iter().enumerate() {
        for v in &slot.incoming {
            if let Value::Known(t) = v
                && !t.literal
            {
                let (root, offset) = groups.find(i);
                contexts.entry(root).or_insert_with(|| (t.clone(), offset));
            }
        }
    }
    // A typed snapshot can provide the sole evidence for an empty
    // input. Project the annotation once through the cached contract.
    for (i, delta, output) in snapshots {
        let (root, d) = groups.find(output);
        if let Some((shape, offset)) = contexts.get(&root)
            && let Some(snapshot) = shape.shifted(d - offset - 1)
            && snapshot.depth == 0
            && super::builtin_types::is(&snapshot.base.ty, B::FrozenArray)
            && let Some(item) = resolved_method(Value::Known(snapshot), "$element", 0, names)
            && let Some(Value::Known(input)) = item.shifted(1 - delta)
        {
            let (parent, offset) = groups.find(i);
            contexts
                .entry(parent)
                .or_insert_with(|| (input.clone(), offset));
            constrain(slots, i, Some(Value::Known(input)));
        }
    }
    contextualize_components(&mut slots[..n], &mut groups, &contexts, names);
    let mut wrappers = HashMap::new();
    for (root, entry) in witnesses.into_iter().enumerate() {
        let Some(parts) = entry else { continue };
        let (owner, _) = groups.head[root].expect("wrapper");
        let count = if owner == B::Result { 2 } else { 1 };
        if parts.iter().take(count).all(|p| p.len() <= 1) {
            continue;
        }
        let fields = parts
            .into_iter()
            .take(count)
            .enumerate()
            .map(|(role, values)| {
                let port = slots.len();
                slots.push(Slot::default());
                for v in values {
                    constrain(slots, port, v.shifted(1));
                }
                if let Some((child, shift)) = groups.ports[root][role] {
                    let (group, d) = groups.find(child);
                    if let Some((t, offset)) = contexts.get(&group) {
                        constrain(
                            slots,
                            port,
                            Value::Known(t.clone()).shifted(1 + shift + d - offset),
                        );
                    }
                }
                Some(Value::Slot(port, -1))
            })
            .collect();
        wrappers.insert(root, composite(owner.source_name(), fields, slots));
    }
    for i in 0..n {
        let (root, d) = groups.find(i);
        if let Some(joined) = wrappers.get(&root) {
            let depth = d + groups.head[root].expect("wrapper").1;
            if depth > 0 {
                constrain(slots, i, joined.clone().shifted(depth));
            }
        }
    }
}

// Forward the symbolic constructor along the same signed equalities as
// concrete shapes. The consumer may precede a caller, an assignment, or
// the definition of a forwarding body. Visit each slot at most once.
fn connect_payloads(slots: &mut [Slot], names: &CollectionNames) {
    fn forward(
        queue: &mut VecDeque<usize>,
        slots: &mut [Slot],
        from: usize,
        next: usize,
        delta: isize,
    ) {
        if slots[next].variant.is_none()
            && let Some((src, d, head)) = slots[from].variant
            && d + delta > 0
        {
            slots[next].variant = Some((src, d + delta, head));
            queue.push_back(next);
        }
    }
    let projections = names.transform_payloads.borrow();
    let mut queue: VecDeque<_> = slots
        .iter()
        .enumerate()
        .filter_map(|(i, slot)| slot.variant.map(|_| i))
        .collect();
    while let Some(id) = queue.pop_front() {
        let (origin, depth, owner) = slots[id].variant.expect("constructor");

        for i in 0..slots[id].links.len() {
            let (next, delta) = slots[id].links[i];
            forward(&mut queue, slots, id, next, delta);
        }
        // A proven constructor head satisfies the callback contract
        // before either payload is concrete. Expose the context equality
        // now, since its result can be the input that grounds the owner.
        for i in 0..slots[id].dependents.len() {
            let next = slots[id].dependents[i];
            let Some(form) = &slots[next].composite else {
                continue;
            };
            let Some(Transform::Context(op) | Transform::Result(op, _)) = form.transform else {
                continue;
            };
            if let [Value::Slot(src, delta), expected] = form.parts.as_slice()
                && *src == id
                && depth + delta == 0
                && op.transform(owner).is_some()
            {
                // The result retains the head, but has its own payloads.
                // Forward its cached projections across later equalities.
                if matches!(form.transform, Some(Transform::Result(..))) {
                    if slots[next].variant.is_none() {
                        slots[next].variant = Some((next, 1, owner));
                        queue.push_back(next);
                    }
                    continue;
                }
                let value = expected.clone().shifted(1);
                if let Some(Value::Slot(other, shift)) = value {
                    forward(&mut queue, slots, other, next, shift);
                    forward(&mut queue, slots, next, other, -shift);
                }
                constrain(slots, next, value);
            }
        }
        for i in 0..slots[id].methods.len() {
            let m = &slots[id].methods[i];
            let remaining = depth + m.delta;
            let next = m.output;
            if remaining > 0
                && matches!(m.method.as_str(), "$element" | "$iteration" | "$comparator")
            {
                forward(&mut queue, slots, id, next, m.delta);
            } else if remaining == 0
                && origin != id
                && let Some(role) = payload_index(Some(owner), &m.method, m.arity)
            {
                let (parent, offset) = if slots[origin].derived.is_some() {
                    let (index, parent, edge) = variant_input(slots, origin);
                    if index != role {
                        continue;
                    }
                    (parent, slots[parent].methods[edge].delta)
                } else {
                    let Some(&projection) = projections.get(&(origin, role == 1)) else {
                        continue;
                    };
                    (projection, -1)
                };
                // A new equality may connect already visited endpoints.
                // Transfer their constructors immediately for nested ADTs.
                constrain(slots, parent, Some(Value::Slot(next, -1 - offset)));
                forward(&mut queue, slots, parent, next, 1 + offset);
                forward(&mut queue, slots, next, parent, -1 - offset);
            }
        }
    }
}

// Pattern bindings, callback inputs, method results and fallback arguments
// select the same component. A transform may still be waiting on its head.
fn payload_index(owner: Option<B>, method: &str, arity: usize) -> Option<usize> {
    match (owner, method, arity) {
        (Some(B::Task), "join", 0)
        | (Some(B::Option) | None, "?0:Some", 0)
        | (Some(B::Result) | None, "?0:Ok", 0)
        | (Some(B::Option | B::Result) | None, "unwrap", 0)
        | (Some(B::Option | B::Result) | None, "unwrap_or" | "expect" | "@0:unwrap_or", 1) => {
            Some(0)
        }
        (Some(B::Result) | None, "unwrap_err" | "?0:Err", 0) => Some(1),
        _ => None,
    }
}

fn message_input(owner: B, key: &str, arity: usize, names: &CollectionNames) -> Option<Value> {
    let op = AdtMethod::from_graph_name(key.strip_prefix("@0:")?)?;
    (op.arity() == arity && op.message(owner)).then(|| Value::declared(&Type::String, names))
}

fn projected(
    receiver: Value,
    method: &str,
    arity: usize,
    names: &CollectionNames,
    slots: &mut Vec<Slot>,
) -> Option<Value> {
    // Keep component slots available before the outer value is grounded.
    // Result constructors can establish one side independently of the other.
    let components = matches!(receiver,Value::Slot(id,_) if slots[id].callable.is_some() || slots[id].aggregate.is_some());
    if method == "$Some" && (components || matches!(&receiver,Value::Known(t) if t.literal)) {
        return Some(composite("Option", vec![Some(receiver)], slots));
    }
    if matches!(method, "$Ok" | "$Err") {
        let mut parts = vec![None, None];
        parts[usize::from(method == "$Err")] = Some(receiver);
        return Some(composite("Result", parts, slots));
    }
    if let Value::Slot(id, delta) = receiver {
        // A known variant establishes its owner even when its payload
        // is waiting on the very input being constrained.
        if let Some((origin, depth, owner)) = slots[id].variant
            && delta + depth == 0
        {
            let (index, parent, edge) = variant_input(slots, origin);
            let payload = Value::Slot(parent, slots[parent].methods[edge].delta);
            if payload_index(Some(owner), method, arity) == Some(index) {
                return Some(payload);
            }
            if (owner, method, arity) == (B::Task, "join_result", 0) {
                let cancelled =
                    Value::declared(&Type::Named(B::Cancelled.source_name().into()), names);
                return Some(composite(
                    "Result",
                    vec![Some(payload), Some(cancelled)],
                    slots,
                ));
            }
            if let Some(input) = message_input(owner, method, arity, names) {
                return Some(input);
            }
        }
        if matches!(method, "$iteration" | "$comparator") && delta >= -(slots[id].nested as isize) {
            return receiver.shifted(-1);
        }
        let (origin, depth) = match slots[id].aggregate {
            Some(Value::Slot(src, depth)) => (src, depth),
            _ => (id, 1),
        };
        if delta + depth == 0
            && let Some(form) = &slots[origin].composite
        {
            match (form.collection, method, arity, form.parts.as_slice()) {
                (Some(B::FrozenArray), "$element" | "$iteration", 0, [element]) => {
                    return Some(element.clone());
                }
                (Some(B::Map | B::FrozenMap), "@0:get" | "@0:contains", 1, [key, _])
                | (Some(B::Map), "@0:remove", 1, [key, _]) => return Some(key.clone()),
                (Some(B::Map | B::FrozenMap), "get", 1, [_, value])
                | (Some(B::Map), "remove", 1, [_, value]) => {
                    return projected(value.clone(), "$Some", 1, names, slots);
                }
                (Some(B::Map), "keys", 0, [key, _]) => return key.clone().shifted(1),
                (Some(B::Map), "values", 0, [_, value]) => return value.clone().shifted(1),
                (Some(B::Map), "entries" | "$iteration", 0, [key, value]) => {
                    let pair = composite(
                        &crate::parser::tuples::name(2),
                        vec![Some(key.clone()), Some(value.clone())],
                        slots,
                    );
                    return pair.shifted(isize::from(method == "entries"));
                }
                (Some(B::Map), "freeze", 0, [key, value]) => {
                    return Some(compose(
                        B::FrozenMap.source_name(),
                        Some(B::FrozenMap),
                        vec![Some(key.clone()), Some(value.clone())],
                        slots,
                    ));
                }
                (Some(B::Map | B::FrozenMap), "len", 0, [_, _]) => {
                    return Some(Value::declared(&Type::I64, names));
                }
                _ => {}
            }
            if let Some(owner) = B::from_name(&form.head) {
                if let Some(input) = message_input(owner, method, arity, names) {
                    return Some(input);
                }
                if let Some(i) = payload_index(Some(owner), method, arity) {
                    return form.parts.get(i).cloned();
                }
            }
            if crate::parser::tuples::is_tuple(&form.head)
                && let Some(i) = method
                    .strip_prefix('?')
                    .and_then(|s| s.strip_suffix(":$tuple"))
                    .and_then(|s| s.parse::<usize>().ok())
            {
                return form.parts.get(i).cloned();
            }
            // A member referring to one parameter depends only on that
            // child. Resolve it before considering the full instantiated type.
            if let Some(m) = names.owner(&form.head, method)
                && let Some((n, ty)) = m.types.get(method)
                && *n == arity
            {
                let mut leaf = ty;
                let mut depth = 0;
                while let Some(item) = element(leaf, names) {
                    depth += 1;
                    leaf = item;
                }
                if let Type::Named(name) = leaf
                    && let Some(&i) = m.params.get(name)
                {
                    return form.parts.get(i)?.clone().shifted(depth);
                }
            }
            if method.strip_prefix("$arg:") == Some(&form.head) {
                return form.parts.get(arity).cloned();
            }
        }
        // The projected role can be constrained before the wrapper has
        // a concrete type. Share its forward and reverse dependency edges.
        let transform = if delta + depth == 0
            && let Some(form) = &slots[origin].composite
            && let Some(Transform::Result(op, owner)) = &form.transform
            && let [source, callback] = form.parts.as_slice()
            && let Some(index) = payload_index(None, method, arity)
        {
            let error = index == 1;
            if let Some(&output) = names.transform_payloads.borrow().get(&(origin, error)) {
                return Some(Value::Slot(output, -1));
            }
            Some((*op, owner.clone(), source.clone(), callback.clone(), error))
        } else {
            None
        };
        let output = defer_projection(slots, id, delta, method, arity);
        let result = Value::Slot(output, -1);
        if let Some((op, owner, source, callback, error)) = transform {
            names
                .transform_payloads
                .borrow_mut()
                .insert((origin, error), output);
            // A payload can arrive through either the callback or the
            // bypassed variant. Both constrain the same projection, even
            // when the callback has a fully declared return type.
            let role = if error { "unwrap_err" } else { "unwrap" };
            let selected = |variant: &str| (variant == "Err") == error;
            let mut retained = false;
            let mut wrapped = false;
            let mut direct = false;
            for contract in transforms(&owner, op) {
                retained |= contract.retained.is_some_and(selected);
                wrapped |= contract.wrap.is_some_and(selected);
                direct |= contract.wrap.is_none();
            }
            let mut payload = |v: Value| projected(v, role, 0, names, slots);
            let bypass = retained.then(|| payload(source)).flatten();
            let supplied = if wrapped {
                Some(callback)
            } else if direct {
                payload(callback)
            } else {
                None
            };
            for target in [bypass, supplied].into_iter().flatten() {
                callback_context(slots, owner.clone(), op, &target, result.clone());
            }
        }
        // Resolve concrete frozen receivers first. For an ungrounded
        // nested index a contextual element can also supply its array.
        if method == "$element" {
            slots[output].links.push((id, -delta));
        }
        // Project from the wrapper itself for evidence supplied by a
        // contextual annotation. Selecting the constructor input here
        // would just connect that input to itself.
        let wrapper = match method {
            "$Some" => Some((B::Option, "unwrap")),
            "$Ok" => Some((B::Result, "unwrap")),
            "$Err" => Some((B::Result, "unwrap_err")),
            "$task" => Some((B::Task, "join")),
            _ => None,
        };
        if let Some((owner, role)) = wrapper {
            slots[output].variant = Some((output, 1, owner));
            let payload = defer_projection(slots, output, -1, role, 0);
            names.expected(slots, Some(&receiver), &Value::Slot(payload, -1));
        }
        return Some(result);
    }
    resolved_method(receiver, method, arity, names)
}

// Reserve one dimension for a projection that may resolve to a scalar.
fn defer_projection(
    slots: &mut Vec<Slot>,
    id: usize,
    delta: isize,
    method: &str,
    arity: usize,
) -> usize {
    let output = slots.len();
    slots.push(Slot {
        derived: Some((id, slots[id].methods.len())),
        ..Slot::default()
    });
    slots[id].methods.push(PendingMethod {
        delta,
        method: method.to_owned(),
        arity,
        output,
    });
    output
}

fn resolved_method(
    receiver: Value,
    method: &str,
    arity: usize,
    names: &CollectionNames,
) -> Option<Value> {
    let Value::Known(shape) = &receiver else {
        return None;
    };
    // Retain the receiver while its address is a key. All repeated lookup
    // results, including nested Map payloads, share their materialization.
    let key = (
        Rc::as_ptr(&shape.base),
        shape.depth,
        shape.literal,
        method.to_owned(),
        arity,
    );
    if let Some((_, v)) = names.projections.borrow().get(&key) {
        return v.clone();
    }
    #[cfg(test)]
    MATERIALIZATIONS.set(MATERIALIZATIONS.get() + 1);
    let result = if method == "$task" {
        Some(Value::Known(Shape {
            literal: false,
            base: Rc::new(Base {
                ty: Type::Generic(B::Task.source_name().into(), Vec::new()),
                spelling: None,
                payload: None,
                parts: vec![shape.clone()],
            }),
            depth: 0,
        }))
    } else if method == "$Some" && arity == 1 {
        #[cfg(test)]
        WRAPPER_NODES.set(WRAPPER_NODES.get() + 1);
        Some(Value::Known(Shape {
            literal: shape.literal,
            base: Rc::new(Base {
                ty: Type::Named("Option".into()),
                spelling: None,
                payload: Some(shape.clone()),
                parts: Vec::new(),
            }),
            depth: 0,
        }))
    } else {
        compute_method(receiver.clone(), method, arity, names)
    };
    names
        .projections
        .borrow_mut()
        .insert(key, (shape.base.clone(), result.clone()));
    result
}
// These inputs are independent of the element. Use the same contract
// for a concrete receiver and an Array still waiting on its element.
fn array_input(key: &str, arity: usize) -> Option<Type> {
    match (key, arity) {
        ("@0:insert" | "@0:slice" | "@1:slice" | "@0:swap" | "@1:swap", 2) | ("@0:remove", 1) => {
            Some(Type::I64)
        }
        ("@0:join", 1) => Some(Type::String),
        _ => None,
    }
}

// Signed depth of the synthetic result slot relative to an Array
// receiver. Use one contract for resolved shapes and deferred evidence.
fn array_relation(method: &str, arity: usize) -> Option<isize> {
    match (method, arity) {
        ("@0:concat" | "@0:content_equals" | "concat", 1) | ("slice", 2) => Some(1),
        ("@0:push" | "@0:fill" | "@0:contains" | "@0:index_of" | "remove", 1)
        | ("@1:insert", 2)
        | ("pop", 0) => Some(0),
        _ => None,
    }
}

fn compute_method(
    receiver: Value,
    method: &str,
    arity: usize,
    names: &CollectionNames,
) -> Option<Value> {
    match &receiver {
        Value::Known(shape) if shape.depth == 0 => {
            if let Some(head) = method.strip_prefix("$arg:") {
                if let Some(child) = &shape.base.payload
                    && head == "Option"
                    && arity == 0
                {
                    let mut result = child.clone();
                    result.literal &= shape.literal;
                    return Some(Value::Known(result));
                }
                if let Type::Generic(n, parts) = &shape.base.ty
                    && n == head
                {
                    if let Some(child) = shape.base.parts.get(arity) {
                        let mut result = child.clone();
                        result.literal &= shape.literal;
                        return Some(Value::Known(result));
                    }
                    return Some(Value::declared(parts.get(arity)?, names));
                }
                return None;
            }
            if method.starts_with('@') {
                let owner = if shape.base.payload.is_some() {
                    Some(B::Option)
                } else {
                    super::builtin_types::resolve(&shape.base.ty).map(|r| r.id)
                };
                if let Some(input) = owner.and_then(|id| message_input(id, method, arity, names)) {
                    return Some(input);
                }
            }
            if let Type::Generic(head, _) = &shape.base.ty
                && !shape.base.parts.is_empty()
                && let Some(owner @ (B::Result | B::Task)) = B::from_name(head)
                && let Some(i) = payload_index(Some(owner), method, arity)
            {
                return shape.base.parts.get(i).cloned().map(|mut child| {
                    child.literal &= shape.literal;
                    Value::Known(child)
                });
            }
            if let Some(child) = &shape.base.payload {
                return match (method, arity) {
                    _ if payload_index(Some(B::Option), method, arity).is_some() => {
                        let mut result = child.clone();
                        result.literal &= shape.literal;
                        Some(Value::Known(result))
                    }
                    ("is_some" | "is_none", 0) => Some(Value::declared(&Type::Bool, names)),
                    _ => None,
                };
            }
            let materialized;
            let ty = if shape.base.parts.is_empty() {
                &shape.base.ty
            } else {
                materialized = shape.leaf(names.array_name.as_deref().unwrap_or("Array"));
                &materialized
            };
            match ty {
                Type::Named(n) if let Some(m) = names.owner(n, method) => {
                    return m.result(method, &[], arity, names);
                }
                Type::Generic(n, args) if let Some(m) = names.owner(n, method) => {
                    return m.result(method, args, arity, names);
                }
                _ => {}
            }
            if let Type::FixedArray(element, _) = ty {
                // The checker dispatches non-resizing methods through Array.
                // Keep the original receiver for fixed-length validation.
                if matches!(method, "push" | "pop" | "insert" | "remove") {
                    return None;
                }
                return compute_method(
                    Value::declared(element, names).shifted(1)?,
                    method,
                    arity,
                    names,
                );
            }
            if let Type::Generic(n, args) = ty
                && crate::parser::tuples::is_tuple(n)
                && let Some(i) = method
                    .strip_prefix('?')
                    .and_then(|s| s.strip_suffix(":$tuple"))
                    .and_then(|s| s.parse::<usize>().ok())
            {
                return Some(Value::declared(args.get(i)?, names));
            }
            if let Some(resolved) = super::builtin_types::resolve(ty) {
                let index = match (resolved.id, method, arity) {
                    (B::Map, "$iteration", 0) => {
                        return Some(Value::known(
                            Type::Generic("$Tuple2".into(), resolved.args.to_vec()),
                            0,
                            names,
                        ));
                    }
                    (B::Channel, "recv", 0)
                    | (B::FrozenArray, "$iteration", 0)
                    | (B::FrozenArray, "$element", 0) => 0,
                    (owner, _, _) if let Some(i) = payload_index(Some(owner), method, arity) => i,
                    _ => return intrinsic_result(ty, method, arity, names),
                };
                return Some(Value::declared(resolved.args.get(index)?, names));
            }
            intrinsic_result(ty, method, arity, names)
        }
        _ => match (method, arity) {
            _ if let Some(input) = array_input(method, arity) => {
                Some(Value::declared(&input, names))
            }
            _ if let Some(shift) = array_relation(method, arity) => receiver.shifted(shift - 1),
            ("$iteration" | "$element" | "$comparator", 0) => receiver.shifted(-1),
            ("freeze", 0) => {
                let Value::Known(item) = receiver.shifted(-1)? else {
                    return None;
                };
                Some(Value::known(
                    B::FrozenArray.apply(vec![item.materialize(names)]),
                    0,
                    names,
                ))
            }
            ("index_of", 1) => Some(Value::declared(&B::Option.apply(vec![Type::I64]), names)),
            ("len", 0) => Some(Value::declared(&Type::I64, names)),
            ("to_string", 0) | ("join", 1) => Some(Value::declared(&Type::String, names)),
            ("contains" | "content_equals", 1) | ("is_empty", 0) => {
                Some(Value::declared(&Type::Bool, names))
            }
            _ => None,
        },
    }
}

fn intrinsic_result(
    ty: &Type,
    method: &str,
    arity: usize,
    names: &CollectionNames,
) -> Option<Value> {
    use super::intrinsics::{self, AdtMethod as A, IntrinsicReturn, Lookup};
    if let Some(key) = method.strip_prefix('@') {
        let (index, spelling) = key.split_once(':')?;
        let input =
            intrinsics::resolve_intrinsic(ty, spelling, arity)?.input(ty, index.parse().ok()?)?;
        return Some(Value::declared(input, names));
    }
    match intrinsics::lookup(ty, method) {
        Lookup::Intrinsic(signature) if signature.arity == arity => {
            let IntrinsicReturn::Fixed(result) = signature.ret else {
                return None;
            };
            if element(&result, names).is_some() {
                Some(Value::declared(&result, names))
            } else {
                Some(Value::known(result, 0, names))
            }
        }
        Lookup::Adt(op) if op.arity() == arity => {
            let args = super::builtin_types::resolve(ty)?.args;
            match op {
                A::Unwrap | A::Expect | A::UnwrapOr => Some(Value::declared(args.first()?, names)),
                A::UnwrapErr => Some(Value::declared(args.get(1)?, names)),
                A::IsSome | A::IsNone | A::IsOk | A::IsErr => {
                    Some(Value::declared(&Type::Bool, names))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

// A slot represents at least one Array dimension. For a conditional
// expression use an extra dimension internally, then remove it on use.
// This lets scalar branches and arrays with unresolved elements share the
// same equality constraints. The checker still validates all branches.
fn joined_value(
    names: &CollectionNames,
    slots: &mut Vec<Slot>,
    members: impl IntoIterator<Item = Option<Value>>,
    array: bool,
) -> Value {
    let members: Vec<_> = members.into_iter().flatten().collect();
    let grounded = !members.is_empty() && members.iter().all(|v| v.grounded(slots));
    let id = slots.len();
    slots.push(Slot {
        grounded,
        ..Slot::default()
    });
    for value in members {
        names.install(slots, id, -1, &value);
    }
    Value::Slot(id, if array { 0 } else { -1 })
}

fn join_children(
    names: &CollectionNames,
    expr: &Expr,
    slots: &mut Vec<Slot>,
    values: &mut HashMap<ExprId, Value>,
) -> Value {
    match &expr.kind {
        ExprKind::ArrayLiteral { elements } => joined_value(
            names,
            slots,
            elements.iter().map(|e| values.remove(&e.id())),
            true,
        ),
        ExprKind::Ternary { data } => {
            names.condition(slots, values.get(&data.condition.id()));
            joined_value(
                names,
                slots,
                [
                    values.remove(&data.then_expr.id()),
                    values.remove(&data.else_expr.id()),
                ],
                false,
            )
        }
        ExprKind::Match { data } => {
            for guard in data.arms.iter().flat_map(|arm| &arm.guard) {
                if let Guard::If(condition) = guard {
                    names.condition(slots, values.get(&condition.id()));
                }
            }
            joined_value(
                names,
                slots,
                data.arms.iter().map(|arm| match &arm.body {
                    MatchBody::Expr(e) => values.remove(&e.id()),
                    MatchBody::Block(b) => match b.stmts.last() {
                        Some(Stmt::Expr(s)) => values.remove(&s.expr.id()),
                        _ => None,
                    },
                }),
                false,
            )
        }
        _ => unreachable!("joined expression"),
    }
}

fn constructor_result(
    call: &StaticCallExpr,
    names: &CollectionNames,
    slots: &mut Vec<Slot>,
    values: &mut HashMap<ExprId, Value>,
) -> Option<Value> {
    use super::intrinsics::StorageFlow;

    if crate::parser::tuples::is_tuple(&call.class) {
        let parts = call
            .args
            .iter()
            .map(|a| values.get(&a.expr.id()).cloned())
            .collect();
        return Some(composite(&call.class, parts, slots));
    }
    if let Some(c) = BuiltinConstructor::resolve(&call.class, &call.method)
        && call.args.len() == c.arity()
    {
        use super::builtin_constructors::ConstructorParam;
        if let [arg] = call.args.as_slice() {
            let (int_ty, bool_ty) = (Type::I64, Type::Bool);
            let expected = match c.param() {
                ConstructorParam::I64 => Some(&int_ty),
                ConstructorParam::Bool => Some(&bool_ty),
                ConstructorParam::Element => call.type_args.first(),
                ConstructorParam::None => None,
            };
            let child = values.remove(&arg.expr.id());
            let part = if let Some(ty) = expected {
                let t = Value::declared(ty, names);
                names.expected(slots, child.as_ref(), &t);
                Some(t)
            } else {
                child
            };
            if c.transfers() {
                return Some(composite(c.class().source_name(), vec![part], slots));
            }
        }
        if c.class() != B::Map && c.type_arity() == call.type_args.len() {
            return Some(Value::known(
                c.result_type(call.type_args.clone()),
                0,
                names,
            ));
        }
    }
    let key = format!("::{}", call.method);
    if let Some(owner) = names.owner(&call.class, &key) {
        for (param, arg) in names
            .parameters
            .get(&key)
            .into_iter()
            .flatten()
            .zip(&call.args)
        {
            if let Some(input @ Value::Slot(..)) = values.get(&arg.expr.id())
                && let Some(t) = owner.result(param, &call.type_args, call.args.len(), names)
            {
                names.expected(slots, Some(input), &t);
            }
        }
        if call.type_args.is_empty() && !owner.params.is_empty() {
            return infer_constructor(&call.class, &key, &call.args, owner, values, names, slots);
        }
        return owner.result(&key, &call.type_args, call.args.len(), names);
    }
    if let Some(entry) = super::intrinsics::primitive_static(&call.class, &call.method) {
        if entry.params.len() != call.args.len() || !call.type_args.is_empty() {
            return None;
        }
        for (param, arg) in entry.params.iter().zip(&call.args) {
            if let Some(v @ Value::Slot(..)) = values.get(&arg.expr.id()) {
                names.expected(slots, Some(v), &Value::declared(&param.to_source(), names));
            }
        }
        return Some(Value::declared(&entry.ret.to_source(), names));
    }
    if call.class == "Option"
        && call.method == "None"
        && call.args.is_empty()
        && call.type_args.is_empty()
    {
        return empty_option(names, slots);
    }
    if call.class == "Option"
        && call.method == "None"
        && call.args.is_empty()
        && call.type_args.len() == 1
    {
        return Some(Value::known(
            B::Option.apply(call.type_args.clone()),
            0,
            names,
        ));
    }
    if call.class == "Option"
        && call.method == "Some"
        && let [arg] = call.args.as_slice()
    {
        if let [ty] = call.type_args.as_slice() {
            names.expected(
                slots,
                values.get(&arg.expr.id()),
                &Value::declared(ty, names),
            );
            return Some(Value::known(B::Option.apply(vec![ty.clone()]), 0, names));
        }
        return projected(values.remove(&arg.expr.id())?, "$Some", 1, names, slots);
    }
    if call.class == "Result"
        && matches!(call.method.as_str(), "Ok" | "Err")
        && let [arg] = call.args.as_slice()
    {
        if call.type_args.len() == 2 {
            let ty = &call.type_args[usize::from(call.method == "Err")];
            names.expected(
                slots,
                values.get(&arg.expr.id()),
                &Value::declared(ty, names),
            );
            return Some(Value::known(
                B::Result.apply(call.type_args.clone()),
                0,
                names,
            ));
        }
        return projected(
            values.remove(&arg.expr.id())?,
            &format!("${}", call.method),
            1,
            names,
            slots,
        );
    }
    let owner = collection(&call.class, names)?;
    if owner == B::Map && call.type_args.is_empty() && call.method == "new" {
        return Some(compose(&call.class, Some(owner), vec![None, None], slots));
    }
    if owner != B::Array {
        let constructor = BuiltinConstructor::lookup(Some(owner), &call.method)?;
        if call.args.len() != constructor.arity()
            || call.type_args.len() != constructor.type_arity()
        {
            return None;
        }
        return Some(Value::known(
            Type::Generic(call.class.clone(), call.type_args.clone()),
            0,
            names,
        ));
    }
    let flow = crate::stdlib_schema::array_storage_flow(&call.method, call.args.len(), true)?;
    if call.method == "with_len" {
        names.expected(
            slots,
            values.get(&call.args[0].expr.id()),
            &Value::declared(&Type::I64, names),
        );
    }
    if let [element] = call.type_args.as_slice() {
        let item = Value::declared(element, names);
        if let StorageFlow::ArgumentToResult(i) = flow {
            names.expected(slots, values.get(&call.args[i].expr.id()), &item);
        }
        return item.shifted(1);
    }
    let seed = match flow {
        StorageFlow::Empty => None,
        StorageFlow::ArgumentToResult(i) => values.remove(&call.args[i].expr.id()),
        _ => return None,
    };
    Some(joined_value(names, slots, [seed], true))
}

struct Signatures<'a> {
    functions: HashMap<&'a str, std::cell::OnceCell<Value>>,
    builtin_values: std::cell::RefCell<HashMap<FreeBuiltin, Value>>,
    generic: HashMap<&'a str, &'a FunctionDecl>,
    inputs: HashMap<&'a str, Rc<ClosureSignature>>,
    explicit_returns: HashMap<BodyId, Value>,
    returns: HashMap<&'a str, Option<Value>>,
}
fn concrete(ty: &Type, params: &HashSet<&str>) -> bool {
    params.is_empty() || !super::type_checker::generics::uses_parameters(ty, params)
}
fn signatures<'a>(
    program: &'a Program,
    results: &HashMap<BodyId, usize>,
    by_param: &HashMap<crate::diagnostics::Span, usize>,
    names: &CollectionNames,
) -> Signatures<'a> {
    let mut generic = HashMap::new();
    let mut functions = HashMap::new();
    let mut returns = HashMap::new();
    let mut inputs = HashMap::new();
    let mut explicit_returns = HashMap::new();
    // Imported names are resolved later. Reserve their local spellings
    // so the builtin fallback cannot supply an unrelated signature.
    for import in &program.imports {
        if let Some(name) = import
            .alias
            .as_deref()
            .or_else(|| import.path.rsplit("::").next())
            && FreeBuiltin::from_name(name).is_some()
        {
            returns.insert(name, None);
        }
    }
    for item in &program.items {
        let Item::Function(f) = item else { continue };

        let variables = f.type_params.iter().map(String::as_str).collect();
        let result = results
            .get(&f.body.id)
            .map(|&id| Value::Slot(id, 0))
            .unwrap_or_else(|| Value::declared(&f.return_type, names));
        let parameters = f
            .params
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                let value = by_param
                    .get(&p.span)
                    .map(|&id| Value::Slot(id, 0))
                    .or_else(|| {
                        concrete(&p.ty, &variables).then(|| Value::declared(&p.ty, names))
                    })?;
                Some((i, value))
            })
            .collect();
        inputs.insert(
            f.name.as_str(),
            Rc::new(ClosureSignature {
                parameters,
                result: concrete(&f.return_type, &variables).then(|| result.clone()),
            }),
        );
        if !variables.is_empty() {
            generic.insert(f.name.as_str(), f);
        } else {
            functions.insert(f.name.as_str(), std::cell::OnceCell::new());
        }
        if !concrete(&f.return_type, &variables) {
            returns.insert(f.name.as_str(), None);
            continue;
        }
        if !matches!(f.return_type, Type::Void | Type::Never) {
            explicit_returns.insert(f.body.id, result.clone());
        }
        returns.insert(f.name.as_str(), Some(result));
    }
    for class in super::field_writes::classes(program) {
        let variables = class.type_params.iter().map(String::as_str).collect();
        for m in &class.methods {
            if concrete(&m.return_type, &variables)
                && !matches!(m.return_type, Type::Void | Type::Never)
            {
                explicit_returns.insert(m.body.id, Value::declared(&m.return_type, names));
            }
        }
    }
    Signatures {
        builtin_values: Default::default(),
        functions,
        generic,
        inputs,
        explicit_returns,
        returns,
    }
}

// A qualified empty constructor determines the owner without
// supplying an element type. Give it an ungrounded payload port so the
// usual constructor edges can link a bare pattern back to the caller.
fn empty_option(names: &CollectionNames, slots: &mut Vec<Slot>) -> Option<Value> {
    if names.members.contains_key("Option") {
        return None;
    }
    let id = slots.len();
    slots.push(Slot::default());
    projected(Value::Slot(id, -1), "$Some", 1, names, slots)
}

type PatternSources = HashMap<(usize, isize, B), Value>;
fn pattern_source(
    v: &Value,
    owner: B,
    sources: &mut PatternSources,
    names: &CollectionNames,
    slots: &mut Vec<Slot>,
) -> Value {
    let Value::Slot(id, delta) = *v else {
        return v.clone();
    };
    if slots[id].composite.is_some() {
        return v.clone();
    }
    sources
        .entry((id, delta, owner))
        .or_insert_with(|| {
            let variants: &[_] = if owner == B::Option {
                &["?0:Some"]
            } else {
                &["?0:Ok", "?0:Err"]
            };
            let parts = variants
                .iter()
                .map(|role| projected(v.clone(), role, 0, names, slots))
                .collect();
            let wrapper = composite(owner.source_name(), parts, slots);
            names.expected(slots, Some(v), &wrapper);
            wrapper
        })
        .clone()
}

fn pattern_values(
    p: &Pattern,
    sources: &mut PatternSources,
    source: Value,
    bindings: &mut HashMap<String, Value>,
    names: &CollectionNames,
    slots: &mut Vec<Slot>,
) {
    let mut pending = vec![(p, source)];
    while let Some((pattern, v)) = pending.pop() {
        match pattern {
            Pattern::LiteralInt(..) => {
                names.expected(slots, Some(&v), &Value::integer_literal(names))
            }
            Pattern::LiteralBool(..) | Pattern::LiteralChar(..) | Pattern::LiteralString(..) => {
                let ty = match pattern {
                    Pattern::LiteralBool(..) => Type::Bool,
                    Pattern::LiteralChar(..) => Type::Char,
                    _ => Type::String,
                };
                names.expected(slots, Some(&v), &Value::declared(&ty, names));
            }
            Pattern::Binding { name, .. } => {
                bindings.insert(name.clone(), v);
            }
            Pattern::ClassDowncast {
                class_name,
                binding,
                ..
            } => {
                if let Some(value) = projected(v, &format!("?0:{class_name}"), 0, names, slots) {
                    bindings.insert(binding.clone(), value);
                }
            }
            Pattern::EnumVariant { enum_name, .. } => {
                if let Some(owner @ (B::Option | B::Result)) = B::from_name(enum_name)
                    && !names.members.contains_key(enum_name)
                {
                    pattern_source(&v, owner, sources, names, slots);
                }
            }
            Pattern::EnumVariantTuple {
                enum_name,
                variant,
                fields,
                ..
            } => {
                // Nested arms share the same component ports. A pair
                // of Ok and Err patterns can jointly ground one Result.
                let source = if let Some(owner @ (B::Option | B::Result)) = B::from_name(enum_name)
                    && !names.members.contains_key(enum_name)
                {
                    pattern_source(&v, owner, sources, names, slots)
                } else {
                    v
                };
                for (i, child) in fields.iter().enumerate() {
                    if let Some(payload) =
                        projected(source.clone(), &format!("?{i}:{variant}"), 0, names, slots)
                    {
                        pending.push((child, payload));
                    }
                }
            }
            _ => {}
        }
    }
}

fn apply_parameters(
    params: &[(usize, Value)],
    data: &CallExpr,
    values: &HashMap<ExprId, Value>,
    slots: &mut [Slot],
    names: &CollectionNames,
) {
    for (i, ty) in params {
        if let Some(arg) = data.args.get(*i) {
            let actual = values.get(&arg.expr.id());
            if let Value::Slot(id, 0) = ty {
                constrain(slots, *id, actual.cloned());
            } else {
                names.expected(slots, actual, ty);
            }
        }
    }
}

// A shared function type is independent of the possible execution targets.
// The very same parameter and result slots are used for direct calls,
// aliases, typed arguments and agreeing alternatives.
fn function_value(sig: Rc<ClosureSignature>, slots: &mut Vec<Slot>) -> Value {
    #[cfg(test)]
    SIGNATURE_PARTS.set(SIGNATURE_PARTS.get() + sig.parameters.len() + 1);
    let parts = sig
        .parameters
        .iter()
        .map(|(_, p)| Some(p.clone()))
        .chain([sig.result.clone()])
        .collect();
    let id = slots.len();
    let v = composite("$fn", parts, slots);
    slots[id].callable = Some((-1, sig));
    v
}
fn signature_of(slots: &[Slot], v: Option<&Value>) -> Option<Rc<ClosureSignature>> {
    let Value::Slot(id, d) = v? else { return None };
    let (at, sig) = slots[*id].callable.as_ref()?;
    (at == d).then(|| sig.clone())
}

// Keep the owners live for the duration of the solve. Repeated stores
// through aliases must not expand the same formal vectors on every use.
type SignaturePairs = std::cell::RefCell<
    HashMap<
        (*const ClosureSignature, *const ClosureSignature),
        (Rc<ClosureSignature>, Rc<ClosureSignature>),
    >,
>;

impl CollectionNames {
    fn link_signatures(
        &self,
        slots: &mut [Slot],
        left: &Rc<ClosureSignature>,
        right: &Rc<ClosureSignature>,
    ) {
        if Rc::ptr_eq(left, right) || left.parameters.len() != right.parameters.len() {
            return;
        }
        let l = Rc::as_ptr(left);
        let r = Rc::as_ptr(right);
        if self
            .signature_pairs
            .borrow_mut()
            .insert((l.min(r), l.max(r)), (left.clone(), right.clone()))
            .is_some()
        {
            return;
        }
        #[cfg(test)]
        COMPONENT_VISITS.set(COMPONENT_VISITS.get() + left.parameters.len() + 1);
        let mut link = |a: &Value, b: &Value| {
            if matches!(a, Value::Slot(..)) {
                link_value(slots, Some(a), b);
            } else {
                link_value(slots, Some(b), a);
            }
        };
        for ((i, a), (j, b)) in left.parameters.iter().zip(&right.parameters) {
            if i == j {
                link(a, b);
            }
        }
        if let (Some(a), Some(b)) = (&left.result, &right.result) {
            link(a, b);
        }
    }
}

// Hold the owner alongside each key so an address cannot be recycled
// during inference. A typed formal may be used at many call sites.
struct DeclaredSignature {
    _owner: Rc<Base>,
    signature: Rc<ClosureSignature>,
    linked: HashSet<usize>,
}

impl CollectionNames {
    // Fixed lengths are validated by ordinary checking. Only the component
    // relation counts fixed and dynamic dimensions alike, so an array
    // literal can supply evidence without changing its declared target.
    fn component_type<'a>(&self, mut ty: &'a Type) -> (&'a Type, usize) {
        let mut depth = 0;
        loop {
            ty = match ty {
                Type::FixedArray(item, _) => item,
                _ if let Some(item) = element(ty, self) => item,
                _ => return (ty, depth),
            };
            depth += 1;
        }
    }

    fn fixed_view(&self, value: &Value) -> Option<Value> {
        let Value::Known(t) = value else { return None };
        if !matches!(t.base.ty, Type::FixedArray(..)) {
            return None;
        }
        let mut cache = self.fixed_components.borrow_mut();
        let (_, view) = cache.entry(Rc::as_ptr(&t.base)).or_insert_with(|| {
            let (leaf, depth) = self.component_type(&t.base.ty);
            (t.base.clone(), Value::known(leaf.clone(), depth, self))
        });
        view.clone().shifted(t.depth as isize)
    }

    fn callable_at(&self, slots: &[Slot], value: &Value) -> Option<(isize, Rc<ClosureSignature>)> {
        match value {
            Value::Slot(id, delta) => {
                let (at, sig) = slots[*id].callable.as_ref()?;
                Some((at - delta, sig.clone()))
            }
            Value::Known(t) if matches!(t.base.ty, Type::Fn(..) | Type::Closure(..)) => {
                let mut cache = self.callables.borrow_mut();
                let sig = cache
                    .entry(Rc::as_ptr(&t.base))
                    .or_insert_with(|| DeclaredSignature {
                        _owner: t.base.clone(),
                        signature: declared_callable(&t.base.ty, &HashSet::new(), self)
                            .expect("function type"),
                        linked: HashSet::new(),
                    });
                Some((-(t.depth as isize), sig.signature.clone()))
            }
            _ => None,
        }
    }

    // The original component and its array depth travel together. In
    // particular, a typed element can precede or follow an inferred one.
    fn aggregate(slots: &[Slot], v: &Value) -> Option<Value> {
        match v {
            Value::Slot(id, d) => slots[*id].aggregate.clone()?.shifted(*d),
            Value::Known(t) if matches!(t.base.ty, Type::Generic(..)) => Some(v.clone()),
            _ => None,
        }
    }

    fn install(&self, slots: &mut [Slot], id: usize, delta: isize, value: &Value) {
        // A collection slot can be populated by a store as well as by
        // a literal. Preserve its proven index depth through either route.
        let dimensions = match value {
            Value::Known(s) => s.depth,
            Value::Slot(other, d) => (1 + slots[*other].nested).saturating_add_signed(*d),
        };
        slots[id].nested = slots[id]
            .nested
            .max(dimensions.saturating_add_signed(-delta - 1));
        // The ordinary equality edges still connect every alternative,
        // including its reverse wrapper projection. One representative
        // suffices to seed that graph from an extracted payload.
        if slots[id].variant.is_none()
            && let Value::Slot(other, d) = value
            && let Some((origin, depth, owner)) = slots[*other].variant
        {
            slots[id].variant = Some((origin, depth + d - delta, owner));
        }
        if slots[id].callable.is_none() && slots[id].aggregate.is_none() {
            let view = self.fixed_view(value);
            let component = view.as_ref().unwrap_or(value);
            if let Some((offset, sig)) = self.callable_at(slots, component) {
                slots[id].callable = Some((offset + delta, sig));
            } else {
                slots[id].aggregate =
                    Self::aggregate(slots, component).and_then(|v| v.shifted(-delta));
            }
            link_value(slots, Some(&Value::Slot(id, delta)), value);
        } else {
            self.expected(slots, Some(&Value::Slot(id, delta)), value);
        }
    }

    // Borrow the annotation down to its unresolved leaves. A deep Option or
    // tuple chain must not materialize each intermediate type on the way.
    fn typed_components(&self, slots: &mut [Slot], source: usize, ty: &Rc<Base>) {
        if self
            .component_types
            .borrow_mut()
            .insert((source, Rc::as_ptr(ty)), ty.clone())
            .is_some()
        {
            return;
        }
        let mut pending = vec![(source, &ty.ty)];
        let mut evidence = Vec::new();
        let mut links = Vec::new();
        while let Some((id, t)) = pending.pop() {
            let Type::Generic(head, params) = t else {
                continue;
            };
            let form = slots[id].composite.as_ref().expect("aggregate");
            // A declared root uses the canonical collection name while
            // nested annotations can still carry the imported spelling.
            let name = if std::ptr::eq(t, &ty.ty) {
                ty.spelling.as_ref().unwrap_or(head)
            } else {
                head
            };
            if name != &form.head
                && form
                    .collection
                    .is_none_or(|kind| collection(name, self) != Some(kind))
            {
                continue;
            }
            #[cfg(test)]
            COMPONENT_VISITS.set(COMPONENT_VISITS.get() + form.parts.len());
            for (part, ty) in form.parts.iter().zip(params) {
                let Value::Slot(child, depth) = part else {
                    continue;
                };
                let (ty, dimensions) = self.component_type(ty);
                let level = *depth - dimensions as isize;
                if let Some(Value::Slot(next, pos)) = slots[*child].aggregate
                    && pos + level == 0
                {
                    pending.push((next, ty));
                } else if let Some((pos, sig)) = &slots[*child].callable
                    && *pos == level
                    && let Some(context) = declared_callable(ty, &HashSet::new(), self)
                {
                    links.push((sig.clone(), context));
                } else {
                    // Remove the synthetic component depth and restore
                    // the declared dimensions at the original slot.
                    evidence.push((*child, Value::declared(ty, self).shifted(-level)));
                }
            }
        }
        for (child, value) in evidence {
            constrain(slots, child, value);
        }
        for (l, r) in links {
            self.link_signatures(slots, &l, &r);
        }
    }

    // Pair only matching constructors at the same element depth. Each
    // constructor pair is expanded once, even when many aliases meet.
    fn aggregate_links(&self, slots: &mut [Slot], left: &Value, right: &Value) {
        let mut pending = vec![(left.clone(), right.clone())];
        while let Some((a, b)) = pending.pop() {
            if let Some((x, l)) = self.callable_at(slots, &a)
                && let Some((y, r)) = self.callable_at(slots, &b)
                && x == y
            {
                self.link_signatures(slots, &l, &r);
                continue;
            }
            match (Self::aggregate(slots, &a), Self::aggregate(slots, &b)) {
                (Some(Value::Slot(i, d)), Some(Value::Slot(j, e))) if d == e && i != j => {
                    if !self
                        .component_pairs
                        .borrow_mut()
                        .insert((i.min(j), i.max(j)))
                    {
                        continue;
                    }
                    let form = slots[i].composite.as_ref().expect("aggregate");
                    let target = slots[j].composite.as_ref().expect("aggregate");
                    if form.transform.is_none()
                        && target.transform.is_none()
                        && (form.head == target.head
                            || (form.collection.is_some() && form.collection == target.collection))
                    {
                        #[cfg(test)]
                        COMPONENT_VISITS.set(COMPONENT_VISITS.get() + form.parts.len());
                        let start = pending.len();
                        pending
                            .extend(form.parts.iter().cloned().zip(target.parts.iter().cloned()));
                        for (left, right) in &pending[start..] {
                            if matches!(left, Value::Slot(..)) {
                                link_value(slots, Some(left), right);
                            } else {
                                link_value(slots, Some(right), left);
                            }
                        }
                    }
                }
                (Some(Value::Slot(i, d)), Some(Value::Known(t)))
                | (Some(Value::Known(t)), Some(Value::Slot(i, d)))
                    if d == t.depth as isize =>
                {
                    self.typed_components(slots, i, &t.base);
                }
                _ => {}
            }
        }
    }

    fn condition(&self, slots: &mut [Slot], value: Option<&Value>) {
        if let Some(Value::Slot(..)) = value {
            self.expected(slots, value, &Value::declared(&Type::Bool, self));
        }
    }

    // A function type constrains its components in the same way at
    // arguments, returns, initializers and stores. The relative offset
    // includes surrounding arrays and the synthetic dimension of a join.
    fn expected(&self, slots: &mut [Slot], actual: Option<&Value>, target: &Value) {
        let Some(v @ Value::Slot(id, _)) = actual else {
            return;
        };
        let view = self.fixed_view(target);
        let component = view.as_ref().unwrap_or(target);
        if slots[*id].aggregate.is_some() {
            self.aggregate_links(slots, v, component);
        } else if let Some((at, sig)) = self.callable_at(slots, v)
            && let Some((other, context)) = self.callable_at(slots, component)
            && at == other
        {
            if let Value::Known(t) = component
                && !self
                    .callables
                    .borrow_mut()
                    .get_mut(&Rc::as_ptr(&t.base))
                    .expect("indexed signature")
                    .linked
                    .insert(*id)
            {
                return;
            }
            self.link_signatures(slots, &context, &sig);
        }
        link_value(slots, actual, target);
    }
}

struct ClosureSignature {
    parameters: Vec<(usize, Value)>,
    result: Option<Value>,
}

struct Binding {
    value: Option<Value>,
    target: Option<Rc<str>>,
    closure: Option<Rc<ClosureSignature>>,
}
impl Binding {
    fn value(value: Option<Value>) -> Self {
        Self {
            value,
            target: None,
            closure: None,
        }
    }
}

struct Calls<'a> {
    signatures: Signatures<'a>,
    names: &'a CollectionNames,
}
impl Calls<'_> {
    fn bind(
        &self,
        binding: &LetStmt,
        values: &mut HashMap<ExprId, Value>,
        slots: &mut [Slot],
        generics: &HashSet<&str>,
        declared: Option<Rc<ClosureSignature>>,
        callable: (Option<Rc<str>>, Option<Rc<ClosureSignature>>),
    ) -> Binding {
        let (target, closure) = callable;
        let closure = closure.or_else(|| signature_of(slots, values.get(&binding.init.id())));
        if let (Some(sig), Some(actual)) = (&declared, &closure)
            && signature_of(slots, values.get(&binding.init.id())).is_none()
        {
            self.names.link_signatures(slots, sig, actual);
        }
        let target = target.filter(|_| !binding.mutable);
        let closure = declared.or(closure);
        let value = binding
            .ty
            .as_ref()
            .filter(|t| concrete(t, generics))
            .map(|t| {
                let declared = Value::declared(t, self.names);
                self.names
                    .expected(slots, values.get(&binding.init.id()), &declared);
                declared
            })
            .or_else(|| values.remove(&binding.init.id()).map(|v| v.bound(slots)));
        Binding {
            value,
            target,
            closure,
        }
    }
    fn callable(
        &self,
        init: &Expr,
        scopes: &Scopes<Binding>,
        results: &mut HashMap<ExprId, Rc<ClosureSignature>>,
    ) -> (Option<Rc<str>>, Option<Rc<ClosureSignature>>) {
        match &init.kind {
            ExprKind::Lambda { .. } => (None, results.remove(&init.id())),
            ExprKind::Var { name } => match scopes.get(name) {
                Some(local) => (local.target.clone(), local.closure.clone()),
                None => (
                    Some(Rc::from(name.as_str())),
                    self.signatures.inputs.get(name.as_str()).cloned(),
                ),
            },
            _ => (None, None),
        }
    }

    // The enclosing callable supplies the wrapper head. Its error is
    // only a default: explicit source evidence may require an Into call.
    fn propagation_source(
        &self,
        mut source: Value,
        enclosing: Option<&Value>,
        slots: &mut Vec<Slot>,
    ) -> Value {
        let names = self.names;
        if let Some(Value::Known(ret)) = enclosing
            && ret.depth == 0
            && let Some(owner @ (B::Option | B::Result)) =
                super::builtin_types::resolve(&ret.base.ty).map(|r| r.id)
            && !names.members.contains_key(owner.source_name())
        {
            source = pattern_source(&source, owner, &mut PatternSources::new(), names, slots);
            if owner == B::Result
                && let Some(Value::Slot(id, d)) =
                    projected(source.clone(), "unwrap_err", 0, names, slots)
                && let Some(Value::Known(error)) =
                    resolved_method(Value::Known(ret.clone()), "unwrap_err", 0, names)
            {
                slots[id].error_default = error.shifted(-d);
            }
        }
        source
    }

    fn expression(
        &self,
        expr: &Expr,
        scopes: &Scopes<Binding>,
        values: &mut HashMap<ExprId, Value>,
        enclosing: Option<&Value>,
        slots: &mut Vec<Slot>,
    ) {
        let names = self.names;
        let ty = match &expr.kind {
            ExprKind::Unary { data } => {
                if let Some(v) = values.remove(&data.expr.id()) {
                    // Unary operators preserve the operand type. In particular
                    // ! admits both integers and bool, so only a concrete
                    // operand or result context can ground the shared slot.
                    values.insert(expr.id(), v);
                }
                return;
            }
            ExprKind::Range { data } => {
                for bound in [&data.start, &data.end] {
                    names.expected(
                        slots,
                        values.get(&bound.id()),
                        &Value::declared(&Type::I64, names),
                    );
                }
                super::type_checker::types::range_type()
            }
            ExprKind::Index { array, index } => {
                names.expected(
                    slots,
                    values.get(&index.id()),
                    &Value::declared(&Type::I64, names),
                );
                if let Some(v) = values
                    .remove(&array.id())
                    .and_then(|v| indexed(v, names, slots))
                {
                    values.insert(expr.id(), v.bound(slots));
                }
                return;
            }
            ExprKind::Integer { .. } => {
                values.insert(expr.id(), Value::integer_literal(names));
                return;
            }
            ExprKind::Bool { .. } => Type::Bool,
            ExprKind::Char { .. } => Type::Char,
            ExprKind::Float { .. } => Type::F64,
            ExprKind::String { .. } => Type::String,
            ExprKind::Var { name } => {
                if let Some(v) = match scopes.get(name) {
                    Some(b) => b.value.as_ref(),
                    None if name == "None"
                        && !self.signatures.returns.contains_key(name.as_str())
                        && !names.members.contains_key(name) =>
                    {
                        if let Some(v) = empty_option(names, slots) {
                            values.insert(expr.id(), v);
                        }
                        return;
                    }
                    None if let Some(f) = FreeBuiltin::from_name(name)
                        && f.addressable()
                        && !self.signatures.returns.contains_key(name.as_str()) =>
                    {
                        let mut cache = self.signatures.builtin_values.borrow_mut();
                        let value = cache.entry(f).or_insert_with(|| {
                            let params = f.fixed_parameters().expect("addressable builtin");
                            Value::known(Type::Fn(params.to_vec(), Box::new(f.result())), 0, names)
                        });
                        values.insert(expr.id(), value.clone());
                        return;
                    }
                    None => self.signatures.functions.get(name.as_str()).map(|cell| {
                        cell.get_or_init(|| {
                            function_value(self.signatures.inputs[name.as_str()].clone(), slots)
                        })
                    }),
                } {
                    values.insert(expr.id(), v.clone());
                }
                return;
            }
            ExprKind::TryPropagate { expr: inner } => {
                let Some(source) = values.remove(&inner.id()) else {
                    return;
                };
                let source = self.propagation_source(source, enclosing, slots);
                if let Some(v) = projected(source, "unwrap", 0, names, slots) {
                    values.insert(expr.id(), v);
                }
                return;
            }
            ExprKind::New { data } => {
                if let Some(owner) = names.members.get(&data.class_name) {
                    if data.type_args.is_empty()
                        && !owner.params.is_empty()
                        && let Some(v) = infer_constructor(
                            &data.class_name,
                            "$new",
                            &data.args,
                            owner,
                            values,
                            names,
                            slots,
                        )
                    {
                        values.insert(expr.id(), v);
                        return;
                    }
                    for (key, arg) in names
                        .parameters
                        .get("$new")
                        .into_iter()
                        .flatten()
                        .zip(&data.args)
                    {
                        if let Some(input @ Value::Slot(..)) = values.get(&arg.expr.id())
                            && let Some(t) =
                                owner.result(key, &data.type_args, data.args.len(), names)
                        {
                            names.expected(slots, Some(input), &t);
                        }
                    }
                }
                if data.type_args.is_empty() {
                    Type::Named(data.class_name.clone())
                } else {
                    Type::Generic(data.class_name.clone(), data.type_args.clone())
                }
            }
            ExprKind::StaticField { data } => {
                if data.class == "Option"
                    && data.field == "None"
                    && let Some(v) = empty_option(names, slots)
                {
                    values.insert(expr.id(), v);
                } else if let Some(t) = static_field(names, &data.class, &data.field) {
                    values.insert(expr.id(), t);
                }
                return;
            }
            ExprKind::FieldAccess { object, field, .. } => {
                if let Some(v) = values
                    .remove(&object.id())
                    .and_then(|v| projected(v, &format!(".{field}"), 0, names, slots))
                {
                    values.insert(expr.id(), v);
                }
                return;
            }
            ExprKind::Binary { data } => {
                if let Some(v) = binary_value(data, values, names, slots) {
                    values.insert(expr.id(), v);
                }
                return;
            }
            ExprKind::MethodCall { data } => {
                if let Some(result) = method_constraints(data, values, names, slots) {
                    values.insert(expr.id(), result.bound(slots));
                }
                return;
            }
            ExprKind::StaticCall { data } => {
                if let Some(v) = constructor_result(data, names, slots, values) {
                    values.insert(expr.id(), v);
                }
                return;
            }
            ExprKind::ArrayLiteral { .. } | ExprKind::Ternary { .. } | ExprKind::Match { .. } => {
                let v = join_children(names, expr, slots, values);
                values.insert(expr.id(), v);
                return;
            }
            ExprKind::Call { data } => {
                match scopes.get(&data.callee) {
                    Some(binding) if let Some(target) = &binding.target => {
                        self.collect(target, data, expr.id(), values, slots)
                    }
                    Some(binding) => {
                        let Some(signature) = binding.closure.clone().or_else(|| {
                            let (offset, sig) =
                                names.callable_at(slots, binding.value.as_ref()?)?;
                            (offset == 0).then_some(sig)
                        }) else {
                            return;
                        };
                        apply_parameters(&signature.parameters, data, values, slots, names);
                        if let Some(v) = &signature.result {
                            values.insert(expr.id(), v.clone());
                        }
                    }
                    None => self.collect(&data.callee, data, expr.id(), values, slots),
                }
                return;
            }
            _ => return,
        };
        values.insert(expr.id(), Value::known(ty, 0, names));
    }
    fn collect(
        &self,
        callee: &str,
        data: &CallExpr,
        id: ExprId,
        values: &mut HashMap<ExprId, Value>,
        slots: &mut Vec<Slot>,
    ) {
        #[cfg(test)]
        NAME_BYTES.with(|c| c.set(c.get() + callee.len()));
        if let Some(params) = self.signatures.inputs.get(callee) {
            apply_parameters(&params.parameters, data, values, slots, self.names);
        }
        let inferred = self
            .signatures
            .generic
            .get(callee)
            .filter(|_| data.type_args.is_empty())
            .and_then(|f| inferred_result(f, data, values, self.names, slots));
        let generic = self
            .signatures
            .generic
            .get(callee)
            .filter(|f| f.type_params.len() == data.type_args.len());
        let instantiated = generic.and_then(|f| {
            let args: HashMap<_, _> = f.type_params.iter().zip(&data.type_args).collect();
            let instantiate = |ty: &Type| ty.substitute_names(|n| args.get(n).copied().cloned());
            for (p, a) in f.params.iter().zip(&data.args) {
                if let Some(input @ Value::Slot(..)) = values.get(&a.expr.id()) {
                    let ty = instantiate(&p.ty);
                    if ty != p.ty {
                        self.names
                            .expected(slots, Some(input), &Value::declared(&ty, self.names));
                    }
                }
            }
            self.signatures.returns[callee]
                .is_none()
                .then(|| Value::declared(&instantiate(&f.return_type), self.names))
        });
        let result = match self.signatures.returns.get(callee) {
            Some(None) => instantiated.or(inferred),
            Some(declared) => declared.clone(),
            None if matches!(callee, "Ok" | "Err" | "Some") && data.args.len() == 1 => values
                .remove(&data.args[0].expr.id())
                .and_then(|v| projected(v, &format!("${callee}"), 1, self.names, slots)),
            None => FreeBuiltin::from_name(callee).and_then(|f| {
                if f.interpolates(data.args.len()) {
                    let (spec, arguments) = data.args.split_first()?;
                    let ExprKind::String { value } = &spec.expr.kind else {
                        return None;
                    };
                    let formats = FreeBuiltin::interpolation_parameters(value).ok()?;
                    if formats.len() != arguments.len() || !data.type_args.is_empty() {
                        return None;
                    }
                    for (expected, arg) in formats.into_iter().zip(arguments) {
                        if let Some(ty) = expected
                            && let Some(v @ Value::Slot(..)) = values.get(&arg.expr.id())
                        {
                            self.names
                                .expected(slots, Some(v), &Value::declared(ty, self.names));
                        }
                    }
                } else if let Some(params) = f.fixed_parameters() {
                    if params.len() != data.args.len() || !data.type_args.is_empty() {
                        return None;
                    }
                    for (param, arg) in params.iter().zip(&data.args) {
                        if let Some(actual @ Value::Slot(..)) = values.get(&arg.expr.id()) {
                            self.names.expected(
                                slots,
                                Some(actual),
                                &Value::declared(param, self.names),
                            );
                        }
                    }
                }
                if f != FreeBuiltin::Join {
                    return Some(Value::declared(&f.result(), self.names));
                }
                let mut parts: Vec<_> = data
                    .args
                    .iter()
                    .map(|a| projected(values.remove(&a.expr.id())?, "join", 0, self.names, slots))
                    .collect();
                match parts.len() {
                    0 => None,
                    1 => parts.pop().flatten(),
                    n => Some(composite(&crate::parser::tuples::name(n), parts, slots)),
                }
            }),
        };
        if let Some(v) = result {
            values.insert(id, v);
        }
    }
}

// Inferred generic substitutions are local to the call. Forward a
// variable's existing evidence edge, including unresolved Array dimensions.
fn infer_constructor(
    head: &str,
    key: &str,
    actuals: &[CallArg],
    owner: &Members,
    values: &HashMap<ExprId, Value>,
    names: &CollectionNames,
    slots: &mut Vec<Slot>,
) -> Option<Value> {
    let keys = names.parameters.get(key)?;
    let pairs = keys
        .iter()
        .zip(actuals)
        .filter_map(|(k, a)| Some((&owner.types.get(k)?.1, values.get(&a.expr.id())?.clone())));
    let args = infer_arguments(pairs, |n| owner.params.contains_key(n), names, slots);
    let mut parts = vec![None; owner.params.len()];
    for (name, &pos) in &owner.params {
        parts[pos] = args.get(name.as_str()).cloned();
    }
    Some(composite(head, parts, slots))
}
fn infer_arguments<'a>(
    pairs: impl Iterator<Item = (&'a Type, Value)>,
    is_param: impl Fn(&str) -> bool,
    names: &CollectionNames,
    slots: &mut Vec<Slot>,
) -> HashMap<&'a str, Value> {
    let mut args: HashMap<_, Vec<Option<Value>>> = HashMap::new();
    let mut pending: Vec<_> = pairs.collect();
    pending.reverse();
    while let Some((ty, value)) = pending.pop() {
        if let Some(t) = element(ty, names) {
            if let Some(item) = value.shifted(-1) {
                pending.push((t, item));
            }
        } else if let Type::Named(n) = ty
            && is_param(n)
        {
            args.entry(n.as_str()).or_default().push(Some(value));
        } else if let Type::Generic(n, children) = ty {
            let op = format!("$arg:{n}");
            for (i, child) in children.iter().enumerate().rev() {
                if let Some(item) = projected(value.clone(), &op, i, names, slots) {
                    pending.push((child, item));
                }
            }
        }
    }
    // Each invocation owns its equality classes. Multiple occurrences
    // of T constrain one another even if the first is still ungrounded.
    args.into_iter()
        .filter_map(|(n, mut values)| {
            let v = if values.len() == 1 {
                values.pop()??
            } else {
                joined_value(names, slots, values, false)
            };
            Some((n, v))
        })
        .collect()
}

fn inferred_result(
    f: &FunctionDecl,
    call: &CallExpr,
    values: &HashMap<ExprId, Value>,
    names: &CollectionNames,
    slots: &mut Vec<Slot>,
) -> Option<Value> {
    let params: HashSet<_> = f.type_params.iter().map(String::as_str).collect();
    let pairs = f
        .params
        .iter()
        .zip(&call.args)
        .filter_map(|(p, a)| Some((&p.ty, values.get(&a.expr.id())?.clone())));
    let args = infer_arguments(pairs, |n| params.contains(n), names, slots);
    let mut stack = vec![(&f.return_type, false)];
    let mut outputs = Vec::<Value>::new();
    while let Some((t, done)) = stack.pop() {
        if let Some(item) = element(t, names) {
            if !done {
                stack.push((t, true));
                stack.push((item, false));
                continue;
            }
            let v = outputs.pop()?.shifted(1)?;
            outputs.push(v);
        } else if let Type::Named(n) = t
            && params.contains(n.as_str())
        {
            outputs.push(args.get(n.as_str())?.clone());
        } else if let Type::Generic(n, parts) = t {
            if !done {
                stack.push((t, true));
                stack.extend(parts.iter().rev().map(|p| (p, false)));
                continue;
            }
            let items = outputs.split_off(outputs.len() - parts.len());
            let v = if n == "Option" && items.len() == 1 {
                projected(items.into_iter().next()?, "$Some", 1, names, slots)?
            } else {
                compose(
                    n,
                    collection(n, names),
                    items.into_iter().map(Some).collect(),
                    slots,
                )
            };
            outputs.push(v);
        } else {
            outputs.push(Value::declared(t, names));
        }
    }
    outputs.pop()
}

fn indexed(v: Value, names: &CollectionNames, slots: &mut Vec<Slot>) -> Option<Value> {
    if matches!(&v,Value::Known(t) if t.depth==0)
        || matches!(&v,Value::Slot(id,d) if *d < -(slots[*id].nested as isize))
    {
        projected(v, "$element", 0, names, slots)
    } else {
        v.shifted(-1)
    }
}

// Arithmetic, shifts and bitwise operators preserve the common operand
// type. Keep the operand edge so later evidence can also type either side.
fn binary_value(
    data: &BinaryExpr,
    values: &mut HashMap<ExprId, Value>,
    names: &CollectionNames,
    slots: &mut [Slot],
) -> Option<Value> {
    let left = values.remove(&data.lhs.id());
    let right = values.remove(&data.rhs.id());
    if matches!(data.op, BinOp::And | BinOp::Or) {
        let boolean = Value::declared(&Type::Bool, names);
        names.expected(slots, left.as_ref(), &boolean);
        names.expected(slots, right.as_ref(), &boolean);
        return Some(boolean);
    }
    if let (Some(l), Some(r)) = (&left, &right) {
        names.expected(slots, Some(l), r);
        if matches!(l, Value::Known(_)) {
            names.expected(slots, Some(r), l);
        }
    }
    if matches!(
        data.op,
        BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
    ) {
        Some(Value::declared(&Type::Bool, names))
    } else if matches!(&left,Some(Value::Known(s)) if s.literal) {
        right.or(left)
    } else {
        left.or(right)
    }
}

// A callback output may be the very slot needed to ground the ADT.
// Reverse edges therefore depend on the receiver and the expected type,
// independently of the forward transform. Never infer from a user method
// that happens to have the same name.
fn callback_context(
    slots: &mut Vec<Slot>,
    receiver: Value,
    op: AdtMethod,
    output: &Value,
    mut context: Value,
) {
    if !matches!(output, Value::Slot(..)) {
        return;
    }
    if matches!(receiver, Value::Slot(..)) {
        let id = slots.len();
        context = composite("$context", vec![Some(receiver), Some(context)], slots);
        slots[id].composite.as_mut().expect("context").transform = Some(Transform::Context(op));
    }
    link_value(slots, Some(output), &context);
}

fn select_operands(
    data: &SelectExpr,
    values: &HashMap<ExprId, Value>,
    names: &CollectionNames,
    slots: &mut Vec<Slot>,
) {
    for case in &data.cases {
        match &case.kind {
            SelectCaseKind::Send { channel, value } => {
                if let Some(ch) = values.get(&channel.id())
                    && let Some(ty) = projected(ch.clone(), "$arg:Channel", 0, names, slots)
                {
                    names.expected(slots, values.get(&value.id()), &ty);
                }
            }
            SelectCaseKind::Timeout { millis } => names.expected(
                slots,
                values.get(&millis.id()),
                &Value::declared(&Type::I64, names),
            ),
            _ => {}
        }
    }
}

fn method_constraints(
    data: &MethodCallExpr,
    values: &mut HashMap<ExprId, Value>,
    names: &CollectionNames,
    slots: &mut Vec<Slot>,
) -> Option<Value> {
    let receiver = values.remove(&data.object.id())?;
    let method = data.method.as_str();
    // Array sort_by consumes two elements of the same receiver. Keep
    // unresolved receiver projections in the ordinary constraint graph.
    if let ("sort_by", [arg]) = (method, data.args.as_slice())
        && let Some((0, sig)) = values
            .get(&arg.expr.id())
            .and_then(|v| names.callable_at(slots, v))
        && let Some(element) = projected(receiver.clone(), "$comparator", 0, names, slots)
    {
        for (i, parameter) in &sig.parameters {
            if *i < 2 {
                names.expected(slots, Some(parameter), &element);
                names.expected(slots, Some(&element), parameter);
            }
        }
    }
    if method == "insert"
        && let Some(Value::Slot(origin, 0)) = CollectionNames::aggregate(slots, &receiver)
        && let Some(form) = &slots[origin].composite
        && form.collection == Some(B::Map)
        && let [Value::Slot(key, -1), Value::Slot(value, -1)] = form.parts.as_slice()
    {
        for (id, arg) in [*key, *value].into_iter().zip(&data.args) {
            if let Some(v) = values.remove(&arg.expr.id()) {
                names.install(slots, id, -1, &v);
            }
        }
        return None;
    }
    if let Value::Slot(id, d) = receiver
        && d >= -(slots[id].nested as isize)
    {
        // Only apply reverse Array contracts to a proven Array receiver.
        // In particular a projected Map.remove has a different result.
        if let Some(keys) = names.parameters.get(method) {
            for (key, arg) in keys.iter().zip(&data.args) {
                if let Some(input @ Value::Slot(..)) = values.get(&arg.expr.id())
                    && let Some(ty) = array_input(key, data.args.len())
                {
                    names.expected(slots, Some(input), &Value::declared(&ty, names));
                }
            }
        }
        let parameter = match (method, data.args.as_slice()) {
            ("join", [_]) => {
                let s = Value::declared(&Type::String, names);
                constrain(slots, id, s.clone().shifted(1 - d));
                return Some(s);
            }
            ("freeze", []) => {
                return Some(compose(
                    B::FrozenArray.source_name(),
                    Some(B::FrozenArray),
                    vec![receiver.shifted(-1)],
                    slots,
                ));
            }
            ("pop", []) | ("remove", [_]) => return receiver.shifted(-1),
            ("slice", [_, _]) => return Some(receiver),
            ("concat" | "content_equals", [a]) => Some((a, 0)),
            ("push" | "contains" | "index_of" | "fill", [a]) | ("insert", [_, a]) => Some((a, 1)),
            _ => None,
        };
        if let Some((arg, depth)) = parameter {
            if let Some(v) = values.remove(&arg.expr.id()) {
                names.install(slots, id, d - depth, &v);
            }
            if method == "concat" {
                return Some(receiver);
            }
            return projected(receiver, method, data.args.len(), names, slots);
        }
    }
    if let [arg] = data.args.as_slice()
        && let Some(op) = AdtMethod::from_graph_name(method).filter(|m| m.callback())
        && let Some((0, sig)) = values
            .get(&arg.expr.id())
            .and_then(|v| names.callable_at(slots, v))
        && let Some(out) = &sig.result
        && !matches!(&receiver,Value::Known(s) if super::builtin_types::resolve(&s.base.ty).and_then(|r|op.transform(r.id)).is_none())
    {
        // Wait for both sides before choosing the receiver's ADT head.
        // The callback's parameter also constrains its selected payload.
        if let [(0, parameter)] = sig.parameters.as_slice() {
            let payload = if matches!(op, AdtMethod::MapErr | AdtMethod::OrElse) {
                "unwrap_err"
            } else {
                "unwrap"
            };
            if let Some(input) = projected(receiver.clone(), payload, 0, names, slots) {
                names.expected(slots, Some(&input), parameter);
                names.expected(slots, Some(parameter), &input);
            }
        }
        let owner = match &receiver {
            Value::Slot(i, -1)
                if let Some(Transform::Result(_, head)) = slots[*i]
                    .composite
                    .as_ref()
                    .and_then(|form| form.transform.as_ref()) =>
            {
                head.clone()
            }
            _ => receiver.clone(),
        };
        let id = slots.len();
        let result = composite(
            method,
            vec![Some(receiver.clone()), Some(out.clone())],
            slots,
        );
        slots[id].composite.as_mut().expect("transform").transform =
            Some(Transform::Result(op, owner.clone()));
        // Whole-wrapper contexts and extracted payloads use the same
        // cached projections. Build them in source order so long chains
        // need only a single predecessor lookup per role.
        if matches!(out, Value::Slot(..)) || matches!(receiver, Value::Slot(..)) {
            for role in ["unwrap", "unwrap_err"] {
                projected(result.clone(), role, 0, names, slots);
            }
            if transforms(&owner, op).any(|c| c.wrap.is_none()) {
                // A flat callback supplies the entire result type. Its
                // declaration can ground an earlier bypassed payload too.
                callback_context(slots, owner.clone(), op, &result, out.clone());
                callback_context(slots, owner, op, out, result.clone());
            }
        }
        return Some(result);
    }
    let indexed = names.parameters.get(method);
    // A concrete fallback can be the only evidence for a payload.
    let fallback =
        method == "unwrap_or" && data.args.len() == 1 && matches!(receiver, Value::Slot(..));
    for (i, arg) in data.args.iter().enumerate() {
        let Some(input) = values.get(&arg.expr.id()) else {
            continue;
        };
        let reverse = matches!(input, Value::Known(_));
        let key;
        let param = if let Some(param) = indexed.and_then(|keys| keys.get(i)) {
            param
        } else if let Some(spelling) = data.method.kind().fixed_spelling() {
            // Only unresolved arguments need a deferred formal projection.
            key = format!("@{i}:{spelling}");
            &key
        } else {
            continue;
        };
        if reverse && !fallback && array_relation(param, data.args.len()).is_none() {
            continue;
        }
        if let Some(target) = projected(receiver.clone(), param, data.args.len(), names, slots) {
            if reverse {
                names.expected(slots, Some(&target), input);
            } else {
                names.expected(slots, Some(input), &target);
            }
        }
    }
    projected(receiver, method, data.args.len(), names, slots)
}

fn static_field(names: &CollectionNames, class: &str, field: &str) -> Option<Value> {
    let key = format!(".{field}");
    names.owner(class, &key)?.result(&key, &[], 0, names)
}

// Reuse each concrete annotation for both the body binding and calls
// through the closure or a stable alias.
fn declared_callable(
    ty: &Type,
    generics: &HashSet<&str>,
    names: &CollectionNames,
) -> Option<Rc<ClosureSignature>> {
    let (Type::Fn(params, result) | Type::Closure(params, result)) = ty else {
        return None;
    };
    Some(Rc::new(ClosureSignature {
        parameters: params
            .iter()
            .enumerate()
            .filter(|(_, p)| concrete(p, generics))
            .map(|(i, p)| (i, Value::declared(p, names)))
            .collect(),
        result: concrete(result, generics).then(|| Value::declared(result, names)),
    }))
}

fn closure_parameters(
    lambda: &LambdaExpr,
    context: Option<&ClosureSignature>,
    generics: &HashSet<&str>,
    names: &CollectionNames,
    bindings: &mut HashMap<String, Value>,
) -> Vec<(usize, Value)> {
    let mut parameters = Vec::new();
    let mut declared = context.into_iter().flat_map(|s| &s.parameters).peekable();
    for (i, p) in lambda.params.iter().enumerate() {
        let hint = declared.next_if(|(j, _)| *j == i);
        let value = match &p.ty {
            Some(t) => concrete(t, generics).then(|| Value::declared(t, names)),
            None => hint.map(|(_, v)| v.clone()),
        };
        if let Some(value) = value {
            bindings.insert(p.name.clone(), value.clone());
            parameters.push((i, value));
        }
    }
    parameters
}

// A closure owns its exits. Keep its callable result distinct from the
// type of the closure value itself. Block tails are parsed as returns.
fn closure_result(
    names: &CollectionNames,
    lambda: &LambdaExpr,
    (annotation, mut exits): (Option<Value>, Vec<Option<Value>>),
    values: &mut HashMap<ExprId, Value>,
    slots: &mut Vec<Slot>,
) -> Option<Value> {
    if let LambdaBody::Expr(tail) = &lambda.body {
        exits.push(values.remove(&tail.id()));
    }
    if let Some(t) = annotation {
        for value in exits {
            names.expected(slots, value.as_ref(), &t);
        }
        Some(t)
    } else if exits.len() > 1 {
        Some(joined_value(names, slots, exits, false))
    } else {
        exits.pop().flatten()
    }
}

fn body_bindings(
    params: &[Param],
    context: super::field_writes::WriteContext<'_>,
    by_param: &HashMap<crate::diagnostics::Span, usize>,
    generics: &HashSet<&str>,
    names: &CollectionNames,
) -> Scopes<Binding> {
    let mut scopes = Scopes::with_frame(params.iter().map(|p| {
        let value = by_param
            .get(&p.span)
            .map(|&id| Value::Slot(id, 0))
            .or_else(|| concrete(&p.ty, generics).then(|| Value::declared(&p.ty, names)));
        (
            p.name.clone(),
            Binding {
                closure: declared_callable(&p.ty, generics, names),
                ..Binding::value(value)
            },
        )
    }));
    if let super::field_writes::WriteContext::Method(owner)
    | super::field_writes::WriteContext::Constructor(owner) = context
    {
        scopes.insert(
            "self".into(),
            Binding::value(Some(Value::declared(&Type::Named(owner.to_owned()), names))),
        );
    }
    scopes
}

// Bindings become visible at their Bind event, after the expressions
// supplying the selected payload have been visited. Name pointers identify
// the precise lexical token even under nested shadowing.
#[derive(Default)]
struct Lexical {
    projections: HashMap<*const u8, (ExprId, &'static str)>,
    patterns: HashMap<PatternId, ExprId>,
    owners: HashMap<ExprId, B>,
    scrutinees: PatternSources,
    bindings: HashMap<String, Value>,
}
impl Lexical {
    fn collect(
        &mut self,
        event: AstEvent<'_>,
        scopes: &mut Scopes<Binding>,
        values: &mut HashMap<ExprId, Value>,
        names: &CollectionNames,
        slots: &mut Vec<Slot>,
    ) {
        let Self {
            projections,
            patterns,
            owners,
            scrutinees,
            bindings,
        } = self;
        match event {
            AstEvent::Stmt(Stmt::For(stmt)) => {
                if matches!(stmt.iterable.kind, ExprKind::Range { .. }) {
                    bindings.insert(stmt.name.clone(), Value::declared(&Type::I64, names));
                } else {
                    projections.insert(stmt.name.as_ptr(), (stmt.iterable.id(), "$iteration"));
                }
            }
            AstEvent::Bind(name) => {
                let bound = bindings.remove(name).or_else(|| {
                    let (id, method) = projections.remove(&name.as_ptr())?;
                    projected(values.remove(&id)?, method, 0, names, slots)
                });
                scopes.insert(
                    name.to_owned(),
                    Binding::value(bound.map(|v| v.bound(slots))),
                );
            }
            AstEvent::LockBinding(b) => {
                let inner = values.remove(&b.target.id()).and_then(|v| {
                    let head = super::builtin_types::lock_class(b.mode)?.source_name();
                    projected(v, &format!("$arg:{head}"), 0, names, slots)
                });
                scopes.insert(
                    b.name.to_owned(),
                    Binding::value(inner.map(|v| v.bound(slots))),
                );
            }
            AstEvent::ExitStmt(Stmt::IndexAssign(a)) => {
                names.expected(
                    slots,
                    values.get(&a.index.id()),
                    &Value::declared(&Type::I64, names),
                );
                if let Some(t) = values
                    .remove(&a.array.id())
                    .and_then(|v| indexed(v, names, slots))
                {
                    names.expected(slots, values.get(&a.value.id()), &t);
                    if let Some(v) = values.get(&a.value.id()) {
                        names.expected(slots, Some(&t), v);
                    }
                }
            }
            AstEvent::ExitStmt(Stmt::StaticFieldAssign(a)) => {
                if let Some(t) = static_field(names, &a.class, &a.field) {
                    names.expected(slots, values.get(&a.value.id()), &t);
                }
            }
            AstEvent::ExitStmt(Stmt::FieldAssign(a)) => {
                if let Some(t) = values
                    .remove(&a.object.id())
                    .and_then(|v| projected(v, &format!(".{}", a.field), 0, names, slots))
                {
                    names.expected(slots, values.get(&a.value.id()), &t);
                }
            }
            AstEvent::Expr(e) if let ExprKind::Select { data } = &e.kind => {
                for case in &data.cases {
                    match &case.kind {
                        SelectCaseKind::Join {
                            task,
                            binding,
                            cancel_aware,
                        } => {
                            projections.insert(
                                binding.as_ptr(),
                                (
                                    task.id(),
                                    if *cancel_aware { "join_result" } else { "join" },
                                ),
                            );
                        }
                        SelectCaseKind::Recv {
                            channel,
                            binding,
                            closed_aware,
                        } => {
                            projections.insert(
                                binding.as_ptr(),
                                (
                                    channel.id(),
                                    if *closed_aware { "recv_opt" } else { "recv" },
                                ),
                            );
                        }
                        _ => {}
                    }
                }
            }
            AstEvent::Expr(e) if let ExprKind::Match { data } = &e.kind => {
                for arm in &data.arms {
                    patterns.insert(arm.pattern.id(), data.scrutinee.id());
                    if let Pattern::EnumVariant { enum_name, .. }
                    | Pattern::EnumVariantTuple { enum_name, .. } = &arm.pattern
                        && let Some(owner @ (B::Option | B::Result)) = B::from_name(enum_name)
                        && !names.members.contains_key(enum_name)
                    {
                        owners.insert(data.scrutinee.id(), owner);
                    }
                    for guard in &arm.guard {
                        if let Guard::Let(g) = guard {
                            patterns.insert(g.pattern.id(), g.scrutinee.id());
                        }
                    }
                }
            }
            AstEvent::Pattern(p) => {
                if let Some(id) = patterns.remove(&p.id())
                    && let Some(v) = values.get(&id)
                {
                    // A qualified sibling identifies the owner for bare
                    // arms too. Share both Result slots across the match.
                    let source = if let Some(&owner) = owners.get(&id) {
                        pattern_source(v, owner, scrutinees, names, slots)
                    } else {
                        v.clone()
                    };
                    pattern_values(p, scrutinees, source, bindings, names, slots);
                }
            }

            _ => {}
        }
    }
}

fn collect_constraints(
    program: &Program,
    slots: &mut Vec<Slot>,
    by_param: &HashMap<crate::diagnostics::Span, usize>,
    results: &HashMap<BodyId, usize>,
    names: &CollectionNames,
) {
    let calls = Calls {
        signatures: signatures(program, results, by_param, names),
        names,
    };
    // Methods, constructors and initializers are stored in separate lists.
    // Merge their lexical order before collecting direct call witnesses.
    let initializers: HashMap<_, _> = super::field_writes::classes(program)
        .flat_map(|c| &c.fields)
        .filter_map(|f| Some((f.initializer.as_ref()?.id(), &f.ty)))
        .collect();
    let mut bodies = Vec::new();
    for_each_body(program, |b, c, p, g| bodies.push((b, c, p, g)));
    bodies.sort_by_key(|(b, ..)| match b {
        BodyRef::Block(b) => b.span.start,
        BodyRef::Initializer(e) => e.span().start,
    });
    let mut variables = HashMap::new();
    for (body, context, params, generics) in bodies {
        let generics = variables
            .entry(generics.as_ptr())
            .or_insert_with(|| generics.iter().map(String::as_str).collect::<HashSet<_>>());
        let mut scopes = body_bindings(params, context, by_param, generics, names);
        let mut lexical = Lexical::default();
        let mut values: HashMap<ExprId, Value> = HashMap::new();

        let result = match body {
            BodyRef::Block(b) => results
                .get(&b.id)
                .map(|&id| Value::Slot(id, 0))
                .or_else(|| calls.signatures.explicit_returns.get(&b.id).cloned())
                .map(|v| (v, b.stmts.last())),
            _ => None,
        };
        let mut lambda_results = Vec::new();
        let mut callable_results = HashMap::new();
        let mut annotations = HashMap::new();
        let root = match body {
            BodyRef::Block(b) => AstEvent::Block(b),
            BodyRef::Initializer(e) => AstEvent::Expr(e),
        };
        for event in AstWalk::new(root) {
            #[cfg(test)]
            EVENTS.with(|c| c.set(c.get() + 1));
            match event {
                AstEvent::EnterScope => scopes.push(),
                AstEvent::ExitScope => scopes.pop(),
                AstEvent::ExitStmt(
                    Stmt::If(IfStmt { cond, .. }) | Stmt::While(WhileStmt { cond, .. }),
                ) => {
                    names.condition(slots, values.get(&cond.id()));
                }
                AstEvent::Stmt(Stmt::Assign(a)) => {
                    if let Some(sig) = scopes.get(&a.name).and_then(|b| b.closure.clone()) {
                        annotations.insert(a.value.id(), sig);
                    }
                }
                AstEvent::ExitStmt(Stmt::Assign(a)) => {
                    if let Some(sig) = annotations.remove(&a.value.id()) {
                        let (_, closure) = calls.callable(&a.value, &scopes, &mut callable_results);
                        if let Some(actual) =
                            closure.or_else(|| signature_of(slots, values.get(&a.value.id())))
                        {
                            names.link_signatures(slots, &sig, &actual);
                        }
                    }
                    if let Some(target) = scopes.get(&a.name).and_then(|b| b.value.as_ref()) {
                        names.expected(slots, values.get(&a.value.id()), target);
                        if let Some(v) = values.get(&a.value.id()) {
                            names.expected(slots, Some(target), v);
                        }
                    }
                }
                AstEvent::Stmt(Stmt::Let(b)) => {
                    if let Some(t @ (Type::Fn(params, _) | Type::Closure(params, _))) = &b.ty
                        && !matches!(&b.init.kind,ExprKind::Lambda{data} if data.params.len()!=params.len())
                        && let Some(sig) = declared_callable(t, generics, names)
                    {
                        annotations.insert(b.init.id(), sig);
                    }
                }
                AstEvent::Expr(e)
                    if let ExprKind::MethodCall { data } = &e.kind
                        && let [arg] = data.args.as_slice()
                        && let ExprKind::Lambda { data: lambda } = &arg.expr.kind
                        && lambda.params.iter().any(|p| p.ty.is_none())
                        && (matches!(data.method.kind(), super::intrinsics::MethodName::Adt(method) if method.callback())
                            && lambda.params.len() == 1
                            || data.method.as_str() == "sort_by" && lambda.params.len() == 2) =>
                {
                    // Enter the lambda with a slot for each unannotated
                    // operand. Receiver resolution supplies its type later.
                    let parameters = lambda
                        .params
                        .iter()
                        .enumerate()
                        .filter(|(_, p)| p.ty.is_none())
                        .map(|(i, _)| {
                            let id = slots.len();
                            slots.push(Slot::default());
                            (i, Value::Slot(id, -1))
                        })
                        .collect();
                    annotations.insert(
                        arg.expr.id(),
                        Rc::new(ClosureSignature {
                            parameters,
                            result: None,
                        }),
                    );
                }
                AstEvent::Lambda(lambda) => {
                    let context = annotations.get(&lambda.id).map(Rc::as_ref);
                    let annotation = lambda
                        .kind
                        .return_type
                        .as_ref()
                        .map(|ty| Value::declared(ty, names))
                        .or_else(|| context?.result.clone());
                    let parameters = closure_parameters(
                        lambda.kind,
                        context,
                        generics,
                        names,
                        &mut lexical.bindings,
                    );
                    lambda_results.push((parameters, (annotation, Vec::new())));
                }
                AstEvent::ExitStmt(stmt)
                    if lambda_results.is_empty()
                        && result.is_some()
                        && matches!(stmt, Stmt::Return(_) | Stmt::Expr(_)) =>
                {
                    let (target, last) = result.as_ref().expect("inferred function result");
                    let value = match stmt {
                        Stmt::Return(ret) => ret.value.as_ref(),
                        Stmt::Expr(e) if last.is_some_and(|s| std::ptr::eq(s, stmt)) => {
                            Some(&e.expr)
                        }
                        _ => None,
                    };
                    if let Some(e) = value {
                        if let Value::Slot(id, _) = target {
                            constrain(slots, *id, values.remove(&e.id()));
                        } else {
                            names.expected(slots, values.get(&e.id()), target);
                        }
                    }
                }
                AstEvent::ExitStmt(Stmt::Return(ret))
                    if let Some((_, (_, exits))) = lambda_results.last_mut()
                        && let Some(e) = &ret.value =>
                {
                    exits.push(values.remove(&e.id()));
                }
                AstEvent::ExitExpr(e) if let ExprKind::Lambda { data } = &e.kind => {
                    let (parameters, exits) = lambda_results.pop().expect("lambda body");
                    let result = closure_result(names, data, exits, &mut values, slots);
                    let sig = Rc::new(ClosureSignature { parameters, result });
                    if sig.parameters.len() == data.params.len() && sig.result.is_some() {
                        values.insert(e.id(), function_value(sig.clone(), slots));
                    }
                    callable_results.insert(e.id(), sig);
                }
                AstEvent::ExitStmt(Stmt::Let(binding)) => {
                    let callable = calls.callable(&binding.init, &scopes, &mut callable_results);
                    let local = calls.bind(
                        binding,
                        &mut values,
                        slots,
                        generics,
                        annotations.remove(&binding.init.id()),
                        callable,
                    );
                    scopes.insert(binding.name.clone(), local);
                }
                AstEvent::ExitExpr(expr) => {
                    if let ExprKind::Select { data } = &expr.kind {
                        select_operands(data, &values, names, slots);
                    }
                    let enclosing = match lambda_results.last() {
                        Some((_, (annotation, _))) => annotation.as_ref(),
                        None => result.as_ref().map(|(v, _)| v),
                    };
                    calls.expression(expr, &scopes, &mut values, enclosing, slots);
                    if expr.spawn_keyword().is_some()
                        && let Some(value) = values.remove(&expr.id())
                        && let Some(task) = projected(value, "$task", 0, names, slots)
                    {
                        values.insert(expr.id(), task);
                    }
                    if let BodyRef::Initializer(init) = body
                        && init.id() == expr.id()
                        && let Some(ty) = initializers.get(&expr.id())
                    {
                        names.expected(slots, values.get(&expr.id()), &Value::declared(ty, names));
                    }
                }
                event => lexical.collect(event, &mut scopes, &mut values, names, slots),
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    static STRUCTURAL_VISITS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static COMPONENT_VISITS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static SIGNATURE_PARTS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static SHARED_PARTS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static EMITTED_PARTS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static WRAPPER_NODES: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static WRAPPER_MATERIALIZATIONS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static MATERIALIZATIONS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static METHODS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static NAME_BYTES: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    pub(crate) static EVENTS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    pub(crate) static LINKS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
}

#[test]
fn inferred_array_forwarding_scales_and_handles_cycles() {
    use crate::lexer::Lexer;
    use crate::parser::Parser;
    for n in [16, 64, 256] {
        let mut source =
            String::from("import std::collections::Array; fn main(){ forward0([true]); }");
        for i in 0..n {
            source.push_str(&format!(
                "fn forward{i}(a:Array) {{forward{}(a);forward0(a);}}",
                (i + 1) % n
            ));
        }
        EVENTS.set(0);
        LINKS.set(0);
        let (program, errors) = Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{errors:?}");
        for item in &program.items[1..] {
            let Item::Function(f) = item else {
                panic!("expected function")
            };
            assert!(matches!(&f.params[0].ty,Type::Generic(_,args) if args == &[Type::Bool]));
        }
        assert_eq!(LINKS.get(), 4 * n + 2);
        assert!(EVENTS.get() <= 32 * n + 32);
        println!(
            "array_parameters={n} events={} links={}",
            EVENTS.get(),
            LINKS.get()
        );
    }
}

#[test]
fn inferred_array_forwarding_hashes_one_name_per_call() {
    use crate::{lexer::Lexer, parser::Parser};
    for n in [16, 64, 256] {
        let name = "x".repeat(n);
        let params = (0..n)
            .map(|i| format!("a{i}:Array"))
            .collect::<Vec<_>>()
            .join(",");
        let args = vec!["[1]"; n].join(",");
        let src = format!(
            "import std::collections::Array;fn {name}({params}){{}}fn main(){{{name}({args});}}"
        );
        NAME_BYTES.set(0);
        LINKS.set(0);
        let (p, errors) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let Item::Function(f) = &p.items[0] else {
            panic!("function")
        };
        assert!(
            f.params
                .iter()
                .all(|p| matches!(&p.ty, Type::Generic(_,ts) if ts == &[Type::I64]))
        );
        assert_eq!(NAME_BYTES.get(), n);
        assert_eq!(LINKS.get(), 2 * n);
        println!(
            "arity={n} target_name_bytes={} links={}",
            NAME_BYTES.get(),
            LINKS.get()
        );
    }
}

#[test]
fn inferred_array_forwarding_resolves_each_pending_method_once() {
    use crate::{lexer::Lexer, parser::Parser};
    for n in [16, 64, 256] {
        let mut source =
            String::from("import std::collections::Array; fn take(a:Array){} fn relay(xs:Array){");
        source.push_str(&r#"take(xs[0].split(" "));"#.repeat(n));
        source.push_str(r#"}fn main(){relay(["a b"]);}"#);
        METHODS.set(0);
        let (program, errors) = Parser::new(Lexer::new(&source).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let Item::Function(f) = &program.items[0] else {
            panic!("function")
        };
        assert!(matches!(&f.params[0].ty,Type::Generic(_,args) if args == &[Type::String]));
        assert_eq!(METHODS.get(), n);
        println!("pending_methods={n} evaluations={}", METHODS.get());
    }
}

#[test]
fn inferred_array_search_evidence_preserves_result_types() {
    use crate::{lexer::Lexer, parser::Parser};
    let index = B::Option.apply(vec![Type::I64]);
    for (decl, body, ty) in [
        (
            "fn go(ls:Array){lock ls[0] as x{test([x]);}}",
            "go([Mutex::new([1])]);",
            Some(Type::Array(Box::new(Type::I64))),
        ),
        (
            "fn get()->[i64;1]{[1]}",
            "test([get().len()]);",
            Some(Type::I64),
        ),
        (
            "fn conv(x:i64)->String{x.to_string()}",
            "test([[1].index_of(1).map(conv).unwrap()]);",
            Some(Type::String),
        ),
        (
            "",
            "test([[1].index_of(1).map(|x:i64|x.to_string()).unwrap()]);",
            Some(Type::String),
        ),
        (
            "fn next()->Option<i64>{Some(2)}",
            "test([[1].index_of(1).or_else(next).unwrap()]);",
            Some(Type::I64),
        ),
        (
            "fn conv(x:i64)->Option<String>{Some(x.to_string())}fn relay(a:Array){test([a[0].and_then(conv).unwrap()]);}",
            "relay([[1].index_of(0)]);",
            Some(Type::String),
        ),
        (
            "fn conv(x:i64)->String{x.to_string()}fn relay(a:Array){test([a[0].map(conv).unwrap()]);}",
            "relay([[1].index_of(0)]);",
            Some(Type::String),
        ),
        (
            "fn conv(x:i64)->String{x.to_string()}",
            "test([Result<i64,i64>::Err(1).map_err(conv).unwrap_err()]);",
            Some(Type::String),
        ),
        (
            "",
            "test([[1].index_of(1).map(|n|n.to_string()).unwrap()]);",
            Some(Type::String),
        ),
        (
            "fn relay(a:Array){test([a[0].map(|n|n).unwrap()]);}",
            "relay([[1].index_of(1)]);",
            Some(Type::I64),
        ),
        (
            "fn get()->[i64;1]{[1]}",
            "test([get().contains(1)]);",
            Some(Type::Bool),
        ),
        (
            "fn get()->[i64;1]{[1]}",
            "test([get().slice(0,1).len()]);",
            Some(Type::I64),
        ),
        (
            "fn other()->Option<i64>{Some(1)}fn relay(a:Array){test([a[0].or_else(other).unwrap()]);}",
            "relay([[1].index_of(0)]);",
            Some(Type::I64),
        ),
        ("", "let a=[1];test([a.index_of(1)]);", Some(index.clone())),
        (
            "",
            "let a=[1];test([a.index_of(1).unwrap()]);",
            Some(Type::I64),
        ),
        (
            "",
            r#"let a=["s"];let i=a.index_of("s");test([i]);"#,
            Some(index.clone()),
        ),
        (
            "",
            r#"let a=["s"];let i=a.index_of("s").unwrap();test([i]);"#,
            Some(Type::I64),
        ),
        (
            "fn relay(xs:Array){test([xs[0].index_of(1)]);}",
            "relay([[1]]);",
            Some(index.clone()),
        ),
        (
            "fn row()->Array{[1]}",
            "test([row().index_of(1).unwrap()]);",
            Some(Type::I64),
        ),
        (
            "",
            "let a=[1];test([[a.index_of(1)]]);",
            Some(Type::Array(Box::new(index))),
        ),
        ("", "let a=[1];test([a.index_of()]);", None),
        (
            "class C{pub fn index_of(self,n:i64)->String{\"ok\"}}",
            "test([new C().index_of(1)]);",
            Some(Type::String),
        ),
        ("", "", None),
    ] {
        let src = format!(
            "import std::collections::Array;fn test(xs:Array){{println(xs.len());}}{decl}fn main(){{{body}}}"
        );
        let (program, errors) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{src}: {errors:?}");
        let Item::Function(f) = &program.items[0] else {
            panic!("test")
        };
        assert!(f.inferred_array());
        let expected = ty.map_or_else(
            || Type::Named("Array".into()),
            |t| Type::Generic("Array".into(), vec![t]),
        );
        assert_eq!(f.params[0].ty, expected, "{src}");
    }
}

#[test]
fn repeated_map_results_share_materialization() {
    use super::intrinsics::RESULT_MATERIALIZATIONS;
    use crate::{lexer::Lexer, parser::Parser};
    for d in [16, 64, 256] {
        let ty = (0..d).fold(Type::I64, |t, _| Type::Array(Box::new(t)));
        for r in [1, 4, 64, 256] {
            let body = "test([m.get(0)]);".repeat(r);
            let src = format!(
                "import std::collections::Array;import std::collections::Map;fn test(a:Array){{}}fn relay(m:Map<i64,i64>){{{body}}}"
            );
            let (mut p, ds) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
            assert!(ds.is_empty(), "{ds:?}");
            let Item::Function(test) = &mut p.items[0] else {
                panic!()
            };
            test.params[0].ty = Type::Named("Array".into());
            let Item::Function(relay) = &mut p.items[1] else {
                panic!()
            };
            relay.params[0].ty = B::Map.apply(vec![Type::I64, ty.clone()]);
            RESULT_MATERIALIZATIONS.set(0);
            MATERIALIZATIONS.set(0);
            infer(&mut p);
            let Item::Function(test) = &p.items[0] else {
                panic!()
            };
            assert_eq!(
                test.params[0].ty,
                B::Array.apply(vec![B::Option.apply(vec![ty.clone()])])
            );
            println!(
                "map_depth={d} requests={r} resolved={} materialized={}",
                MATERIALIZATIONS.get(),
                RESULT_MATERIALIZATIONS.get()
            );
            assert_eq!(MATERIALIZATIONS.get(), 1);
            assert_eq!(RESULT_MATERIALIZATIONS.get(), 2);
        }
    }
}

#[test]
fn inferred_array_method_contracts_match_explicit_formals() {
    use crate::{lexer::Lexer, parser::Parser};
    for (source, expression, result) in [
        ("[1]", "m.remove(0)", "i64"),
        ("[1]", "m.pop()", "i64"),
        ("[1]", "m.freeze()", "FrozenArray<i64>"),
        ("[1]", "Some(m[0])", "Option<i64>"),
        ("Map<i64,String>::new()", "m.remove(0)", "Option<String>"),
        (
            "Map<i64,String>::new()",
            "m.freeze()",
            "FrozenMap<i64,String>",
        ),
    ] {
        for deferred in [false, true] {
            let call = if deferred {
                format!(
                    "fn relay(xs:Array){{let m=xs[0];take([{expression}]);}}fn main(){{relay([{source}]);}}"
                )
            } else {
                format!("fn main(){{let m={source};take([{expression}]);}}")
            };
            let src = format!(
                "import std::collections::Array;import std::collections::Map;fn take(a:Array){{}}fn control(a:Array<{result}>){{}}{call}"
            );
            let (program, ds) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
            assert!(ds.is_empty(), "{src}: {ds:?}");
            let [Item::Function(f), Item::Function(control), ..] = &program.items[..] else {
                panic!()
            };
            assert_eq!(f.params[0].ty, control.params[0].ty, "{src}");
        }
    }
}

#[test]
fn inferred_member_and_pattern_signatures_match_explicit_controls() {
    use crate::{lexer::Lexer, parser::Parser};
    for (element, src) in [
        ("Option<i64>", "fn main(){test([Option::Some(1)]);}"),
        (
            "i64",
            "class Maker{pub static fn make()->Array<i64>{[1]}}fn main(){test(Maker::make());}",
        ),
        (
            "i64",
            "class Maker{pub v:Array<i64>;}fn relay(m:Maker){test(m.v);}",
        ),
        (
            "i64",
            "class Maker<T>{pub v:T;}fn relay(m:Maker<Array<i64>>){test(m.v);}",
        ),
        (
            "Maker<i64>",
            "class Maker<T>{pub v:T;}fn main(){test([new Maker<i64>(1)]);}",
        ),
        (
            "i64",
            "fn relay(m:Option<Array<i64>>){match m{Some(v)=>{test(v);},None=>{}};}",
        ),
    ] {
        let src = format!(
            "import std::collections::Array;fn test(a:Array){{}}fn control(a:Array<{element}>){{}}{src}"
        );
        let (p, ds) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
        assert!(ds.is_empty(), "{src}: {ds:?}");
        let [Item::Function(test), Item::Function(control), ..] = &p.items[..] else {
            panic!()
        };
        assert_eq!(test.params[0].ty, control.params[0].ty, "{src}");
    }
}

#[test]
fn shared_wrapper_evidence_is_linear() {
    use crate::{lexer::Lexer, parser::Parser};
    for n in [16, 64, 256] {
        let mut code =
            "import std::collections::Array;fn test(x:Array){}fn run(){let v0=1;".to_owned();
        for i in 0..n {
            code.push_str(&format!("let v{}=Some(v{i});", i + 1));
        }
        code.push_str(&format!("test([v{n}]);}}"));
        WRAPPER_NODES.set(0);
        WRAPPER_MATERIALIZATIONS.set(0);
        let (program, ds) = Parser::new(Lexer::new(&code).tokenize().unwrap()).parse();
        assert!(ds.is_empty(), "{ds:?}");
        let Item::Function(test) = &program.items[0] else {
            panic!()
        };
        let Type::Generic(_, args) = &test.params[0].ty else {
            panic!()
        };
        let mut t = &args[0];
        for _ in 0..n {
            t = super::builtin_types::unary_arg(t, B::Option).unwrap();
        }
        assert_eq!(t, &Type::I64);
        println!(
            "wrappers={n} allocated={} emitted={}",
            WRAPPER_NODES.get(),
            WRAPPER_MATERIALIZATIONS.get()
        );
        assert_eq!(WRAPPER_NODES.get(), n);
        assert_eq!(WRAPPER_MATERIALIZATIONS.get(), n);
    }
}

#[test]
fn inferred_array_pending_generic_and_tuple_children() {
    use crate::{lexer::Lexer, parser::Parser};
    for (element, body) in [
        (
            "i64",
            "fn make()->Array<i64>{[1]}fn main(){let mut f=make;test(f());}",
        ),
        ("i64", "fn main(){let mut f=||[1];test(f());}"),
        ("Option<i64>", "fn main(){test([Option<i64>::None()]);}"),
        ("fn(i64)->i64", "fn f(x:i64)->i64{x}fn main(){test([f]);}"),
        ("fn(i64)->i64", "fn main(){test([|i:i64|i]);}"),
        ("i32", "fn main(){let i:i32=2;test([1+2+i]);}"),
        ("i64", "fn main(){let (i,j)=([1],true);test(i);}"),
        ("bool", "fn main(){let (i,j)=(true,[1]);test([i]);}"),
        ("i64", "fn main(){let (i,j)=(true,[1]);test(j);}"),
        (
            "i64",
            "fn opt<T>(x:T)->Option<T>{Some(x)}fn main(){test([opt([1]).unwrap()[0]]);}",
        ),
        (
            "i64",
            "fn opt<T>(x:T)->Option<T>{Some(x)}fn relay(xs:Array){test([opt(xs[0]).unwrap()]);}fn main(){relay([1]);}",
        ),
        (
            "i64",
            "fn get<T>(x:Option<T>)->T{x.unwrap()}fn main(){test([get(Some([1]))[0]]);}",
        ),
        (
            "i64",
            "class Box<T>{pub x:T;}fn main(){let x=new Box(1);test([x.x]);}",
        ),
        (
            "i64",
            "class Box<T>{pub x:T;pub fn get(self)->T{self.x}}fn main(){let x=new Box(1);test([x.get()]);}",
        ),
        (
            "i64",
            "enum E<T>{X(T)}fn main(){let m=E::X(1);match m{E::X(i)=>{test([i]);}};}",
        ),
        (
            "i64",
            "class Pair<T,U>{pub x:T;pub y:U;}fn main(){let p=new Pair([1],true);test(p.x);}",
        ),
        (
            "bool",
            "class Pair<T,U>{pub x:T;pub y:U;}fn main(){let p=new Pair([1],true);test([p.y]);}",
        ),
        (
            "i64",
            "fn choose<T>(x:T,y:T)->T{y}fn main(){test(choose([],[1]));}",
        ),
        (
            "bool",
            "fn choose<T>(x:T,y:T)->T{x}fn main(){test(choose([true],[]));}",
        ),
    ] {
        let src = format!(
            "import std::collections::Array;fn test(a:Array){{}}fn control(a:Array<{element}>){{}}{body}"
        );
        let (program, errors) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{src}: {errors:?}");
        let [Item::Function(test), Item::Function(control), ..] = &program.items[..] else {
            panic!()
        };
        assert_eq!(test.params[0].ty, control.params[0].ty, "{src}");
    }
}

#[test]
fn inferred_array_reverse_component_visits() {
    use crate::{lexer::Lexer, parser::Parser};
    for depth in [1, 4, 16, 32] {
        for uses in [1, 4, 16] {
            let mut ty = String::from("Array<i64>");
            let mut bindings = String::from("let x0=id();");
            for i in 0..depth {
                ty = format!("({ty},bool)");
                bindings.push_str(&format!("let x{}=(x{i},true);", i + 1));
            }
            let calls = format!("take(x{depth});").repeat(uses);
            let src = format!(
                "import std::collections::Array;fn id()->Array{{[]}}fn take(x:{ty}){{}}fn main(){{{bindings}{calls}}}"
            );
            COMPONENT_VISITS.set(0);
            let (program, errors) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
            assert!(errors.is_empty(), "{errors:?}");
            let Item::Function(id) = &program.items[0] else {
                panic!()
            };
            assert!(matches!(&id.return_type,Type::Generic(_,args) if args==&[Type::I64]));
            let visits = COMPONENT_VISITS.get();
            println!("reverse components {depth} {uses} {visits}");
            assert_eq!(visits, 2 * depth);
        }
    }
}

#[test]
fn inferred_array_composite_evidence_scaling() {
    use crate::{lexer::Lexer, parser::Parser};
    for size in [1, 4, 16, 64] {
        for wide in [false, true] {
            let mut code="import std::collections::Array;class Box<T>{pub x:T;}fn test(x:Array){}fn main(){let v0=[1];".to_owned();
            if wide {
                code.push_str(&format!("test([({},true)]);", vec!["v0"; size].join(",")));
            } else {
                for i in 0..size {
                    code.push_str(&format!("let v{}=new Box(v{i});", i + 1));
                }
                code.push_str(&format!("test([v{size}]);"));
            }
            code.push('}');
            SHARED_PARTS.set(0);
            EMITTED_PARTS.set(0);
            let (_, errors) = Parser::new(Lexer::new(&code).tokenize().unwrap()).parse();
            assert!(errors.is_empty(), "{errors:?}");
            let (parts, emitted) = (SHARED_PARTS.get(), EMITTED_PARTS.get());
            println!("composite wide={wide} n={size} retained={parts} emitted={emitted}");
            assert_eq!(parts, size + usize::from(wide));
            assert_eq!(emitted, parts);
        }
    }
}

#[test]
fn inferred_array_expression_and_context_contracts() {
    use crate::{lexer::Lexer, parser::Parser};
    for (element, body) in [
        (
            "i32",
            "fn main(){let x:i32=1;test([x&x,x|x,x^x,x<<x,x>>x,!x]);}",
        ),
        ("i64", "fn main(){let x:[i64;2]=[1,2];test([x[0]]);}"),
        (
            "i32",
            "fn relay(x:Array){test([x[0][0]]);}fn main(){let x:[i32;2]=[1,2];relay([x]);}",
        ),
        ("Range<i64>", "fn main(){test([0..3]);}"),
        (
            "i64",
            "fn main(){let l=Mutex::new(1);lock l as x{test([x]);}}",
        ),
        (
            "i64",
            "fn main(){let l=RwLock::new(1);lock read l as x{test([x]);}}",
        ),
        (
            "i32",
            "fn go(l:RwLock<i32>){lock write l as mut x{test([x]);}}",
        ),
        (
            "bool",
            "fn main(){let l=Mutex::new(1);let q=RwLock::new(true);lock l as q,read q as x{test([x]);}}",
        ),
        (
            "i64",
            "fn main(){let x=1;let l=Mutex::new(true);lock l as x{println(x);}test([x]);}",
        ),
        (
            "bool",
            "fn go(ls:Array){lock read ls[0] as x{test([x]);}}fn main(){go([RwLock::new(true)]);}",
        ),
        ("i64", "fn main(){test([Ok(1).unwrap()]);}"),
        ("String", "fn main(){test([Err(\"e\").unwrap_err()]);}"),
        (
            "i64",
            "fn cp()->i64{1}fn main(){let x=join(spawn cp());test([x]);}",
        ),
        (
            "bool",
            "fn cp()->i64{1}fn flag()->bool{true}fn main(){let (x,y)=join(spawn cp(),spawn flag());test([y]);}",
        ),
        (
            "String",
            "open class B{pub fn get(self)->String{\"hi\"}}class C<T> extends B{}fn main(){let b=new C<i64>();test([b.get()]);}",
        ),
        (
            "String",
            "open class B{pub x:String;pub init(self){self.x=\"hi\";}}class C<T> extends B{pub init(self){super.init();}}fn main(){let b=new C<i64>();test([b.x]);}",
        ),
    ] {
        let src = format!(
            "import std::collections::Array;fn test(a:Array){{}}fn control(a:Array<{element}>){{}}{body}"
        );
        let (program, errors) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{src} {errors:?}");
        let [Item::Function(test), Item::Function(control), ..] = &program.items[..] else {
            panic!()
        };
        assert_eq!(test.params[0].ty, control.params[0].ty, "{src}");
    }
    for (element, body) in [
        ("i64", "let x=[1];println(x.slice(make()[0],1));"),
        ("i64", "let x=[1];x[make()[0]]=2;"),
        ("i64", "let l=Mutex::new([1]);lock l as mut x{x=make();}"),
        (
            "i64",
            "let l=RwLock::new([1]);lock write l as mut x{x=make();}",
        ),
        ("i64", "let l=Mutex<Array<i64>>::new(make());"),
        ("i64", "let x=[1];x.swap(0,make()[0]);"),
        ("i64", "let x:[i64;1]=[1];println(x[make()[0]]);"),
        ("i64", "let x=Array<i64>::with_len(make()[0],1);"),
        (
            "String",
            "let x=Map<String,i64>::new();println(x.get(make()[0]));",
        ),
        ("i64", "for i in 0..make()[0]{println(i);}"),
        ("bool", "println(make()[0]?1:0);"),
        ("bool", "let x:bool=!make()[0];println(x);"),
        (
            "bool",
            "match 1{1 if !make()[0]=>println(1),_=>println(2)};",
        ),
        ("i64", "let x:i64=!make()[0];println(x);"),
        ("bool", "let z=match make()[0]{true=>1,false=>0};"),
        ("i32", "let x:i32=1;println(x & make()[0]);"),
        ("i32", "let x:i32=!make()[0];"),
    ] {
        let src = format!(
            "import std::collections::Array;import std::collections::Map;fn make()->Array{{[]}}fn control()->Array<{element}>{{[]}}fn main(){{{body}}}"
        );
        let (program, errors) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{src} {errors:?}");
        let [Item::Function(make), Item::Function(control), ..] = &program.items[..] else {
            panic!()
        };
        assert_eq!(make.return_type, control.return_type, "{src}");
    }
}

#[test]
fn inferred_array_callable_aliases_share_signature() {
    use crate::{lexer::Lexer, parser::Parser};
    for arity in [1, 8, 64] {
        for aliases in [1, 8, 64, 256] {
            let params = (0..arity)
                .map(|i| format!("p{i}:Array"))
                .collect::<Vec<_>>()
                .join(",");
            let mut src = format!(
                "import std::collections::Array;fn target({params}){{}}fn main(){{let mut alias0=target;"
            );
            for i in 1..aliases {
                src.push_str(&format!("let mut alias{i}=alias{};", i - 1));
            }
            src.push_str(&format!(
                "alias{}({});}}",
                aliases - 1,
                vec!["[1]"; arity].join(",")
            ));
            SIGNATURE_PARTS.set(0);
            LINKS.set(0);
            let (program, errors) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
            assert!(errors.is_empty(), "{errors:?}");
            let Item::Function(target) = &program.items[0] else {
                panic!()
            };
            assert!(
                target
                    .params
                    .iter()
                    .all(|p| matches!(&p.ty,Type::Generic(_,args) if args==&[Type::I64]))
            );
            let parts = SIGNATURE_PARTS.get();
            let links = LINKS.get();
            assert_eq!(parts, arity + 1);
            assert_eq!(links, 2 * arity);
            println!("callable signature {arity} {aliases} {parts} {links}");
        }
    }
}

#[test]
fn inferred_array_callable_components_share_repeated_constraints() {
    use crate::{lexer::Lexer, parser::Parser};
    for (arity, depth) in [(1, 1), (8, 1), (1, 8), (16, 16)] {
        for uses in [1, 8, 64] {
            let args = (0..arity)
                .map(|i| format!("x{i}:Array"))
                .collect::<Vec<_>>()
                .join(",");
            let typed = args.replace("Array", "Array<i64>");
            let mut src = format!(
                "import std::collections::Array;fn test({args}){{}}fn other({typed}){{}}fn main(){{let fs=[test];let f0=test;let g0=other;"
            );
            for i in 1..=depth {
                let prev = i - 1;
                src.push_str(&format!(
                    "let f{i}=Option::Some(f{prev});let g{i}=Option::Some(g{prev});"
                ));
            }
            src.push_str(&format!("let ps=[f{depth}];"));
            src.push_str(&format!("fs.push(other);ps.push(g{depth});").repeat(uses));
            src.push('}');
            COMPONENT_VISITS.set(0);
            SIGNATURE_PARTS.set(0);
            let (program, errors) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
            assert!(errors.is_empty(), "{errors:?}");
            let Item::Function(test) = &program.items[0] else {
                panic!()
            };
            assert!(
                test.params
                    .iter()
                    .all(|p| matches!(&p.ty,Type::Generic(_,args) if args==&[Type::I64]))
            );
            let visits = COMPONENT_VISITS.get();
            let parts = SIGNATURE_PARTS.get();
            println!("component graph {arity} {depth} {uses} {visits} {parts}");
            assert_eq!(visits, arity + 1 + depth);
            assert_eq!(parts, 2 * (arity + 1));
        }
    }
}

#[test]
fn inferred_array_fixed_and_frozen_projections_reuse_signature_parts() {
    use crate::{lexer::Lexer, parser::Parser};
    for arity in [1, 8, 32] {
        let params = (0..arity)
            .map(|i| format!("x{i}:Array"))
            .collect::<Vec<_>>()
            .join(",");
        let args = vec!["Array<i64>"; arity].join(",");
        for uses in [1, 8, 64] {
            let mut src = format!(
                "import std::collections::Array;import std::collections::Map;fn test({params}){{}}fn take(fs:[fn({args});1]){{}}fn main(){{let fs=[test];let gs=fs.freeze();let m=Map::new();m.insert(0,test);let fm=m.freeze();"
            );
            src.push_str(&"take([gs[0]]);take([fm.get(0).unwrap()]);".repeat(uses));
            src.push('}');
            COMPONENT_VISITS.set(0);
            SIGNATURE_PARTS.set(0);
            let (program, errors) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
            assert!(errors.is_empty(), "{errors:?}");
            let Item::Function(test) = &program.items[0] else {
                panic!()
            };
            assert!(
                test.params
                    .iter()
                    .all(|p| matches!(&p.ty,Type::Generic(_,args) if args==&[Type::I64]))
            );
            let visits = COMPONENT_VISITS.get();
            let parts = SIGNATURE_PARTS.get();
            println!("fixed frozen {arity} {uses} {visits} {parts}");
            assert_eq!(visits, arity + 1);
            assert_eq!(parts, arity + 1);
        }
    }
}

#[test]
fn inferred_array_map_projections_retain_shared_components() {
    use crate::{lexer::Lexer, parser::Parser};
    for depth in [1, 8, 32] {
        for uses in [1, 8, 32] {
            let mut src = "import std::collections::Array;import std::collections::Map;fn test(xs:Array){}fn main(){let m0=test;".to_owned();
            for i in 1..=depth {
                src.push_str(&format!("let m{i}=Map::new();m{i}.insert(1,m{});", i - 1));
            }
            src.push_str(&format!(
                "let m=[m{depth}][0]{};",
                ".get(1).unwrap()".repeat(depth - 1)
            ));
            src.push_str(&"let f=m.get(1).unwrap();f([1]);".repeat(uses));
            src.push('}');
            SHARED_PARTS.set(0);
            EMITTED_PARTS.set(0);
            SIGNATURE_PARTS.set(0);
            let (program, errors) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
            assert!(errors.is_empty(), "{errors:?}");
            let Item::Function(test) = &program.items[0] else {
                panic!()
            };
            assert!(matches!(&test.params[0].ty,Type::Generic(_,args) if args==&[Type::I64]));
            let (retained, emitted, signature) = (
                SHARED_PARTS.get(),
                EMITTED_PARTS.get(),
                SIGNATURE_PARTS.get(),
            );
            println!("map projections {depth} {uses} {retained} {emitted} {signature}");
            assert_eq!(signature, 2);
            assert_eq!(emitted, 0);
            assert_eq!(retained, 2 + 2 * depth + (depth - 1) + uses);
        }
    }
}

#[test]
fn inferred_array_structural_components_scale_with_depth_and_inputs() {
    use crate::{lexer::Lexer, parser::Parser};
    for depth in [1, 4, 16, 32] {
        for count in [1, 4, 16] {
            let wrap = |v: &str| format!("{}{v}{}", "Some(".repeat(depth), ")".repeat(depth));
            let mut code = String::from(
                "import std::collections::Array;fn test(xs:Array){}fn main(){let x:i32=1;",
            );
            let first = wrap("Ok(1)");
            let second = wrap("Err(true)");
            let last = wrap("Ok(x)");
            code.push_str(&format!("test([{first},{second}]);").repeat(count));
            code.push_str(&format!("test([{last}]);}}"));
            STRUCTURAL_VISITS.set(0);
            let (program, errors) = Parser::new(Lexer::new(&code).tokenize().unwrap()).parse();
            assert!(errors.is_empty(), "{errors:?}");
            let Item::Function(test) = &program.items[0] else {
                panic!()
            };
            let Type::Generic(_, args) = &test.params[0].ty else {
                panic!()
            };
            let mut t = &args[0];
            for _ in 0..depth {
                t = super::builtin_types::unary_arg(t, B::Option).unwrap();
            }
            assert_eq!(*t, B::Result.apply(vec![Type::I32, Type::Bool]));
            let visits = STRUCTURAL_VISITS.get();
            println!("structural witnesses {depth} {count} {visits}");
            assert!((depth..=8 * (depth + 1) * (count + 1)).contains(&visits));
        }
    }
}

// `Members::bases` records each base by name only, so an inherited member of
// a generic owner has no known substitution: it must not be instantiated with
// the derived receiver's arguments and gives no inference.
#[test]
fn inherited_member_of_generic_owner_is_not_inferred() {
    use crate::{lexer::Lexer, parser::Parser};
    for body in [
        "open class B<T>{pub v:T;pub fn get(self)->T{self.v}}class C<U> extends B{}fn main(){let b=new C<i64>();test([b.get()]);}",
        "open class B<T>{pub v:T;}class C<U,V> extends B{}fn main(){let b=new C<i64,String>();test([b.v]);}",
        "interface I<T>{fn get(self)->T;}interface J<U> extends I{}fn go(j:J<i64>){test([j.get()]);}",
    ] {
        let src = format!("import std::collections::Array;fn test(a:Array){{}}{body}");
        let (program, errors) = Parser::new(Lexer::new(&src).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{src} {errors:?}");
        let Item::Function(test) = &program.items[0] else {
            panic!()
        };
        assert!(
            matches!(&test.params[0].ty, Type::Named(n) if n == "Array"),
            "{src}: {:?}",
            test.params[0].ty
        );
    }
}

#[test]
fn collection_prelude_inference_visibility() {
    use crate::{lexer::Lexer, parser::Parser};
    for (prefix, visible) in [
        ("", true),
        ("import std::collections::Array;", true),
        ("class Array {}", false),
        ("enum Array { Empty }", false),
        ("interface Array {}", false),
        ("import user::Array;", false),
        ("import user::Other as Array;", false),
    ] {
        let (program, errors) = Parser::new(Lexer::new(prefix).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let names = collection_names(&program);
        assert_eq!(
            collection("Array", &names),
            visible.then_some(B::Array),
            "{prefix}"
        );
        assert_eq!(collection("FrozenArray", &names), Some(B::FrozenArray));
        assert_eq!(collection("FrozenMap", &names), Some(B::FrozenMap));
    }
    let (program, errors) = Parser::new(
        Lexer::new("import std::collections::Array as Items;")
            .tokenize()
            .unwrap(),
    )
    .parse();
    assert!(errors.is_empty());
    let names = collection_names(&program);
    assert_eq!(collection("Items", &names), Some(B::Array));
    assert_eq!(collection("Array", &names), Some(B::Array));
}
