use std::ffi::{CStr, c_char};

use crate::gc::alloc_enum_variant_from_generated;
use crate::string::willow_string_as_str;

const RESULT_OK_TAG: i64 = 0;
const RESULT_ERR_TAG: i64 = 1;
const PARSE_INVALID_TAG: i64 = 0;

/// Default f64 display (`to_string`, `print`, `println`, array display).
///
/// - Digits are the shortest decimal that parses back to the same bits.
/// - Magnitudes in `1e-6 <= |x| < 1e21` print in fixed notation (`0.000001`,
///   `123.5`, `100000000000000000000.0`); smaller or larger values print as
///   `d.ddde<exp>` (`5.3622168208462125e-20`, `1e21`, `5e-324`). The exponent
///   has no `+`, so every finite output is also a valid Willow `f64` literal.
/// - Integral fixed-notation values retain `.0`, including signed zeros (`0.0`
///   and `-0.0`); exponent notation already distinguishes floating-point values.
/// - Non-finite values print as `NaN`, `Infinity` and `-Infinity`.
///
/// `f64::parse` accepts every output, preserving the sign bit. Explicit
/// precision formatting uses its own rules.
pub fn format_f64_shortest(value: f64) -> String {
    let mut out = String::with_capacity(32);
    write_f64_shortest(&mut out, value).expect("String formatting cannot fail");
    out
}

/// Write default float display without allocating an intermediate String.
pub(crate) fn write_f64_shortest(out: &mut impl std::fmt::Write, value: f64) -> std::fmt::Result {
    if value.is_nan() {
        return out.write_str("NaN");
    }
    if value == f64::INFINITY {
        return out.write_str("Infinity");
    }
    if value == f64::NEG_INFINITY {
        return out.write_str("-Infinity");
    }
    let mut sci = SciText::default();
    // `{:e}` writes the shortest round-trip digits as `-d.ddde<exp>`.
    std::fmt::write(&mut sci, format_args!("{value:e}")).expect("f64 exponent text fits");
    let text = sci.as_str();
    let (mantissa, exp) = text.split_once('e').expect("exponent form");
    let exp: i32 = exp.parse().expect("decimal exponent");
    if !(FIXED_MIN_EXP..=FIXED_MAX_EXP).contains(&exp) {
        return out.write_str(text);
    }
    let (negative, mantissa) = match mantissa.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, mantissa),
    };
    let (lead, rest) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if negative {
        out.write_char('-')?;
    }
    if exp < 0 {
        out.write_str("0.")?;
        for _ in 0..(-exp - 1) {
            out.write_char('0')?;
        }
        out.write_str(lead)?;
        out.write_str(rest)?;
    } else {
        let point = exp as usize;
        out.write_str(lead)?;
        if rest.len() <= point {
            out.write_str(rest)?;
            for _ in 0..point - rest.len() {
                out.write_char('0')?;
            }
            out.write_str(".0")?;
        } else {
            out.write_str(&rest[..point])?;
            out.write_char('.')?;
            out.write_str(&rest[point..])?;
        }
    }
    Ok(())
}

/// Smallest and largest decimal exponents printed in fixed notation.
const FIXED_MIN_EXP: i32 = -6;
const FIXED_MAX_EXP: i32 = 20;

/// Stack buffer for one `{:e}` rendering; the longest is
/// `-2.2250738585072014e-308` (24 bytes).
#[derive(Default)]
struct SciText {
    bytes: [u8; 32],
    len: usize,
}

impl SciText {
    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes[..self.len]).expect("ASCII exponent text")
    }
}

impl std::fmt::Write for SciText {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let end = self.len + s.len();
        let slot = self.bytes.get_mut(self.len..end).ok_or(std::fmt::Error)?;
        slot.copy_from_slice(s.as_bytes());
        self.len = end;
        Ok(())
    }
}

pub fn format_f64_17g(value: f64) -> String {
    c_double_format(b"%.17g\0", value, 64)
}

pub fn format_f64_16f(value: f64) -> String {
    format!("{value:.16}")
}

