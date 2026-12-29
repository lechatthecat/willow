//! Pre-expansion semantic results. Generic state changes are sparse replay logs.
use super::precheck_journal::Key;
use super::*;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use crate::compiler_db::syntax::{Input, header_input, input};

/// Per-check replay identity and syntax. A new program epoch replaces syntax
/// and occurrence counters; cached records themselves remain owned by Cache.
#[derive(Default)]
pub(super) struct Session {
    bodies: HashMap<BodyId, Input>,
    owners: HashMap<BodyId, Span>,
    context: Value,
    occurrences: HashMap<String, usize>,
}

impl Session {
    pub(super) fn fork_context(&self) -> Self {
        Self {
            context: self.context.clone(),
            ..Self::default()
        }
    }

    pub(super) fn body(&self, id: BodyId) -> Option<&Input> {
        self.bodies.get(&id)
    }

    fn operation_key(&mut self, module: Option<&str>, key: &str) -> String {
        let key = format!("{}:{key}", module.unwrap_or(""));
        let occurrence = self.occurrences.entry(key.clone()).or_default();
        let key = format!("{key}:occurrence:{occurrence}");
        *occurrence += 1;
        key
    }

    fn context(
        &self,
        class: &Option<String>,
        parameters: &body::DeclaredTypeParams,
        abstract_check: bool,
    ) -> Value {
        json!([self.context, class, parameters, abstract_check])
    }

