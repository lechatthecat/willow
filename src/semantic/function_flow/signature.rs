use crate::qualified_name::SyntheticKind;
use crate::semantic::ids::FunctionId;
use crate::semantic::ids::synthetic_name_kind;
use crate::semantic::indirect_lock::FunctionValue;
use crate::{parser::ast::Type, semantic::symbols::SymbolTable};
use std::collections::{HashMap, HashSet};

/// Intersect a closed inclusion result with the same signature bound used for
/// open calls. A field-name slot can contain values of incompatible types.
/// Missing identities and unknown signature occurrences remain conservative.
pub(super) struct TargetSignatures<'a> {
    targets: HashMap<FunctionId, Signatures<'a>>,
    #[cfg(test)]
    pub counts: (usize, usize),
    #[cfg(test)]
    pub candidates: std::cell::Cell<usize>,
}

#[derive(Default)]
struct Signatures<'a> {
    wild: u64,
    typed: HashSet<(u64, &'a str)>,
}

impl<'a> TargetSignatures<'a> {
    pub fn new(values: &'a [FunctionValue]) -> Self {
        let mut result = Self {
            targets: HashMap::new(),
            #[cfg(test)]
            counts: (0, 0),
            #[cfg(test)]
            candidates: std::cell::Cell::new(0),
        };
        for value in values {
            let Some(target) = value.target else { continue };
            let signatures = result.targets.entry(target).or_default();
            if let Some(key) = value.key.as_deref() {
                #[cfg(test)]
                {
                    result.counts.0 += key.len();
                    result.counts.1 += usize::from(!signatures.typed.contains(&(value.bit, key)));
                }
                signatures.typed.insert((value.bit, key));
            } else {
                signatures.wild |= value.bit;
            }
        }
        result
    }

    pub fn compatible(&self, target: FunctionId, bit: u64, key: Option<&str>) -> bool {
        #[cfg(test)]
        self.candidates.set(self.candidates.get() + 1);
        let Some(key) = key else { return true };
        self.targets.get(&target).is_none_or(|signatures| {
            signatures.wild & bit != 0 || signatures.typed.contains(&(bit, key))
        })
    }
}

