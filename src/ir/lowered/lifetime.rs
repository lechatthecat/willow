//! End root ownership at last use, including source bindings carried by
//! inferred suspension frames.
use super::async_liveness::{clear_local_scratch, instruction_use_def, terminator_uses};
use super::liveness::{self, Liveness};
use super::{LirOperand, LirRvalue, SourceFunction, SourceInst, SourceTerminator};
#[cfg(test)]
use std::collections::HashMap;
use std::collections::HashSet;

/// Insert last-use root clears into `function` and its defer bodies. Returns
/// the root body's liveness, so async frame planning
/// reuses it instead of solving the same equations again.
///
/// With `debug_bindings`, source bindings keep their lexical scope-exit clears
/// instead: a debugger may read them after their last use, but DWARF scopes
/// hide them once their scope ends, so retaining them longer only pins memory.
pub(super) fn clear_dead_temporaries(
    function: &mut SourceFunction,
    debug_bindings: bool,
) -> Liveness {
    let root = clear_function(function, debug_bindings);
    let mut functions = vec![function];
    while let Some(function) = functions.pop() {
        for block in &mut function.blocks {
            for instruction in &mut block.instrs {
                match instruction {
                    SourceInst::Defer { body, .. } => {
                        clear_function(body.function.as_mut(), debug_bindings);
                        functions.push(body.function.as_mut());
                    }
                    ir_variants!(
                        SourceInst;
                        Compute, Let, Assign, EnterDeferScope, LeaveDeferScope, FlushDefers, RestoreCallPreparation,
                        ClearScopeRoots, FieldAssign, IndexAssign, StaticFieldAssign, SuperInit,
                        SelectInit, SelectProbe, SelectPick, SelectUnregister, SelectCommit,
                        ReleaseLock, MatchTest, MatchBind, Expr
                    ) => {}
                }
            }
        }
    }
    root
}

/// Arguments whose referenced slots can still be read by a child task after
/// the instruction returns. A synchronous call finishes borrowing at the call.
fn task_arguments(value: &LirRvalue) -> &[LirOperand] {
    match value {
        LirRvalue::StartTask { args, .. }
        | LirRvalue::MethodCall {
            args, spawn: true, ..
        }
        | LirRvalue::StaticCall {
            args, spawn: true, ..
        }
        | LirRvalue::IndirectCall {
            args, spawn: true, ..
        } => args,
        LirRvalue::MethodCall { spawn: false, .. }
        | LirRvalue::StaticCall { spawn: false, .. }
        | LirRvalue::IndirectCall { spawn: false, .. }
        | ir_variants!(
            LirRvalue;
            BeginReferenceCall, Use, AwaitFuture, JoinTask, SelectIdleWait, Coerce, ArrayAlloc,
            CaptureArrayOwner, ArrayStore, Index, ObjectAlloc, FieldLoad, FieldStore,
            StaticField, StaticStore, EnumAlloc, EnumPayloadStore, ConstructorCall,
            Range, EnumMethod, BuiltinCall, FormatScalar, Panic, Recover, ReferenceDebug,
            RebindResultError, IntoError, PrepareMethod, StaticArray, StringLiteral, FunctionRef,
            Closure, Print, IntrinsicCall, DirectCall, Unary, Binary, StringConcat
        ) => &[],
    }
}

/// Share destination clears across cleanup-only forwarding paths. Each block
/// enters one path and is memoized once, including forwarding cycles.
fn clear_destinations(blocks: &[super::SourceBlock]) -> Vec<usize> {
    let mut destinations = vec![usize::MAX; blocks.len()];
    let mut visiting = vec![false; blocks.len()];
    let mut path = Vec::new();
    for start in 0..blocks.len() {
        if destinations[start] != usize::MAX {
            continue;
        }
        let mut current = start;
        while destinations[current] == usize::MAX && !visiting[current] {
            visiting[current] = true;
            path.push(current);
            let block = &blocks[current];
            if block.recovery.is_empty()
                && block
                    .instrs
                    .iter()
                    .all(|instruction| matches!(instruction, SourceInst::ClearScopeRoots { .. }))
                && let SourceTerminator::Jump(next) = block.terminator
            {
                current = next.0;
            } else {
                break;
            }
        }
        let destination = if destinations[current] == usize::MAX {
            current
        } else {
            destinations[current]
        };
        for index in path.drain(..) {
            destinations[index] = destination;
            visiting[index] = false;
        }
    }
    destinations
}

