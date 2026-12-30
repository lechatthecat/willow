//! Source memory homes and lexical scopes use Cranelift's final PC ranges.
//! Debug builds keep one native address-table anchor; no runtime ABI hook or
//! debugger polling loop is involved.
use std::collections::HashMap;

use cranelift_codegen::cursor::{Cursor, FuncCursor};
use cranelift_codegen::ir::{
    InstBuilder, SourceLoc, StackSlot, StackSlotData, StackSlotKind, UserFuncName, Value,
    ValueLabel, types,
};
use cranelift_codegen::isa::TargetIsa;
use cranelift_codegen::isa::unwind::{UnwindInfo, UnwindInfoKind};
use cranelift_module::FuncId;
use cranelift_object::ObjectProduct;
use cranelift_object::object;
use gimli::write::{self, Address, AttributeValue as A, Expression, LineString};
use gimli::{Encoding, Format, LittleEndian};

use crate::diagnostics::Span;
use crate::ir::lowered::{LirFunction, LirLocal};
use crate::semantic::type_checker::types::type_name;

mod macho;

pub(super) fn emit_object(product: ObjectProduct) -> anyhow::Result<Vec<u8>> {
    let macho = product.object.format() == object::BinaryFormat::MachO;
    let mut bytes = product.emit()?;
    if macho {
        macho::resolve_code_addresses(&mut bytes)?;
    }
    Ok(bytes)
}

#[derive(Default)]
pub(super) struct DebugInfo {
    functions: Vec<Option<Function>>,
    frames: write::FrameTable,
}

#[derive(Default)]
struct Function {
    file: String,
    name: String,
    positions: Vec<Span>,
    position_ids: HashMap<(usize, usize), u32>,
    labels: crate::ir::typed_ast::LocalMap<ValueLabel>,
    variables: Vec<Variable>,
    rows: Vec<(u32, u32)>,
    source_ranges: Vec<(u32, u32, Span)>,
    size: u64,
    return_type: Option<(String, u64)>,
    storage_slot: Option<StackSlot>,
    frame_ranges: Vec<(u32, u32, Expression)>,
}

pub(super) enum StorageAddress {
    Stack(StackSlot),
    Frame { base: Value, offset: i32 },
}

struct Variable {
    name: String,
    scope: Option<Span>,
    storage: Option<(i64, bool)>,
    home_slot: Option<StackSlot>,
    address: Option<StorageAddress>,
    ty: String,
    parameter: bool,
    line: usize,
    size: u64,
}

fn id(name: &UserFuncName) -> u32 {
    match name {
        UserFuncName::User(name) => name.index,
        _ => unreachable!("Willow codegen uses numbered function names"),
    }
}

impl DebugInfo {
    pub(super) fn prepare(
        &mut self,
        name: &UserFuncName,
        file: &str,
        lir: &LirFunction,
        is_async: bool,
    ) {
        let index = id(name) as usize;
        if self.functions.len() <= index {
            self.functions.resize_with(index + 1, || None);
        }
        let function = self.functions[index].get_or_insert_with(|| Function {
            file: file.into(),
            name: lir.name.to_string(),
            // Async bodies are native poll functions, not the source-level
            // constructor's callable signature.
            return_type: (!is_async
                && !matches!(
                    lir.return_type,
                    crate::semantic::ids::SemanticType::Void
                        | crate::semantic::ids::SemanticType::Never
                ))
            .then(|| {
                (
                    type_name(&lir.return_type),
                    super::type_helpers::clif_type(
                        cranelift_codegen::ir::types::I64,
                        &lir.return_type,
                    )
                    .bytes() as u64,
                )
            }),
            ..Default::default()
        });
        for local in lir.locals.iter().filter(|local| local.is_debug_binding()) {
            let Some(binding) = local.source_binding else {
                continue;
            };
            if function.labels.contains_key(&binding) {
                continue;
            }
            let label = ValueLabel::from_u32(function.variables.len() as u32);
            function.variables.push(Variable {
                name: local.name.clone(),
                scope: local.source_scope,
                storage: None,
                home_slot: None,
                address: None,
                ty: type_name(&local.ty),
                parameter: local.parameter,
                line: local.source_span.map_or(0, |span| span.line),
                size: super::type_helpers::clif_type(cranelift_codegen::ir::types::I64, &local.ty)
                    .bytes() as u64,
            });
            function.labels.insert(binding, label);
        }
    }

