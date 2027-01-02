//! Final signature normalization, with the same dependency/restore boundary as
//! body checking. Template expansion supplies concrete instantiation declarations
//! before this pass; ABI templates only substitute their storage representation.
use super::*;
use crate::compiler_db::checks::{CheckInput, CheckKind, CheckRecord, CheckValue, SignatureState};
use crate::qualified_name::QualifiedName;
use crate::semantic::builtin_types::BuiltinTypeId as Builtin;
use crate::semantic::symbols::{FuncInfo, SymbolReadCapture};
use serde_json::{Value, json};

/// Frozen declaration inputs borrowed for fingerprinting. Observed maps and symbol
/// reads retain their existing dependency hooks; no declaration table is copied.
struct Inputs<'a> {
    symbols: &'a SymbolTable,
    resolution: &'a ResolutionContext,
    classes: &'a ObservedMap<String, std::rc::Rc<ClassDecl>>,
    parameters: &'a body::DeclaredTypeParams,
    signature_metadata: bool,
    qualified_collections: &'a ObservedSet<String>,
    missing_collections: &'a ObservedSet<String>,
}

impl Inputs<'_> {
    fn value(&self, input: &CheckInput) -> Value {
        #[cfg(test)]
        session_tests::INPUT_VALUES.with(|count| count.set(count.get() + 1));
        match input {
            CheckInput::SignatureSymbol(read) => self.symbols.symbol_value(read),
            CheckInput::SignatureType(name, file) => {
                let template = self.classes.get(name);
                let module = QualifiedName::new(&name)
                    .split_last()
                    .map(|(module, _)| module);
                let std_module = QualifiedName::new(name)
                    .split_first()
                    .and_then(|(module, _)| self.resolution.imported_std_modules.get(module));
                let collection = (Builtin::from_name(name) == Some(Builtin::Array)).then(|| {
                    json!([
                        self.resolution.array_abi_files.contains(file),
                        self.resolution.provider_template_files.contains(file),
                        self.resolution.imported_collection_types.contains(name),
                        self.resolution.imported_collection_targets.contains(name),
                    ])
                });
                let class_is_abi = self.symbols.lookup_class(name).is_some_and(|class| {
                    self.resolution
                        .array_abi_files
                        .contains(&class.declaration_span.file_id)
                });
                crate::compiler_db::syntax::semantic(&(
                    template.map(|t| (&t.type_params, &t.abi_storage, t.public(), t.span.file_id)),
                    self.parameters.contains(name),
                    &self.signature_metadata,
                    module.is_some_and(|module| {
                        self.resolution.signature_only_modules.contains(module)
                    }),
                    class_is_abi,
                    self.resolution.imported_collection_aliases.get(name),
                    std_module.map(|m| (&m.module, m.span)),
                    collection,
                ))
            }
            _ => unreachable!("non-signature input"),
        }
    }
}

/// One signature transaction and declaration-epoch fingerprints. Mutable state
/// stays private so callers cannot forget a half of begin/finish/invalidate.
#[derive(Default)]
pub(super) struct SignatureSession {
    values: std::cell::RefCell<HashMap<CheckInput, Value>>,
    reads: Option<HashMap<CheckInput, Value>>,
    array_before: Option<(bool, bool)>,
    qualified: HashSet<String>,
    normalized: HashMap<Type, Type>,
}

impl SignatureSession {
    pub(super) fn invalidate(&mut self) {
        self.values.get_mut().clear();
        self.cancel();
        self.array_before = None;
    }

    fn begin(&mut self, array_before: (bool, bool)) {
        self.reads = Some(HashMap::new());
        self.array_before = Some(array_before);
        self.qualified.clear();
        self.normalized.clear();
    }

    fn cancel(&mut self) {
        self.reads = None;
        self.qualified.clear();
        self.normalized.clear();
    }

    fn active(&self) -> bool {
        self.reads.is_some()
    }

    fn needs(&self, key: &CheckInput) -> bool {
        self.reads
            .as_ref()
            .is_some_and(|reads| !reads.contains_key(key))
    }