fn clear_function(function: &mut SourceFunction, debug_bindings: bool) -> Liveness {
    let names: crate::ir::typed_ast::LocalMap<_> = function
        .locals
        .iter()
        .filter_map(|local| local.source_binding.map(|binding| (binding, local.id)))
        .collect();
    // Cleanup reads captured slots even when cancellation has no normal CFG
    // exit (for example, an infinite loop while holding a lock).
    // Only declared value arguments own their input slots. Lifted closure
    // captures and cleanup inputs borrow another activation's storage even
    // though their local binding is marked `parameter` for backend binding.
    let owned_parameters: HashSet<_> = function
        .params
        .iter()
        .filter(|parameter| !parameter.by_reference)
        .filter_map(|parameter| names.get(&parameter.name).copied())
        .collect();
    let mut captured = HashSet::new();
    for instruction in function.blocks.iter().flat_map(|block| &block.instrs) {
        match instruction {
            SourceInst::Defer { body, .. } => captured.extend(body.captures.iter().copied()),
            SourceInst::EnterDeferScope {
                lock: Some(slots), ..
            } => {
                captured.extend(slots.all_locals());
            }
            SourceInst::Compute { value, .. } => {
                // Task-borrowed slots retain their value until lexical scope exit.
                captured.extend(
                    task_arguments(value)
                        .iter()
                        .filter_map(LirOperand::borrowed_local),
                );
            }
            SourceInst::EnterDeferScope { lock: None, .. }
            | ir_variants!(
                SourceInst;
                Let, Assign, LeaveDeferScope, FlushDefers, RestoreCallPreparation, ClearScopeRoots, FieldAssign,
                IndexAssign, StaticFieldAssign, SuperInit, SelectInit, SelectProbe, SelectPick,
                SelectUnregister, SelectCommit, ReleaseLock, MatchTest, MatchBind, Expr
            ) => {}
        }
    }
    let mut clearable = vec![0u64; function.locals.len().div_ceil(64)];
    for local in &function.locals {
        if local.storage_kind != super::LirStorageKind::ReferenceCell
            && (!local.parameter || owned_parameters.contains(&local.id))
            && !captured.contains(&local.id)
            && !(debug_bindings && local.is_debug_binding())
            && (local.storage_kind == super::LirStorageKind::GcOwner
                || matches!(
                    local.ty,
                    crate::semantic::ids::SemanticType::String
                        | crate::semantic::ids::SemanticType::Array(_)
                        | crate::semantic::ids::SemanticType::Named(_)
                        | crate::semantic::ids::SemanticType::Generic(..)
                        | crate::semantic::ids::SemanticType::Fn(..)
                        | crate::semantic::ids::SemanticType::Closure(..)
                ))
        {
            liveness::insert(&mut clearable, local.id);
        }
    }
    let live_sets = Liveness::compute_named(&function.blocks, function.locals.len(), &names);
    let destinations = clear_destinations(&function.blocks);
    let mut entry_clears: Vec<HashSet<_>> = vec![HashSet::new(); function.blocks.len()];
    // Even an unused value argument is initialized/rooted before the first
    // poll. Release that owned slot on entry; referenced caller storage and
    // closure/cleanup captures are deliberately ineligible above.
    if !function.blocks.is_empty() {
        entry_clears[0].extend(function.locals.iter().filter_map(|local| {
            (local.parameter
                && liveness::contains(&clearable, local.id)
                && !liveness::contains(live_sets.live_in.row(0), local.id))
            .then_some(local.id)
        }));
    }
    let mut read = HashSet::new();
    let mut written = HashSet::new();
    let mut recovery_live = vec![0u64; clearable.len()];
    let mut live = vec![0u64; clearable.len()];
    function.parameter_clears.clear();
    for (index, block) in function.blocks.iter_mut().enumerate() {
        live.copy_from_slice(live_sets.live_out.row(index));
        // Recovery targets are successors, so `live` already contains their
        // live-in sets; the instruction walk below never removes them.
        recovery_live.fill(0);
        for target in &block.recovery {
            for (word, bits) in recovery_live
                .iter_mut()
                .zip(live_sets.live_in.row(target.0))
            {
                *word |= bits;
            }
        }
        clear_local_scratch(&mut read);
        terminator_uses(&block.terminator, &names, &mut read, &HashSet::new());
        read.iter().for_each(|&id| liveness::insert(&mut live, id));
        // A value needed on only one successor must be cleared on the other
        // edge, including when that successor suspends without reading it.
        // Captures and escaped task borrows were excluded above. Recovery
        // liveness remains part of each successor's live-in set.
        let targets = match &mut block.terminator {
            SourceTerminator::Jump(target) | SourceTerminator::Suspend { resume: target, .. } => {
                [Some(target), None]
            }
            SourceTerminator::Branch {
                then_block,
                else_block,
                ..
            } => [Some(then_block), Some(else_block)],
            SourceTerminator::Return(_) | SourceTerminator::CleanupReturn => [None, None],
        };
        for target in targets.into_iter().flatten() {
            let cleared = live
                .iter()
                .zip(live_sets.live_in.row(target.0))
                .zip(&clearable)
                .enumerate()
                .flat_map(|(word, ((live, next), clearable))| {
                    let mut bits = live & !next & clearable;
                    std::iter::from_fn(move || {
                        if bits == 0 {
                            return None;
                        }
                        let bit = bits.trailing_zeros();
                        bits &= bits - 1;
                        Some(super::LirLocalId((word * 64) as u32 + bit))
                    })
                });
            entry_clears[destinations[target.0]].extend(cleared);
        }
        let mut reversed = Vec::with_capacity(block.instrs.len());
        let mut parameters = Vec::new();
        for mut instruction in std::mem::take(&mut block.instrs).into_iter().rev() {
            // Eligible roots are now cleared at their last use or on a dead
            // incoming edge. Their lexical stores duplicate that work. Keep
            // captured/borrowed slots and scalar scope bookkeeping unchanged.
            if let SourceInst::ClearScopeRoots { locals } = &mut instruction {
                locals.retain(|&id| !liveness::contains(&clearable, id));
                if locals.is_empty() {
                    continue;
                }
            }
            clear_local_scratch(&mut read);
            clear_local_scratch(&mut written);
            instruction_use_def(&instruction, &names, &mut read, &mut written);
            let mut clear: Vec<_> = read
                .union(&written)
                .filter(|&&id| liveness::contains(&clearable, id) && !liveness::contains(&live, id))
                .copied()
                .collect();
            clear.sort_by_key(|id| id.0);
            let parameter_roots: Vec<_> = clear
                .iter()
                .filter(|id| owned_parameters.contains(id))
                .copied()
                .collect();
            clear.retain(|id| !owned_parameters.contains(id));
            if !parameter_roots.is_empty() {
                parameters.push(super::ParameterClear {
                    before_instruction: reversed.len(),
                    locals: parameter_roots,
                });
            }
            if !clear.is_empty() {
                reversed.push(SourceInst::ClearScopeRoots { locals: clear });
            }
            for &id in &written {
                if !liveness::contains(&recovery_live, id) {
                    liveness::remove(&mut live, id);
                }
            }
            read.iter().for_each(|&id| liveness::insert(&mut live, id));
            reversed.push(instruction);
        }
        reversed.reverse();
        if !parameters.is_empty() {
            parameters.reverse();
            for clear in &mut parameters {
                clear.before_instruction = reversed.len() - clear.before_instruction;
            }
            function.parameter_clears.insert(index, parameters);
        }
        block.instrs = reversed;
    }
    for (index, (block, clears)) in function.blocks.iter_mut().zip(entry_clears).enumerate() {
        if !clears.is_empty() {
            let (mut parameters, mut locals): (Vec<_>, Vec<_>) = clears
                .into_iter()
                .partition(|id| owned_parameters.contains(id));
            locals.sort_by_key(|id| id.0);
            if !locals.is_empty() {
                block
                    .instrs
                    .insert(0, SourceInst::ClearScopeRoots { locals });
                if let Some(clears) = function.parameter_clears.get_mut(&index) {
                    for clear in clears {
                        clear.before_instruction += 1;
                    }
                }
            }
            if !parameters.is_empty() {
                parameters.sort_by_key(|id| id.0);
                function.parameter_clears.entry(index).or_default().insert(
                    0,
                    super::ParameterClear {
                        before_instruction: 0,
                        locals: parameters,
                    },
                );
            }
        }
    }
    live_sets
}

