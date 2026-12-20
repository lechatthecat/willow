//! Cranelift code generation from operand-only LIR.
//!
//! User bodies, lifted lambdas, and cleanup regions are basic-block graphs.
//! Instructions consume local IDs or immediate values; the backend never
//! evaluates a HIR expression tree. Lowering owns ternary, match, short-circuit,
//! propagation, select, and nested-await control flow.
//!
//! Every local is bound at function entry, independently of block emission
//! order. GC values use rooted storage; async values live in the LIR-computed
//! frame when they survive suspension. ClearScopeRoots ends temporary lifetimes
//! without growing the root stack on loop iterations.
//!
//! Reference operands capture their place before later arguments run. Array
//! references retain the original buffer in an opaque GC-owner local, so resize,
//! collection, and suspension cannot redirect the reference to a new buffer.
//! The address is materialized from the rooted owner at the call.
//!
//! Calls and stores validate signatures and layouts before emission. Explicit
//! coercions preserve argument evaluation order, and heap reference writes use
//! the GC barrier. Option representation follows the shared ABI metadata.
//!
//! Suspension terminators implement the cooperative poll protocol. Prepared
//! method frames and reference diagnostic scopes follow CFG edges and are
//! restored on resume. Defer scopes and recovery edges likewise come from LIR;
//! cleanup graphs are replayed with their captured locals and fresh region state.

use super::class_view::ClassTables;
use super::emit_option_result::ResultSide;
use super::function_index::FunctionMap;
use super::{FlatReferenceDebug, ModuleSymbols};
use crate::driver::OverflowChecks;
use crate::ir::ir_variants;
use crate::qualified_name::QualifiedName;
use crate::semantic::ids::SemanticType as Type;
use crate::semantic::intrinsics::FreeBuiltin;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use willow_abi::environment::Setting;
use willow_abi::runtime_symbols::names as rt;

use cranelift_codegen::ir::{
    AbiParam, AtomicRmwOp, InstBuilder, MemFlagsData, StackSlotData, StackSlotKind,
    condcodes::FloatCC, condcodes::IntCC, types,
};
use cranelift_module::Module;

use crate::diagnostics::span::Span;
#[cfg(test)]
use crate::ir::dump::binop_str;
use crate::ir::lowered::{
    BlockId, LirBlock, LirFunction, LirInst, LirLocalId, LirLockSlots, LirSelectOp,
    LirSelectWaitOp, SuspendOp, Terminator,
};
#[cfg(test)]
use crate::ir::typed_ast::{
    HirExpr, HirExprKind, HirMatchArm, HirPattern, HirSelectCase, HirSelectCaseKind, HirStmt,
};
use crate::parser::ast::{BinOp, ExprId, ParamMode, UnaryOp};
use crate::semantic::builtin_types::{self, BuiltinTypeId as B};
use crate::semantic::ids::{FunctionId, TypeId};
#[cfg(test)]
use crate::semantic::intrinsics;
use crate::semantic::intrinsics::{AdtMethod, Intrinsic};
use crate::semantic::type_checker::types::type_name;

use super::emit_interface::{collection_elem_kind, is_self_or_descendant};
use super::gc_codegen::{GcLayoutMetadata, GcObjectKind, GcStoreDestination};
use super::option_repr::{OptionRepr, is_scalar_pair};
use super::symbols::{class_method_symbol_name, class_name_for_object_type, module_item_symbol};
use super::type_helpers::{clif_type, is_gc_managed, reference_type};
use super::{
    CoopSuspendPoints, FRAME_SLOT_TASK_ID, FuncGen, VarStorage, array_element_type,
    async_frame_slot_offset, channel_runtime_symbol,
};

mod cleanup_emission;
mod cleanup_protocol;
mod type_support;
pub(super) use type_support::*;
mod validation;
pub(super) use validation::*;
mod expression_validation;
use expression_validation::*;
#[cfg(test)]
mod expression_validation_tests;
#[cfg(test)]
use expression_validation_tests::*;
mod intrinsic;

#[cfg(test)]
std::thread_local! {
    pub(super) static ENUM_EMISSION_WORK: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}
mod rvalue;
mod terminator;

fn bounded_receive_select(operations: &[LirSelectOp]) -> bool {
    let mut receives = 0;
    for operation in operations {
        match operation {
            LirSelectOp::Recv { .. } => receives += 1,
            LirSelectOp::Default => {}
            _ => return false,
        }
    }
    (2..=4).contains(&receives)
}

/// Immutable function layout shared by a block's emission.
struct LirBlockLayout<'a> {
    function: &'a LirFunction,
    blocks: &'a [cranelift_codegen::ir::Block],
    return_type: &'a Type,
    preparation_depths: &'a [(usize, usize)],
}

#[cfg(test)]
mod tests;

/// Physical handles for one immutable LIR cleanup state. All three heads share
/// their immutable ancestors; installing a block state is constant time.
#[derive(Clone, Default)]
struct LirCleanupState {
    entries: super::DeferStack,
    panic: super::Chain<super::PanicScope>,
    locks: super::Chain<super::CoopLockScope>,
}

/// Normal cleanup shares lexical suffixes within one root/protocol context.
/// Each scope retains its own panic destination. Return values stay in their
/// LIR locals; one control word records the continuation and stopping depth.
#[derive(Clone, Hash, PartialEq, Eq)]
struct NormalCleanupKey {
    protocol: (Option<usize>, Option<usize>),
    roots: usize,
    panic_depth: usize,
    recover_depth: usize,
    call_depth: usize,
    native_active: bool,
}
struct NormalCleanup {
    entries: HashMap<usize, cranelift_codegen::ir::Block>,
    dispatch: cranelift_codegen::ir::Block,
    slots: Option<cranelift_codegen::ir::StackSlot>,
    selector_offset: Option<i32>,
    continuations: Vec<cranelift_codegen::ir::Block>,
}

struct LirCleanupBindings {
    initial: LirCleanupState,
    states: Vec<LirCleanupState>,
    scopes: Vec<super::PanicScope>,
    panic_states: Vec<LirCleanupState>,
    normal: HashMap<NormalCleanupKey, NormalCleanup>,
    protocols: cleanup_protocol::ProtocolMap,
    roots: usize,
}
struct LirBlockDeferCtx<'a> {
    block_index: usize,
    cleanup: &'a crate::ir::lowered::cleanup::CleanupGraph,
    bindings: &'a mut LirCleanupBindings,
}

/// Whether every LIR block of a SYNCHRONOUS function can be emitted under the
/// defer-scope stack the emitter will actually be holding.
///
/// `emit_lir_function_inner` snapshots the Rust-side scope state at block
/// boundaries. That is sound exactly when the open scopes are a property of
/// the block rather than of the path taken to it: every ordinary predecessor
/// and every recovered-panic edge must agree on the block's entry stack.
///
/// A scope opened and closed inside one block satisfies this trivially, which
/// is every shape that was eligible before this check replaced a per-block
/// balance test. The interesting new one is a scope opened in the entry block
/// and left by a `return` in a later block: the stack is `[scope]` at every
/// block after the first. A scope opened in one arm of a branch and still open
/// at the join remains ambiguous and is refused.
///
/// Scopes are identified by where they were opened, so a stack comparison
/// distinguishes "the same scope is still open" from "one closed and another
/// opened", which a depth alone cannot.
/// The LIR blocks control can reach directly from `block`.
pub(super) fn lir_block_successors(block: &LirBlock) -> Vec<usize> {
    match &block.terminator {
        Terminator::Jump(target) => vec![target.0],
        Terminator::Branch {
            then_block,
            else_block,
            ..
        } => vec![then_block.0, else_block.0],
        Terminator::Suspend { resume, .. } => vec![resume.0],
        Terminator::Return(_) | Terminator::CleanupReturn => Vec::new(),
    }
}

/// Function entry covers recursion; DFS backedge targets cover every cycle,
/// including irreducible control flow and recovery edges. Polling ordinary
/// forward blocks adds overhead without covering additional unbounded work.
pub(super) fn lir_sync_poll_blocks(f: &LirFunction) -> Vec<bool> {
    let mut poll = vec![false; f.blocks.len()];
    if let Some(entry) = poll.first_mut() {
        *entry = true;
    }
    let edges: Vec<Vec<usize>> = f
        .blocks
        .iter()
        .map(|block| {
            let mut edges = lir_block_successors(block);
            edges.extend(block.recovery.iter().map(|target| target.0));
            edges
        })
        .collect();
    let mut color = vec![0u8; f.blocks.len()];
    for root in 0..f.blocks.len() {
        if color[root] != 0 {
            continue;
        }
        color[root] = 1;
        let mut pending = vec![(root, 0)];
        while let Some((block, next)) = pending.last_mut() {
            if *next == edges[*block].len() {
                color[*block] = 2;
                pending.pop();
                continue;
            }
            let target = edges[*block][*next];
            *next += 1;
            match color[target] {
                0 => {
                    color[target] = 1;
                    pending.push((target, 0));
                }
                1 => poll[target] = true,
                // Finished successors have already had all outgoing edges visited.
                _ => {}
            }
        }
    }
    poll
}

