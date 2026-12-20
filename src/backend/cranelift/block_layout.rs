//! Machine-code block placement policy.
//!
//! Cranelift lowers blocks in the reverse postorder of a successor DFS and
//! sinks only blocks marked cold (or ending in a trap) to the end of the
//! function. Two code-generation facts therefore decide what sits inside a
//! hot loop:
//!
//! * A slow path marked cold usually continues through blocks that its
//!   runtime call creates (cancellation and panic-depth checks). Those are not
//!   cold by themselves, so they stay in the middle of the hot code, and the
//!   fast path jumps over them. [`sink_cold_regions`] marks every block that
//!   is reachable only through cold blocks as cold.
//! * The DFS places a two-way branch's *second* successor immediately after
//!   it. [`lir_loop_depths`] lets the LIR emitter orient a branch so the
//!   successor that stays inside more call-free loops is the fall-through,
//!   placing such a loop's body after its header and its exit after the loop.
//!
//! Both only change placement; no instruction executes differently.
//!
//! Orientation is limited to loops that call no compiled function. It also changes the
//! dominator-tree visiting order of
//! Cranelift's egraph elaboration: once a loop's body is visited before its
//! exit, Cranelift hoists argument-free values such as the `func_addr` targets
//! of guarded interface dispatch out of the loop. Across the loop's calls each
//! one then holds a callee-saved register, and the loop's own state spills to
//! the stack (virtual_dispatch: 57 -> 67 ms). A loop that calls keeps the
//! source order, whose exit-first visit leaves those values at their uses.
//! Runtime helpers behind inline fast paths, such as an array push, do not
//! count.

use crate::ir::lowered::{LirFunction, LirInst, LirRvalue, Terminator};
use cranelift_codegen::entity::EntitySet;
use cranelift_codegen::ir::Function;

/// Mark every block that is not reachable from the entry without passing
/// through an (effectively) cold block as cold. O(blocks + edges).
pub(super) fn sink_cold_regions(func: &mut Function) {
    let Some(entry) = func.layout.entry_block() else {
        return;
    };
    let mut hot = EntitySet::new();
    let mut pending = vec![entry];
    hot.insert(entry);
    while let Some(block) = pending.pop() {
        for succ in func.block_successors(block) {
            if !func.is_effectively_cold(succ) && hot.insert(succ) {
                pending.push(succ);
            }
        }
    }
    let cold: Vec<_> = func
        .layout
        .blocks()
        .filter(|&block| !hot.contains(block))
        .collect();
    for block in cold {
        func.layout.set_cold(block);
    }
    if *crate::diagnostic_settings::PANIC_DEPTH_LOAD_LOG {
        use cranelift_codegen::ir::{InstructionData, Opcode, Value, ValueDef};
        // Offset of a load from the pinned generated context, if `inst` is one.
        let context_load = |inst| match func.dfg.insts[inst] {
            InstructionData::Load {
                opcode: Opcode::Load,
                arg,
                offset,
                ..
            } => match func.dfg.value_def(arg) {
                ValueDef::Result(def, _)
                    if func.dfg.insts[def].opcode() == Opcode::GetPinnedReg =>
                {
                    Some(i32::from(offset))
                }
                _ => None,
            },
            _ => None,
        };
        let defined_by_context_load = |value: Value| match func.dfg.value_def(value) {
            ValueDef::Result(def, _) => context_load(def),
            _ => None,
        };
        for block in func.layout.blocks() {
            for inst in func.layout.block_insts(block) {
                match context_load(inst) {
                    Some(willow_abi::generated_context::PANIC_DEPTH_OFFSET) => {
                        eprintln!("[panic-depth-load]")
                    }
                    Some(willow_abi::generated_context::GC_STOP_OFFSET) => {
                        eprintln!("[sync-gate-load]")
                    }
                    _ => {}
                }
                // The mark-phase cell pointer is read from the context once per
                // function; each store site then atomically loads the phase
                // byte through it. Report those per-site phase loads.
                if let InstructionData::LoadNoOffset {
                    opcode: Opcode::AtomicLoad,
                    arg,
                    ..
                } = func.dfg.insts[inst]
                    && defined_by_context_load(arg)
                        == Some(willow_abi::generated_context::MARK_PHASE_OFFSET)
                {
                    eprintln!("[mark-phase-load]")
                }
            }
        }
    }
    #[cfg(test)]
    CAPTURE.with(|capture| {
        if let Some(functions) = capture.borrow_mut().as_mut() {
            functions.push(func.clone());
        }
    });
}

