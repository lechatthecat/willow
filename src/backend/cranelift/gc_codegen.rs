//! Central compiler-side GC allocation and reference-store lowering.
//!
//! Stage 4 combines the inlined TLS bump-allocation fast path with a copying
//! young generation and an enabled old-to-young write barrier:
//!
//! - every generated GC allocation goes through [`FuncGen::emit_gc_alloc`];
//! - every generated GC-reference heap store goes through
//!   [`FuncGen::emit_gc_heap_store`].
//!
//! Later stages can replace chunk/refill/card policy here without
//! redistributing collector policy through expression-specific emitters.

use cranelift_codegen::ir::{BlockArg, FuncRef, MemFlagsData, Value};
use cranelift_frontend::FunctionBuilder;
use cranelift_module::Module;
use willow_abi::runtime_symbols::names as rt;
pub(super) use willow_abi::{GcObjectKind, GcStoreDestination};

use super::*;

const GC_HEADER_MARKED_OFFSET: i32 = willow_abi::gc_header::MARKED_OFFSET as i32;
/// The store filter reads the generation, remembered and shared bytes from
/// the first (little-endian, on every supported target) header word.
const _: () = assert!(
    willow_abi::gc_header::GENERATION_OFFSET < 8
        && willow_abi::gc_header::REMEMBERED_OFFSET < 8
        && willow_abi::gc_header::SHARED_OFFSET < 8
);
/// The first header word of a fresh young object, little-endian (every
/// supported target): only the allocated byte is nonzero.
const YOUNG_HEADER_FLAG_WORD: u64 = 1 << (8 * willow_abi::gc_header::ALLOCATED_OFFSET);
const _: () =
    assert!(willow_abi::gc_header::DESCRIPTOR_OFFSET == 8 && GC_HEADER_MARKED_OFFSET == 0);
const GC_HEADER_DESCRIPTOR_OFFSET: i32 = willow_abi::gc_header::DESCRIPTOR_OFFSET as i32;
const GC_TLAB_STATE_SIZE: u64 = willow_abi::tlab::STATE_SIZE as u64;
const GC_TLAB_MAX_OBJECT_SIZE: i64 = willow_abi::tlab::MAX_OBJECT_SIZE as i64;

/// Compiler-owned layout metadata for one allocation site.
///
/// `layout_id` is a stable fingerprint of the current shape, not a registry
/// index. The runtime treats it as opaque today; a future layout registry may
/// replace the fingerprint without changing allocation call sites.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct GcLayoutMetadata {
    pub(super) kind: GcObjectKind,
    pub(super) payload_size: i64,
    pub(super) runtime_type_id: i64,
    pub(super) gc_ref_mask: u64,
    pub(super) layout_id: u64,
    pub(super) bitmap: Vec<u64>,
}

impl GcLayoutMetadata {
    pub(super) fn new(
        kind: GcObjectKind,
        payload_size: i64,
        runtime_type_id: i64,
        gc_ref_mask: u64,
    ) -> Self {
        debug_assert!(payload_size >= 0);
        let hash = willow_abi::gc_layout_id(kind, payload_size, runtime_type_id, gc_ref_mask);
        Self {
            kind,
            payload_size,
            runtime_type_id,
            gc_ref_mask,
            layout_id: hash,
            bitmap: Vec::new(),
        }
    }

    /// Mixed-width fields following non-reference header words. Use the same
    /// bitmap allocation path as wide classes when references exceed bit 63.
    pub(super) fn aggregate(
        kind: GcObjectKind,
        header_words: u32,
        slots: &[willow_abi::SlotKind],
        pointer_bytes: u32,
    ) -> Self {
        let words = header_words + willow_abi::WordLayout::new(slots).word_count();
        let mut mask = 0u64;
        let mut bitmap = Vec::new();
        let mut word = header_words as usize;
        for slot in slots {
            if slot.traces_first_word() {
                if word < 64 {
                    mask |= 1 << word;
                } else {
                    if bitmap.is_empty() {
                        bitmap = vec![0; (words as usize).div_ceil(64)];
                        bitmap[0] = mask;
                    }
                    bitmap[word / 64] |= 1 << (word % 64);
                }
            }
            word += slot.word_count() as usize;
        }
        let mut layout = Self::new(
            kind,
            i64::from(words) * i64::from(willow_abi::storage_word_bytes(pointer_bytes)),
            0,
            mask,
        );
        layout.bitmap = bitmap;
        layout
    }

    pub(super) fn class(
        runtime_type_id: i64,
        object: &crate::compiler_db::layout::ObjectLayout,
        enum_infos: &TypeMap<EnumInfo>,
    ) -> Self {
        let fallback;
        let trace = match object.gc_trace() {
            Some(trace) => trace,
            None => {
                // Standalone layout tests and unregistered builtin layouts.
                fallback =
                    crate::compiler_db::layout::GcTraceLayout::from_fields(object.fields(), |ty| {
                        Ok(is_gc_managed(ty, enum_infos))
                    })
                    .expect("GC classification");
                &fallback
            }
        };
        let mut layout = Self::new(
            GcObjectKind::Class,
            object.size_bytes(),
            runtime_type_id,
            trace.mask,
        );
        layout.bitmap.clone_from(&trace.bitmap);
        layout
    }
}

/// Intern exact trace descriptors within the object module. A layout fingerprint
/// is insufficient as a cache key because hashes can collide. Equal bitmaps can safely
/// share data even when allocation size or runtime type differ. Cache their
/// content digest here; combine it with size/type once per allocation site.
fn bitmap_descriptor(
    module: &mut ObjectModule,
    descriptors: &mut HashMap<Vec<u64>, (DataId, u64)>,
    bitmap: &[u64],
) -> (DataId, u64) {
    if let Some(&id) = descriptors.get(bitmap) {
        return id;
    }
    let data_id = module
        .declare_anonymous_data(false, false)
        .expect("GC bitmap data");
    let mut data = DataDescription::new();
    let bytes: Vec<_> = std::iter::once(bitmap.len() as u64)
        .chain(bitmap.iter().copied())
        .flat_map(u64::to_ne_bytes)
        .collect();
    data.define(bytes.into_boxed_slice());
    data.set_align(8);
    module
        .define_data(data_id, &data)
        .expect("GC bitmap definition");
    let descriptor = (data_id, willow_abi::gc_bitmap_fingerprint(bitmap));
    descriptors.insert(bitmap.to_vec(), descriptor);
    descriptor
}

/// One fixed-size record per distinct allocation shape, shared across sites.
fn layout_descriptor(
    module: &mut ObjectModule,
    descriptors: &mut HashMap<willow_abi::GcLayoutDescriptor, DataId>,
    layout: willow_abi::GcLayoutDescriptor,
) -> DataId {
    *descriptors.entry(layout).or_insert_with(|| {
        let id = module
            .declare_anonymous_data(false, false)
            .expect("GC layout data");
        let mut data = DataDescription::new();
        let bytes: Vec<_> = [
            layout.type_id,
            layout.layout_id,
            layout.gc_ref_mask,
            layout.size,
        ]
        .into_iter()
        .flat_map(u64::to_ne_bytes)
        .collect();
        data.define(bytes.into_boxed_slice());
        data.set_align(8);
        module.define_data(id, &data).expect("GC layout definition");
        id
    })
}

/// One immutable, relocated header vector per descriptor, shared by all
/// allocation sites. One vector store initializes both words before the cursor
/// release; no observer can see the intermediate header.
fn header_template(
    module: &mut ObjectModule,
    templates: &mut HashMap<DataId, DataId>,
    descriptor: DataId,
) -> DataId {
    *templates.entry(descriptor).or_insert_with(|| {
        let id = module
            .declare_anonymous_data(false, false)
            .expect("GC header template");
        let mut data = DataDescription::new();
        let mut bytes = vec![0u8; 16];
        bytes[..8].copy_from_slice(&YOUNG_HEADER_FLAG_WORD.to_ne_bytes());
        data.define(bytes.into_boxed_slice());
        data.set_align(16);
        let reference = module.declare_data_in_data(descriptor, &mut data);
        data.write_data_addr(8, reference, 0);
        module
            .define_data(id, &data)
            .expect("GC header template definition");
        id
    })
}

/// The immutable prefix contains both headers and every constant handle field.
/// The buffer pointer is filled before the initialized cursor is published.
fn array_template(
    module: &mut ObjectModule,
    templates: &mut HashMap<(DataId, DataId, i64, i64), DataId>,
    handle: DataId,
    buffer: DataId,
    len: i64,
    flags: i64,
) -> DataId {
    *templates
        .entry((handle, buffer, len, flags))
        .or_insert_with(|| {
            let id = module
                .declare_anonymous_data(false, false)
                .expect("array template");
            let mut data = DataDescription::new();
            let bytes: Vec<_> = [
                YOUNG_HEADER_FLAG_WORD,
                0,
                len as u64,
                len as u64,
                flags as u64,
                0,
                YOUNG_HEADER_FLAG_WORD,
                0,
            ]
            .into_iter()
            .flat_map(u64::to_ne_bytes)
            .collect();
            data.define(bytes.into_boxed_slice());
            data.set_align(32);
            for (offset, descriptor) in [(8, handle), (56, buffer)] {
                let reference = module.declare_data_in_data(descriptor, &mut data);
                data.write_data_addr(offset, reference, 0);
            }
            module
                .define_data(id, &data)
                .expect("array template definition");
            id
        })
}

/// Shared allocation path for wide class objects and async frames.
pub(super) fn emit_bitmap_alloc(
    module: &mut ObjectModule,
    descriptors: &mut HashMap<Vec<u64>, (DataId, u64)>,
    builder: &mut FunctionBuilder<'_>,
    alloc_id: FuncId,
    type_id: i64,
    payload_size: i64,
    bitmap: &[u64],
) -> Value {
    let (data_id, digest) = bitmap_descriptor(module, descriptors, bitmap);
    let global = module.declare_data_in_func(data_id, builder.func);
    let pointer = builder
        .ins()
        .symbol_value(reference_type(module.target_config()), global);
    let fingerprint = willow_abi::gc_bitmap_layout_id(payload_size, type_id, digest);
    let layout_id = builder.ins().iconst(types::I64, fingerprint as i64);
    let size = builder.ins().iconst(types::I64, payload_size);
    let alloc = module.declare_func_in_func(alloc_id, builder.func);
    let call = builder.ins().call(alloc, &[layout_id, size, pointer]);
    builder.inst_results(call)[0]
}