#[cfg(test)]
mod tests {
    use super::super::{BlockId, SourceBlock};
    use super::*;

    fn assert_clear_follows_last_use(function: &SourceFunction, root: super::super::LirLocalId) {
        let names = function
            .locals
            .iter()
            .filter_map(|local| local.source_binding.map(|binding| (binding, local.id)))
            .collect();
        let mut read = HashSet::new();
        let mut written = HashSet::new();
        let mut checked = false;
        for block in &function.blocks {
            let last = block
                .instrs
                .iter()
                .enumerate()
                .filter_map(|(index, instruction)| {
                    read.clear();
                    written.clear();
                    instruction_use_def(instruction, &names, &mut read, &mut written);
                    read.contains(&root).then_some(index)
                })
                .last();
            if let Some(last) = last {
                assert!(
                    matches!(block.instrs.get(last+1), Some(SourceInst::ClearScopeRoots {locals}) if locals.contains(&root)),
                    "{} must clear immediately after final use in {:?}",
                    function.locals[root.0 as usize].name,
                    block.id
                );
                checked = true;
            }
        }
        assert!(checked, "must observe a real use before clearing {root:?}");
    }

    #[test]
    fn wide_selects_bound_scratch_work_across_narrow_instructions() {
        use super::super::async_liveness::SCRATCH_CAPACITY;
        use super::super::{LirLocal, LirLocalId, LirSelectOp, LirStorageKind};
        use crate::ir::optimize::{
            devirtualize_function_values, eliminate_dead_values, scalar_replace_objects,
        };
        use crate::semantic::ids::SemanticType as Type;

        let tokens = crate::lexer::Lexer::new("fn main() {}").tokenize().unwrap();
        let (ast, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty());
        let (hir, errors) = crate::ir::lower::lower_program(&ast);
        assert!(errors.is_empty());
        let mut function = super::super::lower_source_program(&hir)
            .functions
            .into_iter()
            .find(|f| f.name.is_free_named("main"))
            .unwrap();
        for (width, narrow) in [(32, 128), (256, 128), (256, 1024), (1024, 2048)] {
            let timer = LirLocalId(width);
            let chosen = LirLocalId(width + 1);
            function.locals = (0..=chosen.0)
                .map(|i| LirLocal {
                    capture_source: None,
                    source_binding: None,
                    source_scope: None,
                    id: LirLocalId(i),
                    name: format!("l{i}"),
                    ty: if i < width { Type::Bool } else { Type::I64 },
                    storage_kind: LirStorageKind::Value,
                    synthetic: false,
                    parameter: i == width,
                    source_span: None,
                })
                .collect();
            let ready: Vec<_> = (0..width).map(|i| Some(LirLocalId(i))).collect();
            // Forward passes see the wide definition first. The reverse
            // lifetime walk sees the wide read before the same narrow run.
            let mut instrs = vec![SourceInst::SelectProbe {
                span: crate::diagnostics::Span::new(0, 0, 1, 1),
                operations: vec![
                    LirSelectOp::Timeout {
                        millis: timer,
                        deadline: timer
                    };
                    width as usize
                ],
                ready: ready.clone(),
            }];
            instrs.extend((0..narrow).map(|_| SourceInst::SelectPick {
                ready: vec![Some(LirLocalId(0))],
                chosen,
            }));
            instrs.push(SourceInst::SelectPick { ready, chosen });
            function.blocks = vec![SourceBlock {
                id: BlockId(0),
                instrs,
                terminator: SourceTerminator::Return(None),
                recovery: vec![],
            }];
            // Sum the actual capacities of populated scratch tables as they
            // are reset. Every pass makes a fixed number of scans per table.
            let check = |pass, run: &mut dyn FnMut()| {
                SCRATCH_CAPACITY.set(0);
                run();
                let capacity = SCRATCH_CAPACITY.get();
                assert!(capacity >= narrow, "{pass} did not measure the narrow run");
                assert!(
                    capacity <= 96 * (width as usize + narrow),
                    "{pass}: {capacity}"
                );
                println!("{pass}, width={width}, narrow={narrow}, capacity={capacity}");
            };
            check("scalar replacement", &mut || {
                scalar_replace_objects(&mut function.blocks, &function.locals)
            });
            check("DCE including scalar replacement", &mut || {
                eliminate_dead_values(&mut function.blocks, &function.locals)
            });
            check("devirtualization", &mut || {
                devirtualize_function_values(&mut function, &HashMap::new())
            });
            check("last use including block liveness", &mut || {
                clear_function(&mut function, false);
            });
            assert_eq!(function.blocks[0].instrs.len(), narrow + 2);
        }
    }