    fn record(&mut self, key: CheckInput, value: Value) {
        if let Some(reads) = &mut self.reads {
            reads.insert(key, value);
        }
    }

    fn normalized(&mut self, input: &Type, output: &Type) {
        if self.active() {
            self.normalized.insert(input.clone(), output.clone());
        }
    }

    fn collection(&mut self, name: &str) {
        if self.active() {
            self.qualified.insert(name.to_owned());
        }
    }

    fn finish(&mut self) -> Option<(HashMap<CheckInput, Value>, SignatureState)> {
        self.array_before = None;
        self.reads.take().map(|reads| {
            (
                reads,
                SignatureState {
                    normalized: std::mem::take(&mut self.normalized).into_iter().collect(),
                    qualified_collections: std::mem::take(&mut self.qualified),
                    missing_collections: HashSet::new(),
                },
            )
        })
    }

    fn input(&self, input: &CheckInput, context: Inputs<'_>) -> Value {
        // The RefCell is the existing read-through memo, needed by immutable
        // dependency validation. Drop its borrow before observing declarations.
        let cached = self.values.borrow().get(input).cloned();
        let value = cached.unwrap_or_else(|| {
            use sha2::{Digest, Sha256};
            let value = context.value(input);
            let value = Value::String(format!(
                "{:x}",
                crate::hex::Hex(&Sha256::digest(
                    serde_json::to_vec(&value).expect("signature dependency serialization")
                ))
            ));
            self.values
                .borrow_mut()
                .insert(input.clone(), value.clone());
            value
        });
        if matches!(input, CheckInput::SignatureType(n, _) if Builtin::from_name(n) == Some(Builtin::Array))
        {
            let (qualified, missing) = self.array_before.unwrap_or_else(|| {
                (
                    context
                        .qualified_collections
                        .contains(Builtin::Array.source_name()),
                    context
                        .missing_collections
                        .contains(Builtin::Array.source_name()),
                )
            });
            json!([value, qualified, missing])
        } else {
            value
        }
    }
}

impl TypeChecker {
    pub(super) fn record_signature_normalized(&mut self, input: &Type, output: &Type) {
        self.normalized_types.insert(input.clone(), output.clone());
        self.signatures.normalized(input, output);
    }

    pub(super) fn record_signature_collection(&mut self, name: String) {
        self.signatures.collection(&name);
        self.fully_qualified_collection_types.insert(name);
    }

    pub(super) fn signature_input(&self, input: &CheckInput) -> Value {
        self.signatures.input(
            input,
            Inputs {
                symbols: &self.symbols,
                resolution: &self.resolution,
                classes: &self.generics.classes,
                parameters: &self.local.declared_type_params,
                signature_metadata: self.signature_metadata,
                qualified_collections: &self.fully_qualified_collection_types,
                missing_collections: &self.missing_collection_imports_reported,
            },
        )
    }

    pub(super) fn record_signature_type(&mut self, ty: &Type, span: Span) {
        if !self.signatures.active() {
            return;
        }
        // Concrete user templates are expanded before the query-backed final
        // pass. A direct checker using queries during expansion must not retain
        // a result without its queued instantiations.
        if let Type::Generic(name, _) = ty
            && self
                .generics
                .classes
                .get(name)
                .is_some_and(|t| t.abi_storage.is_none())
        {
            self.signatures.cancel();
            return;
        }
        let (Type::Named(name) | Type::Generic(name, _)) = ty else {
            return;
        };
        let key = CheckInput::SignatureType(name.clone(), span.file_id);
        if self.signatures.needs(&key) {
            let value = self.signature_input(&key);
            self.signatures.record(key, value);
        }
    }

