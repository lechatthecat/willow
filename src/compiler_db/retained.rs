//! Conservative retained-payload accounting, independent of allocator RSS.
//! Shared payloads are charged per record; collection buckets include slack.
use std::collections::{BTreeSet, HashMap, HashSet};
use std::mem::size_of;
pub(crate) trait Retained {
    fn heap_bytes(&self) -> usize;
    fn retained_bytes(&self) -> usize
    where
        Self: Sized,
    {
        size_of::<Self>() + self.heap_bytes()
    }
}
macro_rules! scalar { ($($ty:ty),*) => { $(impl Retained for $ty { fn heap_bytes(&self) -> usize { 0 } })* }; }
scalar!(
    bool,
    u8,
    u32,
    u64,
    i64,
    usize,
    crate::module::UnitId,
    crate::diagnostics::Span,
    super::tracked::Durability,
    crate::parser::ast::BodyId,
    crate::semantic::ids::FunctionId,
    crate::semantic::ids::TypeId
);
impl Retained for std::path::PathBuf {
    fn heap_bytes(&self) -> usize {
        self.capacity()
    }
}
impl<T: Retained> Retained for std::rc::Rc<T> {
    fn heap_bytes(&self) -> usize {
        2 * size_of::<usize>() + self.as_ref().retained_bytes()
    }
}
impl<T: Retained> Retained for std::sync::Arc<T> {
    fn heap_bytes(&self) -> usize {
        2 * size_of::<usize>() + self.as_ref().retained_bytes()
    }
}
impl<T: Retained> Retained for HashSet<T> {
    fn heap_bytes(&self) -> usize {
        self.capacity() * (size_of::<T>() + 16) * 2
            + self.iter().map(Retained::heap_bytes).sum::<usize>()
    }
}
impl Retained for String {
    fn heap_bytes(&self) -> usize {
        self.capacity()
    }
}
impl<T: Retained> Retained for Vec<T> {
    fn heap_bytes(&self) -> usize {
        self.capacity() * size_of::<T>() + self.iter().map(Retained::heap_bytes).sum::<usize>()
    }
}
impl<T: Retained> Retained for Option<T> {
    fn heap_bytes(&self) -> usize {
        self.as_ref().map_or(0, Retained::heap_bytes)
    }
}
impl<A: Retained, B: Retained> Retained for (A, B) {
    fn heap_bytes(&self) -> usize {
        self.0.heap_bytes() + self.1.heap_bytes()
    }
}
impl<K: Retained, V: Retained> Retained for HashMap<K, V> {
    fn heap_bytes(&self) -> usize {
        self.capacity() * (size_of::<(K, V)>() + 16) * 2
            + self
                .iter()
                .map(|(k, v)| k.heap_bytes() + v.heap_bytes())
                .sum::<usize>()
    }
}
impl<T: Retained> Retained for BTreeSet<T> {
    fn heap_bytes(&self) -> usize {
        self.len() * (size_of::<T>() + 64) * 2
            + self.iter().map(Retained::heap_bytes).sum::<usize>()
    }
}
impl Retained for serde_json::Value {
    fn heap_bytes(&self) -> usize {
        match self {
            Self::String(s) => s.heap_bytes(),
            Self::Array(v) => v.heap_bytes(),
            Self::Object(v) => {
                v.len() * (size_of::<(String, Self)>() + 64) * 2
                    + v.iter()
                        .map(|(k, v)| k.heap_bytes() + v.heap_bytes())
                        .sum::<usize>()
            }
            _ => 0,
        }
    }
}
impl Retained for crate::parser::ast::Type<crate::semantic::ids::TypeId> {
    fn heap_bytes(&self) -> usize {
        use crate::parser::ast::Type;
        match self {
            Type::Array(t) | Type::FixedArray(t, _) | Type::Reference(t, _) => t.retained_bytes(),
            Type::Generic(_, args) => args.heap_bytes(),
            Type::Fn(args, ret, bound) | Type::Closure(args, ret, bound) => {
                args.heap_bytes() + ret.retained_bytes() + bound.heap_bytes()
            }
            _ => 0,
        }
    }
}
impl Retained for crate::parser::ast::EffectName {
    fn heap_bytes(&self) -> usize {
        self.name.heap_bytes()
    }
}
impl Retained for crate::parser::ast::InteractionRow {
    fn heap_bytes(&self) -> usize {
        self.markers.heap_bytes() + self.parameters.heap_bytes()
    }
}
impl Retained for crate::parser::ast::EffectClause {
    fn heap_bytes(&self) -> usize {
        self.names.heap_bytes()
            + self.callbacks.heap_bytes()
            + self.resolved.heap_bytes()
            + self.inferred.heap_bytes()
    }
}

#[cfg(test)]
#[test]
fn positive_effect_retained_bounds_charge_shared_payload() {
    use crate::parser::ast::{EffectClause, InteractionRow, Type};
    let unbounded: Type<crate::semantic::ids::TypeId> =
        Type::Fn(vec![], Box::new(Type::Void), None);
    for n in [1, 16, 64] {
        let clause = std::sync::Arc::new(EffectClause {
            inferred: None,
            names: vec![],
            callbacks: vec![],
            span: crate::diagnostics::Span::dummy(),
            resolved: Some(InteractionRow {
                markers: (0..n).map(|i| format!("retained_marker_{i}")).collect(),
                ..Default::default()
            }),
        });
        let bounded: Type<crate::semantic::ids::TypeId> =
            Type::Fn(vec![], Box::new(Type::Void), Some(clause.clone()));
        let added = bounded.retained_bytes() - unbounded.retained_bytes();
        assert_eq!(added, clause.heap_bytes());
        assert!(added >= n * size_of::<String>());
        let copied = bounded.clone();
        assert!(std::sync::Arc::ptr_eq(
            copied.effect_bound().unwrap(),
            &clause
        ));
        assert!(copied.retained_bytes() >= clause.heap_bytes());
        println!("interaction-retained names={n} charged_bytes={added}");
    }
}
impl Retained for super::references::SymbolId {
    fn heap_bytes(&self) -> usize {
        self.0.heap_bytes()
    }
}
impl Retained for super::references::SymbolUseId {
    fn heap_bytes(&self) -> usize {
        self.owner.heap_bytes()
    }
}
impl Retained for super::tracked::QueryNode {
    fn heap_bytes(&self) -> usize {
        use super::tracked::QueryNode::*;
        match self {
            Parse(p) | SyntaxDeclarations(p) | SyntaxImports(p) | VisibleScope(_, p) => {
                p.capacity()
            }
            SyntaxSignature(p, s) | BodySyntax(p, s) => p.capacity() + s.capacity(),
            SemanticSignature(_, s) | DispatchTargets(_, _, s) => s.capacity(),
            ResolvedReference(id) => id.heap_bytes(),
            SymbolReferences(id) => id.heap_bytes(),
            _ => 0,
        }
    }
}

impl Retained for super::tracked::InputNode {
    fn heap_bytes(&self) -> usize {
        use super::tracked::InputNode::*;
        match self {
            Source(p) | Manifest(p) | Lock(p) => p.capacity(),
            SemanticSymbol(_, s) => s.capacity(),
            ResolvedReference(id) => id.heap_bytes(),
            ReferenceMembers(id) => id.heap_bytes(),
            DerivedDependencies(node) => node.heap_bytes(),
            _ => 0,
        }
    }
}
