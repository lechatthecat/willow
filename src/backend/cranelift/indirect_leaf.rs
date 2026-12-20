//! Guarded expansion of one small scalar target per function-value signature.
//! The code-address guard is essential: imports, stored/reassigned values and
//! unknown targets still use the ordinary checked indirect call.
use super::*;
use crate::diagnostics::Span;
use crate::ir::ir_variants;
use crate::ir::lowered::{LirFunction, LirInst, LirLocalId, LirOperand, LirRvalue, Terminator};
use cranelift_codegen::ir::{InstBuilder, Value, condcodes::IntCC, types};
use cranelift_module::Module;

#[cfg(test)]
std::thread_local! {
    pub(super) static PREFIX_WORK: std::cell::Cell<(usize, usize, usize)> = const { std::cell::Cell::new((0, 0, 0)) };
}

#[cfg(test)]
fn prefix_call_count(function: &cranelift_codegen::ir::Function) -> usize {
    use cranelift_codegen::ir::Opcode;
    function
        .layout
        .blocks()
        .flat_map(|b| function.layout.block_insts(b))
        .filter(|&i| {
            matches!(
                function.dfg.insts[i].opcode(),
                Opcode::Call | Opcode::CallIndirect
            )
        })
        .count()
}

#[derive(Default)]
pub(super) struct Candidates {
    signatures: HashMap<Type, Option<Leaf>>,
    methods: HashMap<FuncId, Leaf>,
    prefixes: HashMap<Type, Vec<Prefix>>,
}

impl Candidates {
    pub(super) fn insert(&mut self, leaf: Leaf) {
        let signature = Type::Fn(leaf.params.clone(), Box::new(leaf.result_ty.clone()));
        // More than one candidate retains the existing dispatch. This caps
        // generated guards and avoids guessing a hot target without a profile.
        self.signatures
            .entry(signature)
            .and_modify(|old| *old = None)
            .or_insert(Some(leaf));
    }

    /// Locate the single guarded scalar call eligible for counter caching.
    /// More sites retain ordinary polling because only one site is expanded.
    pub(super) fn single_leaf_call(&self, f: &LirFunction) -> Option<LirLocalId> {
        let mut calls = f.blocks.iter().flat_map(|b| &b.instrs).filter_map(|i| {
            if let LirInst::Compute {
                local,
                value: LirRvalue::IndirectCall { params, result, .. },
                ..
            } = i
            {
                Some((*local, params, result))
            } else {
                None
            }
        });
        let (local, params, result) = calls.next()?;
        if calls.next().is_some() {
            return None;
        }
        self.signatures
            .get(&Type::Fn(params.clone(), Box::new(result.clone())))
            .and_then(Option::as_ref)
            .map(|_| local)
    }

    pub(super) fn insert_method(&mut self, leaf: Leaf) {
        self.methods.insert(leaf.target, leaf);
    }
}

#[derive(Clone)]
struct Prefix {
    leaf: Leaf,
    guards: Vec<(usize, LirOperand, bool)>,
}

