//! Read-only, transitively static values using the ordinary runtime payload ABI.
use super::*;
use crate::parser::ast::ConstValue;

#[cfg(test)]
thread_local! { static ELEMENT_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct StaticRef {
    pub data: DataId,
    pub offset: i64,
}
type ObjectKey = (Vec<u8>, Vec<(u32, StaticRef)>);

#[derive(Default)]
pub(super) struct StaticObjects {
    objects: HashMap<ObjectKey, StaticRef>,
    arrays: HashMap<usize, (std::sync::Arc<Vec<ConstValue>>, StaticRef)>,
    arena: Option<DataId>,
    bytes: Vec<u8>,
    relocations: Vec<(u32, i64)>,
    starts: Vec<usize>,
}

impl StaticObjects {
    /// Finalize one read-only arena and its exact payload-start bitmap. No runtime
    /// sorting, allocation or scanning is needed to recognize a static pointer.
    pub(super) fn finish(&mut self, module: &mut ObjectModule) -> Option<(DataId, usize, DataId)> {
        let arena = self.arena?;
        let length = self.bytes.len();
        let mut bitmap = vec![0u8; (length / 8).div_ceil(8)];
        for &offset in &self.starts {
            bitmap[offset / 64] |= 1 << ((offset / 8) % 8);
        }
        let bitmap_id = module
            .declare_anonymous_data(false, false)
            .expect("static start bitmap");
        let mut data = DataDescription::new();
        data.define(bitmap.into_boxed_slice());
        data.set_align(8);
        module
            .define_data(bitmap_id, &data)
            .expect("static bitmap definition");
        let mut data = DataDescription::new();
        data.define(std::mem::take(&mut self.bytes).into_boxed_slice());
        data.set_align(8);
        let reference = module.declare_data_in_data(arena, &mut data);
        for (at, offset) in std::mem::take(&mut self.relocations) {
            data.write_data_addr(at, reference, offset);
        }
        module
            .define_data(arena, &data)
            .expect("static arena definition");
        Some((arena, length, bitmap_id))
    }
}

fn object(
    module: &mut ObjectModule,
    cache: &mut StaticObjects,
    payload: Vec<u8>,
    relocations: Vec<(u32, StaticRef)>,
) -> StaticRef {
    let key = (payload, relocations);
    if let Some(id) = cache.objects.get(&key) {
        return *id;
    }
    let arena = *cache.arena.get_or_insert_with(|| {
        module
            .declare_anonymous_data(false, false)
            .expect("static arena")
    });
    // Descriptor and object are colocated. Both addresses are relocations within
    // this one arena; each payload starts at an aligned, bitmap-marked offset.
    let descriptor = cache.bytes.len();
    cache.bytes.resize(descriptor + 32 + 16, 0);
    cache.bytes[descriptor + 24..descriptor + 32]
        .copy_from_slice(&((key.0.len() + 16) as u64).to_le_bytes());
    let header = descriptor + 32;
    cache.bytes[header + willow_abi::gc_header::MARKED_OFFSET as usize] = 1;
    cache.bytes[header + willow_abi::gc_header::ALLOCATED_OFFSET as usize] = 1;
    cache.bytes[header + willow_abi::gc_header::GENERATION_OFFSET as usize] =
        willow_abi::gc_header::GENERATION_OLD;
    cache.bytes[header + willow_abi::gc_header::SHARED_OFFSET as usize] =
        willow_abi::gc_header::SHARED_STATIC;
    let payload_start = header + 16;
    cache.relocations.push((
        (header + 8)
            .try_into()
            .expect("static arena relocation offset"),
        descriptor as i64,
    ));
    for &(offset, child) in &key.1 {
        debug_assert_eq!(child.data, arena);
        cache.relocations.push((
            (payload_start + offset as usize)
                .try_into()
                .expect("static arena relocation offset"),
            child.offset,
        ));
    }
    cache.bytes.extend_from_slice(&key.0);
    cache.bytes.resize(cache.bytes.len().next_multiple_of(8), 0);
    cache.starts.push(payload_start);
    let result = StaticRef {
        data: arena,
        offset: payload_start as i64,
    };
    cache.objects.insert(key, result);
    result
}

pub(super) fn emit(
    module: &mut ObjectModule,
    cache: &mut StaticObjects,
    value: &ConstValue,
) -> StaticRef {
    match value {
        ConstValue::String(value) => {
            let mut payload = (value.len() as u64).to_le_bytes().to_vec();
            payload.extend_from_slice(value.as_bytes());
            payload.push(0);
            object(module, cache, payload, Vec::new())
        }
        ConstValue::Array { element, elements } => {
            let identity = std::sync::Arc::as_ptr(elements) as usize;
            if let Some((_, data)) = cache.arrays.get(&identity) {
                return *data;
            }
            let width = element
                .scalar_layout()
                .map_or(8, |layout| (layout.bits / 8) as usize);
            // Bool has a word-sized collection representation, unlike its register.
            let width = if *element == crate::parser::ast::Type::Bool {
                8
            } else {
                width
            };
            let references = matches!(
                element,
                crate::parser::ast::Type::String
                    | crate::parser::ast::Type::Generic(..)
                    | crate::parser::ast::Type::Array(_)
            );
            let mut payload = (elements.len() as u64).to_le_bytes().to_vec();
            let mut relocations = Vec::new();
            for value in elements.iter() {
                #[cfg(test)]
                ELEMENT_VISITS.set(ELEMENT_VISITS.get() + 1);
                let bits = match value {
                    ConstValue::Integer(value) => *value as u64,
                    ConstValue::Char(value) => u64::from(u32::from(*value)),
                    ConstValue::Float(value) => value.to_bits(),
                    ConstValue::Bool(value) => u64::from(*value),
                    ConstValue::String(_) | ConstValue::Array { .. } => {
                        relocations.push((payload.len() as u32, emit(module, cache, value)));
                        0
                    }
                };
                payload.extend_from_slice(&bits.to_le_bytes()[..width]);
            }
            let buffer = object(module, cache, payload, relocations);
            let mut handle = Vec::with_capacity(32);
            for word in [
                elements.len() as u64,
                elements.len() as u64,
                willow_abi::array_layout::storage_flags(width as u32, references) as u64,
                0,
            ] {
                handle.extend_from_slice(&word.to_le_bytes());
            }
            let data = object(module, cache, handle, vec![(24, buffer)]);
            cache.arrays.insert(identity, (elements.clone(), data));
            data
        }
        _ => unreachable!("only reference constants need static objects"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::ast::Type;
    use std::sync::Arc;

    #[test]
    fn static_table_emission_shares_repeated_references() {
        for size in [8, 32, 128] {
            for uses in [1, 16, 256] {
                let mut codegen = Codegen::for_tests(&CompilerOptions::debug()).unwrap();
                let value = ConstValue::Array {
                    element: Type::I64,
                    elements: Arc::new((0..size).map(ConstValue::Integer).collect()),
                };
                ELEMENT_VISITS.set(0);
                let first = emit(
                    &mut codegen.output.module,
                    &mut codegen.output.static_objects,
                    &value,
                );
                for _ in 1..uses {
                    assert_eq!(
                        emit(
                            &mut codegen.output.module,
                            &mut codegen.output.static_objects,
                            &value.clone()
                        ),
                        first
                    );
                }
                assert_eq!(ELEMENT_VISITS.get(), size as usize);
                assert_eq!(codegen.output.static_objects.objects.len(), 2);
                eprintln!(
                    "static table elements={size} uses={uses} element_visits={} objects=2",
                    ELEMENT_VISITS.get()
                );
            }
        }
    }

    #[test]
    fn static_table_emission_deep_and_fanout_counts() {
        for depth in [1, 8, 32] {
            let mut value = ConstValue::Array {
                element: Type::I64,
                elements: Arc::new(vec![ConstValue::Integer(7)]),
            };
            for _ in 1..depth {
                value = ConstValue::Array {
                    element: value.ty(),
                    elements: Arc::new(vec![value]),
                };
            }
            // Repeated rows share their values; emission visits each unique row once.
            let table = ConstValue::Array {
                element: value.ty(),
                elements: Arc::new(vec![value; 32]),
            };
            let mut codegen = Codegen::for_tests(&CompilerOptions::debug()).unwrap();
            ELEMENT_VISITS.set(0);
            emit(
                &mut codegen.output.module,
                &mut codegen.output.static_objects,
                &table,
            );
            assert_eq!(ELEMENT_VISITS.get(), depth + 32);
            assert_eq!(codegen.output.static_objects.objects.len(), 2 * (depth + 1));
            eprintln!(
                "static table depth={depth} fanout=32 element_visits={} objects={}",
                ELEMENT_VISITS.get(),
                codegen.output.static_objects.objects.len()
            );
        }
    }
}