    pub(super) fn storage_slot(&mut self, func: &mut cranelift_codegen::ir::Function) -> StackSlot {
        let function = self.functions[id(&func.name) as usize]
            .as_mut()
            .expect("prepared native debug metadata");
        let size = u32::try_from((function.variables.len() + 1) * 8).expect("debug storage size");
        let slot = *function.storage_slot.get_or_insert_with(|| {
            func.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, size, 3))
        });
        func.sized_stack_slots[slot].size = size;
        slot
    }

    pub(super) fn scalar_home_slot(
        &mut self,
        func: &mut cranelift_codegen::ir::Function,
        local: &LirLocal,
        ty: cranelift_codegen::ir::Type,
    ) -> StackSlot {
        let index = self
            .label(&func.name, local)
            .expect("prepared native debug metadata")
            .as_u32() as usize;
        let variable = &mut self.functions[id(&func.name) as usize]
            .as_mut()
            .expect("prepared native debug metadata")
            .variables[index];
        // A replayed cleanup uses the same source declaration and cannot have
        // overlapping activations inside one native frame. Share its home.
        *variable.home_slot.get_or_insert_with(|| {
            func.create_sized_stack_slot(StackSlotData::new(
                StackSlotKind::ExplicitSlot,
                ty.bytes(),
                3,
            ))
        })
    }

    pub(super) fn bind_storage(
        &mut self,
        name: &UserFuncName,
        local: &LirLocal,
        reference_cell: bool,
        size: u64,
    ) -> i32 {
        let index = self
            .label(name, local)
            .expect("prepared native debug metadata")
            .as_u32() as usize;
        let offset = i32::try_from((index + 1) * 8).expect("debug storage offset");
        let variable = &mut self.functions[id(name) as usize]
            .as_mut()
            .expect("prepared native debug metadata")
            .variables[index];
        variable.storage = Some((offset.into(), reference_cell));
        variable.size = size;
        offset
    }

    pub(super) fn bind_address(
        &mut self,
        name: &UserFuncName,
        local: &LirLocal,
        address: StorageAddress,
    ) {
        let label = self.label(name, local).expect("prepared declaration");
        self.functions[id(name) as usize]
            .as_mut()
            .expect("prepared function")
            .variables[label.as_u32() as usize]
            .address = Some(address);
    }

    // One native address table serves all locals. Explicit stack accesses
    // keep its storage live without carrying an SSA address across every
    // block. Inject after lowering, including async dispatch/preemption CFG.
    pub(super) fn instrument(&self, func: &mut cranelift_codegen::ir::Function) {
        let Some(slot) = self
            .functions
            .get(id(&func.name) as usize)
            .and_then(Option::as_ref)
            .and_then(|f| f.storage_slot)
        else {
            return;
        };
        let entry = func
            .layout
            .entry_block()
            .expect("prepared native debug metadata");
        let first = func
            .layout
            .first_inst(entry)
            .expect("prepared native debug metadata");
        let mut cursor = FuncCursor::new(func);
        cursor.goto_inst(first);
        // Resume dispatch bypasses logical LIR entry. Rebuild these addresses
        // on every native entry; frame bases are native entry parameters.
        let function = self.functions[id(&cursor.func.name) as usize]
            .as_ref()
            .expect("debug function");
        for (index, variable) in function.variables.iter().enumerate() {
            let address = match variable.address {
                Some(StorageAddress::Stack(home)) => cursor.ins().stack_addr(types::I64, home, 0),
                Some(StorageAddress::Frame { base, offset }) => {
                    cursor.ins().iadd_imm_s(base, offset as i64)
                }
                None => continue,
            };
            cursor
                .ins()
                .stack_store(types::I64, address, slot, ((index + 1) * 8) as i32);
        }

        let exits: Vec<_> = cursor
            .func
            .layout
            .blocks()
            .filter_map(|b| cursor.func.layout.last_inst(b))
            .collect();
        for exit in exits {
            cursor.goto_inst(exit);
            cursor.use_srcloc(exit);
            let zero = cursor.ins().iconst(types::I64, 0);
            cursor.ins().stack_store(types::I64, zero, slot, 0);
            if cursor.func.dfg.insts[exit].opcode() == cranelift_codegen::ir::Opcode::Return {
                // Cranelift emits the entire epilogue under this location.
                // Keep the source return on the preceding store, where the
                // frame is still live, and exclude native frame teardown.
                cursor.func.set_srcloc(exit, SourceLoc::default());
            }
        }
    }

    pub(super) fn position(&mut self, name: &UserFuncName, span: Span) -> SourceLoc {
        let Some(function) = self
            .functions
            .get_mut(id(name) as usize)
            .and_then(Option::as_mut)
        else {
            return SourceLoc::default();
        };
        let position = (span.line, span.col);
        let next = function.positions.len() as u32;
        let index = *function.position_ids.entry(position).or_insert_with(|| {
            function.positions.push(span);
            next
        });
        SourceLoc::new(index)
    }

    pub(super) fn label(&self, name: &UserFuncName, local: &LirLocal) -> Option<ValueLabel> {
        self.functions
            .get(id(name) as usize)?
            .as_ref()?
            .labels
            .get(&local.source_binding?)
            .copied()
    }

    pub(super) fn collect(
        &mut self,
        id: FuncId,
        context: &cranelift_codegen::Context,
        isa: &dyn TargetIsa,
    ) -> anyhow::Result<()> {
        let compiled = context.compiled_code().expect("defined function has code");
        if let Some(cie) = isa.create_systemv_cie()
            && let Ok(Some(UnwindInfo::SystemV(info))) =
                isa.emit_unwind_info(compiled, UnwindInfoKind::SystemV)
        {
            let cie = self.frames.add_cie(cie);
            self.frames
                .add_fde(cie, info.to_fde(address(id.as_u32(), 0)));
        }
        let Some(function) = self
            .functions
            .get_mut(id.as_u32() as usize)
            .and_then(Option::as_mut)
        else {
            return Ok(());
        };
        function.size = compiled.code_buffer().len() as u64;
        for row in compiled.buffer.get_srclocs_sorted() {
            if !row.loc.is_default() && (row.loc.bits() as usize) < function.positions.len() {
                function.rows.push((row.start, row.loc.bits()));
                function.source_ranges.push((
                    row.start,
                    row.end,
                    function.positions[row.loc.bits() as usize],
                ));
            }
        }
        if let Some(slot) = function.storage_slot {
            let frame = compiled
                .buffer
                .frame_layout()
                .ok_or_else(|| anyhow::anyhow!("debug storage requires compiled frame metadata"))?;
            let register = match isa.triple().architecture {
                target_lexicon::Architecture::X86_64 => gimli::Register(6),
                target_lexicon::Architecture::Aarch64(_) => gimli::Register(29),
                target => anyhow::bail!("unsupported debug storage frame target: {target}"),
            };
            anyhow::ensure!(
                context.func.sized_stack_slots.is_valid(slot),
                "debug storage stack slot is missing from the compiled function"
            );
            // A cached function omits trailing slots at offset zero. Indexing
            // the map restores that default; `get` reports them as absent.
            let storage = &frame.stackslots[slot];
            let offset = i64::from(storage.offset) - i64::from(frame.frame_to_fp_offset);
            let mut expression = Expression::new();
            expression.op_breg(register, offset);
            // Explicit stack storage forces a linkage frame on both supported
            // architectures. Native prologues and instrumented returns have
            // default source locations, so these ranges only name live frames.
            for &(start, end, _) in &function.source_ranges {
                if let Some(last) = function.frame_ranges.last_mut()
                    && last.1 == start
                {
                    last.1 = end;
                } else {
                    function.frame_ranges.push((start, end, expression.clone()));
                }
            }
        }
        Ok(())
    }

    pub(super) fn write(self, product: &mut ObjectProduct) -> anyhow::Result<()> {
        let mut dwarf = write::Dwarf::default();
        let encoding = Encoding {
            format: Format::Dwarf32,
            version: 4,
            address_size: 8,
        };
        let cwd = std::env::current_dir()?
            .to_string_lossy()
            .as_bytes()
            .to_vec();
        // One unit per source file. Group once rather than scanning functions per file.
        let mut files: HashMap<String, Vec<(u32, Function)>> = HashMap::new();
        for (id, function) in self
            .functions
            .into_iter()
            .enumerate()
            .filter_map(|(id, function)| function.filter(|f| f.size > 0).map(|f| (id as u32, f)))
        {
            files
                .entry(function.file.clone())
                .or_default()
                .push((id, function));
        }
        let mut files: Vec<_> = files.into_iter().collect();
        files.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        for (file, functions) in files {
            let mut line_program = write::LineProgram::new(
                encoding,
                gimli::LineEncoding::default(),
                LineString::String(cwd.clone()),
                None,
                LineString::String(file.as_bytes().to_vec()),
                None,
            );
            let file_id = line_program.add_file(
                LineString::String(file.as_bytes().to_vec()),
                line_program.default_directory(),
                None,
            );
            let mut unit = write::Unit::new(encoding, line_program);
            let root = unit.root();
            if let Some((first, _)) = functions.first() {
                unit.get_mut(root)
                    .set(gimli::DW_AT_low_pc, A::Address(address(*first, 0)));
            }
            unit.get_mut(root)
                .set(gimli::DW_AT_name, A::String(file.into_bytes()));
            unit.get_mut(root)
                .set(gimli::DW_AT_comp_dir, A::String(cwd.clone()));
            unit.get_mut(root)
                .set(gimli::DW_AT_producer, A::String(b"Willow".to_vec()));
            // C expression syntax makes scalar print commands usable in both debuggers.
            unit.get_mut(root)
                .set(gimli::DW_AT_language, A::Language(gimli::DW_LANG_C));
            let mut types = HashMap::new();
            for (id, function) in functions {
                let entry = unit.add(root, gimli::DW_TAG_subprogram);
                // Keep source spellings in the debugger. Native adapter symbols
                // remain in the object symbol table, but are not source names.
                if let Some((name, size)) = function.return_type {
                    let ty = dwarf_type(&mut unit, &mut types, &name, size);
                    unit.get_mut(entry).set(gimli::DW_AT_type, A::UnitRef(ty));
                }
                unit.get_mut(entry)
                    .set(gimli::DW_AT_name, A::String(function.name.into_bytes()));
                unit.get_mut(entry)
                    .set(gimli::DW_AT_low_pc, A::Address(address(id, 0)));
                unit.get_mut(entry)
                    .set(gimli::DW_AT_high_pc, A::Udata(function.size));
                unit.get_mut(entry)
                    .set(gimli::DW_AT_decl_file, A::FileIndex(Some(file_id)));
                let mut frame_base = Expression::new();
                frame_base.op(gimli::DW_OP_call_frame_cfa);
                let has_storage_frame = !function.frame_ranges.is_empty();
                if !has_storage_frame {
                    unit.get_mut(entry)
                        .set(gimli::DW_AT_frame_base, A::Exprloc(frame_base));
                } else {
                    // An explicit zero base makes the relocated DWARF4
                    // pairs absolute, independent of the CU entry address.
                    let mut ranges = vec![write::Location::BaseAddress {
                        address: Address::Constant(0),
                    }];
                    ranges.extend(function.frame_ranges.into_iter().map(|(begin, end, data)| {
                        write::Location::StartEnd {
                            begin: address(id, begin.into()),
                            end: address(id, end.into()),
                            data,
                        }
                    }));
                    let location = unit.locations.add(write::LocationList(ranges));
                    unit.get_mut(entry)
                        .set(gimli::DW_AT_frame_base, A::LocationListRef(location));
                }
                if let Some(&(_, position)) = function.rows.first() {
                    unit.get_mut(entry).set(
                        gimli::DW_AT_decl_line,
                        A::Udata(function.positions[position as usize].line as u64),
                    );
                }
                unit.line_program.begin_sequence(Some(address(id, 0)));
                // A row at the native entry lets debuggers find this CU before
                // scanning to prologue_end. Without it GDB falls back to an
                // instruction-level prologue guess and stops before homes exist.
                if let Some(&(offset, position)) = function.rows.first()
                    && offset > 0
                {
                    let row = unit.line_program.row();
                    row.file = file_id;
                    row.line = function.positions[position as usize].line as u64;
                    row.is_statement = false;
                    unit.line_program.generate_row();
                }
                for (index, (offset, position)) in function.rows.into_iter().enumerate() {
                    let span = function.positions[position as usize];
                    let (line, column) = (span.line, span.col);
                    let row = unit.line_program.row();
                    row.address_offset = offset as u64;
                    row.file = file_id;
                    row.line = line as u64;
                    row.column = column as u64;
                    row.is_statement = true;
                    row.prologue_end = index == 0;
                    unit.line_program.generate_row();
                }
                unit.line_program.end_sequence(function.size);
                let scopes = lexical_scopes(&function.variables, &function.source_ranges);
                let mut scope_entries = HashMap::new();
                for scope in scopes {
                    if let Some(host) = scope.host {
                        let host = scope_entries[&host];
                        scope_entries.insert(scope.span, host);
                        continue;
                    }
                    let parent = scope
                        .parent
                        .and_then(|span| scope_entries.get(&span).copied())
                        .unwrap_or(entry);
                    let child = unit.add(parent, gimli::DW_TAG_lexical_block);
                    let mut ranges = vec![write::Range::BaseAddress {
                        address: Address::Constant(0),
                    }];
                    ranges.extend(scope.ranges.into_iter().map(|(begin, end)| {
                        write::Range::StartEnd {
                            begin: address(id, begin.into()),
                            end: address(id, end.into()),
                        }
                    }));
                    let ranges = unit.ranges.add(write::RangeList(ranges));
                    unit.get_mut(child)
                        .set(gimli::DW_AT_ranges, A::RangeListRef(ranges));
                    scope_entries.insert(scope.span, child);
                }
                for variable in function.variables {
                    let ty = dwarf_type(&mut unit, &mut types, &variable.ty, variable.size);
                    let tag = if variable.parameter {
                        gimli::DW_TAG_formal_parameter
                    } else {
                        gimli::DW_TAG_variable
                    };
                    let parent = variable
                        .scope
                        .and_then(|span| scope_entries.get(&span).copied())
                        .unwrap_or(entry);
                    let local = unit.add(parent, tag);
                    unit.get_mut(local)
                        .set(gimli::DW_AT_name, A::String(variable.name.into_bytes()));
                    unit.get_mut(local).set(gimli::DW_AT_type, A::UnitRef(ty));
                    unit.get_mut(local)
                        .set(gimli::DW_AT_decl_file, A::FileIndex(Some(file_id)));
                    unit.get_mut(local)
                        .set(gimli::DW_AT_decl_line, A::Udata(variable.line as u64));
                    if let Some((offset, reference_cell)) =
                        variable.storage.filter(|_| has_storage_frame)
                    {
                        let mut expression = Expression::new();
                        expression.op_fbreg(offset);
                        expression.op_deref(); // address of the actual slot or reference cell
                        if reference_cell {
                            // Reference cells contain a GC-updated base and byte offset.
                            expression.op(gimli::DW_OP_dup);
                            expression.op_deref();
                            expression.op(gimli::DW_OP_swap);
                            expression.op_plus_uconst(8);
                            expression.op_deref();
                            expression.op(gimli::DW_OP_plus);
                        }
                        unit.get_mut(local)
                            .set(gimli::DW_AT_location, A::Exprloc(expression));
                    }
                }
            }
            dwarf.units.add(unit);
        }
        let mut sections = write::Sections::new(Section::default());
        dwarf.write(&mut sections)?;
        self.frames.write_debug_frame(&mut sections.debug_frame)?;
        append_sections(product, &sections)
    }
}