    fn prepare(&mut self, context: Value, program: &Program, bodies: bool) {
        self.context = context;
        // Discard capacity as well as entries: a small later epoch must not
        // retain or repeatedly clear tables sized for an earlier large program.
        self.occurrences = HashMap::new();
        self.bodies = HashMap::new();
        self.owners = HashMap::new();
        if !bodies {
            return;
        }
        for item in &program.items {
            match item {
                Item::Function(f) => {
                    self.bodies.insert(f.body.id, input(f));
                    self.owners.insert(f.body.id, f.span);
                }
                Item::Class(c) => {
                    for m in &c.methods {
                        self.bodies.insert(m.body.id, input(&(&c.name, m)));
                        self.owners.insert(m.body.id, m.span);
                    }
                    for ctor in &c.constructors {
                        self.bodies.insert(ctor.body.id, input(&(&c.name, ctor)));
                        self.owners.insert(ctor.body.id, ctor.span);
                    }
                }
                Item::Interface(i) => {
                    for method in &i.methods {
                        if let Some(body) = &method.default_body {
                            self.bodies
                                .insert(body.id, input(&(&i.name, &i.type_params, method)));
                            self.owners.insert(body.id, method.span);
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

/// Registration excludes executable bodies without cloning their syntax.
fn interface_header_syntax(decl: &InterfaceDecl) -> Input {
    header_input(decl, false)
}
fn class_registration_syntax(class: &ClassDecl, isolation: &ClassIsolation) -> Input {
    header_input(&(class, isolation), true)
}
fn class_header_syntax(class: &ClassDecl, constructors: &[Rc<SuperInitPlacement>]) -> Input {
    let methods: Vec<_> = class
        .methods
        .iter()
        .map(|m| {
            let signature =
                (class.base_class.is_some() && m.is_override() && !m.is_static()).then(|| {
                    let params: Vec<_> = m.params.iter().map(|p| (&p.ty, p.type_span)).collect();
                    (params, &m.return_type)
                });
            (&m.name, m.is_static(), m.is_override(), signature, m.span)
        })
        .collect();
    let fields: Vec<_> = class
        .fields
        .iter()
        .map(|f| (f.is_static().then_some(&f.name), &f.ty, f.span))
        .collect();
    let constructors: Vec<_> = constructors
        .iter()
        .zip(&class.constructors)
        .map(|(placement, ctor)| (placement, ctor.span))
        .collect();
    input(&(
        &class.name,
        class.span,
        &class.abi_storage,
        &class.type_params,
        &class.base_class,
        &class.implements,
        class.source_implements_len,
        fields,
        methods,
        constructors,
    ))
}
fn foreign_defaults_syntax(class: &ClassDecl, copies: &[(&str, Span)]) -> Input {
    // These explicit numeric tuples represent origin identities, not spans.
    let origins: Vec<_> = copies
        .iter()
        .map(|(name, s)| (name, (s.file_id, s.start, s.end, s.line, s.col)))
        .collect();
    crate::compiler_db::syntax::identified_input(&(&class.implements, class.span, origins))
}

#[derive(Serialize)]
pub(super) struct ClassIsolation {
    pub(super) constructor: Option<bool>,
    pub(super) methods: Vec<bool>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Record {
    syntax: Value,
    input_spans: Vec<Span>,
    context: Value,
    reads: Vec<(Key, Value)>,
    writes: Vec<(Key, Value)>,
    body: Value,
    result: Value,
    pending: Vec<generics::Instantiation>,
    emitted: Vec<Item>,
    source_symbols: crate::semantic::analysis_symbols::Facts,
}
/// Replay records share compact immutable bytes. Only the record currently
/// being checked needs its decoded syntax, symbol reads and body outputs.
pub(crate) struct EncodedRecord(crate::compiler_db::incremental::bytes::Bytes);
#[cfg(test)]
thread_local! {
    static ENCODED_RECORDS: Cell<usize> = const { Cell::new(0) };
}
impl EncodedRecord {
    fn new(record: &Record) -> Self {
        #[cfg(test)]
        ENCODED_RECORDS.set(ENCODED_RECORDS.get() + 1);
        Self(
            serde_json::to_vec(record)
                .expect("precheck record serialization")
                .into(),
        )
    }
    fn decode(&self) -> anyhow::Result<Record> {
        Ok(serde_json::from_slice(&self.0.decode()?)?)
    }
}
// Persist the raw record inside the cache's shared compressed stream. Encoding
// each record independently on disk prevents compression across common fields.
impl Serialize for EncodedRecord {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let bytes = self.0.decode().map_err(serde::ser::Error::custom)?;
        let raw: &serde_json::value::RawValue =
            serde_json::from_slice(&bytes).map_err(serde::ser::Error::custom)?;
        raw.serialize(serializer)
    }
}
impl<'de> Deserialize<'de> for EncodedRecord {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Box::<serde_json::value::RawValue>::deserialize(deserializer)?;
        Ok(Self(raw.get().as_bytes().to_vec().into()))
    }
}

#[derive(Default, Serialize, Deserialize)]
#[cfg_attr(test, derive(Clone))]
pub(crate) struct ClassBodyFacts {
    #[cfg_attr(test, serde(serialize_with = "fact_map_probe::serialize"))]
    isolation: HashMap<BodyId, bool>,
    #[cfg_attr(test, serde(serialize_with = "fact_map_probe::serialize"))]
    placements: HashMap<BodyId, Rc<SuperInitPlacement>>,
}

#[cfg(test)]
pub(crate) mod fact_map_probe {
    use super::*;

    thread_local! {
        static ENTRIES: RefCell<Option<Vec<usize>>> = const { RefCell::new(None) };
    }

    pub(crate) fn observe<T>(write: impl FnOnce() -> T) -> (T, Vec<usize>) {
        ENTRIES.set(Some(Vec::new()));
        let result = write();
        (result, ENTRIES.take().unwrap())
    }

    pub(super) fn serialize<V: Serialize, S: serde::Serializer>(
        map: &HashMap<BodyId, V>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        ENTRIES.with_borrow_mut(|entries| {
            if let Some(entries) = entries {
                entries.extend(map.keys().map(|key| std::ptr::from_ref(key).addr()));
            }
        });
        map.serialize(serializer)
    }
}

struct ActiveRecords<'a>(&'a Cache);

impl Serialize for ActiveRecords<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let records = self.0.records.borrow();
        serializer.collect_seq(
            self.0
                .active
                .borrow()
                .iter()
                .filter_map(|key| records.get(key).map(|record| (key, record.as_ref()))),
        )
    }
}

#[derive(Default)]
pub(crate) struct Cache {
    // A fresh read-only frontend has no consumer for cross-revision records.
    // Keep phase/body facts installed without encoding an unused replay cache.
    discard_replay: bool,
    // Source-only contracts are observable if another body aborts expansion.
    // Move these contributions into the resident index, never the disk cache.
    pub(crate) source_contracts: RefCell<Vec<Diagnostic>>,
    pub(crate) source_summaries:
        RefCell<HashMap<crate::module::UnitId, super::generics::SourceSummaries>>,
    records: RefCell<HashMap<String, Rc<EncodedRecord>>>,
    active: RefCell<HashSet<String>>,
    /// Source and expanded bodies reconcile at different stages of the frontend.
    pub(crate) body_facts: [RefCell<ClassBodyFacts>; 2],
    correspondence: crate::compiler_db::syntax::Correspondence,
    coordinates_moved: bool,
    pub replay_us: Cell<u128>,
    pub semantic_us: Cell<u128>,
    pub bodies: Cell<usize>,
    pub signatures: Cell<usize>,
    pub instances: Cell<usize>,
    pub templates: Cell<usize>,
    pub declarations: Cell<usize>,
    pub validations: Cell<usize>,
}
impl Cache {
    pub(crate) fn one_shot() -> Self {
        Self {
            discard_replay: true,
            ..Self::default()
        }
    }
    pub(crate) fn revision(
        previous: Option<&Self>,
        correspondence: &crate::compiler_db::syntax::Correspondence,
    ) -> Self {
        let mut result = Self::default();
        result.correspondence.spans = correspondence.spans.clone();
        result.coordinates_moved = correspondence.spans.iter().any(|(old, new)| old != new);
        if let Some(previous) = previous {
            *result.records.borrow_mut() = previous.records.borrow().clone();
            result.reuse_body_facts(previous, correspondence, true, |id| id);
        }
        result
    }
    pub(crate) fn reuse_body_facts(
        &self,
        previous: &Self,
        correspondence: &crate::compiler_db::syntax::Correspondence,
        precheck: bool,
        source_body: impl Fn(BodyId) -> BodyId,
    ) {
        let index = usize::from(precheck);
        let previous = previous.body_facts[index].borrow();
        let mut facts = self.body_facts[index].borrow_mut();
        let unchanged = |id| correspondence.unchanged.contains(&source_body(id));
        facts.isolation.extend(
            previous
                .isolation
                .iter()
                .filter(|(id, _)| unchanged(**id))
                .map(|(&id, &value)| (id, value)),
        );
        for (&id, placement) in &previous.placements {
            if unchanged(id)
                && let Some(mapped) = placement.relocated(correspondence)
            {
                facts.placements.insert(id, mapped);
            }
        }
    }
    fn constructor_placements(
        &self,
        class: &ClassDecl,
        precheck: bool,
    ) -> Vec<Rc<SuperInitPlacement>> {
        if class.base_class.is_none() {
            return Vec::new();
        }
        let mut facts = self.body_facts[usize::from(precheck)].borrow_mut();
        class
            .constructors
            .iter()
            .map(|ctor| {
                // A signature shell can share its body ID with the hydrated constructor.
                if ctor.body.stmts.is_empty() {
                    return Rc::new(SuperInitPlacement::of(ctor));
                }
                Rc::clone(
                    facts
                        .placements
                        .entry(ctor.body.id)
                        .or_insert_with(|| Rc::new(SuperInitPlacement::of(ctor))),
                )
            })
            .collect()
    }
    fn class_isolation(&self, class: &ClassDecl, precheck: bool) -> ClassIsolation {
        let mut facts = self.body_facts[usize::from(precheck)].borrow_mut();
        let mut isolated = |body: &Block| {
            // Empty signature shells need no walk and can share a body ID with
            // the hydrated definition.
            if body.stmts.is_empty() {
                return true;
            }
            *facts
                .isolation
                .entry(body.id)
                .or_insert_with(|| transfer_ownership::isolated_body(body))
        };
        ClassIsolation {
            constructor: class.constructors.first().map(|c| isolated(&c.body)),
            methods: class.methods.iter().map(|m| isolated(&m.body)).collect(),
        }
    }

    pub(crate) fn finish(&self) {
        self.records
            .borrow_mut()
            .retain(|key, _| self.active.borrow().contains(key));
    }
    pub(crate) fn active_records(&self) -> impl Serialize + '_ {
        ActiveRecords(self)
    }
    pub(crate) fn restore(records: Vec<(String, EncodedRecord)>) -> anyhow::Result<Self> {
        let result = Self::default();
        let mut scratch = TypeChecker::new();
        for (key, encoded) in records {
            let record = encoded.decode()?;
            // Decode into an isolated checker before a persisted record can
            // mutate the live build. Malformed cache data is a cache miss.
            let body: super::body::TypedBody =
                crate::compiler_db::syntax::decode_artifact(record.body.clone())?;
            scratch.absorb_body(body, None)?;
            // Validation has no consumer for prior bodies' expression tables.
            // Keep declaration writes, but release each body's temporary facts.
            scratch.swap_body_outputs(&mut super::body::BodyOutputs::default());
            for (key, _) in &record.reads {
                scratch.validate_precheck_key(key)?;
            }
            for (key, value) in &record.writes {
                scratch.validate_precheck_key(key)?;
                scratch.precheck_apply(key, value.clone())?;
            }
            anyhow::ensure!(
                result
                    .records
                    .borrow_mut()
                    .insert(key, Rc::new(encoded))
                    .is_none(),
                "duplicate precheck record"
            );
        }
        Ok(result)
    }
}
impl TypeChecker {
    fn validate_precheck_key(&self, key: &Key) -> anyhow::Result<()> {
        match key.field.as_str() {
            "registration_path" | "type_help" | "import_span" | "function_span" => {
                anyhow::ensure!(
                    key.key.as_ref().is_some_and(Value::is_string),
                    "invalid name dependency"
                );
                Ok(())
            }

            "resolution.imported_names" => self.imported_names.validate_key(key),
            "resolution.module_access_names" => self.module_access_names.validate_key(key),
            "resolution.imported_collection_aliases" => {
                self.imported_collection_aliases.validate_key(key)
            }
            "resolution.imported_std_functions" => self.imported_std_functions.validate_key(key),
            "resolution.imported_std_modules" => self.imported_std_modules.validate_key(key),
            "resolution.imported_output_functions" => {
                self.imported_output_functions.validate_key(key)
            }
            "resolution.imported_blocking_std_functions" => {
                self.imported_blocking_std_functions.validate_key(key)
            }
            "resolution.signature_only_modules" => self.signature_only_modules.validate_key(key),
            "resolution.imported_collection_types" => {
                self.imported_collection_types.validate_key(key)
            }
            "resolution.array_abi_files" => self.array_abi_files.validate_key(key),
            "resolution.provider_template_files" => self.provider_template_files.validate_key(key),
            "resolution.array_classes" => self.array_classes.validate_key(key),
            "resolution.imported_collection_targets" => {
                self.imported_collection_targets.validate_key(key)
            }
            "resolution.bound_obligations" => self.bound_obligations.validate_key(key),
            "resolution.marker_contracts" => self.marker_contracts.validate_key(key),
            "resolution.marker_contract_proven" => self.marker_contract_proven.validate_key(key),
            "array_methods" => {
                let _: Vec<Span> = crate::compiler_db::syntax::decode_artifact(
                    key.key
                        .clone()
                        .ok_or_else(|| anyhow::anyhow!("missing method keys"))?,
                )?;
                Ok(())
            }
            "array_method" => {
                let _: Span = crate::compiler_db::syntax::decode_artifact(
                    key.key
                        .clone()
                        .ok_or_else(|| anyhow::anyhow!("missing method key"))?,
                )?;
                Ok(())
            }
            "field_write" => {
                let _: (String, Span) = crate::compiler_db::syntax::decode_artifact(
                    key.key
                        .clone()
                        .ok_or_else(|| anyhow::anyhow!("missing field key"))?,
                )?;
                Ok(())
            }
            "symbols" => {
                let read: crate::semantic::symbols::SymbolRead = serde_json::from_value(
                    key.key
                        .clone()
                        .ok_or_else(|| anyhow::anyhow!("missing symbol key"))?,
                )?;
                anyhow::ensure!(
                    !matches!(read, crate::semantic::symbols::SymbolRead::Dispatch(..)),
                    "unsupported symbol dependency"
                );
                Ok(())
            }
            "resolution.invalid_type_names" => self.invalid_type_names.borrow().validate_key(key),
            "resolution.reported_class_cycles" => self.reported_class_cycles.validate_key(key),
            "resolution.missing_collection_imports_reported" => {
                self.missing_collection_imports_reported.validate_key(key)
            }
            "resolution.fully_qualified_collection_types" => {
                self.fully_qualified_collection_types.validate_key(key)
            }
            _ => self.generics.validate_journal_key(key),
        }
    }
    #[allow(
        clippy::too_many_lines,
        reason = "Keep journal field dispatch and validated key diagnostics together"
    )]
    fn precheck_input(&self, key: &Key, raw: bool) -> Value {
        if key.field == "import_span" {
            return crate::compiler_db::syntax::artifact(
                self.imported_names.get(
                    key.key
                        .as_ref()
                        .expect("name dependency keys are validated strings")
                        .as_str()
                        .expect("name dependency keys are validated strings"),
                ),
            )
            .expect("compiler source spans support artifact serialization");
        }
        if key.field == "function_span" {
            return crate::compiler_db::syntax::artifact(
                self.symbols
                    .lookup_func(
                        key.key
                            .as_ref()
                            .expect("name dependency keys are validated strings")
                            .as_str()
                            .expect("name dependency keys are validated strings"),
                    )
                    .map(|info| info.declaration_span),
            )
            .expect("compiler source spans support artifact serialization");
        }

        if key.field == "resolution.bound_obligations" {
            return if raw {
                self.bound_obligations.output_value(key)
            } else {
                self.bound_obligations.read_value(key)
            };
        }
        if key.field == "resolution.marker_contracts" {
            return if raw {
                self.marker_contracts.output_value(key)
            } else {
                self.marker_contracts.read_value(key)
            };
        }
        if key.field == "resolution.marker_contract_proven" {
            return if raw {
                self.marker_contract_proven.output_value(key)
            } else {
                self.marker_contract_proven.read_value(key)
            };
        }

        if key.field == "resolution.imported_collection_targets" {
            return if raw {
                self.imported_collection_targets.output_value(key)
            } else {
                self.imported_collection_targets.read_value(key)
            };
        }
        if key.field == "registration_path" {
            return serde_json::to_value(
                self.registration_import_paths.get(
                    key.key
                        .as_ref()
                        .expect("name dependency keys are validated strings")
                        .as_str()
                        .expect("name dependency keys are validated strings"),
                ),
            )
            .expect("registration paths are JSON serializable strings");
        }
        if key.field == "type_help" {
            return self
                .unknown_type_help_value(
                    key.key
                        .as_ref()
                        .expect("name dependency keys are validated strings")
                        .as_str()
                        .expect("name dependency keys are validated strings"),
                )
                .into();
        }

        if key.field == "resolution.array_classes" {
            return if raw {
                self.array_classes.output_value(key)
            } else {
                self.array_classes.read_value(key)
            };
        }
        if key.field == "resolution.imported_names" {
            return if raw {
                self.imported_names.output_value(key)
            } else {
                self.imported_names.read_value(key)
            };
        }
        if key.field == "resolution.module_access_names" {
            return if raw {
                self.module_access_names.output_value(key)
            } else {
                self.module_access_names.read_value(key)
            };
        }
        if key.field == "resolution.imported_collection_aliases" {
            return if raw {
                self.imported_collection_aliases.output_value(key)
            } else {
                self.imported_collection_aliases.read_value(key)
            };
        }
        if key.field == "resolution.imported_std_functions" {
            return if raw {
                self.imported_std_functions.output_value(key)
            } else {
                self.imported_std_functions.read_value(key)
            };
        }
        if key.field == "resolution.imported_std_modules" {
            return if raw {
                self.imported_std_modules.output_value(key)
            } else {
                self.imported_std_modules.read_value(key)
            };
        }
        if key.field == "resolution.imported_output_functions" {
            return if raw {
                self.imported_output_functions.output_value(key)
            } else {
                self.imported_output_functions.read_value(key)
            };
        }
        if key.field == "resolution.imported_blocking_std_functions" {
            return if raw {
                self.imported_blocking_std_functions.output_value(key)
            } else {
                self.imported_blocking_std_functions.read_value(key)
            };
        }
        if key.field == "resolution.signature_only_modules" {
            return if raw {
                self.signature_only_modules.output_value(key)
            } else {
                self.signature_only_modules.read_value(key)
            };
        }
        if key.field == "resolution.imported_collection_types" {
            return if raw {
                self.imported_collection_types.output_value(key)
            } else {
                self.imported_collection_types.read_value(key)
            };
        }
        if key.field == "resolution.array_abi_files" {
            return if raw {
                self.array_abi_files.output_value(key)
            } else {
                self.array_abi_files.read_value(key)
            };
        }
        if key.field == "resolution.provider_template_files" {
            return if raw {
                self.provider_template_files.output_value(key)
            } else {
                self.provider_template_files.read_value(key)
            };
        }

        if key.field == "array_methods" {
            let spans: Vec<Span> =
                crate::compiler_db::syntax::decode_artifact(key.key.clone().expect("method keys"))
                    .expect("validated method keys");
            return crate::semantic::array_method_effects::returns::method_fingerprint(
                spans
                    .iter()
                    .map(|&span| self.array_evidence.get(span).cloned()),
            );
        }
        if key.field == "array_method" {
            let span: Span =
                crate::compiler_db::syntax::decode_artifact(key.key.clone().expect("method key"))
                    .expect("validated method key");
            return serde_json::to_value(self.array_evidence.get(span)).expect("method effect");
        }
        if key.field == "field_write" {
            let (name, span): (String, Span) = crate::compiler_db::syntax::decode_artifact(
                key.key
                    .clone()
                    .expect("field-write keys are present and validated before replay"),
            )
            .expect("validated field dependency");
            return self
                .field_writes
                .as_ref()
                .is_some_and(|writes| writes.is_reassigned(&name, span))
                .into();
        }

        if key.field == "resolution.invalid_type_names" {
            return if raw {
                self.invalid_type_names.borrow().output_value(key)
            } else {
                self.invalid_type_names.borrow().read_value(key)
            };
        }

        if key.field == "resolution.reported_class_cycles" {
            return if raw {
                self.reported_class_cycles.output_value(key)
            } else {
                self.reported_class_cycles.read_value(key)
            };
        }

        if key.field == "resolution.missing_collection_imports_reported" {
            return if raw {
                self.missing_collection_imports_reported.output_value(key)
            } else {
                self.missing_collection_imports_reported.read_value(key)
            };
        }

        if key.field == "resolution.fully_qualified_collection_types" {
            return if raw {
                self.fully_qualified_collection_types.output_value(key)
            } else {
                self.fully_qualified_collection_types.read_value(key)
            };
        }

        if key.field == "symbols" {
            let read: crate::semantic::symbols::SymbolRead = serde_json::from_value(
                key.key
                    .clone()
                    .expect("symbol dependency keys are validated SymbolRead encodings"),
            )
            .expect("symbol dependency keys are validated SymbolRead encodings");
            if raw {
                self.symbols.precheck_output(&read)
            } else {
                self.symbols.precheck_value(&read)
            }
        } else {
            self.generics.journal_value(key, raw)
        }
    }
    fn precheck_apply(&mut self, key: &Key, value: Value) -> anyhow::Result<()> {
        if key.field == "resolution.bound_obligations" {
            // Memo entries belong to the original semantic producer. Replayed
            // outputs must not install its proofs in the current producer.
            self.bound_obligations.clear();
            self.bound_obligation_scope = None;
            return Ok(());
        }
        if key.field == "resolution.marker_contracts" {
            return self.marker_contracts.restore_value(key, value);
        }
        if key.field == "resolution.marker_contract_proven" {
            return self.marker_contract_proven.restore_value(key, value);
        }

        if key.field == "resolution.imported_collection_targets" {
            return self.imported_collection_targets.restore_value(key, value);
        }
        if key.field == "resolution.array_classes" {
            return self.array_classes.restore_value(key, value);
        }
        if key.field == "resolution.imported_names" {
            return self.imported_names.restore_value(key, value);
        }
        if key.field == "resolution.module_access_names" {
            return self.module_access_names.restore_value(key, value);
        }
        if key.field == "resolution.imported_collection_aliases" {
            return self.imported_collection_aliases.restore_value(key, value);
        }
        if key.field == "resolution.imported_std_functions" {
            return self.imported_std_functions.restore_value(key, value);
        }
        if key.field == "resolution.imported_std_modules" {
            return self.imported_std_modules.restore_value(key, value);
        }
        if key.field == "resolution.signature_only_modules" {
            return self.signature_only_modules.restore_value(key, value);
        }
        if key.field == "resolution.imported_collection_types" {
            return self.imported_collection_types.restore_value(key, value);
        }
        if key.field == "resolution.array_abi_files" {
            return self.array_abi_files.restore_value(key, value);
        }
        if key.field == "resolution.provider_template_files" {
            return self.provider_template_files.restore_value(key, value);
        }

        if key.field == "resolution.invalid_type_names" {
            return self
                .invalid_type_names
                .borrow_mut()
                .restore_value(key, value);
        }

        if key.field == "resolution.reported_class_cycles" {
            return self.reported_class_cycles.restore_value(key, value);
        }

        if key.field == "resolution.missing_collection_imports_reported" {
            return self
                .missing_collection_imports_reported
                .restore_value(key, value);
        }

        if key.field == "resolution.fully_qualified_collection_types" {
            return self
                .fully_qualified_collection_types
                .restore_value(key, value);
        }

        if key.field == "symbols" {
            self.symbols.restore_precheck(
                serde_json::from_value(
                    key.key
                        .clone()
                        .expect("symbol dependency keys are present and validated before replay"),
                )?,
                value,
            )
        } else {
            self.generics.restore_journal(key, value)
        }
    }
    fn precheck_matches(&self, record: &Record) -> bool {
        if !record
            .reads
            .iter()
            .all(|(key, value)| self.precheck_input(key, false) == *value)
        {
            return false;
        }
        true
    }
    /// Candidate comparisons do not consume semantic facts. An adopted replay
    /// consumes its recorded array inputs on behalf of the current body.
    fn record_precheck_array_reads(&self, id: BodyId, record: &Record) {
        let reader = self
            .precheck_state
            .owners
            .get(&id)
            .map(|&span| self.array_evidence.reader(id, span).anchor.key);
        for (key, _) in &record.reads {
            if key.field == "array_methods" {
                let spans: Vec<Span> = crate::compiler_db::syntax::decode_artifact(
                    key.key.clone().expect("validated method keys"),
                )
                .expect("validated method keys");
                for span in spans {
                    self.array_evidence.read(span, reader);
                }
            } else if key.field == "array_method" {
                let span: Span = crate::compiler_db::syntax::decode_artifact(
                    key.key.clone().expect("validated method key"),
                )
                .expect("validated method key");
                self.array_evidence.read(span, reader);
            }
        }
    }

