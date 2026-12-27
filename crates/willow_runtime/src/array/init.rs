use super::*;

/// Initialize an empty array in one storage operation. Ordinary references
/// share their referent; inline pairs receive independent mutable slot boxes.
///
/// # Safety
/// `arr` is a live, empty array exclusively owned by this operation. Its flags
/// describe `value`, which is a scalar storage word or a live managed payload.
/// `pairs` is one for a two-word managed slot box, otherwise zero.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_array_init(arr: *mut u8, length: i64, value: i64, pairs: i64) {
    if arr.is_null() || length < 0 || !(0..=1).contains(&pairs) {
        raise_with("invalid array initialization");
        return;
    }
    // SAFETY: The caller supplies a live handle with the fixed ABI layout.
    let flags = unsafe { handle_word(arr, H_IS_REF) };
    // SAFETY: Same live handle contract.
    if unsafe { array_len(arr) } != 0 || (pairs != 0 && (!is_reference(flags) || value == 0)) {
        raise_with("array initialization requires empty storage and a valid value");
        return;
    }
    if buffer_bytes(length, flags).is_none() {
        raise_with(&format!("array capacity too large: {length}"));
        return;
    }
    if length == 0 {
        return;
    }
    let array = crate::gc::GcRootHandle::new(arr);
    let value_root = is_reference(flags).then(|| crate::gc::GcRootHandle::new(value as *mut u8));
    let buffer = alloc_buffer(length, flags, 0);
    if buffer.is_null() {
        return;
    }
    let arr = array.load();
    // SAFETY: The buffer is fresh, has a zero length, and traces no slots yet. Preserve
    // the old buffer edge for SATB before installing the new allocation.
    unsafe {
        write_barrier_object_owner(
            arr,
            handle_buffer(arr),
            buffer,
            GcStoreDestination::ContainerInternal as i64,
        );
        set_handle_word(arr, H_BUF, buffer as i64);
        set_handle_word(arr, H_CAP, length);
    }
    if pairs != 0 {
        for index in 0..length {
            // SAFETY: The source root retains a two-word box across allocation.
            let pair = unsafe {
                copy_scalar_pair(
                    value_root
                        .as_ref()
                        .expect("validated pair initialization has a rooted reference value")
                        .load()
                        .cast(),
                )
            };
            if pair.is_null() {
                return;
            }
            // SAFETY: Reload after allocation; the index is below the reserved
            // capacity. Publish each independent box before another GC point.
            unsafe {
                let arr = array.load();
                let buffer = handle_buffer(arr);
                initialize_buffer_slot(buffer, index, pair as i64, flags);
                set_buffer_len(buffer, index + 1);
                set_handle_word(arr, H_LEN, index + 1);
            }
        }
    } else {
        let value = value_root.as_ref().map_or(value, |root| root.load() as i64);
        // SAFETY: No allocation/safepoint occurs until publication. The fresh
        // buffer's traced prefix is zero, so concurrent GC cannot read its
        // element bytes during this bulk write. One owner barrier remembers
        // the entire buffer (not a single card) and shades the shared referent.
        unsafe {
            if is_reference(flags) {
                write_barrier_object_owner(
                    buffer,
                    std::ptr::null_mut(),
                    value as *mut u8,
                    GcStoreDestination::ArrayElement as i64,
                );
            }
            repeat_word(
                element_slot(buffer, 0, flags),
                length as usize,
                element_width(flags),
                value,
            );
            set_buffer_len(buffer, length);
            set_handle_word(array.load(), H_LEN, length);
        }
    }
}