struct LexicalScope {
    span: Span,
    parent: Option<Span>,
    /// Set past `MAX_SCOPE_DEPTH`: the scope's variables live in this
    /// ancestor's block instead of a block of their own.
    host: Option<Span>,
    ranges: Vec<(u32, u32)>,
}

/// Each sequential `let` opens a scope running to the end of its block, so
/// nesting grows with the declaration count. DWARF writers and readers recurse
/// once per level; past this depth a variable is shown from its deepest
/// emitted ancestor's start instead of its own declaration.
const MAX_SCOPE_DEPTH: usize = 64;

// Preserve the declaring body's nesting. Native code can reorder branches, so
// scopes have range lists, never a guessed low/high-PC bounding interval.
fn lexical_scopes(variables: &[Variable], rows: &[(u32, u32, Span)]) -> Vec<LexicalScope> {
    use std::collections::{BTreeSet, HashSet};
    let unique: HashSet<_> = variables.iter().filter_map(|v| v.scope).collect();
    let mut spans: Vec<_> = unique.into_iter().collect();
    spans.sort_by_key(|span| (span.start, std::cmp::Reverse(span.end)));
    let mut scopes: Vec<LexicalScope> = Vec::with_capacity(spans.len());
    let mut stack: Vec<usize> = Vec::new();
    let mut parents = Vec::with_capacity(spans.len());
    let mut events = Vec::with_capacity(spans.len() * 2);
    for (index, span) in spans.into_iter().enumerate() {
        while stack
            .last()
            .is_some_and(|&parent| !scopes[parent].span.contains(span))
        {
            stack.pop();
        }
        parents.push(stack.last().copied());
        scopes.push(LexicalScope {
            span,
            parent: stack.last().map(|&parent| scopes[parent].span),
            host: (stack.len() >= MAX_SCOPE_DEPTH).then(|| scopes[stack[MAX_SCOPE_DEPTH - 1]].span),
            ranges: Vec::new(),
        });
        stack.push(index);
        if span.start < span.end {
            events.push((span.start, true, index));
            events.push((span.end, false, index));
        }
    }
    events.sort_unstable();
    let mut active = BTreeSet::new();
    let mut boundaries = Vec::with_capacity(events.len());
    for (offset, enter, index) in events {
        if enter {
            active.insert(index);
        } else {
            active.remove(&index);
        }
        boundaries.push((offset, active.last().copied()));
    }
    for &(start, end, span) in rows {
        let next = boundaries.partition_point(|&(offset, _)| offset <= span.start);
        if next > 0
            && let Some(index) = boundaries[next - 1].1
        {
            scopes[index].ranges.push((start, end));
        }
    }
    for index in (0..scopes.len()).rev() {
        let ranges = &mut scopes[index].ranges;
        ranges.sort_unstable();
        let mut merged: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());
        for &(start, end) in ranges.iter() {
            if let Some(last) = merged.last_mut()
                && start <= last.1
            {
                last.1 = last.1.max(end);
            } else {
                merged.push((start, end));
            }
        }
        *ranges = merged;
        if let Some(parent) = parents[index] {
            let (before, after) = scopes.split_at_mut(index);
            before[parent].ranges.extend_from_slice(&after[0].ranges);
        }
    }
    scopes
}

