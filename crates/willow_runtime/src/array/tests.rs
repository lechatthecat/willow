use super::*;
use crate::gc::{
    isolated_runtime, willow_gc_collect, willow_gc_init, willow_pop_roots, willow_push_root,
};
use crate::string::{willow_string_as_str, willow_string_from_str};

#[test]
fn bulk_copy_reference_matrix_survives_source_removal() {
    let _guard = isolated_runtime();
    // SAFETY: Isolated heap; handles retain managed values across allocation and GC.
    unsafe {
        willow_gc_init();
        for len in [0, 1, 63, 64, 65, 800, 4096] {
            let source = crate::gc::GcRootHandle::new(willow_array_new(len, 1));
            let leaf = crate::gc::GcRootHandle::new(willow_array_new(1, 0));
            willow_array_set(leaf.load(), 0, 42);
            for index in 0..len {
                willow_array_set(
                    source.load(),
                    index,
                    if index % 2 == 0 {
                        leaf.load() as i64
                    } else {
                        0
                    },
                );
            }
            let copy = crate::gc::GcRootHandle::new(willow_array_copy(source.load()));
            drop(source);
            drop(leaf);
            crate::gc::willow_gc_minor_collect();
            willow_gc_collect();
            assert_eq!(array_len(copy.load()), len);
            for index in 0..len {
                let value = willow_array_get(copy.load(), index);
                if index % 2 == 0 {
                    assert_eq!(willow_array_get(value as *mut u8, 0), 42);
                } else {
                    assert_eq!(value, 0);
                }
            }
        }
    }
}

#[test]
fn bulk_copy_width_length_and_independence_matrix() {
    let _guard = isolated_runtime();
    // SAFETY: Isolated heap; roots retain all arrays across allocation and collection.
    unsafe {
        willow_gc_init();
        for width in [1, 2, 4, 8] {
            for len in [0, 1, 63, 64, 65, 800, 4096] {
                let flags = willow_abi::array_layout::storage_flags(width, false);
                let source = crate::gc::GcRootHandle::new(willow_array_new(len, flags));
                for i in 0..len {
                    willow_array_set(source.load(), i, i.wrapping_mul(173) ^ -1);
                }
                let copy = crate::gc::GcRootHandle::new(willow_array_copy(source.load()));
                assert_ne!(handle_buffer(source.load()), handle_buffer(copy.load()));
                assert_eq!(array_len(copy.load()), len);
                for i in 0..len {
                    assert_eq!(
                        willow_array_get(copy.load(), i),
                        willow_array_get(source.load(), i)
                    );
                }
                if len != 0 {
                    let saved = willow_array_get(copy.load(), 0);
                    willow_array_set(source.load(), 0, 0);
                    assert_eq!(willow_array_get(copy.load(), 0), saved);
                }
                willow_gc_collect();
                assert_eq!(array_len(copy.load()), len);
            }
        }
    }
}

#[test]
fn array_width_collection_display_and_snapshot_layout() {
    use willow_abi::collection_element as element;
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    for (kind, value, width, expected) in [
        (element::I8, 128, 1, "-128"),
        (element::I16, 32768, 2, "-32768"),
        (element::I32, 2147483648, 4, "-2147483648"),
        (element::I64, i64::MIN, 8, "-9223372036854775808"),
        (element::U8, -1, 1, "255"),
        (element::U16, -1, 2, "65535"),
        (element::U32, -1, 4, "4294967295"),
        (element::U64, -1, 8, "18446744073709551615"),
        (element::CHAR, '界' as i64, 4, "界"),
        (element::CHAR, '🦀' as i64, 4, "🦀"),
        (element::F64, 1.5_f64.to_bits() as i64, 8, "1.5"),
        (element::BOOL, 1, 8, "true"),
    ] {
        let flags = element::storage_flags(kind, false);
        assert_eq!(element_width(flags), width);
        assert!(!is_reference(flags));
        // SAFETY: The fixture supplies scalar kind tags for these numeric words.
        assert_eq!(unsafe { element_word_to_string(value, kind) }, expected);
        // SAFETY: The width flags here describe untraced scalar storage.
        let array = unsafe { willow_array_new(1, flags) };
        // SAFETY: The fixture retains the array and stores a word matching its element
        // layout.
        unsafe { willow_array_set(array, 0, value) };
        // SAFETY: The array was just populated using the same element kind and storage
        // flags.
        let text = unsafe { willow_array_to_string(array, kind) };
        assert_eq!(
            // SAFETY: The string ABI permits null or a live UTF-8 payload throughout this
            // borrow.
            unsafe { willow_string_as_str(text) },
            format!("[{expected}]")
        );
    }
    for kind in [element::STRING, element::OBJECT] {
        let flags = element::storage_flags(kind, true);
        assert_eq!(flags, 1);
        assert_eq!(element_width(flags), 8);
        assert!(is_reference(flags));
    }
    let text = willow_string_from_str("quoted");
    assert_eq!(
        // SAFETY: text is the string just allocated above.
        unsafe { element_word_to_string(text as i64, element::STRING) },
        "\"quoted\""
    );
}

#[test]
fn array_width_storage_operations_and_captured_owner() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    for width in [1, 2, 4, 8] {
        let flags = willow_abi::array_layout::storage_flags(width, false);
        let mask = if width == 8 {
            -1
        } else {
            (1_i64 << (width * 8)) - 1
        };
        // SAFETY: The width flags here describe untraced scalar storage.
        let mut array = unsafe { willow_array_new(3, flags) };
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut array) };
        for (index, value) in [-1, i64::MIN, 42].into_iter().enumerate() {
            // SAFETY: The fixture retains the array and stores a word matching its
            // element layout.
            unsafe { willow_array_set(array, index as i64, value) };
            assert_eq!(
                // SAFETY: The fixture retains the array allocated for these accesses.
                unsafe { willow_array_get(array, index as i64) },
                value & mask
            );
        }
        // SAFETY: The index selects initialized storage in the current array; the
        // returned address is used while its buffer is live.
        let first = unsafe { willow_array_element_addr(array, 0) };
        // SAFETY: The index selects initialized storage in the current array; the
        // returned address is used while its buffer is live.
        let second = unsafe { willow_array_element_addr(array, 1) };
        // SAFETY: Both pointers denote slots in the same allocated buffer, so their byte
        // distance is defined.
        assert_eq!(unsafe { second.byte_offset_from(first) }, width as isize);
        // SAFETY: The index selects initialized storage in the current array; the
        // returned address is used while its buffer is live.
        let mut owner = unsafe { willow_array_reference_owner(array, 2) };
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut owner) };
        // SAFETY: The fixture retains the array and stores a word matching its element
        // layout.
        unsafe { willow_array_push(array, -1) };
        // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
        assert_ne!(unsafe { handle_buffer(array) }, owner);
        // SAFETY: The GC word-aligns this live buffer. The index and element width select
        // storage within its capacity.
        assert_eq!(unsafe { load_buffer_slot(owner, 2, flags) }, 42);
        // SAFETY: The fixture retains the array allocated for these accesses. The live
        // array has the storage layout selected by the resize mask.
        unsafe {
            assert_eq!(willow_array_pop(array), mask);
            assert_eq!(willow_array_len(array), 3);
            willow_array_resize(array, 33, -1);
            assert_eq!(willow_array_get(array, 2), 42);
        }
        for index in 3..33 {
            // SAFETY: The fixture retains the array allocated for these accesses.
            assert_eq!(unsafe { willow_array_get(array, index) }, 0);
        }
        // SAFETY: The fixture retains the array and stores a word matching its element
        // layout.
        unsafe { willow_array_set(array, 32, -1) };
        // SAFETY: The fixture retains the array allocated for these accesses.
        let mut copy = unsafe { willow_array_copy(array) };
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut copy) };
        // SAFETY: The fixture retains the array and stores a word matching its element
        // layout.
        unsafe { willow_array_set(array, 32, 7) };
        willow_gc_collect();
        // SAFETY: The fixture retains the array allocated for these accesses.
        unsafe {
            assert_eq!(willow_array_get(copy, 32), mask);
            assert_eq!(willow_array_get(array, 32), 7);
        }
        // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
        assert_eq!(unsafe { handle_word(copy, H_IS_REF) }, flags);
        // SAFETY: The GC word-aligns this live buffer. The index and element width select
        // storage within its capacity.
        assert_eq!(unsafe { load_buffer_slot(owner, 2, flags) }, 42);
        // SAFETY: The live array has the storage layout selected by the resize mask.
        unsafe {
            willow_array_resize(array, 0, -1);
            willow_array_resize(array, 33, -1);
        }
        for index in 0..33 {
            // SAFETY: The fixture retains the array allocated for these accesses.
            assert_eq!(unsafe { willow_array_get(array, index) }, 0);
        }
        // SAFETY: The removed shadow-stack entries belong to this operation and their
        // slot storage is still live.
        unsafe { willow_pop_roots(3) };
    }
}

