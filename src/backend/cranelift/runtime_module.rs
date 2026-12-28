//! Shared runtime import policy for the statically linked executable backend.
use cranelift_codegen::ir::{FuncRef, Function, Signature};
use cranelift_module::{
    DataDescription, DataId, FuncId, Linkage, Module, ModuleRelocTarget, ModuleResult,
};
use cranelift_object::{ObjectBuilder, ObjectModule, ObjectProduct};
use std::ops::{Deref, DerefMut};
use target_lexicon::{
    Aarch64Architecture, Architecture, BinaryFormat, Environment, OperatingSystem, Triple,
};

/// Keep the inner module private: all lowering paths must use the same FuncRef
/// construction policy. Runtime membership is indexed by FuncId, not searched
/// by symbol name at every call site.
pub(super) struct RuntimeObjectModule {
    inner: ObjectModule,
    cache: super::function_cache::FunctionCache,
    runtime: Vec<bool>,
    direct: bool,
    preserving_poll: Option<FuncId>,
    preserving_calls: std::collections::HashMap<(FuncId, bool, Option<i64>), FuncId>,
    pub(super) debug: Option<super::debug_info::DebugInfo>,
    /// Native-callable task adapters are needed only by a spawn or an erased
    /// callable slot. Keep their IR until all code/data references are known.
    optional: std::collections::HashMap<FuncId, Function>,
    required: Vec<bool>,
    pending: Vec<FuncId>,
    optional_declarations: std::collections::HashSet<FuncId>,
}

/// These native executable link paths statically link the runtime archive.
/// x86-64 uses signed rel32; AArch64 uses CALL26 with linker veneers where
/// supported. The final linker must diagnose an unrepresentable displacement;
/// this is the same bounded-image contract as direct generated-function calls.
/// Do not extend this allowlist to arbitrary dynamic/import-library targets.
pub fn supports_direct_runtime_calls(triple: &Triple) -> bool {
    let architecture = matches!(
        triple.architecture,
        Architecture::X86_64 | Architecture::Aarch64(Aarch64Architecture::Aarch64)
    );
    architecture
        && matches!(
            (
                triple.operating_system,
                triple.binary_format,
                triple.environment
            ),
            (
                OperatingSystem::Linux,
                BinaryFormat::Elf,
                Environment::Gnu | Environment::Musl
            ) | (
                OperatingSystem::Darwin(_) | OperatingSystem::MacOSX(_),
                BinaryFormat::Macho,
                _
            ) | (
                OperatingSystem::Windows,
                BinaryFormat::Coff,
                Environment::Msvc
            )
        )
}

impl RuntimeObjectModule {
    pub(super) fn new(builder: ObjectBuilder, static_runtime: bool) -> Self {
        let inner = ObjectModule::new(builder);
        let direct = static_runtime && supports_direct_runtime_calls(inner.isa().triple());
        Self {
            inner,
            cache: Default::default(),
            runtime: Vec::new(),
            direct,
            preserving_poll: None,
            preserving_calls: Default::default(),
            debug: None,
            optional: Default::default(),
            required: Vec::new(),
            pending: Vec::new(),
            optional_declarations: Default::default(),
        }
    }

    /// Only the ABI-table declaration loop registers runtime imports here.
    pub(super) fn declare_runtime_function(
        &mut self,
        name: &str,
        signature: &Signature,
    ) -> ModuleResult<FuncId> {
        let id = self
            .inner
            .declare_function(name, Linkage::Import, signature)?;
        let index = id.as_u32() as usize;
        if self.runtime.len() <= index {
            self.runtime.resize(index + 1, false);
        }
        self.runtime[index] = true;
        Ok(id)
    }

