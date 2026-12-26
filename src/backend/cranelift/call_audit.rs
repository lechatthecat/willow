//! Diagnostic operation counts from optimized CLIF. An address relocation can
//! serve many calls, so it is not a call-site count. No generated runtime cost.
use cranelift_codegen::ir::{ExternalName, Function, InstructionData, ValueDef};
use cranelift_module::{FuncId, Module};
use cranelift_object::ObjectModule;

pub(super) fn log_calls(module: &ObjectModule, owner: FuncId, function: &Function) {
    let owner = module
        .declarations()
        .get_function_decl(owner)
        .name
        .as_deref()
        .unwrap_or("");
    let instructions: usize = function
        .layout
        .blocks()
        .map(|block| function.layout.block_insts(block).count())
        .sum();
    eprintln!(
        "[code-size]{}",
        serde_json::to_string(&(owner, instructions)).expect("code size")
    );
    let mut opcodes = std::collections::BTreeMap::new();
    for block in function.layout.blocks() {
        for inst in function.layout.block_insts(block) {
            *opcodes
                .entry(function.dfg.insts[inst].opcode().to_string())
                .or_insert(0usize) += 1;
        }
    }
    eprintln!(
        "[code-opcodes]{}",
        serde_json::to_string(&(owner, opcodes)).expect("opcodes")
    );
    for block in function.layout.blocks() {
        for inst in function.layout.block_insts(block) {
            let reference = match function.dfg.insts[inst] {
                InstructionData::Call { func_ref, .. } => Some(func_ref),
                InstructionData::CallIndirect { .. } => {
                    let target = function
                        .dfg
                        .resolve_aliases(function.dfg.inst_args(inst)[0]);
                    match function.dfg.value_def(target) {
                        ValueDef::Result(def, _) => match function.dfg.insts[def] {
                            InstructionData::FuncAddr { func_ref, .. } => Some(func_ref),
                            _ => None,
                        },
                        _ => None,
                    }
                }
                _ => None,
            };
            let Some(reference) = reference else { continue };
            let ExternalName::User(reference) = function.dfg.ext_funcs[reference].name else {
                continue;
            };
            let target = &function.params.user_named_funcs()[reference];
            if target.namespace != 0 {
                continue;
            }
            let target = module
                .declarations()
                .get_function_decl(FuncId::from_u32(target.index));
            if let Some(target) = target.name.as_deref() {
                eprintln!(
                    "[call-site]{}",
                    serde_json::to_string(&(owner, target)).expect("call names")
                );
            }
        }
    }
}
