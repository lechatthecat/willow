//! Whole-output frame capacities, finalized after every own layout is known.
//! Descriptors retain only their own bitmap. Sequential children reuse the same
//! tail; recursive SCC edges and erased calls allocate independent owners.
use super::*;
use crate::ir::lowered::{LirFunction, LirInst, LirRvalue, SuspendOp, Terminator};

pub(super) struct FramePlan {
    data: DataId,
    bytes: usize,
    bitmap: Vec<u64>,
    children: indexmap::IndexSet<FuncId>,
}

/// O(V+E) planning with an iterative SCC pass and reverse DAG scheduling.
fn capacities(bytes: &[usize], edges: &[Vec<usize>]) -> Result<(Vec<usize>, Vec<usize>)> {
    let components = crate::semantic::effects::strongly_connected_components(edges);
    let mut callers = vec![Vec::new(); bytes.len()];
    let mut pending = vec![0; bytes.len()];
    for (parent, children) in edges.iter().enumerate() {
        for &child in children {
            if components[parent] != components[child] {
                pending[parent] += 1;
                callers[child].push(parent);
            }
        }
    }
    let mut ready: Vec<_> = pending
        .iter()
        .enumerate()
        .filter_map(|(i, &n)| (n == 0).then_some(i))
        .collect();
    let mut capacity = bytes.to_vec();
    let mut largest = vec![0; bytes.len()];
    while let Some(child) = ready.pop() {
        for &parent in &callers[child] {
            largest[parent] = largest[parent].max(capacity[child]);
            pending[parent] -= 1;
            if pending[parent] == 0 {
                capacity[parent] = bytes[parent]
                    .checked_add(largest[parent])
                    .ok_or_else(|| anyhow::anyhow!("compiler frame capacity overflow"))?;
                ready.push(parent);
            }
        }
    }
    Ok((capacity, components))
}

impl UnitCodegenContext<'_> {
    pub(super) fn register_frame_plan(
        &mut self,
        native: FuncId,
        lir: &LirFunction,
        layout: &AsyncFrameLayout,
    ) -> Result<DataId> {
        let waits: HashSet<_> = lir
            .blocks
            .iter()
            .filter_map(|b| match &b.terminator {
                Terminator::Suspend {
                    operation:
                        SuspendOp::AwaitTask {
                            task,
                            drive: Some(_),
                            ..
                        },
                    ..
                } => Some(*task),
                _ => None,
            })
            .collect();
        let mut children = indexmap::IndexSet::new();
        for block in &lir.blocks {
            for instruction in &block.instrs {
                let LirInst::Compute { local, value, .. } = instruction else {
                    continue;
                };
                if !waits.contains(local) {
                    continue;
                }
                let target = match value {
                    LirRvalue::StartTask { callee, .. } => self
                        .func_ids
                        .get_id(&self.func_ids.scope().resolve(callee))
                        .copied(),
                    LirRvalue::StaticCall { class, method, .. } => {
                        let symbol = if let Some(prefix) =
                            self.known_modules.linker_prefix(&class.to_string())
                        {
                            Some(module_item_symbol(prefix, method))
                        } else {
                            self.resolve_class_method_symbol(&class.to_string(), method)
                        };
                        symbol.and_then(|name| self.func_ids.get(&name).copied())
                    }
                    LirRvalue::MethodCall {
                        receiver_ty,
                        method,
                        super_class,
                        ..
                    } => {
                        let class = super_class.or_else(|| class_name_for_object_type(receiver_ty));
                        class
                            .filter(|class| !self.classes().is_interface(class))
                            .filter(|class| {
                                super_class.is_some()
                                    || self
                                        .classes()
                                        .slots(&class.to_string())
                                        .is_none_or(|slots| slots.slot_of(method).is_none())
                            })
                            .and_then(|class| {
                                self.resolve_class_method_func_id(&class.to_string(), method)
                            })
                    }
                    _ => None,
                };
                // Match emission exactly: heap-only init entries and foreign
                // symbols never consume the caller's reserved frame tail.
                if let Some(target) = target.filter(|&target| {
                    super::flat_control::private_nested_initializer(
                        &self.output.module,
                        &self.func_ids,
                        target,
                    )
                    .is_some()
                }) {
                    children.insert(target);
                }
            }
        }
        let data = self.output.module.declare_anonymous_data(false, false)?;
        let bytes = (layout.slot_count() + ASYNC_FRAME_HEADER_WORDS) * 8;
        let mut bitmap = layout.gc_payload_bitmap.clone();
        let panic_word = ASYNC_FRAME_HEADER_WORDS + willow_abi::continuation_frame::PANIC_SLOT;
        bitmap[panic_word / 64] |= 1 << (panic_word % 64);
        anyhow::ensure!(
            self.output
                .frame_plans
                .insert(
                    native,
                    FramePlan {
                        data,
                        bytes,
                        bitmap,
                        children,
                    }
                )
                .is_none(),
            "duplicate compiler frame plan for {:?}",
            self.output
                .module
                .declarations()
                .get_function_decl(native)
                .name
        );
        Ok(data)
    }

    pub(super) fn emit_compiler_frame_prepare(
        &mut self,
        builder: &mut FunctionBuilder<'_>,
        data: DataId,
        parent: Option<cranelift_codegen::ir::Value>,
    ) -> cranelift_codegen::ir::Value {
        let pointer = reference_type(self.output.module.target_config());
        let global = self.output.module.declare_data_in_func(data, builder.func);
        let descriptor = builder.ins().symbol_value(pointer, global);
        let parent = parent.unwrap_or_else(|| builder.ins().iconst(pointer, 0));
        let runtime =
            self.func_id(willow_abi::runtime_symbols::names::willow_compiler_frame_prepare);
        let runtime = self
            .output
            .module
            .declare_func_in_func(runtime, builder.func);
        let call = builder.ins().call(runtime, &[parent, descriptor]);
        builder.inst_results(call)[0]
    }
}