    /// One cold adapter per object. No parameter or return register is
    /// clobbered: the result travels through context-owned scratch. Nested
    /// runtime drives finish before the outer result is stored, so they cannot
    /// overwrite the result between this store and its caller's immediate read.
    pub(super) fn preserving_poll(&mut self, runtime: FuncId) -> ModuleResult<FuncId> {
        use cranelift_codegen::ir::{InstBuilder, MemFlagsData, UserFuncName};
        use cranelift_codegen::isa::CallConv;
        use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
        if let Some(id) = self.preserving_poll {
            return Ok(id);
        }
        let mut signature = self.inner.make_signature();
        signature.call_conv = CallConv::PreserveAll;
        let id = self.declare_optional_function("__willow_preserving_sync_poll", &signature)?;
        let mut function =
            Function::with_name_signature(UserFuncName::user(0, id.as_u32()), signature);
        let runtime = self.inner.declare_func_in_func(runtime, &mut function);
        function.dfg.ext_funcs[runtime].colocated = self.direct;
        let mut context = FunctionBuilderContext::new();
        let mut builder = FunctionBuilder::new(&mut function, &mut context);
        let entry = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.switch_to_block(entry);
        let call = builder.ins().call(runtime, &[]);
        let cancelled = builder.inst_results(call)[0];
        let context = builder
            .ins()
            .get_pinned_reg(self.inner.target_config().pointer_type());
        builder.ins().store(
            MemFlagsData::trusted(),
            cancelled,
            context,
            willow_abi::generated_context::SYNC_RESULT_OFFSET,
        );
        builder.ins().return_(&[]);
        builder.seal_all_blocks();
        builder.finalize(self.inner.target_config());
        self.optional.insert(id, function);
        self.preserving_poll = Some(id);
        Ok(id)
    }

    /// Shared cold adapter; allocation obtains its leading TLAB argument from
    /// the active context. All other arguments and results use task scratch.
    pub(super) fn preserving_alloc(&mut self, runtime: FuncId) -> ModuleResult<FuncId> {
        self.preserving_runtime_inner(runtime, true, None)
    }

    pub(super) fn preserving_runtime(&mut self, runtime: FuncId) -> ModuleResult<FuncId> {
        self.preserving_runtime_inner(runtime, false, None)
    }

    /// Embed a barrier's destination contract in the shared adapter, so a
    /// cold-only constant does not occupy a register in its caller's loop.
    pub(super) fn preserving_runtime_constant_last(
        &mut self,
        runtime: FuncId,
        constant: i64,
    ) -> ModuleResult<FuncId> {
        self.preserving_runtime_inner(runtime, false, Some(constant))
    }

    fn preserving_runtime_inner(
        &mut self,
        runtime: FuncId,
        tlab: bool,
        constant: Option<i64>,
    ) -> ModuleResult<FuncId> {
        use cranelift_codegen::ir::{InstBuilder, MemFlagsData, UserFuncName};
        use cranelift_codegen::isa::CallConv;
        use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
        if let Some(&id) = self.preserving_calls.get(&(runtime, tlab, constant)) {
            return Ok(id);
        }
        let native = self
            .inner
            .declarations()
            .get_function_decl(runtime)
            .signature
            .clone();
        assert!(native.params.len() <= 5 && native.returns.len() <= 1);
        assert!(
            constant.is_none()
                || (!tlab
                    && native
                        .params
                        .last()
                        .is_some_and(|p| p.value_type == cranelift_codegen::ir::types::I64))
        );
        assert!(
            native
                .params
                .iter()
                .chain(&native.returns)
                .all(|p| p.value_type.bytes() <= 8)
        );
        let mut signature = self.inner.make_signature();
        signature.call_conv = CallConv::PreserveAll;
        let suffix = constant.map_or_else(String::new, |value| format!("_c{:x}", value as u64));
        let id = self.declare_optional_function(
            &format!(
                "__willow_preserving_runtime_{}_{}{suffix}",
                runtime.as_u32(),
                u8::from(tlab)
            ),
            &signature,
        )?;
        let mut function =
            Function::with_name_signature(UserFuncName::user(0, id.as_u32()), signature);
        let runtime_ref = self.inner.declare_func_in_func(runtime, &mut function);
        function.dfg.ext_funcs[runtime_ref].colocated = self.direct;
        let mut context = FunctionBuilderContext::new();
        let mut builder = FunctionBuilder::new(&mut function, &mut context);
        let entry = builder.create_block();
        builder.switch_to_block(entry);
        let context = builder
            .ins()
            .get_pinned_reg(self.inner.target_config().pointer_type());
        let args: Vec<_> = native
            .params
            .iter()
            .enumerate()
            .map(|(i, param)| {
                if i + 1 == native.params.len()
                    && let Some(value) = constant
                {
                    return builder.ins().iconst(param.value_type, value);
                }
                let offset = if tlab && i == 0 {
                    willow_abi::generated_context::TLAB_OFFSET
                } else {
                    willow_abi::generated_context::ALLOC_SCRATCH_OFFSET
                        + (i - usize::from(tlab)) as i32 * 8
                };
                builder
                    .ins()
                    .load(param.value_type, MemFlagsData::trusted(), context, offset)
            })
            .collect();
        let call = builder.ins().call(runtime_ref, &args);
        if let Some(&result) = builder.inst_results(call).first() {
            builder.ins().store(
                MemFlagsData::trusted(),
                result,
                context,
                willow_abi::generated_context::ALLOC_SCRATCH_OFFSET,
            );
        }
        builder.ins().return_(&[]);
        builder.seal_all_blocks();
        builder.finalize(self.inner.target_config());
        self.optional.insert(id, function);
        self.preserving_calls.insert((runtime, tlab, constant), id);
        if *crate::diagnostic_settings::PANIC_DEPTH_LOAD_LOG {
            let adapter = self
                .inner
                .declarations()
                .get_function_decl(id)
                .name
                .as_deref()
                .expect("adapter name");
            let target = self
                .inner
                .declarations()
                .get_function_decl(runtime)
                .name
                .as_deref()
                .expect("runtime name");
            eprintln!(
                "[runtime-adapter]{}",
                serde_json::to_string(&(adapter, target)).expect("adapter names")
            );
        }
        Ok(id)
    }

