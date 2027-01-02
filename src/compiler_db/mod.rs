//! Immutable, session-local compiler query results. Executable side tables are
//! stored in the existing unit artifact store rather than retained per module.
pub(crate) mod body;
pub(crate) mod captured;
mod checked;
pub(crate) mod checks;
pub(crate) mod declarations;
pub(crate) mod dependencies;
pub(crate) mod dispatch;
pub(crate) mod effects;
pub(crate) mod evidence;
pub(crate) mod executable;
pub mod ids;
pub(crate) mod incremental;
pub mod inputs;
pub(crate) mod layout;
pub(crate) mod lir;
mod lir_artifact;
pub(crate) mod normalize;
pub(crate) mod parallel;
pub(crate) mod persistent;
pub mod query;
pub(crate) mod references;
pub(crate) mod resident;
pub mod revision;
pub use resident::check::CheckingRevision;
#[doc(hidden)]
pub mod owner;
pub mod scope;
pub(crate) mod stable_path;
pub(crate) mod static_init;
pub(crate) mod syntax;
pub(crate) mod tracked;
pub use checked::CheckedUnit;
pub type HelperSummary = im::HashMap<
    crate::semantic::ids::FunctionId,
    crate::semantic::concurrency::NonpreemptibleHelper,
>;

mod compact;
use crate::module::UnitId;
use crate::module::artifacts::{LiveUnit, UnitArtifacts, UnitKind};
use anyhow::Result;
use query::QueryTable;
use std::sync::Arc;

struct CheckedUnitRecord {
    artifact: usize,
    bodies: Vec<crate::parser::ast::BodyId>,
    /// Default copies injected from another unit's interface:
    /// their interface-level records join this unit's tables because this
    /// unit still declares the copies' symbols (methods and lifted lambdas,
    /// whose callable types come from these records). Their bodies are
    /// lowered and emitted later with the declaring unit's tables.
    foreign: Vec<crate::parser::ast::BodyId>,
    diagnostics: Arc<[crate::diagnostics::Diagnostic]>,
}

pub struct CompilerDb {
    pub(crate) source_imports_checked: bool,
    /// Final checking follows template diagnostics in the emitted stream.
    pub(crate) checked_diagnostics: usize,
    pub(crate) prechecks: std::rc::Rc<crate::semantic::type_checker::precheck::Cache>,
    /// Whole-program field writes, shared by every unit's checker.
    pub(crate) field_writes: std::rc::Rc<crate::semantic::field_writes::FieldWrites>,
    /// Monomorph diagnostic spellings, moved into code generation once.
    pub(crate) runtime_names: std::collections::HashMap<String, String>,
    pub(crate) generic_sources: std::collections::HashMap<UnitId, crate::ai::generics::Source>,
    pub rust_bridge_symbols: crate::rust_bridge_ir::RustBridgeSymbols,
    _symbols: crate::semantic::ids::SymbolInterner,
    inputs: inputs::CompilerInputs,
    scopes: scope::ScopeQueries,
    pub(crate) declarations: std::rc::Rc<declarations::DeclarationQueries>,
    pub(crate) references: references::ReferenceQueries,
    pub(crate) effects: std::rc::Rc<effects::EffectQueries>,
    pub(crate) layouts: std::rc::Rc<layout::LayoutQueries>,
    pub(crate) typed_bodies: std::rc::Rc<body::BodyQueries>,
    pub(crate) lir: std::rc::Rc<lir::LirQueries>,
    bodies: std::rc::Rc<ids::BodyIndex>,
    dependencies: std::rc::Rc<dependencies::ModuleDependencies>,
    checked: QueryTable<UnitId, CheckedUnitRecord>,
    pub(crate) revision_work: std::cell::Cell<(usize, usize)>,
}

