//! Compile-time collection values. Static graphs contain no managed children.
use super::*;
use crate::parser::ast::ConstValue;
use std::sync::Arc;

pub(crate) fn constant(expr: &HirExpr) -> Option<ConstValue> {
    Some(match &expr.kind {
        HirExprKind::Int(value) => ConstValue::Integer(i128::from(*value)),
        HirExprKind::Float(value) => ConstValue::Float(*value),
        HirExprKind::Bool(value) => ConstValue::Bool(*value),
        HirExprKind::Str(value) => ConstValue::String(value.clone()),
        HirExprKind::StaticArray(value) => value.clone(),
        HirExprKind::Unary {
            op: crate::parser::ast::UnaryOp::Neg,
            operand,
        } => match constant(operand)? {
            ConstValue::Integer(value) => ConstValue::Integer(value.checked_neg()?),
            ConstValue::Float(value) => ConstValue::Float(-value),
            _ => return None,
        },
        HirExprKind::Array { elements } => {
            let element = match &expr.ty {
                Type::Array(element) => element.as_ref(),
                ty => builtin_types::unary_arg(ty, B::FrozenArray)?,
            };
            ConstValue::Array {
                element: element.to_source(),
                elements: std::sync::Arc::new(
                    elements.iter().map(constant).collect::<Option<Vec<_>>>()?,
                ),
            }
        }
        _ => return None,
    })
}

/// Hoist an array only if every alias is single-definition and every use is a
/// load/length/initialization. A union-find tracks aliases in near-linear time;
/// calls, captures, reference arguments, returns and stores into other objects
/// reject the entire alias group. Initial stores must cover each slot exactly
/// once, in the allocation block and before any read.
pub(super) fn hoist(function: &mut LirFunction) {
    let (writes, parents, groups) = aliases(function);
    let mut candidates = candidates(function, &parents);
    if candidates.is_empty() {
        return;
    }
    let blocked = validate(function, &writes, &parents, &groups, &mut candidates);
    rewrite(function, candidates, &groups, &blocked);
    remove_unused_literals(function);
}

use super::liveness::visit_instruction_locals;

#[derive(Clone)]
enum Element {
    Constant(Arc<ConstValue>),
    Array(usize),
}
struct Candidate {
    local: LirLocalId,
    block: usize,
    position: usize,
    element: Type,
    values: Vec<Option<Element>>,
    stores: Vec<usize>,
    read: bool,
    valid: bool,
}

fn copy(inst: &LirInst) -> Option<(LirLocalId, LirLocalId)> {
    match inst {
        LirInst::Let {
            local,
            value: LirOperand::Local(source),
            ..
        }
        | LirInst::Assign {
            local,
            value: LirOperand::Local(source),
            ..
        }
        | LirInst::Compute {
            local,
            value: LirRvalue::Use(LirOperand::Local(source)),
            ..
        } => Some((*local, *source)),
        _ => None,
    }
}

fn aliases(function: &LirFunction) -> (Vec<usize>, Vec<usize>, Vec<usize>) {
    let count = function.locals.len();
    let mut writes = vec![0usize; count];
    let mut parents: Vec<usize> = (0..count).collect();
    let mut ranks = vec![0u8; count];
    fn root(parents: &mut [usize], mut id: usize) -> usize {
        while parents[id] != id {
            parents[id] = parents[parents[id]];
            id = parents[id];
        }
        id
    }
    fn unite(parents: &mut [usize], ranks: &mut [u8], left: usize, right: usize) {
        let mut left = root(parents, left);
        let mut right = root(parents, right);
        if left == right {
            return;
        }
        if ranks[left] < ranks[right] {
            std::mem::swap(&mut left, &mut right);
        }
        parents[right] = left;
        if ranks[left] == ranks[right] {
            ranks[left] += 1;
        }
    }
    for block in &function.blocks {
        for inst in &block.instrs {
            visit_instruction_locals(inst, |id, write| {
                if write {
                    writes[id.0 as usize] += 1;
                }
            });
            if let Some((to, from)) = copy(inst) {
                unite(&mut parents, &mut ranks, to.0 as usize, from.0 as usize);
            }
        }
    }
    for id in 0..count {
        parents[id] = root(&mut parents, id);
    }
    // A second union groups nested arrays with every view obtained by indexing.
    // Mutating or escaping any such view rejects the complete static graph.
    let mut groups = parents.clone();
    let mut group_ranks = ranks;
    for body in &function.blocks {
        for inst in &body.instrs {
            let pair = match inst {
                LirInst::Compute {
                    local,
                    value:
                        LirRvalue::Index {
                            array: LirOperand::Local(array),
                            ..
                        },
                    ..
                } if matches!(function.locals[local.0 as usize].ty, Type::Array(_)) => {
                    Some((*local, *array))
                }
                LirInst::Compute {
                    value:
                        LirRvalue::ArrayStore {
                            array: LirOperand::Local(array),
                            value: LirOperand::Local(child),
                            ..
                        },
                    ..
                } if matches!(function.locals[child.0 as usize].ty, Type::Array(_)) => {
                    Some((*child, *array))
                }
                _ => None,
            };
            if let Some((left, right)) = pair {
                unite(
                    &mut groups,
                    &mut group_ranks,
                    left.0 as usize,
                    right.0 as usize,
                );
            }
        }
    }
    for id in 0..count {
        groups[id] = root(&mut groups, id);
    }
    (writes, parents, groups)
}

