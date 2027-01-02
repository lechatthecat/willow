//! Stack-independent ownership and wire representation for source and resolved types.
use super::Type;
use std::hash::{Hash, Hasher};

#[cfg(test)]
thread_local! { static EFFECT_ERASURE_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

impl<N> Type<N> {
    pub fn effect_bound(&self) -> Option<&std::sync::Arc<super::EffectClause>> {
        match self {
            Self::Fn(_, _, bound) | Self::Closure(_, _, bound) => bound.as_ref(),
            _ => None,
        }
    }
    pub fn without_effects(&self) -> Self
    where
        N: Clone,
    {
        self.map_tree(Clone::clone, false, true, None, Type::Generic, |_| None)
    }

    pub(crate) fn map_effect_clauses(
        &self,
        mut map: impl FnMut(&std::sync::Arc<super::EffectClause>) -> std::sync::Arc<super::EffectClause>,
    ) -> Self
    where
        N: Clone,
    {
        let mut result = self.clone();
        let mut work = vec![&mut result];
        while let Some(ty) = work.pop() {
            match ty {
                Self::Fn(args, ret, bound) | Self::Closure(args, ret, bound) => {
                    if let Some(clause) = bound {
                        *clause = map(clause);
                    }
                    work.push(ret);
                    work.extend(args);
                }
                Self::Array(t) | Self::FixedArray(t, _) | Self::Reference(t, _) => work.push(t),
                Self::Generic(_, args) => work.extend(args),
                _ => {}
            }
        }
        result
    }

    pub(crate) fn map_executable_names<M>(&self, map: impl FnMut(&N) -> M) -> Type<M> {
        self.map_tree(map, false, true, None, Type::Generic, |_| None)
    }

    /// Project names and interaction rows together without rebuilding twice.
    pub(crate) fn executable_type_with(
        &self,
        map: impl FnMut(&N) -> N,
        replacement: impl FnMut(&N) -> Option<Self>,
    ) -> Self {
        self.map_tree(map, false, true, None, Type::Generic, replacement)
    }

    /// Encode a declaration's passing mode in a callable parameter slot.
    pub(crate) fn with_parameter_mode(self, mode: &super::ParamMode) -> Self {
        match mode {
            super::ParamMode::Reference { mutable, .. } => {
                Self::Reference(Box::new(self), *mutable)
            }
            super::ParamMode::Value => self,
        }
    }

    pub fn parameter_value_type(&self) -> &Self {
        if let Self::Reference(ty, _) = self {
            ty
        } else {
            self
        }
    }
    pub fn parameter_mode(&self) -> super::ParamMode {
        match self {
            Self::Reference(_, mutable) => super::ParamMode::Reference {
                mutable: *mutable,
                ampersand_span: crate::diagnostics::Span::dummy(),
                mut_span: None,
            },
            _ => super::ParamMode::Value,
        }
    }

    /// Erase only the checked length constraint at the runtime representation boundary.
    pub(crate) fn array_storage_type(&self) -> Self
    where
        N: Clone,
    {
        self.array_storage_type_with(|_| None)
    }
    /// Substitute named leaves while copying a checked fact into its storage shape.
    /// The replacement is already a receiver type and keeps its own representation.
    pub(crate) fn array_storage_type_with(
        &self,
        replacement: impl FnMut(&N) -> Option<Self>,
    ) -> Self
    where
        N: Clone,
    {
        self.map_tree(Clone::clone, true, false, None, Type::Generic, replacement)
    }
    pub fn map_names<M>(&self, map: impl FnMut(&N) -> M) -> Type<M> {
        self.map_tree(map, false, false, None, Type::Generic, |_| None)
    }
    /// Rewrite every function-value type in the tree to one internal kind:
    /// `sync == true` gives the shareable kind ([`Type::Fn`]), `false` the
    /// task-local one ([`Type::Closure`]). Both share one runtime
    /// representation and one source spelling, `fn(...) -> R`; the kind is
    /// only the checker's Send/Sync knowledge about the captured environment.
    pub fn with_callable_kind(&self, sync: bool) -> Self
    where
        N: Clone,
    {
        self.map_tree(
            Clone::clone,
            false,
            false,
            Some(sync),
            Type::Generic,
            |_| None,
        )
    }
    /// The callable kinds a freshly parsed written type has: task-local
    /// everywhere except inside [`super::SEND_ONLY_BUILTINS`] arguments.
    /// Re-applying declaration kind decisions starts from this, so the result
    /// does not depend on an earlier decision.
    pub(crate) fn with_parsed_callable_kinds(&self) -> Self
    where
        N: Clone + AsRef<str>,
    {
        self.map_tree(
            Clone::clone,
            false,
            false,
            Some(false),
            |name, args| {
                if super::SEND_ONLY_BUILTINS.contains(&name.as_ref()) {
                    let args = args
                        .iter()
                        .map(|arg| arg.with_callable_kind(true))
                        .collect();
                    Type::Generic(name, args)
                } else {
                    Type::Generic(name, args)
                }
            },
            |_| None,
        )
    }
    /// Whether `self` has exactly the shape of `other` and, at every callable
    /// position, the same kind or the shareable one where `other` is
    /// task-local. Such a value carries at least the guarantees `other`
    /// promises, at every depth.
    pub fn callable_kinds_refine(&self, other: &Self) -> bool
    where
        N: PartialEq,
    {
        // Parameter positions are contravariant; keeping them exact is the
        // conservative choice and all a binding's kind adoption needs.
        let mut pending = vec![(self, other)];
        while let Some((value, target)) = pending.pop() {
            match (value, target) {
                (
                    Type::Fn(vp, vr, _) | Type::Closure(vp, vr, _),
                    Type::Fn(tp, tr, _) | Type::Closure(tp, tr, _),
                ) => {
                    if matches!((value, target), (Type::Closure(..), Type::Fn(..))) || vp != tp {
                        return false;
                    }
                    pending.push((vr, tr));
                }
                (Type::Array(v), Type::Array(t)) => pending.push((v, t)),
                (Type::Reference(v, vm), Type::Reference(t, tm)) if vm == tm => {
                    pending.push((v, t))
                }
                (Type::FixedArray(v, vn), Type::FixedArray(t, tn)) if vn == tn => {
                    pending.push((v, t))
                }
                (Type::Generic(vn, va), Type::Generic(tn, ta))
                    if vn == tn && va.len() == ta.len() =>
                {
                    pending.extend(va.iter().zip(ta));
                }
                (Type::Named(v), Type::Named(t)) if v == t => {}
                (Type::I8, Type::I8)
                | (Type::I16, Type::I16)
                | (Type::I32, Type::I32)
                | (Type::U16, Type::U16)
                | (Type::U32, Type::U32)
                | (Type::U64, Type::U64)
                | (Type::Char, Type::Char)
                | (Type::U8, Type::U8)
                | (Type::I64, Type::I64)
                | (Type::F64, Type::F64)
                | (Type::Bool, Type::Bool)
                | (Type::String, Type::String)
                | (Type::Void, Type::Void)
                | (Type::Never, Type::Never) => {}
                _ => return false,
            }
        }
        true
    }
    /// Whether two types are equal once callable kinds are ignored.
    pub fn same_modulo_callable_kind(&self, other: &Self) -> bool
    where
        N: PartialEq,
    {
        self.equal_tree(other, Comparison::CallableStorage, |_, _| None)
    }
    /// Rebuild every generic application bottom-up; `rewrite` receives the
    /// already rewritten arguments.
    pub(crate) fn rewrite_generics(&self, rewrite: impl FnMut(N, Vec<Self>) -> Self) -> Self
    where
        N: Clone,
    {
        self.map_tree(Clone::clone, false, false, None, rewrite, |_| None)
    }
    fn map_tree<M>(
        &self,
        mut map: impl FnMut(&N) -> M,
        erase_array_length: bool,
        erase_interactions: bool,
        callable_kind: Option<bool>,
        mut generic: impl FnMut(M, Vec<Type<M>>) -> Type<M>,
        mut replacement: impl FnMut(&N) -> Option<Type<M>>,
    ) -> Type<M> {
        enum Work<'a, N> {
            Enter(&'a Type<N>),
            Build(&'a Type<N>, usize),
        }
        let mut work = vec![Work::Enter(self)];
        let mut values = Vec::new();
        while let Some(task) = work.pop() {
            match task {
                Work::Enter(ty) => {
                    if let Type::Named(name) = ty
                        && let Some(value) = replacement(name)
                    {
                        values.push(value);
                        continue;
                    }
                    let (args, tail) = ty.child_parts();
                    work.push(Work::Build(ty, args.len() + usize::from(tail.is_some())));
                    work.extend(args.iter().chain(tail).rev().map(Work::Enter));
                }
                Work::Build(ty, count) => {
                    #[cfg(test)]
                    if erase_interactions {
                        EFFECT_ERASURE_VISITS.with(|count| count.set(count.get() + 1));
                    }
                    #[cfg(test)]
                    super::REBUILT_TYPE_NODES.with(|nodes| nodes.set(nodes.get() + 1));
                    let mut children = values.split_off(values.len() - count);
                    let value = match ty {
                        Type::I8 => Type::I8,
                        Type::I16 => Type::I16,
                        Type::I32 => Type::I32,
                        Type::U16 => Type::U16,
                        Type::U32 => Type::U32,
                        Type::U64 => Type::U64,
                        Type::Char => Type::Char,
                        Type::U8 => Type::U8,
                        Type::I64 => Type::I64,
                        Type::F64 => Type::F64,
                        Type::Bool => Type::Bool,
                        Type::String => Type::String,
                        Type::Void => Type::Void,
                        Type::Never => Type::Never,
                        Type::Named(name) => Type::Named(map(name)),
                        Type::Array(_) => Type::Array(Box::new(
                            children
                                .pop()
                                .expect("array reconstruction has exactly one completed element"),
                        )),
                        Type::FixedArray(_, n) => {
                            let element =
                                Box::new(children.pop().expect(
                                    "array reconstruction has exactly one completed element",
                                ));
                            if erase_array_length {
                                Type::Array(element)
                            } else {
                                Type::FixedArray(element, *n)
                            }
                        }
                        Type::Reference(_, mutable) => Type::Reference(
                            Box::new(children.pop().expect("reference has one child")),
                            *mutable,
                        ),
                        Type::Generic(name, _) => generic(map(name), children),
                        Type::Fn(..) | Type::Closure(..) => {
                            let result = Box::new(children.pop().expect(
                                "callable reconstruction includes its completed return type",
                            ));
                            let sync = callable_kind.unwrap_or(matches!(ty, Type::Fn(..)));
                            if sync {
                                Type::Fn(
                                    children,
                                    result,
                                    (!erase_interactions)
                                        .then(|| ty.effect_bound().cloned())
                                        .flatten(),
                                )
                            } else {
                                Type::Closure(
                                    children,
                                    result,
                                    (!erase_interactions)
                                        .then(|| ty.effect_bound().cloned())
                                        .flatten(),
                                )
                            }
                        }
                    };
                    values.push(value);
                }
            }
        }
        values
            .pop()
            .expect("mapping a type produces one completed root")
    }
    pub fn substitute_names(&self, replacement: impl FnMut(&N) -> Option<Self>) -> Self
    where
        N: Clone,
    {
        self.map_tree(Clone::clone, false, false, None, Type::Generic, replacement)
    }
    /// Arguments and the optional trailing child, in structural key order.
    pub(crate) fn child_parts(&self) -> (&[Self], Option<&Self>) {
        match self {
            Self::Array(e) | Self::FixedArray(e, _) | Self::Reference(e, _) => (&[], Some(e)),
            Self::Generic(_, args) => (args, None),
            Self::Fn(args, ret, _) | Self::Closure(args, ret, _) => (args, Some(ret)),
            _ => (&[], None),
        }
    }

    fn take_children(&mut self, pending: &mut Vec<Self>) {
        match self {
            Self::Array(element) | Self::FixedArray(element, _) | Self::Reference(element, _) => {
                pending.push(std::mem::replace(element.as_mut(), Self::Void))
            }
            Self::Generic(_, args) => pending.append(args),
            Self::Fn(args, result, _) | Self::Closure(args, result, _) => {
                pending.append(args);
                pending.push(std::mem::replace(result.as_mut(), Self::Void));
            }
            _ => {}
        }
    }
}
impl<N: Clone> Clone for Type<N> {
    fn clone(&self) -> Self {
        self.map_names(Clone::clone)
    }
}
impl<N> Drop for Type<N> {
    fn drop(&mut self) {
        let mut pending = Vec::new();
        self.take_children(&mut pending);
        while let Some(mut child) = pending.pop() {
            child.take_children(&mut pending);
        }
    }
}
#[derive(Clone, Copy, PartialEq)]
enum Comparison {
    Exact,
    CallableStorage,
    ArrayStorage,
}

impl<N: PartialEq> Type<N> {
    /// Runtime array slots have the same representation regardless of their
    /// checked length constraint, and function values regardless of their
    /// callable kind. Nominal identities and all other shapes stay exact.
    pub(crate) fn same_array_storage_type(&self, other: &Self) -> bool {
        self.equal_tree(other, Comparison::ArrayStorage, |_, _| None)
    }
    /// Compare a declaration with a concrete type without building the substituted tree.
    pub(crate) fn equals_with_bindings(
        &self,
        other: &Self,
        bound_name: impl FnMut(&N, &Self) -> Option<bool>,
    ) -> bool {
        self.equal_tree(other, Comparison::Exact, bound_name)
    }
    pub(crate) fn callable_storage_with_bindings(
        &self,
        other: &Self,
        bound_name: impl FnMut(&N, &Self) -> Option<bool>,
    ) -> bool {
        self.equal_tree(other, Comparison::CallableStorage, bound_name)
    }

    fn equal_tree(
        &self,
        other: &Self,
        comparison: Comparison,
        mut bound_name: impl FnMut(&N, &Self) -> Option<bool>,
    ) -> bool {
        let mut pending = Vec::new();
        let mut current = Some((self, other));
        while let Some((left, right)) = current.take().or_else(|| pending.pop()) {
            if let Self::Named(name) = left
                && let Some(equal) = bound_name(name, right)
            {
                if !equal {
                    return false;
                }
                continue;
            }
            if comparison == Comparison::ArrayStorage
                && let (
                    Self::Array(a) | Self::FixedArray(a, _),
                    Self::Array(b) | Self::FixedArray(b, _),
                ) = (left, right)
            {
                current = Some((a.as_ref(), b.as_ref()));
                continue;
            }
            // Both function-value kinds share one representation; only the
            // checker distinguishes them.
            let same_callable_storage = comparison != Comparison::Exact
                && matches!(left, Self::Fn(..) | Self::Closure(..))
                && matches!(right, Self::Fn(..) | Self::Closure(..));
            if !same_callable_storage
                && std::mem::discriminant(left) != std::mem::discriminant(right)
            {
                return false;
            }
            match (left, right) {
                (Self::FixedArray(_, a), Self::FixedArray(_, b)) if a != b => return false,
                (Self::Reference(_, a), Self::Reference(_, b)) if a != b => return false,
                (Self::Named(a), Self::Named(b)) | (Self::Generic(a, _), Self::Generic(b, _))
                    if a != b =>
                {
                    return false;
                }
                _ => {}
            }
            if comparison == Comparison::Exact && left.effect_bound() != right.effect_bound() {
                return false;
            }
            let (a, left_tail) = left.child_parts();
            let (b, right_tail) = right.child_parts();
            if a.len() != b.len() {
                return false;
            }
            // Matching node kinds have the same tail shape. Consume it in place
            // so a chain of arrays or function results needs no worklist slots.
            current = left_tail.zip(right_tail);
            pending.extend(a.iter().zip(b));
        }
        true
    }
}
impl<N: PartialEq> PartialEq for Type<N> {
    fn eq(&self, other: &Self) -> bool {
        self.equal_tree(other, Comparison::Exact, |_, _| None)
    }
}
impl<N: Eq> Eq for Type<N> {}
impl<N: Hash> Hash for Type<N> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let mut pending = vec![self];
        while let Some(ty) = pending.pop() {
            #[cfg(test)]
            super::HASHED_TYPE_NODES.with(|nodes| nodes.set(nodes.get() + 1));
            std::mem::discriminant(ty).hash(state);
            match ty {
                Self::Named(name) | Self::Generic(name, _) => name.hash(state),
                Self::FixedArray(_, n) => n.hash(state),
                Self::Reference(_, mutable) => mutable.hash(state),
                _ => {}
            }
            if let Some(bound) = ty.effect_bound() {
                bound.hash(state);
            }
            let (args, tail) = ty.child_parts();
            (args.len() + usize::from(tail.is_some())).hash(state);
            pending.extend(args.iter().chain(tail).rev());
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
enum FlatType<N> {
    I64,
    I8,
    I16,
    I32,
    U16,
    U32,
    U64,
    Char,
    U8,
    F64,
    Bool,
    String,
    Void,
    Never,
    Named(N),
    Array(usize),
    FixedArray(usize, u64),
    Reference(usize, bool),
    Generic(N, Vec<usize>),
    BoundedFn(Vec<usize>, usize, std::sync::Arc<super::EffectClause>),
    BoundedClosure(Vec<usize>, usize, std::sync::Arc<super::EffectClause>),
    Fn(Vec<usize>, usize),
    Closure(Vec<usize>, usize),
}
impl<N: serde::Serialize> serde::Serialize for Type<N> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut nodes = Vec::new();
        let mut pending = vec![self];
        while let Some(ty) = pending.pop() {
            nodes.push(ty);
            let (args, tail) = ty.child_parts();
            pending.extend(args.iter().chain(tail));
        }
        #[cfg(test)]
        super::SERIALIZED_TYPE_NODES.with(|count| count.set(count.get() + nodes.len()));
        // Pointer IDs refer only to this serialization traversal, never persisted addresses.
        let indexes: std::collections::HashMap<*const Type<N>, usize> = nodes
            .iter()
            .enumerate()
            .map(|(i, ty)| (*ty as *const _, i))
            .collect();
        let index = |ty: &Type<N>| indexes[&(ty as *const _)];
        let flat: Vec<_> = nodes
            .into_iter()
            .map(|ty| match ty {
                Type::I8 => FlatType::I8,
                Type::I16 => FlatType::I16,
                Type::I32 => FlatType::I32,
                Type::U16 => FlatType::U16,
                Type::U32 => FlatType::U32,
                Type::U64 => FlatType::U64,
                Type::Char => FlatType::Char,
                Type::U8 => FlatType::U8,
                Type::I64 => FlatType::I64,
                Type::F64 => FlatType::F64,
                Type::Bool => FlatType::Bool,
                Type::String => FlatType::String,
                Type::Void => FlatType::Void,
                Type::Never => FlatType::Never,
                Type::Named(name) => FlatType::Named(name),
                Type::Array(element) => FlatType::Array(index(element)),
                Type::Reference(element, mutable) => FlatType::Reference(index(element), *mutable),
                Type::FixedArray(element, n) => FlatType::FixedArray(index(element), *n),
                Type::Generic(name, args) => {
                    FlatType::Generic(name, args.iter().map(index).collect())
                }
                Type::Fn(args, result, bound) => match bound {
                    Some(bound) => FlatType::BoundedFn(
                        args.iter().map(index).collect(),
                        index(result),
                        bound.clone(),
                    ),
                    None => FlatType::Fn(args.iter().map(index).collect(), index(result)),
                },
                Type::Closure(args, result, bound) => match bound {
                    Some(bound) => FlatType::BoundedClosure(
                        args.iter().map(index).collect(),
                        index(result),
                        bound.clone(),
                    ),
                    None => FlatType::Closure(args.iter().map(index).collect(), index(result)),
                },
            })
            .collect();
        flat.serialize(serializer)
    }
}
impl<'de, N: serde::Deserialize<'de>> serde::Deserialize<'de> for Type<N> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let nodes = Vec::<FlatType<N>>::deserialize(deserializer)?;
        if nodes.is_empty() {
            return Err(D::Error::custom("empty type tree"));
        }
        let mut built: Vec<Option<Self>> = (0..nodes.len()).map(|_| None).collect();
        for (index, node) in nodes.into_iter().enumerate().rev() {
            let mut take = |child: usize| -> Result<Self, D::Error> {
                if child <= index {
                    return Err(D::Error::custom("non-forward type edge"));
                }
                built
                    .get_mut(child)
                    .and_then(Option::take)
                    .ok_or_else(|| D::Error::custom("invalid or repeated type edge"))
            };
            let value = match node {
                FlatType::I8 => Self::I8,
                FlatType::I16 => Self::I16,
                FlatType::I32 => Self::I32,
                FlatType::U16 => Self::U16,
                FlatType::U32 => Self::U32,
                FlatType::U64 => Self::U64,
                FlatType::Char => Self::Char,
                FlatType::U8 => Self::U8,
                FlatType::I64 => Self::I64,
                FlatType::F64 => Self::F64,
                FlatType::Bool => Self::Bool,
                FlatType::String => Self::String,
                FlatType::Void => Self::Void,
                FlatType::Never => Self::Never,
                FlatType::Named(name) => Self::Named(name),
                FlatType::Array(child) => Self::Array(Box::new(take(child)?)),
                FlatType::Reference(child, mutable) => {
                    Self::Reference(Box::new(take(child)?), mutable)
                }
                FlatType::FixedArray(child, n) => Self::FixedArray(Box::new(take(child)?), n),
                FlatType::Generic(name, args) => Self::Generic(
                    name,
                    args.into_iter().map(&mut take).collect::<Result<_, _>>()?,
                ),
                FlatType::BoundedFn(args, result, bound) => Self::Fn(
                    args.into_iter().map(&mut take).collect::<Result<_, _>>()?,
                    Box::new(take(result)?),
                    Some(bound),
                ),
                FlatType::BoundedClosure(args, result, bound) => Self::Closure(
                    args.into_iter().map(&mut take).collect::<Result<_, _>>()?,
                    Box::new(take(result)?),
                    Some(bound),
                ),
                FlatType::Fn(args, result) => Self::Fn(
                    args.into_iter().map(&mut take).collect::<Result<_, _>>()?,
                    Box::new(take(result)?),
                    None,
                ),
                FlatType::Closure(args, result) => Self::Closure(
                    args.into_iter().map(&mut take).collect::<Result<_, _>>()?,
                    Box::new(take(result)?),
                    None,
                ),
            };
            built[index] = Some(value);
        }
        let root = built[0]
            .take()
            .expect("the nonempty forward-edge type tree builds root zero last");
        if built.iter().any(Option::is_some) {
            return Err(D::Error::custom("unreachable type node"));
        }
        Ok(root)
    }
}

