use std::io::{self, Write};

use crate::math::format_f64_shortest;
use crate::string::willow_string_as_str;

pub fn bool_text(value: u8) -> &'static str {
    if value != 0 { "true" } else { "false" }
}

pub(crate) fn write_stdout<'a>(text: impl Into<std::borrow::Cow<'a, str>>) {
    // A stalled pipe must not stall collections, and a waiting caller's managed
    // string may move or die, so the wait owns a native copy of the bytes.
    let text = text.into().into_owned();
    if let Some(result) = crate::blocking::run_stdout_call(move || write_stdout_direct(&text)) {
        result.expect("failed to write Willow stdout");
    }
}

fn write_stdout_direct(text: &str) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    stdout.write_all(text.as_bytes())?;
    stdout.flush()
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_print_i64(value: i64) {
    write_stdout(value.to_string());
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_println_i64(value: i64) {
    write_stdout(format!("{value}\n"));
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_print_bool(value: u8) {
    write_stdout(bool_text(value));
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_println_bool(value: u8) {
    write_stdout(format!("{}\n", bool_text(value)));
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_print_f64(value: f64) {
    write_stdout(format_f64_shortest(value));
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_println_f64(value: f64) {
    write_stdout(format!("{}\n", format_f64_shortest(value)));
}

/// Print a WillowString (GC-managed heap object: len at offset 0, bytes at offset 8).
///
/// # Safety
/// Each non-null string argument must point to a live, aligned Willow String with its
/// initialized length and UTF-8 payload. Keep the bytes stable and immutable through the
/// borrow.
///
/// ```compile_fail,E0133
/// willow_runtime::print::willow_print_string(std::ptr::null());
/// ```
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_print_string(value: *const u8) {
    // SAFETY: The string ABI permits null or a live UTF-8 payload throughout this borrow.
    let s = unsafe { willow_string_as_str(value) };
    write_stdout(s);
}

/// Print a WillowString followed by a newline.
///
/// # Safety
/// Each non-null string argument must point to a live, aligned Willow String with its
/// initialized length and UTF-8 payload. Keep the bytes stable and immutable through the
/// borrow.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_println_string(value: *const u8) {
    // SAFETY: The string ABI permits null or a live UTF-8 payload throughout this borrow.
    let s = unsafe { willow_string_as_str(value) };
    write_stdout(format!("{s}\n"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_output_one_native_allocation_for_all_scalar_counts() {
        use crate::scheduler::scaling_measurements::counting_allocator as counter;
        use willow_abi::output;
        for count in [1, 8, 64, 1024] {
            let parts: Vec<_> = (0..count)
                .map(|index| match index % 5 {
                    0 => [output::I64, i64::MIN as u64],
                    1 => [output::U64, u64::MAX],
                    2 => [output::F64, (-0.0_f64).to_bits()],
                    3 => [output::CHAR, u64::from('界')],
                    _ => [output::BOOL, 1],
                })
                .collect();
            let before = counter::thread_allocations();
            // SAFETY: All descriptors contain scalar values, with no pointers.
            let text = unsafe { format_output_values(&parts, true) };
            let allocations = counter::thread_allocations() - before;
            assert_eq!(allocations, 1, "count={count}");
            assert!(text.ends_with('\n'));
            assert_eq!(text.bytes().filter(|b| *b == b' ').count(), count - 1);
            eprintln!("arguments={count} native_format_allocations={allocations}");
        }
    }

    #[test]
    fn multi_output_float_display_matches_single_value() {
        use willow_abi::output;
        for value in [
            0.0_f64,
            -0.0,
            2.0,
            -2.0,
            1.25,
            1e-6,
            1e-7,
            1e20,
            1e21,
            f64::MIN,
            f64::MAX,
            f64::MIN_POSITIVE,
            f64::from_bits(1),
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            // SAFETY: This is one scalar float descriptor.
            let actual = unsafe { format_output_values(&[[output::F64, value.to_bits()]], true) };
            assert_eq!(actual, format!("{}\n", format_f64_shortest(value)));
        }
    }

    #[test]
    fn multi_output_zero_values() {
        // SAFETY: Empty descriptor slices contain no pointers.
        unsafe {
            assert_eq!(format_output_values(&[], false), "");
            assert_eq!(format_output_values(&[], true), "\n");
        }
    }

    #[test]
    fn print_unit_01_bool_zero_is_false() {
        assert_eq!(bool_text(0), "false");
    }

    #[test]
    fn print_unit_02_bool_nonzero_is_true() {
        assert_eq!(bool_text(2), "true");
    }

    #[test]
    fn print_unit_03_null_string_is_empty() {
        // SAFETY: The string ABI permits null or a live UTF-8 payload throughout this borrow.
        let s = unsafe { willow_string_as_str(std::ptr::null()) };
        assert_eq!(s, "");
    }

    #[test]
    fn print_unit_04_willow_string_roundtrip() {
        use crate::gc::{isolated_runtime, willow_gc_init};
        use crate::string::willow_string_from_str;
        let _guard = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };

        let ptr = willow_string_from_str("hello");
        // SAFETY: The string ABI permits null or a live UTF-8 payload throughout this borrow.
        let s = unsafe { willow_string_as_str(ptr) };
        assert_eq!(s, "hello");
    }
}

/// Unsigned words and Unicode scalars use the same I/O boundary as other scalars.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_print_scalar(value: i64, kind: i64, newline: u8) {
    let mut text = if kind == 0 {
        char::from_u32(value as u32)
            .expect("validated Unicode scalar")
            .to_string()
    } else {
        (value as u64).to_string()
    };
    if newline != 0 {
        text.push('\n');
    }
    write_stdout(text);
}

/// Print a sequence in a single output transaction, with one ASCII space between
/// values. Native formatting finishes before blocking, so no managed pointer
/// escapes into the output worker and no per-scalar String is allocated.
///
/// # Safety
/// `parts` points to `count` initialized `[kind, bits]` descriptors as specified
/// by `willow_abi::output`, or may be null when count is zero. String descriptors
/// point to live, stable Willow strings. The descriptor storage and strings must
/// remain valid until all formatting has finished (before the blocking region).
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_print_values(parts: *const [u64; 2], count: i64, flags: u8) {
    let count = usize::try_from(count).expect("nonnegative output count");
    let parts = if count == 0 {
        &[]
    } else {
        // SAFETY: The caller supplies count live, initialized descriptors.
        unsafe { std::slice::from_raw_parts(parts, count) }
    };
    // SAFETY: All string descriptors are stable until formatting finishes.
    let text = unsafe { format_output_values(parts, flags & willow_abi::output::NEWLINE != 0) };
    if flags & willow_abi::output::STDERR != 0 {
        if let Some(result) = crate::blocking::run_stdout_call(move || {
            let mut stderr = io::stderr().lock();
            stderr.write_all(text.as_bytes())?;
            stderr.flush()
        }) {
            result.expect("failed to write Willow stderr");
        }
    } else {
        write_stdout(text);
    }
}

unsafe fn format_output_values(parts: &[[u64; 2]], newline: bool) -> String {
    use std::fmt::Write;
    use willow_abi::output;
    // 32 bytes bounds every scalar's display. Strings contribute their exact
    // length. One reservation avoids growth and per-argument temporaries.
    let capacity = parts
        .iter()
        .fold(usize::from(newline), |size, [kind, bits]| {
            let len = if *kind == output::STRING {
                // SAFETY: The caller guarantees a live stable String descriptor.
                unsafe { willow_string_as_str(*bits as *const u8) }.len()
            } else {
                32
            };
            size.checked_add(len)
                .and_then(|size| size.checked_add(1))
                .expect("output size")
        });
    let mut text = String::with_capacity(capacity);
    for (index, &[kind, bits]) in parts.iter().enumerate() {
        if index != 0 {
            text.push(' ');
        }
        match kind {
            output::I64 => write!(&mut text, "{}", bits as i64).expect("String write"),
            output::U64 => write!(&mut text, "{bits}").expect("String write"),
            output::CHAR => text.push(char::from_u32(bits as u32).expect("Unicode scalar")),
            output::BOOL => text.push_str(bool_text(bits as u8)),
            output::F64 => crate::math::write_f64_shortest(&mut text, f64::from_bits(bits))
                .expect("String write"),
            output::STRING => {
                // SAFETY: The caller guarantees a live stable String descriptor.
                text.push_str(unsafe { willow_string_as_str(bits as *const u8) });
            }
            _ => unreachable!("validated output descriptor kind"),
        }
    }
    if newline {
        text.push('\n');
    }
    text
}