/// A bounded scalar early return needs no safepoint. Move the entry poll to
/// the other branch, including its runtime address/context lookups. Restrict
/// this to acyclic bodies so loop guards keep their invocation-cached inputs.
/// Like a division guard, an enabled overflow check has a panic path.
fn lir_defer_entry_poll(
    f: &LirFunction,
    poll: &mut [bool],
    overflow_checks: OverflowChecks,
) -> bool {
    use crate::ir::lowered::LirRvalue as V;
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
    if f.has_suspension()
        || f.params.iter().any(|p| p.by_reference)
        || f.locals.iter().any(|l| l.is_gc_owner() || !scalar(&l.ty))
        || poll.iter().skip(1).any(|p| *p)
        || f.blocks
            .iter()
            .any(|b| !b.recovery.is_empty() || lir_block_successors(b).contains(&0))
    {
        return false;
    }
    let Some(entry) = f.blocks.first() else {
        return false;
    };
    let Terminator::Branch {
        then_block,
        else_block,
        ..
    } = &entry.terminator
    else {
        return false;
    };
    let bounded = |block: &LirBlock| {
        block.instrs.len() <= 8
            && block.instrs.iter().all(|inst| match inst {
                LirInst::Compute { value, .. } => {
                    !value.has_overflow_check_with(overflow_checks)
                        && match value {
                            V::Use(_) | V::Unary { .. } => true,
                            V::Binary { op, .. } => {
                                !matches!(op, BinOp::Div | BinOp::Rem | BinOp::Pow)
                            }
                            ir_variants!(
                                V;
                                BeginReferenceCall, AwaitFuture, JoinTask, StartTask, SelectIdleWait,
                                Coerce, ArrayAlloc, CaptureArrayOwner, ArrayStore, Index,
                                ObjectAlloc, FieldLoad, FieldStore, StaticField, StaticStore,
                                StaticCall, EnumAlloc, EnumPayloadStore, ConstructorCall, Range,
                                EnumMethod, BuiltinCall, FormatScalar, Panic, Recover,
                                ReferenceDebug, RebindResultError, IntoError, PrepareMethod,
                                MethodCall, StaticArray, StringLiteral, FunctionRef, Closure, Print,
                                IntrinsicCall, DirectCall, IndirectCall, StringConcat
                            ) => false,
                        }
                }
                LirInst::Let { .. } | LirInst::Assign { .. } | LirInst::ClearScopeRoots { .. } => {
                    true
                }
                ir_variants!(
                    LirInst;
                    EnterDeferScope, LeaveDeferScope, FlushDefers, RestoreCallPreparation, Defer, SelectInit, SelectProbe,
                    SelectPick, SelectUnregister, SelectCommit, ReleaseLock, MatchTest, MatchBind,
                    Unsupported
                ) => false,
            })
    };
    let returns = |id: BlockId| {
        f.blocks
            .get(id.0)
            .is_some_and(|b| matches!(b.terminator, Terminator::Return(_)) && bounded(b))
    };
    if !bounded(entry) || (!returns(*then_block) && !returns(*else_block)) {
        return false;
    }
    poll[0] = false;
    for target in [*then_block, *else_block] {
        poll[target.0] = !returns(target);
    }
    true
}

/// Argument evaluation may cross basic blocks or a cooperative suspension.
/// Validate the matching preparations and retain the source frames at each
/// entry, independently of the order in which machine blocks are emitted.
fn lir_call_frame_entries(
    f: &LirFunction,
    enabled: impl Fn(&str) -> bool,
) -> Option<Vec<im::Vector<(String, Span)>>> {
    use crate::ir::lowered::{LirOperand, LirRvalue};
    type Stack = (
        im::Vector<(crate::ir::lowered::LirLocalId, String, Span)>,
        im::Vector<(String, Span)>,
    );
    let mut entries: Vec<Option<Stack>> = vec![None; f.blocks.len()];
    if entries.is_empty() {
        return Some(Vec::new());
    }
    entries[0] = Some(Default::default());
    let mut work = vec![0];
    while let Some(index) = work.pop() {
        let mut stack = entries.get(index)?.clone()?;
        let mut edges = Vec::new();
        let mut diverged = false;
        for instruction in &f.blocks[index].instrs {
            match instruction {
                LirInst::RestoreCallPreparation { entry } => {
                    // The lowering names the dominating loop header. Restore
                    // its persistent prefix without rescanning outer preparations.
                    let target = entries.get(entry.0)?.as_ref()?;
                    if target.0.len() > stack.0.len() {
                        return None;
                    }
                    stack = target.clone();
                }
                LirInst::Compute {
                    local,
                    value: LirRvalue::PrepareMethod { method, .. },
                    span,
                } => {
                    stack.0.push_back((*local, method.clone(), *span));
                    if enabled(method) {
                        stack.1.push_back((method.clone(), *span));
                    }
                }
                LirInst::Compute {
                    value:
                        LirRvalue::MethodCall {
                            receiver, method, ..
                        },
                    ..
                } => {
                    let (prepared, expected, _) = stack.0.pop_back()?;
                    if enabled(method) {
                        stack.1.pop_back()?;
                    }
                    if *receiver != LirOperand::Local(prepared) || *method != expected {
                        return None;
                    }
                }
                // Panic unwinds preparations at runtime and recovery restores
                // the state captured on scope entry. The syntactic terminator
                // is unreachable; forwarding its state invents a normal edge.
                LirInst::Compute {
                    value: LirRvalue::Panic { .. },
                    ..
                } => {
                    diverged = true;
                    break;
                }
                LirInst::EnterDeferScope {
                    resume: Some(resume),
                    ..
                } => edges.push((resume.0, stack.clone())),
                ir_variants!(
                    LirInst;
                    Compute, Let, Assign, EnterDeferScope, LeaveDeferScope, FlushDefers,
                    ClearScopeRoots, Defer, SelectInit, SelectProbe, SelectPick, SelectUnregister,
                    SelectCommit, ReleaseLock, MatchTest, MatchBind, Unsupported
                ) => {}
            }
        }
        if !diverged {
            edges.extend(
                lir_block_successors(&f.blocks[index])
                    .into_iter()
                    .map(|target| (target, stack.clone())),
            );
        }
        for (target, state) in edges {
            match entries.get_mut(target)? {
                Some(existing) if !existing.0.ptr_eq(&state.0) && existing.0 != state.0 => {
                    return None;
                }
                Some(_) => {}
                entry @ None => {
                    *entry = Some(state);
                    work.push(target);
                }
            }
        }
    }
    Some(
        entries
            .into_iter()
            .map(|entry| entry.unwrap_or_default().1)
            .collect(),
    )
}

fn lir_reference_scope_entries(
    f: &LirFunction,
) -> Option<Vec<im::Vector<im::Vector<super::FlatReferenceDebug>>>> {
    use crate::ir::lowered::{LirOperand, LirRvalue as V};
    type Scopes = im::Vector<im::Vector<super::FlatReferenceDebug>>;
    let mut entries: Vec<Option<Scopes>> = vec![None; f.blocks.len()];
    if entries.is_empty() {
        return Some(Vec::new());
    }
    entries[0] = Some(Default::default());
    let mut work = vec![0];
    while let Some(index) = work.pop() {
        let mut scopes = entries.get(index)?.clone()?;
        let mut edges = Vec::new();
        let mut diverged = false;
        for instruction in &f.blocks[index].instrs {
            match instruction {
                LirInst::RestoreCallPreparation { entry } => {
                    // The lowering names the dominating loop header. Restore
                    // its persistent prefix without rescanning outer preparations.
                    let target = entries.get(entry.0)?.as_ref()?;
                    if target.len() > scopes.len() {
                        return None;
                    }
                    scopes = target.clone();
                }
                LirInst::Compute {
                    value: V::BeginReferenceCall,
                    ..
                } => scopes.push_back(im::Vector::new()),
                LirInst::Compute {
                    value:
                        V::ReferenceDebug {
                            argument,
                            callee,
                            index,
                        },
                    ..
                } => scopes.back_mut()?.push_back(super::FlatReferenceDebug {
                    argument: argument.clone(),
                    callee: *callee,
                    index: *index,
                }),
                LirInst::Compute {
                    value:
                        V::DirectCall { args, .. }
                        | V::StartTask { args, .. }
                        | V::IndirectCall { args, .. }
                        | V::StaticCall { args, .. }
                        | V::MethodCall { args, .. }
                        | V::ConstructorCall { args, .. },
                    ..
                } if args
                    .iter()
                    .any(|arg| matches!(arg, LirOperand::Reference { .. })) =>
                {
                    scopes.pop_back()?;
                }
                // Panic unwinds preparations at runtime and recovery restores
                // the state captured on scope entry. The syntactic terminator
                // is unreachable; forwarding its state invents a normal edge.
                LirInst::Compute {
                    value: V::Panic { .. },
                    ..
                } => {
                    diverged = true;
                    break;
                }
                LirInst::EnterDeferScope {
                    resume: Some(resume),
                    ..
                } => edges.push((resume.0, scopes.clone())),
                ir_variants!(
                    LirInst;
                    Compute, Let, Assign, EnterDeferScope, LeaveDeferScope, FlushDefers,
                    ClearScopeRoots, Defer, SelectInit, SelectProbe, SelectPick, SelectUnregister,
                    SelectCommit, ReleaseLock, MatchTest, MatchBind, Unsupported
                ) => {}
            }
        }
        if !diverged {
            edges.extend(
                lir_block_successors(&f.blocks[index])
                    .into_iter()
                    .map(|target| (target, scopes.clone())),
            );
        }
        for (target, state) in edges {
            match entries.get_mut(target)? {
                Some(existing) if !existing.ptr_eq(&state) && *existing != state => return None,
                Some(_) => {}
                entry @ None => {
                    *entry = Some(state);
                    work.push(target);
                }
            }
        }
    }
    Some(entries.into_iter().map(Option::unwrap_or_default).collect())
}

/// Where a LIR instruction came from, for the debug-build fault site. LIR
/// instructions carry no span of their own, so this takes the span of the
/// sub-expression that actually runs the fault-capable code: the indexed array
/// for an element store, the stored value otherwise.
pub(super) fn lir_inst_span(inst: &LirInst) -> Option<Span> {
    match inst {
        LirInst::Compute { span, .. }
        | LirInst::Assign { span, .. }
        | LirInst::SelectProbe { span, .. }
        | LirInst::Let { span, .. }
        | LirInst::Defer { span, .. }
        | LirInst::MatchTest { span, .. }
        | LirInst::MatchBind { span, .. }
        | LirInst::Unsupported { span, .. } => Some(*span),
        ir_variants!(
            LirInst;
            EnterDeferScope, LeaveDeferScope, FlushDefers, RestoreCallPreparation, ClearScopeRoots, SelectInit,
            SelectPick, SelectUnregister, SelectCommit, ReleaseLock
        ) => None,
    }
}