impl CompilerDb {
    pub(crate) fn retain_body_evaluators(
        &mut self,
        store: std::rc::Rc<crate::module::artifacts::ArtifactStore>,
    ) {
        self.prechecks = Default::default();
        self.references = Default::default();
        self.declarations = std::rc::Rc::new(declarations::DeclarationQueries::new(
            std::rc::Rc::clone(&store),
        ));
        self.scopes = scope::ScopeQueries::new(store);
        self.checked = QueryTable::named("checked_unit");
        self.typed_bodies.retain_typed_records();
        self.effects.freeze_regions();
    }
    pub(crate) fn enter_symbols(&self) -> crate::semantic::ids::SymbolInternerGuard {
        self._symbols.enter()
    }
    pub(crate) fn with_dependencies(
        mut inputs: inputs::CompilerInputs,
        modules: &[crate::module::ResolvedModule],
        bodies: std::rc::Rc<ids::BodyIndex>,
        store: std::rc::Rc<crate::module::artifacts::ArtifactStore>,
        dependencies: dependencies::ModuleDependencies,
    ) -> Self {
        let query_context = query::QueryContext::default();
        let dependencies = std::rc::Rc::new(dependencies.with_query_context(&query_context));
        let overflow_checks = inputs.options.target.resolved_overflow_checks();
        let effects = effects::EffectQueries::new(
            modules,
            std::rc::Rc::clone(&dependencies),
            overflow_checks,
        );
        let mut effects = effects.with_query_context(&query_context);
        effects.snapshot = std::cell::RefCell::new(std::mem::take(&mut inputs.snapshot));
        effects.proofs.borrow_mut().request = inputs.verification_request.take();
        effects.proofs.borrow_mut().namespaces = modules
            .iter()
            .map(|m| (m.id, m.identity_path().to_owned()))
            .collect();
        Self {
            source_imports_checked: false,
            checked_diagnostics: 0,
            prechecks: Default::default(),
            field_writes: Default::default(),
            generic_sources: Default::default(),
            runtime_names: Default::default(),
            rust_bridge_symbols: Default::default(),
            _symbols: crate::semantic::ids::SymbolInterner::current(),
            references: Default::default(),
            scopes: scope::ScopeQueries::new(std::rc::Rc::clone(&store))
                .with_query_context(&query_context),
            declarations: std::rc::Rc::new(
                declarations::DeclarationQueries::new(std::rc::Rc::clone(&store))
                    .with_query_context(&query_context),
            ),
            lir: std::rc::Rc::new(
                lir::LirQueries::new(std::rc::Rc::clone(&store), overflow_checks)
                    .with_call_trace(inputs.options.target.call_trace_enabled())
                    .with_query_context(&query_context),
            ),
            typed_bodies: std::rc::Rc::new(
                body::BodyQueries::new(store, std::rc::Rc::clone(&bodies))
                    .with_query_context(&query_context),
            ),
            inputs,
            layouts: std::rc::Rc::new(
                layout::LayoutQueries::default().with_query_context(&query_context),
            ),
            effects: std::rc::Rc::new(effects),
            bodies,
            dependencies,
            checked: QueryTable::in_context("checked_unit", &query_context),
            revision_work: Default::default(),
        }
    }
    pub(crate) fn unit_scope(
        &self,
        unit: UnitId,
        program: &crate::parser::ast::Program,
        modules: &[crate::module::ResolvedModule],
        symbols: &crate::semantic::symbols::SymbolTable,
    ) -> Result<scope::UnitScope> {
        self.scopes.evaluate(unit, || scope::UnitScope {
            imports: crate::backend_unit_imports(program, modules, self.dependencies()),
            enum_aliases: symbols
                .enums
                .iter()
                .filter(|(name, info)| {
                    name.to_string() != info.name
                        && !symbols.classes.contains_key(*name)
                        && !symbols.interfaces.contains_key(*name)
                })
                .map(|(name, info)| (name.to_string(), info.to_semantic()))
                .collect(),
        })
    }

    pub(crate) fn dependencies(&self) -> &dependencies::ModuleDependencies {
        &self.dependencies
    }

    pub fn package_graph(&self) -> Option<&crate::package::PackageGraph> {
        self.inputs.package_graph.as_deref()
    }

    pub fn bodies(&self) -> &ids::BodyIndex {
        &self.bodies
    }

    pub fn inputs(&self) -> &inputs::CompilerInputs {
        &self.inputs
    }