impl<N: std::fmt::Debug> std::fmt::Debug for Type<N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        enum Work<'a, N> {
            Type(&'a Type<N>),
            Text(&'static str),
            Name(&'a N),
        }
        let mut work = vec![Work::Type(self)];
        while let Some(task) = work.pop() {
            match task {
                Work::Text(text) => f.write_str(text)?,
                Work::Name(name) => std::fmt::Debug::fmt(name, f)?,
                Work::Type(ty) => match ty {
                    Type::I8 => f.write_str("I8")?,
                    Type::I16 => f.write_str("I16")?,
                    Type::I32 => f.write_str("I32")?,
                    Type::U16 => f.write_str("U16")?,
                    Type::U32 => f.write_str("U32")?,
                    Type::U64 => f.write_str("U64")?,
                    Type::Char => f.write_str("Char")?,
                    Type::U8 => f.write_str("U8")?,
                    Type::I64 => f.write_str("I64")?,
                    Type::F64 => f.write_str("F64")?,
                    Type::Bool => f.write_str("Bool")?,
                    Type::String => f.write_str("String")?,
                    Type::Void => f.write_str("Void")?,
                    Type::Never => f.write_str("Never")?,
                    Type::Named(name) => {
                        f.write_str("Named(")?;
                        work.extend([Work::Text(")"), Work::Name(name)]);
                    }
                    Type::Array(element) => {
                        f.write_str("Array(")?;
                        work.extend([Work::Text(")"), Work::Type(element)]);
                    }
                    Type::Reference(element, mutable) => {
                        write!(f, "Reference({mutable}, ")?;
                        work.extend([Work::Text(")"), Work::Type(element)]);
                    }
                    Type::FixedArray(element, n) => {
                        write!(f, "FixedArray({n}, ")?;
                        work.extend([Work::Text(")"), Work::Type(element)]);
                    }
                    Type::Generic(name, args) => {
                        f.write_str("Generic(")?;
                        std::fmt::Debug::fmt(name, f)?;
                        f.write_str(", [")?;
                        work.push(Work::Text("])"));
                        for (i, arg) in args.iter().enumerate().rev() {
                            work.push(Work::Type(arg));
                            if i != 0 {
                                work.push(Work::Text(", "));
                            }
                        }
                    }
                    Type::Fn(args, result, _) | Type::Closure(args, result, _) => {
                        f.write_str(if matches!(ty, Type::Fn(..)) {
                            "Fn(["
                        } else {
                            "Closure(["
                        })?;
                        work.extend([Work::Text(")"), Work::Type(result), Work::Text("], ")]);
                        for (i, arg) in args.iter().enumerate().rev() {
                            work.push(Work::Type(arg));
                            if i != 0 {
                                work.push(Work::Text(", "));
                            }
                        }
                    }
                },
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn bound_array_comparison_reaches_the_substituted_leaf() {
        use super::Type;
        for depth in [1, 8, 64, 512] {
            let wrap = |leaf: Type<u8>| (0..depth).fold(leaf, |ty, _| Type::Array(Box::new(ty)));
            let declaration = wrap(Type::Named(0));
            let actual = wrap(Type::I64);
            let mut visits = 0;
            let exact = declaration.equals_with_bindings(&actual, |name, ty| {
                visits += 1;
                (*name == 0).then_some(matches!(ty, Type::I64))
            });
            assert!(exact, "binding mismatch at depth {depth}");
            assert_eq!(visits, 1);
            assert!(!declaration.equals_with_bindings(&actual, |_, _| Some(false)));
        }
    }

    #[test]
    fn fixed_array_type_tree_scaling_and_identity() {
        use super::Type;
        for depth in [1, 32, 128, 512] {
            let mut ty: Type = Type::Named("T".into());
            for n in 0..depth {
                ty = Type::FixedArray(Box::new(ty), n as u64);
            }
            let wire = serde_json::to_value(&ty).unwrap();
            assert_eq!(wire.as_array().unwrap().len(), depth + 1);
            let copy: Type = serde_json::from_value(wire).unwrap();
            assert_eq!(copy, ty);
            assert_eq!(ty.clone(), ty);
            let replaced = ty.substitute_names(|_| Some(Type::I64));
            let storage = replaced.array_storage_type();
            let mut current = &storage;
            let mut nodes = 1;
            while let Type::Array(element) = current {
                current = element;
                nodes += 1;
            }
            assert_eq!(nodes, depth + 1);
            assert_eq!(*current, Type::I64);
        }
        let a: Type = Type::FixedArray(Box::new(Type::I64), 1);
        let b: Type = Type::FixedArray(Box::new(Type::I64), 2);
        assert_ne!(a, b);
        assert_ne!(a, Type::Array(Box::new(Type::I64)));
    }

    use super::*;
    use crate::semantic::ids::{SemanticType, TypeId};
    #[test]
    fn source_and_resolved_type_ownership_twenty_perspectives() {
        // Five recursive shapes x four semantic identities: namespace aliases,
        // same short name in different modules, and Unicode nominal names.
        for name in ["Local", "left::Item", "right::Item", "型::値"] {
            for shape in 0..5 {
                std::thread::Builder::new()
                    .stack_size(128 * 1024)
                    .spawn(move || {
                        let mut ty: Type = Type::Named(name.to_string());
                        for _ in 0..4000 {
                            ty = match shape {
                                0 => Type::Array(Box::new(ty)),
                                1 => Type::Generic("Box".to_string(), vec![ty]),
                                2 => Type::Fn(vec![ty], Box::new(Type::Void), None),
                                3 => Type::Closure(Vec::new(), Box::new(ty), None),
                                _ => Type::Closure(
                                    vec![Type::I64],
                                    Box::new(Type::Array(Box::new(ty))),
                                    None,
                                ),
                            };
                        }
                        let copy = ty.clone();
                        assert_eq!(copy, ty);
                        let resolved: SemanticType = (&ty).into();
                        assert_eq!(resolved.to_source(), ty);
                        let wire = serde_json::to_vec(&resolved).unwrap();
                        let decoded: SemanticType = serde_json::from_slice(&wire).unwrap();
                        assert_eq!(decoded, resolved);
                        use std::collections::hash_map::DefaultHasher;
                        let mut a = DefaultHasher::new();
                        let mut b = DefaultHasher::new();
                        decoded.hash(&mut a);
                        resolved.hash(&mut b);
                        assert_eq!(a.finish(), b.finish());
                        let substituted = resolved.substitute_names(|id| {
                            (id == &TypeId::from_source_name(name)).then_some(Type::Bool)
                        });
                        assert_ne!(substituted, resolved);
                        assert!(!format!("{resolved:?}").is_empty());
                    })
                    .unwrap()
                    .join()
                    .unwrap();
            }
        }
    }
    #[test]
    fn flat_type_wire_rejects_cycles_duplicates_missing_and_unreachable_nodes() {
        for wire in [
            "[]",
            "[{\"Array\":0}]",
            "[{\"Array\":2},\"I64\"]",
            "[{\"Fn\":[[1],1]},\"I64\"]",
            "[\"Void\",\"I64\"]",
        ] {
            assert!(serde_json::from_str::<Type>(wire).is_err(), "{wire}");
        }
    }
}

#[cfg(test)]
mod reference_tests {
    use super::*;
    #[test]
    fn call_reference_markers_type_tree_linear_counts() {
        for n in [16, 64, 256] {
            let ty: Type = Type::Closure(
                (0..n)
                    .map(|i| Type::Reference(Box::new(Type::Named("T".into())), i % 2 == 0))
                    .collect(),
                Box::new(Type::Void),
                None,
            );
            super::super::SERIALIZED_TYPE_NODES.set(0);
            let encoded = serde_json::to_string(&ty).unwrap();
            assert_eq!(super::super::SERIALIZED_TYPE_NODES.get(), 2 * n + 2);
            let decoded: Type = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, ty);
            super::super::REBUILT_TYPE_NODES.set(0);
            let replaced = ty.substitute_names(|_| Some(Type::I64));
            assert_eq!(super::super::REBUILT_TYPE_NODES.get(), n + 2);
            assert_ne!(replaced, ty);
            assert_ne!(
                Type::<String>::Reference(Box::new(Type::I64), false),
                Type::Reference(Box::new(Type::I64), true)
            );
            println!(
                "reference types n={n}: serialized_nodes={} rebuilt_nodes={}",
                2 * n + 2,
                n + 2
            );
        }
    }
}

#[cfg(test)]
mod interaction_scaling_tests {
    use super::*;
    use crate::parser::ast::{EffectClause, InteractionRow};
    use std::sync::Arc;

    #[test]
    fn positive_effect_type_depth_and_fanout_are_linear() {
        let clause = Arc::new(EffectClause {
            inferred: None,
            names: Vec::new(),
            callbacks: Vec::new(),
            span: crate::diagnostics::Span::dummy(),
            resolved: Some(InteractionRow::default()),
        });
        for depth in [4usize, 16, 64, 256] {
            for parameter_order in [false, true] {
                let mut ty: Type = Type::I64;
                for _ in 0..depth {
                    ty = if parameter_order {
                        Type::Fn(vec![ty], Box::new(Type::I64), Some(clause.clone()))
                    } else {
                        Type::Fn(vec![Type::I64], Box::new(ty), Some(clause.clone()))
                    };
                }
                EFFECT_ERASURE_VISITS.with(|count| count.set(0));
                let erased = ty.without_effects();
                let visits = EFFECT_ERASURE_VISITS.with(|count| count.get());
                assert_eq!(visits, 2 * depth + 1);
                let mut clauses = 0;
                let _ = erased.map_effect_clauses(|clause| {
                    clauses += 1;
                    clause.clone()
                });
                assert_eq!(clauses, 0);
                assert_eq!(erased, erased.without_effects());
                println!(
                    "interaction-type depth={depth} parameter_order={parameter_order} erasure_visits={visits}"
                );
            }
        }
        for fanout in [1usize, 8, 32] {
            let leaf: Type = Type::Fn(vec![Type::I64], Box::new(Type::I64), Some(clause.clone()));
            let ty = Type::Fn(
                vec![leaf; fanout],
                Box::new(Type::I64),
                Some(clause.clone()),
            );
            EFFECT_ERASURE_VISITS.with(|count| count.set(0));
            let _ = ty.without_effects();
            let visits = EFFECT_ERASURE_VISITS.with(|count| count.get());
            assert_eq!(visits, 3 * fanout + 2);
            println!("interaction-type fanout={fanout} erasure_visits={visits}");
        }
    }
}