#[test]
fn array_width_allocation_bytes_and_alignment() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    for width in [1, 2, 4, 8] {
        let flags = willow_abi::array_layout::storage_flags(width, false);
        for length in [0, 1, 3, 1000, 100_000] {
            let logical = 8 + length * i64::from(width);
            assert_eq!(buffer_bytes(length, flags), Some(logical));
            // SAFETY: The width flags here describe untraced scalar storage.
            let array = unsafe { willow_array_new_literal(length, flags) };
            // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
            unsafe {
                let buffer = handle_buffer(array);
                let descriptor = crate::gc::GcHeader::live_descriptor(buffer);
                let expected = (crate::gc::GC_HEADER_SIZE + logical as usize)
                    .next_multiple_of(std::mem::align_of::<crate::gc::GcHeader>());
                assert_eq!(descriptor.size, expected as u64);
                assert_eq!(descriptor.type_id, 0);
                assert_eq!(descriptor.gc_ref_mask, 0);
                assert_eq!(buffer as usize % 8, 0);
                eprintln!(
                    "array-width bytes width={width} n={length} logical={logical} allocated={expected}"
                );
            }
        }
        assert_eq!(buffer_bytes(-1, flags), None);
        assert_eq!(buffer_bytes(i64::MAX, flags), None);
    }
}

#[test]
fn array_width_scalar_bytes_survive_collections_and_growth() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    for width in [1, 2, 4] {
        let flags = willow_abi::array_layout::storage_flags(width, false);
        let pointer = willow_string_from_str("untraced scalar bits") as usize;
        // SAFETY: The width flags here describe untraced scalar storage.
        let mut array = unsafe { willow_array_new(0, flags) };
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut array) };
        let depth = crate::gc::willow_root_depth();
        let mask = (1_u64 << (width * 8)) - 1;
        let values: Vec<_> = (0..32)
            .map(|index| ((pointer as u64).rotate_right(index * 8) & mask) as i64)
            .collect();
        crate::gc::set_gc_stress_for_test(Some("alloc"));
        for &value in &values {
            // SAFETY: The fixture retains the array and stores a word matching its
            // element layout.
            unsafe { willow_array_push(array, value) };
        }
        crate::gc::set_gc_stress_for_test(None);
        crate::gc::willow_gc_minor_collect();
        willow_gc_collect();
        assert_eq!(crate::gc::willow_root_depth(), depth);
        // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
        assert_eq!(unsafe { handle_word(array, H_IS_REF) }, flags);
        for (index, &value) in values.iter().enumerate() {
            // SAFETY: The fixture retains the array allocated for these accesses.
            assert_eq!(unsafe { willow_array_get(array, index as i64) }, value);
        }
        // SAFETY: The removed shadow-stack entries belong to this operation and their
        // slot storage is still live.
        unsafe { willow_pop_roots(1) };
    }
}

#[test]
fn array_literal_invalid_lengths_and_exhaustion_never_return() {
    const KEY: &str = "WILLOW_TEST_LITERAL_FAILURE";
    if let Ok(case) = std::env::var(KEY) {
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let len = match case.as_str() {
            "negative" => -1,
            "overflow" => i64::MAX,
            "exhaustion" => 1000,
            _ => unreachable!(),
        };
        // SAFETY: Flag 0 selects untraced word storage.
        unsafe { willow_array_new_literal(len, 0) };
        eprintln!("LITERAL_FAILURE_RETURNED");
        return;
    }
    for case in ["negative", "overflow", "exhaustion"] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "array::tests::array_literal_invalid_lengths_and_exhaustion_never_return",
                "--nocapture",
            ])
            .env(KEY, case)
            .env("WILLOW_GC_MEMORY_LIMIT", "1")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{case}: {stderr}");
        assert!(!stderr.contains("LITERAL_FAILURE_RETURNED"), "{stderr}");
        assert!(
            stderr.contains(if case == "exhaustion" {
                "runtime resource exhausted:"
            } else {
                "invalid constant array literal length"
            }),
            "{case}: {stderr}"
        );
    }
}

/// `Array.push` lowers to a one-element resize. Every reallocation copies
/// the current elements, so the copies summed over n pushes measure the
/// amortized cost: doubling keeps them below 2n for every n, scalar or
/// reference elements, so each push is amortized O(1).
#[test]
fn push_growth_copies_stay_linear_in_pushes() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    for elem_is_ref in [0, 1] {
        for count in [1_i64, 5, 64, 1000, 4096, 100_000] {
            // SAFETY: The fixture selects only word-sized scalar or reference storage.
            let mut array = unsafe { willow_array_new(0, elem_is_ref) };
            // SAFETY: The initialized slot stays at this address until its registration
            // is popped; collection may rewrite it there.
            unsafe { willow_push_root(&raw mut array) };
            let mut copied = 0;
            let mut reallocations = 0;
            for i in 0..count {
                let (len, cap) =
                        // SAFETY: The live handle owns its buffer and the ABI fixes these word
                        // offsets.
                        unsafe { (handle_word(array, H_LEN), handle_word(array, H_CAP)) };
                assert_eq!(len, i);
                if len == cap {
                    copied += len;
                    reallocations += 1;
                }
                let value = if elem_is_ref == 0 { i } else { 0 };
                // SAFETY: The live array has the storage layout selected by the resize
                // mask.
                unsafe { willow_array_resize(array, i + 1, -1) };
                if elem_is_ref == 0 {
                    // SAFETY: The fixture retains the array and stores a word matching
                    // its element layout.
                    unsafe { willow_array_set(array, i, value) };
                }
            }
            // SAFETY: The fixture retains the array allocated for these accesses.
            assert_eq!(unsafe { willow_array_len(array) }, count);
            assert!(copied < 2 * count, "count={count} copied={copied}");
            // Geometric growth: one reallocation per doubling.
            assert!(
                reallocations <= 2 + (count as f64).log2().ceil() as i64,
                "count={count} reallocations={reallocations}"
            );
            eprintln!(
                "array push elem_is_ref={elem_is_ref} count={count} copied={copied} reallocations={reallocations}"
            );
            // SAFETY: The removed shadow-stack entries belong to this operation and their
            // slot storage is still live.
            unsafe { willow_pop_roots(1) };
        }
    }
}

#[test]
fn array_shared_layout_matches_allocated_payload() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    // SAFETY: Flag 0 selects untraced word storage.
    let array = unsafe { willow_array_new(3, 0) };
    // SAFETY: The fixture retains the array and stores a word matching its element
    // layout.
    unsafe { willow_array_push(array, 42) };
    // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
    unsafe {
        assert_eq!(WORD_BYTES as usize, std::mem::size_of::<i64>());
        assert_eq!(handle_word(array, H_LEN), 4);
        assert!(handle_word(array, H_CAP) > 4);
        assert_eq!(handle_word(array, H_IS_REF), 0);
        let buffer = handle_buffer(array);
        assert_eq!(buffer_len(buffer), 4);
        assert_eq!(buf_slot(buffer, 0).byte_offset_from(buffer), 8);
        assert_eq!(*buf_slot(buffer, 3), 42);
        assert_eq!(HANDLE_MASK, 1 << H_BUF);
        use willow_abi::schema::SharedLayout;
        assert_eq!(SharedLayout::ArrayHandle.size(8), 32);
        for (field, value) in [4, handle_word(array, H_CAP), 0, buffer as i64]
            .into_iter()
            .enumerate()
        {
            let offset = SharedLayout::ArrayHandle.field_offset(field, 8).unwrap();
            // SAFETY: The ABI offsets are word multiples in the GC word-aligned array handle.
            assert_eq!(*array.add(offset as usize).cast::<i64>(), value);
        }
        assert_eq!(
            SharedLayout::ArrayBufferHeader.size(8),
            buf_slot(buffer, 0).byte_offset_from(buffer) as u32
        );
    }
}