fn candidates(function: &LirFunction, parents: &[usize]) -> HashMap<usize, Candidate> {
    let mut candidates = HashMap::new();
    for (block, body) in function.blocks.iter().enumerate() {
        for (position, inst) in body.instrs.iter().enumerate() {
            if let LirInst::Compute {
                local,
                value: LirRvalue::ArrayAlloc { length, element },
                ..
            } = inst
            {
                candidates.insert(
                    parents[local.0 as usize],
                    Candidate {
                        local: *local,
                        block,
                        position,
                        element: element.clone(),
                        values: vec![None; *length],
                        stores: Vec::new(),
                        read: false,
                        valid: true,
                    },
                );
            }
        }
    }
    candidates
}

fn validate(
    function: &LirFunction,
    writes: &[usize],
    parents: &[usize],
    groups: &[usize],
    candidates: &mut HashMap<usize, Candidate>,
) -> Vec<bool> {
    let mut blocked = vec![false; function.locals.len()];
    for (id, local) in function.locals.iter().enumerate() {
        if writes[id] != 1 || local.parameter {
            blocked[groups[id]] = true;
        }
    }
    let mut constants: HashMap<LirLocalId, Arc<ConstValue>> = HashMap::new();
    fn value(
        operand: &LirOperand,
        constants: &HashMap<LirLocalId, Arc<ConstValue>>,
    ) -> Option<Arc<ConstValue>> {
        if let LirOperand::Local(id) = operand {
            return constants.get(id).cloned();
        }
        Some(Arc::new(match operand {
            LirOperand::Int(n) | LirOperand::Integer { value: n, .. } => {
                ConstValue::Integer(i128::from(*n))
            }
            LirOperand::Float(n) => ConstValue::Float(*n),
            LirOperand::Bool(n) => ConstValue::Bool(*n),
            _ => return None,
        }))
    }
    for (block, body) in function.blocks.iter().enumerate() {
        for (position, inst) in body.instrs.iter().enumerate() {
            match inst {
                LirInst::Compute {
                    local,
                    value: expression,
                    ..
                } if writes[local.0 as usize] == 1 => {
                    let result = match expression {
                        LirRvalue::Use(operand) => value(operand, &constants),
                        LirRvalue::StringLiteral(text) => {
                            Some(Arc::new(ConstValue::String(text.clone())))
                        }
                        LirRvalue::StaticArray(value) => Some(Arc::new(value.clone())),
                        LirRvalue::Unary {
                            op: crate::parser::ast::UnaryOp::Neg,
                            operand,
                            ..
                        } => match value(operand, &constants).as_deref() {
                            Some(ConstValue::Integer(n)) => {
                                n.checked_neg().map(|n| Arc::new(ConstValue::Integer(n)))
                            }
                            Some(ConstValue::Float(n)) => Some(Arc::new(ConstValue::Float(-n))),
                            _ => None,
                        },
                        _ => None,
                    };
                    if let Some(result) = result {
                        constants.insert(*local, result);
                    }
                }
                LirInst::Let {
                    local,
                    value: operand,
                    ..
                }
                | LirInst::Assign {
                    local,
                    value: operand,
                    ..
                } if writes[local.0 as usize] == 1 => {
                    if let Some(result) = value(operand, &constants) {
                        constants.insert(*local, result);
                    }
                }
                _ => {}
            }
            let mut allowed_child = None;
            let allowed = match inst {
                _ if copy(inst).is_some() => copy(inst).map(|(_, source)| source),
                LirInst::Compute {
                    value:
                        LirRvalue::Index {
                            array: LirOperand::Local(array),
                            ..
                        },
                    ..
                }
                | LirInst::Compute {
                    value:
                        LirRvalue::IntrinsicCall {
                            intrinsic: Intrinsic::ArrayLen,
                            receiver: LirOperand::Local(array),
                            ..
                        },
                    ..
                } => {
                    if let Some(candidate) = candidates.get_mut(&parents[array.0 as usize]) {
                        candidate.read = true;
                    }
                    Some(*array)
                }
                LirInst::Compute {
                    value:
                        LirRvalue::ArrayStore {
                            array: LirOperand::Local(array),
                            index,
                            value: operand,
                            ..
                        },
                    ..
                } => {
                    let input = value(operand, &constants)
                        .map(Element::Constant)
                        .or_else(|| {
                            if let LirOperand::Local(child) = operand
                                && candidates.contains_key(&parents[child.0 as usize])
                            {
                                allowed_child = Some(*child);
                                Some(Element::Array(parents[child.0 as usize]))
                            } else {
                                None
                            }
                        });
                    if let Some(candidate) = candidates.get_mut(&parents[array.0 as usize]) {
                        let index = index.integer_value().and_then(|n| usize::try_from(n).ok());
                        let slot = index.and_then(|index| candidate.values.get_mut(index));
                        if block == candidate.block
                            && position > candidate.position
                            && !candidate.read
                            && let Some(slot) = slot
                            && slot.is_none()
                            && let Some(value) = input
                        {
                            *slot = Some(value);
                            candidate.stores.push(position);
                        } else {
                            candidate.valid = false;
                        }
                    } else {
                        blocked[groups[array.0 as usize]] = true;
                    }
                    Some(*array)
                }
                _ => None,
            };
            visit_instruction_locals(inst, |id, write| {
                if !write && Some(id) != allowed && Some(id) != allowed_child {
                    blocked[groups[id.0 as usize]] = true;
                }
            });
        }
        if let Terminator::Suspend { operation, .. } = &body.terminator {
            operation.for_each_local(|id| {
                blocked[groups[id.0 as usize]] = true;
            });
        }
        // Terminator operands are never read-only collection operations.
        let operands: Vec<&LirOperand> = match &body.terminator {
            Terminator::Return(value) => value.iter().collect(),
            Terminator::Branch { cond, .. } => vec![cond],
            _ => Vec::new(),
        };
        for operand in operands {
            for id in operand.iter_locals() {
                blocked[groups[id.0 as usize]] = true;
            }
        }
    }
    for candidate in candidates.values() {
        if !candidate.valid || candidate.values.iter().any(Option::is_none) {
            blocked[groups[candidate.local.0 as usize]] = true;
        }
    }
    blocked
}