    #[test]
    fn async_borrowed_gc_slots_clear_only_at_lexical_exit() {
        for count in [1, 8, 64, 128] {
            let mut source =
                String::from("fn read(x: &String) -> String { sleep(1); return x; } fn main() {");
            for i in 0..count {
                source.push_str(&format!(
                    "let p{i}: String = \"value\"; let t{i} = spawn read(&p{i});"
                ));
            }
            for i in 0..count {
                source.push_str(&format!("let r{i} = t{i}.join(); println(r{i});"));
            }
            source.push('}');
            let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
            let (ast, errors) = crate::parser::Parser::new(tokens).parse();
            assert!(errors.is_empty(), "{errors:?}");
            let (hir, errors) = crate::ir::lower::lower_program(&ast);
            assert!(errors.is_empty(), "{errors:?}");
            let program = super::super::lower_source_program(&hir);
            let main = program
                .functions
                .iter()
                .find(|f| f.name.to_string() == "main")
                .unwrap();
            let slots: HashSet<_> = main
                .locals
                .iter()
                .filter(|local| !local.synthetic && local.name.starts_with('p'))
                .map(|local| local.id)
                .collect();
            assert_eq!(slots.len(), count);
            let mut clears = HashMap::new();
            for inst in main.blocks.iter().flat_map(|block| &block.instrs) {
                if let SourceInst::ClearScopeRoots { locals } = inst {
                    for local in locals.iter().filter(|id| slots.contains(id)) {
                        *clears.entry(*local).or_insert(0) += 1;
                    }
                }
            }
            assert_eq!(clears.len(), count);
            assert!(clears.values().all(|&count| count == 1), "{clears:?}");
            println!("borrowed GC slots={count} lexical clears={count} premature clears=0");
        }
    }