/// The edges of `f` that close a loop: the target DOMINATES the source, so
/// every path that reaches the source has already run the target.
///
/// A preemption safepoint belongs on a real back edge — a CPU-bound loop has to
/// stay preemptible — but nowhere else. The AST liveness pass models suspension
/// at exactly "loop backedges and statements that execute a call", so a
/// safepoint on any OTHER edge can park with a local the pass left in an SSA
/// value, and the resumed poll re-enters past that definition.
///
/// Neither block ids nor plain reachability can pick these out. Lowering
/// numbers an `if`'s join block before its `else` arm, so the else arm's jump
/// to the join runs backwards by id while closing no loop; and inside a loop
/// every block reaches every other, so "the target reaches the source" calls
/// that same join edge a loop. Dominance is the definition that separates them
///.
#[cfg(test)]
fn lir_back_edges(f: &LirFunction) -> std::collections::HashSet<(usize, usize)> {
    fn successors(block: &LirBlock) -> Vec<usize> {
        match &block.terminator {
            Terminator::Jump(target) => vec![target.0],
            Terminator::Branch {
                then_block,
                else_block,
                ..
            } => vec![then_block.0, else_block.0],
            Terminator::Suspend { resume, .. } => vec![resume.0],
            Terminator::Return(_) | Terminator::CleanupReturn => Vec::new(),
        }
    }

    let n = f.blocks.len();
    let mut predecessors = vec![Vec::new(); n];
    for block in &f.blocks {
        for target in successors(block) {
            predecessors[target].push(block.id.0);
        }
    }

    // Iterative dominators over the block set. The entry is dominated only by
    // itself; every other block starts dominated by everything and shrinks to
    // its own fixpoint, which also leaves an unreachable block (no
    // predecessors) dominated by all of them — it emits no code that matters.
    let mut dominators: Vec<Vec<bool>> = vec![vec![true; n]; n];
    dominators[0] = (0..n).map(|i| i == 0).collect();
    let mut changed = true;
    while changed {
        changed = false;
        for at in 1..n {
            let mut next = vec![false; n];
            let mut first = true;
            for &pred in &predecessors[at] {
                if first {
                    next.copy_from_slice(&dominators[pred]);
                    first = false;
                } else {
                    for (slot, dominates) in next.iter_mut().zip(&dominators[pred]) {
                        *slot &= *dominates;
                    }
                }
            }
            if first {
                continue;
            }
            next[at] = true;
            if next != dominators[at] {
                dominators[at] = next;
                changed = true;
            }
        }
    }

    let mut edges = std::collections::HashSet::new();
    for block in &f.blocks {
        for target in successors(block) {
            if dominators[block.id.0][target] {
                edges.insert((block.id.0, target));
            }
        }
    }
    edges
}

#[cfg(test)]
fn lir_terminator_needs_preempt_safepoint(
    block: &LirBlock,
    back_edges: &std::collections::HashSet<(usize, usize)>,
) -> bool {
    let closes_loop = |target: &BlockId| back_edges.contains(&(block.id.0, target.0));
    match &block.terminator {
        Terminator::Jump(target) => closes_loop(target),
        Terminator::Branch {
            cond: _,
            then_block,
            else_block,
        } => closes_loop(then_block) || closes_loop(else_block),
        Terminator::Return(Some(_)) => false,
        Terminator::Suspend { .. } | Terminator::Return(None) | Terminator::CleanupReturn => false,
    }
}

#[willow_continuations::methods(
    emit_deferred_action,
    emit_flush_defers_from,
    emit_sync_try_defer_flush
)]
impl<'a, 'b> FuncGen<'a, 'b> {
    /// Emit a whole function body by walking its LIR block graph. The entry
    /// block's instructions land in the already-created Cranelift entry block
    /// (parameters are bound there); every other LIR block gets its own.
    /// All paths are terminated by the LIR, so the caller must skip its
    /// implicit-return epilogue.
    pub(super) fn emit_lir_function(&mut self, f: &LirFunction) {
        // A proven inline-only, acyclic leaf cannot consume more stack after
        // its probed prologue. Leave the caller's name in place: a prologue
        // fault occurs before any callee marker could execute in either case.
        if !super::root_effect::is_safepoint_free_leaf(f, self.overflow_checks()) {
            self.emit_stack_helper();
            // For proven runtime-only bodies, every path is dominated by this
            // publication and no body operation changes the helper marker.
            self.diagnostics.stack_helper_established =
                super::root_effect::preserves_stack_helper(f);
        }
        self.emit_lir_function_inner(f, None);
    }

    /// Replay a cleanup graph with fresh region storage and the enclosing
    /// panic/defer state. CleanupReturn rejoins this replay's continuation.
    pub(super) fn emit_lir_cleanup_region(&mut self, region: &LirFunction) {
        let vars = self.locals.vars.clone();
        let roots = self.roots.gc_root_count;
        let active_roots = self
            .roots
            .coop_shadow_roots
            .as_ref()
            .map(|roots| roots.active.clone());
        let defers = self.cleanup.defer_stack.clone();
        let panic_scopes = self.cleanup.panic_scopes.clone();
        let flags = self.cleanup.sync_defer_flags.clone();
        let frame_offsets = std::mem::take(&mut self.suspension.lir_frame_offsets);
        let before_exit = self.cleanup.lir_cleanup_exit;
        let exit = self.builder.create_block();
        self.cleanup.lir_cleanup_exit = Some((exit, roots, false));
        // Region temporaries can share a spelling with a subsequently declared
        // outer temporary; their lifetimes and storage are independent.
        for local in region.locals.iter().filter(|local| !local.parameter) {
            self.locals.vars.remove(&local.name);
        }
        self.emit_lir_function_inner(region, None);
        let reached = self
            .cleanup
            .lir_cleanup_exit
            .expect("cleanup exit installed")
            .2;
        self.cleanup.lir_cleanup_exit = before_exit;
        self.locals.vars = vars;
        self.roots.gc_root_count = roots;
        self.cleanup.defer_stack = defers;
        self.cleanup.panic_scopes = panic_scopes;
        self.cleanup.sync_defer_flags = flags;
        self.suspension.lir_frame_offsets = frame_offsets;
        if let (Some(active), Some(state)) = (active_roots, self.roots.coop_shadow_roots.as_mut()) {
            state.active = active;
        }
        if reached {
            self.builder.switch_to_block(exit);
            self.builder.seal_block(exit);
        }
        self.locals.terminated = !reached;
    }

    /// Emit an async poll body from LIR while retaining the established
    /// cooperative ABI. Each instruction boundary gets a cancellable
    /// preemption transition; locals selected
    /// by async liveness are read from their heap-frame slots after resume.
    pub(super) fn emit_coop_lir_function(
        &mut self,
        f: &LirFunction,
        suspends: &CoopSuspendPoints,
        frame: cranelift_codegen::ir::Value,
    ) {
        self.emit_lir_function_inner(f, Some((suspends, frame)));
    }