#[test]
fn array_unit_01_new_sets_length() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    // SAFETY: Flag 0 selects untraced word storage.
    let arr = unsafe { willow_array_new(3, 0) };
    assert!(!arr.is_null());
    // SAFETY: The fixture retains the array allocated for these accesses.
    assert_eq!(unsafe { willow_array_len(arr) }, 3);
}

#[test]
fn array_unit_02_zero_length_array() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    // SAFETY: The constructor selects scalar word storage. This fixture uses the resulting
    // handle before any collection.
    unsafe {
        let arr = willow_array_new(0, 0);
        assert_eq!(willow_array_len(arr), 0);
    }
}

#[test]
fn array_unit_03_scalar_get_set_roundtrip() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    // SAFETY: Flag 0 selects untraced word storage.
    let arr = unsafe { willow_array_new(4, 0) };
    // SAFETY: The fixture retains the array and stores a word matching its element layout.
    // The fixture retains the array allocated for these accesses.
    unsafe {
        willow_array_set(arr, 0, 10);
        willow_array_set(arr, 1, -20);
        willow_array_set(arr, 3, 99);
        assert_eq!(willow_array_get(arr, 0), 10);
        assert_eq!(willow_array_get(arr, 1), -20);
    }
    // Slot 2 was never written — zero-initialized.
    // SAFETY: The fixture retains the array allocated for these accesses.
    unsafe {
        assert_eq!(willow_array_get(arr, 2), 0);
        assert_eq!(willow_array_get(arr, 3), 99);
    }
}

#[test]
fn array_unit_04_reference_elements_roundtrip() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    // Root the array as generated code would (Array is GC-managed): the
    // string allocation below can trigger a collection under GC stress.
    // SAFETY: Flag 1 allocates full-width reference slots.
    let mut arr = unsafe { willow_array_new(2, 1) };
    // SAFETY: The initialized slot stays at this address until its registration is
    // popped; collection may rewrite it there.
    unsafe { willow_push_root(&raw mut arr) };
    let s = willow_string_from_str("hello");
    // SAFETY: The destination is the live fixture array; the element word matches its
    // declared storage and tracing layout.
    unsafe { willow_array_set(arr, 0, s as i64) };
    // SAFETY: The fixture retains the array allocated for these accesses.
    let got = unsafe { willow_array_get(arr, 0) } as *mut u8;
    // SAFETY: The string ABI permits null or a live UTF-8 payload throughout this borrow.
    assert_eq!(unsafe { willow_string_as_str(got) }, "hello");
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(1) };
}

#[test]
fn array_unit_05_reference_elements_survive_collection_when_rooted() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    // SAFETY: Flag 1 allocates full-width reference slots.
    let mut arr = unsafe { willow_array_new(1, 1) };
    // Root the array slot so the collector can reach it.
    // SAFETY: The initialized slot stays at this address until its registration is
    // popped; collection may rewrite it there.
    unsafe { willow_push_root(&raw mut arr) };
    let s = willow_string_from_str("kept");
    // SAFETY: The destination is the live fixture array; the element word matches its
    // declared storage and tracing layout.
    unsafe { willow_array_set(arr, 0, s as i64) };
    willow_gc_collect();
    // SAFETY: The fixture retains the array allocated for these accesses.
    let got = unsafe { willow_array_get(arr, 0) } as *mut u8;
    assert!(
        !got.is_null(),
        "element string must survive GC via array trace"
    );
    // SAFETY: The string ABI permits null or a live UTF-8 payload throughout this borrow.
    assert_eq!(unsafe { willow_string_as_str(got) }, "kept");
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(1) };
}

#[test]
fn array_unit_06_large_reference_array_traces_all_elements() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    // More than 64 elements: exercises the trace function, not gc_ref_mask.
    let n = 100i64;
    // SAFETY: Flag 1 allocates full-width reference slots.
    let mut arr = unsafe { willow_array_new(n, 1) };
    // SAFETY: The initialized slot stays at this address until its registration is
    // popped; collection may rewrite it there.
    unsafe { willow_push_root(&raw mut arr) };
    for i in 0..n {
        let s = willow_string_from_str(&format!("e{i}"));
        // SAFETY: The destination is the live fixture array; the element word matches its
        // declared storage and tracing layout.
        unsafe { willow_array_set(arr, i, s as i64) };
    }
    willow_gc_collect();
    assert_eq!(
        // SAFETY: The string ABI permits null or a live UTF-8 payload throughout this borrow.
        unsafe { willow_string_as_str(willow_array_get(arr, 99) as *mut u8) },
        "e99"
    );
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(1) };
}

#[test]
fn array_unit_07_push_grows_and_reads() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    // SAFETY: Flag 0 selects untraced word storage.
    let arr = unsafe { willow_array_new(0, 0) };
    // SAFETY: The fixture retains the array allocated for these accesses.
    assert_eq!(unsafe { willow_array_len(arr) }, 0);
    for i in 0..10 {
        // SAFETY: The fixture retains the array and stores a word matching its element
        // layout.
        unsafe { willow_array_push(arr, i * 100) };
    }
    // SAFETY: The fixture retains the array allocated for these accesses.
    unsafe {
        assert_eq!(willow_array_len(arr), 10);
        assert_eq!(willow_array_get(arr, 0), 0);
        assert_eq!(willow_array_get(arr, 9), 900);
    }
}

#[test]
fn array_unit_08_pop_returns_last_and_shrinks() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    // SAFETY: The constructor selects scalar word storage. This fixture uses the resulting
    // handle before any collection.
    unsafe {
        let arr = willow_array_new(0, 0);
        willow_array_push(arr, 1);
        willow_array_push(arr, 2);
        willow_array_push(arr, 3);
        assert_eq!(willow_array_pop(arr), 3);
        assert_eq!(willow_array_pop(arr), 2);
        assert_eq!(willow_array_len(arr), 1);
        assert_eq!(willow_array_get(arr, 0), 1);
    }
}

#[test]
fn array_unit_09_pushed_reference_values_survive_gc_across_growth() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    // SAFETY: Flag 1 allocates full-width reference slots.
    let mut arr = unsafe { willow_array_new(0, 1) };
    // SAFETY: The initialized slot stays at this address until its registration is
    // popped; collection may rewrite it there.
    unsafe { willow_push_root(&raw mut arr) };
    // Push past several growth points; each push may reallocate the buffer.
    for i in 0..20 {
        let s = willow_string_from_str(&format!("v{i}"));
        // SAFETY: The destination is the live fixture array; the element word matches its
        // declared storage and tracing layout.
        unsafe { willow_array_push(arr, s as i64) };
    }
    willow_gc_collect();
    // SAFETY: The fixture retains the array allocated for these accesses.
    assert_eq!(unsafe { willow_array_len(arr) }, 20);
    assert_eq!(
        // SAFETY: The string ABI permits null or a live UTF-8 payload throughout this borrow.
        unsafe { willow_string_as_str(willow_array_get(arr, 0) as *mut u8) },
        "v0"
    );
    assert_eq!(
        // SAFETY: The string ABI permits null or a live UTF-8 payload throughout this borrow.
        unsafe { willow_string_as_str(willow_array_get(arr, 19) as *mut u8) },
        "v19"
    );
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(1) };
}