impl Candidates {
    pub(super) fn insert_prefixes(
        &mut self,
        function: &LirFunction,
        target: FuncId,
        owner: LeafOwner,
        overflow: crate::driver::OverflowChecks,
    ) {
        // Bound both path exploration and emitted expansion independently of
        // program size. Rejected paths execute the original continuation.
        if function.blocks.len() > 16 || function.locals.len() > 32 {
            return;
        }
        let key = Type::Fn(
            function.params.iter().map(|p| p.ty.clone()).collect(),
            Box::new(function.return_type.clone()),
        );
        let candidates = self.prefixes.entry(key).or_default();
        let mut pending = vec![(0usize, Vec::new(), Vec::new(), 0u32)];
        let mut visits = 0;
        while let Some((index, mut instructions, mut guards, seen)) = pending.pop() {
            visits += 1;
            if visits > 32 || candidates.len() >= 4 {
                break;
            }
            if seen & (1 << index) != 0 {
                continue;
            }
            let block = &function.blocks[index];
            if !block.recovery.is_empty() {
                continue;
            }
            instructions.extend(block.instrs.iter().cloned());
            if instructions.len() > 8 {
                continue;
            }
            let seen = seen | (1 << index);
            match &block.terminator {
                Terminator::Jump(next) => pending.push((next.0, instructions, guards, seen)),
                Terminator::Branch {
                    cond,
                    then_block,
                    else_block,
                } => {
                    let position = instructions
                        .iter()
                        .filter(|i| !matches!(i, LirInst::ClearScopeRoots { .. }))
                        .count();
                    let mut other = guards.clone();
                    other.push((position, cond.clone(), false));
                    pending.push((else_block.0, instructions.clone(), other, seen));
                    guards.push((position, cond.clone(), true));
                    pending.push((then_block.0, instructions, guards, seen));
                }
                Terminator::Return(Some(_)) => {
                    let mut path = function.clone();
                    path.blocks = vec![block.clone()];
                    path.blocks[0].id = crate::ir::lowered::BlockId(0);
                    path.blocks[0].instrs = instructions;
                    // Void temporaries from discarded waiting branches have
                    // no uses on a scalar return path.
                    for local in &mut path.locals {
                        if local.ty == Type::Void {
                            local.ty = Type::I64;
                        }
                    }
                    if let Some(leaf) = Leaf::analyze(&path, target, owner.clone(), overflow) {
                        candidates.push(Prefix { leaf, guards });
                    }
                }
                _ => {}
            }
        }
    }
}

/// The body a leaf was analyzed from, which decides whether its function
/// value carries the may-panic tag (see `LirRvalue::FunctionRef`/`Closure`).
#[derive(Clone)]
pub(super) enum LeafOwner {
    Function(FunctionId),
    Lambda(ExprId, FunctionId),
}

#[derive(Clone)]
pub(super) struct Leaf {
    target: FuncId,
    owner: LeafOwner,
    params: Vec<Type>,
    param_locals: Vec<LirLocalId>,
    result_ty: Type,
    result: LirOperand,
    operations: Vec<(LirLocalId, LirRvalue)>,
    locals: usize,
    captures: Vec<(LirLocalId, Type)>,
}