    #[allow(
        clippy::too_many_lines,
        reason = "Keep native CFG emission, debug storage preparation, and cleanup restoration in their required dominance order"
    )]
    fn emit_lir_function_inner(
        &mut self,
        f: &LirFunction,
        coop: Option<(&CoopSuspendPoints, cranelift_codegen::ir::Value)>,
    ) {
        if let Some(debug) = &mut self.module.debug {
            debug.prepare(
                &self.builder.func.name,
                self.diagnostics.source_file,
                f,
                coop.is_some(),
            );
            self.builder.func.dfg.collect_debug_info();
        }
        let proof = if coop.is_none() && self.suspension.lir_frame_offsets.is_empty() {
            super::nonnegative::analyze(f)
        } else {
            Default::default()
        };
        let outer_nonnegative = std::mem::replace(&mut self.reuse.lir_nonnegative, proof);
        let outer_confined_maps = self.suspension.lir_confined_maps;
        self.suspension.lir_confined_maps = super::local_maps::confined_scalar_maps(f);
        // Index each eligible probe once, independently of block emission
        // order. Readiness locals uniquely identify its later fair-pick node.
        let preselected = f
            .blocks
            .iter()
            .flat_map(|block| &block.instrs)
            .filter_map(|inst| {
                if let LirInst::SelectProbe {
                    operations, ready, ..
                } = inst
                    && bounded_receive_select(operations)
                {
                    ready.iter().flatten().next().copied()
                } else {
                    None
                }
            })
            .collect();
        let outer_preselected =
            std::mem::replace(&mut self.suspension.lir_preselected_receives, preselected);
        let incoming_frames =
            lir_call_frame_entries(f, |method| self.flat_method_frame_enabled(method))
                .expect("validated method preparation frames");
        let incoming_references =
            lir_reference_scope_entries(f).expect("validated reference argument scopes");
        let outer_references = self.diagnostics.lir_reference_scopes.clone();
        let outer_frames = self.diagnostics.lir_call_frames.clone();
        let outer_frame_depth = self.diagnostics.callstack_frame_depth;
        let preparation_depths: Vec<_> = incoming_frames
            .iter()
            .zip(&incoming_references)
            .map(|(m, r)| {
                (
                    outer_frames.len() + m.len(),
                    outer_references.len() + r.len(),
                )
            })
            .collect();
        let entry = self.builder.current_block().expect("entry block active");
        let mut poll_blocks = lir_sync_poll_blocks(f);
        let loop_depths = super::block_layout::lir_loop_depths(f);
        // A bounded body that cannot reach a safepoint needs no poll at all;
        // the caller's polls already bound the work around it.
        let unpolled =
            coop.is_none() && super::root_effect::is_safepoint_free_leaf(f, self.overflow_checks());
        if unpolled {
            poll_blocks.fill(false);
        }
        let deferred_poll = coop.is_none()
            && !unpolled
            && lir_defer_entry_poll(f, &mut poll_blocks, self.overflow_checks());
        // SSA carries the delayed activity lookup through later joins and
        // inlined recursive bodies. The zero entry value is used only on the
        // bounded return path; every path containing calls crosses a poll.
        let deferred_active = deferred_poll.then(|| {
            let ptr_ty = reference_type(self.module.target_config());
            let var = self.builder.declare_var(ptr_ty);
            let zero = self.builder.ins().iconst(ptr_ty, 0);
            self.builder.def_var(var, zero);
            var
        });
        let loop_polls = (0..f.blocks.len()).any(|i| poll_blocks[i] && loop_depths.all[i] > 0);
        let poll_spare =
            (coop.is_none() && !unpolled && loop_polls).then(|| self.emit_sync_poll_spare());
        let sync_poll = (coop.is_none() && !deferred_poll && !unpolled)
            .then(|| self.emit_sync_poll_gates(poll_spare));
        let appends = if coop.is_none() && self.module.debug.is_none() {
            super::scalar_append::prepare(f)
        } else {
            Default::default()
        };
        let outer_appends =
            std::mem::replace(&mut self.reuse.scalar_appends, std::rc::Rc::new(appends));
        let nullable_options = f
            .locals
            .iter()
            .filter_map(|local| {
                (self.option_repr(&local.ty) == Some(OptionRepr::NullableGcPointer))
                    .then_some(local.id)
            })
            .collect();
        let mut unrooted = if coop.is_none() {
            super::transient_roots::unrooted_with_appends(
                f,
                !self.diagnostics.call_trace,
                &self.reuse.scalar_appends,
                &nullable_options,
            )
        } else {
            HashSet::new()
        };
        let aliases =
            if coop.is_none() && self.module.debug.is_none() && !self.diagnostics.call_trace {
                super::root_aliases::analyze(f)
            } else {
                HashMap::new()
            };
        for (&alias, &source) in &aliases {
            unrooted.insert(alias);
            unrooted.remove(&source);
        }
        let outer_root_aliases = std::mem::replace(&mut self.reuse.root_aliases, aliases);
        if self.module.debug.is_some() {
            unrooted.retain(|id| !f.locals[id.0 as usize].is_debug_binding());
        }
        if coop.is_some() {
            self.bind_coop_lir_locals(f);
            // GC locals that are dead at every suspension deliberately stay
            // out of the heap frame, but still need a native shadow-stack
            // root while the current poll invocation can allocate.
            self.bind_lir_gc_locals(f, &unrooted);
        } else {
            self.bind_lir_reused_roots(f, &unrooted);
            self.bind_lir_gc_locals(f, &unrooted);
        }
        self.bind_lir_locals(f, &unrooted);
        self.bind_debug_storage(f);
        let mut blocks = vec![entry];
        for _ in 1..f.blocks.len() {
            blocks.push(self.builder.create_block());
        }

        let reuse_preds = super::transient_roots::sole_predecessors(f);
        let array_plans = if coop.is_none()
            && !deferred_poll
            && self.module.debug.is_none()
            && self.diagnostics.build_mode == crate::BuildMode::Release
        {
            super::array_loop::analyze_with_preds(f, &reuse_preds)
        } else {
            vec![None; f.blocks.len()]
        };
        let mut array_headers = vec![None; f.blocks.len()];
        let mut array_bodies = vec![None; f.blocks.len()];
        let mut array_backedges = vec![None; f.blocks.len()];
        let mut loop_counters = vec![None; f.blocks.len()];
        let mut loop_exits = vec![None; f.blocks.len()];
        for (header, plan) in array_plans.iter().enumerate() {
            if let Some(plan) = plan
                && poll_blocks[header]
                && !poll_blocks[plan.body]
                && matches!(
                    self.locals.vars.get(&f.locals[plan.owner.0 as usize].name),
                    Some(VarStorage::Stack { .. })
                )
            {
                let hot = self.builder.create_block();
                let cache = super::emit_stmt::LoopPoll {
                    pointer: sync_poll
                        .expect("loop poll")
                        .loop_counter()
                        .expect("loop countdown"),
                    remaining: self.builder.declare_var(types::I32),
                    induction: self.array_poll_induction(f, *plan),
                };
                let state = self.prepare_array_header(f, *plan, cache.induction.is_some());
                array_headers[header] = Some((*plan, hot, cache, state));
                if state.rotated.is_some() {
                    array_bodies[plan.body] = Some((*plan, state));
                }
                array_backedges[plan.body] = Some(hot);
                loop_counters[plan.body] = Some(cache);
                loop_exits[plan.exit] = Some(cache);
            }
        }
        let mut counter_headers = vec![None; f.blocks.len()];
        if coop.is_none()
            && !deferred_poll
            && self.module.debug.is_none()
            && self.diagnostics.build_mode == crate::BuildMode::Release
            && let Some(leaf) = self.indirect_leaves.single_leaf_call(f)
            && let Some((h, b, e)) = super::array_loop::counter_plan(f, leaf, &reuse_preds)
            && poll_blocks[h]
            && !poll_blocks[b]
            && array_headers[h].is_none()
        {
            let hot = self.builder.create_block();
            let cache = super::emit_stmt::LoopPoll {
                pointer: sync_poll
                    .expect("loop poll")
                    .loop_counter()
                    .expect("loop countdown"),
                remaining: self.builder.declare_var(types::I32),
                induction: None,
            };
            counter_headers[h] = Some((hot, cache));
            array_backedges[b] = Some(hot);
            loop_counters[b] = Some(cache);
            loop_exits[e] = Some(cache);
        }
        if coop.is_none()
            && !deferred_poll
            && self.module.debug.is_none()
            && self.diagnostics.build_mode == crate::BuildMode::Release
            && !f.has_suspension()
        {
            for (h, b, e) in super::array_loop::allocation_counter_plans(f, &reuse_preds) {
                if !poll_blocks[h]
                    || poll_blocks[b]
                    || array_headers[h].is_some()
                    || counter_headers[h].is_some()
                {
                    continue;
                }
                let hot = self.builder.create_block();
                let cache = super::emit_stmt::LoopPoll {
                    pointer: sync_poll
                        .expect("loop poll")
                        .loop_counter()
                        .expect("loop countdown"),
                    remaining: self.builder.declare_var(types::I32),
                    induction: None,
                };
                counter_headers[h] = Some((hot, cache));
                array_backedges[b] = Some(hot);
                loop_counters[b] = Some(cache);
                loop_exits[e] = Some(cache);
            }
        }
        let mut remainder_headers = vec![None; f.blocks.len()];
        let mut loop_remainders: Vec<_> = array_bodies
            .iter()
            .map(|body| body.and_then(|(_, state)| state.remainder))
            .collect();
        if coop.is_none()
            && !deferred_poll
            && self.module.debug.is_none()
            && self.diagnostics.build_mode == crate::BuildMode::Release
            && !f.has_suspension()
        {
            for (h, plan) in super::array_loop::remainder_plans(f, &reuse_preds)
                .into_iter()
                .enumerate()
            {
                let Some(plan) = plan else {
                    continue;
                };
                if array_headers[h].is_some()
                    || !poll_blocks[h]
                    || poll_blocks[plan.body]
                    || !self
                        .reuse
                        .lir_nonnegative
                        .contains(&crate::ir::lowered::LirOperand::Local(plan.index))
                    || !matches!(
                        self.locals.vars[&f.locals[plan.index.0 as usize].name],
                        VarStorage::Value { .. }
                    )
                {
                    continue;
                }
                let hot = counter_headers[h]
                    .map(|(hot, _)| hot)
                    .unwrap_or_else(|| self.builder.create_block());
                let remainder = super::array_loop::RollingRemainder {
                    local: plan.local,
                    divisor: plan.divisor,
                    value: self.builder.declare_var(types::I64),
                };
                remainder_headers[h] = Some((plan.index, hot, remainder));
                array_backedges[plan.body] = Some(hot);
                loop_remainders[plan.body] = Some(remainder);
            }
        }
        let mut append_loops = vec![None; f.blocks.len()];
        if counter_headers.iter().any(Option::is_some) && super::array_loop::confined_headers(f) {
            for (h, counter) in counter_headers.iter().enumerate() {
                if counter.is_none() {
                    continue;
                }
                let Terminator::Branch { then_block, .. } = f.blocks[h].terminator else {
                    continue;
                };
                let growing =
                    super::scalar_append::loop_owner(f, then_block.0, &self.reuse.scalar_appends);
                if let Some(owner) =
                    growing.or_else(|| super::scalar_append::fixed_loop_owner(f, then_block.0))
                    && let Some(state) = self.prepare_append_loop(f, owner, growing.is_none())
                {
                    append_loops[h] = Some(state);
                    append_loops[then_block.0] = Some(state);
                }
            }
        }
        let outer_append_loop = self.reuse.append_loop;
        let outer_backedge = self.reuse.array_backedge;
        let outer_loop_poll = self.reuse.loop_poll;
        let outer_remainder = self.reuse.rolling_remainder;

        let cleanup_graph = crate::ir::lowered::cleanup::CleanupGraph::lower(f)
            .expect("validated cleanup control-flow graph");
        let mut cleanup_bindings =
            self.prepare_lir_cleanup(f, &cleanup_graph, &blocks, coop.is_some());
        let mut reuse_exits: Vec<Option<super::transient_roots::LirReuse>> =
            (0..f.blocks.len()).map(|_| None).collect();
        let mut order = cleanup_graph.order.clone();
        match Setting::TestLirBlockOrder.unicode().as_deref() {
            Ok("reverse") => {
                order = (1..f.blocks.len()).rev().collect();
                order.insert(0, 0);
            }
            Ok("index") => {
                order = (0..f.blocks.len()).collect();
            }
            // Use the cleanup graph order unless an explicit test override selects another.
            _ => {}
        }
        for i in order {
            let block = &f.blocks[i];
            // Emission order is not execution order. Bookkeeping in a new
            // block must not inherit a statement from an unrelated branch.
            self.builder
                .set_srcloc(cranelift_codegen::ir::SourceLoc::default());
            if i > 0 {
                self.builder.switch_to_block(blocks[i]);
            }
            self.install_lir_cleanup(cleanup_bindings.state(cleanup_graph.incoming_states[i]));
            self.roots.gc_root_count = cleanup_bindings.roots;
            // Each LIR block starts a fresh Cranelift block, so whatever the
            // previous one ended with (a `return`, a diverging statement) says
            // nothing about this one.
            self.locals.terminated = false;
            self.diagnostics.lir_call_frames = outer_frames.clone();
            self.diagnostics.lir_reference_scopes = outer_references.clone();
            self.diagnostics
                .lir_reference_scopes
                .append(incoming_references[i].clone());
            self.diagnostics
                .lir_call_frames
                .append(incoming_frames[i].clone());
            self.diagnostics.callstack_frame_depth =
                outer_frame_depth + self.diagnostics.lir_call_frames.len() - outer_frames.len();
            let block_coop = coop;
            let mut defer_ctx = LirBlockDeferCtx {
                block_index: i,
                cleanup: &cleanup_graph,
                bindings: &mut cleanup_bindings,
            };
            let mut block_poll = if deferred_poll && poll_blocks[i] {
                let spare = poll_spare.filter(|_| loop_depths.all[i] > 0);
                let poll = self.emit_sync_poll_gates(spare);
                self.builder
                    .def_var(deferred_active.expect("delayed poll activity"), poll.active);
                Some(poll)
            } else {
                sync_poll.filter(|_| poll_blocks[i])
            };
            let outer_active = self.cleanup.sync_native_active;
            self.cleanup.sync_native_active = block_poll
                .or(sync_poll)
                .map(|poll| poll.active)
                .or_else(|| deferred_active.map(|var| self.builder.use_var(var)));
            // Continue the predecessor's GC-free run only along its edge into
            // a block without an entry poll. The predecessor's
            // exit dominates this block whatever order emits the two.
            self.reuse.lir_reuse = match reuse_preds[i] {
                Some(pred) if !poll_blocks[i] => reuse_exits[pred].clone(),
                Some(_) | None => None,
            };
            if let Some(reuse) = &mut self.reuse.lir_reuse {
                if let Some((target, index, len)) = reuse.branch_bound.take()
                    && target == i
                {
                    reuse.bound = Some((index, len));
                }
                reuse.comparison = None;
            }
            if poll_blocks[i]
                && let Some((suspends, frame)) = block_coop
            {
                // Liveness already frames values crossing these entry/cycle
                // boundaries. Resume after the check to guarantee progress at
                // budget one without changing the lowered source CFG.
                self.emit_coop_statement_safepoint(suspends, frame);
            }
            self.reuse.append_loop = append_loops[i];
            if let Some(state) = append_loops[i]
                && counter_headers[i].is_none()
            {
                self.install_append_loop(state);
            }
            self.reuse.array_backedge = array_backedges[i];
            self.reuse.rolling_remainder = loop_remainders[i];
            self.reuse.loop_poll = loop_counters[i];
            if let Some(cache) = loop_exits[i] {
                // Rotated conditions add an exit predecessor. Original-header
                // values do not dominate it; reload through the merged SSA/root
                // state instead of inheriting that header's cached facts.
                self.reuse.lir_reuse = None;
                self.publish_loop_poll(cache);
            }
            if let Some((index, hot, remainder)) = remainder_headers[i] {
                let counter = counter_headers[i]
                    .map(|(_, cache)| (block_poll.take().expect("counter header poll"), cache));
                self.emit_remainder_loop_header(f, index, hot, remainder, counter);
            }
            if let Some((plan, hot, cache, state)) = array_headers[i] {
                let poll = block_poll.take().expect("cached loop has a header poll");
                self.emit_array_loop_header(f, plan, state, (hot, blocks[plan.body]), poll, cache);
            }
            if let Some((plan, state)) = array_bodies[i] {
                self.install_rotated_body(f, plan, state);
            }
            if let Some((hot, cache)) = counter_headers[i]
                && remainder_headers[i].is_none()
            {
                self.emit_counter_loop_header(
                    hot,
                    block_poll.take().expect("counter header poll"),
                    cache,
                );
            }
            self.emit_lir_block(
                LirBlockLayout {
                    function: f,
                    blocks: &blocks,
                    return_type: &f.return_type,
                    preparation_depths: &preparation_depths,
                },
                block,
                block_coop,
                block_poll.map(|poll| (poll, loop_depths.all[i] > 0)),
                super::block_layout::prefer_then_fallthrough(f, &loop_depths, i),
                &mut defer_ctx,
            );
            self.cleanup.sync_native_active = outer_active;
            let facts = self.reuse.lir_reuse.take();
            if !self.locals.terminated
                && matches!(
                    block.terminator,
                    Terminator::Jump(_) | Terminator::Branch { .. }
                )
            {
                reuse_exits[i] = facts.filter(|facts| facts.carriable());
            }
        }
        // Rotate a proven confined loop by duplicating its bounded condition.
        // Each original iteration still performs its own poll. Body SSA facts
        // are rebuilt at the new two-predecessor join, never inherited from
        // only the initial header.
        // These outlined scalar blocks own their own header facts. The last
        // block in emission order may have belonged to an allocation loop;
        // its cache must not replace this loop's bounds or relocated buffer.
        self.reuse.append_loop = None;
        let rotation_outer_active = self.cleanup.sync_native_active;
        for (i, header) in array_headers.iter().enumerate() {
            let Some((plan, _, cache, state)) = header else {
                continue;
            };
            let Some(rotated) = state.rotated else {
                continue;
            };
            self.builder.switch_to_block(rotated);
            self.install_lir_cleanup(cleanup_bindings.state(cleanup_graph.incoming_states[i]));
            self.roots.gc_root_count = cleanup_bindings.roots;
            self.locals.terminated = false;
            self.reuse.array_backedge = None;
            self.reuse.rolling_remainder = None;
            self.reuse.loop_poll = Some(*cache);
            self.cleanup.sync_native_active = sync_poll.map(|p| p.active);
            self.install_cached_header(*state);
            let mut defer_ctx = LirBlockDeferCtx {
                block_index: i,
                cleanup: &cleanup_graph,
                bindings: &mut cleanup_bindings,
            };
            let mut condition = f.blocks[i].clone();
            if plan.direct_guard && cache.induction.is_some() && state.unrolled.is_none() {
                // A combined-limit miss that did not expire the counter has
                // necessarily reached the array end. Preserve all condition
                // definitions for the exit without adding a spurious body edge.
                condition.terminator = Terminator::Jump(crate::ir::lowered::BlockId(plan.exit));
            }
            self.emit_lir_block(
                LirBlockLayout {
                    function: f,
                    blocks: &blocks,
                    return_type: &f.return_type,
                    preparation_depths: &preparation_depths,
                },
                &condition,
                None,
                None,
                false,
                &mut defer_ctx,
            );
        }
        for header in array_headers.iter().flatten() {
            let (plan, hot, cache, state) = *header;
            let Some(unrolled) = state.unrolled else {
                continue;
            };
            for (step, entry) in unrolled.into_iter().enumerate() {
                let backedge = unrolled.get(step + 1).copied().unwrap_or(hot);
                self.builder.switch_to_block(entry);
                self.install_lir_cleanup(
                    cleanup_bindings.state(cleanup_graph.incoming_states[plan.body]),
                );
                self.roots.gc_root_count = cleanup_bindings.roots;
                self.locals.terminated = false;
                self.reuse.loop_poll = Some(cache);
                self.reuse.array_backedge = Some(backedge);
                self.reuse.rolling_remainder = state.remainder;
                self.cleanup.sync_native_active = sync_poll.map(|p| p.active);
                self.reuse.lir_reuse = None;
                if step > 0 {
                    self.emit_sync_safepoint_refresh_to(
                        sync_poll.expect("unrolled poll"),
                        true,
                        super::emit_stmt::PollContinuation {
                            refresh: Some(state.reload),
                            proven_budget: true,
                            shared_slow: Some(state.slow),
                            ..Default::default()
                        },
                    );
                }
                self.install_rotated_body(f, plan, state);
                let mut defer_ctx = LirBlockDeferCtx {
                    block_index: plan.body,
                    cleanup: &cleanup_graph,
                    bindings: &mut cleanup_bindings,
                };
                self.emit_lir_block(
                    LirBlockLayout {
                        function: f,
                        blocks: &blocks,
                        return_type: &f.return_type,
                        preparation_depths: &preparation_depths,
                    },
                    &f.blocks[plan.body],
                    None,
                    None,
                    false,
                    &mut defer_ctx,
                );
            }
        }
        for (plan, _, cache, state) in array_headers.iter().flatten() {
            if cache.induction.is_none() {
                continue;
            }
            self.builder.switch_to_block(state.slow.0);
            self.builder.seal_block(state.slow.0);
            self.install_lir_cleanup(
                cleanup_bindings.state(cleanup_graph.incoming_states[plan.body]),
            );
            self.roots.gc_root_count = cleanup_bindings.roots;
            self.locals.terminated = false;
            self.reuse.lir_reuse = None;
            self.reuse.loop_poll = Some(*cache);
            self.reuse.array_backedge = None;
            self.reuse.rolling_remainder = None;
            let poll = sync_poll.expect("array poll");
            self.cleanup.sync_native_active = Some(poll.active);
            let stop = self.builder.use_var(state.slow.1);
            self.emit_sync_poll_call(poll.countdown(), Some(*cache), stop);
            self.builder.ins().jump(state.reload, &[]);
        }
        self.cleanup.sync_native_active = rotation_outer_active;
        self.reuse.loop_poll = None;
        self.reuse.append_loop = None;
        self.reuse.array_backedge = None;
        self.reuse.rolling_remainder = None;
        self.reuse.lir_reuse = None;
        self.diagnostics.lir_call_frames = outer_frames;
        self.diagnostics.lir_reference_scopes = outer_references;
        self.diagnostics.callstack_frame_depth = outer_frame_depth;
        self.locals.terminated = true;
        // Panic CFG resources exist before any source block is emitted. Every
        // lexical program is emitted once, independently of which exit ran last.
        for index in (0..cleanup_bindings.scopes.len()).rev() {
            self.install_lir_cleanup(&cleanup_bindings.panic_states[index]);
            self.roots.gc_root_count = cleanup_bindings.roots;
            self.emit_shared_panic_cleanup(&cleanup_bindings.scopes[index]);
        }
        for scope in &cleanup_bindings.scopes {
            self.builder.seal_block(scope.cleanup);
        }
        self.install_lir_cleanup(&cleanup_bindings.initial);
        for cleanup in cleanup_bindings.normal.into_values() {
            self.builder.switch_to_block(cleanup.dispatch);
            let mut switch = cranelift_frontend::Switch::new();
            for (index, &continuation) in cleanup.continuations.iter().enumerate() {
                switch.set_entry(index as u128, continuation);
            }
            let selector = self.load_cleanup_control(cleanup.slots, cleanup.selector_offset, 0);
            switch.emit(self.builder, selector, cleanup.continuations[0]);
            for continuation in cleanup.continuations {
                self.builder.seal_block(continuation);
            }
            self.builder.seal_block(cleanup.dispatch);
            for entry in cleanup.entries.into_values() {
                self.builder.seal_block(entry);
            }
        }
        // The enclosing function compiler may append shared panic-return CFG
        // after the LIR body. It seals all blocks once that ABI edge exists.
        self.locals.terminated = true;
        self.suspension.lir_confined_maps = outer_confined_maps;
        self.suspension.lir_preselected_receives = outer_preselected;
        self.reuse.lir_nonnegative = outer_nonnegative;
        self.reuse.array_backedge = outer_backedge;
        self.reuse.loop_poll = outer_loop_poll;
        self.reuse.rolling_remainder = outer_remainder;
        self.reuse.scalar_appends = outer_appends;
        self.reuse.append_loop = outer_append_loop;
        self.reuse.root_aliases = outer_root_aliases;
    }

    /// Pre-bind the locals selected by LIR liveness to their LIR-owned frame
    /// slots. Source spans are intentionally absent from this lookup.
    fn bind_coop_lir_locals(&mut self, f: &LirFunction) {
        for local in &f.locals {
            if let Some(offset) = self.suspension.lir_frame_offsets.get(&local.id).copied() {
                self.locals
                    .vars
                    .insert(local.name.clone(), VarStorage::async_local(local, offset));
            }
        }
    }

    pub(super) fn load_lir_local(
        &mut self,
        function: &LirFunction,
        local: LirLocalId,
    ) -> cranelift_codegen::ir::Value {
        if let Some(&source) = self.reuse.root_aliases.get(&local) {
            return self.load_lir_local(function, source);
        }
        let name = &function.locals[local.0 as usize].name;
        let storage = self
            .locals
            .vars
            .get(name)
            .cloned()
            .unwrap_or_else(|| panic!("LIR local `{name}` has no storage"));
        // Inside a GC-free run an array root slot still holds the owner the
        // run last read from it.
        let reusable = match storage {
            VarStorage::Stack { slot, .. }
                if self.reuse.lir_reuse.is_some()
                    && super::transient_roots::is_array(&function.locals[local.0 as usize].ty) =>
            {
                Some(slot)
            }
            // Only an array owner in a stack slot can reuse this cached load.
            _ => None,
        };
        if let Some(slot) = reusable {
            let reuse = self.reuse.lir_reuse.as_ref().expect("checked above");
            if let Some(&owner) = reuse.slots.get(&slot) {
                return owner;
            }
            let owner = self.stack_load(reference_type(self.module.target_config()), slot);
            self.reuse
                .lir_reuse
                .as_mut()
                .expect("checked above")
                .slots
                .insert(slot, owner);
            return owner;
        }
        if function.locals[local.0 as usize].is_gc_owner() {
            let ptr_ty = reference_type(self.module.target_config());
            return match storage {
                VarStorage::Stack { slot, .. } => self.stack_load(ptr_ty, slot),
                VarStorage::Frame { offset, .. } => self.builder.ins().load(
                    ptr_ty,
                    MemFlagsData::new(),
                    self.suspension.async_frame.expect("GC owner frame"),
                    offset,
                ),
                _ => panic!("opaque GC owner must occupy rooted storage"),
            };
        }
        let scalar = matches!(storage, VarStorage::Value { .. })
            && self
                .reuse
                .lir_nonnegative
                .contains(&crate::ir::lowered::LirOperand::Local(local));
        if scalar
            && let Some(value) = self
                .reuse
                .lir_reuse
                .as_ref()
                .and_then(|r| r.scalars.get(&local))
        {
            return *value;
        }
        let value = self.load_var(&storage);
        if scalar && let Some(reuse) = &mut self.reuse.lir_reuse {
            reuse.scalars.insert(local, value);
        }
        value
    }

    pub(super) fn store_lir_local(
        &mut self,
        function: &LirFunction,
        local: LirLocalId,
        value: cranelift_codegen::ir::Value,
    ) {
        if let Some(reuse) = &mut self.reuse.lir_reuse {
            reuse.scalars.remove(&local);
        }
        let name = &function.locals[local.0 as usize].name;
        let storage = self
            .locals
            .vars
            .get(name)
            .cloned()
            .unwrap_or_else(|| panic!("LIR local `{name}` has no storage"));
        if function.locals[local.0 as usize].is_gc_owner() {
            match storage {
                VarStorage::Stack { slot, .. } => {
                    self.stack_store(value, slot);
                    if super::transient_roots::is_array(&function.locals[local.0 as usize].ty)
                        && let Some(reuse) = &mut self.reuse.lir_reuse
                    {
                        reuse.slots.insert(slot, value);
                    }
                }
                VarStorage::Frame { offset, .. } => self.emit_gc_owner_frame_store(
                    self.suspension.async_frame.expect("GC owner frame"),
                    offset,
                    value,
                ),
                _ => panic!("opaque GC owner must occupy rooted storage"),
            }
            return;
        }
        self.store_var(&storage, value);
    }

    /// Share entry roots only when all accesses, including clears, fit in a
    /// single non-overlapping block interval. Other locals keep unique slots.
    fn bind_lir_reused_roots(&mut self, f: &LirFunction, unrooted: &HashSet<LirLocalId>) {
        let widths: Vec<_> = f
            .locals
            .iter()
            .map(|local| {
                (!local.parameter
                    && (self.module.debug.is_none() || !local.is_debug_binding())
                    && !unrooted.contains(&local.id)
                    && !self.locals.vars.contains_key(local.name.as_str())
                    && !self.locals.address_taken.contains(local.name.as_str())
                    && (local.is_gc_owner() || is_gc_managed(&local.ty, self.enum_infos)))
                .then(|| self.clif_type(&local.ty).bytes().max(8))
            })
            .collect();
        let mut null = None;
        for group in super::stack_slots::groups(f, &widths) {
            let first = &f.locals[group[0].0 as usize];
            self.bind_lir_rooted_slot(&first.name, &first.ty, &mut null);
            let VarStorage::Stack { slot, .. } = self.locals.vars[&first.name] else {
                unreachable!("new rooted slot");
            };
            for id in &group[1..] {
                let local = &f.locals[id.0 as usize];
                self.locals.vars.insert(
                    local.name.clone(),
                    VarStorage::Stack {
                        slot,
                        ty: local.ty.clone(),
                    },
                );
            }
        }
    }

    /// Give each GC-managed `let` that can cross a GC point an entry-allocated,
    /// rooted stack slot (see the module docs). The slot is null-initialized so a
    /// collection that happens before the `let` executes reads an empty root
    /// rather than uninitialized stack memory. GC-managed *parameters* already
    /// got the same treatment from `bind_param`, so they are skipped here.
    fn bind_lir_gc_locals(&mut self, f: &LirFunction, unrooted: &HashSet<LirLocalId>) {
        let mut null = None;
        for block in &f.blocks {
            for inst in &block.instrs {
                let LirInst::Let {
                    local, name, ty, ..
                } = inst
                else {
                    continue;
                };
                if !is_gc_managed(ty, self.enum_infos) || unrooted.contains(local) {
                    continue;
                }
                if self.locals.vars.contains_key(name) {
                    continue;
                }
                self.bind_lir_rooted_slot(name, ty, &mut null);
            }
        }
    }

    /// One entry-allocated, null-initialized, rooted stack slot for a
    /// GC-managed binding. `null` memoizes the zero across the slots of one
    /// function, so the entry block gets a single constant however many
    /// bindings need seeding.
    fn bind_lir_rooted_slot(
        &mut self,
        name: &str,
        ty: &Type,
        null: &mut Option<cranelift_codegen::ir::Value>,
    ) {
        let ptr_ty = reference_type(self.module.target_config());
        let slot = self.builder.create_sized_stack_slot(StackSlotData::new(
            StackSlotKind::ExplicitSlot,
            self.clif_type(ty).bytes().max(8),
            0,
        ));
        let zero = *null.get_or_insert_with(|| self.builder.ins().iconst(ptr_ty, 0));
        self.stack_store(zero, slot);
        if self.is_interface_pair(ty) {
            self.builder.ins().stack_store(ptr_ty, zero, slot, 8);
        }
        self.emit_push_root_slot(slot);
        self.track_coop_binding_root(slot);
        self.locals.vars.insert(
            name.to_string(),
            VarStorage::Stack {
                slot,
                ty: ty.clone(),
            },
        );
    }

    /// Drop the GC roots a lexical scope owned, now that it has ended
    ///.
    ///
    /// A GC-managed local's slot is allocated and rooted once at function entry
    /// (see the module docs), so without this the last value a scope bound
    /// stays reachable until the function returns: a loop body's binding pins
    /// one object per call. Nulling the slot at scope exit lets the collector
    /// reclaim it while leaving the root registered and empty, as at entry.
    ///
    /// Two kinds of slot are cleared. A stack slot is the shadow-stack root
    /// itself. A [`VarStorage::Frame`] local lives in the heap async frame,
    /// traced by the frame's own map rather than by the shadow stack, and it
    /// needs the same treatment for the same reason: the frame outlives every
    /// scope in the function and is traced until the task completes, so a local
    /// that was live across an `await` would otherwise be held by a scope that
    /// ended. A [`VarStorage::Value`] local holds no root at all, and a
    /// [`VarStorage::ReferencePtr`] one points into storage the callee does not
    /// own. The `is_gc_managed` test is what separates a rooted slot from the
    /// plain stack slot an address-taken local gets: clearing that one would
    /// zero a live variable.
    fn emit_lir_clear_scope_roots(&mut self, function: &LirFunction, locals: &[LirLocalId]) {
        enum Root {
            Slot(cranelift_codegen::ir::StackSlot),
            Frame(i32),
        }
        let roots: Vec<Root> = locals
            .iter()
            .filter_map(|local| function.locals.get(local.0 as usize))
            .filter_map(|local| match self.locals.vars.get(local.name.as_str()) {
                Some(VarStorage::Stack { slot, ty })
                    if local.is_gc_owner() || is_gc_managed(ty, self.enum_infos) =>
                {
                    Some(Root::Slot(*slot))
                }
                Some(VarStorage::Frame { offset, ty })
                    if local.is_gc_owner() || is_gc_managed(ty, self.enum_infos) =>
                {
                    Some(Root::Frame(*offset))
                }
                // Only rooted stack and frame slots need clearing on scope exit.
                _ => None,
            })
            .collect();
        if roots.is_empty() {
            return;
        }
        let ptr_ty = reference_type(self.module.target_config());
        let zero = self.builder.ins().iconst(ptr_ty, 0);
        let frame_base = self.suspension.async_frame;
        for root in roots {
            match root {
                Root::Slot(slot) => self.stack_store(zero, slot),
                // Null removes an existing heap edge: SATB must retain its old
                // value even though the new value creates no edge.
                Root::Frame(offset) => {
                    if let Some(base) = frame_base {
                        self.emit_gc_heap_store_classified(
                            base,
                            offset,
                            zero,
                            true,
                            GcStoreDestination::AsyncFrameSlot,
                        );
                    }
                }
            }
        }
    }

    fn bind_debug_storage(&mut self, function: &LirFunction) {
        if self.module.debug.is_none()
            || !function.locals.iter().any(|local| local.is_debug_binding())
        {
            return;
        }
        let table = self
            .module
            .debug
            .as_mut()
            .expect("enabled debug metadata")
            .storage_slot(self.builder.func);
        let ptr_ty = reference_type(self.module.target_config());
        for local in function
            .locals
            .iter()
            .filter(|local| local.is_debug_binding())
        {
            let Some(mut storage) = self.locals.vars.get(&local.name).cloned() else {
                continue;
            };
            if let VarStorage::Value { var } = storage {
                // Debug builds give source scalars (including I128 pairs) an
                // actual home. Mutations and aliases therefore cannot preserve
                // a stale SSA assignment as the apparent source value.
                let ty = self.clif_type(&local.ty);
                let slot = self
                    .module
                    .debug
                    .as_mut()
                    .expect("enabled debug metadata")
                    .scalar_home_slot(self.builder.func, local, ty);
                // Preserve the initial reaching definition too (including the
                // zero seed used by recovery/control-flow lowering).
                let value = self.builder.use_var(var);
                self.stack_store(value, slot);
                storage = VarStorage::Stack {
                    slot,
                    ty: local.ty.clone(),
                };
                self.locals.vars.insert(local.name.clone(), storage.clone());
            }
            use super::debug_info::StorageAddress;
            let (address, cell) = match storage {
                VarStorage::Stack { slot, .. } => (Some(StorageAddress::Stack(slot)), false),
                VarStorage::ReferencePtr { .. } => (None, true),
                VarStorage::Frame { offset, .. } | VarStorage::FrameReference { offset, .. } => (
                    Some(StorageAddress::Frame {
                        base: self.suspension.async_frame.expect("async debug frame"),
                        offset,
                    }),
                    matches!(storage, VarStorage::FrameReference { .. }),
                ),
                VarStorage::Value { .. } => unreachable!(),
            };
            let size = self.clif_type(&local.ty).bytes() as u64;
            let offset = self
                .module
                .debug
                .as_mut()
                .expect("enabled debug metadata")
                .bind_storage(&self.builder.func.name, local, cell, size);
            if let Some(address) = address {
                self.module
                    .debug
                    .as_mut()
                    .expect("enabled debug metadata")
                    .bind_address(&self.builder.func.name, local, address);
            } else if let VarStorage::ReferencePtr { var, .. } = storage {
                let address = self.builder.use_var(var);
                self.builder
                    .ins()
                    .stack_store(ptr_ty, address, table, offset);
            }
        }
    }

    /// Give storage to every LIR local that nothing else binds.
    ///
    /// Two kinds of local need it. Lowering declares locals that carry a value
    /// ACROSS blocks — a conditional's merge result, a `match` scrutinee, a
    /// `match` arm's pattern bindings. They are written by
    /// [`LirInst::Assign`] or by [`LirInst::MatchBind`] and never by a
    /// [`LirInst::Let`], so neither [`FuncGen::bind_lir_gc_locals`] nor
    /// [`FuncGen::bind_coop_lir_locals`] sees them.
    ///
    /// The rest are ordinary `let`s whose [`LirInst::Let`] is EMITTED after a
    /// block that names them. A block index is not a position in any order
    /// control flows in, and an async body is emitted in index order, so a
    /// `lock` body and its continuation can both come out before the block
    /// holding the `let` they read: `let mut got = 0; lock m as v { got = v; }`
    /// lowers the two lock blocks ahead of the block that binds `got`. Binding
    /// at the `Let` alone is therefore too late for them.
    ///
    /// Either way the consequence is the same: with no entry binding the write
    /// is silently discarded and the read reaches codegen unbound. So every
    /// local gets its storage here, and [`LirInst::Let`] stores into whatever
    /// this left it — a binding point that does not depend on emission order.
    ///
    /// A local async liveness put in the heap frame is already bound and is
    /// skipped here — and that set is exactly the one that has to survive a
    /// poll return, so a Cranelift variable is sound for everything left.
    fn bind_lir_locals(&mut self, f: &LirFunction, unrooted: &HashSet<LirLocalId>) {
        for block in &f.blocks {
            for inst in &block.instrs {
                match inst {
                    LirInst::Compute { value, .. } => {
                        for operand in value.operands() {
                            if let Some(id) = operand.borrowed_local() {
                                self.locals
                                    .address_taken
                                    .insert(f.locals[id.0 as usize].name.clone());
                            }
                        }
                    }
                    // Only Compute can take the address of a local in this body.
                    // Cleanup bodies bind their own locals when emitted.
                    ir_variants!(
                        LirInst;
                        Let, Assign, EnterDeferScope, LeaveDeferScope, FlushDefers, RestoreCallPreparation,
                        ClearScopeRoots, Defer, SelectInit, SelectProbe, SelectPick,
                        SelectUnregister, SelectCommit, ReleaseLock, MatchTest, MatchBind,
                        Unsupported
                    ) => {}
                }
            }
        }
        let mut null = None;
        for local in &f.locals {
            if local.parameter || self.locals.vars.contains_key(local.name.as_str()) {
                continue;
            }
            // See `transient_roots`: no GC point can move these referents
            // while they are live, so they stay plain SSA values.
            if (local.is_gc_owner() || is_gc_managed(&local.ty, self.enum_infos))
                && !unrooted.contains(&local.id)
            {
                self.bind_lir_rooted_slot(&local.name, &local.ty, &mut null);
                continue;
            }
            if self.locals.address_taken.contains(local.name.as_str()) {
                // Give an address-taken local its definitive slot at function
                // entry so no `&` use inserts path-local promotion, and so the
                // one slot is the same one whichever block writes it first.
                let clif = self.clif_type(&local.ty);
                let zero = if clif == types::F64 {
                    self.builder.ins().f64const(0.0)
                } else {
                    self.emit_zero(clif)
                };
                let storage = self.create_local_stack_slot(&local.ty, zero);
                self.locals.vars.insert(local.name.clone(), storage);
                continue;
            }
            // Seeded so a path that reads the local without having run its
            // write — a `match` whose arms all diverge, a merge reached from a
            // branch that never assigned — still has a reaching definition,
            // including a match merge whose other arm diverges.
            let clif = self.clif_type(&local.ty);
            let var = self.builder.declare_var(clif);
            let zero = match clif {
                types::F64 => self.builder.ins().f64const(0.0),
                // Other machine types use the ordinary zero initializer.
                ty => self.emit_zero(ty),
            };
            self.builder.def_var(var, zero);
            self.locals
                .vars
                .insert(local.name.clone(), VarStorage::Value { var });
        }
    }
}