    pub(super) fn declare_func_in_func(&mut self, id: FuncId, function: &mut Function) -> FuncRef {
        let reference = self.inner.declare_func_in_func(id, function);
        if self.optional_declarations.contains(&id)
            || (self.direct
                && self
                    .runtime
                    .get(id.as_u32() as usize)
                    .copied()
                    .unwrap_or(false))
        {
            function.dfg.ext_funcs[reference].colocated = true;
        }
        reference
    }

    pub(super) fn declare_optional_function(
        &mut self,
        name: &str,
        signature: &Signature,
    ) -> ModuleResult<FuncId> {
        // An unused declaration must not require a definition. A reachable
        // adapter is upgraded to local linkage before it is emitted.
        let id = self
            .inner
            .declare_function(name, Linkage::Import, signature)?;
        self.optional_declarations.insert(id);
        Ok(id)
    }

    fn require_function(&mut self, id: FuncId) {
        let index = id.as_u32() as usize;
        if self.required.len() <= index {
            self.required.resize(index + 1, false);
        }
        if !std::mem::replace(&mut self.required[index], true) {
            self.pending.push(id);
        }
    }

    fn require_callees(&mut self, function: &Function) {
        for name in function.params.user_named_funcs().values() {
            if name.namespace == 0 {
                self.require_function(FuncId::from_u32(name.index));
            }
        }
    }

    pub(super) fn define_function(
        &mut self,
        id: FuncId,
        context: &mut cranelift_codegen::Context,
    ) -> ModuleResult<()> {
        self.require_callees(&context.func);
        if let Some(debug) = &self.debug {
            debug.instrument(&mut context.func);
        }
        if let Some(mut slot) = self.cache.slot() {
            let (_, reused) =
                context.compile_with_cache(self.inner.isa(), &mut slot, &mut Default::default())?;
            let compiled = context
                .compiled_code()
                .expect("compiled or restored function");
            let alignment = compiled.buffer.alignment as u64;
            let relocs: Vec<_> = compiled
                .buffer
                .relocs()
                .iter()
                .map(|reloc| {
                    cranelift_module::ModuleReloc::from_mach_reloc(reloc, &context.func, id)
                })
                .collect();
            // ObjectBuilder's automatic unwind writer is not enabled here.
            // Willow's DebugInfo collector below reads the restored CompiledCode,
            // including unwind, value-label and source-location metadata.
            self.inner
                .define_function_bytes(id, alignment, compiled.buffer.data(), &relocs)?;
            self.cache.record(reused, &slot);
            if crate::diagnostic_settings::QUERY_LOG.text() {
                eprintln!(
                    "[codegen-cache-function] reused={reused} symbol={:?}",
                    self.inner.declarations().get_function_decl(id).name,
                );
            }
        } else {
            self.inner.define_function(id, context)?;
            self.cache.record_uncached();
        }
        if *crate::diagnostic_settings::PANIC_DEPTH_LOAD_LOG {
            super::call_audit::log_calls(&self.inner, id, &context.func);
        }
        if let Some(debug) = &mut self.debug {
            debug
                .collect(id, context, self.inner.isa())
                .map_err(cranelift_module::ModuleError::Backend)?;
        }
        Ok(())
    }