impl Leaf {
    pub(super) fn analyze(
        function: &LirFunction,
        target: FuncId,
        owner: LeafOwner,
        overflow_checks: crate::driver::OverflowChecks,
    ) -> Option<Self> {
        let scalar = |ty: &Type| {
            matches!(
                ty,
                Type::I8
                    | Type::I16
                    | Type::I32
                    | Type::U16
                    | Type::U32
                    | Type::U64
                    | Type::Char
                    | Type::U8
                    | Type::I64
                    | Type::F64
                    | Type::Bool
            )
        };
        if function.has_suspension()
            || function.captures.len() > 8
            || function.captures.iter().any(|c| !scalar(&c.ty))
            || function.blocks.len() != 1
            || function.locals.len() > 32
            || function.params.len() > 8
            || !scalar(&function.return_type)
            || function
                .params
                .iter()
                .any(|p| p.by_reference || !(scalar(&p.ty) || matches!(p.ty, Type::Named(_))))
            || function
                .locals
                .iter()
                .any(|l| !scalar(&l.ty) && !matches!(l.ty, Type::Named(_)))
        {
            return None;
        }
        let block = &function.blocks[0];
        if !block.recovery.is_empty() || block.instrs.len() > 8 {
            return None;
        }
        let Terminator::Return(Some(result)) = &block.terminator else {
            return None;
        };
        let mut operations = Vec::new();
        for instruction in &block.instrs {
            match instruction {
                LirInst::Compute { local, value, .. } => {
                    // Expansion emits plain scalar operators without a panic
                    // frame. Keep enabled overflow faults in the original body.
                    if value.has_overflow_check_with(overflow_checks) {
                        return None;
                    }
                    match value {
                        LirRvalue::Use(_)
                        | LirRvalue::Unary { .. }
                        | LirRvalue::FieldLoad { .. } => {}
                        LirRvalue::Binary { op, .. }
                            if !matches!(op, BinOp::Pow | BinOp::And | BinOp::Or) => {}
                        ir_variants!(
                            LirRvalue;
                            BeginReferenceCall, AwaitFuture, JoinTask, StartTask, SelectIdleWait, Coerce,
                            ArrayAlloc, CaptureArrayOwner, ArrayStore, Index, ObjectAlloc,
                            FieldStore, StaticField, StaticStore, StaticCall,
                            EnumAlloc, EnumPayloadStore, ConstructorCall, Range, EnumMethod,
                            BuiltinCall, FormatScalar, Panic, Recover, ReferenceDebug,
                            RebindResultError, IntoError, PrepareMethod, MethodCall,
                            StaticArray, StringLiteral, FunctionRef, Closure, Print, IntrinsicCall, DirectCall,
                            IndirectCall, Binary, StringConcat
                        ) => return None,
                    }
                    operations.push((*local, value.clone()));
                }
                LirInst::Let { local, value, .. } | LirInst::Assign { local, value, .. } => {
                    operations.push((*local, LirRvalue::Use(value.clone())))
                }
                LirInst::ClearScopeRoots { .. } => {}
                ir_variants!(
                    LirInst;
                    EnterDeferScope, LeaveDeferScope, FlushDefers, RestoreCallPreparation, Defer, SelectInit, SelectProbe,
                    SelectPick, SelectUnregister, SelectCommit, ReleaseLock, MatchTest, MatchBind,
                    Unsupported
                ) => return None,
            }
        }
        let param_locals = function
            .params
            .iter()
            .map(|p| {
                function
                    .locals
                    .iter()
                    .find(|l| l.parameter && l.name == p.name)
                    .map(|l| l.id)
            })
            .collect::<Option<Vec<_>>>()?;
        // Use the same proof as callable construction. In particular, implicit
        // conversions must not make a scalar expansion claim a different flag
        // from the actual body. The candidate is already bounded to 32 locals
        // and eight instructions, so this adds only bounded analysis work.
        if !super::root_effect::is_safepoint_free_leaf(function, overflow_checks) {
            return None;
        }
        Some(Self {
            target,
            owner,
            params: function.params.iter().map(|p| p.ty.clone()).collect(),
            param_locals,
            result_ty: function.return_type.clone(),
            result: result.clone(),
            operations,
            locals: function.locals.len(),
            captures: function
                .captures
                .iter()
                .map(|capture| {
                    function
                        .locals
                        .iter()
                        .find(|local| local.name == capture.name)
                        .map(|local| (local.id, capture.ty.clone()))
                })
                .collect::<Option<Vec<_>>>()?,
        })
    }
}