// Deterministic slot counts isolate tracing cost from allocation and GC timing.
// The traced prefix is the buffer's high-water mark, bounded by capacity;
// popped slots stay traced but hold null.
#[test]
fn array_trace_work_is_bounded_by_high_water_after_pop_and_regrowth() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    for capacity in [16, 256, 4096] {
        // SAFETY: Flag 1 allocates full-width reference slots.
        let mut arr = unsafe { willow_array_new(capacity, 1) };
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut arr) };
        let value = willow_string_from_str("retained");
        for index in 0..capacity {
            // SAFETY: The destination is the live fixture array; the element word matches
            // its declared storage and tracing layout.
            unsafe { willow_array_set(arr, index, value as i64) };
        }
        for _ in 3..capacity {
            // SAFETY: The fixture retains the array allocated for these accesses.
            assert_eq!(unsafe { willow_array_pop(arr) }, value as i64);
        }
        // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
        let buffer = unsafe { handle_buffer(arr) };
        for length in [3, 0, 1, 8, 16] {
            // SAFETY: The fixture retains the array allocated for these accesses.
            while unsafe { willow_array_len(arr) } > length {
                // SAFETY: The fixture retains the array allocated for these accesses.
                unsafe { willow_array_pop(arr) };
            }
            // SAFETY: The fixture retains the array allocated for these accesses.
            while unsafe { willow_array_len(arr) } < length {
                // SAFETY: The destination is the live fixture array; the element word
                // matches its declared storage and tracing layout.
                unsafe { willow_array_push(arr, value as i64) };
            }
            let mut slots = Vec::new();
            let mut children = Vec::new();
            // SAFETY: The live reference buffer and its initialized length meet the registered
            // array tracer's contract.
            unsafe {
                trace_array_ref(buffer, &mut slots);
                snapshot_array_ref(buffer, &mut children);
            }
            assert_eq!(slots.len(), capacity as usize, "capacity={capacity}");
            let (live, popped) = children.split_at(length as usize);
            assert_eq!(live, vec![value; length as usize]);
            assert!(popped.iter().all(|child| child.is_null()));
            println!(
                "capacity={capacity} length={length} trace_slots={} snapshot_children={}",
                slots.len(),
                children.len()
            );
            for (index, slot) in slots.into_iter().enumerate() {
                // SAFETY: The GC word-aligns this live buffer. The index and element width
                // select storage within its capacity.
                assert_eq!(slot, unsafe { buf_slot(buffer, index as i64).cast() });
            }
        }
        willow_gc_collect();
        assert_eq!(
            // SAFETY: The string ABI permits null or a live UTF-8 payload throughout this
            // borrow.
            unsafe { willow_string_as_str(willow_array_get(arr, 0) as *mut u8) },
            "retained"
        );
        // SAFETY: The removed shadow-stack entries belong to this operation and their
        // slot storage is still live.
        unsafe { willow_pop_roots(1) };
    }
}

#[test]
fn array_trace_preserves_captured_reference_buffer_after_growth() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    // SAFETY: Flag 1 allocates full-width reference slots.
    let mut arr = unsafe { willow_array_new(1, 1) };
    // SAFETY: The initialized slot stays at this address until its registration is
    // popped; collection may rewrite it there.
    unsafe { willow_push_root(&raw mut arr) };
    let value = willow_string_from_str("captured");
    // SAFETY: The destination is the live fixture array; the element word matches its
    // declared storage and tracing layout.
    unsafe { willow_array_set(arr, 0, value as i64) };
    // SAFETY: The index selects initialized storage in the current array; the returned
    // address is used while its buffer is live.
    let mut captured = unsafe { willow_array_reference_owner(arr, 0) };
    // SAFETY: The initialized slot stays at this address until its registration is
    // popped; collection may rewrite it there.
    unsafe { willow_push_root(&raw mut captured) };
    // SAFETY: The destination is the live fixture array; the element word matches its
    // declared storage and tracing layout.
    unsafe { willow_array_push(arr, value as i64) };
    // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
    assert_ne!(captured, unsafe { handle_buffer(arr) });
    // SAFETY: The fixture retains the array allocated for these accesses.
    unsafe {
        willow_array_pop(arr);
        willow_array_pop(arr);
    }
    willow_gc_collect();
    let mut children = Vec::new();
    // SAFETY: The live reference buffer and its initialized length meet the registered array
    // tracer's contract.
    unsafe { snapshot_array_ref(captured, &mut children) };
    assert_eq!(children.len(), 1);
    // SAFETY: The string ABI permits null or a live UTF-8 payload throughout this borrow.
    assert_eq!(unsafe { willow_string_as_str(children[0]) }, "captured");
    children.clear();
    // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
    unsafe { snapshot_array_ref(handle_buffer(arr), &mut children) };
    assert!(children.iter().all(|child| child.is_null()));
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(2) };
}

#[test]
fn array_snapshot_length_publication_during_push_pop() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    let mut arr = new_old_array_with_prefix(256, 1, 0);
    // SAFETY: The exclusive new buffer has no published elements. Poison its unused
    // capacity so the first append must never read a previous reference from that slot.
    unsafe {
        set_handle_word(arr, H_LEN, 0);
        std::ptr::write_bytes(
            element_slot(handle_buffer(arr), 0, 1),
            0xa5,
            256 * WORD as usize,
        );
    }
    // SAFETY: The initialized slot stays at this address until its registration is
    // popped; collection may rewrite it there.
    unsafe { willow_push_root(&raw mut arr) };
    let mut value = willow_string_from_str("published");
    // SAFETY: The initialized slot stays at this address until its registration is
    // popped; collection may rewrite it there.
    unsafe { willow_push_root(&raw mut value) };
    // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
    let buffer = unsafe { handle_buffer(arr) } as usize;
    let expected = value as usize;
    let start = std::sync::Barrier::new(2);
    // No allocations/collections while the reader borrows this buffer.
    std::thread::scope(|scope| {
        let reader = scope.spawn(crate::runtime::serving(|| {
            start.wait();
            let mut children = Vec::new();
            for _ in 0..4096 {
                children.clear();
                // SAFETY: The live reference buffer and its initialized length meet the
                // registered array tracer's contract.
                unsafe { snapshot_array_ref(buffer as *mut u8, &mut children) };
                assert!(children.len() <= 256);
                assert!(
                    children
                        .iter()
                        .all(|child| child.is_null() || *child as usize == expected)
                );
            }
        }));
        start.wait();
        for _ in 0..16 {
            for _ in 0..256 {
                // SAFETY: The destination is the live fixture array; the element word
                // matches its declared storage and tracing layout.
                unsafe { willow_array_push(arr, value as i64) };
            }
            for _ in 0..256 {
                // SAFETY: The fixture retains the array allocated for these accesses.
                unsafe { willow_array_pop(arr) };
            }
        }
        reader.join().unwrap();
    });
    // Pops clear slots but keep the high-water prefix.
    // SAFETY: The retained GC buffer begins with its aligned atomic length word.
    assert_eq!(unsafe { buffer_len(buffer as *mut u8) }, 256);
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(2) };
}

// Regression: pushing scalars while a collection runs during buffer growth
// must not root the scalar word as an object pointer (previously SIGSEGV'd
// under GC stress). Stress mode forces a collection on every allocation.
#[test]
fn array_unit_10_scalar_push_grow_under_gc_stress() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    // SAFETY: Flag 0 selects untraced word storage.
    let mut arr = unsafe { willow_array_new(0, 0) }; // scalar (non-reference) array
    // SAFETY: The initialized slot stays at this address until its registration is
    // popped; collection may rewrite it there.
    unsafe { willow_push_root(&raw mut arr) };
    // Guarded because the stress override is global to the test binary.
    let collections = crate::gc::willow_gc_major_collections();
    crate::gc::set_gc_stress_for_test(Some("alloc"));
    for i in 0..12 {
        // SAFETY: The fixture retains the array and stores a word matching its element
        // layout.
        unsafe { willow_array_push(arr, i * 7) }; // crosses several growth points
    }
    crate::gc::set_gc_stress_for_test(None);
    assert!(crate::gc::willow_gc_major_collections() > collections);
    // SAFETY: The fixture retains the array allocated for these accesses.
    unsafe {
        assert_eq!(willow_array_len(arr), 12);
        assert_eq!(willow_array_get(arr, 0), 0);
        assert_eq!(willow_array_get(arr, 11), 77);
    }
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(1) };
}

#[test]
fn array_copy_and_reference_growth_keep_temporary_roots_under_gc_stress() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    // SAFETY: Flag 1 allocates full-width reference slots.
    let mut arr = unsafe { willow_array_new(0, 1) };
    // SAFETY: The initialized slot stays at this address until its registration is
    // popped; collection may rewrite it there.
    unsafe { willow_push_root(&raw mut arr) };
    let depth = crate::gc::willow_root_depth();
    crate::gc::set_gc_stress_for_test(Some("alloc"));
    for i in 0..12 {
        let value = willow_string_from_str(&format!("temporary-{i}"));
        // SAFETY: The destination is the live fixture array; the element word matches its
        // declared storage and tracing layout.
        unsafe { willow_array_push(arr, value as i64) };
        assert_eq!(crate::gc::willow_root_depth(), depth);
    }
    // Leave source liveness to array_copy's own root during its allocations.
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(1) };
    // SAFETY: The fixture retains the array allocated for these accesses.
    let mut copy = unsafe { willow_array_copy(arr) };
    crate::gc::set_gc_stress_for_test(None);
    assert_eq!(crate::gc::willow_root_depth(), depth - 1);
    // SAFETY: The initialized slot stays at this address until its registration is
    // popped; collection may rewrite it there.
    unsafe { willow_push_root(&raw mut copy) };
    willow_gc_collect();
    // SAFETY: The fixture retains the array allocated for these accesses.
    assert_eq!(unsafe { willow_array_len(copy) }, 12);
    for i in 0..12 {
        assert_eq!(
            // SAFETY: The string ABI permits null or a live UTF-8 payload throughout this
            // borrow.
            unsafe { willow_string_as_str(willow_array_get(copy, i) as *mut u8) },
            format!("temporary-{i}")
        );
    }
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(1) };
}