    pub(super) fn define_data(&mut self, id: DataId, data: &DataDescription) -> ModuleResult<()> {
        for &(_, reference) in &data.function_relocs {
            if let ModuleRelocTarget::User {
                namespace: 0,
                index,
            } = data.function_decls[reference]
            {
                self.require_function(FuncId::from_u32(index));
            }
        }
        self.inner.define_data(id, data)
    }

    pub(super) fn defer_function(&mut self, id: FuncId, context: &mut cranelift_codegen::Context) {
        assert!(self.optional_declarations.contains(&id));
        let function = std::mem::replace(&mut context.func, Function::new());
        assert!(
            self.optional.insert(id, function).is_none(),
            "duplicate optional entry"
        );
        self.inner.clear_context(context);
    }

    /// Each required entry and each of its imports is visited once. Unused
    /// adapters never reach machine-code generation or add runtime relocations.
    pub(super) fn finish_optional_functions(&mut self) -> ModuleResult<()> {
        while let Some(id) = self.pending.pop() {
            if let Some(function) = self.optional.remove(&id) {
                self.require_callees(&function);
                let declaration = self.inner.declarations().get_function_decl(id);
                let name = declaration.name.clone().expect("named adapter");
                self.inner
                    .declare_function(&name, Linkage::Local, &function.signature)?;
                let mut context = self.inner.make_context();
                context.func = function;
                self.define_function(id, &mut context)?;
            }
        }
        self.optional.clear();
        Ok(())
    }

    pub(super) fn configure_cache(&mut self, root: Option<std::path::PathBuf>) {
        self.cache = super::function_cache::FunctionCache::new(root);
    }

    pub(super) fn enable_debug_info(&mut self, enabled: bool) {
        self.debug = enabled.then(super::debug_info::DebugInfo::default);
    }

    pub(super) fn finish_with_debug(mut self) -> anyhow::Result<ObjectProduct> {
        let debug = self.debug.take();
        let mut product = self.finish();
        if let Some(debug) = debug {
            debug.write(&mut product)?;
        }
        Ok(product)
    }

    pub(super) fn finish(self) -> ObjectProduct {
        self.cache.finish();
        let mut product = self.inner.finish();
        if product.object.format() == object::BinaryFormat::Coff {
            // COFF linkers resolve even unreferenced external declarations.
            // The object writer cannot remove symbols, so turn unreachable
            // adapters into local absolute symbols without code or relocations.
            // Required adapters and genuine external imports stay untouched.
            for id in self.optional_declarations {
                if !self
                    .required
                    .get(id.as_u32() as usize)
                    .copied()
                    .unwrap_or(false)
                {
                    let symbol = product.function_symbol(id);
                    let symbol = product.object.symbol_mut(symbol);
                    if symbol.section == object::write::SymbolSection::Undefined {
                        symbol.section = object::write::SymbolSection::Absolute;
                        symbol.scope = object::SymbolScope::Compilation;
                    }
                }
            }
        }
        product
    }
}

impl Deref for RuntimeObjectModule {
    type Target = ObjectModule;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}
impl DerefMut for RuntimeObjectModule {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cranelift_codegen::settings;