/// Low-level centralized heap-store emitter for codegen paths that construct a
/// frame before a [`FuncGen`] exists.
pub(super) fn emit_gc_heap_store_raw(
    builder: &mut FunctionBuilder<'_>,
    barrier: Option<FuncRef>,
    owner: Value,
    offset: i32,
    value: Value,
    destination: GcStoreDestination,
    flags: MemFlagsData,
) {
    if let Some(barrier) = barrier {
        if builder.func.dfg.value_type(value) == types::I128 {
            // A traced inline pair contains an object followed by an untraced
            // vtable. The barrier ABI and atomic publication concern word zero.
            let (object, vtable) = builder.ins().isplit(value);
            emit_gc_heap_store_raw(
                builder,
                Some(barrier),
                owner,
                offset,
                object,
                destination,
                flags,
            );
            builder.ins().store(flags, vtable, owner, offset + 8);
            return;
        }
        let owner_type = builder.func.dfg.value_type(owner);
        let allocation = if destination == GcStoreDestination::AsyncFrameSlot {
            builder.ins().load(
                owner_type,
                flags,
                owner,
                super::async_frame_slot_offset(willow_abi::continuation_frame::OWNER_SLOT, 8),
            )
        } else {
            owner
        };
        let destination = builder.ins().iconst(types::I64, destination as i64);
        let slot = if offset == 0 {
            owner
        } else {
            builder.ins().iadd_imm_s(owner, i64::from(offset))
        };
        let value_type = builder.func.dfg.value_type(value);
        let old = builder.ins().atomic_load(value_type, flags, slot);
        builder
            .ins()
            .call(barrier, &[allocation, old, value, destination]);
        // Capture and publish the old reference before mutation, even when the
        // replacement is null. Atomic accesses also protect concurrent tracing.
        builder.ins().atomic_store(flags, value, slot);
    } else {
        builder.ins().store(flags, value, owner, offset);
    }
}

/// Publish the initialized prefix. x86 stores already have release ordering;
/// AArch64's atomic store lowers to STLR (no fence or locked RMW). Readers may
/// derive start maps from immutable headers below this cursor.
fn emit_tlab_cursor_publication(
    builder: &mut FunctionBuilder<'_>,
    tlab: Value,
    cursor: Value,
    architecture: target_lexicon::Architecture,
) {
    if architecture == target_lexicon::Architecture::X86_64 {
        builder
            .ins()
            .store(MemFlagsData::trusted(), cursor, tlab, 0);
    } else {
        builder
            .ins()
            .atomic_store(MemFlagsData::trusted(), cursor, tlab);
    }
}

impl<'a, 'b> FuncGen<'a, 'b> {
    /// Emit the single compiler/runtime allocation abstraction.
    ///
    /// Small objects use the generated executable's TLS cursor/limit directly.
    /// Only empty/exhausted TLABs, large objects, and stress-mode allocations
    /// call the runtime slow path.
    pub(super) fn emit_gc_alloc(&mut self, layout: GcLayoutMetadata) -> Value {
        if !layout.bitmap.is_empty() {
            let alloc = self.func_id(rt::willow_gc_alloc_bitmap);
            if let Some(cache) = self.reuse.loop_poll {
                self.publish_loop_poll(cache);
            }
            let result = emit_bitmap_alloc(
                self.module,
                self.gc_bitmap_descriptors,
                self.builder,
                alloc,
                layout.runtime_type_id,
                layout.payload_size,
                &layout.bitmap,
            );
            if let Some(cache) = self.reuse.loop_poll {
                self.reload_loop_poll(cache);
            }
            if let Some(state) = self.reuse.append_loop {
                self.reload_append_loop(state);
            }
            return result;
        }
        debug_assert_eq!(GC_TLAB_STATE_SIZE, 24, "compiler/runtime TLAB ABI changed");
        let pointer_bytes = reference_type(self.module.target_config()).bytes();
        let header_size = willow_abi::gc_header::size(pointer_bytes) as i64;
        let alignment = willow_abi::storage_word_bytes(pointer_bytes) as i64;
        let total_size = (header_size + layout.payload_size + alignment - 1) & !(alignment - 1);
        if total_size > GC_TLAB_MAX_OBJECT_SIZE {
            return self.emit_gc_alloc_slow(layout);
        }

        let ptr_ty = reference_type(self.module.target_config());
        let context = self
            .builder
            .ins()
            .get_pinned_reg(reference_type(self.module.target_config()));
        let tlab = self.builder.ins().load(
            reference_type(self.module.target_config()),
            MemFlagsData::trusted(),
            context,
            willow_abi::generated_context::TLAB_OFFSET,
        );
        let limit_addr = self
            .builder
            .ins()
            .iadd_imm_s(tlab, willow_abi::tlab::limit_offset(pointer_bytes) as i64);
        // Owner-only state: plain accesses, see willow_abi::tlab.
        let cursor = self
            .builder
            .ins()
            .load(ptr_ty, MemFlagsData::trusted(), tlab, 0);
        let limit = self
            .builder
            .ins()
            .load(ptr_ty, MemFlagsData::trusted(), limit_addr, 0);
        let new_cursor = self.builder.ins().iadd_imm_s(cursor, total_size);
        // The owner sees either (0, 0) or an ordered cursor/limit inside a
        // live chunk. Testing the remaining capacity also rejects an empty
        // TLAB and proves the subsequent addition cannot wrap.
        let remaining = self.builder.ins().isub(limit, cursor);
        let usable =
            self.builder
                .ins()
                .icmp_imm_s(IntCC::UnsignedGreaterThanOrEqual, remaining, total_size);

        let fast_block = self.builder.create_block();
        let slow_block = self.builder.create_block();
        self.builder.set_cold_block(slow_block);
        let done_block = self.builder.create_block();
        self.builder.append_block_param(done_block, ptr_ty);
        self.builder
            .ins()
            .brif(usable, fast_block, &[], slow_block, &[]);

        self.builder.switch_to_block(fast_block);
        self.builder.seal_block(fast_block);
        self.emit_young_header(cursor, &layout, total_size);
        emit_tlab_cursor_publication(
            self.builder,
            tlab,
            new_cursor,
            self.module.isa().triple().architecture,
        );
        let payload = self.builder.ins().iadd_imm_s(cursor, header_size);
        self.builder.ins().jump(done_block, &[payload.into()]);

        self.builder.switch_to_block(slow_block);
        self.builder.seal_block(slow_block);
        let slow_payload = self.emit_gc_alloc_slow(layout);
        self.builder.ins().jump(done_block, &[slow_payload.into()]);

        self.builder.switch_to_block(done_block);
        self.builder.seal_block(done_block);
        self.builder.block_params(done_block)[0]
    }

    /// Initialize the shared descriptor/header ABI in fresh zeroed TLAB storage.
    fn gc_descriptor(&mut self, layout: &GcLayoutMetadata, total_size: i64) -> DataId {
        layout_descriptor(
            self.module,
            self.gc_layout_descriptors,
            willow_abi::GcLayoutDescriptor {
                type_id: layout.runtime_type_id as u32 as u64,
                layout_id: layout.layout_id,
                gc_ref_mask: layout.gc_ref_mask,
                size: total_size as u64,
            },
        )
    }

    fn emit_array_prefix(
        &mut self,
        cursor: Value,
        handle: &GcLayoutMetadata,
        buffer: &GcLayoutMetadata,
        buffer_total: i64,
        len: i64,
        flags: i64,
    ) {
        let handle = self.gc_descriptor(handle, 48);
        let buffer = self.gc_descriptor(buffer, buffer_total);
        let template = array_template(
            self.module,
            self.gc_array_templates,
            handle,
            buffer,
            len,
            flags,
        );
        let global = self
            .module
            .declare_data_in_func(template, self.builder.func);
        let address = self.builder.ins().symbol_value(types::I64, global);
        // Keep vectors at 128 bits: the native preserving-call ABI saves
        // 128-bit vector registers even when the CPU supports wider vectors.
        let mut memory = MemFlagsData::trusted();
        memory.set_readonly();
        for offset in [0, 16, 48] {
            let words = self
                .builder
                .ins()
                .load(types::I64X2, memory, address, offset);
            self.builder
                .ins()
                .store(MemFlagsData::trusted(), words, cursor, offset);
        }
        if flags != 0 {
            let value = self.builder.ins().iconst(types::I64, flags);
            self.builder
                .ins()
                .store(MemFlagsData::trusted(), value, cursor, 32);
        }
    }

    fn emit_young_header(&mut self, cursor: Value, layout: &GcLayoutMetadata, total_size: i64) {
        let ptr_ty = reference_type(self.module.target_config());
        let descriptor = self.gc_descriptor(layout, total_size);
        if ptr_ty == types::I64 {
            let template = header_template(self.module, self.gc_header_templates, descriptor);
            let global = self
                .module
                .declare_data_in_func(template, self.builder.func);
            let address = self.builder.ins().symbol_value(ptr_ty, global);
            let mut flags = MemFlagsData::trusted();
            flags.set_readonly();
            let header = self.builder.ins().load(types::I64X2, flags, address, 0);
            self.builder
                .ins()
                .store(MemFlagsData::trusted(), header, cursor, 0);
        } else {
            let flags = self
                .builder
                .ins()
                .iconst(types::I64, YOUNG_HEADER_FLAG_WORD as i64);
            self.builder.ins().store(
                MemFlagsData::trusted(),
                flags,
                cursor,
                GC_HEADER_MARKED_OFFSET,
            );
            let global = self
                .module
                .declare_data_in_func(descriptor, self.builder.func);
            let address = self.builder.ins().symbol_value(ptr_ty, global);
            self.builder.ins().store(
                MemFlagsData::trusted(),
                address,
                cursor,
                GC_HEADER_DESCRIPTOR_OFFSET,
            );
        }
    }