    pub(super) fn precheck_operation<T: Serialize + DeserializeOwned>(
        &mut self,
        key: String,
        id: BodyId,
        syntax: Input,
        check: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let Some(cache) = self
            .prechecks
            .clone()
            .filter(|_| !self.symbols.journal.is_active())
        else {
            return check(self);
        };
        let replay_start = std::time::Instant::now();
        // Distinct invalid declarations keep their ordered replay identities.
        let key = self
            .precheck_state
            .operation_key(self.resolution.module_path.as_deref(), &key);
        let input_spans = syntax.spans;
        let syntax = syntax.semantic;
        let context = self.precheck_state.context(
            &self.local.current_class,
            &self.local.declared_type_params,
            self.generics.abstract_check,
        );
        let encoded = cache.records.borrow().get(&key).cloned();
        let prior = encoded.as_ref().and_then(|record| record.decode().ok());
        if let Some(prior) = prior
            && prior.syntax == syntax
            && prior.context == context
            && prior.input_spans.len() == input_spans.len()
        {
            let stationary = !cache.coordinates_moved && prior.input_spans == input_spans;
            let remapped: anyhow::Result<Record> = if stationary {
                Ok(prior)
            } else {
                let local = prior
                    .input_spans
                    .iter()
                    .copied()
                    .zip(input_spans.iter().copied())
                    .collect();
                cache.correspondence.remap_with_spans(&prior, &local)
            };
            if let Ok(record) = remapped
                && self.generics.replay_budget_allows(&record.writes)
                && self.precheck_matches(&record)
            {
                let result = crate::compiler_db::syntax::decode_artifact(record.result.clone());
                let body = crate::compiler_db::syntax::decode_artifact(record.body.clone());
                if let (Ok(result), Ok(body)) = (result, body) {
                    for (key, value) in &record.writes {
                        self.precheck_apply(key, value.clone())
                            .expect("validated precheck replay");
                    }
                    self.generics.pending.extend(record.pending.clone());
                    self.generics.emitted.extend(record.emitted.clone());
                    self.generics
                        .source_symbols
                        .extend(record.source_symbols.clone());
                    self.absorb_body(body, None)
                        .expect("inline precheck output");
                    self.record_precheck_array_reads(id, &record);
                    if !stationary {
                        cache
                            .records
                            .borrow_mut()
                            .insert(key.clone(), Rc::new(EncodedRecord::new(&record)));
                    }
                    cache.active.borrow_mut().insert(key);
                    cache
                        .replay_us
                        .set(cache.replay_us.get() + replay_start.elapsed().as_micros());
                    return result;
                }
            }
        }
        cache
            .replay_us
            .set(cache.replay_us.get() + replay_start.elapsed().as_micros());
        let semantic_start = std::time::Instant::now();
        let mut saved = super::body::BodyOutputs::default();
        self.swap_body_outputs(&mut saved);
        let pending = std::mem::take(&mut self.generics.pending);
        let emitted = std::mem::take(&mut self.generics.emitted);
        let source_symbols = std::mem::take(&mut self.generics.source_symbols);
        let generation = self.error_generation;
        let capture = self
            .symbols
            .journal
            .begin_with(&self.generics.registry.borrow().journal);
        let result = check(self);
        let journal = capture.finish();
        cache
            .semantic_us
            .set(cache.semantic_us.get() + semantic_start.elapsed().as_micros());
        let mut outputs = super::body::BodyOutputs::default();
        self.swap_body_outputs(&mut outputs);
        self.swap_body_outputs(&mut saved);
        let body = super::body::TypedBody::new(id, outputs, HashSet::new(), HashSet::new());
        let record = (!cache.discard_replay).then(|| Record {
            syntax,
            input_spans,
            context,
            reads: journal.reads.into_iter().collect(),
            writes: journal
                .touched
                .iter()
                .map(|key| (key.clone(), self.precheck_input(key, true)))
                .collect(),
            body: crate::compiler_db::syntax::artifact(&body).expect("precheck outputs"),
            result: crate::compiler_db::syntax::artifact(&result).expect("precheck result"),
            pending: self.generics.pending.iter().cloned().collect(),
            emitted: self.generics.emitted.clone(),
            source_symbols: self.generics.source_symbols.clone(),
        });
        let mut all_pending = pending;
        all_pending.append(&mut self.generics.pending);
        self.generics.pending = all_pending;
        let mut all_emitted = emitted;
        all_emitted.append(&mut self.generics.emitted);
        self.generics.emitted = all_emitted;
        let generated = std::mem::replace(&mut self.generics.source_symbols, source_symbols);
        self.generics.source_symbols.extend(generated);
        self.error_generation = generation;
        self.absorb_body(body, None)
            .expect("inline precheck output");
        if let Some(record) = record {
            cache
                .records
                .borrow_mut()
                .insert(key.clone(), Rc::new(EncodedRecord::new(&record)));
            cache.active.borrow_mut().insert(key);
        }
        result
    }
    pub(super) fn cached_static_initializer(
        &mut self,
        field: &FieldDecl,
        init: &Expr,
        class: &ClassDecl,
    ) {
        if self.prechecks.is_none() || self.symbols.journal.is_active() {
            self.check_static_initializer(field, init, class);
            return;
        }
        self.precheck_operation(
            format!("initializer:{}:{}", class.name, field.name),
            BodyId::fresh(),
            input(&(&class.name, field)),
            |checker| {
                let cache = checker
                    .prechecks
                    .as_ref()
                    .expect("precheck caching was enabled before recording this body");
                cache.bodies.set(cache.bodies.get() + 1);
                checker.check_static_initializer(field, init, class);
            },
        );
    }
    pub(super) fn check_local_decl_collision(&mut self, name: &str, span: Span) {
        self.cached_validation(
            "import_collision",
            name,
            |_| input(&(name, span)),
            |checker| {
                if checker.symbols.journal.is_active() {
                    checker.symbols.journal.read(
                        Key::new("import_span", Some(name.into())),
                        crate::compiler_db::syntax::artifact(checker.imported_names.get(name))
                            .expect("compiler source spans support artifact serialization"),
                    );
                }
                checker.check_local_decl_collision_uncached(name, span);
            },
        );
    }
    pub(super) fn cached_constant_collision(&mut self, f: &FunctionDecl) -> bool {
        self.cached_validation(
            "constant_collision",
            &f.name,
            |_| input(&(&f.name, f.span, &f.constant)),
            |checker| {
                if checker.symbols.journal.is_active() {
                    checker.symbols.journal.read(
                        Key::new("function_span", Some(f.name.clone().into())),
                        crate::compiler_db::syntax::artifact(
                            checker
                                .symbols
                                .lookup_func(&f.name)
                                .map(|info| info.declaration_span),
                        )
                        .expect("compiler source spans support artifact serialization"),
                    );
                }
                checker.reject_constant_redeclaration_uncached(f)
            },
        )
    }
    pub(super) fn cached_duplicate_declaration(
        &mut self,
        name: &str,
        (span, kind, generic): (Span, &str, bool),
        (first_span, first_kind, first_generic): (Span, &str, bool),
    ) {
        self.cached_validation(
            "duplicate",
            name,
            |_| {
                input(&(
                    name,
                    span,
                    kind,
                    generic,
                    first_span,
                    first_kind,
                    first_generic,
                ))
            },
            |checker| {
                if generic || first_generic {
                    checker.push(
                        Diagnostic::new(
                            Severity::Error,
                            ErrorCode::E0351,
                            format!("{kind} `{name}` is already declared as a {first_kind}"),
                        )
                        .with_label(Label::primary(span, "second declaration"))
                        .with_label(Label::secondary(first_span, "first declared here"))
                        .with_help("rename one of them"),
                    );
                }
            },
        );
    }
    fn cached_validation<T: Serialize + DeserializeOwned>(
        &mut self,
        kind: &str,
        name: &str,
        syntax: impl FnOnce(&Cache) -> Input,
        check: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let Some(cache) = self
            .prechecks
            .clone()
            .or_else(|| self.declaration_cache.clone())
            .filter(|_| !self.symbols.journal.is_active())
        else {
            return check(self);
        };
        let phase = if self.prechecks.is_some() {
            "precheck"
        } else {
            "final"
        };
        let syntax = syntax(&cache);
        let previous = self.prechecks.replace(cache);
        let result = self.precheck_operation(
            format!("{phase}_validate:{kind}:{name}"),
            BodyId::fresh(),
            syntax,
            |checker| {
                let cache = checker
                    .prechecks
                    .as_ref()
                    .expect("precheck caching was enabled before recording this body");
                cache.validations.set(cache.validations.get() + 1);
                check(checker)
            },
        );
        self.prechecks = previous;
        result
    }
    pub(super) fn cached_enum_validation(&mut self, decl: &EnumDecl) {
        self.cached_validation(
            "enum",
            &decl.name,
            |_| input(decl),
            |checker| checker.check_enum_types(decl),
        );
    }
    pub(super) fn cached_interface_validation(&mut self, decl: &InterfaceDecl) {
        self.cached_validation(
            "interface",
            &decl.name,
            |_| interface_header_syntax(decl),
            |checker| checker.check_interface_header(decl),
        );
    }
    pub(super) fn cached_class_validation(&mut self, class: &ClassDecl) -> Type {
        let constructors = std::cell::OnceCell::new();
        let precheck = self.prechecks.is_some();
        self.cached_validation(
            "class",
            &class.name,
            |cache| {
                let placements =
                    constructors.get_or_init(|| cache.constructor_placements(class, precheck));
                class_header_syntax(class, placements)
            },
            |checker| checker.check_class_header(class, constructors.get().map(Vec::as_slice)),
        )
    }
    pub(super) fn cached_class_defaults(&mut self, class: &ClassDecl) -> HashSet<String> {
        let copies: Vec<_> = class
            .methods
            .iter()
            .filter(|m| {
                m.is_interface_default
                    && !m.is_default_injected
                    && m.body.span.file_id != class.span.file_id
            })
            .map(|m| (m.name.as_str(), m.body.span))
            .collect();
        if copies.is_empty() {
            return HashSet::new();
        }
        self.cached_validation(
            "defaults",
            &class.name,
            |_| foreign_defaults_syntax(class, &copies),
            |checker| {
                checker
                    .instantiate_foreign_defaults(class, &copies)
                    .into_iter()
                    .map(str::to_owned)
                    .collect()
            },
        )
    }
    pub(super) fn precheck_declaration(&mut self, item: &Item) {
        let check = |checker: &mut Self, isolation: Option<&ClassIsolation>| match item {
            Item::Class(c) => checker.register_class(c, isolation),
            Item::Enum(e) => checker.register_enum(e),
            Item::Interface(i) => checker.register_interface(i, None),
            _ => unreachable!(),
        };
        let Some(cache) = self
            .prechecks
            .clone()
            .or_else(|| self.declaration_cache.clone())
            .filter(|_| !self.symbols.journal.is_active())
        else {
            check(self, None);
            return;
        };
        let phase = if self.prechecks.is_some() {
            "precheck"
        } else {
            "final"
        };
        let (kind, name, syntax, isolation) = match item {
            Item::Class(c) => {
                let isolation = cache.class_isolation(c, self.prechecks.is_some());
                (
                    "class",
                    c.name.as_str(),
                    class_registration_syntax(c, &isolation),
                    Some(isolation),
                )
            }
            Item::Enum(e) => ("enum", e.name.as_str(), input(e), None),
            Item::Interface(i) => (
                "interface",
                i.name.as_str(),
                interface_header_syntax(i),
                None,
            ),
            _ => unreachable!(),
        };
        let previous = self.prechecks.replace(cache);
        self.precheck_operation(
            format!("{phase}_declaration:{kind}:{name}"),
            BodyId::fresh(),
            syntax,
            |checker| {
                let cache = checker
                    .prechecks
                    .as_ref()
                    .expect("precheck caching was enabled before recording this body");
                cache.declarations.set(cache.declarations.get() + 1);
                check(checker, isolation.as_ref());
            },
        );
        self.prechecks = previous;
    }
    pub(super) fn prepare_precheck(&mut self, program: &Program) {
        if self.prechecks.is_none() && self.declaration_cache.is_none() {
            return;
        }
        let context = crate::compiler_db::syntax::semantic(&json!([
            self.module_path,
            self.class_module_path,
            self.enforce_send_sync,
            self.task_sync_preemption,
            self.signature_metadata,
            self.entry_program,
        ]));
        self.precheck_state
            .prepare(context, program, self.prechecks.is_some());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn array_precheck_candidates_record_dependencies_only_when_adopted() {
        use crate::semantic::array_evidence::{ArrayEvidence, Fact};
        use crate::semantic::array_method_effects::Effect;
        let tokens = crate::lexer::Lexer::new(
            "fn f<T>(x:T){} class C<T>{pub init(self){} pub fn m(self){}} interface I{fn m(self){}}",
        ).tokenize().unwrap();
        let (program, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let mut owners = Vec::new();
        for item in &program.items {
            match item {
                Item::Function(f) => owners.push((f.body.id, f.span)),
                Item::Class(c) => {
                    owners.extend(c.methods.iter().map(|m| (m.body.id, m.span)));
                    owners.extend(c.constructors.iter().map(|m| (m.body.id, m.span)));
                }
                Item::Interface(i) => owners.extend(
                    i.methods
                        .iter()
                        .map(|m| (m.default_body.as_ref().unwrap().id, m.span)),
                ),
                _ => unreachable!(),
            }
        }
        assert_eq!(owners.len(), 4);
        for (id, owner) in owners {
            for count in [1, 8, 32] {
                let cache = Rc::new(Cache::default());
                let checks = Cell::new(0);
                for (unknown, expected_checks) in
                    [(false, 1), (false, 1), (true, 2), (false, 3), (false, 3)]
                {
                    let methods: HashMap<_, _> = (0..count)
                        .map(|i| {
                            (
                                Span::new(10000 + i, 10001 + i, 1, i + 1),
                                Effect {
                                    unknown: unknown && i == 0,
                                    ..Default::default()
                                },
                            )
                        })
                        .collect();
                    let evidence = Rc::new(ArrayEvidence::new(methods));
                    let mut checker = TypeChecker::new();
                    checker.prechecks = Some(Rc::clone(&cache));
                    checker.array_evidence = Rc::clone(&evidence);
                    checker.prepare_precheck(&program);
                    checker.precheck_operation("array-reader".into(), id, input(&0), |checker| {
                        checks.set(checks.get() + 1);
                        for i in 0..count {
                            let span = Span::new(10000 + i, 10001 + i, 1, i + 1);
                            let effect = checker.array_evidence.read(span, Some(owner));
                            checker.symbols.journal.read_method(span, effect);
                        }
                    });
                    assert_eq!(checks.get(), expected_checks);
                    let reads = evidence.reads();
                    assert_eq!(reads.facts.len(), count);
                    for i in 0..count {
                        let span = Span::new(10000 + i, 10001 + i, 1, i + 1);
                        assert_eq!(reads.facts[&Fact::Method(span)], [Some(owner)].into());
                    }
                }
            }
        }
    }

    #[test]
    fn bound_obligation_memo_tracks_producers_mutations_and_replay() {
        let mut checker = TypeChecker::new();
        let key: bounds::BoundObligationKey = serde_json::from_value(serde_json::json!({
            "argument": Type::<String>::I64,
            "required": Type::<String>::Named("Contract".into()),
            "parameter_bounds": [], "parameter_names": [], "declared_type_params": [],
            "self_interface": null, "abstract_check": false
        }))
        .expect("obligation key fixture");
        let outer = checker.symbols.journal.begin();
        checker.ensure_bound_obligation_scope();
        checker.bound_obligations.insert(key.clone(), None);
        checker.ensure_bound_obligation_scope();
        assert!(checker.bound_obligations.contains_key(&key));
        let inner = checker.symbols.journal.begin();
        checker.ensure_bound_obligation_scope();
        assert!(!checker.bound_obligations.contains_key(&key));
        checker.bound_obligations.insert(key.clone(), None);
        inner.finish();
        checker.ensure_bound_obligation_scope();
        assert!(!checker.bound_obligations.contains_key(&key));
        checker.bound_obligations.insert(key.clone(), None);
        // Every declaration mutation passes this boundary, including direct
        // mutable map access as well as define_class/define_interface.
        let _ = std::ops::DerefMut::deref_mut(&mut checker.symbols);
        checker.ensure_bound_obligation_scope();
        assert!(!checker.bound_obligations.contains_key(&key));
        checker.bound_obligations.insert(key.clone(), None);
        checker
            .precheck_apply(
                &Key::new(
                    "resolution.bound_obligations",
                    Some(serde_json::to_value(&key).unwrap()),
                ),
                serde_json::json!([true, null]),
            )
            .unwrap();
        assert!(!checker.bound_obligations.contains_key(&key));
        outer.finish();
    }

    #[test]
    fn constant_collision_reuses_present_function_and_relocates_diagnostics() {
        use crate::compiler_db::syntax::Correspondence;

        fn parse(lines: usize) -> Program {
            let source = format!(
                "{}  fn value() -> i64 {{ return 1; }}\nconst value: i64 = 2;",
                "\n".repeat(lines)
            );
            let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
            let (program, errors) = crate::parser::Parser::new(tokens).parse();
            assert!(errors.is_empty(), "{errors:?}");
            program
        }
        fn declarations(program: &Program) -> (&FunctionDecl, &FunctionDecl) {
            let [Item::Function(function), Item::Function(constant)] = program.items.as_slice()
            else {
                panic!("expected function and constant")
            };
            (function, constant)
        }
        fn check(
            first: Option<&FunctionDecl>,
            candidate: &FunctionDecl,
            cache: Option<Rc<Cache>>,
        ) -> (bool, Vec<Diagnostic>) {
            let mut checker = TypeChecker::new();
            if let Some(first) = first {
                let info = checker.normalized_signature(first);
                checker.symbols.define_func(first.name.clone(), info);
            }
            checker.declaration_cache = cache;
            let rejected = checker.cached_constant_collision(candidate);
            (rejected, checker.errors)
        }

        for collision in [false, true] {
            let mut previous_span = None;
            let mut previous_cache: Option<Rc<Cache>> = None;
            for lines in [0, 0, 3, 11, 0] {
                let program = parse(lines);
                let (function, constant) = declarations(&program);
                let candidate = if collision { constant } else { function };
                let mut correspondence = Correspondence::default();
                if let Some(previous_span) = previous_span {
                    // The dependency's declaration is outside the constant's
                    // local input spans, so it needs revision correspondence.
                    correspondence.spans.insert(previous_span, function.span);
                }
                let cache = Rc::new(Cache::revision(previous_cache.as_deref(), &correspondence));
                let result = check(Some(function), candidate, Some(Rc::clone(&cache)));
                assert_eq!(result, check(Some(function), candidate, None));
                assert_eq!(result.0, collision);
                assert_eq!(result.1.len(), usize::from(collision));
                if collision {
                    assert_eq!(result.1[0].code, ErrorCode::E0351);
                    assert_eq!(result.1[0].labels[0].span, constant.span);
                    assert_eq!(result.1[0].labels[1].span, function.span);
                }
                assert_eq!(
                    cache.validations.get(),
                    usize::from(previous_cache.is_none())
                );
                previous_span = Some(function.span);
                previous_cache = Some(cache);
            }

            let program = parse(0);
            let (function, constant) = declarations(&program);
            let candidate = if collision { constant } else { function };
            let missing = Rc::new(Cache::revision(
                previous_cache.as_deref(),
                &Default::default(),
            ));
            assert_eq!(
                check(None, candidate, Some(Rc::clone(&missing))),
                (false, vec![])
            );
            assert_eq!(missing.validations.get(), 1);
            let restored = Rc::new(Cache::revision(Some(&missing), &Default::default()));
            assert_eq!(
                check(Some(function), candidate, Some(Rc::clone(&restored))),
                check(Some(function), candidate, None)
            );
            assert_eq!(restored.validations.get(), 1);
        }
    }

    #[test]
    fn validation_builds_syntax_only_for_an_active_cache_lookup() {
        let builds = Cell::new(0);
        let validate = |checker: &mut TypeChecker| {
            checker.cached_validation(
                "enum",
                "Example",
                |_| {
                    builds.set(builds.get() + 1);
                    input(&"header")
                },
                |_| 42,
            )
        };
        let mut checker = TypeChecker::new();
        assert_eq!(validate(&mut checker), 42);
        assert_eq!(builds.get(), 0);

        checker.declaration_cache = Some(Rc::default());
        let capture = checker.symbols.journal.begin();
        assert_eq!(validate(&mut checker), 42);
        assert_eq!(builds.get(), 0);
        drop(capture);
        assert_eq!(validate(&mut checker), 42);
        assert_eq!(builds.get(), 1);
    }

    #[test]
    fn uncached_enum_validation_skips_payload_serialization() {
        use crate::parser::ast::SERIALIZED_TYPE_NODES;

        for count in [1, 16, 128] {
            let variants = (0..count)
                .map(|i| format!("V{i}(i64)"))
                .collect::<Vec<_>>()
                .join(", ");
            let source = format!("enum Example {{ {variants} }}");
            let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
            let (program, errors) = crate::parser::Parser::new(tokens).parse();
            assert!(errors.is_empty(), "{errors:?}");
            let Item::Enum(decl) = &program.items[0] else {
                panic!("expected enum")
            };
            let mut checker = TypeChecker::new();
            checker.register_enum(decl);
            SERIALIZED_TYPE_NODES.set(0);
            checker.cached_enum_validation(decl);
            assert_eq!(SERIALIZED_TYPE_NODES.get(), 0);
            assert!(checker.errors.is_empty());
            // The eager key would have serialized every variant's payload.
            let _ = input(decl);
            assert_eq!(SERIALIZED_TYPE_NODES.get(), count);
        }
    }

    #[test]
    fn interface_header_cache_reuses_signatures_without_copying_default_bodies() {
        use crate::parser::ownership::CLONED_EXPR_NODES;

        let parse = |size, return_type: &str| {
            let body = "1;".repeat(size);
            let source = format!(
                "interface Example {{ @pure fn read(self, x: i64) -> {return_type} {{ {body} return x; }} }}"
            );
            let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
            let (mut program, errors) = crate::parser::Parser::new(tokens).parse();
            assert!(errors.is_empty(), "{errors:?}");
            program.items.pop().unwrap()
        };
        let check = |item: &Item, cache: Option<Rc<Cache>>| {
            let Item::Interface(interface) = item else {
                panic!("expected interface")
            };
            let mut checker = TypeChecker::new();
            checker.prechecks = cache;
            CLONED_EXPR_NODES.set(0);
            checker.precheck_declaration(item);
            checker.cached_interface_validation(interface);
            assert_eq!(CLONED_EXPR_NODES.get(), 0);
            assert!(checker.errors.is_empty(), "{:?}", checker.errors);
        };

        let mut previous = None;
        for size in [0, 1, 16, 256] {
            let item = parse(size, "i64");
            let Item::Interface(interface) = &item else {
                panic!("expected interface")
            };
            // Compare the wire representation and independently calibrate the
            // AST copy counter against the original clone-and-strip operation.
            CLONED_EXPR_NODES.set(0);
            let mut signature = interface.clone();
            assert_eq!(CLONED_EXPR_NODES.get(), size + 1);
            signature.methods[0].default_body = None;
            assert_eq!(
                interface_header_syntax(interface).semantic,
                header_input(&signature, false).semantic
            );
            check(&item, None);

            let cold = Rc::new(Cache::default());
            check(&item, Some(Rc::clone(&cold)));
            assert_eq!((cold.declarations.get(), cold.validations.get()), (1, 1));

            let warm = Rc::new(Cache::revision(
                previous.as_deref().or(Some(&cold)),
                &Default::default(),
            ));
            check(&item, Some(Rc::clone(&warm)));
            assert_eq!((warm.declarations.get(), warm.validations.get()), (0, 0));
            previous = Some(warm);
        }

        let changed = Rc::new(Cache::revision(previous.as_deref(), &Default::default()));
        check(&parse(256, "bool"), Some(Rc::clone(&changed)));
        assert_eq!(
            (changed.declarations.get(), changed.validations.get()),
            (1, 1)
        );
    }

    #[test]
    fn constructor_placement_replays_reconciled_and_relocated_bodies() {
        use crate::compiler_db::syntax::Correspondence;

        fn parse(size: usize, ordinary: usize, nested: bool) -> Program {
            let init = if nested {
                "if true { super.init(); }"
            } else {
                "super.init();"
            };
            let source = format!(
                "open class Base {{ pub init(self) {{}} }}
                 class Child extends Base {{
                   pub fn ordinary(self) {{ {} }}
                   pub init(self) {{ {} {init} }}
                 }}",
                "2;\n".repeat(ordinary),
                "1;".repeat(size)
            );
            let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
            let (program, errors) = crate::parser::Parser::new(tokens).parse();
            assert!(errors.is_empty(), "{errors:?}");
            program
        }
        fn validate(program: &Program, cache: Option<Rc<Cache>>) -> (Vec<Diagnostic>, usize) {
            let [Item::Class(base), Item::Class(child)] = program.items.as_slice() else {
                unreachable!()
            };
            let mut checker = TypeChecker::new();
            checker.register_class(base, None);
            checker.register_class(child, None);
            checker.declaration_cache = cache;
            PLACEMENT_STATEMENT_VISITS.set(0);
            checker.cached_class_validation(child);
            (checker.errors, PLACEMENT_STATEMENT_VISITS.get())
        }
        for size in [1, 16, 128, 256] {
            let mut program = parse(size, 1, false);
            let mut cache = Rc::new(Cache::default());
            let (errors, visits) = validate(&program, Some(Rc::clone(&cache)));
            assert!(errors.is_empty());
            assert_eq!(visits, size + 1);
            let mut previous_nested = false;
            for (ordinary, nested) in [
                (8, false),
                (16, false),
                (16, true),
                (32, true),
                (64, true),
                (64, false),
            ] {
                let mut edited = parse(size, ordinary, nested);
                let header_edit = ordinary == 64;
                if header_edit {
                    let Item::Class(child) = &mut edited.items[1] else {
                        unreachable!()
                    };
                    child.methods[0]
                        .modifiers
                        .insert(crate::parser::ast::Modifiers::STATIC);
                }
                let mut correspondence = Correspondence::default();
                correspondence.reconcile(&program, &mut edited);
                let next = Rc::new(Cache::revision(Some(&cache), &correspondence));
                next.reuse_body_facts(&cache, &correspondence, false, |id| id);
                let (errors, visits) = validate(&edited, Some(Rc::clone(&next)));
                let (clean, cold_visits) = validate(&edited, None);
                assert_eq!(errors, clean);
                assert_eq!(errors.len(), usize::from(nested));
                if nested {
                    assert_eq!(errors[0].code, ErrorCode::E0848);
                }
                let changed = nested != previous_nested;
                assert_eq!(visits, if changed { cold_visits } else { 0 });
                assert_eq!(next.validations.get(), usize::from(changed || header_edit));
                assert_eq!(cold_visits, size + 1 + usize::from(nested));
                (program, cache, previous_nested) = (edited, next, nested);
            }
        }
    }

    #[test]
    fn class_registration_serializes_borrowed_signature_types() {
        for depth in [0, 4, 16] {
            let ty = format!("{}i64{}", "FrozenArray<".repeat(depth), ">".repeat(depth));
            for width in [1, 8, 32] {
                let mut source = format!(
                    "class C {{ pub value: {ty}; pub init(self, arg: {ty}) {{ self.value = arg; }}"
                );
                for i in 0..width {
                    source.push_str(&format!(
                        "pub fn f{i}(self, arg: {ty}) -> {ty} {{ return arg; }}"
                    ));
                }
                source.push('}');
                let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
                let (program, errors) = crate::parser::Parser::new(tokens).parse();
                assert!(errors.is_empty(), "{errors:?}");
                let Item::Class(class) = &program.items[0] else {
                    unreachable!()
                };
                let isolation = Cache::default().class_isolation(class, false);
                REBUILT_TYPE_NODES.set(0);
                let original = header_input(&(generics::class_signature(class), &isolation), true);
                assert_eq!(REBUILT_TYPE_NODES.get(), (2 + 2 * width) * (depth + 1));
                REBUILT_TYPE_NODES.set(0);
                assert_eq!(
                    class_registration_syntax(class, &isolation).semantic,
                    original.semantic
                );
                assert_eq!(REBUILT_TYPE_NODES.get(), 0);
            }
        }
    }

    #[test]
    fn class_validation_keys_track_constructor_placement_and_foreign_origins() {
        fn parse(source: &str) -> Program {
            let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
            let (program, errors) = crate::parser::Parser::new(tokens).parse();
            assert!(errors.is_empty(), "{errors:?}");
            program
        }
        let base = parse("open class Base { pub init(self) {} }");
        let Item::Class(base) = &base.items[0] else {
            unreachable!()
        };
        let provider = parse("pub interface Get<T> { fn get(self) -> i64 { return 1; } }");
        let Item::Interface(interface) = &provider.items[0] else {
            unreachable!()
        };
        let origin = interface.methods[0].default_body.as_ref().unwrap().span;

        let make = |size, constructor: &str| {
            let program = parse(&format!(
                "class Example extends Base implements util::Get<i64> {{
                  pub init(self) {{ {constructor} }}
                  pub fn get(self) -> i64 {{ return 1; }}
                  pub fn ordinary(self) {{ {} }}
                }}",
                "1;".repeat(size)
            ));
            let Item::Class(mut class) = program.items.into_iter().next().unwrap() else {
                unreachable!()
            };
            class.span.file_id = crate::diagnostics::FileId(1);
            class.methods[0].is_interface_default = true;
            class.methods[0].body.span = origin;
            class
        };
        let run = |class: &ClassDecl, previous: Option<&Cache>| {
            let cache = Rc::new(Cache::revision(previous, &Default::default()));
            let mut checker = TypeChecker::new();
            checker
                .generics
                .registry
                .borrow_mut()
                .intern_interface(interface);
            checker.register_module("util", "util", "util.wi", &provider);
            checker.register_class(base, None);
            checker.register_class(class, None);
            checker.prechecks = Some(Rc::clone(&cache));

            checker.cached_class_validation(class);
            let header_checks = cache.validations.get();
            let handled = checker.cached_class_defaults(class);
            let default_checks = cache.validations.get() - header_checks;
            let diagnostics: Vec<_> = checker.errors.iter().map(|d| d.message.as_str()).collect();
            let nested = diagnostics
                .contains(&"`super.init(...)` must be a top-level statement of the constructor");
            assert_eq!(diagnostics.len(), usize::from(nested), "{diagnostics:?}");
            (
                cache,
                (
                    header_checks,
                    default_checks,
                    nested,
                    handled.contains("get"),
                ),
            )
        };

        let mut previous = None;
        for size in [1, 16, 128, 256] {
            let class = make(size, "super.init();");
            SERIALIZED_EXPR_NODES.set(0);
            let _ = serde_json::to_value(&class).unwrap();
            assert_eq!(SERIALIZED_EXPR_NODES.get(), 2 * (size + 1));
            SERIALIZED_EXPR_NODES.set(0);
            let placement = SuperInitPlacement::of(&class.constructors[0]);
            let _ = class_header_syntax(&class, &[Rc::new(placement)]);
            assert_eq!(SERIALIZED_EXPR_NODES.get(), 0);
            let _ = foreign_defaults_syntax(&class, &[("get", origin)]);
            assert_eq!(SERIALIZED_EXPR_NODES.get(), 0);

            let (cache, result) = run(&class, previous.as_deref());
            let cold = usize::from(previous.is_none());
            assert_eq!(result, (cold, cold, false, true), "body size {size}");
            previous = Some(cache);
        }
        let mut class = make(256, "if true { super.init(); }");
        let (previous, result) = run(&class, previous.as_deref());
        assert_eq!(result, (1, 0, true, true));
        class.methods[0].body.span.start += 1;
        let (previous, result) = run(&class, Some(&previous));
        assert_eq!(result, (0, 1, true, false));
        class.methods[0].body.span = origin;
        let (_, result) = run(&class, Some(&previous));
        assert_eq!(result, (0, 1, true, true));
    }