    #[test]
    fn optional_entries_keep_only_reachable_code_and_scale_linearly() {
        use cranelift_codegen::ir::{InstBuilder, UserFuncName};
        use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
        use object::{Object, ObjectSymbol};

        let targets = if cfg!(target_arch = "aarch64") {
            [
                "aarch64-unknown-linux-gnu",
                "aarch64-pc-windows-msvc",
                "aarch64-apple-darwin",
            ]
        } else {
            [
                "x86_64-unknown-linux-gnu",
                "x86_64-pc-windows-msvc",
                "x86_64-apple-darwin",
            ]
        };
        for target in targets {
            for count in [1, 8, 64, 256] {
                for data_root in [false, true] {
                    let isa = cranelift_codegen::isa::lookup(target.parse().unwrap())
                        .unwrap()
                        .finish(settings::Flags::new(settings::builder()))
                        .unwrap();
                    let mut module = RuntimeObjectModule::new(
                        ObjectBuilder::new(
                            isa,
                            "optional_entries",
                            cranelift_module::default_libcall_names(),
                        )
                        .unwrap(),
                        true,
                    );
                    let signature = module.make_signature();
                    module
                        .declare_function("external_import", Linkage::Import, &signature)
                        .unwrap();
                    let missing = module
                        .declare_optional_function("missing_adapter", &signature)
                        .unwrap();
                    let live: Vec<_> = (0..count)
                        .map(|i| {
                            module
                                .declare_optional_function(&format!("live{i}"), &signature)
                                .unwrap()
                        })
                        .collect();
                    let dead: Vec<_> = (0..count)
                        .map(|i| {
                            module
                                .declare_optional_function(&format!("dead{i}"), &signature)
                                .unwrap()
                        })
                        .collect();
                    let root = module
                        .declare_function("root", Linkage::Export, &signature)
                        .unwrap();
                    // Both graphs are cyclic. Only the rooted cycle may be emitted;
                    // duplicate fan-out edges must not schedule a body twice.
                    for group in [&live, &dead] {
                        for (i, &id) in group.iter().enumerate() {
                            let mut context = module.make_context();
                            context.func.signature = signature.clone();
                            context.func.name = UserFuncName::user(0, id.as_u32());
                            let next = module
                                .declare_func_in_func(group[(i + 1) % count], &mut context.func);
                            let mut builder_context = FunctionBuilderContext::new();
                            let mut builder =
                                FunctionBuilder::new(&mut context.func, &mut builder_context);
                            let block = builder.create_block();
                            builder.switch_to_block(block);
                            builder.ins().call(next, &[]);
                            builder.ins().call(next, &[]);
                            builder.ins().return_(&[]);
                            builder.seal_all_blocks();
                            builder.finalize(module.target_config());
                            module.defer_function(id, &mut context);
                        }
                    }
                    let mut context = module.make_context();
                    context.func.signature = signature;
                    context.func.name = UserFuncName::user(0, root.as_u32());
                    let target = (!data_root)
                        .then(|| module.declare_func_in_func(live[0], &mut context.func));
                    let missing = module.declare_func_in_func(missing, &mut context.func);
                    let mut builder_context = FunctionBuilderContext::new();
                    let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
                    let block = builder.create_block();
                    builder.switch_to_block(block);
                    builder.ins().call(missing, &[]);
                    if let Some(target) = target {
                        builder.ins().call(target, &[]);
                    }
                    builder.ins().return_(&[]);
                    builder.seal_all_blocks();
                    builder.finalize(module.target_config());
                    module.define_function(root, &mut context).unwrap();
                    if data_root {
                        let id = module
                            .declare_data("slot", Linkage::Export, false, false)
                            .unwrap();
                        let mut data = DataDescription::new();
                        data.define_zeroinit(8);
                        let target = module.declare_func_in_data(live[0], &mut data);
                        data.write_function_addr(0, target);
                        module.define_data(id, &data).unwrap();
                    }
                    module.finish_optional_functions().unwrap();
                    assert_eq!(
                        module.required.iter().filter(|&&required| required).count(),
                        count + 1
                    );
                    let bytes = module.finish().emit().unwrap();
                    let object = object::File::parse(bytes.as_slice()).unwrap();
                    if object.format() == object::BinaryFormat::Coff {
                        for name in ["external_import", "missing_adapter"] {
                            assert!(
                                object
                                    .symbols()
                                    .any(|symbol| symbol.name().ok() == Some(name)
                                        && symbol.is_undefined()),
                                "real imports and required missing adapters must remain unresolved"
                            );
                        }
                        assert!(
                            object.symbols().all(|symbol| {
                                !symbol.name().unwrap_or("").starts_with("dead")
                                    || !symbol.is_undefined()
                            }),
                            "COFF must not require unused adapters"
                        );
                    }
                    let names: Vec<_> = object
                        .symbols()
                        .filter(|s| s.is_definition())
                        .filter_map(|s| s.name().ok())
                        .map(|name| name.strip_prefix('_').unwrap_or(name))
                        .collect();
                    assert_eq!(
                        names.iter().filter(|name| name.starts_with("live")).count(),
                        count
                    );
                    assert_eq!(
                        names.iter().filter(|name| name.starts_with("dead")).count(),
                        0
                    );
                }
            }
        }
    }