fn interface_pair_for_test(text: &str, vtable: i64) -> *mut u8 {
    let mut object = willow_string_from_str(text);
    // SAFETY: The initialized slot stays at this address until its registration is
    // popped; collection may rewrite it there.
    unsafe { willow_push_root(&raw mut object) };
    // SAFETY: The constructor selects the matching payload layout and initializes its
    // fields before exposing it or reaching a GC point.
    let pair = unsafe { willow_alloc_with_layout(GcObjectKind::Enum, 0, 16, 1) };
    // SAFETY: The managed pair reserves two words at the GC allocator's word alignment.
    unsafe { store_pair(pair.cast(), object as i64, vtable, 1) };
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(1) };
    pair
}

#[test]
fn minor_contiguous_range_requires_the_builtin_trace_registration() {
    unsafe fn replacement(_: *mut u8, _: &mut Vec<*mut *mut u8>) {}
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    for count in [0, 1, 32, 10_000] {
        // SAFETY: Flag 1 allocates full-width reference slots.
        let mut array = unsafe { willow_array_new(count, 1) };
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut array) };
        // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
        let buffer = unsafe { handle_buffer(array) };
        let range =
                // SAFETY: The live reference buffer and its initialized length meet the registered
                // array tracer's contract.
                unsafe { minor_reference_range(ARRAY_REF_TYPE_ID, Some(trace_array_ref), buffer) }
                    .unwrap();
        // SAFETY: Every buffer contains the full header. With zero capacity
        // its end is one past the allocation and is only compared here.
        let start = unsafe { buffer.add(BUFFER_HEADER_WORDS * WORD_BYTES as usize) };
        assert_eq!(range.0, start.cast());
        assert_eq!(range.1, count as usize);
        assert!(
            // SAFETY: The live reference buffer and its initialized length meet the registered
            // array tracer's contract.
            unsafe { minor_reference_range(ARRAY_REF_TYPE_ID, Some(replacement), buffer) }
                .is_none()
        );
        // SAFETY: The live reference buffer and its initialized length meet the registered
        // array tracer's contract.
        assert!(unsafe { minor_reference_range(ARRAY_REF_TYPE_ID, None, buffer) }.is_none());
        // SAFETY: The live reference buffer and its initialized length meet the registered
        // array tracer's contract.
        assert!(unsafe { minor_reference_range(0, Some(trace_array_ref), buffer) }.is_none());
        // SAFETY: The removed shadow-stack entries belong to this operation and their
        // slot storage is still live.
        unsafe { willow_pop_roots(1) };
    }
}

#[test]
fn owned_pair_growth_transfers_only_unexposed_storage() {
    let _guard = isolated_runtime();
    for count in [4i64, 16, 1024] {
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        // SAFETY: Flag 1 allocates full-width reference slots.
        let mut arr = unsafe { willow_array_new(0, 1) };
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut arr) };
        for i in 0..count {
            let pair = interface_pair_for_test("private", i);
            // SAFETY: This is a fresh, unaliased two-word box with the reference array’s
            // declared pair layout.
            unsafe { willow_array_push_owned_pair(arr, pair as i64) };
        }
        // Private test inspection does not expose storage through the ABI.
        // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
        let first = unsafe { *buf_slot(handle_buffer(arr), 0) };
        let incoming = interface_pair_for_test("new", 99);
        let before = crate::gc::telemetry_heap_snapshot().0.allocation_count;
        // SAFETY: This is a fresh, unaliased two-word box with the reference array’s
        // declared pair layout.
        unsafe { willow_array_push_owned_pair(arr, incoming as i64) };
        assert_eq!(
            crate::gc::telemetry_heap_snapshot().0.allocation_count - before,
            1
        );
        // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
        assert_eq!(unsafe { *buf_slot(handle_buffer(arr), 0) }, first);
        for _ in count + 1..2 * count {
            let pair = interface_pair_for_test("private", 5);
            // SAFETY: This is a fresh, unaliased two-word box with the reference array’s
            // declared pair layout.
            unsafe { willow_array_push_owned_pair(arr, pair as i64) };
        }
        // SAFETY: The index selects initialized storage in the current array; the
        // returned address is used while its buffer is live.
        let mut captured = unsafe { willow_array_reference_owner(arr, 0) };
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut captured) };
        let incoming = interface_pair_for_test("new", 100);
        // SAFETY: This is a fresh, unaliased two-word box with the reference array’s
        // declared pair layout.
        unsafe { willow_array_push_owned_pair(arr, incoming as i64) };
        // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
        let fresh = unsafe { *buf_slot(handle_buffer(arr), 0) };
        // SAFETY: The GC word-aligns this live buffer. The index and element width select
        // storage within its capacity.
        let old = unsafe { *buf_slot(captured, 0) };
        assert_ne!(fresh, old);
        // SAFETY: The managed pair reserves two words at the GC allocator's word alignment.
        unsafe { store_pair(old as *mut i64, 0, 777, 1) };
        assert_eq!(
            // SAFETY: The string ABI permits null or a live UTF-8 payload throughout this
            // borrow.
            unsafe { willow_string_as_str(*(fresh as *const *mut u8)) },
            "private"
        );
        for _ in 2 * count + 1..4 * count {
            let pair = interface_pair_for_test("private", 5);
            // SAFETY: This is a fresh, unaliased two-word box with the reference array’s
            // declared pair layout.
            unsafe { willow_array_push_owned_pair(arr, pair as i64) };
        }
        let incoming = interface_pair_for_test("new", 101);
        // SAFETY: This is a fresh, unaliased two-word box with the reference array’s
        // declared pair layout.
        unsafe { willow_array_push_owned_pair(arr, incoming as i64) };
        // Capturing the obsolete buffer does not expose a later buffer.
        // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
        assert_eq!(unsafe { *buf_slot(handle_buffer(arr), 0) }, fresh);
        assert_eq!(
            // SAFETY: The GC word-aligns this live buffer. The index and element width select
            // storage within its capacity.
            unsafe { *((*buf_slot(captured, 0) as *const i64).add(1)) },
            777
        );
        willow_gc_collect();
        // SAFETY: The fixture retains the array allocated for these accesses.
        assert_eq!(unsafe { willow_array_len(arr) }, 4 * count + 1);
        // SAFETY: The removed shadow-stack entries belong to this operation and their
        // slot storage is still live.
        unsafe { willow_pop_roots(2) };
    }
}

#[test]
fn interface_pair_copies_use_tlab_and_preserve_moving_references() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    let _owner = crate::gc::RuntimeTlabOwner::enter();
    let mut source = interface_pair_for_test("retained", 1234);
    // SAFETY: The initialized slot stays at this address until its registration is
    // popped; collection may rewrite it there.
    unsafe { willow_push_root(&raw mut source) };
    for count in [1, 100, 10_000] {
        // SAFETY: Flag 1 allocates full-width reference slots.
        let mut array = unsafe { willow_array_new(count, 1) };
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut array) };
        for index in 0..count {
            // SAFETY: The managed pair reserves two words at the GC allocator's word
            // alignment.
            let pair = unsafe { copy_scalar_pair(source.cast()) };
            assert!(!pair.is_null());
            assert_ne!(pair, source);
            // Both slow refill and fast copies on a TLAB-owning thread
            // allocate young. The source object survives any refill GC.
            // SAFETY: The managed pair reserves two words at the GC allocator's word
            // alignment.
            let generation = unsafe { crate::gc::GcHeader::live_generation(pair) };
            assert_eq!(generation, willow_abi::gc_header::GENERATION_YOUNG);
            // SAFETY: The destination is the live fixture array; the element word matches
            // its declared storage and tracing layout.
            unsafe { willow_array_set(array, index, pair as i64) };
        }
        crate::gc::minor_collect_internal();
        for index in 0..count {
            // SAFETY: The fixture retains the array allocated for these accesses.
            let pair = unsafe { willow_array_get(array, index) } as *mut i64;
            // SAFETY: The managed pair reserves two words at the GC allocator's word
            // alignment.
            unsafe {
                assert_eq!(pair_ref_mask(pair), 1);
                assert_eq!(willow_string_as_str(pair.read() as *mut u8), "retained");
                assert_eq!(pair.add(1).read(), 1234);
            }
        }
        // SAFETY: The removed shadow-stack entries belong to this operation and their
        // slot storage is still live.
        unsafe { willow_pop_roots(1) };
    }
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(1) };
}