impl FuncGen<'_, '_> {
    pub(super) fn emit_scalar_prefix_dispatch(
        &mut self,
        function: &LirFunction,
        value: &LirRvalue,
        result_local: Option<LirLocalId>,
        resume: cranelift_codegen::ir::Block,
    ) {
        let LirRvalue::IndirectCall {
            callee,
            args,
            params,
            result,
            ..
        } = value
        else {
            return;
        };
        if self.module.debug.is_some() || self.reuse.indirect_leaf_promoted {
            return;
        }
        let key = Type::Fn(params.clone(), Box::new(result.clone()));
        let Some(prefixes) = self
            .indirect_leaves
            .prefixes
            .get(&key)
            .filter(|p| !p.is_empty())
            .cloned()
        else {
            return;
        };
        self.reuse.indirect_leaf_promoted = true;
        #[cfg(test)]
        PREFIX_WORK.with(|work| {
            let (sites, paths, ops) = work.get();
            work.set((
                sites + 1,
                paths + prefixes.len(),
                ops + prefixes
                    .iter()
                    .map(|p| p.leaf.operations.len())
                    .sum::<usize>(),
            ));
        });
        let target = self.emit_lir_operand(function, callee);
        let pointer = reference_type(self.module.target_config());
        // Callable entry words are immutable after publication, including
        // closures whose captured values live in later words.
        let mut flags = MemFlagsData::trusted();
        flags.set_readonly();
        let word = self.builder.ins().load(pointer, flags, target, 0);
        let code = self
            .builder
            .ins()
            .band_imm_s(word, !(willow_abi::FUNCTION_CODE_FLAGS as i64));
        let mut values: Vec<_> = args
            .iter()
            .map(|arg| self.emit_lir_operand(function, arg))
            .collect();
        values.push(target);
        for prefix in prefixes {
            let reference = self
                .module
                .declare_func_in_func(prefix.leaf.target, self.builder.func);
            let address = self.builder.ins().func_addr(pointer, reference);
            // Named values carry the same panic tag used at construction.
            // Comparing the tagged word avoids masking on the hot named path.
            // Closure flags also reflect their environment-specific leaf proof;
            // keep the address-only guard for those values.
            let (actual, expected) = match &prefix.leaf.owner {
                LeafOwner::Function(id) => {
                    let flags = i64::from(self.user_function_may_panic_id(id))
                        * willow_abi::FUNCTION_CODE_MAY_PANIC as i64;
                    (word, self.builder.ins().bor_imm_s(address, flags))
                }
                LeafOwner::Lambda(..) => (code, address),
            };
            let matches = self.builder.ins().icmp(IntCC::Equal, actual, expected);
            let fast = self.builder.create_block();
            let fallback = self.builder.create_block();
            self.builder.ins().brif(matches, fast, &[], fallback, &[]);
            self.builder.switch_to_block(fast);
            self.builder.seal_block(fast);
            #[cfg(test)]
            let calls_before = prefix_call_count(self.builder.func);
            let result =
                self.emit_guarded_leaf_body(&prefix.leaf, &values, &prefix.guards, Some(fallback));
            if let Some(local) = result_local {
                self.store_lir_local(function, local, result);
            }
            self.builder.ins().jump(resume, &[]);
            #[cfg(test)]
            assert_eq!(
                prefix_call_count(self.builder.func),
                calls_before,
                "scalar prefix must not allocate frames or call the runtime"
            );
            self.builder.switch_to_block(fallback);
            self.builder.seal_block(fallback);
        }
    }

    fn scalar_leaf_operand(&mut self, operand: &LirOperand, locals: &[Option<Value>]) -> Value {
        match operand {
            LirOperand::Local(id) => locals[id.0 as usize].expect("validated scalar leaf local"),
            LirOperand::Integer { value, ty } => {
                let ty = self.clif_type(ty);
                self.builder.ins().iconst(ty, *value)
            }
            LirOperand::Int(n) => self.builder.ins().iconst(types::I64, *n),
            LirOperand::Float(n) => self.builder.ins().f64const(*n),
            LirOperand::Bool(b) => self.builder.ins().iconst(types::I8, i64::from(*b)),
            LirOperand::Reference { .. } => unreachable!("scalar leaf operand"),
        }
    }