/// Tag bit in a function value's code word: the body may raise, so a call
/// through it runs the panic-depth protocol and masks the bit off first.
/// Function code is at least 64-byte aligned (`log2_min_function_alignment`),
/// so the bit is never part of the address, and an untagged word is the code
/// address itself.
pub(super) const FUNCTION_CODE_MAY_PANIC: i64 = willow_abi::FUNCTION_CODE_MAY_PANIC as i64;

/// User calls can run synchronous safepoints. Builtin scalar/collection
/// operations and task creation remain on the ordinary poll stack.
/// Frame slots consumed by one callback, including reference owners/indices.
/// The physical layout guarantees parent slots for these locals. Print-only
/// boundaries retain liveness narrowing and add just missing operand slots.
pub(super) fn task_boundary_locals(
    function: &LirFunction,
    result: Option<LirLocalId>,
    value: &crate::ir::lowered::LirRvalue,
) -> Vec<LirLocalId> {
    let mut seen = HashSet::new();
    value
        .operands()
        .into_iter()
        .flat_map(|operand| operand.locals())
        .chain(result)
        .filter(|id| {
            let local = &function.locals[id.0 as usize];
            (local.is_gc_owner() || !matches!(local.ty, Type::Void | Type::Never))
                && seen.insert(*id)
        })
        .collect()
}