    pub(super) fn normalized_signature(&mut self, f: &FunctionDecl) -> FuncInfo {
        if let Some(cache) = self.prechecks.clone()
            && !self.symbols.journal.is_active()
        {
            let syntax = crate::compiler_db::syntax::input(&(
                &f.name,
                &f.params,
                &f.return_type,
                &f.effect_contracts,
                f.public(),
                &f.constant,
                &f.rust_bridge,
                sending_function(f),
            ));
            return self.precheck_operation(
                format!("signature:{:?}", f.body.id),
                f.body.id,
                syntax,
                |checker| {
                    cache.signatures.set(cache.signatures.get() + 1);
                    checker.normalized_signature(f)
                },
            );
        }
        let syntax = crate::compiler_db::syntax::semantic(&(
            &f.name,
            &f.params,
            &f.return_type,
            &f.effect_contracts,
            f.public(),
            &f.constant,
            &f.rust_bridge,
            sending_function(f),
        ));
        let queries = self.body_queries.clone();
        let cached = queries.as_ref().and_then(|q| {
            q.cached_check(f.body.id, CheckKind::Signature, &syntax, |key| {
                self.signature_input(key)
            })
            .ok()
            .flatten()
        });
        if let Some(CheckValue::Signature(info, diagnostics, state)) = cached {
            self.normalized_types.extend(state.normalized);
            self.fully_qualified_collection_types
                .extend(state.qualified_collections);
            self.missing_collection_imports_reported
                .extend(state.missing_collections);
            for diagnostic in diagnostics {
                self.push(diagnostic);
            }
            return *info;
        }
        if let Some(q) = &queries {
            q.signature_checks.set(q.signature_checks.get() + 1);
            self.signatures.begin((
                self.fully_qualified_collection_types
                    .contains(Builtin::Array.source_name()),
                self.missing_collection_imports_reported
                    .contains(Builtin::Array.source_name()),
            ));
        }
        let missing_before = self.missing_collection_imports_reported.clone();
        let capture = queries.as_ref().map(|_| self.symbols.reads.begin());
        let start = self.errors.len();
        // Both views of a parameter share one normalization and diagnostic.
        let mut param_infos = self.normalize_param_infos(&f.params);
        let mut return_type = self.normalize_type(
            &f.return_type,
            f.return_type_span.as_deref().copied().unwrap_or(f.span),
        );
        // An unresolved array already has a diagnostic. Preserve that
        // information for both callers and the body instead of treating
        // the recovery value as an ordinary void parameter or result.
        let recover = |source: &Type, normalized: &mut Type| {
            if *normalized == Type::Void
                && let Type::Named(name) = source
                && self
                    .imported_collection_aliases
                    .get(name)
                    .is_some_and(|item| item == "Array")
            {
                *normalized = Self::error_type();
            }
        };
        recover(&f.return_type, &mut return_type);
        let params = f
            .params
            .iter()
            .zip(&mut param_infos)
            .map(|(p, info)| {
                recover(&p.ty, &mut info.ty);
                info.ty.clone()
            })
            .collect();
        let effect_contracts = self.resolve_interaction_contracts(&f.effect_contracts, &f.params);
        let info = FuncInfo {
            effect_contracts,
            pure: f
                .effect_contracts
                .iter()
                .any(|a| a.kind == crate::parser::ast::EffectContractKind::Pure),
            native: f
                .rust_bridge
                .as_deref()
                .and_then(crate::semantic::symbols::NativeFunction::from_bridge),
            foreign: f
                .rust_bridge
                .as_ref()
                .is_some_and(|bridge| !bridge.assumes_no_block()),
            sending: sending_function(f),
            param_infos,
            params,
            return_type,
            public: f.public(),
            declaration_span: f.span,
            module_path: None,
            constant: f.constant.clone(),
            bounds: Vec::new(),
        };
        let symbols = capture.map(SymbolReadCapture::finish).unwrap_or_default();
        if let Some((mut reads, mut state)) = self.signatures.finish()
            && let Some(q) = &queries
        {
            for read in symbols {
                let key = CheckInput::SignatureSymbol(read);
                let value = self.signature_input(&key);
                reads.insert(key, value);
            }
            q.store_check(
                f.body.id,
                CheckKind::Signature,
                CheckRecord {
                    syntax: std::rc::Rc::new(syntax),
                    inputs: reads.into_iter().collect(),
                    value: CheckValue::Signature(
                        Box::new(info.clone()),
                        self.errors[start..].to_vec(),
                        {
                            state.missing_collections = self
                                .missing_collection_imports_reported
                                .difference(&missing_before)
                                .cloned()
                                .collect();
                            state
                        },
                    ),
                },
            );
        }
        info
    }
}