    // Independent call signature, operands and diagnostic context. `word` is
    // the function value's (tagged) code word.
    pub(super) fn emit_promoted_fn_call(
        &mut self,
        signature: cranelift_codegen::ir::SigRef,
        word: Value,
        args: &[Value],
        (params, result): (&[Type], &Type),
        name: &str,
        span: Span,
    ) -> Value {
        // Cranelift can rematerialize dependent scalar operands on both guard
        // paths. Bound expansion across the entire body, not merely each site:
        // chains of C calls must not produce O(C²) machine code. The common
        // one-site hot loop still benefits; later sites retain one shared call.
        if self.module.debug.is_some()
            || self.reuse.indirect_leaf_promoted
            || self.indirect_leaves.signatures.is_empty()
            || params.len() > 8
            || !matches!(
                result,
                Type::I8
                    | Type::I16
                    | Type::I32
                    | Type::U16
                    | Type::U32
                    | Type::U64
                    | Type::Char
                    | Type::U8
                    | Type::I64
                    | Type::F64
                    | Type::Bool
            )
            || params.iter().any(|ty| {
                !matches!(
                    ty,
                    Type::I8
                        | Type::I16
                        | Type::I32
                        | Type::U16
                        | Type::U32
                        | Type::U64
                        | Type::Char
                        | Type::U8
                        | Type::I64
                        | Type::F64
                        | Type::Bool
                )
            })
        {
            return self.emit_lir_indirect_call(signature, word, args, (name, span), None);
        }
        let key = Type::Fn(params.to_vec(), Box::new(result.clone()));
        let leaf = self
            .indirect_leaves
            .signatures
            .get(&key)
            .and_then(Option::as_ref)
            .cloned();
        let Some(leaf) = leaf else {
            return self.emit_lir_indirect_call(signature, word, args, (name, span), None);
        };
        let fref = self
            .module
            .declare_func_in_func(leaf.target, self.builder.func);
        let target_sig =
            &self.builder.func.dfg.signatures[self.builder.func.dfg.ext_funcs[fref].signature];
        let call_sig = &self.builder.func.dfg.signatures[signature];
        // The call passes the value itself last; a named target ignores it and
        // a lambda target declares it, so either prefix of the call's
        // parameters is the same ABI.
        let declared = target_sig.params.len();
        if target_sig.call_conv != call_sig.call_conv
            || target_sig.returns != call_sig.returns
            || !(declared + 1 == call_sig.params.len() || declared == call_sig.params.len())
            || target_sig.params[..] != call_sig.params[..declared]
        {
            return self.emit_lir_indirect_call(signature, word, args, (name, span), None);
        }
        self.reuse.indirect_leaf_promoted = true;
        if *crate::diagnostic_settings::PANIC_DEPTH_LOAD_LOG {
            eprintln!("[indirect-leaf-expand]");
        }
        // Every value of this unit that names the leaf carries the same tag,
        // so one comparison of the raw word checks the address and the tag; a
        // value from another unit with a different tag only takes the
        // ordinary call.
        let flags = match &leaf.owner {
            LeafOwner::Function(id) => {
                i64::from(self.user_function_may_panic_id(id))
                    * willow_abi::FUNCTION_CODE_MAY_PANIC as i64
            }
            // The target's proof belongs to the candidate, not the caller's
            // child-lambda set (which is empty in a helper receiving `f`).
            LeafOwner::Lambda(expr, id) => {
                if willow_abi::settings::panic_effects() {
                    willow_abi::FUNCTION_CODE_LEAF as i64
                } else {
                    self.lambda_code_flags(expr, id)
                }
            }
        };
        let addr = self
            .builder
            .ins()
            .func_addr(reference_type(self.module.target_config()), fref);
        let expected = self.builder.ins().bor_imm_s(addr, flags);
        let matches = self.builder.ins().icmp(IntCC::Equal, word, expected);
        let direct = self.builder.create_block();
        let fallback = self.builder.create_block();
        self.builder.set_cold_block(fallback);
        let merge = self.builder.create_block();
        let result_ty = self.clif_type(result);
        let merged = self.builder.append_block_param(merge, result_ty);
        self.builder.ins().brif(matches, direct, &[], fallback, &[]);
        self.builder.switch_to_block(direct);
        self.builder.seal_block(direct);
        let value = self.emit_leaf_body(&leaf, args);
        self.builder.ins().jump(merge, &[value.into()]);
        self.builder.switch_to_block(fallback);
        self.builder.seal_block(fallback);
        let value = self.emit_lir_indirect_call(signature, word, args, (name, span), None);
        self.builder.ins().jump(merge, &[value.into()]);
        self.builder.switch_to_block(merge);
        self.builder.seal_block(merge);
        merged
    }
    /// Expand an already ABI-checked method target. The caller has validated
    /// the receiver and owns the common panic/root protocol. No expansion
    /// contains calls, allocations, stores or enabled faults.
    pub(super) fn emit_method_leaf(&mut self, target: FuncId, args: &[Value]) -> Option<Value> {
        if self.module.debug.is_some() {
            return None;
        }
        let leaf = self.indirect_leaves.methods.get(&target)?.clone();
        Some(self.emit_leaf_body(&leaf, args))
    }

    fn emit_leaf_body(&mut self, leaf: &Leaf, args: &[Value]) -> Value {
        self.emit_guarded_leaf_body(leaf, args, &[], None)
    }