    #[test]
    fn class_registration_tracks_changed_isolation_and_reuses_unchanged_bodies() {
        let parse = |body: &str| {
            let source =
                format!("class C {{ pub init(self) {{ 1; }} pub fn f(self) {{ {body} }} }}");
            let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
            let (program, errors) = crate::parser::Parser::new(tokens).parse();
            assert!(errors.is_empty(), "{errors:?}");
            program.items.into_iter().next().unwrap()
        };
        let mut item = parse("1;");
        let Item::Class(class) = &item else {
            unreachable!()
        };
        let ctor = class.constructors[0].body.id;
        let method = class.methods[0].body.id;
        let run = |item: &Item, previous: Option<&Cache>, unchanged: &[BodyId]| {
            let mut correspondence = crate::compiler_db::syntax::Correspondence::default();
            correspondence.unchanged.extend(unchanged);
            let cache = Rc::new(Cache::revision(previous, &correspondence));
            let mut checker = TypeChecker::new();
            if let Some(previous) = previous {
                cache.reuse_body_facts(previous, &correspondence, false, |id| id);
            }
            checker.declaration_cache = Some(Rc::clone(&cache));
            transfer_ownership::ISOLATION_WALKS.set(0);
            checker.precheck_declaration(item);
            let info = checker.symbols.lookup_class("C").unwrap();
            let result = (
                info.methods["f"].isolated_body,
                cache.declarations.get(),
                transfer_ownership::ISOLATION_WALKS.get(),
            );
            (cache, result)
        };
        let (cache, result) = run(&item, None, &[]);
        assert_eq!(result, (true, 1, 2));
        let (mut cache, result) = run(&item, Some(&cache), &[ctor, method]);
        assert_eq!(result, (true, 0, 0));
        for (body, isolated, registrations) in
            [("2;", true, 0), ("other();", false, 1), ("1;", true, 1)]
        {
            let Item::Class(other) = parse(body) else {
                unreachable!()
            };
            let Item::Class(class) = &mut item else {
                unreachable!()
            };
            // Reconciliation preserves the body owner across an edit.
            class.methods[0].body.stmts = other.methods.into_iter().next().unwrap().body.stmts;
            let (next, result) = run(&item, Some(&cache), &[ctor]);
            assert_eq!(result, (isolated, registrations, 1));
            cache = next;
        }
        let Item::Class(class) = &mut item else {
            unreachable!()
        };
        class.methods[0].return_type = Type::Bool;
        let (_, result) = run(&item, Some(&cache), &[ctor, method]);
        assert_eq!(result, (true, 1, 0));
    }
}