impl Codegen {
    pub(super) fn finish_frame_plans(&mut self) -> Result<()> {
        let ids: Vec<_> = self.output.frame_plans.keys().copied().collect();
        let index: HashMap<_, _> = ids.iter().enumerate().map(|(i, &id)| (id, i)).collect();
        let bytes: Vec<_> = ids
            .iter()
            .map(|id| self.output.frame_plans[id].bytes)
            .collect();
        let edges =
            ids.iter()
                .map(|id| {
                    self.output.frame_plans[id]
                        .children
                        .iter()
                        .map(|id| {
                            index.get(id).copied().ok_or_else(|| {
                                anyhow::anyhow!("missing child frame layout for {id:?}")
                            })
                        })
                        .collect::<Result<Vec<_>>>()
                })
                .collect::<Result<Vec<_>>>()?;
        let (capacities, components) = capacities(&bytes, &edges)?;
        let endian = self.output.module.isa().endianness();
        for (i, id) in ids.iter().enumerate() {
            let plan = &self.output.frame_plans[id];
            use willow_abi::compiler_frame_descriptor as abi;
            let mut header = [0; abi::HEADER_WORDS];
            header[abi::OWN_BYTES_WORD] = plan.bytes as u64;
            header[abi::BITMAP_WORDS_WORD] = plan.bitmap.len() as u64;
            let mut trailer = [0; abi::TRAILER_WORDS];
            trailer[abi::CAPACITY_WORD] = capacities[i] as u64;
            trailer[abi::SCC_WORD] = components[i] as u64;
            let words = header
                .into_iter()
                .chain(plan.bitmap.iter().copied())
                .chain(trailer);
            let bytes: Vec<_> = words
                .flat_map(|word| match endian {
                    cranelift_codegen::ir::Endianness::Little => word.to_le_bytes(),
                    cranelift_codegen::ir::Endianness::Big => word.to_be_bytes(),
                })
                .collect();
            let mut data = DataDescription::new();
            data.set_align(8);
            data.define(bytes.into_boxed_slice());
            self.output.module.define_data(plan.data, &data)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_private_nested_entries_reserve_child_frames() {
        use crate::diagnostics::Span;
        use crate::ir::lowered::{BlockId, LirBlock, LirLocalId};

        for (native_linkage, nested_linkage, embeds) in [
            (Linkage::Import, None, false),
            (Linkage::Local, None, false),
            (Linkage::Import, Some(Linkage::Import), false),
            (Linkage::Local, Some(Linkage::Export), false),
            (Linkage::Local, Some(Linkage::Local), true),
            (Linkage::Export, Some(Linkage::Local), true),
        ] {
            let mut codegen = Codegen::for_tests(&CompilerOptions::debug()).unwrap();
            let (parent, child, layout) = {
                let mut unit = codegen.declaration_context();
                let signature = unit.output.module.make_signature();
                let parent = unit
                    .output
                    .module
                    .declare_function("parent", Linkage::Local, &signature)
                    .unwrap();
                let child = unit
                    .output
                    .module
                    .declare_function("child", native_linkage, &signature)
                    .unwrap();
                unit.func_ids.insert("child", child);
                let heap = unit
                    .output
                    .module
                    .declare_function("child$init", Linkage::Local, &signature)
                    .unwrap();
                unit.func_ids.insert("child$init", heap);
                let nested = nested_linkage.map(|linkage| {
                    let nested = unit
                        .output
                        .module
                        .declare_function("child$init_nested", linkage, &signature)
                        .unwrap();
                    unit.func_ids.insert("child$init_nested", nested);
                    nested
                });
                assert_eq!(
                    super::super::flat_control::private_nested_initializer(
                        &unit.output.module,
                        &unit.func_ids,
                        child,
                    ),
                    nested.filter(|_| embeds),
                );

                // Repeated call sites share one graph edge. No child layout is
                // supplied yet, so heap-only imports cannot hide behind one.
                let mut lir = LirFunction::empty_artifact_region();
                for index in 0..64 {
                    lir.blocks.push(LirBlock {
                        terminator_span: None,
                        id: BlockId(index),
                        instrs: vec![LirInst::Compute {
                            local: LirLocalId(0),
                            value: LirRvalue::StartTask {
                                callee: FunctionId::free("child"),
                                args: Vec::new(),
                                params: Vec::new(),
                                output: Type::Void,
                            },
                            span: Span::dummy(),
                        }],
                        terminator: Terminator::Suspend {
                            operation: SuspendOp::AwaitTask {
                                task: LirLocalId(0),
                                result: None,
                                result_ty: Type::Void,
                                cancel_aware: false,
                                drive: Some(LirLocalId(1)),
                            },
                            resume: BlockId(index + 1),
                        },
                        recovery: Vec::new(),
                    });
                }
                let layout = AsyncFrameLayout::try_new(Vec::new(), &Default::default()).unwrap();
                unit.register_frame_plan(parent, &lir, &layout).unwrap();
                assert_eq!(
                    unit.output.frame_plans[&parent].children.len(),
                    usize::from(embeds)
                );
                (parent, child, layout)
            };
            if embeds {
                assert_eq!(
                    codegen.output.frame_plans[&parent].children,
                    indexmap::IndexSet::from([child])
                );
                let error = codegen.finish_frame_plans().unwrap_err();
                assert!(
                    error.to_string().contains("missing child frame layout"),
                    "{error}"
                );
                codegen
                    .declaration_context()
                    .register_frame_plan(child, &LirFunction::empty_artifact_region(), &layout)
                    .unwrap();
            }
            codegen.finish_frame_plans().unwrap();
        }
    }

    #[test]
    fn sequential_diamonds_use_maximum_not_sum() {
        for depth in [1, 8, 64, 256] {
            let mut edges = vec![Vec::new(); depth * 2];
            for layer in 0..depth - 1 {
                for branch in 0..2 {
                    edges[layer * 2 + branch] = vec![layer * 2 + 2, layer * 2 + 3];
                }
            }
            let (sizes, _) = capacities(&vec![80; depth * 2], &edges).unwrap();
            assert_eq!(sizes[0], depth * 80);
            assert_eq!(edges.iter().map(Vec::len).sum::<usize>(), (depth - 1) * 4);
        }
    }
    #[test]
    fn recursive_edges_allocate_outside_embedded_capacity() {
        let (sizes, scc) =
            capacities(&[80, 160, 40, 24], &[vec![1], vec![0, 2], vec![3], vec![]]).unwrap();
        assert_eq!(scc[0], scc[1]);
        assert_ne!(scc[1], scc[2]);
        assert_eq!(sizes, [80, 224, 64, 24]);
    }
    #[test]
    fn repeated_calls_do_not_multiply_storage() {
        let (sizes, _) = capacities(&[32, 64], &[vec![1; 1024], vec![]]).unwrap();
        assert_eq!(sizes, [96, 64]);
    }
}