pub fn format_f64_6f(value: f64) -> String {
    format!("{value:.6}")
}

fn c_double_format(format: &[u8], value: f64, capacity: usize) -> String {
    let mut buffer = vec![0 as c_char; capacity];
    // SAFETY: The format is NUL-terminated and takes a double. The writable buffer length passed
    // to snprintf matches its capacity.
    unsafe {
        libc::snprintf(
            buffer.as_mut_ptr(),
            buffer.len(),
            format.as_ptr() as *const c_char,
            value,
        );
        CStr::from_ptr(buffer.as_ptr())
            .to_string_lossy()
            .into_owned()
    }
}

/// `i64 ** i64` with a negative exponent. Integer
/// exponentiation has no fractional result, so this is a language fault rather
/// than a value: generated code checks the exponent's sign and calls this
/// instead of running the multiplication loop. Raising (rather than aborting)
/// keeps it recoverable like any other Willow panic. `file` is an optional
/// WillowString pointer; a negative *literal* exponent is rejected at compile
/// time (E0202), so only a negative value computed at runtime reaches here.
///
/// # Safety
/// Each non-null string argument must point to a live, aligned Willow String with its
/// initialized length and UTF-8 payload. Keep the bytes stable and immutable through the
/// borrow.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_pow_negative_exponent(
    exponent: i64,
    file: *const u8,
    line: i32,
    col: i32,
) {
    let message = format!("negative exponent in integer `**`: {exponent}");
    // SAFETY: The optional source file is null or a current Willow string and the panic path
    // roots its string inputs before allocation.
    unsafe {
        crate::panic_context::raise_language_message_at(&message, file, line.into(), col.into())
    };
}

/// Convert with IEEE round-to-nearest, ties-to-even; large integers may lose precision.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_f64_from_i64(value: i64) -> f64 {
    value as f64
}

/// Truncate toward zero, saturate overflow/infinities, and map NaN to zero.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_f64_trunc_to_i64(value: f64) -> i64 {
    value as i64
}

/// Returns a GC-managed WillowString representation of `value`.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_f64_to_string(value: f64) -> *mut u8 {
    crate::string::alloc_native_string(&format_f64_shortest(value))
}

/// `i64.to_string()` — GC-managed WillowString of the decimal representation.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_i64_to_string(value: i64) -> *mut u8 {
    crate::string::i64_to_string(value)
}

/// `bool.to_string()` — GC-managed WillowString `"true"` or `"false"`. The value
/// is the usual nonzero-is-true encoding.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_bool_to_string(value: u8) -> *mut u8 {
    crate::string::alloc_native_string(if value != 0 { "true" } else { "false" })
}

pub(crate) fn parse_float(text: &str) -> Result<f64, std::num::ParseFloatError> {
    text.parse::<f64>()
}

/// Returns `Result<f64, ParseFloatError>`.
///
/// # Safety
/// Each non-null string argument must point to a live, aligned Willow String with its
/// initialized length and UTF-8 payload. Keep the bytes stable and immutable through the
/// borrow.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_f64_parse(text: *const u8) -> *mut u8 {
    // SAFETY: The string ABI permits null or a live UTF-8 payload throughout this borrow.
    let text = unsafe { willow_string_as_str(text) };
    alloc_parse_result(
        parse_float(text)
            .map(|value| value.to_bits() as i64)
            .map_err(|err| format!("invalid float: {err}")),
    )
}

/// Parses signed decimal ASCII digits, with an optional leading `+` or `-`.
/// Whitespace, separators, radix prefixes and values outside i64 are rejected.
/// Returns `Result<i64, ParseIntError>`; no input-sized copy is allocated.
///
/// # Safety
/// Each non-null string argument must point to a live, aligned Willow String with its
/// initialized length and UTF-8 payload. Keep the bytes stable and immutable through the
/// borrow.
///
/// ```compile_fail,E0133
/// willow_runtime::math::willow_i64_parse(std::ptr::null());
/// ```
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_i64_parse(text: *const u8) -> *mut u8 {
    // SAFETY: The string ABI permits null or a live UTF-8 payload throughout this borrow.
    let text = unsafe { willow_string_as_str(text) };
    alloc_parse_result(
        text.parse::<i64>()
            .map_err(|err| format!("invalid integer: {err}")),
    )
}