#[cfg(test)]
mod session_tests {
    use super::*;

    fn parse(source: &str) -> Program {
        let (program, errors) =
            crate::parser::Parser::new(crate::lexer::Lexer::new(source).tokenize().unwrap())
                .parse();
        assert!(errors.is_empty(), "{errors:?}");
        program
    }

    #[test]
    fn one_shot_prechecks_preserve_phase_facts_without_encoding_replay_records() {
        for count in [1, 8, 64] {
            let source = (0..count).map(|i| format!(
                "enum E{i} {{ A(i64), B }} class C{i} {{ pub fn value(self) -> i64 {{ return 1; }} }} "
            )).collect::<String>();
            let program = parse(&source);
            let mut expected = None;
            for one_shot in [false, true] {
                let cache = Rc::new(if one_shot {
                    Cache::one_shot()
                } else {
                    Cache::default()
                });
                let mut checker = TypeChecker::new();
                checker.prechecks = Some(Rc::clone(&cache));
                checker.prepare_precheck(&program);
                ENCODED_RECORDS.set(0);
                for item in &program.items {
                    checker.precheck_declaration(item);
                    match item {
                        Item::Enum(e) => checker.cached_enum_validation(e),
                        Item::Class(c) => {
                            checker.cached_class_validation(c);
                        }
                        _ => unreachable!(),
                    }
                }
                let encodings = ENCODED_RECORDS.get();
                if one_shot {
                    assert_eq!(encodings, 0);
                    assert!(cache.records.borrow().is_empty());
                } else {
                    assert!(encodings >= count);
                }
                let observed = (
                    checker.errors,
                    serde_json::to_value(&*cache.body_facts[0].borrow()).unwrap(),
                    serde_json::to_value(&*cache.body_facts[1].borrow()).unwrap(),
                );
                if let Some(expected) = &expected {
                    assert_eq!(&observed, expected);
                } else {
                    expected = Some(observed);
                }
            }
        }
    }