    #[test]
    fn synchronous_gc_borrow_keeps_last_use_clearing() {
        let source = "fn read(x: &String) -> String { return x; } fn main() { let p: String = \"value\"; let r = read(&p); println(r); sleep(1); }";
        let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
        let (ast, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let (hir, errors) = crate::ir::lower::lower_program(&ast);
        assert!(errors.is_empty(), "{errors:?}");
        let program = super::super::lower_source_program(&hir);
        let main = program
            .functions
            .iter()
            .find(|f| f.name.to_string() == "main")
            .unwrap();
        let p = main
            .locals
            .iter()
            .find(|local| local.name == "p")
            .unwrap()
            .id;
        let clears = main.blocks.iter().flat_map(|block| &block.instrs).filter(|inst| matches!(inst, SourceInst::ClearScopeRoots { locals } if locals.contains(&p))).count();
        assert_eq!(clears, 1, "synchronous call must not extend root lifetime");
        assert_clear_follows_last_use(main, p);
    }

    #[test]
    fn async_source_root_clear_count_scales_with_last_uses() {
        for count in [1, 8, 64, 256] {
            let mut source = String::from("class Payload { pub value: i64; } fn main() {");
            for i in 0..count {
                source.push_str(&format!(
                    "let p{i} = new Payload({i}); yield(); println(p{i}.value);"
                ));
            }
            source.push_str("yield(); }");
            let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
            let (ast, errors) = crate::parser::Parser::new(tokens).parse();
            assert!(errors.is_empty(), "{errors:?}");
            let (hir, errors) = crate::ir::lower::lower_program(&ast);
            assert!(errors.is_empty(), "{errors:?}");
            let program = super::super::lower_source_program(&hir);
            let main = program
                .functions
                .iter()
                .find(|f| f.name.to_string() == "main")
                .unwrap();
            let source_roots: HashSet<_> = main
                .locals
                .iter()
                .filter(|local| !local.synthetic && local.name.starts_with('p'))
                .map(|local| local.id)
                .collect();
            assert_eq!(source_roots.len(), count);
            let clears: usize = main
                .blocks
                .iter()
                .flat_map(|block| &block.instrs)
                .filter_map(|inst| match inst {
                    SourceInst::ClearScopeRoots { locals } => {
                        Some(locals.iter().filter(|id| source_roots.contains(id)).count())
                    }
                    _ => None,
                })
                .sum();
            // Each source slot clears at last use, with no duplicate lexical store.
            assert_eq!(clears, count);
            for root in source_roots {
                assert_clear_follows_last_use(main, root);
            }
            println!("async source roots={count} clear stores={clears}");
        }
    }
    fn assert_dispatch_gc_borrows(setup: &str, call: &str, returns_task: bool, borrowed: bool) {
        for spawned in [false, true] {
            for count in [1, 8, 64, 128] {
                let mut source = format!(
                    "fn value_read(x: String) -> String {{ return read(&x); }} fn value_read_other(x: String) -> String {{ yield(); return read(&x); }} fn copied(x: String) -> String {{ yield(); return x; }} fn choose() -> bool {{ yield(); return true; }} fn read(x: &String) -> String {{ yield(); return x; }} fn read_other(x: &String) -> String {{ return x; }} pub open class Base {{ pub open fn start(self, x: &String) -> Task<String> {{ return spawn copied(x); }} pub open fn read(self, x: &String) -> String {{ return x; }} }} class Reader extends Base {{ pub override fn read(self, x: &String) -> String {{ yield(); return x; }} pub static fn read_static(x: &String) -> String {{ yield(); return x; }} }} fn main() {{ {setup}"
                );
                for i in 0..count {
                    let call =
                        call.replace("&p", &format!("{}p{i}", if borrowed { "&" } else { "" }));
                    source.push_str(&format!("let p{i}: String = \"value\";"));
                    if spawned {
                        source.push_str(&format!("let t{i} = spawn {call};"));
                    } else {
                        let completed = if returns_task {
                            format!("{call}.join()")
                        } else {
                            call
                        };
                        source.push_str(&format!("println({completed});"));
                    }
                }
                if spawned {
                    for i in 0..count {
                        let completed = if returns_task {
                            format!("t{i}.join().join()")
                        } else {
                            format!("t{i}.join()")
                        };
                        source.push_str(&format!("println({completed});"));
                    }
                }
                source.push('}');
                let (ast, errors) = crate::parser::Parser::new(
                    crate::lexer::Lexer::new(&source).tokenize().unwrap(),
                )
                .parse();
                assert!(errors.is_empty(), "{source}: {errors:?}");
                let mut checker = crate::semantic::TypeChecker::new();
                crate::register_prelude(&mut checker).unwrap();
                checker.check_program(&ast);
                assert!(checker.errors.is_empty(), "{source}: {:?}", checker.errors);
                let facts = crate::ir::lower::SemanticFacts::from_checker(&checker);
                let (hir, errors) = crate::ir::lower::lower_program_with(&ast, &facts);
                assert!(errors.is_empty(), "{source}: {errors:?}");
                let program = super::super::lower_source_program(&hir);
                let main = program
                    .functions
                    .iter()
                    .find(|function| function.name.is_free_named("main"))
                    .unwrap();
                let roots: HashSet<_> = main
                    .locals
                    .iter()
                    .filter(|local| !local.synthetic && local.name.starts_with('p'))
                    .map(|local| local.id)
                    .collect();
                assert_eq!(roots.len(), count);
                let mut clears = HashMap::new();
                for instruction in main.blocks.iter().flat_map(|block| &block.instrs) {
                    if let SourceInst::ClearScopeRoots { locals } = instruction {
                        for local in locals.iter().filter(|id| roots.contains(id)) {
                            *clears.entry(*local).or_insert(0) += 1;
                        }
                    }
                }
                assert_eq!(clears.len(), count);
                assert!(
                    clears.values().all(|&count| count == 1),
                    "{setup} {call}, spawn={spawned}: {clears:?}"
                );
                if !(spawned && borrowed) {
                    for root in roots {
                        assert_clear_follows_last_use(main, root);
                    }
                }
            }
        }
    }

    #[test]
    fn call_dispatch_gc_borrows_clear_after_completion_or_lexical_exit() {
        for (setup, call, returns_task) in [
            ("", "read(&p)", false),
            ("let reader = new Reader();", "reader.read(&p)", false),
            ("", "Reader::read_static(&p)", false),
            ("let reader: Base = new Reader();", "reader.read(&p)", false),
            ("let reader = new Reader();", "reader.start(&p)", true),
            ("let reader: Base = new Reader();", "reader.start(&p)", true),
        ] {
            assert_dispatch_gc_borrows(setup, call, returns_task, true);
        }
    }

    #[test]
    fn indirect_value_call_gc_roots_survive_nested_borrow() {
        assert_dispatch_gc_borrows(
            "let f = choose() ? value_read : value_read_other;",
            "f(&p)",
            false,
            false,
        );
    }

    #[test]
    fn reference_parameter_function_values_cannot_erase_borrow_modes() {
        use crate::diagnostics::ErrorCode;
        for binding in ["read", "choose() ? read : read_other"] {
            for argument in ["&p", "p"] {
                let source = format!(
                    "fn choose() -> bool {{ return true; }} fn read(x: &String) -> String {{ yield(); return x; }} fn read_other(x: &String) -> String {{ return x; }} fn main() {{ let f = {binding}; let p = \"value\"; println(f({argument})); }}"
                );
                let (ast, parse_errors) = crate::parser::Parser::new(
                    crate::lexer::Lexer::new(&source).tokenize().unwrap(),
                )
                .parse();
                assert!(parse_errors.is_empty(), "{parse_errors:?}");
                let mut checker = crate::semantic::TypeChecker::new();
                crate::register_prelude(&mut checker).unwrap();
                checker.check_program(&ast);
                if argument == "p" {
                    assert!(
                        checker
                            .errors
                            .iter()
                            .any(|error| error.code == ErrorCode::E1702),
                        "{source}: {:?}",
                        checker.errors
                    );
                } else {
                    assert!(checker.errors.is_empty(), "{source}: {:?}", checker.errors);
                }
            }
        }
    }

    #[test]
    fn edge_clears_preserve_recovery_and_unreachable_liveness() {
        use super::super::{LirLocal, LirLocalId, LirStorageKind};
        use crate::diagnostics::Span;
        use crate::ir::typed_ast::{HirExpr, HirExprKind};
        use crate::semantic::ids::SemanticType as Type;
        let (ast, errors) = crate::parser::Parser::new(
            crate::lexer::Lexer::new("fn main() {}").tokenize().unwrap(),
        )
        .parse();
        assert!(errors.is_empty());
        let (hir, errors) = crate::ir::lower::lower_program(&ast);
        assert!(errors.is_empty());
        let mut function = super::super::lower_source_program(&hir).functions.remove(0);
        function.locals = (0..2)
            .map(|id| LirLocal {
                capture_source: None,
                source_binding: None,
                source_scope: None,
                id: LirLocalId(id),
                name: format!("root{id}"),
                ty: Type::String,
                storage_kind: LirStorageKind::Value,
                synthetic: false,
                parameter: false,
                source_span: None,
            })
            .collect();
        let span = Span::new(0, 1, 1, 1);
        let write = |local, value| SourceInst::Compute {
            local: LirLocalId(local),
            value,
            span,
        };
        let block = |id, instrs, terminator, recovery| SourceBlock {
            id: BlockId(id),
            instrs,
            terminator,
            recovery,
        };
        function.blocks = vec![
            block(
                0,
                vec![write(0, LirRvalue::StringLiteral("before".into()))],
                SourceTerminator::Branch {
                    cond: HirExpr {
                        kind: HirExprKind::Bool(true),
                        ty: Type::Bool,
                        span,
                    },
                    then_block: BlockId(1),
                    else_block: BlockId(2),
                },
                vec![BlockId(3)],
            ),
            block(
                1,
                vec![write(0, LirRvalue::StringLiteral("after".into()))],
                SourceTerminator::Jump(BlockId(4)),
                vec![BlockId(3)],
            ),
            block(2, vec![], SourceTerminator::Jump(BlockId(4)), vec![]),
            block(
                3,
                vec![write(1, LirRvalue::Use(LirOperand::Local(LirLocalId(0))))],
                SourceTerminator::Return(None),
                vec![],
            ),
            block(4, vec![], SourceTerminator::Return(None), vec![]),
            block(
                5,
                vec![write(0, LirRvalue::StringLiteral("unreachable".into()))],
                SourceTerminator::Return(None),
                vec![],
            ),
        ];
        let solved = clear_function(&mut function, false);
        for index in [0, 1] {
            assert!(!function.blocks[index].instrs.iter().any(|instruction| matches!(instruction,SourceInst::ClearScopeRoots { locals } if locals.contains(&LirLocalId(0)))));
        }
        assert!(matches!(
            &function.blocks[3].instrs[0],
            SourceInst::Compute {
                value: LirRvalue::Use(_),
                ..
            }
        ));
        assert!(
            matches!(&function.blocks[3].instrs[1], SourceInst::ClearScopeRoots { locals } if locals.contains(&LirLocalId(0)))
        );
        assert!(
            matches!(&function.blocks[5].instrs[1], SourceInst::ClearScopeRoots { locals } if locals.contains(&LirLocalId(0)))
        );
        assert_eq!(
            function.blocks.len(),
            6,
            "dead edge stores share existing successors"
        );
        assert!(
            matches!(&function.blocks[4].instrs[0], SourceInst::ClearScopeRoots { locals } if locals.contains(&LirLocalId(0)))
        );
        let recomputed = Liveness::compute(&function.blocks, &function.locals);
        assert_eq!(solved.live_in, recomputed.live_in);
        assert_eq!(solved.live_out, recomputed.live_out);
    }
}