// Both parse errors have one Invalid(String) variant, and both Ok payloads
// occupy a non-reference word. Keep their allocation and rooting identical.
// Called directly by generated code: every object is a short-lived young TLAB
// allocation when the runtime TLAB hits, and each miss roots the previously
// built object in a shadow-stack slot.
fn alloc_parse_result(parsed: Result<i64, String>) -> *mut u8 {
    match parsed {
        // SAFETY: The variant layout selects its initialized word or reference payload,
        // including the traced low word for a pair.
        Ok(value) => unsafe {
            alloc_enum_variant_from_generated(
                0,
                willow_abi::EnumVariantLayout::new(
                    RESULT_OK_TAG as u32,
                    &[willow_abi::SlotKind::Word],
                ),
                &[value],
            )
        },
        Err(err) => {
            let message = crate::string::alloc_native_string(&err);
            // SAFETY: The variant layout selects its initialized word or reference payload,
            // including the traced low word for a pair.
            let parse_error = unsafe {
                alloc_enum_variant_from_generated(
                    0,
                    willow_abi::EnumVariantLayout::new(
                        PARSE_INVALID_TAG as u32,
                        &[willow_abi::SlotKind::GcRef],
                    ),
                    &[message as i64],
                )
            };
            // SAFETY: The variant layout selects its initialized word or reference payload,
            // including the traced low word for a pair.
            unsafe {
                alloc_enum_variant_from_generated(
                    0,
                    willow_abi::EnumVariantLayout::new(
                        RESULT_ERR_TAG as u32,
                        &[willow_abi::SlotKind::GcRef],
                    ),
                    &[parse_error as i64],
                )
            }
        }
    }
}

/// Returns a GC-managed WillowString formatted with %.17g precision.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_format_f64_17g(value: f64) -> *mut u8 {
    crate::string::alloc_native_string(&format_f64_17g(value))
}

/// Returns a GC-managed WillowString formatted with 16 decimal places.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_format_f64_16f(value: f64) -> *mut u8 {
    crate::string::alloc_native_string(&format_f64_16f(value))
}

