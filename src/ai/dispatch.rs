//! Sparse virtual unions over the whole checked class forest. Each method's
//! relevant classes (declarations + queried receivers) form a compressed tree.
//! A query follows shared union edges; it never enumerates all descendants.
use super::*;
use crate::qualified_name::QualifiedName;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Class {
    pub key: String,
    pub base: Option<String>,
    pub module: String,
    pub name: String,
    pub methods: Vec<(String, String)>,
}

#[derive(Clone)]
pub(super) struct Dispatch {
    pub functions: Vec<Function>,
    pub queries: HashMap<(String, String), String>,
    #[cfg(test)]
    pub visits: usize,
}

pub(super) fn complete(
    classes: &[Class],
    queries: &std::collections::HashSet<(String, String)>,
) -> Dispatch {
    let declarations: Vec<_> = classes
        .iter()
        .map(|class| crate::semantic::dispatch_forest::Class {
            key: class.key.clone(),
            base: class.base.clone(),
            methods: class.methods.clone(),
        })
        .collect();
    let forest = crate::semantic::dispatch_forest::complete(&declarations, queries);
    let identities: Vec<_> = forest
        .unions
        .iter()
        .map(|union| {
            let class = &classes[union.class];
            let name = QualifiedName::join(format_args!("$dispatch${}", class.name), &union.method);
            let id = hash(
                serde_json::to_vec(&(&class.module, &name)).expect("string identities serialize"),
            );
            (id, name)
        })
        .collect();
    let mut result = Dispatch {
        functions: Vec::new(),
        queries: forest
            .queries
            .into_iter()
            .map(|(key, index)| (key, identities[index].0.clone()))
            .collect(),
        #[cfg(test)]
        visits: forest.visits,
    };
    for (index, union) in forest.unions.into_iter().enumerate() {
        let class = &classes[union.class];
        let (id, name) = identities[index].clone();
        let callees = union
            .implementation
            .into_iter()
            .chain(
                union
                    .children
                    .into_iter()
                    .map(|child| identities[child].0.clone()),
            )
            .collect();
        result.functions.push(Function {
            synthetic_kind: crate::qualified_name::SyntheticKind::Dispatch,
            identity: None,
            source_name: Some(QualifiedName::join(&class.name, &union.method)),
            body_id: None,
            body_location: None,
            rename_calls: vec![],
            rename_imports: vec![],
            id,
            module: class.module.clone(),
            name,
            locations: vec![],
            synthetic: true,
            fingerprint: String::new(),
            body_fingerprint: String::new(),
            callees,
            runtime_effects: if union.incomplete {
                RuntimeEffects::ALL.bits()
            } else {
                0
            },
            unknown: union.incomplete,
            unresolved: if union.incomplete {
                vec!["unresolved-dispatch".into()]
            } else {
                vec![]
            },
        });
    }

    for f in &mut result.functions {
        f.callees.sort();
        f.callees.dedup();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn deep_inheritance_and_fanout_share_dispatch_without_query_times_class_scans() {
        for shape in ["chain", "fanout"] {
            for n in [16, 64, 256, 1024, 4096] {
                let classes: Vec<_> = (0..n)
                    .map(|i| Class {
                        key: format!("C{i}"),
                        base: if i == 0 {
                            None
                        } else {
                            Some(format!("C{}", if shape == "chain" { i - 1 } else { 0 }))
                        },
                        module: "m".into(),
                        name: format!("C{i}"),
                        methods: if i == 0 {
                            vec![("run".into(), "body".into())]
                        } else {
                            vec![]
                        },
                    })
                    .collect();
                let queries = (0..n).map(|i| (format!("C{i}"), "run".into())).collect();
                let result = complete(&classes, &queries);
                let edges: usize = result.functions.iter().map(|f| f.callees.len()).sum();
                assert_eq!(result.visits, 2 * n);
                assert_eq!(edges, 2 * n - 1);
                assert_eq!(result.functions.len(), n);
                assert_eq!(result.queries.len(), n);
                assert!(result.functions.iter().all(|f| !f.unknown));
                println!(
                    "dispatch shape={shape} classes={n} queries={n} visits={} edges={edges}",
                    result.visits
                );
            }
        }
    }
}
