use crate::qualified_name::SyntheticKind;
use crate::semantic::ids::synthetic_name_kind;
use crate::{parser::ast::Type, semantic::symbols::SymbolTable};

/// Full invariant signature. Capturing and noncapturing values share a key
/// because the language permits widening fn to closure. Async declarations
/// cannot be taken as values; a wrapper's Task/Future result remains in its key.
pub(crate) fn type_key(symbols: &SymbolTable, ty: &Type) -> Option<String> {
    fn append(symbols: &SymbolTable, ty: &Type, depth: usize, out: &mut String) -> Option<()> {
        if depth == 64 {
            return None;
        }
        match ty {
            Type::Fn(params, ret) | Type::Closure(params, ret) => {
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
        );
        assert!(type_key(&symbols, &nested).is_none());
    }

    #[test]
    fn function_flow_signature_preserves_all_dimensions() {
        let symbols = SymbolTable::default();
        let scalar = Type::I64;
        let function = |params, result| Type::Fn(params, Box::new(result));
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
            key(Type::Closure(vec![scalar.clone()], Box::new(scalar)))
        );
    }
}