#[cfg(test)]
thread_local! {
    /// Final CLIF of every function placed while a test capture is active.
    static CAPTURE: std::cell::RefCell<Option<Vec<Function>>> = const { std::cell::RefCell::new(None) };
    static ENTRY_CAPTURE_START: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static ENTRY_FUNCTION_IDS: std::cell::RefCell<std::collections::HashMap<String, u32>> = std::cell::RefCell::new(std::collections::HashMap::new());
}

#[cfg(test)]
pub(super) fn mark_entry_capture_start() {
    CAPTURE.with(|capture| {
        ENTRY_CAPTURE_START.with(|start| start.set(capture.borrow().as_ref().map_or(0, Vec::len)));
    });
}

#[cfg(test)]
pub(super) fn mark_entry_function_id(name: &str, id: u32) {
    if CAPTURE.with(|capture| capture.borrow().is_some()) {
        ENTRY_FUNCTION_IDS.with(|ids| {
            ids.borrow_mut().insert(name.to_owned(), id);
        });
    }
}

/// Loop nesting of each LIR block.
pub(super) struct LoopDepths {
    /// The number of loops containing the block.
    pub(super) all: Vec<u32>,
    /// The number of those loops whose every block ends in a jump or branch
    /// and calls no compiled function ([`calls_compiled_code`]).
    pub(super) call_free: Vec<u32>,
}

/// Whether `inst` calls a compiled Willow function or method. Intrinsics and
/// runtime helpers do not count: an array push or index keeps its runtime call
/// on a cold slow path, and their callees are not dispatch targets.
fn calls_compiled_code(inst: &LirInst) -> bool {
    matches!(
        inst,
        LirInst::Compute {
            value: LirRvalue::DirectCall { .. }
                | LirRvalue::IndirectCall { .. }
                | LirRvalue::StaticCall { .. }
                | LirRvalue::MethodCall { .. }
                | LirRvalue::ConstructorCall { .. },
            ..
        }
    )
}

/// The DFS-backedge loops containing each LIR block. A loop is the set of
/// blocks that reach a backedge source without passing its header, so the
/// work is O((blocks + edges) * loop nesting depth + instructions).
pub(super) fn lir_loop_depths(f: &LirFunction) -> LoopDepths {
    let n = f.blocks.len();
    let block_call_free: Vec<bool> = f
        .blocks
        .iter()
        .map(|block| {
            matches!(
                block.terminator,
                Terminator::Jump(_) | Terminator::Branch { .. }
            ) && !block.instrs.iter().any(calls_compiled_code)
        })
        .collect();
    let successors: Vec<Vec<usize>> = f
        .blocks
        .iter()
        // Recovery edges are panic paths and emit no branch to orient.
        .map(super::lir_gen::lir_block_successors)
        .collect();
    let mut predecessors = vec![Vec::new(); n];
    for (block, edges) in successors.iter().enumerate() {
        for &target in edges {
            predecessors[target].push(block);
        }
    }
    // Iterative DFS from the entry; an edge into a block still on the stack
    // closes a loop at that header.
    let mut backedges: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut color = vec![0u8; n];
    if n > 0 {
        color[0] = 1;
        let mut stack = vec![(0usize, 0usize)];
        while let Some((block, next)) = stack.last_mut() {
            let block = *block;
            if *next == successors[block].len() {
                color[block] = 2;
                stack.pop();
                continue;
            }
            let target = successors[block][*next];
            *next += 1;
            match color[target] {
                0 => {
                    color[target] = 1;
                    stack.push((target, 0));
                }
                1 => backedges[target].push(block),
                _ => {}
            }
        }
    }
    let mut depths = LoopDepths {
        all: vec![0u32; n],
        call_free: vec![0u32; n],
    };
    // `mark[b] == header + 1` records membership in the current loop
    // without clearing a per-loop set.
    let mut mark = vec![0usize; n];
    let mut pending = Vec::new();
    let mut body = Vec::new();
    for (header, sources) in backedges.iter().enumerate() {
        if sources.is_empty() {
            continue;
        }
        mark[header] = header + 1;
        body.clear();
        body.push(header);
        pending.extend(sources.iter().copied());
        while let Some(block) = pending.pop() {
            if mark[block] == header + 1 {
                continue;
            }
            mark[block] = header + 1;
            body.push(block);
            pending.extend(predecessors[block].iter().copied());
        }
        let call_free = body.iter().all(|&block| block_call_free[block]);
        for &block in &body {
            depths.all[block] += 1;
            depths.call_free[block] += u32::from(call_free);
        }
    }
    depths
}

