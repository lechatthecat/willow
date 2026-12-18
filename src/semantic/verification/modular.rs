//! Session-owned modular summaries. Imported verified bodies are never expanded
//! into callers; only their proved contracts and contract dependencies are loaded.
use super::*;
use crate::id_collections::IdMap;
use std::sync::Arc;
mod dependencies;
use dependencies::Owner;

pub(super) struct Export {
    pub function: FunctionDecl,
    pub roots: Vec<Type>,
    pub definitions: String,
    pub digest: String,
    pub dependencies: Vec<String>,
    pub error: Option<Arc<FunctionFailure>>,
    pub blocked_by: Option<crate::diagnostics::diagnostic::DiagnosticCause>,
}
impl Export {
    pub(super) fn new(
        f: &FunctionDecl,
        summary: &Summary,
        digest: String,
        dependencies: Vec<String>,
        data: &DataTypes,
    ) -> Self {
        let mut function = f.clone();
        function.body.stmts.clear();
        function.requires.clear();
        function.ensures.clear();
        let definitions = if has(f, EffectContractKind::Verified) {
            let params = f
                .params
                .iter()
                .map(|p| sort(&p.ty).expect("encoded parameter"))
                .collect::<Vec<_>>()
                .join(" ");
            format!(
                "{}(declare-fun f{}_contract ({params}) {})\n",
                summary.contract_definitions,
                symbol(f),
                sort(&f.return_type).expect("encoded return")
            )
        } else {
            summary.definitions.clone()
        };
        Self {
            function,
            roots: if has(f, EffectContractKind::Verified) {
                &data.contracts
            } else {
                &data.roots
            }
            .get(&f.name)
            .cloned()
            .unwrap_or_default(),
            definitions,
            digest,
            dependencies,
            error: None,
            blocked_by: None,
        }
    }
}