    #[test]
    fn one_shot_prechecks_preserve_invalid_declarations_and_operation_isolation() {
        let invalid = parse("enum Invalid { A, A } class Broken extends Missing { }");
        let operations = parse("fn first() {} fn second() {}");
        let Item::Function(f) = &operations.items[0] else {
            unreachable!()
        };
        let mut expected = None;
        for one_shot in [false, true] {
            let cache = Rc::new(if one_shot {
                Cache::one_shot()
            } else {
                Cache::default()
            });
            let mut checker = TypeChecker::new();
            checker.prechecks = Some(Rc::clone(&cache));
            checker.prepare_precheck(&invalid);
            for item in &invalid.items {
                checker.precheck_declaration(item);
                match item {
                    Item::Enum(e) => checker.cached_enum_validation(e),
                    Item::Class(c) => {
                        checker.cached_class_validation(c);
                    }
                    _ => unreachable!(),
                }
            }
            assert!(!checker.errors.is_empty());
            let diagnostics = std::mem::take(&mut checker.errors);
            checker.prepare_precheck(&operations);
            let pending = |item: &Item| generics::Instantiation {
                item: item.clone(),
                classes: Default::default(),
                kind: match item {
                    Item::Function(_) => generics::InstanceKind::Function,
                    _ => generics::InstanceKind::Class,
                },
            };
            checker
                .generics
                .pending
                .push_back(pending(&operations.items[0]));
            checker.generics.emitted.push(operations.items[0].clone());
            checker.precheck_operation("isolation".into(), f.body.id, input(&0), |state| {
                state.generics.pending.clear();
                state.generics.emitted.clear();
                state
                    .generics
                    .pending
                    .push_back(pending(&operations.items[1]));
                state.generics.emitted.push(operations.items[1].clone());
                state.generic_error(f.span, "operation failure");
            });
            assert_eq!(checker.generics.pending.len(), 2);
            assert_eq!(checker.generics.emitted.len(), 2);
            assert_eq!(checker.errors.len(), 1);
            let observed = (
                diagnostics,
                checker.errors,
                checker.error_generation,
                serde_json::to_value(&checker.generics.pending).unwrap(),
                serde_json::to_value(&checker.generics.emitted).unwrap(),
                serde_json::to_value(&*cache.body_facts[0].borrow()).unwrap(),
                serde_json::to_value(&*cache.body_facts[1].borrow()).unwrap(),
            );
            if let Some(expected) = &expected {
                assert_eq!(&observed, expected);
            } else {
                expected = Some(observed);
            }
        }
    }