#[test]
fn interface_pair_copy_and_growth_preserve_tracing_and_independent_storage() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    for count in [1, 16, 64] {
        // SAFETY: Flag 1 allocates full-width reference slots.
        let mut arr = unsafe { willow_array_new(count, 1) };
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut arr) };
        for index in 0..count {
            let pair = interface_pair_for_test(&format!("object-{index}"), 1234);
            // SAFETY: The destination is the live fixture array; the element word matches
            // its declared storage and tracing layout.
            unsafe { willow_array_set(arr, index, pair as i64) };
        }
        crate::gc::set_gc_stress_for_test(Some("alloc"));
        // SAFETY: The live reference array holds zero or the initialized two-word boxes
        // allocated by this fixture.
        let mut copy = unsafe { willow_array_copy_scalar_pairs(arr) };
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut copy) };
        let incoming = interface_pair_for_test("new", 5678);
        // SAFETY: The incoming box and stored boxes have the same initialized two-word
        // layout in this reference array.
        unsafe { willow_array_push_scalar_pairs(arr, incoming as i64) };
        crate::gc::set_gc_stress_for_test(None);
        willow_gc_collect();
        for index in 0..count {
            // SAFETY: The fixture retains the array allocated for these accesses.
            let source = unsafe { willow_array_get(arr, index) } as *mut i64;
            // SAFETY: The fixture retains the array allocated for these accesses.
            let frozen = unsafe { willow_array_get(copy, index) } as *mut i64;
            assert_ne!(source, frozen);
            // SAFETY: The managed pair reserves two words at the GC allocator's word
            // alignment.
            unsafe {
                assert_eq!(pair_ref_mask(source), 1);
                assert_eq!(pair_ref_mask(frozen), 1);
                assert_eq!(
                    willow_string_as_str(source.read() as *mut u8),
                    format!("object-{index}")
                );
                assert_eq!(
                    willow_string_as_str(frozen.read() as *mut u8),
                    format!("object-{index}")
                );
                assert_eq!(frozen.add(1).read(), 1234);
                store_pair(source, 0, 9999, 1);
                assert_ne!(frozen.read(), 0);
                assert_eq!(frozen.add(1).read(), 1234);
            }
        }
        willow_gc_collect();
        // SAFETY: The fixture retains the array allocated for these accesses.
        let frozen = unsafe { willow_array_get(copy, 0) } as *mut i64;
        assert_eq!(
            // SAFETY: The string ABI permits null or a live UTF-8 payload throughout this
            // borrow.
            unsafe { willow_string_as_str(frozen.read() as *mut u8) },
            "object-0"
        );
        // SAFETY: The removed shadow-stack entries belong to this operation and their
        // slot storage is still live.
        unsafe { willow_pop_roots(2) };
    }
}

#[test]
fn interface_pair_pop_reuse_clears_edges_and_preserves_storage() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    // SAFETY: Flag 1 allocates full-width reference slots.
    let mut arr = unsafe { willow_array_new(1, 1) };
    // SAFETY: The initialized slot stays at this address until its registration is
    // popped; collection may rewrite it there.
    unsafe { willow_push_root(&raw mut arr) };
    let pair = interface_pair_for_test("first", 1234);
    // SAFETY: The destination is the live fixture array; the element word matches its
    // declared storage and tracing layout.
    unsafe { willow_array_set(arr, 0, pair as i64) };
    willow_gc_collect();
    // SAFETY: The fixture retains the array allocated for these accesses.
    let mut retained = unsafe { willow_array_get(arr, 0) } as *mut u8;
    // SAFETY: The initialized slot stays at this address until its registration is
    // popped; collection may rewrite it there.
    unsafe { willow_push_root(&raw mut retained) };
    let mut out = [0i64; 2];
    let before = crate::gc::telemetry_heap_snapshot().0.allocation_count;
    // SAFETY: The last element is an initialized two-word pair; out provides two disjoint
    // writable i64 words.
    unsafe { willow_array_pop_scalar_pair_into(arr, out.as_mut_ptr()) };
    assert_eq!(
        crate::gc::telemetry_heap_snapshot().0.allocation_count,
        before
    );
    assert_eq!(out[1], 1234);
    // SAFETY: The string ABI permits null or a live UTF-8 payload throughout this borrow.
    assert_eq!(unsafe { willow_string_as_str(out[0] as *mut u8) }, "first");
    // SAFETY: The managed pair reserves two words at the GC allocator's word alignment.
    unsafe {
        assert_eq!(pair_ref_mask(retained.cast()), 1);
        assert_eq!(
            [
                retained.cast::<i64>().read(),
                retained.cast::<i64>().add(1).read()
            ],
            [0, 0]
        );
    }
    let incoming = interface_pair_for_test("replacement", 5678);
    let before = crate::gc::telemetry_heap_snapshot().0.allocation_count;
    // SAFETY: The incoming box and stored boxes have the same initialized two-word layout
    // in this reference array.
    unsafe { willow_array_push_scalar_pairs(arr, incoming as i64) };
    assert_eq!(
        crate::gc::telemetry_heap_snapshot().0.allocation_count,
        before
    );
    // SAFETY: The fixture retains the array allocated for these accesses.
    assert_eq!(unsafe { willow_array_get(arr, 0) }, retained as i64);
    willow_gc_collect();
    // SAFETY: The managed pair reserves two words at the GC allocator's word alignment.
    unsafe {
        let words = retained.cast::<i64>();
        assert_eq!(pair_ref_mask(words), 1);
        assert_eq!(willow_string_as_str(words.read() as *mut u8), "replacement");
        assert_eq!(words.add(1).read(), 5678);
    }
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(2) };
}

#[test]
fn scalar_pair_freeze_copies_boxes_and_survives_gc_stress() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    // SAFETY: Flag 1 allocates full-width reference slots.
    let mut arr = unsafe { willow_array_new(4, 1) };
    // SAFETY: The initialized slot stays at this address until its registration is
    // popped; collection may rewrite it there.
    unsafe { willow_push_root(&raw mut arr) };
    let words = [(0, 0), (1, i64::MIN), (0, f64::NAN.to_bits() as i64)];
    for (index, &(tag, payload)) in words.iter().enumerate() {
        // SAFETY: The constructor selects the matching payload layout and initializes its
        // fields before exposing it or reaching a GC point.
        let pair = unsafe { willow_alloc_with_layout(GcObjectKind::Enum, 0, 16, 0) };
        // SAFETY: The managed pair reserves two words at the GC allocator's word alignment.
        unsafe {
            (pair as *mut i64).write(tag);
            (pair as *mut i64).add(1).write(payload);
        }
        // SAFETY: The destination is the live fixture array; the element word matches its
        // declared storage and tracing layout.
        unsafe { willow_array_set(arr, index as i64, pair as i64) };
    }
    let depth = crate::gc::willow_root_depth();
    crate::gc::set_gc_stress_for_test(Some("alloc"));
    // SAFETY: The live reference array holds zero or the initialized two-word boxes
    // allocated by this fixture.
    let mut copy = unsafe { willow_array_copy_scalar_pairs(arr) };
    crate::gc::set_gc_stress_for_test(None);
    assert_eq!(crate::gc::willow_root_depth(), depth);
    // SAFETY: The initialized slot stays at this address until its registration is
    // popped; collection may rewrite it there.
    unsafe { willow_push_root(&raw mut copy) };
    willow_gc_collect();
    // SAFETY: The fixture retains the array allocated for these accesses.
    assert_eq!(unsafe { willow_array_get(copy, 3) }, 0);
    for (index, &(tag, payload)) in words.iter().enumerate() {
        // SAFETY: The fixture retains the array allocated for these accesses.
        let source = unsafe { willow_array_get(arr, index as i64) } as *mut i64;
        // SAFETY: The fixture retains the array allocated for these accesses.
        let frozen = unsafe { willow_array_get(copy, index as i64) } as *const i64;
        assert_ne!(source as *const i64, frozen);
        // SAFETY: The managed pair reserves two words at the GC allocator's word alignment.
        unsafe {
            source.write(99);
            source.add(1).write(123);
            assert_eq!(frozen.read(), tag);
            assert_eq!(frozen.add(1).read(), payload);
        }
    }
    // SAFETY: The removed shadow-stack entries belong to this operation and their slot
    // storage is still live.
    unsafe { willow_pop_roots(2) };
}