fn address(id: u32, addend: i64) -> Address {
    Address::Symbol {
        symbol: id as usize,
        addend,
    }
}

fn dwarf_type(
    unit: &mut write::Unit,
    types: &mut HashMap<(String, u64), write::UnitEntryId>,
    name: &str,
    size: u64,
) -> write::UnitEntryId {
    let key = (name.to_string(), size);
    if let Some(&ty) = types.get(&key) {
        return ty;
    }
    let is_string = name == "String";
    let tag = if is_string {
        gimli::DW_TAG_pointer_type
    } else if size > 8 {
        gimli::DW_TAG_structure_type
    } else {
        gimli::DW_TAG_base_type
    };
    let ty = unit.add(unit.root(), tag);
    types.insert(key, ty);
    unit.get_mut(ty)
        .set(gimli::DW_AT_name, A::String(name.as_bytes().to_vec()));
    unit.get_mut(ty).set(gimli::DW_AT_byte_size, A::Udata(size));
    if is_string {
        // Runtime string payload: i64 byte length followed by UTF-8 bytes and NUL.
        let payload = unit.add(unit.root(), gimli::DW_TAG_structure_type);
        unit.get_mut(payload)
            .set(gimli::DW_AT_name, A::String(b"WillowString".to_vec()));
        unit.get_mut(payload)
            .set(gimli::DW_AT_byte_size, A::Udata(8));
        let length = dwarf_type(unit, types, "i64", 8);
        member(unit, payload, "len", length, 0);
        let char_type = dwarf_type(unit, types, "char", 1);
        let bytes = unit.add(unit.root(), gimli::DW_TAG_array_type);
        unit.get_mut(bytes)
            .set(gimli::DW_AT_type, A::UnitRef(char_type));
        unit.add(bytes, gimli::DW_TAG_subrange_type); // flexible trailing array
        member(unit, payload, "bytes", bytes, 8);
        unit.get_mut(ty).set(gimli::DW_AT_type, A::UnitRef(payload));
    } else if size == 16 {
        // Scalar ADT ABI is tag then payload bits. Expose the full storage,
        // including inactive bits, without pretending to know the active arm.
        let word = dwarf_type(unit, types, "u64", 8);
        let tagged = matches!(
            name.split('<')
                .next()
                .and_then(|name| name.rsplit("::").next()),
            Some("Option" | "Result")
        );
        member(unit, ty, if tagged { "tag" } else { "word0" }, word, 0);
        member(unit, ty, if tagged { "payload" } else { "word1" }, word, 8);
    } else if size <= 8 {
        unit.get_mut(ty)
            .set(gimli::DW_AT_encoding, A::Encoding(scalar_type(name).1));
    }
    ty
}