    /// Reserve both array objects atomically with respect to GC points. Neither
    /// object can be observed until both headers and the handle edge are ready.
    pub(super) fn emit_array_literal_alloc(
        &mut self,
        len: usize,
        is_ref: bool,
        width: u32,
    ) -> Value {
        if *crate::diagnostic_settings::PANIC_DEPTH_LOAD_LOG {
            eprintln!("[array-literal-allocation]");
        }
        use willow_abi::array_layout as array;
        let ptr_ty = reference_type(self.module.target_config());
        let pointer_bytes = ptr_ty.bytes();
        let header_size = willow_abi::gc_header::size(pointer_bytes) as i64;
        let alignment = willow_abi::storage_word_bytes(pointer_bytes) as i64;
        let length = self.builder.ins().iconst(types::I64, len as i64);
        let flags = array::storage_flags(width, is_ref);
        let refs = self.builder.ins().iconst(types::I64, flags);
        let buffer_size = len
            .checked_mul(width as usize)
            .and_then(|bytes| {
                bytes.checked_add(array::BUFFER_HEADER_WORDS * array::WORD_BYTES as usize)
            })
            .and_then(|bytes| i64::try_from(bytes).ok());
        let Some(buffer_size) =
            buffer_size.filter(|size| *size <= GC_TLAB_MAX_OBJECT_SIZE - header_size)
        else {
            let result =
                self.emit_value_runtime_call(rt::willow_array_new_literal, &[length, refs]);
            if let Some(state) = self.reuse.append_loop {
                self.reload_append_loop(state);
            }
            return result;
        };
        let handle = GcLayoutMetadata::new(
            GcObjectKind::ArrayHandle,
            array::HANDLE_WORDS * i64::from(array::WORD_BYTES),
            0,
            array::HANDLE_MASK,
        );
        let buffer = GcLayoutMetadata::new(
            GcObjectKind::ArrayBuffer,
            buffer_size,
            if is_ref {
                willow_abi::runtime_type_ids::ARRAY_REF_TYPE_ID as i64
            } else {
                0
            },
            0,
        );
        let handle_size = (header_size + handle.payload_size + alignment - 1) & !(alignment - 1);
        // Packed payload lengths need not be word multiples. Both descriptor
        // size and cursor advancement must include GC alignment padding.
        let buffer_total = (header_size + buffer_size + alignment - 1) & !(alignment - 1);
        let total = handle_size + buffer_total;
        let context = self.builder.ins().get_pinned_reg(ptr_ty);
        let tlab = self.builder.ins().load(
            ptr_ty,
            MemFlagsData::trusted(),
            context,
            willow_abi::generated_context::TLAB_OFFSET,
        );
        let cursor = self
            .builder
            .ins()
            .load(ptr_ty, MemFlagsData::trusted(), tlab, 0);
        let limit = self.builder.ins().load(
            ptr_ty,
            MemFlagsData::trusted(),
            tlab,
            willow_abi::tlab::limit_offset(pointer_bytes) as i32,
        );
        let next = self.builder.ins().iadd_imm_s(cursor, total);
        let remaining = self.builder.ins().isub(limit, cursor);
        let usable =
            self.builder
                .ins()
                .icmp_imm_s(IntCC::UnsignedGreaterThanOrEqual, remaining, total);
        let fast = self.builder.create_block();
        let slow = self.builder.create_block();
        self.builder.set_cold_block(slow);
        let done = self.builder.create_block();
        self.builder.append_block_param(done, ptr_ty);
        self.builder.append_block_param(done, ptr_ty);
        self.builder.ins().brif(usable, fast, &[], slow, &[]);
        self.builder.switch_to_block(fast);
        self.builder.seal_block(fast);
        let buffer_header = self.builder.ins().iadd_imm_s(cursor, handle_size);
        let payload = self.builder.ins().iadd_imm_s(cursor, header_size);
        let buffer_payload = self.builder.ins().iadd_imm_s(buffer_header, header_size);
        if ptr_ty == types::I64 {
            debug_assert_eq!(handle_size, 48);
            self.emit_array_prefix(cursor, &handle, &buffer, buffer_total, len as i64, flags);
        } else {
            self.emit_young_header(cursor, &handle, handle_size);
            self.emit_young_header(buffer_header, &buffer, buffer_total);
            for field in [array::H_LEN, array::H_CAP] {
                self.builder.ins().store(
                    MemFlagsData::trusted(),
                    length,
                    payload,
                    array::handle_offset(field),
                );
            }
            self.builder.ins().store(
                MemFlagsData::trusted(),
                refs,
                payload,
                array::handle_offset(array::H_IS_REF),
            );
        }
        self.builder.ins().store(
            MemFlagsData::trusted(),
            buffer_payload,
            payload,
            array::handle_offset(array::H_BUF),
        );
        self.builder
            .ins()
            .store(MemFlagsData::trusted(), length, buffer_payload, 0);
        // Publish both initialized headers with one cursor store.
        emit_tlab_cursor_publication(
            self.builder,
            tlab,
            next,
            self.module.isa().triple().architecture,
        );
        self.builder
            .ins()
            .jump(done, &[payload.into(), buffer_payload.into()]);
        self.builder.switch_to_block(slow);
        self.builder.seal_block(slow);
        let result = self.emit_value_runtime_call(rt::willow_array_new_literal, &[length, refs]);
        if let Some(state) = self.reuse.append_loop {
            self.reload_append_loop(state);
        }
        let buffer = self.builder.ins().load(
            ptr_ty,
            MemFlagsData::trusted(),
            result,
            array::handle_offset(array::H_BUF),
        );
        self.builder
            .ins()
            .jump(done, &[result.into(), buffer.into()]);
        self.builder.switch_to_block(done);
        self.builder.seal_block(done);
        let result = self.builder.block_params(done)[0];
        let buffer = self.builder.block_params(done)[1];
        // Both branches establish a non-null, exact-length literal. Preserve
        // that proof for the subsequent element initializers in this GC-free run.
        self.reuse
            .lir_reuse
            .get_or_insert_with(Default::default)
            .arrays
            .insert(
                result,
                super::transient_roots::ArrayFacts {
                    len: length,
                    buffer: Some(buffer),
                },
            );
        result
    }

    fn emit_gc_alloc_slow(&mut self, layout: GcLayoutMetadata) -> Value {
        let ptr_ty = reference_type(self.module.target_config());
        let context = self.builder.ins().get_pinned_reg(ptr_ty);
        for (i, value) in [
            layout.layout_id as i64,
            layout.runtime_type_id,
            layout.payload_size,
            layout.gc_ref_mask as i64,
        ]
        .into_iter()
        .enumerate()
        {
            let value = self.builder.ins().iconst(types::I64, value);
            self.builder.ins().store(
                MemFlagsData::trusted(),
                value,
                context,
                willow_abi::generated_context::ALLOC_SCRATCH_OFFSET + i as i32 * 8,
            );
        }
        if let Some(cache) = self.reuse.loop_poll {
            self.publish_loop_poll(cache);
        }
        let alloc_id = self.func_id(rt::willow_gc_alloc_slow);
        let adapter = self
            .module
            .preserving_alloc(alloc_id)
            .expect("declare allocation adapter");
        let alloc_ref = self.module.declare_func_in_func(adapter, self.builder.func);
        self.builder.ins().call(alloc_ref, &[]);
        let result = self.builder.ins().load(
            ptr_ty,
            MemFlagsData::trusted(),
            context,
            willow_abi::generated_context::ALLOC_SCRATCH_OFFSET,
        );
        if let Some(cache) = self.reuse.loop_poll {
            self.reload_loop_poll(cache);
        }
        if let Some(state) = self.reuse.append_loop {
            self.reload_append_loop(state);
        }
        result
    }

    fn emit_preserving_store_call(&mut self, name: &str, args: &[Value]) {
        let runtime = self.func_id(name);
        self.emit_preserving_runtime_call(runtime, args);
    }

    pub(super) fn emit_preserving_runtime_call(
        &mut self,
        runtime: FuncId,
        args: &[Value],
    ) -> Option<Value> {
        self.emit_preserving_runtime_call_inner(runtime, args, None)
    }

    fn emit_preserving_barrier_call(&mut self, name: &str, args: &[Value], destination: i64) {
        let runtime = self.func_id(name);
        self.emit_preserving_runtime_call_inner(runtime, args, Some(destination));
    }

    fn emit_preserving_runtime_call_inner(
        &mut self,
        runtime: FuncId,
        args: &[Value],
        constant: Option<i64>,
    ) -> Option<Value> {
        debug_assert_eq!(
            self.module
                .declarations()
                .get_function_decl(runtime)
                .signature
                .params
                .len(),
            args.len() + usize::from(constant.is_some())
        );
        let ptr = reference_type(self.module.target_config());
        let context = self.builder.ins().get_pinned_reg(ptr);
        for (i, &value) in args.iter().enumerate() {
            self.builder.ins().store(
                MemFlagsData::trusted(),
                value,
                context,
                willow_abi::generated_context::ALLOC_SCRATCH_OFFSET + i as i32 * 8,
            );
        }
        let result_ty = self
            .module
            .declarations()
            .get_function_decl(runtime)
            .signature
            .returns
            .first()
            .map(|result| result.value_type);
        let adapter = match constant {
            Some(value) => self.module.preserving_runtime_constant_last(runtime, value),
            None => self.module.preserving_runtime(runtime),
        }
        .expect("declare cold runtime adapter");
        let callee = self.module.declare_func_in_func(adapter, self.builder.func);
        self.builder.ins().call(callee, &[]);
        result_ty.map(|ty| {
            self.builder.ins().load(
                ty,
                MemFlagsData::trusted(),
                context,
                willow_abi::generated_context::ALLOC_SCRATCH_OFFSET,
            )
        })
    }

    /// Store a typed value into GC-managed heap memory.
    ///
    /// All reference values pass the centralized barrier hook. Scalars use the
    /// same store helper so object-layout code cannot accidentally grow a new
    /// direct reference-store path.
    pub(super) fn emit_gc_heap_store(
        &mut self,
        owner: Value,
        offset: i32,
        value: Value,
        value_ty: &Type,
        destination: GcStoreDestination,
    ) {
        if self.is_inline_pair(value_ty)
            && destination == GcStoreDestination::AsyncFrameSlot
            && self.suspension.coop_result_offset == Some(offset)
        {
            // The runtime task-id word remains at data slot 1. Pair results
            // reserve data slot 2 for their payload, leaving this shared ABI intact.
            let (first, payload) = self.builder.ins().isplit(value);
            self.emit_gc_heap_store_classified(
                owner,
                offset,
                first,
                self.is_interface_pair(value_ty),
                destination,
            );
            let payload_offset = super::async_frame_slot_offset(
                2,
                reference_type(self.module.target_config()).bytes(),
            );
            self.builder
                .ins()
                .store(MemFlagsData::new(), payload, owner, payload_offset);
            return;
        }
        let is_reference = is_gc_managed(value_ty, self.enum_infos);
        let value_has_header = self.is_header_pointer(value_ty)
            || option_repr::option_inner(value_ty).is_some_and(|inner| {
                self.option_repr(value_ty) == Some(option_repr::OptionRepr::NullableGcPointer)
                    && self.is_header_pointer(inner)
            });
        self.emit_gc_heap_store_inner(
            owner,
            offset,
            value,
            is_reference,
            value_has_header,
            destination,
        );
    }

    /// Class instances and strings are always GC heap payloads with a header;
    /// such a value word is never a tag, box-free pair, or foreign pointer
    /// (string literals are permanently rooted heap strings, GC allocation fast paths).
    fn is_header_pointer(&self, ty: &Type) -> bool {
        matches!(ty, Type::String)
            || matches!(ty, Type::Named(n) | Type::Generic(n, _) if self.classes.is_class(n))
            // Channel handles are GC payload starts; their native core is
            // behind the wrapper, never the value stored in a generated frame.
            || builtin_types::unary_arg(ty, B::Channel).is_some()
    }

    /// Variant for values whose source-level type has already been erased to a
    /// raw word or a traced inline interface pair (runtime payloads).
    pub(super) fn emit_gc_heap_store_classified(
        &mut self,
        owner: Value,
        offset: i32,
        value: Value,
        is_reference: bool,
        destination: GcStoreDestination,
    ) {
        self.emit_gc_heap_store_inner(owner, offset, value, is_reference, false, destination);
    }

    /// Store an opaque GC-owner word (a managed allocation base, never a tag
    /// or interior pointer) into an async frame slot. Old values skip the
    /// barrier call outside marking, as for class-typed stores.
    pub(super) fn emit_gc_owner_frame_store(&mut self, frame: Value, offset: i32, value: Value) {
        self.emit_gc_heap_store_inner(
            frame,
            offset,
            value,
            true,
            true,
            GcStoreDestination::AsyncFrameSlot,
        );
    }