/// Returns a GC-managed WillowString formatted with 6 decimal places.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_format_f64_6f(value: f64) -> *mut u8 {
    crate::string::alloc_native_string(&format_f64_6f(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gc::{isolated_runtime, willow_gc_init};
    use crate::string::{willow_string_as_str, willow_string_from_str};

    fn ws_text(ptr: *mut u8) -> String {
        // SAFETY: The string ABI permits null or a live UTF-8 payload throughout this borrow.
        unsafe { willow_string_as_str(ptr) }.to_string()
    }

    #[test]
    fn integral_display_roundtrips_including_signed_zero() {
        // 22 boundary perspectives, including adjacent representable values.
        let values = [
            0.0,
            -0.0,
            1.0,
            -1.0,
            2.0,
            -2.0,
            10.0,
            -10.0,
            0.5 + 0.5,
            -2.0 * 0.0,
            0.5,
            -0.5,
            0.1 + 0.2,
            f64::from_bits(1),
            -f64::from_bits(1),
            f64::MIN_POSITIVE,
            f64::MAX,
            f64::MIN,
            9007199254740991.0,
            9007199254740992.0,
            f64::from_bits(1.0f64.to_bits() - 1),
            f64::from_bits(1.0f64.to_bits() + 1),
        ];
        for value in values {
            let text = format_f64_shortest(value);
            assert_eq!(
                text.parse::<f64>().unwrap().to_bits(),
                value.to_bits(),
                "{text}"
            );
            if value.fract() == 0.0 && value.abs() < 1e21 {
                assert!(text.ends_with(".0"), "integral value {value:?}: {text}");
            }
        }
        assert_eq!(format_f64_shortest(0.0), "0.0");
        assert_eq!(format_f64_shortest(-0.0), "-0.0");
    }

    #[test]
    fn display_switches_to_exponent_outside_the_fixed_range() {
        for (value, expected) in [
            // Tiny and huge magnitudes from training logs.
            (5.3622168208462125e-20, "5.3622168208462125e-20"),
            (1.0e30, "1e30"),
            (1.5e-7, "1.5e-7"),
            (-1.5e-7, "-1.5e-7"),
            (-1.0e30, "-1e30"),
            // Lower fixed boundary: 1e-6 stays fixed, the next power does not.
            (1.0e-6, "0.000001"),
            (1.25e-6, "0.00000125"),
            (9.99e-7, "9.99e-7"),
            (1.0e-7, "1e-7"),
            // Upper fixed boundary: below 1e21 stays fixed.
            (1.0e20, "100000000000000000000.0"),
            (1.5e20, "150000000000000000000.0"),
            (123456789012345680000.0, "123456789012345680000.0"),
            (1.0e21, "1e21"),
            (1.5e21, "1.5e21"),
            // Subnormal and extreme finite values.
            (f64::from_bits(1), "5e-324"),
            (-f64::from_bits(1), "-5e-324"),
            (
                f64::from_bits(0x000f_ffff_ffff_ffff),
                "2.225073858507201e-308",
            ),
            (f64::MIN_POSITIVE, "2.2250738585072014e-308"),
            (f64::MAX, "1.7976931348623157e308"),
            (f64::MIN, "-1.7976931348623157e308"),
            // Ordinary fixed values keep their existing text.
            (0.1 + 0.2, "0.30000000000000004"),
            (0.001, "0.001"),
            (123.456, "123.456"),
            (-2.5, "-2.5"),
            (9007199254740993.0, "9007199254740992.0"),
            (2.0, "2.0"),
            (0.0, "0.0"),
            (-0.0, "-0.0"),
            (f64::NAN, "NaN"),
            (f64::INFINITY, "Infinity"),
            (f64::NEG_INFINITY, "-Infinity"),
        ] {
            let text = format_f64_shortest(value);
            assert_eq!(text, expected, "{value:?}");
            let back: f64 = text.parse().unwrap();
            if value.is_nan() {
                assert!(back.is_nan(), "{text}");
            } else {
                assert_eq!(back.to_bits(), value.to_bits(), "{text}");
            }
        }
    }

    #[test]
    fn display_round_trips_across_every_binade() {
        // Every power of two, its neighbours, and a fraction-heavy value per
        // binade: each prints at most 17 significant digits and parses back.
        for exp in -1074..=1023 {
            let base = 2f64.powi(exp);
            for value in [
                base,
                f64::from_bits(base.to_bits() + 1),
                f64::from_bits(base.to_bits().saturating_sub(1)),
                base * 1.1,
                -base / 3.0,
            ] {
                if !value.is_finite() || value == 0.0 {
                    continue;
                }
                let text = format_f64_shortest(value);
                assert_eq!(
                    text.parse::<f64>().unwrap().to_bits(),
                    value.to_bits(),
                    "{value:e} -> {text}"
                );
                let digits = text
                    .split('e')
                    .next()
                    .unwrap()
                    .bytes()
                    .filter(u8::is_ascii_digit)
                    .skip_while(|&b| b == b'0')
                    .count();
                let exponent = text.contains('e');
                let magnitude = value.abs();
                assert_eq!(
                    exponent,
                    !(1e-6..1e21).contains(&magnitude),
                    "{value:e} -> {text}"
                );
                if exponent {
                    assert!(digits <= 17, "{value:e} -> {text}");
                }
            }
        }
    }

    #[test]
    fn math_unit_01_shortest_prints_fraction_without_padding() {
        assert_eq!(format_f64_shortest(2.5), "2.5");
    }

    #[test]
    fn math_unit_02_shortest_preserves_trailing_dot_zero() {
        assert_eq!(format_f64_shortest(10.0), "10.0");
    }

    #[test]
    fn math_unit_03_shortest_preserves_negative_fraction() {
        assert_eq!(format_f64_shortest(-0.5), "-0.5");
    }

    #[test]
    fn math_unit_04_shortest_handles_nan() {
        assert_eq!(format_f64_shortest(f64::NAN), "NaN");
    }

    #[test]
    fn math_unit_05_shortest_handles_infinity() {
        assert_eq!(format_f64_shortest(f64::INFINITY), "Infinity");
        assert_eq!(format_f64_shortest(f64::NEG_INFINITY), "-Infinity");
    }

    #[test]
    fn math_unit_06_17g_matches_existing_runtime_rounding() {
        assert_eq!(format_f64_17g(3.14), "3.1400000000000001");
    }

    #[test]
    fn math_unit_07_fixed_formats_match_required_precisions() {
        assert_eq!(format_f64_6f(3.14), "3.140000");
        assert_eq!(format_f64_16f(1.5), "1.5000000000000000");
    }

    #[test]
    fn math_unit_09_exported_to_string_returns_willow_string() {
        let _guard = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        for (value, expected) in [
            (3.14, "3.14"),
            (2.0, "2.0"),
            (-2.0, "-2.0"),
            (0.0, "0.0"),
            (-0.0, "-0.0"),
            (1e21, "1e21"),
        ] {
            assert_eq!(ws_text(willow_f64_to_string(value)), expected);
        }
    }

    #[test]
    fn math_unit_10_format_17g_returns_willow_string() {
        let _guard = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        assert_eq!(ws_text(willow_format_f64_17g(3.14)), "3.1400000000000001");
    }

    #[test]
    fn math_unit_11_parse_ok_returns_result_ok_f64_bits() {
        let _guard = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let input = willow_string_from_str("3.5");
        // SAFETY: Each input is null or a live Willow string whose bytes remain immutable
        // during this call.
        let result = unsafe { willow_f64_parse(input) };
        // SAFETY: The GC word-aligns these two-word enum allocations. The tag determines the type
        // of the payload being read.
        unsafe {
            assert_eq!(*(result as *const i64), RESULT_OK_TAG);
            let bits = *((result as *const i64).add(1)) as u64;
            assert_eq!(f64::from_bits(bits), 3.5);
        }
    }

    #[test]
    fn math_unit_12_parse_err_returns_parse_float_error() {
        let _guard = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        let input = willow_string_from_str("not-a-number");
        // SAFETY: Each input is null or a live Willow string whose bytes remain immutable
        // during this call.
        let result = unsafe { willow_f64_parse(input) };
        // SAFETY: The GC word-aligns these two-word enum allocations. The tag determines the type
        // of the payload being read.
        unsafe {
            assert_eq!(*(result as *const i64), RESULT_ERR_TAG);
            let parse_error = *((result as *const i64).add(1)) as *mut u8;
            assert_eq!(*(parse_error as *const i64), PARSE_INVALID_TAG);
            let message = *((parse_error as *const i64).add(1)) as *mut u8;
            assert_eq!(ws_text(message), "invalid float: invalid float literal");
        }
    }
    #[test]
    fn i64_parse_runtime_whitespace_and_payloads() {
        let _guard = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        for input in ["\t1", "1\n", "\r1", "1\0", "1\t2", "\u{a0}1"] {
            // SAFETY: Each input is null or a live Willow string whose bytes remain immutable
            // during this call.
            let result = unsafe { willow_i64_parse(willow_string_from_str(input)) };
            // SAFETY: The GC word-aligns these two-word enum allocations. The tag determines the
            // type of the payload being read.
            unsafe {
                assert_eq!(*(result as *const i64), RESULT_ERR_TAG, "{input:?}");
                let error = *((result as *const i64).add(1)) as *mut u8;
                assert_eq!(*(error as *const i64), PARSE_INVALID_TAG);
                let message = *((error as *const i64).add(1)) as *mut u8;
                assert!(ws_text(message).starts_with("invalid integer:"));
            }
        }
        for (input, expected) in [
            ("-9223372036854775808", i64::MIN),
            ("9223372036854775807", i64::MAX),
        ] {
            // SAFETY: Each input is null or a live Willow string whose bytes remain immutable
            // during this call.
            let result = unsafe { willow_i64_parse(willow_string_from_str(input)) };
            // SAFETY: The GC word-aligns these two-word enum allocations. The tag determines the
            // type of the payload being read.
            unsafe {
                assert_eq!(*(result as *const i64), RESULT_OK_TAG);
                assert_eq!(*((result as *const i64).add(1)), expected);
            }
        }
    }

    #[test]
    fn i64_parse_long_leading_zeros() {
        let _guard = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        // Increasing lengths exercise full scans without overflowing early.
        for n in [32, 256, 2048, 16384] {
            let input = format!("{}42", "0".repeat(n));
            // SAFETY: Each input is null or a live Willow string whose bytes remain immutable
            // during this call.
            let result = unsafe { willow_i64_parse(willow_string_from_str(&input)) };
            // SAFETY: The GC word-aligns these two-word enum allocations. The tag determines the
            // type of the payload being read.
            unsafe {
                assert_eq!(*(result as *const i64), RESULT_OK_TAG);
                assert_eq!(*((result as *const i64).add(1)), 42);
            }
        }
    }
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_i64_abs(value: i64) -> i64 {
    match value.checked_abs() {
        Some(result) => result,
        None => {
            crate::panic_context::raise_language_message("integer overflow: i64::abs");
            0
        }
    }
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_i64_min(value: i64, other: i64) -> i64 {
    value.min(other)
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_i64_max(value: i64, other: i64) -> i64 {
    value.max(other)
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_i64_clamp(value: i64, lower: i64, upper: i64) -> i64 {
    if lower > upper {
        crate::panic_context::raise_language_message("invalid bounds: i64::clamp");
        return 0;
    }
    value.clamp(lower, upper)
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_f64_abs(value: f64) -> f64 {
    value.abs()
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_f64_min(value: f64, other: f64) -> f64 {
    value.min(other)
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_f64_max(value: f64, other: f64) -> f64 {
    value.max(other)
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_f64_clamp(value: f64, lower: f64, upper: f64) -> f64 {
    if lower.is_nan() || upper.is_nan() || lower > upper {
        crate::panic_context::raise_language_message("invalid bounds: f64::clamp");
        return 0.0;
    }
    value.clamp(lower, upper)
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_f64_sqrt(value: f64) -> f64 {
    value.sqrt()
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_f64_floor(value: f64) -> f64 {
    value.floor()
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_f64_ceil(value: f64) -> f64 {
    value.ceil()
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_f64_round(value: f64) -> f64 {
    value.round()
}

#[cfg(test)]
mod math_helpers_tests {
    use super::*;

    #[test]
    fn math_helpers_ieee_boundaries() {
        for op in [
            willow_f64_abs,
            willow_f64_sqrt,
            willow_f64_floor,
            willow_f64_ceil,
            willow_f64_round,
        ] {
            assert!(op(f64::NAN).is_nan());
            assert_eq!(op(f64::INFINITY), f64::INFINITY);
        }
        for op in [
            willow_f64_floor,
            willow_f64_ceil,
            willow_f64_round,
            willow_f64_sqrt,
        ] {
            assert_eq!(op(-0.0).to_bits(), (-0.0f64).to_bits());
        }
        for op in [willow_f64_floor, willow_f64_ceil, willow_f64_round] {
            assert_eq!(op(f64::NEG_INFINITY), f64::NEG_INFINITY);
        }
        assert_eq!(willow_f64_abs(f64::NEG_INFINITY), f64::INFINITY);
        assert!(willow_f64_sqrt(f64::NEG_INFINITY).is_nan());
        assert_eq!(
            willow_f64_clamp(-0.0, -1.0, 1.0).to_bits(),
            (-0.0f64).to_bits()
        );
        assert_eq!(willow_f64_clamp(3.0, 2.0, 2.0), 2.0);
        assert_eq!(willow_f64_clamp(f64::INFINITY, -1.0, 1.0), 1.0);
        assert_eq!(willow_i64_min(i64::MIN, i64::MAX), i64::MIN);
        assert_eq!(willow_i64_max(i64::MIN, i64::MAX), i64::MAX);
        assert_eq!(willow_i64_clamp(i64::MIN, i64::MIN, i64::MAX), i64::MIN);
    }
}

// Call the target C math library directly, including for constant arguments.
// Rust/LLVM math intrinsics may otherwise substitute a different implementation.
// Unix exposes these symbols through libm; Windows through the linked CRT.
mod platform_math {
    #[cfg_attr(unix, link(name = "m"))]
    unsafe extern "C" {
        pub(super) fn sin(value: f64) -> f64;
        pub(super) fn cos(value: f64) -> f64;
        pub(super) fn tan(value: f64) -> f64;
        pub(super) fn asin(value: f64) -> f64;
        pub(super) fn acos(value: f64) -> f64;
        pub(super) fn atan(value: f64) -> f64;
        pub(super) fn atan2(value: f64, other: f64) -> f64;
        pub(super) fn exp(value: f64) -> f64;
        pub(super) fn log(value: f64) -> f64;
        pub(super) fn log2(value: f64) -> f64;
        pub(super) fn log10(value: f64) -> f64;
        pub(super) fn sinh(value: f64) -> f64;
        pub(super) fn cosh(value: f64) -> f64;
        pub(super) fn tanh(value: f64) -> f64;
    }
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_f64_sin(value: f64) -> f64 {
    // SAFETY: the C math function accepts every binary64 input, including NaN.
    unsafe { platform_math::sin(value) }
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_f64_cos(value: f64) -> f64 {
    // SAFETY: the C math function accepts every binary64 input, including NaN.
    unsafe { platform_math::cos(value) }
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_f64_tan(value: f64) -> f64 {
    // SAFETY: the C math function accepts every binary64 input, including NaN.
    unsafe { platform_math::tan(value) }
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_f64_asin(value: f64) -> f64 {
    // SAFETY: the C math function accepts every binary64 input, including NaN.
    unsafe { platform_math::asin(value) }
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_f64_acos(value: f64) -> f64 {
    // SAFETY: the C math function accepts every binary64 input, including NaN.
    unsafe { platform_math::acos(value) }
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_f64_atan(value: f64) -> f64 {
    // SAFETY: the C math function accepts every binary64 input, including NaN.
    unsafe { platform_math::atan(value) }
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_f64_atan2(value: f64, other: f64) -> f64 {
    // SAFETY: the C math function accepts every binary64 input, including NaN.
    unsafe { platform_math::atan2(value, other) }
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_f64_exp(value: f64) -> f64 {
    // SAFETY: the C math function accepts every binary64 input, including NaN.
    unsafe { platform_math::exp(value) }
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_f64_ln(value: f64) -> f64 {
    // SAFETY: the C math function accepts every binary64 input, including NaN.
    unsafe { platform_math::log(value) }
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_f64_log2(value: f64) -> f64 {
    // SAFETY: the C math function accepts every binary64 input, including NaN.
    unsafe { platform_math::log2(value) }
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_f64_log10(value: f64) -> f64 {
    // SAFETY: the C math function accepts every binary64 input, including NaN.
    unsafe { platform_math::log10(value) }
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_f64_sinh(value: f64) -> f64 {
    // SAFETY: the C math function accepts every binary64 input, including NaN.
    unsafe { platform_math::sinh(value) }
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_f64_cosh(value: f64) -> f64 {
    // SAFETY: the C math function accepts every binary64 input, including NaN.
    unsafe { platform_math::cosh(value) }
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_f64_tanh(value: f64) -> f64 {
    // SAFETY: the C math function accepts every binary64 input, including NaN.
    unsafe { platform_math::tanh(value) }
}

#[cfg(test)]
mod transcendental_tests;