/// Full invariant signature. Capturing and noncapturing values share a key
/// because the language permits widening fn to closure. Async declarations
/// cannot be taken as values; a wrapper's Task/Future result remains in its key.
pub(crate) fn type_key(symbols: &SymbolTable, ty: &Type) -> Option<String> {
    fn append(symbols: &SymbolTable, ty: &Type, depth: usize, out: &mut String) -> Option<()> {
        if depth == 64 {
            return None;
        }
        match ty {
            Type::Fn(params, ret, _) | Type::Closure(params, ret, _) => {
                out.push('(');
                for p in params {
                    append(symbols, p, depth + 1, out)?;
                    out.push(',');
                }
                out.push_str(")->");
                append(symbols, ret, depth + 1, out)?;
            }
            Type::Generic(name, args) => {
                if matches!(
                    synthetic_name_kind(name),
                    SyntheticKind::Monomorph | SyntheticKind::NominalAlias
                ) {
                    return None;
                }
                let nominal = Type::Named(name.clone());
                if let Some(key) = symbols.type_key(&nominal) {
                    out.push_str(&key);
                } else if crate::semantic::builtin_types::BuiltinTypeId::from_name(name).is_some() {
                    out.push_str(name);
                } else {
                    return None;
                }
                out.push('<');
                for arg in args {
                    append(symbols, arg, depth + 1, out)?;
                    out.push(',');
                }
                out.push('>');
            }
            Type::Array(element) => {
                out.push('[');
                append(symbols, element, depth + 1, out)?;
                out.push(']');
            }
            Type::FixedArray(element, n) => {
                out.push_str(&format!("[{n};"));
                append(symbols, element, depth + 1, out)?;
                out.push(']');
            }
            Type::Void => out.push('v'),
            Type::Never => out.push('!'),
            // An argument alias names one declaration exactly, unless it
            // aliases another instantiation whose key drops type arguments.
            Type::Named(name) => {
                match synthetic_name_kind(name) {
                    SyntheticKind::Monomorph => return None,
                    SyntheticKind::NominalAlias
                        if matches!(
                            synthetic_name_kind(symbols.nominal_declared_name(name)?),
                            SyntheticKind::Monomorph | SyntheticKind::NominalAlias
                        ) =>
                    {
                        return None;
                    }
                    _ => {}
                }
                out.push_str(&symbols.type_key(ty)?);
            }
            _ => out.push_str(&symbols.type_key(ty)?),
        }
        Some(())
    }
    let mut key = String::new();
    append(symbols, ty, 0, &mut key)?;
    Some(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn value(target: FunctionId, bit: u64, key: Option<&str>) -> FunctionValue {
        FunctionValue {
            creator: None,
            target: Some(target),
            bit,
            span: crate::diagnostics::Span::new(0, 1, 1, 1),
            key: key.map(str::to_owned),
        }
    }

    #[test]
    fn function_flow_signature_intersection_preserves_unknown_occurrences() {
        let owner = crate::semantic::ids::SymbolInterner::new();
        let _scope = owner.enter();
        let target = FunctionId::free("target");
        let foreign = FunctionId::free("foreign");
        for bit in [1, 2, 4, 1 << 31] {
            for (keys, query, expected) in [
                (vec![Some("A")], Some("A"), true),
                (vec![Some("A")], Some("B"), false),
                (vec![Some("A")], None, true),
                (vec![None], Some("B"), true),
                (vec![Some("A"), None], Some("B"), true),
                (vec![Some("A"), Some("B")], Some("B"), true),
                (vec![Some("A"), Some("A")], Some("B"), false),
            ] {
                let values: Vec<_> = keys.iter().map(|&key| value(target, bit, key)).collect();
                let index = TargetSignatures::new(&values);
                assert_eq!(
                    index.compatible(target, bit, query),
                    expected,
                    "{keys:?} {query:?}"
                );
                assert!(index.compatible(foreign, bit, query));
            }
        }
        // A wildcard for another arity cannot hide a known mismatch.
        let values = [value(target, 1, Some("A")), value(target, 2, None)];
        let index = TargetSignatures::new(&values);
        assert!(!index.compatible(target, 1, Some("B")));
        assert!(index.compatible(target, 2, Some("B")));
        // Rebuilding for a new revision drops the removed wildcard.
        let index = TargetSignatures::new(&values[..1]);
        assert!(!index.compatible(target, 1, Some("B")));
    }

    #[test]
    fn function_flow_signature_index_work_scales_with_values_and_key_bytes() {
        let owner = crate::semantic::ids::SymbolInterner::new();
        let _scope = owner.enter();
        for targets in [1, 8, 64] {
            for width in [1, 8, 64] {
                let key = "A".repeat(width);
                let values: Vec<_> = (0..targets)
                    .map(|i| value(FunctionId::free(format!("target{i}")), 1, Some(&key)))
                    .collect();
                let index = TargetSignatures::new(&values);
                assert_eq!(index.counts, (targets * width, targets));
                for value in &values {
                    assert!(index.compatible(value.target.unwrap(), 1, Some(&key)));
                    assert!(!index.compatible(value.target.unwrap(), 1, Some("B")));
                }
                assert_eq!(index.candidates.get(), 2 * targets);
            }
        }
    }

    #[test]
    fn function_flow_signature_uses_creation_markers_not_monomorph_spelling() {
        use crate::diagnostics::Span;
        use crate::semantic::ids::{SymbolInterner, register_synthetic_name};
        use crate::semantic::symbols::EnumInfo;
        let owner = SymbolInterner::new();
        let _scope = owner.enter();
        let mut symbols = SymbolTable::default();
        let mut declare = |alias: &str, name: &str, offset| {
            symbols.define_enum(
                alias.into(),
                EnumInfo {
                    bounds: Vec::new(),
                    name: name.into(),
                    public: true,
                    type_params: vec![],
                    variants: vec![],
                    declaration_span: Span::new(offset, offset + 1, 1, 1),
                },
            );
        };
        declare("Plain", "Plain", 1);
        declare("$type$mono$unregistered", "$type$mono$unregistered", 2);
        declare("alias_without_prefix", "Plain", 1);
        declare("instance_without_prefix", "instance_without_prefix", 3);
        declare("alias_of_instance", "instance_without_prefix", 3);
        register_synthetic_name("alias_without_prefix", "Plain", SyntheticKind::NominalAlias);
        register_synthetic_name(
            "instance_without_prefix",
            "Template",
            SyntheticKind::Monomorph,
        );
        register_synthetic_name(
            "alias_of_instance",
            "instance_without_prefix",
            SyntheticKind::NominalAlias,
        );
        let named = |name: &str| Type::Named(name.into());
        assert_eq!(
            type_key(&symbols, &named("Plain")),
            type_key(&symbols, &named("alias_without_prefix"))
        );
        assert!(type_key(&symbols, &named("Plain")).is_some());
        assert!(type_key(&symbols, &named("$type$mono$unregistered")).is_some());
        assert!(type_key(&symbols, &named("instance_without_prefix")).is_none());
        assert!(type_key(&symbols, &named("alias_of_instance")).is_none());
        for name in ["instance_without_prefix", "alias_without_prefix"] {
            assert!(type_key(&symbols, &Type::Generic(name.into(), vec![Type::I64])).is_none());
        }
        let nested = Type::Fn(
            vec![named("alias_without_prefix")],
            Box::new(named("alias_of_instance")),
            None,
        );
        assert!(type_key(&symbols, &nested).is_none());
    }

    #[test]
    fn function_flow_signature_preserves_all_dimensions() {
        let symbols = SymbolTable::default();
        let scalar = Type::I64;
        let function = |params, result| Type::Fn(params, Box::new(result), None);
        let key = |ty| type_key(&symbols, &ty).unwrap();
        let base = key(function(vec![scalar.clone()], scalar.clone()));
        let mut seen = std::collections::HashSet::from([base.clone()]);
        for ty in [
            function(vec![Type::Bool], scalar.clone()),
            function(vec![scalar.clone()], Type::Bool),
            function(vec![], scalar.clone()),
            function(
                vec![scalar.clone()],
                Type::Generic("Task".into(), vec![scalar.clone()]),
            ),
            function(
                vec![scalar.clone()],
                Type::Generic("Future".into(), vec![scalar.clone()]),
            ),
            function(
                vec![Type::Generic("Channel".into(), vec![scalar.clone()])],
                scalar.clone(),
            ),
            function(
                vec![Type::Generic("Channel".into(), vec![Type::Bool])],
                scalar.clone(),
            ),
            function(
                vec![Type::Generic("BlockingCell".into(), vec![scalar.clone()])],
                scalar.clone(),
            ),
            function(
                vec![Type::Generic("BlockingCell".into(), vec![Type::Bool])],
                scalar.clone(),
            ),
        ] {
            assert!(seen.insert(key(ty)));
        }
        assert_eq!(
            base,
            key(Type::Closure(vec![scalar.clone()], Box::new(scalar), None))
        );
    }
}