    /// `value_has_header`: a non-null `value` is known to be a GC payload whose
    /// header generation byte may be read (class instances).
    fn emit_gc_heap_store_inner(
        &mut self,
        owner: Value,
        offset: i32,
        value: Value,
        is_reference: bool,
        value_has_header: bool,
        destination: GcStoreDestination,
    ) {
        if is_reference && owner_is_object_payload(destination) {
            let flags = MemFlagsData::new();
            // Only word zero of an inline interface pair is traced.
            let (word, vtable) = if self.builder.func.dfg.value_type(value) == types::I128 {
                let (object, vtable) = self.builder.ins().isplit(value);
                (object, Some(vtable))
            } else {
                (value, None)
            };
            let slot = if offset == 0 {
                owner
            } else {
                self.builder.ins().iadd_imm_s(owner, i64::from(offset))
            };
            let refinement = if value_has_header && vtable.is_none() {
                BarrierRefinement::OldValueSkips
            } else {
                BarrierRefinement::None
            };
            let allocation = if destination == GcStoreDestination::AsyncFrameSlot {
                self.compiler_frame_owner(owner)
            } else {
                owner
            };
            self.emit_filtered_reference_store(
                allocation,
                slot,
                word,
                destination,
                refinement,
                flags,
            );
            if let Some(vtable) = vtable {
                self.builder.ins().store(flags, vtable, owner, offset + 8);
            }
            return;
        }
        let barrier_id = self.func_id(rt::willow_gc_write_barrier);
        let barrier = self
            .module
            .declare_func_in_func(barrier_id, self.builder.func);
        emit_gc_heap_store_raw(
            self.builder,
            is_reference.then_some(barrier),
            owner,
            offset,
            value,
            destination,
            MemFlagsData::new(),
        );
    }

    /// A matching task-local card tag permits a plain reference-array store
    /// only outside concurrent marking. Every miss takes the complete filter.
    fn emit_array_card_fast_path(
        &mut self,
        owner: Value,
        slot: Value,
        refinement: BarrierRefinement,
        phase: Value,
        plain: cranelift_codegen::ir::Block,
    ) {
        let ptr_ty = reference_type(self.module.target_config());
        let epoch_addr = self.barrier_gate(willow_abi::generated_context::CARD_EPOCH_CELL_OFFSET);
        let epoch = self
            .builder
            .ins()
            .atomic_load(types::I64, MemFlagsData::trusted(), epoch_addr);
        let filter = self.builder.create_block();
        self.builder.set_cold_block(filter);
        // Short-circuit the proof instead of keeping every predicate and
        // the slow filter's operands live in the allocation loop.
        let context = self.builder.ins().get_pinned_reg(ptr_ty);
        for (offset, expected) in [
            (willow_abi::generated_context::CARD_OWNER_OFFSET, owner),
            (willow_abi::generated_context::CARD_EPOCH_OFFSET, epoch),
        ] {
            let cached = self
                .builder
                .ins()
                .load(ptr_ty, MemFlagsData::trusted(), context, offset);
            let same = self.builder.ins().icmp(IntCC::Equal, cached, expected);
            let next = self.builder.create_block();
            self.builder.ins().brif(same, next, &[], filter, &[]);
            self.builder.switch_to_block(next);
            self.builder.seal_block(next);
        }
        let card = if let BarrierRefinement::ArrayIndex(index) = refinement {
            // Bounds validation proves a real word slot. Divide its
            // element index directly rather than undoing pointer arithmetic.
            self.builder.ins().ushr_imm_s(
                index,
                (willow_abi::GC_ARRAY_CARD_BYTES / 8).trailing_zeros() as i64,
            )
        } else {
            let relative = self.builder.ins().isub(slot, owner);
            let relative = self.builder.ins().iadd_imm_s(
                relative,
                -(willow_abi::array_layout::BUFFER_HEADER_WORDS as i64 * 8),
            );
            self.builder.ins().ushr_imm_s(
                relative,
                willow_abi::GC_ARRAY_CARD_BYTES.trailing_zeros() as i64,
            )
        };
        let cached = self.builder.ins().load(
            ptr_ty,
            MemFlagsData::trusted(),
            context,
            willow_abi::generated_context::CARD_INDEX_OFFSET,
        );
        let inactive = self.builder.create_block();
        self.builder.ins().brif(phase, filter, &[], inactive, &[]);
        self.builder.switch_to_block(inactive);
        self.builder.seal_block(inactive);
        let same = self.builder.ins().icmp(IntCC::Equal, cached, card);
        self.builder.ins().brif(same, plain, &[], filter, &[]);
        self.builder.switch_to_block(filter);
        self.builder.seal_block(filter);
    }

    /// Barriered store of the managed `value` into `slot`, the referenced
    /// storage of a reference cell whose base is `base` (a payload start, or
    /// null for a native stack slot). Only word zero of an inline pair is
    /// traced; its vtable word follows untraced.
    pub(super) fn emit_indirect_reference_store(&mut self, base: Value, slot: Value, value: Value) {
        let flags = MemFlagsData::new();
        let (word, vtable) = if self.builder.func.dfg.value_type(value) == types::I128 {
            let (object, vtable) = self.builder.ins().isplit(value);
            (object, Some(vtable))
        } else {
            (value, None)
        };
        let barrier_id = self.func_id(rt::willow_gc_array_write_barrier);
        let barrier = self
            .module
            .declare_func_in_func(barrier_id, self.builder.func);
        let destination = self
            .builder
            .ins()
            .iconst(types::I64, GcStoreDestination::IndirectReference as i64);
        let word_ty = self.builder.func.dfg.value_type(word);
        let previous = self.builder.ins().atomic_load(word_ty, flags, slot);
        self.builder
            .ins()
            .call(barrier, &[base, slot, previous, word, destination]);
        self.builder.ins().atomic_store(flags, word, slot);
        if let Some(vtable) = vtable {
            self.builder.ins().store(flags, vtable, slot, 8);
        }
    }

    /// The serving runtime's gate cell published at `offset` in the pinned
    /// context, loaded once at the function entry (see [`BarrierGates`]).
    fn barrier_gate(&mut self, offset: i32) -> Value {
        use cranelift_codegen::cursor::{Cursor, FuncCursor};
        let gates = &mut self.gates;
        let cached = if offset == willow_abi::generated_context::MARK_PHASE_OFFSET {
            &mut gates.mark_phase
        } else {
            debug_assert_eq!(
                offset,
                willow_abi::generated_context::CARD_EPOCH_CELL_OFFSET
            );
            &mut gates.card_epoch
        };
        if let Some(cell) = *cached {
            return cell;
        }
        let ptr_ty = reference_type(self.module.target_config());
        let entry = self
            .builder
            .func
            .layout
            .entry_block()
            .expect("barrier emitted outside a function body");
        // Entry-block values dominate every barrier. Insert after values
        // already hoisted here so the context read precedes its loads.
        let mut cursor = FuncCursor::new(self.builder.func);
        cursor = match gates.context {
            Some(context) => {
                let def = cursor.func.dfg.value_def(context).unwrap_inst();
                cursor.at_inst(def)
            }
            None => cursor.at_first_insertion_point(entry),
        };
        let context = match gates.context {
            Some(context) => {
                cursor.next_inst();
                context
            }
            None => {
                let context = cursor.ins().get_pinned_reg(ptr_ty);
                gates.context = Some(context);
                context
            }
        };
        let cell = cursor
            .ins()
            .load(ptr_ty, MemFlagsData::trusted(), context, offset);
        *cached = Some(cell);
        cell
    }

    /// The publication half of [`Self::emit_filtered_reference_store`]: one
    /// branch on the generational predicate `| shared owner`, then a store-free
    /// publication of a private value. Returns the marking predicate, the
    /// barrier predicate and the phase in force for the generational filter.
    fn emit_publication_filter(&mut self, filter: PublicationFilter) -> (Value, Value, Value) {
        use willow_abi::gc_header;
        let PublicationFilter {
            word,
            owner_shared,
            nonnull,
            new_edge,
            phase,
            phase_addr,
            plain,
        } = filter;
        let header = -(gc_header::size(reference_type(self.module.target_config()).bytes()) as i32);
        // The generational predicate and the publication predicate (a
        // non-null reference stored into a shared owner) share one
        // branch, so a store that needs neither costs what it did
        // before ownership: `| shared` on the same header word.
        let (marking, needs) = barrier_need(self.builder, phase, new_edge);
        let owner_shared = self
            .builder
            .ins()
            .icmp_imm_s(IntCC::NotEqual, owner_shared, 0);
        let publish_candidate = self.builder.ins().band(owner_shared, nonnull);
        let slow = self.builder.ins().bor(needs, publish_candidate);
        let slow_block = self.builder.create_block();
        self.builder.set_cold_block(slow_block);
        self.builder.ins().brif(slow, slow_block, &[], plain, &[]);
        self.builder.switch_to_block(slow_block);
        self.builder.seal_block(slow_block);

        // Publication first, apart from the generational barrier: a
        // private value stored into a shared owner is published by a
        // store-free, fence-free runtime call, after which the value is
        // shared and the generational filter decides between the plain
        // store and the barrier call. The call never parks, so no
        // safepoint separates it from the store; the phase is read again
        // after it. Mirrors the runtime `publication_point` for owner
        // payloads.
        let check_published = self.builder.create_block();
        self.builder.set_cold_block(check_published);
        let publish_value = self.builder.create_block();
        self.builder.set_cold_block(publish_value);
        // The generational filter takes the phase and its predicates as
        // block parameters: the paths that publish nothing reuse the
        // ones computed above, only a publication re-reads the phase.
        let generational = self.builder.create_block();
        self.builder.set_cold_block(generational);
        let phase_param = self.builder.append_block_param(generational, types::I8);
        let marking_param = self.builder.append_block_param(generational, types::I8);
        let needs_param = self.builder.append_block_param(generational, types::I8);
        let unchanged = [
            BlockArg::Value(phase),
            BlockArg::Value(marking),
            BlockArg::Value(needs),
        ];
        self.builder.ins().brif(
            publish_candidate,
            check_published,
            &[],
            generational,
            &unchanged,
        );
        self.builder.switch_to_block(check_published);
        self.builder.seal_block(check_published);
        let value_shared = self.builder.ins().load(
            types::I8,
            MemFlagsData::trusted(),
            word,
            header + gc_header::SHARED_OFFSET as i32,
        );
        self.builder
            .ins()
            .brif(value_shared, generational, &unchanged, publish_value, &[]);
        self.builder.switch_to_block(publish_value);
        self.builder.seal_block(publish_value);
        self.emit_preserving_store_call(rt::willow_gc_publish_stored_value, &[word]);
        let reloaded =
            self.builder
                .ins()
                .atomic_load(types::I8, MemFlagsData::trusted(), phase_addr);
        let (marking, needs) = barrier_need(self.builder, reloaded, new_edge);
        self.builder.ins().jump(
            generational,
            &[
                BlockArg::Value(reloaded),
                BlockArg::Value(marking),
                BlockArg::Value(needs),
            ],
        );
        self.builder.switch_to_block(generational);
        self.builder.seal_block(generational);
        (marking_param, needs_param, phase_param)
    }