    fn emit_guarded_leaf_body(
        &mut self,
        leaf: &Leaf,
        args: &[Value],
        guards: &[(usize, LirOperand, bool)],
        fallback: Option<cranelift_codegen::ir::Block>,
    ) -> Value {
        let mut locals = vec![None; leaf.locals];
        for (id, value) in leaf.param_locals.iter().zip(args) {
            locals[id.0 as usize] = Some(*value);
        }
        if !leaf.captures.is_empty() {
            let env = *args.last().expect("lambda environment argument");
            for (slot, (id, ty)) in leaf.captures.iter().enumerate() {
                let ty = self.clif_type(ty);
                let offset = (willow_abi::dispatch_layout::CALLABLE_WORDS as usize + slot)
                    * willow_abi::storage_word_bytes(
                        reference_type(self.module.target_config()).bytes(),
                    ) as usize;
                let value =
                    self.builder
                        .ins()
                        .load(ty, MemFlagsData::trusted(), env, offset as i32);
                locals[id.0 as usize] = Some(value);
            }
        }
        for position in 0..=leaf.operations.len() {
            for (_, operand, expected) in guards.iter().filter(|(at, _, _)| *at == position) {
                let condition = self.scalar_leaf_operand(operand, &locals);
                let next = self.builder.create_block();
                let fallback = fallback.expect("guarded prefix fallback");
                let (yes, no) = if *expected {
                    (next, fallback)
                } else {
                    (fallback, next)
                };
                self.builder.ins().brif(condition, yes, &[], no, &[]);
                self.builder.switch_to_block(next);
                self.builder.seal_block(next);
            }
            let Some((id, operation)) = leaf.operations.get(position) else {
                break;
            };
            let value = match operation {
                LirRvalue::Use(input) => self.scalar_leaf_operand(input, &locals),
                LirRvalue::Unary { op, operand, ty } => {
                    let v = self.scalar_leaf_operand(operand, &locals);
                    match op {
                        UnaryOp::Neg if *ty == Type::F64 => self.builder.ins().fneg(v),
                        UnaryOp::Neg => self.builder.ins().ineg(v),
                        UnaryOp::Not if ty.integer_layout().is_some() => self.builder.ins().bnot(v),
                        UnaryOp::Not => self.builder.ins().bxor_imm_s(v, 1),
                    }
                }
                LirRvalue::FieldLoad {
                    object,
                    field,
                    object_ty,
                    ..
                } => {
                    let object = self.scalar_leaf_operand(object, &locals);
                    let layout = self.lir_class_layout(object_ty);
                    let (offset, ty) = layout.field(field).expect("validated leaf field");
                    let ty = self
                        .classes
                        .clif_type(reference_type(self.module.target_config()), ty);
                    self.builder
                        .ins()
                        .load(ty, MemFlagsData::new(), object, offset as i32)
                }
                LirRvalue::Binary {
                    op,
                    lhs,
                    rhs,
                    operand_ty,
                } => {
                    let l = self.scalar_leaf_operand(lhs, &locals);
                    let r = self.scalar_leaf_operand(rhs, &locals);
                    self.emit_lir_binop(op, l, r, operand_ty)
                }
                ir_variants!(
                    LirRvalue;
                    BeginReferenceCall, AwaitFuture, JoinTask, StartTask, SelectIdleWait, Coerce,
                    ArrayAlloc, CaptureArrayOwner, ArrayStore, Index, ObjectAlloc,
                    FieldStore, StaticField, StaticStore, StaticCall, EnumAlloc, EnumPayloadStore,
                    ConstructorCall, Range, EnumMethod, BuiltinCall, FormatScalar, Panic, Recover,
                    ReferenceDebug, RebindResultError, IntoError, PrepareMethod, MethodCall,
                    StaticArray, StringLiteral, FunctionRef, Closure, Print, IntrinsicCall, DirectCall,
                    IndirectCall, StringConcat
                ) => unreachable!("validated scalar leaf operation"),
            };
            locals[id.0 as usize] = Some(value);
        }
        self.scalar_leaf_operand(&leaf.result, &locals)
    }
}
