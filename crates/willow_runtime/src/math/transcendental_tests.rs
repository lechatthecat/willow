use super::*;
use std::hint::black_box;
use willow_abi::{AbiTy::F64, RuntimeEffects, runtime_symbol};

fn corpus() -> Vec<f64> {
    let mut values = vec![
        0.0,
        -0.0,
        1.0,
        -1.0,
        0.5,
        -0.5,
        2.0,
        -2.0,
        f64::MIN_POSITIVE,
        -f64::MIN_POSITIVE,
        f64::from_bits(1),
        -f64::from_bits(1),
        f64::MAX,
        -f64::MAX,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
        -f64::NAN,
        f64::from_bits(0x7ff0_0000_0000_0001),
        f64::from_bits(1.0f64.to_bits() - 1),
        f64::from_bits(1.0f64.to_bits() + 1),
        709.0,
        710.0,
        -744.0,
        -746.0,
        1e20,
        -1e20,
        std::f64::consts::PI,
        std::f64::consts::FRAC_PI_2,
    ];
    let mut bits = 0x1234_5678_9abc_def0_u64;
    for _ in 0..512 {
        bits ^= bits << 13;
        bits ^= bits >> 7;
        bits ^= bits << 17;
        values.push(f64::from_bits(bits));
    }
    values
}

fn check_unary(
    name: &str,
    wrapper: extern "C" fn(f64) -> f64,
    oracle: unsafe extern "C" fn(f64) -> f64,
) {
    let symbol = runtime_symbol(name).unwrap();
    assert_eq!(symbol.params, &[F64]);
    assert_eq!(symbol.ret, Some(F64));
    assert_eq!(symbol.effects, RuntimeEffects::NONE);
    for value in corpus() {
        // SAFETY: C libm accepts every binary64 input, including signaling NaN.
        let expected = unsafe { black_box(oracle)(black_box(value)) };
        assert_eq!(
            wrapper(black_box(value)).to_bits(),
            expected.to_bits(),
            "{name} input={:016x}",
            value.to_bits()
        );
    }
}

#[test]
fn transcendental_sin_matches_platform_bits_and_abi() {
    check_unary("willow_f64_sin", willow_f64_sin, platform_math::sin);
}

#[test]
fn transcendental_cos_matches_platform_bits_and_abi() {
    check_unary("willow_f64_cos", willow_f64_cos, platform_math::cos);
}

#[test]
fn transcendental_tan_matches_platform_bits_and_abi() {
    check_unary("willow_f64_tan", willow_f64_tan, platform_math::tan);
}

#[test]
fn transcendental_asin_matches_platform_bits_and_abi() {
    check_unary("willow_f64_asin", willow_f64_asin, platform_math::asin);
}

#[test]
fn transcendental_acos_matches_platform_bits_and_abi() {
    check_unary("willow_f64_acos", willow_f64_acos, platform_math::acos);
}

#[test]
fn transcendental_atan_matches_platform_bits_and_abi() {
    check_unary("willow_f64_atan", willow_f64_atan, platform_math::atan);
}

#[test]
fn transcendental_exp_matches_platform_bits_and_abi() {
    check_unary("willow_f64_exp", willow_f64_exp, platform_math::exp);
}

#[test]
fn transcendental_ln_matches_platform_bits_and_abi() {
    check_unary("willow_f64_ln", willow_f64_ln, platform_math::log);
}

#[test]
fn transcendental_log2_matches_platform_bits_and_abi() {
    check_unary("willow_f64_log2", willow_f64_log2, platform_math::log2);
}

#[test]
fn transcendental_log10_matches_platform_bits_and_abi() {
    check_unary("willow_f64_log10", willow_f64_log10, platform_math::log10);
}

#[test]
fn transcendental_sinh_matches_platform_bits_and_abi() {
    check_unary("willow_f64_sinh", willow_f64_sinh, platform_math::sinh);
}

#[test]
fn transcendental_cosh_matches_platform_bits_and_abi() {
    check_unary("willow_f64_cosh", willow_f64_cosh, platform_math::cosh);
}

#[test]
fn transcendental_tanh_matches_platform_bits_and_abi() {
    check_unary("willow_f64_tanh", willow_f64_tanh, platform_math::tanh);
}