fn member(
    unit: &mut write::Unit,
    parent: write::UnitEntryId,
    name: &str,
    ty: write::UnitEntryId,
    offset: u64,
) {
    let entry = unit.add(parent, gimli::DW_TAG_member);
    unit.get_mut(entry)
        .set(gimli::DW_AT_name, A::String(name.as_bytes().to_vec()));
    unit.get_mut(entry).set(gimli::DW_AT_type, A::UnitRef(ty));
    unit.get_mut(entry)
        .set(gimli::DW_AT_data_member_location, A::Udata(offset));
}

fn scalar_type(name: &str) -> (u64, gimli::DwAte) {
    match name {
        "bool" => (1, gimli::DW_ATE_boolean),
        "char" => (1, gimli::DW_ATE_unsigned_char),
        "u64" => (8, gimli::DW_ATE_unsigned),
        "i64" => (8, gimli::DW_ATE_signed),
        "f64" => (8, gimli::DW_ATE_float),
        // Heap-backed values are represented as opaque addresses, not fabricated layouts.
        _ => (8, gimli::DW_ATE_address),
    }
}

#[derive(Clone)]
struct Section {
    bytes: write::EndianVec<LittleEndian>,
    relocations: Vec<write::Relocation>,
}

impl Default for Section {
    fn default() -> Self {
        Self {
            bytes: write::EndianVec::new(LittleEndian),
            relocations: Vec::new(),
        }
    }
}

impl write::RelocateWriter for Section {
    type Writer = write::EndianVec<LittleEndian>;
    fn writer(&self) -> &Self::Writer {
        &self.bytes
    }
    fn writer_mut(&mut self) -> &mut Self::Writer {
        &mut self.bytes
    }
    fn relocate(&mut self, relocation: write::Relocation) {
        self.relocations.push(relocation);
    }
}

fn append_sections(
    product: &mut ObjectProduct,
    sections: &write::Sections<Section>,
) -> anyhow::Result<()> {
    let mut ids = HashMap::new();
    sections.for_each(|id, section| -> anyhow::Result<()> {
        if !section.bytes.slice().is_empty() {
            let name = if product.object.format() == object::BinaryFormat::MachO {
                id.name().replacen('.', "__", 1)
            } else {
                id.name().into()
            };
            let segment = product
                .object
                .segment_name(object::write::StandardSegment::Debug)
                .to_vec();
            let target =
                product
                    .object
                    .add_section(segment, name.into_bytes(), object::SectionKind::Debug);
            product
                .object
                .section_mut(target)
                .set_data(section.bytes.slice().to_vec(), 1);
            ids.insert(id, target);
        }
        Ok(())
    })?;
    sections.for_each(|id, section| -> anyhow::Result<()> {
        for relocation in &section.relocations {
            let section_relative = matches!(relocation.target, write::RelocationTarget::Section(_))
                && product.object.format() == object::BinaryFormat::Coff;
            let symbol = match relocation.target {
                write::RelocationTarget::Symbol(id) => {
                    product.function_symbol(FuncId::from_u32(id as u32))
                }
                write::RelocationTarget::Section(id) => product.object.section_symbol(ids[&id]),
            };
            product.object.add_relocation(
                ids[&id],
                object::write::Relocation {
                    offset: relocation.offset as u64,
                    symbol,
                    addend: relocation.addend,
                    flags: object::RelocationFlags::Generic {
                        kind: if section_relative {
                            object::RelocationKind::SectionOffset
                        } else {
                            object::RelocationKind::Absolute
                        },
                        encoding: object::RelocationEncoding::Generic,
                        size: relocation.size * 8,
                    },
                },
            )?;
        }
        Ok(())
    })?;
    Ok(())
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    reason = "Test fixtures fail immediately on malformed native metadata"
)]
mod tests {
    use super::*;
    use ::object::{Object as _, ObjectSection as _};

    fn object(
        format: object::BinaryFormat,
        architecture: object::Architecture,
        count: usize,
    ) -> Vec<u8> {
        let mut product = ObjectProduct {
            object: object::write::Object::new(format, architecture, object::Endianness::Little),
            functions: Default::default(),
            data_objects: Default::default(),
        };
        let text = product
            .object
            .section_id(object::write::StandardSection::Text);
        product
            .object
            .section_mut(text)
            .set_data(vec![0; count * 16], 16);
        let mut debug = DebugInfo::default();
        for index in 0..count {
            let symbol = product.object.add_symbol(object::write::Symbol {
                name: format!("f{index}").into_bytes(),
                value: (index * 16) as u64,
                size: 16,
                kind: object::SymbolKind::Text,
                scope: object::SymbolScope::Linkage,
                weak: false,
                section: object::write::SymbolSection::Section(text),
                flags: object::SymbolFlags::None,
            });
            product.functions[FuncId::from_u32(index as u32)] = Some((symbol, true));
            let mut expression = Expression::new();
            expression.op_reg(gimli::Register(0));
            debug.functions.push(Some(Function {
                file: "test.wi".into(),
                name: format!("f{index}"),
                positions: vec![Span::new(index, index + 1, index + 1, 1)],
                rows: vec![(0, 0)],
                size: 16,
                frame_ranges: vec![(1, 15, expression)],
                variables: vec![Variable {
                    name: "n".into(),
                    scope: None,
                    storage: Some((8, false)),
                    home_slot: None,
                    address: None,
                    ty: "i64".into(),
                    parameter: true,
                    line: index + 1,
                    size: 8,
                }],
                ..Default::default()
            }));
        }
        debug.write(&mut product).unwrap();
        emit_object(product).unwrap()
    }