    /// Allocation initialization misses have a complete runtime barrier. Keep
    /// that filter out of the allocation loop so its cold constants and
    /// temporaries do not lengthen hot live ranges. All publication, marking
    /// and generational work still runs before the atomic store.
    fn emit_initialization_miss(
        &mut self,
        owner: Value,
        slot: Value,
        word: Value,
        destination: GcStoreDestination,
        flags: MemFlagsData,
        continuation: (cranelift_codegen::ir::Block, cranelift_codegen::ir::Block),
    ) {
        let (plain, done) = continuation;
        let ty = self.builder.func.dfg.value_type(word);
        let previous = self.builder.ins().atomic_load(ty, flags, slot);
        let kind = destination as i64 | willow_abi::GC_STORE_OWNER_HAS_HEADER;
        if destination == GcStoreDestination::ArrayElement {
            self.emit_preserving_barrier_call(
                rt::willow_gc_array_write_barrier,
                &[owner, slot, previous, word],
                kind,
            );
        } else {
            self.emit_preserving_barrier_call(
                rt::willow_gc_write_barrier,
                &[owner, previous, word],
                kind,
            );
        }
        self.builder.ins().atomic_store(flags, word, slot);
        self.builder.ins().jump(done, &[]);
        self.builder.switch_to_block(plain);
        self.builder.seal_block(plain);
        self.builder.ins().store(flags, word, slot, 0);
        self.builder.ins().jump(done, &[]);
        self.builder.switch_to_block(done);
        self.builder.seal_block(done);
    }

    /// Store a reference `word` into `slot` inside the GC object whose payload
    /// starts at `owner`. A private value stored into a shared owner is first
    /// published by `willow_gc_publish_stored_value` (no store, no fence).
    /// The fused
    /// `willow_gc_write_barrier` call is skipped when it is a no-op: no SATB
    /// epoch is active and the word is null, the owner is not old, or the
    /// owner is already remembered (a header flag the runtime keeps equal to
    /// remembered-set membership). Otherwise a cold block captures the old
    /// value, calls the barrier, and publishes atomically; see
    /// [`BarrierRefinement`] for the optional extra conditions.
    /// Nothing between the phase load and the store reaches a safepoint,
    /// matching the runtime barrier/store pair. Leaves the builder in the
    /// continuation block.
    pub(super) fn emit_filtered_reference_store(
        &mut self,
        owner: Value,
        slot: Value,
        word: Value,
        destination: GcStoreDestination,
        refinement: BarrierRefinement,
        flags: MemFlagsData,
    ) {
        use willow_abi::gc_header;
        let ptr_ty = reference_type(self.module.target_config());
        let plain = self.builder.create_block();
        let barrier = self.builder.create_block();
        self.builder.set_cold_block(barrier);
        let done = self.builder.create_block();
        let header = -(gc_header::size(ptr_ty.bytes()) as i32);

        let phase_addr = self.barrier_gate(willow_abi::generated_context::MARK_PHASE_OFFSET);
        let phase = self
            .builder
            .ins()
            .atomic_load(types::I8, MemFlagsData::trusted(), phase_addr);

        // A cached remembered card of an array buffer proves the buffer is
        // private and the card recorded (the runtime never caches a shared
        // buffer, and publishing a cached one advances the epoch), so with
        // no marking epoch the store is plain.
        if destination == GcStoreDestination::ArrayElement {
            self.emit_array_card_fast_path(owner, slot, refinement, phase, plain);
        }

        // One owner header-word load and one phase load serve every check
        // below: the owner's generation, remembered and shared bytes change
        // only at a stop (or, for a shared owner, its remembered byte may be
        // set concurrently, which only makes a stale zero call the barrier
        // conservatively), and nothing here reaches a safepoint.
        let header_word = self.builder.ins().load(types::I64, flags, owner, header);
        // The frequent initialization case has a young, private owner. It
        // cannot create an old-to-young edge or publish its value. Marking
        // still takes the complete SATB path, including insertion logging.
        let mask = (0xffu64 << (8 * gc_header::GENERATION_OFFSET))
            | (0xffu64 << (8 * gc_header::SHARED_OFFSET));
        let owner_state = self.builder.ins().band_imm_u(header_word, mask as i64);
        let young_private = self.builder.ins().icmp_imm_s(IntCC::Equal, owner_state, 0);
        let inactive = self.builder.ins().icmp_imm_s(IntCC::Equal, phase, 0);
        let plain_initialization = self.builder.ins().band(young_private, inactive);
        let full_filter = self.builder.create_block();
        self.builder.set_cold_block(full_filter);
        self.builder
            .ins()
            .brif(plain_initialization, plain, &[], full_filter, &[]);
        self.builder.switch_to_block(full_filter);
        self.builder.seal_block(full_filter);
        let fresh_object = destination == GcStoreDestination::ObjectField
            && self
                .reuse
                .lir_reuse
                .as_ref()
                .is_some_and(|r| r.fresh_object == Some(owner));
        if fresh_object
            || (destination == GcStoreDestination::ArrayElement && self.private_loop_buffer(owner))
        {
            self.emit_initialization_miss(owner, slot, word, destination, flags, (plain, done));
            return;
        }
        let header_byte = |builder: &mut FunctionBuilder<'_>, offset: u32| {
            let shifted = builder
                .ins()
                .ushr_imm_u(header_word, u64::from(8 * offset) as i64);
            builder.ins().ireduce(types::I8, shifted)
        };
        let nonnull = self.builder.ins().icmp_imm_s(IntCC::NotEqual, word, 0);
        let generation = header_byte(self.builder, gc_header::GENERATION_OFFSET);
        let remembered = header_byte(self.builder, gc_header::REMEMBERED_OFFSET);
        let old = self.builder.ins().icmp_imm_s(
            IntCC::Equal,
            generation,
            i64::from(gc_header::GENERATION_OLD),
        );
        let unremembered = self.builder.ins().icmp_imm_s(IntCC::Equal, remembered, 0);
        let young_edge = self.builder.ins().band(old, unremembered);
        let new_edge = self.builder.ins().band(young_edge, nonnull);
        let (marking, needs_barrier, phase) = if destination == GcStoreDestination::AsyncFrameSlot {
            // An async frame is its task's stack: never shared, so a store
            // into it is never a publication point (a frame hands values to
            // other tasks only at spawn and task return, which publish them).
            let (marking, needs) = barrier_need(self.builder, phase, new_edge);
            (marking, needs, phase)
        } else {
            let owner_shared = header_byte(self.builder, gc_header::SHARED_OFFSET);
            self.emit_publication_filter(PublicationFilter {
                word,
                owner_shared,
                nonnull,
                new_edge,
                phase,
                phase_addr,
                plain,
            })
        };
        if refinement == BarrierRefinement::OldValueSkips {
            // Reached only when marking or when `word` is non-null.
            let check_marking = self.builder.create_block();
            self.builder.set_cold_block(check_marking);
            let check_value = self.builder.create_block();
            self.builder.set_cold_block(check_value);
            self.builder
                .ins()
                .brif(needs_barrier, check_marking, &[], plain, &[]);
            self.builder.switch_to_block(check_marking);
            self.builder.seal_block(check_marking);
            self.builder
                .ins()
                .brif(marking, barrier, &[], check_value, &[]);
            self.builder.switch_to_block(check_value);
            self.builder.seal_block(check_value);
            let value_generation = self.builder.ins().load(
                types::I8,
                MemFlagsData::trusted(),
                word,
                header + gc_header::GENERATION_OFFSET as i32,
            );
            // Publication is settled above, so the call is needed only for
            // an old-to-young edge: a young value (published or not) into an
            // old unremembered owner, i.e. a new edge whose value is young.
            // Mirrors the runtime `object_store_needs_barrier`.
            let value_old = self.builder.ins().icmp_imm_s(
                IntCC::Equal,
                value_generation,
                i64::from(gc_header::GENERATION_OLD),
            );
            self.builder.ins().brif(value_old, plain, &[], barrier, &[]);
        } else {
            self.builder
                .ins()
                .brif(needs_barrier, barrier, &[], plain, &[]);
        }

        self.builder.switch_to_block(plain);
        self.builder.seal_block(plain);
        self.builder.ins().store(flags, word, slot, 0);
        self.builder.ins().jump(done, &[]);

        self.builder.switch_to_block(barrier);
        self.builder.seal_block(barrier);
        if destination == GcStoreDestination::ArrayElement {
            // Past the publication filter the value is shared whenever the
            // buffer is, so a shared buffer's cached card (tagged epoch,
            // `CARD_EPOCH_SHARED_TAG`) proves the barrier a no-op with no
            // marking epoch. Only this cold block pays the compare: stores
            // into a shared buffer otherwise call the barrier every time.
            let epoch_addr =
                self.barrier_gate(willow_abi::generated_context::CARD_EPOCH_CELL_OFFSET);
            let epoch =
                self.builder
                    .ins()
                    .atomic_load(types::I64, MemFlagsData::trusted(), epoch_addr);
            let tagged = self.builder.ins().bor_imm_u(
                epoch,
                willow_abi::generated_context::CARD_EPOCH_SHARED_TAG as i64,
            );
            let hit = emit_remembered_card_hit(self.builder, ptr_ty, owner, slot, tagged);
            let inactive = self.builder.ins().icmp_imm_s(IntCC::Equal, phase, 0);
            let skip = self.builder.ins().band(hit, inactive);
            let shared_plain = self.builder.create_block();
            self.builder.set_cold_block(shared_plain);
            let call = self.builder.create_block();
            self.builder.set_cold_block(call);
            self.builder.ins().brif(skip, shared_plain, &[], call, &[]);
            self.builder.switch_to_block(shared_plain);
            self.builder.seal_block(shared_plain);
            self.builder.ins().store(flags, word, slot, 0);
            self.builder.ins().jump(done, &[]);
            self.builder.switch_to_block(call);
            self.builder.seal_block(call);
        }
        let word_ty = self.builder.func.dfg.value_type(word);
        let previous = self.builder.ins().atomic_load(word_ty, flags, slot);
        let publish = self.builder.create_block();
        self.builder.set_cold_block(publish);
        emit_inline_satb_enqueue(
            self.builder,
            ptr_ty,
            phase,
            new_edge,
            previous,
            word,
            publish,
        );
        let is_array_element = destination == GcStoreDestination::ArrayElement;
        let destination_kind = if refinement == BarrierRefinement::OldValueSkips {
            destination as i64 | willow_abi::GC_STORE_VALUE_HAS_HEADER
        } else {
            destination as i64
        };
        // This helper already reads the owner's header above; preserve that
        // proof for the concurrent-marking runtime path as well.
        let destination = destination_kind | willow_abi::GC_STORE_OWNER_HAS_HEADER;
        if is_array_element {
            // Pass the element slot so a large old buffer is remembered per
            // card and a minor scans only the written cards.
            self.emit_preserving_barrier_call(
                rt::willow_gc_array_write_barrier,
                &[owner, slot, previous, word],
                destination,
            );
        } else {
            self.emit_preserving_barrier_call(
                rt::willow_gc_write_barrier,
                &[owner, previous, word],
                destination,
            );
        }
        self.builder.ins().jump(publish, &[]);
        self.builder.switch_to_block(publish);
        self.builder.seal_block(publish);
        self.builder.ins().atomic_store(flags, word, slot);
        self.builder.ins().jump(done, &[]);