#[test]
fn transcendental_atan2_matches_platform_bits_and_abi() {
    let wrapper: extern "C" fn(f64, f64) -> f64 = willow_f64_atan2;
    let symbol = runtime_symbol("willow_f64_atan2").unwrap();
    assert_eq!(symbol.params, &[F64, F64]);
    assert_eq!(symbol.ret, Some(F64));
    assert_eq!(symbol.effects, RuntimeEffects::NONE);
    let values = corpus();
    // Edge cross-product plus randomly distributed pairs, with argument order checked.
    for (y, x) in values[..29]
        .iter()
        .flat_map(|y| values[..29].iter().map(move |x| (*y, *x)))
        .chain(values.iter().copied().zip(values.iter().copied().rev()))
    {
        // SAFETY: C atan2 accepts every pair of binary64 values.
        let expected = unsafe {
            black_box(platform_math::atan2 as unsafe extern "C" fn(f64, f64) -> f64)(
                black_box(y),
                black_box(x),
            )
        };
        assert_eq!(
            wrapper(black_box(y), black_box(x)).to_bits(),
            expected.to_bits(),
            "atan2 y={:016x} x={:016x}",
            y.to_bits(),
            x.to_bits()
        );
    }
}

#[test]
fn transcendental_signed_zero() {
    for op in [
        willow_f64_sin,
        willow_f64_tan,
        willow_f64_asin,
        willow_f64_atan,
        willow_f64_sinh,
        willow_f64_tanh,
    ] {
        for zero in [0.0_f64, -0.0] {
            assert_eq!(op(zero).to_bits(), zero.to_bits());
        }
    }
    for op in [willow_f64_cos, willow_f64_cosh, willow_f64_exp] {
        assert_eq!(op(0.0), 1.0);
        assert_eq!(op(-0.0), 1.0);
    }
}

#[test]
fn transcendental_domain_errors_and_infinite_trigonometry() {
    for op in [willow_f64_sin, willow_f64_cos, willow_f64_tan] {
        assert!(op(f64::INFINITY).is_nan());
        assert!(op(f64::NEG_INFINITY).is_nan());
    }
    for op in [willow_f64_asin, willow_f64_acos] {
        for x in [-2.0, 2.0, f64::NEG_INFINITY, f64::INFINITY] {
            assert!(op(x).is_nan());
        }
    }
}

#[test]
fn transcendental_logarithm_boundaries() {
    for op in [willow_f64_ln, willow_f64_log2, willow_f64_log10] {
        assert_eq!(op(0.0), f64::NEG_INFINITY);
        assert_eq!(op(-0.0), f64::NEG_INFINITY);
        assert!(op(-1.0).is_nan());
        assert!(op(f64::NEG_INFINITY).is_nan());
        assert_eq!(op(f64::INFINITY), f64::INFINITY);
        assert_eq!(op(1.0).to_bits(), 0.0f64.to_bits());
    }
}

#[test]
fn transcendental_exponential_range() {
    assert_eq!(willow_f64_exp(f64::INFINITY), f64::INFINITY);
    assert_eq!(willow_f64_exp(1000.0), f64::INFINITY);
    assert_eq!(willow_f64_exp(f64::NEG_INFINITY).to_bits(), 0);
    assert_eq!(willow_f64_exp(-1000.0).to_bits(), 0);
    assert!(willow_f64_exp(-744.0).is_subnormal());
}

#[test]
fn transcendental_hyperbolic_infinities() {
    for x in [f64::NEG_INFINITY, f64::INFINITY] {
        assert_eq!(willow_f64_sinh(x), x);
        assert_eq!(willow_f64_cosh(x), f64::INFINITY);
        assert_eq!(willow_f64_tanh(x), x.signum());
    }
    assert_eq!(willow_f64_sinh(-1000.0), f64::NEG_INFINITY);
    assert_eq!(willow_f64_cosh(-1000.0), f64::INFINITY);
}

#[test]
fn transcendental_atan2_signed_quadrants() {
    for y in [0.0_f64, -0.0] {
        for x in [0.0, 1.0, f64::INFINITY] {
            assert_eq!(willow_f64_atan2(y, x).to_bits(), y.to_bits());
        }
        for x in [-0.0, -1.0, f64::NEG_INFINITY] {
            assert_eq!(willow_f64_atan2(y, x), std::f64::consts::PI.copysign(y));
        }
    }
    for y in [f64::NEG_INFINITY, f64::INFINITY] {
        assert_eq!(willow_f64_atan(y), std::f64::consts::FRAC_PI_2.copysign(y));
        assert_eq!(
            willow_f64_atan2(y, 1.0),
            std::f64::consts::FRAC_PI_2.copysign(y)
        );
        assert_eq!(
            willow_f64_atan2(y, f64::INFINITY),
            std::f64::consts::FRAC_PI_4.copysign(y)
        );
        assert_eq!(
            willow_f64_atan2(y, f64::NEG_INFINITY),
            (3.0 * std::f64::consts::FRAC_PI_4).copysign(y)
        );
    }
}