    #[test]
    fn dwarf_objects_serialize_for_ci_formats() {
        for (format, arch) in [
            (object::BinaryFormat::Elf, object::Architecture::X86_64),
            (object::BinaryFormat::Coff, object::Architecture::X86_64),
            (object::BinaryFormat::MachO, object::Architecture::X86_64),
            (object::BinaryFormat::MachO, object::Architecture::Aarch64),
        ] {
            let bytes = object(format, arch, 2);
            let parsed = ::object::File::parse(bytes.as_slice()).unwrap();
            let section = parsed
                .section_by_name(".debug_info")
                .or_else(|| parsed.section_by_name("__debug_info"))
                .unwrap();
            assert!(!section.data().unwrap().is_empty());
            assert!(section.relocations().count() >= 2);
        }
    }

    #[test]
    fn macho_dwarf_low_pcs_and_locations_match_emitted_symbols() {
        use ::object::ObjectSymbol as _;
        for architecture in [object::Architecture::Aarch64, object::Architecture::X86_64] {
            for count in [1, 2, 8, 32, 128] {
                let bytes = object(object::BinaryFormat::MachO, architecture, count);
                let parsed = ::object::File::parse(bytes.as_slice()).unwrap();
                let symbols: HashMap<_, _> = parsed
                    .symbols()
                    .filter_map(|symbol| {
                        let name = symbol.name().ok()?.trim_start_matches('_');
                        name.starts_with('f')
                            .then(|| (name.to_owned(), symbol.address()))
                    })
                    .collect();
                let dwarf = gimli::Dwarf::load(|id| {
                    let data = parsed
                        .section_by_name(&id.name().replacen('.', "__", 1))
                        .map(|section| section.data().unwrap())
                        .unwrap_or_default();
                    Ok::<_, gimli::Error>(gimli::EndianSlice::new(data, gimli::LittleEndian))
                })
                .unwrap();
                let mut units = dwarf.units();
                let mut functions = 0;
                let mut lines = std::collections::BTreeSet::new();
                while let Some(header) = units.next().unwrap() {
                    let unit = dwarf.unit(header).unwrap();
                    let mut entries = unit.entries();
                    while let Some(entry) = entries.next_dfs().unwrap() {
                        if entry.tag() != gimli::DW_TAG_subprogram {
                            continue;
                        }
                        let name = dwarf
                            .attr_string(&unit, entry.attr_value(gimli::DW_AT_name).unwrap())
                            .unwrap()
                            .to_string_lossy()
                            .into_owned();
                        let address = symbols[&name];
                        let mut ranges = dwarf.die_ranges(&unit, entry).unwrap();
                        let range = ranges.next().unwrap().unwrap();
                        assert_eq!((range.begin, range.end), (address, address + 16));
                        assert!(ranges.next().unwrap().is_none());
                        let value = entry.attr_value(gimli::DW_AT_frame_base).unwrap();
                        let mut locations = dwarf.attr_locations(&unit, value).unwrap().unwrap();
                        let location = locations.next().unwrap().unwrap();
                        assert_eq!(
                            (location.range.begin, location.range.end),
                            (address + 1, address + 15)
                        );
                        assert!(locations.next().unwrap().is_none());
                        functions += 1;
                    }
                    let mut rows = unit.line_program.unwrap().rows();
                    while let Some((_, row)) = rows.next_row().unwrap() {
                        if !row.end_sequence() {
                            lines.insert(row.address());
                        }
                    }
                }
                assert_eq!(functions, count);
                assert_eq!(lines, symbols.values().copied().collect());
                eprintln!(
                    "Mach-O {architecture:?}: {count} subprograms, frame locations, and line addresses agree with native symbols"
                );
            }
        }
    }

    #[test]
    fn metadata_size_scales_with_functions_not_function_pairs() {
        let sizes: Vec<_> = [16, 32, 64]
            .into_iter()
            .map(|n| {
                let bytes = object(object::BinaryFormat::Elf, object::Architecture::X86_64, n);
                let parsed = ::object::File::parse(bytes.as_slice()).unwrap();
                let rows = parsed.section_by_name(".debug_line").unwrap().size();
                let info = parsed.section_by_name(".debug_info").unwrap().size();
                (rows, info)
            })
            .collect();
        for pair in sizes.windows(2) {
            assert!(pair[1].0 <= pair[0].0 * 2 + 128, "{sizes:?}");
            assert!(pair[1].1 <= pair[0].1 * 2 + 128, "{sizes:?}");
        }
        eprintln!("DWARF sizes (16/32/64 functions): {sizes:?}");
    }

    #[test]
    fn unemitted_optional_functions_have_no_debug_relocations() {
        let mut product = ObjectProduct {
            object: object::write::Object::new(
                object::BinaryFormat::Elf,
                object::Architecture::X86_64,
                object::Endianness::Little,
            ),
            functions: Default::default(),
            data_objects: Default::default(),
        };
        let debug = DebugInfo {
            functions: vec![Some(Function {
                file: "unused.wi".into(),
                ..Default::default()
            })],
            ..Default::default()
        };
        debug
            .write(&mut product)
            .expect("unemitted function has no native symbol");
        let bytes = product.emit().expect("serialize object");
        let parsed = ::object::File::parse(bytes.as_slice()).expect("parse object");
        assert!(parsed.section_by_name(".debug_info").is_none());
    }