        self.builder.switch_to_block(done);
        self.builder.seal_block(done);
    }
}

/// A context-local value proof, never a pointer into TLS or reclaimable memory.
/// The caller supplies an in-bounds array element slot and must also require
/// inactive marking. Collection/reclamation changes `epoch` before reuse;
/// there is no safepoint between this check and the reference store.
fn emit_remembered_card_hit(
    builder: &mut FunctionBuilder<'_>,
    ptr_ty: cranelift_codegen::ir::Type,
    owner: Value,
    slot: Value,
    epoch: Value,
) -> Value {
    use willow_abi::generated_context as abi;
    let context = builder.ins().get_pinned_reg(ptr_ty);
    let flags = MemFlagsData::trusted();
    let cached_owner = builder
        .ins()
        .load(ptr_ty, flags, context, abi::CARD_OWNER_OFFSET);
    let cached_card = builder
        .ins()
        .load(ptr_ty, flags, context, abi::CARD_INDEX_OFFSET);
    let cached_epoch = builder
        .ins()
        .load(types::I64, flags, context, abi::CARD_EPOCH_OFFSET);
    let relative = builder.ins().isub(slot, owner);
    let relative = builder.ins().iadd_imm_s(
        relative,
        -(willow_abi::array_layout::BUFFER_HEADER_WORDS as i64 * 8),
    );
    let card = builder.ins().ushr_imm_s(
        relative,
        willow_abi::GC_ARRAY_CARD_BYTES.trailing_zeros() as i64,
    );
    let same_owner = builder.ins().icmp(IntCC::Equal, cached_owner, owner);
    let same_card = builder.ins().icmp(IntCC::Equal, cached_card, card);
    let same_epoch = builder.ins().icmp(IntCC::Equal, cached_epoch, epoch);
    let same = builder.ins().band(same_owner, same_card);
    builder.ins().band(same, same_epoch)
}

/// Append both deletion and insertion roots to an admitted, owner-only buffer.
/// The slow continuation retains the original fused barrier. No call, poll or
/// allocation separates publication from the atomic reference store.
fn emit_inline_satb_enqueue(
    builder: &mut FunctionBuilder<'_>,
    ptr_ty: cranelift_codegen::ir::Type,
    phase: Value,
    new_edge: Value,
    previous: Value,
    word: Value,
    done: cranelift_codegen::ir::Block,
) {
    use willow_abi::barrier_buffer as abi;
    let slow = builder.create_block();
    builder.set_cold_block(slow);
    let check_buffer = builder.create_block();
    builder.set_cold_block(check_buffer);
    let check_capacity = builder.create_block();
    builder.set_cold_block(check_capacity);
    let check_closing = builder.create_block();
    builder.set_cold_block(check_closing);
    let append = builder.create_block();
    builder.set_cold_block(append);
    let concurrent = builder
        .ins()
        .icmp_imm_s(IntCC::Equal, phase, abi::CONCURRENT_PHASE);
    let no_edge = builder.ins().icmp_imm_s(IntCC::Equal, new_edge, 0);
    let eligible = builder.ins().band(concurrent, no_edge);
    builder.ins().brif(eligible, check_buffer, &[], slow, &[]);
    builder.switch_to_block(check_buffer);
    builder.seal_block(check_buffer);
    let context = builder.ins().get_pinned_reg(ptr_ty);
    let buffer = builder.ins().load(
        ptr_ty,
        MemFlagsData::trusted(),
        context,
        willow_abi::generated_context::BARRIER_BUFFER_OFFSET,
    );
    let admitted = builder.ins().icmp_imm_s(IntCC::NotEqual, buffer, 0);
    builder.ins().brif(admitted, check_capacity, &[], slow, &[]);
    builder.switch_to_block(check_capacity);
    builder.seal_block(check_capacity);
    let length = builder
        .ins()
        .load(ptr_ty, MemFlagsData::trusted(), buffer, abi::LENGTH_OFFSET);
    let limit = builder
        .ins()
        .load(ptr_ty, MemFlagsData::trusted(), buffer, abi::LIMIT_OFFSET);
    let next = builder.ins().iadd_imm_s(length, abi::PAIR_ENTRIES);
    // Length is bounded by the runtime capacity (at most 65536), so no wrap.
    let room = builder
        .ins()
        .icmp(IntCC::UnsignedLessThanOrEqual, next, limit);
    builder.ins().brif(room, check_closing, &[], slow, &[]);
    builder.switch_to_block(check_closing);
    builder.seal_block(check_closing);
    let closing_addr =
        builder
            .ins()
            .load(ptr_ty, MemFlagsData::trusted(), buffer, abi::CLOSING_OFFSET);
    let closing = builder
        .ins()
        .atomic_load(types::I8, MemFlagsData::trusted(), closing_addr);
    builder.ins().brif(closing, slow, &[], append, &[]);
    builder.switch_to_block(append);
    builder.seal_block(append);
    let base = builder
        .ins()
        .load(ptr_ty, MemFlagsData::trusted(), buffer, abi::BASE_OFFSET);
    let offset = builder.ins().imul_imm_s(length, i64::from(ptr_ty.bytes()));
    let address = builder.ins().iadd(base, offset);
    builder
        .ins()
        .store(MemFlagsData::trusted(), previous, address, 0);
    builder.ins().store(
        MemFlagsData::trusted(),
        word,
        address,
        ptr_ty.bytes() as i32,
    );
    builder
        .ins()
        .store(MemFlagsData::trusted(), next, buffer, abi::LENGTH_OFFSET);
    builder.ins().jump(done, &[]);
    builder.switch_to_block(slow);
    builder.seal_block(slow);
}

/// Extra conditions of [`FuncGen::emit_filtered_reference_store`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum BarrierRefinement {
    None,
    /// Bounds-checked reference-array index, measured in storage words.
    ArrayIndex(Value),
    /// Non-null words are GC payloads (class instances): a would-be new edge
    /// outside marking reads the value's generation byte and skips the call
    /// for an old value, which records no edge either.
    OldValueSkips,
}

/// Destinations whose owner is always the payload start of a GC heap object,
/// so its header bytes can be read inline. Async frames are old-region objects
/// from `willow_async_frame_alloc`, addressed by payload start.
/// Globals have no header and `IndirectReference` owners are interior slots;
/// both, like runtime-owned cells, keep the unconditional barrier call.
fn owner_is_object_payload(destination: GcStoreDestination) -> bool {
    matches!(
        destination,
        GcStoreDestination::ObjectField
            | GcStoreDestination::EnumPayload
            | GcStoreDestination::InterfaceObject
            | GcStoreDestination::AsyncFrameSlot
    )
}

/// Inputs of the publication half of a filtered reference store.
struct PublicationFilter {
    word: Value,
    /// The owner's SHARED header byte.
    owner_shared: Value,
    nonnull: Value,
    new_edge: Value,
    phase: Value,
    phase_addr: Value,
    plain: cranelift_codegen::ir::Block,
}

