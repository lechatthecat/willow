//! Forward a snapshot copy through its unchanged, relocatable source root.
//! Both the copy and all of its reads must be in one block. Known allocations
//! may relocate roots, but unknown calls, references, source writes and source
//! clears invalidate the interval. Source roots remain live through the last
//! forwarded read. Analysis is O(locals + instructions + operands).
use crate::ir::lowered::{LirFunction, LirInst, LirLocalId, LirOperand as O, LirRvalue as V};
use std::collections::HashMap;

#[cfg(test)]
thread_local! { pub(super) static VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
fn visit() {
    #[cfg(test)]
    VISITS.set(VISITS.get() + 1);
}

pub(super) fn analyze(f: &LirFunction) -> HashMap<LirLocalId, LirLocalId> {
    if f.has_suspension() || !f.captures.is_empty() || f.params.iter().any(|p| p.by_reference) {
        return HashMap::new();
    }
    let mut writes = vec![0usize; f.locals.len()];
    let mut read_block = vec![None; f.locals.len()];
    let mut last_read = vec![0; f.locals.len()];
    let mut candidates = HashMap::new();
    for block in &f.blocks {
        for (at, inst) in block.instrs.iter().enumerate() {
            visit();
            if let LirInst::Compute { local, .. }
            | LirInst::Let { local, .. }
            | LirInst::Assign { local, .. } = inst
            {
                writes[local.0 as usize] += 1;
            }
            if let LirInst::Compute {
                local,
                value: V::Use(O::Local(source)),
                ..
            }
            | LirInst::Let {
                local,
                value: O::Local(source),
                ..
            } = inst
            {
                let copy = &f.locals[local.0 as usize];
                let original = &f.locals[source.0 as usize];
                if matches!(
                    &copy.ty,
                    crate::semantic::ids::SemanticType::Array(_)
                        | crate::semantic::ids::SemanticType::Named(_)
                        | crate::semantic::ids::SemanticType::Generic(..)
                        | crate::semantic::ids::SemanticType::String
                        | crate::semantic::ids::SemanticType::Fn(..)
                ) && !copy.is_gc_owner()
                    && !original.synthetic
                    && !original.is_gc_owner()
                    && copy.ty == original.ty
                {
                    candidates.insert(*local, (*source, block.id.0, at));
                }
            }
            let ids = if let LirInst::Compute { value, .. } = inst {
                let operands = value.operands();
                if matches!(value, V::Closure { .. })
                    || operands.iter().any(|o| !o.is_plain_value())
                {
                    return HashMap::new();
                }
                operands.into_iter().flat_map(|o| o.locals()).collect()
            } else {
                super::transient_roots::inst_locals(inst)
            };
            for id in ids {
                let index = id.0 as usize;
                read_block[index] = Some(match read_block[index] {
                    None => block.id.0,
                    Some(previous) if previous == block.id.0 => previous,
                    _ => usize::MAX,
                });
                last_read[index] = last_read[index].max(at);
            }
        }
        for id in super::transient_roots::terminator_locals(&block.terminator) {
            read_block[id.0 as usize] = Some(usize::MAX);
        }
    }
    let mut result = HashMap::new();
    for block in &f.blocks {
        // Shared prefix summaries answer both interval queries in O(1).
        let mut effects = vec![(0usize, 0usize)];
        for inst in &block.instrs {
            visit();
            let known = super::transient_roots::gc_free(f, inst)
                || matches!(
                    inst,
                    LirInst::Compute {
                        value: V::ObjectAlloc { .. }
                            | V::ArrayAlloc { .. }
                            | V::EnumAlloc { .. }
                            | V::Index { .. }
                            | V::ArrayStore { .. }
                            | V::IntrinsicCall {
                                intrinsic: crate::semantic::intrinsics::Intrinsic::ArrayResize,
                                ..
                            },
                        ..
                    }
                );
            let may_relocate = matches!(
                inst,
                LirInst::Compute {
                    value: V::ObjectAlloc { .. }
                        | V::ArrayAlloc { .. }
                        | V::EnumAlloc { .. }
                        | V::IntrinsicCall {
                            intrinsic: crate::semantic::intrinsics::Intrinsic::ArrayResize,
                            ..
                        },
                    ..
                }
            );
            let &(bad, relocating) = effects.last().expect("prefix includes zero");
            effects.push((
                bad + usize::from(!known),
                relocating + usize::from(may_relocate),
            ));
        }
        let mut next_write = HashMap::new();
        for (at, inst) in block.instrs.iter().enumerate().rev() {
            visit();
            if let LirInst::Compute { local, .. } | LirInst::Let { local, .. } = inst
                && let Some(&(source, definition_block, definition)) = candidates.get(local)
            {
                let index = local.0 as usize;
                let end = last_read[index];
                if definition_block == block.id.0
                    && definition == at
                    && writes[index] == 1
                    && read_block[index] == Some(block.id.0)
                    && end > at
                    && end < next_write.get(&source).copied().unwrap_or(usize::MAX)
                    && effects[end + 1].0 == effects[at + 1].0
                    // GC-free copies belong to transient lifetime analysis;
                    // forwarding is only needed across potential relocation.
                    && effects[end + 1].1 > effects[at + 1].1
                {
                    result.insert(*local, source);
                }
            }
            match inst {
                LirInst::Compute { local, .. }
                | LirInst::Let { local, .. }
                | LirInst::Assign { local, .. } => {
                    next_write.insert(*local, at);
                }
                LirInst::ClearScopeRoots { locals } => {
                    for &local in locals {
                        next_write.insert(local, at);
                    }
                }
                _ => {}
            }
        }
    }
    // Keep forwarding one hop, including compiler-created receiver bindings.
    // A copied source remains rooted; descendants can use ordinary GC-free
    // temporary elimination without constructing recursive alias chains.
    let copied_sources: std::collections::HashSet<_> = result.keys().copied().collect();
    result.retain(|_, source| !copied_sources.contains(source));
    result
}