#[test]
fn scalar_pair_growth_copies_each_element_once_and_preserves_old_buffer() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    for count in [1, 16, 128] {
        // SAFETY: Flag 1 allocates full-width reference slots.
        let mut arr = unsafe { willow_array_new(count, 1) };
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut arr) };
        for index in 0..count {
            // SAFETY: The constructor selects the matching payload layout and initializes
            // its fields before exposing it or reaching a GC point.
            let pair = unsafe { willow_alloc_with_layout(GcObjectKind::Enum, 0, 16, 0) };
            // SAFETY: The managed pair reserves two words at the GC allocator's word
            // alignment.
            unsafe {
                pair.cast::<i64>().write(index % 2);
                pair.cast::<i64>().add(1).write(i64::MIN + index);
            }
            // SAFETY: The destination is the live fixture array; the element word matches
            // its declared storage and tracing layout.
            unsafe { willow_array_set(arr, index, pair as i64) };
        }
        // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
        let mut old_buffer = unsafe { handle_buffer(arr) };
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut old_buffer) };
        // SAFETY: The constructor selects the matching payload layout and initializes its
        // fields before exposing it or reaching a GC point.
        let pushed = unsafe { willow_alloc_with_layout(GcObjectKind::Enum, 0, 16, 0) };
        // SAFETY: The managed pair reserves two words at the GC allocator's word alignment.
        unsafe { pushed.cast::<i64>().add(1).write(777) };
        let depth = crate::gc::willow_root_depth();
        let before = crate::gc::telemetry_heap_snapshot().0.allocation_count;
        crate::gc::set_gc_stress_for_test(Some("alloc"));
        // SAFETY: The incoming box and stored boxes have the same initialized two-word
        // layout in this reference array.
        unsafe { willow_array_push_scalar_pairs(arr, pushed as i64) };
        crate::gc::set_gc_stress_for_test(None);
        let allocations = crate::gc::telemetry_heap_snapshot().0.allocation_count - before;
        // One new buffer and exactly one box per live copied element.
        assert_eq!(allocations, count as u64 + 1);
        eprintln!("pair-growth count={count} allocations={allocations}");
        assert_eq!(crate::gc::willow_root_depth(), depth);
        willow_gc_collect();
        // SAFETY: The fixture retains the array allocated for these accesses.
        assert_eq!(unsafe { willow_array_len(arr) }, count + 1);
        // SAFETY: The retained GC buffer begins with its aligned atomic length word.
        assert_eq!(unsafe { buffer_len(old_buffer) }, count);
        let mut unique = std::collections::HashSet::new();
        for index in 0..count {
            // SAFETY: The GC word-aligns this live buffer. The index and element width select
            // storage within its capacity.
            let old_pair = unsafe { *buf_slot(old_buffer, index) } as *mut i64;
            // SAFETY: The fixture retains the array allocated for these accesses.
            let new_pair = unsafe { willow_array_get(arr, index) } as *const i64;
            assert_ne!(old_pair as *const i64, new_pair);
            assert!(unique.insert(new_pair));
            // SAFETY: The managed pair reserves two words at the GC allocator's word
            // alignment.
            unsafe {
                assert_eq!(new_pair.read(), index % 2);
                assert_eq!(new_pair.add(1).read(), i64::MIN + index);
                old_pair.add(1).write(123);
                assert_eq!(new_pair.add(1).read(), i64::MIN + index);
            }
        }
        assert_eq!(unique.len(), count as usize);
        assert_eq!(
            // SAFETY: The test inserted a two-word GC pair at this index. Its second word is
            // aligned and initialized.
            unsafe { (willow_array_get(arr, count) as *const i64).add(1).read() },
            777
        );
        // SAFETY: The removed shadow-stack entries belong to this operation and their
        // slot storage is still live.
        unsafe { willow_pop_roots(2) };
    }
}

#[test]
fn scalar_pair_pop_reuse_preserves_storage_and_tracing() {
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    for count in [1, 16, 128] {
        // SAFETY: Flag 1 allocates full-width reference slots.
        let mut arr = unsafe { willow_array_new(count, 1) };
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut arr) };
        for index in 0..count {
            // SAFETY: The constructor selects the matching payload layout and initializes
            // its fields before exposing it or reaching a GC point.
            let pair = unsafe { willow_alloc_with_layout(GcObjectKind::Enum, 0, 16, 0) };
            // SAFETY: The managed pair reserves two words at the GC allocator's word
            // alignment.
            unsafe {
                pair.cast::<i64>().write(index % 2);
                pair.cast::<i64>().add(1).write(i64::MIN + index);
            }
            // SAFETY: The destination is the live fixture array; the element word matches
            // its declared storage and tracing layout.
            unsafe { willow_array_set(arr, index, pair as i64) };
        }
        // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
        let mut owner = unsafe { handle_buffer(arr) };
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut owner) };
        let depth = crate::gc::willow_root_depth();
        let before = crate::gc::telemetry_heap_snapshot().0.allocation_count;
        for index in (0..count).rev() {
            let mut out = [-1; 2];
            // SAFETY: The last element is an initialized two-word pair; out provides two
            // disjoint writable i64 words.
            unsafe { willow_array_pop_scalar_pair_into(arr, out.as_mut_ptr()) };
            assert_eq!(out, [index % 2, i64::MIN + index]);
            // SAFETY: The GC word-aligns this live buffer. The index and element width select
            // storage within its capacity.
            let pair = unsafe { *buf_slot(owner, index) } as *const i64;
            assert!(!pair.is_null());
            // SAFETY: The managed pair reserves two words at the GC allocator's word
            // alignment.
            assert_eq!(unsafe { [pair.read(), pair.add(1).read()] }, [0, 0]);
        }
        assert_eq!(
            crate::gc::telemetry_heap_snapshot().0.allocation_count,
            before
        );
        // SAFETY: The fixture retains the array allocated for these accesses.
        assert_eq!(unsafe { willow_array_len(arr) }, 0);
        // SAFETY: The retained GC buffer begins with its aligned atomic length word.
        assert_eq!(unsafe { buffer_len(owner) }, count);
        let mut slots = Vec::new();
        // SAFETY: The live reference buffer and its initialized length meet the registered
        // array tracer's contract.
        unsafe { trace_array_ref(owner, &mut slots) };
        assert_eq!(slots.len(), count as usize);
        willow_gc_collect();
        crate::gc::set_gc_stress_for_test(Some("alloc"));
        for index in 0..count {
            // SAFETY: The constructor selects the matching payload layout and initializes
            // its fields before exposing it or reaching a GC point.
            let incoming = unsafe { willow_alloc_with_layout(GcObjectKind::Enum, 0, 16, 0) };
            // SAFETY: The managed pair reserves two words at the GC allocator's word
            // alignment.
            unsafe { incoming.cast::<i64>().add(1).write(index + 99) };
            // Read the old identity only after allocation, which may move it.
            // SAFETY: The GC word-aligns this live buffer. The index and element width select
            // storage within its capacity.
            let old_pair = unsafe { *buf_slot(owner, index) } as *mut i64;
            let before = crate::gc::telemetry_heap_snapshot().0.allocation_count;
            // SAFETY: The incoming box and stored boxes have the same initialized two-
            // word layout in this reference array.
            unsafe { willow_array_push_scalar_pairs(arr, incoming as i64) };
            assert_eq!(
                crate::gc::telemetry_heap_snapshot().0.allocation_count,
                before
            );
            // SAFETY: The fixture retains the array allocated for these accesses.
            assert_eq!(unsafe { willow_array_get(arr, index) }, old_pair as i64);
            // SAFETY: The managed pair reserves two words at the GC allocator's word
            // alignment.
            unsafe {
                assert_eq!(old_pair.add(1).read(), index + 99);
                old_pair.add(1).write(777);
            }
            assert_eq!(
                // SAFETY: The test inserted a two-word GC pair at this index. Its second word
                // is aligned and initialized.
                unsafe { (willow_array_get(arr, index) as *const i64).add(1).read() },
                777
            );
            // SAFETY: The retained GC buffer begins with its aligned atomic length word.
            assert_eq!(unsafe { buffer_len(owner) }, count);
        }
        crate::gc::set_gc_stress_for_test(None);
        assert_eq!(crate::gc::willow_root_depth(), depth);
        eprintln!(
            "pair-pop-reuse count={count} retained-slots={} pop-allocations=0 reuse-runtime-allocations=0",
            slots.len()
        );
        // SAFETY: The removed shadow-stack entries belong to this operation and their
        // slot storage is still live.
        unsafe { willow_pop_roots(2) };
    }
}