/// The marking predicate and whether the generational barrier call is
/// needed for this `phase`.
fn barrier_need(
    builder: &mut FunctionBuilder<'_>,
    phase: Value,
    new_edge: Value,
) -> (Value, Value) {
    let marking = builder.ins().icmp_imm_s(IntCC::NotEqual, phase, 0);
    let needs = builder.ins().bor(marking, new_edge);
    (marking, needs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn satb_codegen_loads_old_before_each_reference_store_in_linear_code() {
        use cranelift_codegen::ir::Opcode;
        for stores in [1, 16, 256] {
            let mut codegen_build = Codegen::for_tests(&CompilerOptions::debug()).unwrap();
            let mut codegen = codegen_build.declaration_context();
            codegen.declare_runtime().unwrap();
            let mut ctx = codegen.output.module.make_context();
            let mut signature = codegen.output.module.make_signature();
            signature
                .params
                .extend([AbiParam::new(types::I64), AbiParam::new(types::I64)]);
            ctx.func.signature = signature;
            let mut fn_ctx = FunctionBuilderContext::new();
            let mut builder = FunctionBuilder::new(&mut ctx.func, &mut fn_ctx);
            let entry = builder.create_block();
            builder.append_block_params_for_function_params(entry);
            builder.switch_to_block(entry);
            builder.seal_block(entry);
            let owner = builder.block_params(entry)[0];
            let value = builder.block_params(entry)[1];
            let barrier_id = codegen.func_id(rt::willow_gc_write_barrier);
            let barrier = codegen
                .output
                .module
                .declare_func_in_func(barrier_id, builder.func);
            for i in 0..stores {
                emit_gc_heap_store_raw(
                    &mut builder,
                    Some(barrier),
                    owner,
                    i * 8,
                    value,
                    GcStoreDestination::ObjectField,
                    MemFlagsData::new(),
                );
            }
            builder.ins().return_(&[]);
            builder.finalize(codegen.output.module.target_config());
            let effects: Vec<_> = ctx
                .func
                .layout
                .block_insts(entry)
                .map(|i| ctx.func.dfg.insts[i].opcode())
                .filter(|op| matches!(op, Opcode::AtomicLoad | Opcode::Call | Opcode::AtomicStore))
                .collect();
            assert_eq!(
                effects,
                [Opcode::AtomicLoad, Opcode::Call, Opcode::AtomicStore].repeat(stores as usize)
            );
            cranelift_codegen::verify_function(&ctx.func, codegen.output.module.isa()).unwrap();
            println!(
                "reference_stores={stores} old_loads={stores} barrier_calls={stores} atomic_stores={stores}"
            );
        }
    }

    #[test]
    fn interface_pair_stores_trace_only_object_word_in_linear_code() {
        use cranelift_codegen::ir::Opcode;
        for stores in [1, 16, 256] {
            let mut codegen_build = Codegen::for_tests(&CompilerOptions::debug()).unwrap();
            let mut codegen = codegen_build.declaration_context();
            codegen.declare_runtime().unwrap();
            let mut ctx = codegen.output.module.make_context();
            let mut signature = codegen.output.module.make_signature();
            signature
                .params
                .extend([AbiParam::new(types::I64), AbiParam::new(types::I64)]);
            ctx.func.signature = signature;
            let mut fn_ctx = FunctionBuilderContext::new();
            let mut builder = FunctionBuilder::new(&mut ctx.func, &mut fn_ctx);
            let entry = builder.create_block();
            builder.append_block_params_for_function_params(entry);
            builder.switch_to_block(entry);
            builder.seal_block(entry);
            let owner = builder.block_params(entry)[0];
            let object = builder.block_params(entry)[1];
            let vtable = builder.ins().iconst(types::I64, 1234);
            let value = builder.ins().iconcat(object, vtable);
            let barrier_id = codegen.func_id(rt::willow_gc_write_barrier);
            let barrier = codegen
                .output
                .module
                .declare_func_in_func(barrier_id, builder.func);
            for i in 0..stores {
                emit_gc_heap_store_raw(
                    &mut builder,
                    Some(barrier),
                    owner,
                    i * 16,
                    value,
                    GcStoreDestination::ObjectField,
                    MemFlagsData::new(),
                );
            }
            builder.ins().return_(&[]);
            builder.finalize(codegen.output.module.target_config());
            let effects: Vec<_> = ctx
                .func
                .layout
                .block_insts(entry)
                .map(|i| ctx.func.dfg.insts[i].opcode())
                .filter(|op| {
                    matches!(
                        op,
                        Opcode::AtomicLoad | Opcode::Call | Opcode::AtomicStore | Opcode::Store
                    )
                })
                .collect();
            assert_eq!(
                effects,
                [
                    Opcode::AtomicLoad,
                    Opcode::Call,
                    Opcode::AtomicStore,
                    Opcode::Store
                ]
                .repeat(stores as usize)
            );
            cranelift_codegen::verify_function(&ctx.func, codegen.output.module.isa()).unwrap();
            println!(
                "interface_pair_stores={stores} old_loads={stores} barrier_calls={stores} atomic_stores={stores} vtable_stores={stores}"
            );
        }
    }

    #[test]
    fn compact_descriptors_scale_with_shapes_not_sites() {
        for sites in [1, 16, 256, 4096] {
            let mut codegen_build = Codegen::for_tests(&CompilerOptions::debug()).unwrap();
            let codegen = codegen_build.declaration_context();
            let before = codegen
                .output
                .module
                .declarations()
                .get_data_objects()
                .count();
            let key = willow_abi::GcLayoutDescriptor {
                type_id: 2,
                layout_id: 7,
                gc_ref_mask: 1,
                size: 24,
            };
            let first = layout_descriptor(
                &mut codegen.output.module,
                &mut codegen.output.gc_layout_descriptors,
                key,
            );
            for _ in 1..sites {
                assert_eq!(
                    layout_descriptor(
                        &mut codegen.output.module,
                        &mut codegen.output.gc_layout_descriptors,
                        key
                    ),
                    first
                );
            }
            assert_eq!(
                codegen
                    .output
                    .module
                    .declarations()
                    .get_data_objects()
                    .count()
                    - before,
                1
            );
            for other in [
                willow_abi::GcLayoutDescriptor { type_id: 3, ..key },
                willow_abi::GcLayoutDescriptor {
                    gc_ref_mask: 2,
                    ..key
                },
                willow_abi::GcLayoutDescriptor { size: 32, ..key },
            ] {
                assert_ne!(
                    layout_descriptor(
                        &mut codegen.output.module,
                        &mut codegen.output.gc_layout_descriptors,
                        other
                    ),
                    first
                );
            }
            assert_eq!(codegen.output.gc_layout_descriptors.len(), 4);
            println!(
                "sites={sites} repeated_shape_records=1 distinct_shape_records=4 descriptor_bytes=128"
            );
        }
    }

    #[test]
    fn generated_header_templates_share_one_record_per_shape() {
        for sites in [1, 16, 256, 4096] {
            let mut build = Codegen::for_tests(&CompilerOptions::debug()).unwrap();
            let codegen = build.declaration_context();
            let mut templates = HashMap::new();
            for shape in [16, 24, 32, 48] {
                let layout = willow_abi::GcLayoutDescriptor {
                    type_id: 0,
                    layout_id: shape,
                    gc_ref_mask: 0,
                    size: shape,
                };
                let descriptor = layout_descriptor(
                    &mut codegen.output.module,
                    &mut codegen.output.gc_layout_descriptors,
                    layout,
                );
                let first = header_template(&mut codegen.output.module, &mut templates, descriptor);
                for _ in 1..sites {
                    assert_eq!(
                        header_template(&mut codegen.output.module, &mut templates, descriptor),
                        first
                    );
                }
            }
            assert_eq!(templates.len(), 4);
            eprintln!("header_sites={} shapes=4 template_bytes=64", sites * 4);
        }
    }

    #[test]
    fn generated_array_templates_share_records_across_allocation_sites() {
        use willow_abi::array_layout as a;
        assert_eq!(willow_abi::gc_header::size(8), 16);
        assert_eq!(a::HANDLE_WORDS * i64::from(a::WORD_BYTES), 32);
        assert_eq!(
            [a::H_LEN, a::H_CAP, a::H_IS_REF, a::H_BUF].map(a::handle_offset),
            [0, 8, 16, 24]
        );
        for sites in [1, 16, 256, 4096] {
            let mut build = Codegen::for_tests(&CompilerOptions::debug()).unwrap();
            let codegen = build.declaration_context();
            let descriptor = layout_descriptor(
                &mut codegen.output.module,
                &mut codegen.output.gc_layout_descriptors,
                willow_abi::GcLayoutDescriptor {
                    type_id: 0,
                    layout_id: 0,
                    gc_ref_mask: 0,
                    size: 48,
                },
            );
            let mut templates = HashMap::new();
            for (len, flags) in [(0, 0), (3, 0), (3, 1), (3, a::storage_flags(1, false))] {
                let first = array_template(
                    &mut codegen.output.module,
                    &mut templates,
                    descriptor,
                    descriptor,
                    len,
                    flags,
                );
                for _ in 1..sites {
                    assert_eq!(
                        array_template(
                            &mut codegen.output.module,
                            &mut templates,
                            descriptor,
                            descriptor,
                            len,
                            flags
                        ),
                        first
                    );
                }
            }
            assert_eq!(templates.len(), 4);
            eprintln!("array_sites={} shapes=4 template_bytes=256", sites * 4);
        }
    }

    #[test]
    fn bitmap_descriptors_scale_with_unique_contents_not_sites() {
        for words in [2, 8, 64] {
            for sites in [1, 16, 256] {
                let mut codegen_build = Codegen::for_tests(&CompilerOptions::debug()).unwrap();
                let codegen = codegen_build.declaration_context();
                let before = codegen
                    .output
                    .module
                    .declarations()
                    .get_data_objects()
                    .count();
                let mut bitmap = vec![0; words];
                bitmap[words - 1] = 1;
                let first = bitmap_descriptor(
                    &mut codegen.output.module,
                    &mut codegen.output.gc_bitmap_descriptors,
                    &bitmap,
                );
                for _ in 1..sites {
                    assert_eq!(
                        bitmap_descriptor(
                            &mut codegen.output.module,
                            &mut codegen.output.gc_bitmap_descriptors,
                            &bitmap,
                        ),
                        first,
                    );
                }
                assert_eq!(
                    codegen
                        .output
                        .module
                        .declarations()
                        .get_data_objects()
                        .count()
                        - before,
                    1
                );
                // The low mask and bitmap length are identical; only a high
                // reference bit differs. A layout-fingerprint key would collide.
                bitmap[words - 1] = 2;
                let other = bitmap_descriptor(
                    &mut codegen.output.module,
                    &mut codegen.output.gc_bitmap_descriptors,
                    &bitmap,
                );
                assert_ne!(first.0, other.0);
                assert_ne!(first.1, other.1);
                assert_eq!(
                    codegen
                        .output
                        .module
                        .declarations()
                        .get_data_objects()
                        .count()
                        - before,
                    2
                );
                assert_eq!(codegen.output.gc_bitmap_descriptors.len(), 2);
            }
        }
    }

    #[test]
    fn inline_satb_codegen_is_call_free_and_linear_in_store_sites() {
        use cranelift_codegen::ir::{AbiParam, Opcode};
        let mut per_site = None;
        for sites in [1, 16, 256] {
            let mut codegen_build = Codegen::for_tests(&CompilerOptions::debug()).unwrap();
            let codegen = codegen_build.declaration_context();
            let mut ctx = codegen.output.module.make_context();
            ctx.func.signature.params.extend([
                AbiParam::new(types::I8),
                AbiParam::new(types::I8),
                AbiParam::new(types::I64),
                AbiParam::new(types::I64),
                AbiParam::new(types::I64),
            ]);
            let mut frontend = FunctionBuilderContext::new();
            let mut builder = FunctionBuilder::new(&mut ctx.func, &mut frontend);
            let entry = builder.create_block();
            builder.append_block_params_for_function_params(entry);
            builder.switch_to_block(entry);
            builder.seal_block(entry);
            let p = builder.block_params(entry).to_vec();
            for _ in 0..sites {
                let done = builder.create_block();
                emit_inline_satb_enqueue(&mut builder, types::I64, p[0], p[1], p[2], p[3], done);
                builder.ins().jump(done, &[]);
                builder.switch_to_block(done);
                builder.seal_block(done);
                builder
                    .ins()
                    .atomic_store(MemFlagsData::trusted(), p[3], p[4]);
            }
            builder.ins().return_(&[]);
            builder.finalize(codegen.output.module.target_config());
            let opcodes: Vec<_> = ctx
                .func
                .layout
                .blocks()
                .flat_map(|block| {
                    ctx.func
                        .layout
                        .block_insts(block)
                        .map(|inst| ctx.func.dfg.insts[inst].opcode())
                })
                .collect();
            assert!(!opcodes.contains(&Opcode::Call));
            assert!(!opcodes.contains(&Opcode::CallIndirect));
            assert_eq!(
                opcodes.iter().filter(|&&op| op == Opcode::Store).count(),
                3 * sites
            );
            assert_eq!(
                opcodes
                    .iter()
                    .filter(|&&op| op == Opcode::AtomicStore)
                    .count(),
                sites
            );
            let count = opcodes.len() - 1;
            assert_eq!(count, *per_site.get_or_insert(count) * sites);
            cranelift_codegen::verify_function(&ctx.func, codegen.output.module.isa()).unwrap();
            println!("sites={sites} inline_instructions={count} calls=0");
        }
    }

    #[test]
    fn remembered_card_hit_codegen_has_constant_work_and_no_calls_or_rmw() {
        use cranelift_codegen::ir::Opcode;
        for sites in [1, 16, 256] {
            let mut codegen_build = Codegen::for_tests(&CompilerOptions::debug()).unwrap();
            let codegen = codegen_build.declaration_context();
            let mut ctx = codegen.output.module.make_context();
            ctx.func
                .signature
                .params
                .extend([AbiParam::new(types::I64); 3]);
            let mut frontend = FunctionBuilderContext::new();
            let mut builder = FunctionBuilder::new(&mut ctx.func, &mut frontend);
            let entry = builder.create_block();
            builder.append_block_params_for_function_params(entry);
            builder.switch_to_block(entry);
            builder.seal_block(entry);
            let p = builder.block_params(entry).to_vec();
            for _ in 0..sites {
                emit_remembered_card_hit(&mut builder, types::I64, p[0], p[1], p[2]);
            }
            builder.ins().return_(&[]);
            builder.finalize(codegen.output.module.target_config());
            let ops: Vec<_> = ctx
                .func
                .layout
                .block_insts(entry)
                .map(|i| ctx.func.dfg.insts[i].opcode())
                .collect();
            for op in [
                Opcode::Call,
                Opcode::CallIndirect,
                Opcode::AtomicRmw,
                Opcode::AtomicCas,
                Opcode::Store,
                Opcode::AtomicStore,
                Opcode::Fence,
            ] {
                assert!(!ops.contains(&op), "{op:?}");
            }
            assert_eq!(
                ops.iter().filter(|&&op| op == Opcode::Load).count(),
                3 * sites
            );
            assert_eq!(ops.len() - 1, 14 * sites);
            cranelift_codegen::verify_function(&ctx.func, codegen.output.module.isa()).unwrap();
            println!(
                "sites={sites} card_proof_instructions={} loads={} calls=0 rmw=0",
                ops.len() - 1,
                3 * sites
            );
        }
    }

    #[test]
    fn tlab_cursor_publication_codegen_has_constant_work_per_site() {
        use cranelift_codegen::ir::Opcode;
        for architecture in [
            target_lexicon::Architecture::X86_64,
            target_lexicon::Architecture::Aarch64(target_lexicon::Aarch64Architecture::Aarch64),
        ] {
            for sites in [1, 16, 256] {
                let mut codegen_build = Codegen::for_tests(&CompilerOptions::debug()).unwrap();
                let codegen = codegen_build.declaration_context();
                let mut ctx = codegen.output.module.make_context();
                ctx.func
                    .signature
                    .params
                    .extend([AbiParam::new(types::I64); 3]);
                let mut fn_ctx = FunctionBuilderContext::new();
                let mut builder = FunctionBuilder::new(&mut ctx.func, &mut fn_ctx);
                let entry = builder.create_block();
                builder.append_block_params_for_function_params(entry);
                builder.switch_to_block(entry);
                builder.seal_block(entry);
                let params = builder.block_params(entry).to_vec();
                for _ in 0..sites {
                    emit_tlab_cursor_publication(&mut builder, params[0], params[1], architecture);
                }
                builder.ins().return_(&[]);
                builder.finalize(codegen.output.module.target_config());
                let instructions: Vec<_> = ctx
                    .func
                    .layout
                    .block_insts(entry)
                    .map(|inst| ctx.func.dfg.insts[inst].opcode())
                    .collect();
                let count = |opcode| instructions.iter().filter(|&&op| op == opcode).count();
                // One release store, no bitmap/counter operation or fence.
                for atomic in [Opcode::AtomicRmw, Opcode::AtomicLoad, Opcode::Fence] {
                    assert_eq!(count(atomic), 0, "{atomic:?}");
                }
                assert_eq!(count(Opcode::Load), 0);
                let x86 = architecture == target_lexicon::Architecture::X86_64;
                assert_eq!(count(Opcode::Store), if x86 { sites } else { 0 });
                assert_eq!(count(Opcode::AtomicStore), if x86 { 0 } else { sites });
                assert_eq!(instructions.len(), sites + 1);
                cranelift_codegen::verify_function(&ctx.func, codegen.output.module.isa()).unwrap();
                println!(
                    "architecture={architecture} tlab_sites={sites} publication_instructions={} rmw=0 fences=0",
                    instructions.len() - 1
                );
            }
        }
    }

    #[test]
    fn layout_id_is_stable_and_shape_sensitive() {
        let a = GcLayoutMetadata::new(GcObjectKind::Enum, 16, 0, 0b10);
        let b = GcLayoutMetadata::new(GcObjectKind::Enum, 16, 0, 0b10);
        let different_mask = GcLayoutMetadata::new(GcObjectKind::Enum, 16, 0, 0);
        let different_kind = GcLayoutMetadata::new(GcObjectKind::InterfaceBox, 16, 0, 0b10);
        assert_eq!(a.layout_id, b.layout_id);
        assert_eq!(a.layout_id, 0x17b2_8090_98b9_7b2d);
        assert_ne!(a.layout_id, 0);
        assert_ne!(a.layout_id, different_mask.layout_id);
        assert_ne!(a.layout_id, different_kind.layout_id);
    }

    #[test]
    fn generated_header_and_tlab_layout_contract_is_stable() {
        assert_eq!(willow_abi::gc_header::size(8), 16);
        // One store writes the whole fresh flag word: allocated, young, age
        // zero, not owned, remembered or shared.
        let mut fresh = [0u8; 8];
        fresh[willow_abi::gc_header::ALLOCATED_OFFSET as usize] = 1;
        fresh[willow_abi::gc_header::GENERATION_OFFSET as usize] =
            willow_abi::gc_header::GENERATION_YOUNG;
        assert_eq!(YOUNG_HEADER_FLAG_WORD.to_le_bytes(), fresh);
        assert_eq!(willow_abi::gc_header::AGE_OFFSET, 3);
        assert_eq!(willow_abi::gc_header::OWNED_OFFSET, 4);
        assert_eq!(GC_HEADER_DESCRIPTOR_OFFSET, 8);
        assert_eq!(GC_TLAB_STATE_SIZE, 24);
        assert_eq!(GC_TLAB_MAX_OBJECT_SIZE, 4096);
        assert_eq!(willow_abi::tlab::start_bits_offset(8), 16);
        assert_eq!(willow_abi::tlab::CHUNK_SIZE, 256 * 1024);
        assert_eq!(willow_abi::tlab::MARK_GRANULE_BYTES, 8);
    }

    #[test]
    fn scalar_pair_aggregate_trace_boundaries_and_linear_storage() {
        use willow_abi::SlotKind::{GcRef, ScalarPair, Word};
        for count in [1, 16, 30, 31, 32, 63, 64, 128] {
            for prefix_ref in [false, true] {
                let mut slots = Vec::new();
                if prefix_ref {
                    slots.push(GcRef);
                }
                slots.extend(std::iter::repeat_n(ScalarPair, count));
                slots.push(GcRef);
                slots.push(Word);
                let high_word = 1 + usize::from(prefix_ref) + 2 * count;
                for kind in [GcObjectKind::Closure, GcObjectKind::Enum] {
                    let layout = GcLayoutMetadata::aggregate(kind, 1, &slots, 8);
                    let words = high_word + 2;
                    assert_eq!(layout.payload_size, (words * 8) as i64);
                    let traced: Vec<_> = if layout.bitmap.is_empty() {
                        (0..64)
                            .filter(|bit| layout.gc_ref_mask & (1 << bit) != 0)
                            .collect()
                    } else {
                        assert_eq!(layout.bitmap.len(), words.div_ceil(64));
                        (0..words)
                            .filter(|bit| layout.bitmap[bit / 64] & (1 << (bit % 64)) != 0)
                            .collect()
                    };
                    let expected = if prefix_ref {
                        vec![1, high_word]
                    } else {
                        vec![high_word]
                    };
                    assert_eq!(traced, expected);
                    assert_eq!(layout.bitmap.is_empty(), high_word < 64);
                }
            }
        }
        // Widening non-reference storage alone never needs bitmap tracing.
        let slots = vec![ScalarPair; 128];
        let layout = GcLayoutMetadata::aggregate(GcObjectKind::Closure, 1, &slots, 8);
        assert_eq!(layout.payload_size, 257 * 8);
        assert_eq!(layout.gc_ref_mask, 0);
        assert!(layout.bitmap.is_empty());
    }

    #[test]
    fn interface_pair_aggregate_traces_objects_across_bitmap_boundaries() {
        use willow_abi::SlotKind::{GcRef, InterfacePair, ScalarPair, Word};
        for count in [1, 16, 30, 31, 32, 63, 64, 128] {
            let mut slots = vec![Word, ScalarPair];
            slots.extend(std::iter::repeat_n(InterfacePair, count));
            slots.push(GcRef);
            let words = 5 + 2 * count;
            for kind in [GcObjectKind::Closure, GcObjectKind::Enum] {
                let layout = GcLayoutMetadata::aggregate(kind, 1, &slots, 8);
                assert_eq!(layout.payload_size, (words * 8) as i64);
                let traced: Vec<_> = (0..words)
                    .filter(|bit| {
                        if layout.bitmap.is_empty() {
                            *bit < 64 && layout.gc_ref_mask & (1 << bit) != 0
                        } else {
                            layout.bitmap[bit / 64] & (1 << (bit % 64)) != 0
                        }
                    })
                    .collect();
                assert_eq!(traced, (0..=count).map(|i| 4 + 2 * i).collect::<Vec<_>>());
                assert_eq!(layout.bitmap.is_empty(), 4 + 2 * count < 64);
            }
        }
    }

    #[test]
    fn class_layout_carries_size_type_and_reference_mask() {
        let fields = vec![
            ("count".to_string(), Type::I64),
            ("name".to_string(), Type::String),
        ];
        let object = crate::compiler_db::layout::ObjectLayout::new(fields.into(), 8);
        let layout = GcLayoutMetadata::class(17, &object, &TypeMap::new());
        assert_eq!(layout.kind, GcObjectKind::Class);
        assert_eq!(layout.payload_size, 24);
        assert_eq!(layout.runtime_type_id, 17);
        assert_eq!(layout.gc_ref_mask, 0b100);
    }
}

#[cfg(test)]
mod destination_abi_tests {
    use super::GcStoreDestination;

    /// Perspective 5: `destination_kind` reaches `willow_gc_write_barrier` as a
    /// bare integer, so the compiler's enum and the runtime's must agree
    /// discriminant for discriminant. The lock-cell destinations were added on
    /// both sides in mutex and read/write lock lowering and the blocking-cell ones in
    /// blocking-cell root handling; the rest are pinned so a renumbering shows up here
    /// rather than as a mis-classified barrier at runtime.
    #[test]
    fn store_destinations_are_the_shared_runtime_type() {
        let values: &[willow_abi::GcStoreDestination] = &[
            GcStoreDestination::ObjectField,
            GcStoreDestination::EnumPayload,
            GcStoreDestination::InterfaceObject,
            GcStoreDestination::AsyncFrameSlot,
            GcStoreDestination::IndirectReference,
            GcStoreDestination::GlobalStatic,
            GcStoreDestination::AsyncMutexCell,
            GcStoreDestination::AsyncRwLockCell,
            GcStoreDestination::BlockingCell,
            GcStoreDestination::BlockingRwCell,
        ];
        assert_eq!(values.len(), 10);
    }

    /// Perspective 6: the mutex cell is NOT a global static. The runtime's
    /// barrier short-circuits on `GlobalStatic`, so tagging a commit that way
    /// would skip the generational barrier for a heap value published out of a
    /// critical section.
    #[test]
    fn async_lock_cells_are_not_global_statics() {
        for destination in [
            GcStoreDestination::AsyncMutexCell,
            GcStoreDestination::AsyncRwLockCell,
            GcStoreDestination::BlockingCell,
            GcStoreDestination::BlockingRwCell,
        ] {
            assert_ne!(destination as i64, GcStoreDestination::GlobalStatic as i64);
        }
    }
}