fn rewrite(
    function: &mut LirFunction,
    candidates: HashMap<usize, Candidate>,
    groups: &[usize],
    blocked: &[bool],
) {
    let count = function.locals.len();
    // Assemble children before parents once, retaining shared immutable values.
    let mut waiting = vec![0usize; count];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); count];
    let mut ready = Vec::new();
    for (&id, candidate) in &candidates {
        if blocked[groups[id]] {
            continue;
        }
        for element in candidate.values.iter().flatten() {
            if let Element::Array(child) = element {
                waiting[id] += 1;
                dependents[*child].push(id);
            }
        }
        if waiting[id] == 0 {
            ready.push(id);
        }
    }
    let mut values: HashMap<usize, ConstValue> = HashMap::new();
    while let Some(id) = ready.pop() {
        let candidate = &candidates[&id];
        let elements = candidate
            .values
            .iter()
            .map(
                |element| match element.as_ref().expect("complete initializer") {
                    Element::Constant(value) => value.as_ref().clone(),
                    Element::Array(child) => values.get(child).expect("completed child").clone(),
                },
            )
            .collect();
        values.insert(
            id,
            ConstValue::Array {
                element: candidate.element.to_source(),
                elements: std::sync::Arc::new(elements),
            },
        );
        for &parent in &dependents[id] {
            waiting[parent] -= 1;
            if waiting[parent] == 0 {
                ready.push(parent);
            }
        }
    }
    let mut remove: Vec<std::collections::HashSet<usize>> = (0..function.blocks.len())
        .map(|_| Default::default())
        .collect();
    for (id, candidate) in candidates {
        let Some(constant) = values.remove(&id) else {
            continue;
        };
        let LirInst::Compute { value, .. } =
            &mut function.blocks[candidate.block].instrs[candidate.position]
        else {
            unreachable!()
        };
        *value = LirRvalue::StaticArray(constant);
        remove[candidate.block].extend(candidate.stores);
    }
    for (block, removed) in function.blocks.iter_mut().zip(remove) {
        let mut index = 0;
        block.instrs.retain(|_| {
            let keep = !removed.contains(&index);
            index += 1;
            keep
        });
    }
}

fn remove_unused_literals(function: &mut LirFunction) {
    let count = function.locals.len();
    let mut reads = vec![0usize; count];
    for block in &function.blocks {
        for inst in &block.instrs {
            visit_instruction_locals(inst, |id, write| {
                if !write {
                    reads[id.0 as usize] += 1;
                }
            });
        }
        match &block.terminator {
            Terminator::Return(Some(value)) | Terminator::Branch { cond: value, .. } => {
                for id in value.iter_locals() {
                    reads[id.0 as usize] += 1;
                }
            }
            Terminator::Suspend { operation, .. } => operation.for_each_local(|id| {
                reads[id.0 as usize] += 1;
            }),
            _ => {}
        }
    }
    for block in &mut function.blocks {
        block.instrs.retain(|inst| !matches!(inst, LirInst::Compute { local, value: LirRvalue::StaticArray(_) | LirRvalue::StringLiteral(_), .. } if reads[local.0 as usize] == 0));
    }
}