    #[test]
    fn scalar_dwarf_encodings_match_abi() {
        assert_eq!(scalar_type("i64"), (8, gimli::DW_ATE_signed));
        assert_eq!(scalar_type("f64"), (8, gimli::DW_ATE_float));
        assert_eq!(scalar_type("bool"), (1, gimli::DW_ATE_boolean));
        assert_eq!(scalar_type("String"), (8, gimli::DW_ATE_address));
    }

    #[test]
    fn same_named_cleanup_regions_do_not_alias_variable_labels() {
        use crate::ir::lowered::{LirLocalId, LirStorageKind};
        use crate::semantic::ids::SemanticType;
        let mut first = LirFunction::empty_artifact_region();
        first.locals.push(LirLocal {
            capture_source: None,
            source_binding: Some(crate::ir::typed_ast::LocalId(0)),
            storage_kind: LirStorageKind::Value,
            id: LirLocalId(0),
            name: "x".into(),
            ty: SemanticType::I64,
            source_span: Some(Span::new(1, 2, 1, 1)),
            source_scope: None,
            synthetic: false,
            parameter: false,
        });
        let mut second = first.clone();
        second.locals[0].source_binding = Some(crate::ir::typed_ast::LocalId(1));
        // Equal diagnostic spans and names still identify distinct source bindings.
        second.locals[0].source_span = first.locals[0].source_span;
        second.locals[0].ty = SemanticType::F64;
        let native = UserFuncName::user(0, 1);
        let mut debug = DebugInfo::default();
        let mut code = cranelift_codegen::ir::Function::with_name_signature(
            native.clone(),
            cranelift_codegen::ir::Signature::new(cranelift_codegen::isa::CallConv::SystemV),
        );
        for _ in 0..64 {
            debug.prepare(&native, "defer.wi", &first, false);
            debug.prepare(&native, "defer.wi", &second, false);
            debug.scalar_home_slot(&mut code, &first.locals[0], types::I64);
            debug.scalar_home_slot(&mut code, &second.locals[0], types::F64);
        }
        assert_ne!(
            debug.label(&native, &first.locals[0]),
            debug.label(&native, &second.locals[0])
        );
        assert_eq!(debug.functions[1].as_ref().unwrap().variables.len(), 2);
        assert_eq!(code.sized_stack_slots.len(), 2);
    }
    #[test]
    fn nested_and_sibling_scope_ranges_scale_with_emitted_ranges() {
        fn variable(scope: Span) -> Variable {
            Variable {
                name: "x".into(),
                scope: Some(scope),
                storage: Some((8, false)),
                home_slot: None,
                address: None,
                ty: "i64".into(),
                parameter: false,
                line: 1,
                size: 8,
            }
        }
        for n in [16, 32, 64] {
            let nested: Vec<_> = (0..n)
                .map(|i| variable(Span::new(i, 2 * n - i, 1, i + 1)))
                .collect();
            let result = lexical_scopes(&nested, &[(10, 20, Span::new(n, n + 1, 1, n + 1))]);
            assert_eq!(result.len(), n);
            assert!(result.iter().all(|scope| scope.ranges == [(10, 20)]));
            let mut siblings = vec![variable(Span::new(0, 4 * n + 1, 1, 1))];
            siblings
                .extend((0..n).map(|i| variable(Span::new(4 * i + 1, 4 * i + 3, 1, 4 * i + 2))));
            let rows: Vec<_> = (0..n)
                .map(|i| {
                    (
                        (i * 4) as u32,
                        (i * 4 + 2) as u32,
                        Span::new(4 * i + 1, 4 * i + 2, 1, 4 * i + 2),
                    )
                })
                .collect();
            let result = lexical_scopes(&siblings, &rows);
            assert_eq!(result.len(), n + 1);
            assert_eq!(
                result.iter().map(|scope| scope.ranges.len()).sum::<usize>(),
                2 * n
            );
            eprintln!("scope ranges N={n}: nested={n}, siblings={}", 2 * n);
            // Sequential declarations have nested suffix visibility. Every
            // suffix must merge to one range, including large bodies.
            let suffixes: Vec<_> = (0..n)
                .map(|i| variable(Span::new(i, n, 1, i + 1)))
                .collect();
            let rows: Vec<_> = (0..n)
                .map(|i| (i as u32, (i + 1) as u32, Span::new(i, i + 1, 1, i + 1)))
                .collect();
            let suffixes = lexical_scopes(&suffixes, &rows);
            assert_eq!(suffixes.len(), n);
            for (i, scope) in suffixes.iter().enumerate() {
                assert_eq!(scope.ranges, [(i as u32, n as u32)]);
            }
            let empty = lexical_scopes(&[variable(Span::new(0, 0, 1, 1))], &rows);
            assert!(empty[0].ranges.is_empty());
            eprintln!("declaration suffix ranges N={n}: {n}; empty scope ranges=0");
        }
    }

    #[test]
    fn sequential_declaration_scopes_stop_nesting_at_the_depth_cap() {
        for n in [MAX_SCOPE_DEPTH, 2 * MAX_SCOPE_DEPTH, 1024] {
            let suffixes: Vec<_> = (0..n)
                .map(|i| Variable {
                    name: "x".into(),
                    scope: Some(Span::new(i, n, 1, i + 1)),
                    storage: Some((8, false)),
                    home_slot: None,
                    address: None,
                    ty: "i64".into(),
                    parameter: false,
                    line: 1,
                    size: 8,
                })
                .collect();
            let rows: Vec<_> = (0..n)
                .map(|i| (i as u32, (i + 1) as u32, Span::new(i, i + 1, 1, i + 1)))
                .collect();
            let scopes = lexical_scopes(&suffixes, &rows);
            assert_eq!(scopes.len(), n);
            let emitted = scopes.iter().filter(|scope| scope.host.is_none()).count();
            assert_eq!(emitted, n.min(MAX_SCOPE_DEPTH));
            let deepest = scopes[MAX_SCOPE_DEPTH - 1].span;
            for (i, scope) in scopes.iter().enumerate() {
                if i < MAX_SCOPE_DEPTH {
                    assert_eq!(scope.host, None);
                    assert_eq!(scope.ranges, [(i as u32, n as u32)]);
                } else {
                    assert_eq!(scope.host, Some(deepest));
                }
            }
        }
    }