    #[test]
    fn one_shot_precheck_operations_execute_fresh_while_replay_mode_keeps_reuse() {
        let program = parse("fn operation() {}");
        let Item::Function(f) = &program.items[0] else {
            unreachable!()
        };
        for count in [1, 8, 64, 256] {
            for one_shot in [false, true] {
                let cache = Rc::new(if one_shot {
                    Cache::one_shot()
                } else {
                    Cache::default()
                });
                let mut checker = TypeChecker::new();
                checker.prechecks = Some(Rc::clone(&cache));
                let checks = Cell::new(0);
                ENCODED_RECORDS.set(0);
                for _ in 0..2 {
                    checker.prepare_precheck(&program);
                    for value in 0..count {
                        let result = checker.precheck_operation(
                            "operation".into(),
                            f.body.id,
                            input(&value),
                            |_| {
                                checks.set(checks.get() + 1);
                                value
                            },
                        );
                        assert_eq!(result, value);
                    }
                }
                assert_eq!(ENCODED_RECORDS.get(), if one_shot { 0 } else { count });
                assert_eq!(checks.get(), if one_shot { 2 * count } else { count });
                assert_eq!(
                    cache.records.borrow().len(),
                    if one_shot { 0 } else { count }
                );
            }
        }
    }

    #[test]
    fn repeated_precheck_epoch_reuses_ordered_operations() {
        let program = parse("fn first() {} fn second() {}");
        let Item::Function(f) = &program.items[0] else {
            panic!()
        };
        let mut checker = TypeChecker::new();
        checker.prechecks = Some(Rc::new(Cache::default()));
        let work = Cell::new(0);
        for _ in 0..3 {
            checker.prepare_precheck(&program);
            for value in [3, 5] {
                let result = checker.precheck_operation(
                    "same-name".into(),
                    f.body.id,
                    input(&value),
                    |_| {
                        work.set(work.get() + 1);
                        value
                    },
                );
                assert_eq!(result, value);
            }
        }
        assert_eq!(
            work.get(),
            2,
            "each duplicate operation should replay in later epochs"
        );
    }