    pub(crate) fn check_unit(
        &self,
        unit: UnitId,
        artifacts: &UnitArtifacts,
        compute: impl FnOnce(&UnitArtifacts) -> Result<CheckedUnit>,
    ) -> Result<()> {
        self.checked.query(unit, || {
            let checked = compute(artifacts)?;
            let CheckedUnit {
                bodies,
                reused_bodies,
                diagnostics,
                normalized_types,
                ..
            } = checked;
            let artifact = artifacts.write(&checked::CheckedTypes { normalized_types })?;
            let index = self.bodies();
            let foreign = reused_bodies
                .into_iter()
                .map(|copy| index.source_body(copy))
                .filter(|source| index.owner(*source).is_some_and(|(owner, _)| owner != unit))
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect();
            Ok(CheckedUnitRecord {
                artifact,
                bodies,
                foreign,
                diagnostics: diagnostics.into(),
            })
        })?;
        Ok(())
    }

    pub(crate) fn unit_declarations(
        &self,
        unit: UnitId,
        artifacts: &UnitArtifacts,
    ) -> Result<checked::CheckedDeclarations> {
        let types: checked::CheckedTypes = artifacts.read(self.checked_record(unit)?.artifact)?;
        Ok(checked::CheckedDeclarations {
            symbols: self.declarations.visible_scope(unit)?,
            normalized_types: types.normalized_types,
        })
    }

    pub(crate) fn checked_unit(
        &self,
        unit: UnitId,
        artifacts: &UnitArtifacts,
    ) -> Result<LiveUnit<CheckedUnit>> {
        let _symbols = self.enter_symbols();
        let record = self.checked_record(unit)?;
        let declarations = self.unit_declarations(unit, artifacts)?;
        let mut unit = declarations.into_unit();
        for &body in &record.bodies {
            self.typed_bodies
                .read(body)?
                .merge_tables(&mut unit, &self.typed_bodies)?;
        }
        for &body in &record.foreign {
            self.typed_bodies
                .read(body)?
                .merge_tables(&mut unit, &self.typed_bodies)?;
        }
        unit.bodies.clone_from(&record.bodies);
        // Driver diagnostics use the resident query value; backend consumers do
        // not need to allocate or deserialize them again.
        Ok(artifacts.track(UnitKind::Checker, unit))
    }

    pub(crate) fn unit_diagnostics(
        &self,
        unit: UnitId,
    ) -> Result<Arc<[crate::diagnostics::Diagnostic]>> {
        Ok(Arc::clone(&self.checked_record(unit)?.diagnostics))
    }

    fn checked_record(&self, unit: UnitId) -> Result<Arc<CheckedUnitRecord>> {
        self.checked.query(unit, || {
            anyhow::bail!("checked unit requested before the checking phase: {unit:?}")
        })
    }
}

/// JSON object keys cannot represent structured compiler identities. Serialize
/// maps as entry sequences, preserving identity without string reparsing.
pub(crate) mod map_entries {
    use serde::{
        Deserialize, Deserializer, Serialize, Serializer,
        de::{SeqAccess, Visitor},
    };
    use std::{collections::HashMap, hash::Hash};

    pub fn serialize<K: Serialize, V: Serialize, S: Serializer>(
        map: &HashMap<K, V>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let mut entries = map
            .iter()
            .map(|(key, value)| {
                serde_json::to_vec(key)
                    .map(|order| (order, key, value))
                    .map_err(serde::ser::Error::custom)
            })
            .collect::<Result<Vec<_>, S::Error>>()?;
        entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        serializer.collect_seq(entries.into_iter().map(|(_, key, value)| (key, value)))
    }

    pub fn deserialize<
        'de,
        K: Deserialize<'de> + Eq + Hash,
        V: Deserialize<'de>,
        D: Deserializer<'de>,
    >(
        deserializer: D,
    ) -> Result<HashMap<K, V>, D::Error> {
        struct Entries<K, V>(std::marker::PhantomData<(K, V)>);
        impl<'de, K: Deserialize<'de> + Eq + Hash, V: Deserialize<'de>> Visitor<'de> for Entries<K, V> {
            type Value = HashMap<K, V>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("compiler map entries")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut entries: A) -> Result<Self::Value, A::Error> {
                let mut map = HashMap::with_capacity(entries.size_hint().unwrap_or(0));
                while let Some((key, value)) = entries.next_element()? {
                    map.insert(key, value);
                }
                Ok(map)
            }
        }
        deserializer.deserialize_seq(Entries(std::marker::PhantomData))
    }
}

pub(crate) mod retained;