/// Resolve namespace calls exactly as emission does. A builtin leaf does not
/// need a resumable native stack merely because its source spelling uses `::`.
/// Unknown and user module calls retain the conservative classification.
pub(super) fn resolved_task_stack_boundary(
    value: &crate::ir::lowered::LirRvalue,
    known_modules: &ModuleSymbols,
    builtin_module_aliases: &HashMap<String, String>,
) -> bool {
    use crate::ir::lowered::LirRvalue as R;
    use willow_abi::RuntimeEffects as E;
    if let R::StaticCall { class, method, .. } = value
        && let Some(entry) =
            namespace_builtin_call(known_modules, builtin_module_aliases, &class.name(), method)
    {
        return willow_abi::runtime_symbol(entry.runtime).is_none_or(|symbol| {
            symbol
                .effects
                .intersects(E::MAY_BLOCK.union(E::MAY_SUSPEND).union(E::MAY_PREEMPT))
        });
    }
    task_stack_boundary(value)
}

pub(super) fn task_stack_boundary(value: &crate::ir::lowered::LirRvalue) -> bool {
    use crate::ir::lowered::LirRvalue as R;
    if matches!(
        value,
        R::MethodCall { spawn: true, .. }
            | R::StaticCall { spawn: true, .. }
            | R::IndirectCall { spawn: true, .. }
    ) {
        return false;
    }
    let params = match value {
        R::StaticCall { arg_types, .. }
        | R::ConstructorCall { arg_types, .. }
        | R::MethodCall { arg_types, .. }
        | R::EnumMethod { arg_types, .. }
        | R::IntrinsicCall { arg_types, .. } => arg_types.as_slice(),
        R::BuiltinCall { params, .. } => params.as_slice(),
        ir_variants!(
            R;
            BeginReferenceCall, Use, AwaitFuture, JoinTask, StartTask, SelectIdleWait, Coerce, ArrayAlloc,
            CaptureArrayOwner, ArrayStore, Index, ObjectAlloc, FieldLoad, FieldStore, StaticField,
            StaticStore, EnumAlloc, EnumPayloadStore, Range, FormatScalar, Panic, Recover,
            ReferenceDebug, RebindResultError, IntoError, PrepareMethod, StaticArray, StringLiteral,
            FunctionRef, Closure, Print, DirectCall, IndirectCall, Unary, Binary, StringConcat
        ) => &[],
    };
    if params
        .iter()
        .any(|ty| matches!(ty, Type::Fn(..) | Type::Closure(..)))
    {
        return true;
    }
    // Locks and ranges retain ordinary call boundaries even though their
    // nominal heads now have builtin identities.
    match value {
        R::BuiltinCall { callee, .. } => {
            matches!(
                callee.builtin(),
                Some(FreeBuiltin::LocalExecutorExit | FreeBuiltin::SharedArrayFinish)
            ) || callee.builtin() == Some(FreeBuiltin::Sleep)
                || callee.builtin() == Some(FreeBuiltin::Yield)
        }
        R::IntrinsicCall { intrinsic, .. } => intrinsic.is_suspension_point(),
        R::DirectCall { .. }
        | R::IndirectCall { .. }
        | R::IntoError { .. }
        | R::Print { .. }
        | R::AwaitFuture { .. }
        | R::JoinTask { .. }
        | R::SelectIdleWait { .. } => true,
        R::StaticCall { class, .. } | R::ConstructorCall { class, .. } => {
            crate::semantic::builtin_types::resolve(&Type::Named(*class))
                .is_none_or(|ty| matches!(ty.id, B::Mutex | B::RwLock | B::Range))
        }
        R::MethodCall { receiver_ty, .. } | R::EnumMethod { receiver_ty, .. } => {
            crate::semantic::builtin_types::resolve(receiver_ty)
                .is_none_or(|ty| matches!(ty.id, B::Mutex | B::RwLock | B::Range))
        }
        ir_variants!(
            R;
            BeginReferenceCall, Use, StartTask, Coerce, ArrayAlloc,
            CaptureArrayOwner, ArrayStore, Index, ObjectAlloc, FieldLoad, FieldStore, StaticField,
            StaticStore, EnumAlloc, EnumPayloadStore, Range, FormatScalar, Panic,
            Recover, ReferenceDebug, RebindResultError, PrepareMethod, StaticArray, StringLiteral, FunctionRef,
            Closure, Unary, Binary, StringConcat
        ) => false,
    }
}