    #[test]
    fn preserving_poll_adapter_has_no_register_arguments_and_is_shared() {
        use cranelift_codegen::ir::{AbiParam, InstBuilder, UserFuncName, types};
        use cranelift_codegen::settings::Configurable;
        use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
        use object::{Object, ObjectSymbol};
        let targets = if cfg!(target_arch = "aarch64") {
            ["aarch64-unknown-linux-gnu", "aarch64-apple-darwin"]
        } else {
            ["x86_64-unknown-linux-gnu", "x86_64-pc-windows-msvc"]
        };
        for target in targets {
            let mut flags = settings::builder();
            flags.set("enable_pinned_reg", "true").unwrap();
            let isa = cranelift_codegen::isa::lookup(target.parse().unwrap())
                .unwrap()
                .finish(settings::Flags::new(flags))
                .unwrap();
            let mut module = RuntimeObjectModule::new(
                ObjectBuilder::new(
                    isa,
                    "preserving_poll",
                    cranelift_module::default_libcall_names(),
                )
                .unwrap(),
                true,
            );
            let mut runtime_sig = module.make_signature();
            runtime_sig.returns.push(AbiParam::new(types::I32));
            let runtime = module
                .declare_runtime_function("runtime_poll_probe", &runtime_sig)
                .unwrap();
            let adapter = module.preserving_poll(runtime).unwrap();
            assert_eq!(adapter, module.preserving_poll(runtime).unwrap());
            let adapter_sig = &module.optional[&adapter].signature;
            assert!(adapter_sig.params.is_empty() && adapter_sig.returns.is_empty());
            for n in 0..4 {
                let mut signature = module.make_signature();
                signature.params.push(AbiParam::new(types::F64));
                signature.returns.push(AbiParam::new(types::F64));
                let caller = module
                    .declare_function(&format!("caller_{n}"), Linkage::Export, &signature)
                    .unwrap();
                let mut context = module.make_context();
                context.func.signature = signature;
                context.func.name = UserFuncName::user(0, caller.as_u32());
                let reference = module.declare_func_in_func(adapter, &mut context.func);
                let mut builder_context = FunctionBuilderContext::new();
                let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
                let block = builder.create_block();
                builder.append_block_params_for_function_params(block);
                builder.switch_to_block(block);
                let input = builder.block_params(block)[0];
                builder.ins().call(reference, &[]);
                let value = builder.ins().fadd(input, input);
                builder.ins().return_(&[value]);
                builder.seal_all_blocks();
                builder.finalize(module.target_config());
                module.define_function(caller, &mut context).unwrap();
            }
            module.finish_optional_functions().unwrap();
            let bytes = module.finish().emit().unwrap();
            let file = object::File::parse(bytes.as_slice()).unwrap();
            assert_eq!(
                file.symbols()
                    .filter(|s| s.is_definition()
                        && s.name()
                            .is_ok_and(|n| n.ends_with("__willow_preserving_sync_poll")))
                    .count(),
                1
            );
        }
    }