    #[test]
    fn debug_storage_instrumentation_scales_with_locals_and_blocks() {
        use cranelift_codegen::ir::{
            AbiParam, Function as NativeFunction, Opcode, Signature, types,
        };
        use cranelift_codegen::isa::CallConv;
        use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
        for (n, block_count) in [0, 1, 8, 32, 64]
            .into_iter()
            .flat_map(|n| [1, 4, 16, 64].into_iter().map(move |blocks| (n, blocks)))
        {
            let mut sig = Signature::new(CallConv::SystemV);
            sig.returns.push(AbiParam::new(types::I64));
            let mut func = NativeFunction::with_name_signature(UserFuncName::user(0, 0), sig);
            let mut context = FunctionBuilderContext::new();
            let mut builder = FunctionBuilder::new(&mut func, &mut context);
            let blocks: Vec<_> = (0..block_count).map(|_| builder.create_block()).collect();
            for (i, &block) in blocks.iter().enumerate() {
                builder.switch_to_block(block);
                if i + 1 < block_count {
                    builder.ins().jump(blocks[i + 1], &[]);
                } else {
                    let zero = builder.ins().iconst(types::I64, 0);
                    builder.ins().return_(&[zero]);
                }
            }
            builder.seal_all_blocks();
            // The host ISA: release builds only enable the backend they run on.
            let isa = cranelift_native::builder()
                .unwrap()
                .finish(cranelift_codegen::settings::Flags::new(
                    cranelift_codegen::settings::builder(),
                ))
                .unwrap();
            builder.finalize(isa.frontend_config());
            let mut debug = DebugInfo::default();
            let mut lir = LirFunction::empty_artifact_region();
            for index in 0..n {
                lir.locals.push(LirLocal {
                    capture_source: None,
                    source_binding: Some(crate::ir::typed_ast::LocalId(index as u32)),
                    storage_kind: crate::ir::lowered::LirStorageKind::Value,
                    id: crate::ir::lowered::LirLocalId(index as u32),
                    name: format!("v{index}"),
                    ty: crate::semantic::ids::SemanticType::I64,
                    source_span: None,
                    source_scope: None,
                    synthetic: false,
                    parameter: false,
                });
            }
            debug.prepare(&func.name, "count.wi", &lir, false);
            let slot = debug.storage_slot(&mut func);
            assert_eq!(func.sized_stack_slots[slot].size as usize, (n + 1) * 8);
            for local in &lir.locals {
                let home = debug.scalar_home_slot(&mut func, local, types::I64);
                debug.bind_address(&func.name, local, StorageAddress::Stack(home));
            }
            debug.instrument(&mut func);
            let mut stores = 0;
            let mut anchors = 0;
            for block in func.layout.blocks() {
                for inst in func.layout.block_insts(block) {
                    stores += usize::from(func.dfg.insts[inst].opcode() == Opcode::Store);
                    anchors += usize::from(func.dfg.insts[inst].opcode() == Opcode::StackAddr);
                }
            }
            assert_eq!((anchors, stores), (2 * n + block_count, n + block_count));
            eprintln!(
                "debug instrumentation locals={n}, blocks={block_count}: addresses={anchors}, stores={stores}"
            );
        }
    }
    #[test]
    fn debug_frame_ranges_exclude_return_teardown_for_both_allocators() {
        use cranelift_codegen::ir::{AbiParam, Function as NativeFunction, Opcode};
        use cranelift_codegen::settings::{self, Configurable};
        use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
        for optimization in ["none", "speed"] {
            for allocator in ["single_pass", "backtracking"] {
                let mut flags = settings::builder();
                flags.set("opt_level", optimization).unwrap();
                flags.set("regalloc_algorithm", allocator).unwrap();
                let isa = cranelift_native::builder()
                    .unwrap()
                    .finish(settings::Flags::new(flags))
                    .unwrap();
                let mut signature = cranelift_codegen::ir::Signature::new(isa.default_call_conv());
                signature.params.push(AbiParam::new(types::I64));
                let mut func =
                    NativeFunction::with_name_signature(UserFuncName::user(0, 0), signature);
                let mut builder_context = FunctionBuilderContext::new();
                let mut builder = FunctionBuilder::new(&mut func, &mut builder_context);
                let entry = builder.create_block();
                let yes = builder.create_block();
                let no = builder.create_block();
                builder.append_block_params_for_function_params(entry);
                builder.switch_to_block(entry);
                builder.set_srcloc(SourceLoc::new(0));
                let condition = builder.block_params(entry)[0];
                builder.ins().brif(condition, yes, &[], no, &[]);
                builder.switch_to_block(yes);
                builder.ins().return_(&[]);
                builder.switch_to_block(no);
                builder.ins().return_(&[]);
                builder.seal_all_blocks();
                builder.finalize(isa.frontend_config());
                let mut debug = DebugInfo::default();
                debug.prepare(
                    &func.name,
                    "returns.wi",
                    &LirFunction::empty_artifact_region(),
                    false,
                );
                debug.position(&func.name, Span::new(0, 1, 1, 1));
                debug.storage_slot(&mut func);
                debug.instrument(&mut func);
                let mut returns = 0;
                for block in func.layout.blocks() {
                    let exit = func.layout.last_inst(block).unwrap();
                    if func.dfg.insts[exit].opcode() == Opcode::Return {
                        returns += 1;
                        assert!(func.srcloc(exit).is_default());
                        let preceding = func.layout.prev_inst(exit).unwrap();
                        assert_eq!(func.dfg.insts[preceding].opcode(), Opcode::Store);
                        assert_eq!(func.srcloc(preceding), SourceLoc::new(0));
                    }
                }
                assert_eq!(returns, 2);
                let mut context = cranelift_codegen::Context::for_function(func);
                context.compile(&*isa, &mut Default::default()).unwrap();
                debug.collect(FuncId::from_u32(0), &context, &*isa).unwrap();
                let function = debug.functions[0].as_ref().unwrap();
                assert!(!function.frame_ranges.is_empty());
                for &(start, end, _) in &function.frame_ranges {
                    assert!(start < end);
                    assert!(function.source_ranges.iter().any(|&(a, _, _)| a == start));
                    assert!(function.source_ranges.iter().any(|&(_, b, _)| b == end));
                }
            }
        }
    }
}