/// `@sending fn`: every call result is a fresh value owned by the caller.
pub(super) fn sending_function(f: &FunctionDecl) -> bool {
    f.effect_contracts
        .iter()
        .any(|c| c.kind == crate::parser::ast::EffectContractKind::Sending)
}

#[cfg(test)]
mod session_tests {
    use super::*;
    thread_local! {
        pub(super) static INPUT_VALUES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn signature_transaction_cancel_finish_and_invalidate_isolate_outputs() {
        let mut session = SignatureSession::default();
        let key = CheckInput::SignatureType("T".into(), crate::diagnostics::FileId(0));
        session.begin((true, false));
        session.record(key.clone(), json!(1));
        session.normalized(&Type::Named("T".into()), &Type::I64);
        session.collection("Array");
        session.cancel();
        assert!(session.finish().is_none());
        session.begin((false, true));
        assert!(session.needs(&key));
        let (reads, outputs) = session.finish().unwrap();
        assert!(reads.is_empty());
        assert!(outputs.normalized.is_empty());
        assert!(outputs.qualified_collections.is_empty());
        assert!(session.array_before.is_none());
        session.begin((true, true));
        session.record(key, json!(2));
        session.invalidate();
        assert!(session.finish().is_none());
    }

    #[test]
    fn signature_fingerprints_share_epoch_work_and_keep_array_visibility_live() {
        for count in [1, 8, 32] {
            let mut checker = TypeChecker::new();
            INPUT_VALUES.with(|work| work.set(0));
            for _ in 0..count {
                for n in 0..count {
                    let key = CheckInput::SignatureType(
                        format!("Type{n}"),
                        crate::diagnostics::FileId(0),
                    );
                    checker.signature_input(&key);
                }
            }
            assert_eq!(INPUT_VALUES.with(|work| work.get()), count);
            assert_eq!(checker.signatures.values.borrow().len(), count);
            checker.signatures.invalidate();
            for n in 0..count {
                checker.signature_input(&CheckInput::SignatureType(
                    format!("Type{n}"),
                    crate::diagnostics::FileId(0),
                ));
            }
            assert_eq!(INPUT_VALUES.with(|work| work.get()), count * 2);
            println!(
                "signature_epoch inputs={count} requests={} fingerprints={} retained={}",
                count * count + count,
                count * 2,
                checker.signatures.values.borrow().len()
            );
        }
        let mut checker = TypeChecker::new();
        let array = CheckInput::SignatureType("Array".into(), crate::diagnostics::FileId(0));
        let before = checker.signature_input(&array);
        checker
            .fully_qualified_collection_types
            .insert("Array".into());
        let after = checker.signature_input(&array);
        assert_eq!(before[0], after[0]);
        assert_ne!(before, after);
        checker.signatures.begin((false, false));
        assert_eq!(checker.signature_input(&array), before);
        checker.signatures.finish();
        assert_eq!(checker.signature_input(&array), after);
    }

    #[test]
    fn signature_input_keeps_observed_declaration_reads() {
        let checker = TypeChecker::new();
        let capture = checker.symbols.journal.begin();
        checker.signature_input(&CheckInput::SignatureType(
            "Array".into(),
            crate::diagnostics::FileId(0),
        ));
        let observed = capture.finish();
        for field in [
            "resolution.array_abi_files",
            "resolution.provider_template_files",
            "resolution.imported_collection_types",
            "resolution.imported_collection_targets",
        ] {
            assert!(
                observed.reads.keys().any(|key| key.field == field),
                "{field}"
            );
        }
    }
}