    #[test]
    fn runtime_target_policy() {
        for target in [
            "x86_64-unknown-linux-gnu",
            "aarch64-unknown-linux-gnu",
            "x86_64-unknown-linux-musl",
            "aarch64-unknown-linux-musl",
            "x86_64-apple-darwin",
            "aarch64-apple-darwin",
            "x86_64-pc-windows-msvc",
            "aarch64-pc-windows-msvc",
        ] {
            assert!(
                supports_direct_runtime_calls(&target.parse().unwrap()),
                "{target}"
            );
        }
        for target in [
            "x86_64-pc-windows-gnu",
            "x86_64-unknown-freebsd",
            "riscv64gc-unknown-linux-gnu",
            "s390x-unknown-linux-gnu",
            "i686-unknown-linux-gnu",
            "aarch64_be-unknown-linux-gnu",
            "aarch64-apple-ios",
            "x86_64-unknown-none",
        ] {
            assert!(
                !supports_direct_runtime_calls(&target.parse().unwrap()),
                "{target}"
            );
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn fallback_targets_emit_absolute_import_relocations() {
        use cranelift_codegen::ir::{InstBuilder, UserFuncName};
        use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
        use object::{Object, ObjectSection, ObjectSymbol, RelocationTarget};
        for (target, expected) in [
            (
                "x86_64-pc-windows-gnu",
                object::RelocationFlags::Coff {
                    typ: object::pe::IMAGE_REL_AMD64_ADDR64,
                },
            ),
            (
                "x86_64-unknown-freebsd",
                object::RelocationFlags::Elf {
                    r_type: object::elf::R_X86_64_64,
                },
            ),
        ] {
            let isa = cranelift_codegen::isa::lookup(target.parse().unwrap())
                .unwrap()
                .finish(settings::Flags::new(settings::builder()))
                .unwrap();
            let mut module = RuntimeObjectModule::new(
                ObjectBuilder::new(
                    isa,
                    "fallback_target",
                    cranelift_module::default_libcall_names(),
                )
                .unwrap(),
                true,
            );
            assert!(!module.direct, "{target}");
            let signature = module.make_signature();
            let runtime = module
                .declare_runtime_function("runtime_probe", &signature)
                .unwrap();
            let caller = module
                .declare_function("caller", Linkage::Export, &signature)
                .unwrap();
            let mut context = module.make_context();
            context.func.signature = signature;
            context.func.name = UserFuncName::user(0, caller.as_u32());
            let reference = module.declare_func_in_func(runtime, &mut context.func);
            assert!(!context.func.dfg.ext_funcs[reference].colocated);
            let mut builder_context = FunctionBuilderContext::new();
            let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
            let block = builder.create_block();
            builder.switch_to_block(block);
            builder.ins().call(reference, &[]);
            builder.ins().return_(&[]);
            builder.seal_all_blocks();
            builder.finalize(module.target_config());
            module.define_function(caller, &mut context).unwrap();
            let bytes = module.finish().emit().unwrap();
            let file = object::File::parse(bytes.as_slice()).unwrap();
            let mut count = 0;
            for section in file.sections() {
                for (_, relocation) in section.relocations() {
                    if let RelocationTarget::Symbol(index) = relocation.target()
                        && file.symbol_by_index(index).unwrap().name().unwrap() == "runtime_probe"
                    {
                        assert_eq!(relocation.flags(), expected, "{target}");
                        count += 1;
                    }
                }
            }
            assert_eq!(count, 1, "{target}");
        }
    }

    #[test]
    fn preserving_runtime_adapters_share_code_and_compile_for_native_abis() {
        use cranelift_codegen::ir::{AbiParam, InstBuilder, UserFuncName, types};
        use cranelift_codegen::settings::Configurable;
        use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
        let targets = if cfg!(target_arch = "aarch64") {
            ["aarch64-unknown-linux-gnu", "aarch64-apple-darwin"]
        } else {
            ["x86_64-unknown-linux-gnu", "x86_64-pc-windows-msvc"]
        };
        for target in targets {
            let mut flags = settings::builder();
            flags.set("enable_pinned_reg", "true").unwrap();
            let isa = cranelift_codegen::isa::lookup(target.parse().unwrap())
                .unwrap()
                .finish(settings::Flags::new(flags))
                .unwrap();
            let mut module = RuntimeObjectModule::new(
                ObjectBuilder::new(
                    isa,
                    "cold_runtime_adapters",
                    cranelift_module::default_libcall_names(),
                )
                .unwrap(),
                true,
            );
            let mut adapters = std::collections::HashSet::new();
            for (name, arguments, tlab, constant) in [
                ("allocate_probe", 5, true, None),
                ("literal_probe", 2, false, None),
                ("barrier_probe", 5, false, None),
                (
                    "barrier_probe",
                    5,
                    false,
                    Some(1 | willow_abi::GC_STORE_OWNER_HAS_HEADER),
                ),
                (
                    "barrier_probe",
                    5,
                    false,
                    Some(2 | willow_abi::GC_STORE_OWNER_HAS_HEADER),
                ),
            ] {
                let mut signature = module.make_signature();
                signature
                    .params
                    .extend(vec![AbiParam::new(types::I64); arguments]);
                signature.returns.push(AbiParam::new(types::I64));
                let runtime = module.declare_runtime_function(name, &signature).unwrap();
                let adapter = module
                    .preserving_runtime_inner(runtime, tlab, constant)
                    .unwrap();
                assert!(
                    adapters.insert(adapter),
                    "distinct argument contracts must not alias"
                );
                let body = &module.optional[&adapter];
                assert!(body.signature.params.is_empty() && body.signature.returns.is_empty());
                let instructions: usize = body
                    .layout
                    .blocks()
                    .map(|b| body.layout.block_insts(b).count())
                    .sum();
                assert_eq!(instructions, arguments + 4);
                if let Some(value) = constant {
                    assert!(body.layout.blocks().flat_map(|b| body.layout.block_insts(b)).any(|inst| matches!(body.dfg.insts[inst], cranelift_codegen::ir::InstructionData::UnaryImm { opcode: cranelift_codegen::ir::Opcode::Iconst, imm } if i64::from(imm) == value)));
                }
                for sites in [1, 16, 256] {
                    for _ in 0..sites {
                        assert_eq!(
                            module
                                .preserving_runtime_inner(runtime, tlab, constant)
                                .unwrap(),
                            adapter
                        );
                    }
                    eprintln!(
                        "target={target} runtime={name} constant={constant:?} sites={sites} adapters=1 instructions={instructions}"
                    );
                }
                let signature = module.make_signature();
                let caller = module
                    .declare_function(
                        &format!(
                            "caller_{name}_{}",
                            constant.map_or_else(String::new, |v| format!("{v:x}"))
                        ),
                        Linkage::Export,
                        &signature,
                    )
                    .unwrap();
                let mut context = module.make_context();
                context.func.signature = signature;
                context.func.name = UserFuncName::user(0, caller.as_u32());
                let reference = module.declare_func_in_func(adapter, &mut context.func);
                let mut frontend = FunctionBuilderContext::new();
                let mut builder = FunctionBuilder::new(&mut context.func, &mut frontend);
                let entry = builder.create_block();
                builder.switch_to_block(entry);
                builder.ins().call(reference, &[]);
                builder.ins().return_(&[]);
                builder.seal_all_blocks();
                builder.finalize(module.target_config());
                module.define_function(caller, &mut context).unwrap();
            }
            assert_eq!(module.preserving_calls.len(), 5);
            module.finish_optional_functions().unwrap();
            assert!(!module.finish().emit().unwrap().is_empty());
        }
    }

    #[test]
    fn custom_runtime_link_model_disables_direct_calls() {
        let isa = cranelift_native::builder()
            .unwrap()
            .finish(settings::Flags::new(settings::builder()))
            .unwrap();
        let module = RuntimeObjectModule::new(
            ObjectBuilder::new(
                isa,
                "custom_runtime",
                cranelift_module::default_libcall_names(),
            )
            .unwrap(),
            false,
        );
        assert!(!module.direct);
    }

    #[test]
    fn runtime_membership_and_fallback() {
        let isa = cranelift_native::builder()
            .unwrap()
            .finish(settings::Flags::new(settings::builder()))
            .unwrap();
        let mut module = RuntimeObjectModule::new(
            ObjectBuilder::new(
                isa,
                "runtime_policy",
                cranelift_module::default_libcall_names(),
            )
            .unwrap(),
            true,
        );
        let signature = module.make_signature();
        let unknown = module
            .declare_function("willow_unknown", Linkage::Import, &signature)
            .unwrap();
        let runtime = module
            .declare_runtime_function("willow_print_int", &signature)
            .unwrap();
        let local = module
            .declare_function("local", Linkage::Local, &signature)
            .unwrap();
        for direct in [false, true] {
            module.direct = direct;
            for count in [1, 8, 64, 512] {
                let mut function = Function::new();
                for _ in 0..count {
                    for (id, expected) in [(runtime, direct), (unknown, false), (local, true)] {
                        let reference = module.declare_func_in_func(id, &mut function);
                        assert_eq!(function.dfg.ext_funcs[reference].colocated, expected);
                    }
                }
                assert_eq!(function.dfg.ext_funcs.len(), 3 * count);
            }
        }
        assert_eq!(
            module.declarations().get_function_decl(runtime).linkage,
            Linkage::Import
        );
    }
}