/// Whether a LIR `Branch` should be emitted with its targets swapped so the
/// `then` successor, which stays inside more call-free loops, is placed after
/// it.
pub(super) fn prefer_then_fallthrough(f: &LirFunction, depths: &LoopDepths, block: usize) -> bool {
    let Terminator::Branch {
        then_block,
        else_block,
        ..
    } = &f.blocks[block].terminator
    else {
        return false;
    };
    depths.call_free[then_block.0] > depths.call_free[else_block.0]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CompilerOptions;
    use cranelift_codegen::dominator_tree::DominatorTree;
    use cranelift_codegen::flowgraph::ControlFlowGraph;
    use cranelift_codegen::ir::{Block, Opcode};

    #[test]
    fn scalar_prefix_dispatch_expansion_is_bounded_across_call_sites() {
        let mut base = 0;
        for sites in [1, 8, 32] {
            let source = format!(
                "fn plain(x:i64)->i64 {{ return x; }} fn waiting(x:i64)->i64 {{ if x < 0 {{ yield(); }} return x; }} fn probe(f:fn(i64)->i64, x:i64)->i64 {{ let mut n=x; {} return n; }} fn main() {{ println(probe(plain, 7)); println(probe(waiting, 8)); }}",
                "n=f(n);".repeat(sites)
            );
            super::super::indirect_leaf::PREFIX_WORK.with(|w| w.set((0, 0, 0)));
            let functions = compiled_functions(&source);
            let work = super::super::indirect_leaf::PREFIX_WORK.with(std::cell::Cell::get);
            assert_eq!(work.0, 1, "one expanded site per caller: {work:?}");
            assert_eq!(work.1, 2, "both scalar return paths: {work:?}");
            let instructions: usize = functions
                .iter()
                .map(|f| {
                    f.layout
                        .blocks()
                        .map(|b| f.layout.block_insts(b).count())
                        .sum::<usize>()
                })
                .sum();
            if sites == 1 {
                base = instructions;
            }
            assert!(
                instructions <= base * sites,
                "sites={sites} instructions={instructions} base={base}"
            );
            eprintln!(
                "scalar-prefix sites={sites} expansions={} paths={} scalar_operations={} generated_instructions={instructions}",
                work.0, work.1, work.2
            );
        }
    }

    fn compiled_functions(source: &str) -> Vec<Function> {
        compiled_function_scopes(source).1
    }

    fn compiled_function_scopes(source: &str) -> (Vec<Function>, Vec<Function>) {
        ENTRY_CAPTURE_START.with(|start| start.set(0));
        ENTRY_FUNCTION_IDS.with(|ids| ids.borrow_mut().clear());
        CAPTURE.with(|capture| *capture.borrow_mut() = Some(Vec::new()));
        super::super::emit_interface::tests::compile_fixture_with(
            source,
            &CompilerOptions::release(),
        );
        let mut modules =
            CAPTURE.with(|capture| capture.borrow_mut().take().expect("capture active"));
        let entry = modules.split_off(ENTRY_CAPTURE_START.with(|start| start.get()));
        (modules, entry)
    }

    /// Inspect the declared native body, excluding task init/spawn adapters
    /// and the main driver. Resolve identity from declarations, not emission order.
    fn compiled_named_function(source: &str, name: &str) -> Vec<Function> {
        let functions = compiled_functions(source);
        let id = ENTRY_FUNCTION_IDS.with(|ids| ids.borrow()[name]);
        let functions: Vec<_> = functions
            .into_iter()
            .filter(|function| {
                matches!(&function.name, cranelift_codegen::ir::UserFuncName::User(symbol)
                if symbol.index == id)
            })
            .collect();
        assert_eq!(functions.len(), 1, "one native body for {name}");
        functions
    }

    #[test]
    fn confined_array_machine_code_scales_with_loop_count() {
        let mut previous = None;
        for loops in [4, 16, 64] {
            let mut source = String::from("fn main() { let xs = [1,2,3]; let mut sum = 0;");
            for n in 0..loops {
                source.push_str(&format!("let mut index_{n} = 0; while index_{n} < xs.len() {{ sum = sum + xs[index_{n}]; index_{n} = index_{n} + 1; }}"));
            }
            source.push_str("println(sum); }");
            let functions = compiled_named_function(&source, "main");
            let f = &functions[0];
            let blocks = f.layout.blocks().count();
            let instructions: usize = f
                .layout
                .blocks()
                .map(|b| f.layout.block_insts(b).count())
                .sum();
            eprintln!(
                "confined array generated loops={loops} blocks={blocks} instructions={instructions}"
            );
            if let Some((old_loops, old_instructions)) = previous {
                assert!(
                    instructions * old_loops <= old_instructions * loops,
                    "superlinear generated code"
                );
            }
            previous = Some((loops, instructions));
        }
    }

    #[test]
    fn multi_output_descriptor_stores_scale_linearly() {
        let mut fixed_stores = None;
        for arguments in [2, 8, 32, 128] {
            let values = std::iter::repeat_n("n", arguments)
                .collect::<Vec<_>>()
                .join(", ");
            let source =
                format!("fn show(n: i64) {{ println({values}); }} fn main() {{ show(42); }}");
            let functions = compiled_named_function(&source, "show");
            let function = &functions[0];
            let stores = function
                .layout
                .blocks()
                .flat_map(|block| function.layout.block_insts(block))
                .filter(|&inst| function.dfg.insts[inst].opcode() == Opcode::Store)
                .count();
            let fixed = *fixed_stores.get_or_insert(stores - 2 * arguments);
            assert_eq!(stores, 2 * arguments + fixed, "{}", function.display());
            eprintln!("arguments={arguments} descriptor_stores={stores}");
        }
    }

    fn helper_publication_symbols(function: &Function) -> Vec<cranelift_codegen::ir::GlobalValue> {
        use cranelift_codegen::ir::{InstructionData, ValueDef};
        let mut symbols = Vec::new();
        for block in function.layout.blocks() {
            for inst in function.layout.block_insts(block) {
                let InstructionData::Store { offset, args, .. } = function.dfg.insts[inst] else {
                    continue;
                };
                if i32::from(offset) != willow_abi::generated_context::HELPER_OFFSET {
                    continue;
                }
                let ValueDef::Result(address, _) = function.dfg.value_def(args[1]) else {
                    continue;
                };
                if function.dfg.insts[address].opcode() != Opcode::GetPinnedReg {
                    continue;
                }
                let ValueDef::Result(value, _) = function.dfg.value_def(args[0]) else {
                    panic!("helper descriptor must be a static symbol");
                };
                let InstructionData::UnaryGlobalValue {
                    opcode: Opcode::SymbolValue,
                    global_value,
                } = function.dfg.insts[value]
                else {
                    panic!("helper descriptor must be a static symbol");
                };
                symbols.push(global_value);
            }
        }
        symbols
    }

    #[test]
    fn cold_helper_publications_share_one_symbol_per_function() {
        use std::collections::HashSet;
        for sites in [1, 8, 32] {
            // Recursion prevents the runtime-only helper proof. Each array
            // access has cold fault/publication paths, but none needs a
            // distinct address for the enclosing function's descriptor.
            let source = format!(
                "import std::collections::Array;
                fn fib(n: i64) -> i64 {{
                    if n < 2 {{ return n; }} return fib(n - 1) + fib(n - 2);
                }}
                fn probe() {{ let xs: Array<i64> = []; xs.push(1);
                    let mut total = fib(4); let mut i = 0; {} println(total); }}",
                "i = 0; while i < xs.len() { total = total + xs[i]; i = i + 1; }".repeat(sites)
            );
            let source = format!("{source} fn main() {{ probe(); }}");
            let functions = compiled_named_function(&source, "probe");
            let mut publications = 0;
            for function in &functions {
                let symbols = helper_publication_symbols(function);
                publications += symbols.len();
                let unique: HashSet<_> = symbols.into_iter().collect();
                assert!(unique.len() <= 1, "{sites} sites: {unique:?}");
            }
            assert!(publications > sites, "cold publications were not exercised");
            let main_source = source
                .replace("fn main() { probe(); }", "")
                .replace("fn probe()", "fn main()");
            let main_functions = compiled_named_function(&main_source, "main");
            let main_publications: usize = main_functions
                .iter()
                .map(|function| {
                    let symbols = helper_publication_symbols(function);
                    assert!(symbols.iter().collect::<HashSet<_>>().len() <= 1);
                    symbols.len()
                })
                .sum();
            assert_eq!(
                main_publications, publications,
                "main preserves cold publications"
            );
        }
    }

    #[test]
    fn scalar_array_growth_publishes_helper_only_at_entry() {
        for sites in [1, 8, 32] {
            let source = format!(
                "import std::collections::Array;
                fn probe() {{ let xs: Array<i64> = []; {}
                    let mut i = 0;
                    while i < xs.len() {{ xs[i] = xs[i] + 1; i = i + 1; }}
                    println(xs[0]); }}",
                "xs.push(1);".repeat(sites)
            );
            let source = format!("{source} fn main() {{ probe(); }}");
            let functions = compiled_named_function(&source, "probe");
            let publications: usize = functions
                .iter()
                .map(|function| helper_publication_symbols(function).len())
                .sum();
            assert_eq!(publications, 1, "{sites} source Array.push sites");
            let main_source = source
                .replace("fn main() { probe(); }", "")
                .replace("fn probe()", "fn main()");
            let main_publications: usize = compiled_named_function(&main_source, "main")
                .iter()
                .map(|function| helper_publication_symbols(function).len())
                .sum();
            assert_eq!(main_publications, 1, "{sites} main Array.push sites");
        }
    }

    /// Every indirect call site of a function shares one panic-depth
    /// snapshot slot, so the frame does not grow with the number of sites.
    #[test]
    fn indirect_call_sites_share_one_frame_slot() {
        let frame = |sites: usize| {
            let source = format!(
                "fn probe(f: fn(i64) -> i64) -> i64 {{ let mut n = 1; {} return n; }}
                fn inc(x: i64) -> i64 {{ return x + 1; }}
                fn main() {{ println(probe(inc)); println(probe(|x: i64| x * 2)); }}",
                "n = n + f(n);".repeat(sites)
            );
            let functions = compiled_functions(&source);
            let probe = functions
                .iter()
                .max_by_key(|f| {
                    f.layout
                        .blocks()
                        .flat_map(|b| f.layout.block_insts(b))
                        .filter(|&i| f.dfg.insts[i].opcode() == Opcode::CallIndirect)
                        .count()
                })
                .expect("compiled probe");
            let indirect = probe
                .layout
                .blocks()
                .flat_map(|b| probe.layout.block_insts(b))
                .filter(|&i| probe.dfg.insts[i].opcode() == Opcode::CallIndirect)
                .count();
            assert_eq!(indirect, sites);
            probe
                .sized_stack_slots
                .values()
                .map(|slot| slot.size)
                .sum::<u32>()
        };
        let one = frame(1);
        assert_eq!(frame(8), one);
        assert_eq!(frame(32), one);
    }

    #[test]
    fn closed_world_interface_ir_and_analysis_scale() {
        use super::super::emit_interface::INTERFACE_WORK;
        for targets in [1, 2, 4, 5, 32] {
            for sites in [1, 8, 32] {
                let classes: String = (0..targets).map(|i| format!(
                    "class C{i} implements Value {{ pub fn get(self) -> i64 {{ return {i}; }} }}"
                )).collect();
                let source = format!(
                    "interface Value {{ fn get(self) -> i64; }} {classes}
                    fn probe(v: Value) -> i64 {{ let mut n = 0; {} return n; }} fn main() {{}}",
                    "n = n + v.get();".repeat(sites)
                );
                INTERFACE_WORK.with(|w| w.set([0; 2]));
                let functions = compiled_named_function(&source, "probe");
                assert_eq!(INTERFACE_WORK.with(|w| w.get()), [sites, targets]);
                let indirect = functions
                    .iter()
                    .flat_map(|f| {
                        f.layout.blocks().flat_map(move |b| {
                            f.layout.block_insts(b).map(move |i| &f.dfg.insts[i])
                        })
                    })
                    .filter(|i| i.opcode() == Opcode::CallIndirect)
                    .count();
                let addresses = functions
                    .iter()
                    .flat_map(|f| {
                        f.layout.blocks().flat_map(move |b| {
                            f.layout.block_insts(b).map(move |i| &f.dfg.insts[i])
                        })
                    })
                    .filter(|i| i.opcode() == Opcode::FuncAddr)
                    .count();
                assert_eq!(indirect, if targets == 1 { 0 } else { sites });
                // One bounded guarded site per body; later sites stay indirect.
                assert_eq!(
                    addresses,
                    if (2..=4).contains(&targets) {
                        targets
                    } else {
                        0
                    }
                );
                eprintln!(
                    "closed-world targets={targets} sites={sites} queries={sites} slot_visits={targets} indirect={indirect} guards={addresses}"
                );
                if targets == 1 && sites == 1 {
                    for f in &functions {
                        eprintln!("{}", f.display());
                    }
                }
            }
        }
    }

    #[test]
    fn closed_world_open_singleton_bypasses_redispatch_thunk() {
        for extra in ["", "class Child extends C {}"] {
            let functions = compiled_functions(&format!(
                "interface Value {{ fn get(self) -> i64; }}
                 open class C implements Value {{ pub open fn get(self) -> i64 {{ return 7; }} }}
                 {extra} fn probe(v: Value) -> i64 {{ return v.get(); }} fn main() {{}}"
            ));
            // Thunks are defined separately, outside body layout capture.
            assert!(
                !functions
                    .iter()
                    .flat_map(|f| f
                        .layout
                        .blocks()
                        .flat_map(move |b| f.layout.block_insts(b).map(move |i| &f.dfg.insts[i])))
                    .any(|i| i.opcode() == Opcode::CallIndirect)
            );
        }
    }

    #[test]
    fn closed_world_shared_thunk_analysis_chain_fanout_and_methods() {
        use super::super::emit_interface::{DESCENDANT_WORK, INTERFACE_WORK};
        for chain in [false, true] {
            for types in [8, 32, 128] {
                for methods in [1, 4] {
                    let declarations: String = (0..methods)
                        .map(|m| format!("fn m{m}(self) -> i64;"))
                        .collect();
                    let bodies: String = (0..methods)
                        .map(|m| format!("pub open fn m{m}(self) -> i64 {{ return {m}; }}"))
                        .collect();
                    let mut source = format!(
                        "interface Value {{ {declarations} }} open class C0 implements Value {{ {bodies} }}"
                    );
                    for i in 1..types {
                        let parent = if chain { i - 1 } else { 0 };
                        source.push_str(&format!("open class C{i} extends C{parent} {{}}"));
                    }
                    for f in 0..4 {
                        let calls: String = (0..methods)
                            .map(|m| format!("n = n + v.m{m}();").repeat(8))
                            .collect();
                        source.push_str(&format!(
                            "fn probe{f}(v: Value) -> i64 {{ let mut n = 0; {calls} return n; }}"
                        ));
                    }
                    source.push_str("fn main() {}");
                    INTERFACE_WORK.with(|w| w.set([0; 2]));
                    DESCENDANT_WORK.with(|w| w.set([0; 2]));
                    compiled_functions(&source);
                    // Every subclass inherits `implements Value` and so owns a
                    // slot target; each target is visited once per method.
                    assert_eq!(
                        INTERFACE_WORK.with(|w| w.get()),
                        [32 * methods, types * methods]
                    );
                    assert_eq!(
                        DESCENDANT_WORK.with(|w| w.get()),
                        [types - 1, (types - 1) * methods]
                    );
                    eprintln!(
                        "closed-world shape={} types={types} methods={methods} calls={} slot_visits={} built_edges={} visited_edges={}",
                        if chain { "chain" } else { "fanout" },
                        32 * methods,
                        INTERFACE_WORK.with(|w| w.get()[1]),
                        types - 1,
                        (types - 1) * methods
                    );
                }
            }
        }
    }

    #[test]
    fn stack_helper_publications_do_not_scale_with_runtime_call_sites() {
        use cranelift_codegen::ir::{InstructionData, ValueDef};
        let mut baseline = None;
        for sites in [1, 8, 32, 128] {
            let source = format!(
                "fn work(n: i64) {{
                 let mut i: i64 = 0; while i < n {{ {} i = i + 1; }}
                 }} fn main() {{ work(1); }}",
                "println(i); println(\"x\");".repeat(sites),
            );
            let functions = compiled_functions(&source);
            let mut counts = Vec::new();
            for function in functions {
                let mut publications = 0;
                for block in function.layout.blocks() {
                    for inst in function.layout.block_insts(block) {
                        let InstructionData::Store { args, offset, .. } = function.dfg.insts[inst]
                        else {
                            continue;
                        };
                        if i32::from(offset) != willow_abi::generated_context::HELPER_OFFSET {
                            continue;
                        }
                        let ValueDef::Result(context, _) = function.dfg.value_def(args[1]) else {
                            continue;
                        };
                        if function.dfg.insts[context].opcode() != Opcode::GetPinnedReg {
                            continue;
                        }
                        publications += 1;
                    }
                }
                counts.push(publications);
            }
            assert!(counts.iter().any(|&count| count > 0));
            if let Some(baseline) = &baseline {
                assert_eq!(&counts, baseline, "sites={sites}");
            } else {
                baseline = Some(counts.clone());
            }
            println!("sites={sites} publications_per_function={counts:?}");
        }
    }

    /// Cranelift's emission order: the CFG reverse postorder with every
    /// effectively cold block sunk to the end (`BlockLoweringOrder` and
    /// `VCode` emission). Edge-split blocks are omitted.
    fn emission_order(func: &Function, domtree: &DominatorTree) -> Vec<Block> {
        let (hot, cold): (Vec<Block>, Vec<Block>) = domtree
            .cfg_rpo()
            .copied()
            .partition(|&block| !func.is_effectively_cold(block));
        hot.into_iter().chain(cold).collect()
    }

    #[derive(Debug)]
    struct LoopShape {
        hot_blocks: usize,
        contiguous: bool,
        hot_calls: usize,
        /// Memory reads and writes on the hot blocks, stack slots included.
        hot_loads: usize,
        hot_stores: usize,
        /// Hot branches on a value a call returned, such as a null test of
        /// the poll counter.
        call_result_branches: usize,
        unsigned_bounds: usize,
        signed_remainders: usize,
    }

    /// Every natural loop's hot blocks, their placement and their calls.
    fn loop_shapes(func: &Function) -> Vec<LoopShape> {
        let cfg = ControlFlowGraph::with_function(func);
        let domtree = DominatorTree::with_function(func, &cfg);
        let order = emission_order(func, &domtree);
        let position = |block: Block| order.iter().position(|&b| b == block).unwrap();
        let mut shapes = Vec::new();
        for &header in domtree.cfg_rpo() {
            let latches: Vec<Block> = cfg
                .pred_iter(header)
                .map(|pred| pred.block)
                .filter(|&pred| domtree.block_dominates(header, pred))
                .collect();
            if latches.is_empty() {
                continue;
            }
            let mut body = vec![header];
            let mut pending = latches;
            while let Some(block) = pending.pop() {
                if !body.contains(&block) {
                    body.push(block);
                    pending.extend(cfg.pred_iter(block).map(|pred| pred.block));
                }
            }
            let hot: Vec<Block> = body
                .into_iter()
                .filter(|&block| !func.is_effectively_cold(block))
                .collect();
            let mut positions: Vec<usize> = hot.iter().map(|&block| position(block)).collect();
            positions.sort_unstable();
            let insts: Vec<_> = hot
                .iter()
                .flat_map(|&block| func.layout.block_insts(block))
                .collect();
            let opcode = |inst| func.dfg.insts[inst].opcode();
            let call_results: Vec<_> = func
                .layout
                .blocks()
                .flat_map(|block| func.layout.block_insts(block))
                .filter(|&inst| opcode(inst).is_call())
                .flat_map(|inst| func.dfg.inst_results(inst).iter().copied())
                .collect();
            shapes.push(LoopShape {
                unsigned_bounds: insts
                    .iter()
                    .filter(|&&inst| {
                        func.dfg
                            .display_inst(inst)
                            .to_string()
                            .contains("icmp.i64 uge")
                    })
                    .count(),
                signed_remainders: insts
                    .iter()
                    .filter(|&&inst| opcode(inst) == Opcode::Srem)
                    .count(),
                hot_blocks: hot.len(),
                contiguous: positions.windows(2).all(|pair| pair[1] == pair[0] + 1),
                hot_calls: insts.iter().filter(|&&inst| opcode(inst).is_call()).count(),
                hot_loads: insts
                    .iter()
                    .filter(|&&inst| opcode(inst).can_load())
                    .count(),
                hot_stores: insts
                    .iter()
                    .filter(|&&inst| opcode(inst).can_store())
                    .count(),
                call_result_branches: insts
                    .iter()
                    .filter(|&&inst| opcode(inst) == Opcode::Brif)
                    .filter(|&&inst| {
                        let cond = func.dfg.inst_args(inst)[0];
                        call_results.contains(&cond)
                    })
                    .count(),
            });
        }
        shapes
    }

    #[test]
    fn source_array_helper_loops_are_shared_across_calls() {
        // Generic source methods are instantiated on demand, so only the
        // reached `fill` helper contributes its single loop, once.
        for calls in [1, 8, 32] {
            let source = format!(
                "fn main() {{ let xs = [1]; {} }}",
                "xs.fill(2);".repeat(calls)
            );
            let (modules, entry) = compiled_function_scopes(&source);
            assert_eq!(modules.iter().flat_map(loop_shapes).count(), 1);
            assert_eq!(entry.iter().flat_map(loop_shapes).count(), 0);
        }
    }

    fn assert_compact_loops(source: &str, expected_loops: usize) -> Vec<LoopShape> {
        // These perspectives pin the general array path. Confined arrays use
        // rotated/unrolled loops, covered by confined_array_machine_code_scales_with_loop_count.
        let source = format!(
            "{} fn observe(xs: Array<i64>) -> i64 {{ return xs.len(); }}",
            source.replace("let mut i", "observe(values); let mut i")
        );
        let source = source.as_str();
        let native_source = format!(
            "{} fn main() {{ probe(); }}",
            source.replace("fn main()", "fn probe()")
        );
        let shapes: Vec<LoopShape> = compiled_named_function(&native_source, "probe")
            .iter()
            .flat_map(loop_shapes)
            .collect();
        assert_eq!(shapes.len(), expected_loops, "{source}: {shapes:?}");
        let main_shapes: Vec<_> = compiled_named_function(source, "main")
            .iter()
            .flat_map(loop_shapes)
            .collect();
        assert_eq!(main_shapes.len(), expected_loops, "main: {source}");
        for (native, main) in shapes.iter().zip(&main_shapes) {
            assert_eq!(
                (
                    main.hot_loads,
                    main.hot_stores,
                    main.unsigned_bounds,
                    main.signed_remainders
                ),
                (
                    native.hot_loads,
                    native.hot_stores,
                    native.unsigned_bounds,
                    native.signed_remainders
                ),
                "nonwaiting main must preserve native loop costs: {source}"
            );
        }
        for shape in shapes.iter().chain(&main_shapes) {
            assert!(shape.hot_blocks > 0);
            assert!(
                shape.contiguous,
                "a hot loop is split by other code: {shape:?}\n{source}"
            );
            assert_eq!(
                shape.hot_calls, 0,
                "a hot loop calls the runtime:\n{source}"
            );
            assert_eq!(
                shape.call_result_branches, 0,
                "a hot loop branches on a runtime call's result:\n{source}"
            );
        }
        shapes
    }

    // The array_read_sum_only phase: inline len/index slow paths
    // and the safepoint runtime calls must all sit outside the hot loop. Per
    // trip the read loop loads the GC stop flag, the owner
    // from its root slot, the length, the buffer and the element. The poll
    // countdown stays in a register, so there are no hot stores: the receiver temporaries need no root stores, and
    // the index reuses the length and owner the condition loaded.
    #[test]
    fn array_read_loop_is_contiguous_and_call_free() {
        let shapes = assert_compact_loops(
            "import std::collections::Array;
            fn main() {
                let values: Array<i64> = [];
                let mut i: i64 = 0;
                while i < 1000 { values.push(i % 10); i = i + 1; }
                let mut sum: i64 = 0;
                i = 0;
                println(\"START\");
                while i < values.len() { sum = sum + values[i]; i = i + 1; }
                println(sum);
            }",
            2,
        );
        let read = shapes.last().expect("read loop");
        assert_eq!((read.hot_loads, read.hot_stores), (5, 0));
    }

    // The array_write_only phase: the store's receiver copy
    // needs no root, and the store reuses the owner, length and buffer the
    // condition validated. Per trip: the GC stop flag, the
    // owner, the length and the buffer are loaded; only the element is stored.
    // The poll countdown stays in a register.
    #[test]
    fn array_write_loop_reuses_condition_facts() {
        let shapes = assert_compact_loops(
            "import std::collections::Array;
            fn main() {
                let values: Array<i64> = [];
                let mut i: i64 = 0;
                while i < 1000 { values.push(0); i = i + 1; }
                i = 0;
                while i < values.len() { values[i] = (i % 1000) + 1; i = i + 1; }
                println(values[3]);
            }",
            2,
        );
        let write = shapes.last().expect("write loop");
        assert_eq!((write.hot_loads, write.hot_stores), (4, 1));
    }

    #[test]
    fn loop_exits_by_break_and_nesting_stay_outside_hot_bodies() {
        assert_compact_loops(
            "import std::collections::Array;
            fn main() {
                let values: Array<i64> = [1, 2, 3, 4];
                let mut total: i64 = 0;
                let mut i: i64 = 0;
                while true {
                    if i >= values.len() { break; }
                    let mut j: i64 = 0;
                    while j < values.len() { total = total + values[j] * values[i]; j = j + 1; }
                    i = i + 1;
                }
                println(total);
            }",
            2,
        );
    }
    #[test]
    fn nonnegative_loop_shares_proof_for_bounds_and_remainder() {
        for (initial, checks) in [("0", 0), ("-1", 1)] {
            let shapes = assert_compact_loops(
                &format!(
                    "import std::collections::Array;
                fn main() {{ let values: Array<i64> = [1,2,3]; let mut i = {initial};
                    while i < values.len() {{ values[i] = i % 1000; i = i + 1; }} }}"
                ),
                1,
            );
            assert_eq!(shapes[0].unsigned_bounds, checks, "initial={initial}");
            assert_eq!(shapes[0].signed_remainders, checks, "initial={initial}");
        }
    }
}