    #[test]
    fn precheck_epoch_replaces_syntax_and_forks_only_context() {
        for count in [1, 8, 32] {
            let source: String = (0..count).map(|n| format!("fn f{n}() {{}} ")).collect();
            let program = parse(&source);
            let mut session = Session::default();
            session.prepare(json!(["module", true]), &program, true);
            assert_eq!(session.bodies.len(), count);
            for n in 0..count {
                assert_eq!(
                    session.operation_key(Some("module"), &format!("f{n}")),
                    format!("module:f{n}:occurrence:0")
                );
            }
            let fork = session.fork_context();
            assert_eq!(fork.context, session.context);
            assert!(fork.bodies.is_empty());
            assert!(fork.occurrences.is_empty());
            let replacement = parse("fn replacement() {}");
            session.prepare(json!(["other", false]), &replacement, true);
            assert_eq!(session.bodies.len(), 1);
            assert!(session.bodies.capacity() <= 8, "retained old body capacity");
            assert_eq!(session.occurrences.capacity(), 0);
            for item in &program.items {
                let Item::Function(f) = item else { panic!() };
                assert!(session.body(f.body.id).is_none());
            }
            assert_eq!(
                session.operation_key(Some("module"), "f0"),
                "module:f0:occurrence:0"
            );
            session.prepare(Value::Null, &replacement, false);
            assert!(session.bodies.is_empty());
            println!("precheck_epoch bodies={count} replaced=1 fork_body_copies=0");
        }
    }
}