/// Repeat a native-width word using memset for uniform bytes and exponentially
/// growing bulk copies otherwise. Writes exactly n * width bytes, with no
/// per-element access checks or temporary allocation.
///
/// # Safety
/// `dst` is exclusive storage for `length * width` bytes; width is 1, 2, 4 or 8.
unsafe fn repeat_word(dst: *mut u8, length: usize, width: usize, value: i64) {
    let bytes = value.to_ne_bytes();
    let pattern = if cfg!(target_endian = "little") {
        &bytes[..width]
    } else {
        &bytes[8 - width..]
    };
    let total = length * width;
    if total == 0 {
        return;
    }
    use crate::observation::{Event, record};
    if pattern.iter().all(|byte| *byte == pattern[0]) {
        // SAFETY: The caller supplies the entire destination range.
        unsafe { std::ptr::write_bytes(dst, pattern[0], total) };
        record(Event::ArrayInitCopies, 1);
    } else {
        // SAFETY: The stack word is disjoint from the destination.
        unsafe { std::ptr::copy_nonoverlapping(pattern.as_ptr(), dst, width) };
        record(Event::ArrayInitCopies, 1);
        let mut initialized = width;
        while initialized < total {
            let count = initialized.min(total - initialized);
            // SAFETY: The source prefix is initialized; the destination starts
            // at its end and count never exceeds that prefix or total capacity.
            unsafe { std::ptr::copy_nonoverlapping(dst, dst.add(initialized), count) };
            record(Event::ArrayInitCopies, 1);
            initialized += count;
        }
    }
    record(Event::ArrayInitBytes, total);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gc::{isolated_runtime, willow_gc_collect, willow_gc_init};
    use crate::observation::{Counter, Event};

    #[test]
    fn array_bulk_init_operation_counts_and_widths() {
        let _guard = isolated_runtime();
        // SAFETY: This test exclusively owns the runtime at reset.
        unsafe { willow_gc_init() };
        for width in [1, 2, 4, 8] {
            for n in [0, 1, 2, 3, 16, 257, 4096] {
                for value in [0, -1, 0x123456789abcdef_i64] {
                    let flags = willow_abi::array_layout::storage_flags(width, false);
                    // SAFETY: Flags select scalar storage; the root retains it.
                    let array = crate::gc::GcRootHandle::new(unsafe { willow_array_new(0, flags) });
                    Counter(Event::ArrayBoundsChecks).set(0);
                    Counter(Event::ArrayInitCopies).set(0);
                    Counter(Event::ArrayInitBytes).set(0);
                    // SAFETY: Empty scalar array and matching scalar bits.
                    unsafe { willow_array_init(array.load(), n, value, 0) };
                    assert_eq!(Counter(Event::ArrayBoundsChecks).get(), 0);
                    assert_eq!(
                        Counter(Event::ArrayInitBytes).get(),
                        n as usize * width as usize
                    );
                    let copies = Counter(Event::ArrayInitCopies).get();
                    let bound = if n == 0 {
                        0
                    } else {
                        1 + (n as usize).next_power_of_two().ilog2() as usize
                    };
                    assert!(
                        copies <= bound,
                        "width={width} n={n}: copies={copies} bound={bound}"
                    );
                    if value == 0 || value == -1 {
                        assert_eq!(copies, usize::from(n != 0));
                    }
                    willow_gc_collect();
                    // SAFETY: The rooted scalar array retains all initialized slots.
                    unsafe {
                        assert_eq!(array_len(array.load()), n);
                        assert_eq!(handle_word(array.load(), H_CAP), n);
                        let mask = if width == 8 {
                            -1
                        } else {
                            (1_i64 << (width * 8)) - 1
                        };
                        for i in 0..n {
                            assert_eq!(willow_array_get(array.load(), i), value & mask);
                        }
                    }
                    eprintln!(
                        "bulk-init width={width} n={n} value={value} copies={copies} bytes={}",
                        n as usize * width as usize
                    );
                }
            }
        }
    }

    #[test]
    fn array_bulk_init_references_and_independent_pairs() {
        let _guard = isolated_runtime();
        // SAFETY: This test exclusively owns the runtime at reset.
        unsafe { willow_gc_init() };
        for n in [1, 17, 257] {
            for pairs in [0, 1] {
                // SAFETY: A scalar pair has two untraced words.
                let value = crate::gc::GcRootHandle::new(unsafe {
                    willow_alloc_with_layout(GcObjectKind::Enum, 0, 16, 0)
                });
                // SAFETY: The fresh pair contains two aligned words.
                unsafe { store_pair(value.load().cast(), 7, 13, 0) };
                // SAFETY: Flags select reference storage.
                let array = crate::gc::GcRootHandle::new(unsafe { willow_array_new(0, 1) });
                Counter(Event::ArrayBoundsChecks).set(0);
                // SAFETY: The empty array accepts the rooted reference/pair.
                unsafe { willow_array_init(array.load(), n, value.load() as i64, pairs) };
                assert_eq!(Counter(Event::ArrayBoundsChecks).get(), 0);
                willow_gc_collect();
                let mut seen = std::collections::HashSet::new();
                for i in 0..n {
                    // SAFETY: The rooted array retains live initialized pair pointers.
                    let slot = unsafe { willow_array_get(array.load(), i) as *mut i64 };
                    // SAFETY: Each slot points to the two-word fixture above or its copy.
                    unsafe {
                        assert_eq!((slot.read(), slot.add(1).read()), (7, 13));
                    }
                    if pairs == 0 {
                        assert_eq!(slot.cast::<u8>(), value.load());
                    } else {
                        assert!(seen.insert(slot));
                        assert_ne!(slot.cast::<u8>(), value.load());
                    }
                }
            }
        }
    }
}