pub(super) fn task_boundary_symbol(
    function: &LirFunction,
    block: usize,
    instruction: usize,
) -> String {
    format!("{}$task_boundary.{block}.{instruction}", function.name)
}

/// A bounded cleanup can run directly on the cooperative poll stack. Calls
/// into user code and cycles need a resumable native stack, including those
/// nested inside another deferred region.
pub(super) fn cleanup_needs_task_stack(function: &LirFunction) -> bool {
    let mut pending = vec![function];
    while let Some(region) = pending.pop() {
        if lir_sync_poll_blocks(region)
            .iter()
            .skip(1)
            .any(|poll| *poll)
            || region.blocks.iter().any(|block| {
                lir_block_successors(block).contains(&0)
                    || block.recovery.iter().any(|target| target.0 == 0)
            })
        {
            return true;
        }
        for instruction in region.blocks.iter().flat_map(|block| &block.instrs) {
            match instruction {
                LirInst::Compute { value, .. } if task_stack_boundary(value) => return true,
                LirInst::Defer { body, .. } => pending.push(&body.function),
                ir_variants!(
                    LirInst;
                    RestoreCallPreparation, Compute, Let, Assign, EnterDeferScope, LeaveDeferScope, FlushDefers,
                    ClearScopeRoots, SelectInit, SelectProbe, SelectPick, SelectUnregister,
                    SelectCommit, ReleaseLock, MatchTest, MatchBind, Unsupported
                ) => {}
            }
        }
    }
    false
}

