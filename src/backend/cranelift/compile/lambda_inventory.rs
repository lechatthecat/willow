//! Versioned declaration inventory. Bodies live only in the unit's Program.
use crate::parser::ast::{Expr, ExprId, LambdaExpr};
use serde::{Deserializer, Serialize, Serializer};

#[derive(Serialize)]
enum Borrowed<'a> {
    V1(&'a [(String, ExprId)]),
}

pub(super) fn serialize<S: Serializer>(
    entries: &[(String, ExprId)],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    Borrowed::V1(entries).serialize(serializer)
}

pub(super) fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<(String, ExprId)>, D::Error> {
    struct InventoryVisitor;
    impl<'de> serde::de::Visitor<'de> for InventoryVisitor {
        type Value = Vec<(String, ExprId)>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a V1 lambda inventory or a legacy lambda sequence")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Self::Value, A::Error> {
            let mut entries = Vec::new();
            // Decode and discard one legacy subtree at a time. Buffering an
            // untagged serde value would also erase the i128 number encoding.
            while let Some((name, lambda)) = seq.next_element::<(String, Expr<LambdaExpr>)>()? {
                entries.push((name, lambda.id));
            }
            Ok(entries)
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let version = map
                .next_key::<String>()?
                .ok_or_else(|| serde::de::Error::custom("missing lambda inventory version"))?;
            if version != "V1" {
                return Err(serde::de::Error::unknown_variant(&version, &["V1"]));
            }
            let entries = map.next_value()?;
            if map.next_key::<String>()?.is_some() {
                return Err(serde::de::Error::custom(
                    "multiple lambda inventory versions",
                ));
            }
            Ok(entries)
        }
    }
    deserializer.deserialize_any(InventoryVisitor)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::cranelift::ast_passes::collect_lambdas_in_program;
    use serde::Deserialize;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Inventory(#[serde(with = "super")] Vec<(String, ExprId)>);

    #[test]
    fn lambda_inventory_migrates_legacy_and_roundtrips_versioned_entries() {
        let tokens = crate::lexer::Lexer::new("fn main() { let f = || || 1; }")
            .tokenize()
            .unwrap();
        let (program, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty());
        let entries = collect_lambdas_in_program(&program);
        let expected = Inventory(
            entries
                .iter()
                .map(|(name, node)| (name.clone(), node.id))
                .collect(),
        );
        // The legacy adapter is covered against the historical syntax fixture.
        let legacy: Vec<_> = entries
            .iter()
            .map(|(name, node)| (name, node.with_kind(node.kind.clone())))
            .collect();
        let migrated: Inventory =
            serde_json::from_slice(&serde_json::to_vec(&legacy).unwrap()).unwrap();
        assert_eq!(migrated, expected);
        let wire = serde_json::to_value(&expected).unwrap();
        assert!(wire.get("V1").is_some());
        assert_eq!(serde_json::from_value::<Inventory>(wire).unwrap(), expected);
        assert!(serde_json::from_str::<Inventory>(r#"{"V2":[]}"#).is_err());

        let legacy = serde_json::to_value(&legacy).unwrap();
        let identities: Vec<_> = expected.0.iter().map(|(_, id)| *id).collect();
        let unit = super::super::DeclaredProgram {
            program,
            normalized_expr_types: Default::default(),
            lambdas: expected.0,
            generated_callables: Vec::new(),
            lambda_bodies: Vec::new(),
            source_file: "test.wi".into(),
            builtin_module_aliases: Default::default(),
            visible_modules: Default::default(),
            item_imports: Vec::new(),
            module_spellings: Vec::new(),
            enum_aliases: Vec::new(),
        };
        let current = serde_json::to_value(unit).unwrap();
        let mut old = current.clone();
        old["lambdas"] = legacy;
        for wire in [current, old] {
            let restored: super::super::DeclaredProgram = serde_json::from_value(wire).unwrap();
            let plan = super::super::BodyPlanner(false).program_body_plan(&restored);
            let nodes = collect_lambdas_in_program(&restored.program);
            for (index, target) in plan[..identities.len()].iter().enumerate() {
                let super::super::BodyTarget::Lambda { name, lambda } = &target.target else {
                    panic!("lambda declaration order changed")
                };
                assert_eq!(lambda.id, identities[index]);
                assert_eq!(*name, restored.lambdas[index].0);
                assert!(std::ptr::eq(lambda.kind, nodes[index].1.kind));
            }
        }
    }
}