#[test]
fn scalar_pair_pop_errors_initialize_output_without_losing_roots() {
    use crate::panic_context::*;
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    let previous = replace_current_context(Some(std::sync::Arc::new(PanicContext::new(905))));
    let depth = crate::gc::willow_root_depth();
    // SAFETY: Flag 1 allocates full-width reference slots.
    let empty = unsafe { willow_array_new(0, 1) };
    for (arr, message) in [
        (empty, "cannot pop from an empty array"),
        (std::ptr::null_mut(), "cannot pop from a null array"),
    ] {
        let mut out = [-11, -1, -1, -22];
        // SAFETY: arr is null or the empty reference array; out provides two aligned, disjoint output
        // words beginning at index one, including on both error paths.
        unsafe { willow_array_pop_scalar_pair_into(arr, out[1..3].as_mut_ptr()) };
        assert_eq!(out, [-11, 0, 0, -22]);
        assert_eq!(crate::gc::willow_root_depth(), depth);
        assert_eq!(willow_panic_depth(), 1);
        willow_panic_enter_defer();
        let info = willow_panic_recover();
        willow_panic_leave_defer();
        // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
        assert_eq!(unsafe { panic_info_message(info) }, message);
        willow_panic_release_recovered(info);
    }
    replace_current_context(previous);
}

#[test]
fn scalar_pair_freeze_null_preserves_root_depth_and_raises() {
    use crate::panic_context::*;
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    let previous = replace_current_context(Some(std::sync::Arc::new(PanicContext::new(904))));
    let depth = crate::gc::willow_root_depth();
    // SAFETY: A null array is accepted by this error path.
    assert!(unsafe { willow_array_copy_scalar_pairs(std::ptr::null_mut()) }.is_null());
    assert_eq!(crate::gc::willow_root_depth(), depth);
    assert_eq!(willow_panic_depth(), 1);
    willow_panic_enter_defer();
    let info = willow_panic_recover();
    willow_panic_leave_defer();
    assert_eq!(
        // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
        unsafe { panic_info_message(info) },
        "cannot freeze a null array"
    );
    willow_panic_release_recovered(info);
    replace_current_context(previous);
}

#[test]
fn array_len_raises_for_null_and_negative_lengths() {
    use crate::panic_context::*;
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    let previous = replace_current_context(Some(std::sync::Arc::new(PanicContext::new(906))));
    // SAFETY: Flag 0 selects untraced word storage.
    let arr = crate::gc::GcRootHandle::new(unsafe { willow_array_new(2, 0) });
    // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
    unsafe { set_handle_word(arr.load(), H_LEN, -3) };
    for (null, message) in [
        (true, "cannot take the length of a null array"),
        (false, "malformed array: negative length -3"),
    ] {
        let target = if null {
            std::ptr::null_mut()
        } else {
            arr.load()
        };
        // SAFETY: The operand is null or the allocated handle with an initialized length
        // word.
        assert_eq!(unsafe { willow_array_len(target) }, 0);
        assert_eq!(willow_panic_depth(), 1);
        willow_panic_enter_defer();
        let info = willow_panic_recover();
        willow_panic_leave_defer();
        // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
        assert_eq!(unsafe { panic_info_message(info) }, message);
        willow_panic_release_recovered(info);
    }
    // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
    unsafe { set_handle_word(arr.load(), H_LEN, 2) };
    // SAFETY: The operand is null or the allocated handle with an initialized length
    // word.
    assert_eq!(unsafe { willow_array_len(arr.load()) }, 2);
    assert_eq!(willow_panic_depth(), 0);
    replace_current_context(previous);
}

#[test]
fn array_null_push_preserves_error_and_root_depth() {
    use crate::panic_context::*;
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    let previous = replace_current_context(Some(std::sync::Arc::new(PanicContext::new(903))));
    let depth = crate::gc::willow_root_depth();
    // SAFETY: A null array is accepted by this error path.
    unsafe { willow_array_push(std::ptr::null_mut(), 42) };
    assert_eq!(crate::gc::willow_root_depth(), depth);
    assert_eq!(willow_panic_depth(), 1);
    willow_panic_enter_defer();
    let info = willow_panic_recover();
    willow_panic_leave_defer();
    assert_eq!(
        // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
        unsafe { panic_info_message(info) },
        "cannot push to a null array"
    );
    willow_panic_release_recovered(info);
    replace_current_context(previous);
}

// Synthetic handle lengths force checked overflow without huge allocations.
// The real buffer retains its valid logical length for GC tracing throughout.
#[test]
fn array_allocation_overflow_preserves_state_and_roots() {
    use crate::panic_context::*;
    let _guard = isolated_runtime();
    // SAFETY: The test controls its isolated runtime at this reset boundary; no other
    // mutator or subsequent access relies on the discarded heap.
    unsafe { willow_gc_init() };
    let previous = replace_current_context(Some(std::sync::Arc::new(PanicContext::new(902))));
    for (is_ref, nonnull_value) in [(false, false), (true, false), (true, true)] {
        // SAFETY: The fixture selects only word-sized scalar or reference storage.
        let mut arr = unsafe { willow_array_new(1, i64::from(is_ref)) };
        // SAFETY: The initialized slot stays at this address until its registration is
        // popped; collection may rewrite it there.
        unsafe { willow_push_root(&raw mut arr) };
        let value = if nonnull_value {
            willow_string_from_str("rooted") as i64
        } else {
            0
        };
        // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
        let buffer = unsafe { handle_buffer(arr) };
        // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
        unsafe {
            set_handle_word(arr, H_LEN, i64::MAX);
            set_handle_word(arr, H_CAP, i64::MAX);
        }
        let depth = crate::gc::willow_root_depth();
        // SAFETY: The live handle has an overflowing requested capacity, rejected before
        // any element access. Its real buffer remains initialized.
        unsafe { willow_array_push(arr, value) };
        assert_eq!(crate::gc::willow_root_depth(), depth);
        assert_eq!(willow_panic_depth(), 1);
        // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
        assert_eq!(unsafe { handle_buffer(arr) }, buffer);
        // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
        assert_eq!(unsafe { handle_word(arr, H_LEN) }, i64::MAX);
        // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
        assert_eq!(unsafe { handle_word(arr, H_CAP) }, i64::MAX);
        willow_panic_enter_defer();
        let info = willow_panic_recover();
        willow_panic_leave_defer();
        // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
        assert!(unsafe { panic_info_message(info) }.starts_with("array capacity too large:"));
        willow_panic_release_recovered(info);

        // SAFETY: The live handle has an overflowing requested capacity, rejected before
        // any element access. Its real buffer remains initialized.
        assert!(unsafe { willow_array_copy(arr) }.is_null());
        assert_eq!(crate::gc::willow_root_depth(), depth);
        assert_eq!(willow_panic_depth(), 1);
        willow_panic_enter_defer();
        let info = willow_panic_recover();
        willow_panic_leave_defer();
        // SAFETY: The retained PanicInfo keeps its initialized fields live through this read.
        assert!(unsafe { panic_info_message(info) }.starts_with("array capacity too large:"));
        willow_panic_release_recovered(info);
        // SAFETY: The live handle owns its buffer and the ABI fixes these word offsets.
        unsafe {
            set_handle_word(arr, H_LEN, 1);
            set_handle_word(arr, H_CAP, 1);
        }
        // SAFETY: The fixture retains the array allocated for these accesses.
        assert_eq!(unsafe { willow_array_get(arr, 0) }, 0);
        // SAFETY: The removed shadow-stack entries belong to this operation and their
        // slot storage is still live.
        unsafe { willow_pop_roots(1) };
    }
    replace_current_context(previous);
}