#[derive(Default)]
pub(crate) struct World {
    pub(crate) request: Option<service::Scope>,
    #[cfg(test)]
    pub import_visits: std::cell::Cell<usize>,
    exports: im::HashMap<String, Arc<Export>>,
    dependencies: dependencies::Index,
    staged_costs: im::HashMap<crate::module::UnitId, dependencies::Charges>,
    issued: std::collections::HashSet<Owner>,
    catalogs: im::HashSet<crate::module::UnitId>,
    pub(super) catalog: data::Catalog,
    retained: bool,
    pub(super) unit: Option<crate::module::UnitId>,
    invalid: Option<String>,
    pub cache: ProofCache,
    pub reports: Vec<Report>,
    pub namespaces: im::HashMap<crate::module::UnitId, String>,
}
impl World {
    pub(crate) fn name(&self, unit: crate::module::UnitId, name: &str) -> String {
        match self.namespaces.get(&unit).filter(|n| !n.is_empty()) {
            Some(namespace) => format!("{namespace}::{name}"),
            None => name.to_owned(),
        }
    }
    pub(super) fn insert(&mut self, export: Arc<Export>) {
        self.exports.insert(export.function.name.clone(), export);
    }
    pub(super) fn fail(
        &mut self,
        f: &FunctionDecl,
        error: Arc<FunctionFailure>,
        blocked_by: Option<crate::diagnostics::diagnostic::DiagnosticCause>,
    ) {
        let mut function = f.clone();
        function.body.stmts.clear();
        function.requires.clear();
        function.ensures.clear();
        self.insert(Arc::new(Export {
            function,
            roots: Vec::new(),
            definitions: String::new(),
            digest: digest(&serde_json::json!(["failed", error.version, blocked_by]).to_string()),
            dependencies: Vec::new(),
            error: Some(error),
            blocked_by,
        }));
    }
    pub(super) fn imports(
        &mut self,
        program: &Program,
        targets: Option<&IdMap<ExprId, String>>,
    ) -> Vec<Arc<Export>> {
        let local: BTreeSet<_> = program
            .items
            .iter()
            .filter_map(|i| {
                if let Item::Function(f) = i {
                    Some(f.name.as_str())
                } else {
                    None
                }
            })
            .collect();
        let mut roots = BTreeSet::new();
        for item in &program.items {
            if let Item::Function(f) = item
                && (has(f, EffectContractKind::Pure) || has(f, EffectContractKind::Verified))
            {
                for name in encode::call_names(f, targets) {
                    if !local.contains(name)
                        && (self.exports.contains_key(name)
                            || self.dependencies.owner(name).is_some())
                    {
                        roots.insert(name.to_owned());
                    }
                }
            }
        }
        // Pure-only providers compile summaries without a solver. Their direct
        // imported signatures suffice; defer transitive SMT closure loading to
        // a consumer that actually proves a verified function.
        let transitive = program
            .items
            .iter()
            .any(|i| matches!(i, Item::Function(f) if has(f, EffectContractKind::Verified)));
        let mut seen = BTreeSet::new();
        let mut result = Vec::new();
        let mut stack: Vec<_> = roots.into_iter().rev().map(|n| (n, false)).collect();
        while let Some((name, exit)) = stack.pop() {
            if local.contains(name.as_str()) {
                continue;
            }
            let Some(export) = self.exports.get(&name) else {
                self.invalid = Some(format!("missing proof input {name}"));
                continue;
            };
            if !self.dependencies.current(&name, export) {
                self.invalid = Some(format!("stale proof input {name}"));
            }
            if exit {
                #[cfg(test)]
                self.import_visits.set(self.import_visits.get() + 1);
                result.push(Arc::clone(export));
                continue;
            }
            if !seen.insert(name.clone()) {
                continue;
            }
            stack.push((name, true));
            if !transitive {
                continue;
            }
            stack.extend(
                export
                    .dependencies
                    .iter()
                    .rev()
                    .cloned()
                    .map(|n| (n, false)),
            );
        }
        result
    }
    #[expect(
        clippy::too_many_arguments,
        reason = "unit identity, checked call tables and immutable proof inputs stay borrowed from one checker"
    )]
    pub(crate) fn check(
        &mut self,
        unit: crate::module::UnitId,
        program: &Program,
        previous: &[Diagnostic],
        data_calls: &crate::semantic::intrinsics::BuiltinCalls,
        expr_types: &IdMap<ExprId, Type>,
        targets: &IdMap<ExprId, String>,
        writes: &crate::semantic::field_writes::FieldWrites,
        fields: Option<&crate::compiler_db::resident::fields::Query>,
        options: &Options,
    ) -> (Vec<Diagnostic>, Verification) {
        let _request = self.request.as_ref().map(service::Scope::activate);
        let participates=program.items.iter().any(|i| {
            matches!(i, Item::Function(f) if has(f, EffectContractKind::Pure) || has(f, EffectContractKind::Verified))
        });
        if !self.retained
            && !self.catalogs.contains(&unit)
            && (participates
                || program
                    .items
                    .iter()
                    .any(|i| matches!(i, Item::Class(_) | Item::Enum(_))))
        {
            self.catalog.declare(
                program,
                writes,
                unit,
                self.namespaces.get(&unit).map_or("", String::as_str),
            );
            self.catalogs.insert(unit);
        }
        if !participates {
            return super::check(
                program,
                previous,
                data_calls,
                expr_types,
                writes,
                options,
                &mut self.cache,
            );
        }
        let start = (*crate::diagnostic_settings::QUERY_CACHE_STATS).then(std::time::Instant::now);
        self.unit = Some(unit);
        let mut projected = program.clone();
        let mut originals = HashMap::new();
        for item in &mut projected.items {
            if let Item::Function(f) = item {
                self.catalog.1.signature(f);
                let qualified = self.name(unit, &f.name);
                originals.insert(qualified.clone(), f.name.clone());
                f.name = qualified;
            }
        }
        // Declaration models belong to the producing unit. A fragment has
        // neither the class declarations nor authority to infer their absence.
        if !self.catalogs.contains(&unit) {
            self.invalid = Some("missing verification declaration model".into());
            self.unit = None;
            return (Vec::new(), Verification::default());
        }
        let imports = self.imports(&projected, Some(targets));
        let data = DataTypes {
            targets: Some(targets),
            calls: Some(data_calls),
            ..DataTypes::for_proofs(
                &projected,
                &self.catalog,
                Some(expr_types),
                fields.map(|q| (unit, q, &originals)),
                imports,
            )
        };
        let prepared = start.map(|s| s.elapsed());
        let mut cache = std::mem::take(&mut self.cache);
        let (diagnostics, mut verification) =
            check_with_data(&projected, previous, options, &mut cache, &data, Some(self));
        if let Some((start, prepared)) = start.zip(prepared) {
            let checking = start.elapsed().saturating_sub(prepared);
            crate::query_stats::query_cache(|| {
                serde_json::json!({"verification_time":{
                    "prepare_us":prepared.as_micros(), "check_us":checking.as_micros()
                }})
                .to_string()
            });
        }
        self.cache = cache;
        self.unit = None;
        self.reports.extend(verification.reports.iter().cloned());
        for report in &mut verification.reports {
            if let Some(name) = originals.get(&report.function) {
                report.function = name.clone();
            }
        }
        (diagnostics, verification)
    }
}

#[cfg(test)]
#[path = "modular_tests.rs"]
mod tests;