pub(super) fn task_cleanup_symbol(poll: u32, flag: i32, recovery: bool) -> String {
    format!("__willow_task_cleanup.{poll}.{flag}.{}", u8::from(recovery))
}

impl FuncGen<'_, '_> {
    pub(super) fn emit_task_cleanup_callback(&mut self, region: &LirFunction, recovery: bool) {
        self.cleanup.recover_eligible_depth = usize::from(recovery);
        let panic_exit = self.builder.create_block();
        self.cleanup.panic_return_block = Some(panic_exit);
        self.emit_lir_cleanup_region(region);
        if !self.locals.terminated {
            let ready = self.builder.ins().iconst(types::I32, 1);
            self.builder.ins().return_(&[ready]);
        }
        self.builder.switch_to_block(panic_exit);
        let depth = self.emit_value_runtime_call(rt::willow_root_depth, &[]);
        let baseline = self
            .cleanup
            .panic_function_root_depth
            .expect("cleanup root baseline");
        let count = self.builder.ins().isub(depth, baseline);
        self.emit_void_runtime_call(rt::willow_pop_roots, &[count]);
        let panicked = self
            .builder
            .ins()
            .iconst(types::I32, willow_abi::RuntimePollResult::Panicked as i64);
        self.builder.ins().return_(&[panicked]);
    }

    pub(super) fn emit_task_boundary_callback(
        &mut self,
        function: &LirFunction,
        local: Option<LirLocalId>,
        value: &crate::ir::lowered::LirRvalue,
        span: Span,
    ) {
        use crate::ir::lowered::{LirOperand, LirRvalue as R};
        for id in task_boundary_locals(function, local, value) {
            let binding = &function.locals[id.0 as usize];
            let offset = self.suspension.lir_frame_offsets[&id];
            self.locals.vars.insert(
                binding.name.clone(),
                VarStorage::async_local(binding, offset),
            );
            #[cfg(test)]
            super::async_codegen::count_callback_binding();
        }
        let panic_exit = self.builder.create_block();
        self.cleanup.panic_return_block = Some(panic_exit);
        if let R::MethodCall { method, .. } = value
            && self.flat_method_frame_enabled(method)
        {
            self.diagnostics
                .lir_call_frames
                .push_back((method.clone(), span));
            self.diagnostics.callstack_frame_depth = 1;
        }
        if value
            .operands()
            .iter()
            .any(|arg| matches!(arg, LirOperand::Reference { .. }))
        {
            self.diagnostics
                .lir_reference_scopes
                .push_back(im::Vector::new());
        }
        self.diagnostics.fault_site_span = Some(span);
        self.suspension.initializing_callee =
            local.is_some_and(|local| self.suspension.direct_await_tasks.contains(&local));
        let result = self.emit_lir_local_rvalue(function, local, value, span);
        self.suspension.initializing_callee = false;
        if !self.locals.terminated {
            if let Some(local) = local
                && (function.locals[local.0 as usize].is_gc_owner()
                    || !matches!(
                        function.locals[local.0 as usize].ty,
                        Type::Void | Type::Never
                    ))
            {
                self.store_lir_local(function, local, result);
            }
            let ready = self.builder.ins().iconst(types::I32, 1);
            self.builder.ins().return_(&[ready]);
        }
        self.builder.switch_to_block(panic_exit);
        let depth = self.emit_value_runtime_call(rt::willow_root_depth, &[]);
        let baseline = self
            .cleanup
            .panic_function_root_depth
            .expect("boundary root baseline");
        let count = self.builder.ins().isub(depth, baseline);
        self.emit_void_runtime_call(rt::willow_pop_roots, &[count]);
        let ready = self
            .builder
            .ins()
            .iconst(types::I32, willow_abi::RuntimePollResult::Panicked as i64);
        self.builder.ins().return_(&[ready]);
    }

    pub(super) fn emit_task_boundary(
        &mut self,
        value: Option<&crate::ir::lowered::LirRvalue>,
        symbol: &str,
        suspends: &CoopSuspendPoints,
        frame: cranelift_codegen::ir::Value,
    ) {
        use crate::ir::lowered::{LirOperand, LirRvalue as R};
        let resume = self.builder.create_block();
        self.builder.ins().jump(resume, &[]);
        self.builder.switch_to_block(resume);
        let callback = self.func_ids[symbol];
        let callback = self
            .module
            .declare_func_in_func(callback, self.builder.func);
        let address = self
            .builder
            .ins()
            .func_addr(reference_type(self.module.target_config()), callback);
        // Explicitly handle suspension before panic propagation or observing
        // the result slot. Runtime-call wrappers cannot express this split.
        self.emit_fault_site();
        let enter = self.func_ids[rt::willow_task_stack_enter];
        let enter = self.module.declare_func_in_func(enter, self.builder.func);
        let call = self.builder.ins().call(enter, &[address, frame]);
        let status = self.builder.inst_results(call)[0];
        self.emit_void_runtime_call(rt::willow_task_stack_leave, &[]);
        let ready = self.builder.create_block();
        let pending = self.builder.create_block();
        let ready_status = self.builder.ins().icmp_imm_s(IntCC::Equal, status, 1);
        let panic_status = self.builder.ins().icmp_imm_s(
            IntCC::Equal,
            status,
            willow_abi::RuntimePollResult::Panicked as i64,
        );
        let done = self.builder.ins().bor(ready_status, panic_status);
        self.builder.ins().brif(done, ready, &[], pending, &[]);
        self.builder.switch_to_block(pending);
        let state = self
            .builder
            .ins()
            .iconst(types::I64, (suspends.len() + 1) as i64);
        self.builder
            .ins()
            .store(MemFlagsData::new(), state, frame, 0);
        self.emit_coop_unwind_poll_roots();
        self.builder.ins().return_(&[status]);
        self.record_coop_suspend(suspends, resume);
        self.builder.switch_to_block(ready);
        if let Some(R::MethodCall { method, .. }) = value
            && self.flat_method_frame_enabled(method)
        {
            self.diagnostics
                .lir_call_frames
                .pop_back()
                .expect("prepared boundary method");
            self.emit_callstack_pop();
        }
        if value.is_some_and(|value| {
            value
                .operands()
                .iter()
                .any(|arg| matches!(arg, LirOperand::Reference { .. }))
        }) {
            self.emit_flat_reference_call_end();
        }
        // The callback reports an unwind explicitly. Comparing TLS depth
        // here would lose a panic raised before an earlier suspension.
        let panicked = self.builder.create_block();
        let normal = self.builder.create_block();
        self.builder
            .ins()
            .brif(panic_status, panicked, &[], normal, &[]);
        self.builder.switch_to_block(panicked);
        self.emit_sync_panic_unwind();
        self.builder.switch_to_block(normal);
        self.locals.terminated = false;
        self.cleanup.panic_depth_snapshot = None;
    }
}

#[cfg(test)]
#[path = "assignable_repr_tests.rs"]
mod assignable_repr_tests;
