//! Arithmetic, all in one place.
//!
//! The constant folder and the VM both go through [`arith`], so a folded
//! expression and a run one come out bit-for-bit the same.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ArithOp {
    Add,
    Sub,
    Mul,
    Div,
    IDiv,
    Mod,
    Pow,
}

impl ArithOp {
    /// The name Luau puts in "attempt to perform arithmetic (add) on ..."
    /// errors.
    pub fn name(self) -> &'static str {
        match self {
            ArithOp::Add => "add",
            ArithOp::Sub => "sub",
            ArithOp::Mul => "mul",
            ArithOp::Div => "div",
            ArithOp::IDiv => "idiv",
            ArithOp::Mod => "mod",
            ArithOp::Pow => "pow",
        }
    }
}

/// Luau's number semantics, IEEE-754 doubles all the way.
///
/// - `a // b` is `floor(a / b)`.
/// - `a % b` is `a - floor(a / b) * b`, so the result takes the divisor's sign.
/// - Dividing by zero gives ±inf or NaN, it's not an error.
#[inline]
pub fn arith(op: ArithOp, a: f64, b: f64) -> f64 {
    match op {
        ArithOp::Add => a + b,
        ArithOp::Sub => a - b,
        ArithOp::Mul => a * b,
        ArithOp::Div => a / b,
        ArithOp::IDiv => floor(a / b),
        ArithOp::Mod => a - floor(a / b) * b,
        ArithOp::Pow => a.powf(b),
    }
}

/// `x.floor()` without the libm call baseline x86-64 (no SSE4.1) turns
/// `f64::floor` into. Matches `f64::floor` exactly for every input, signed
/// zeros, infinities and NaN included.
#[inline]
pub fn floor(x: f64) -> f64 {
    // from 2^52 up every double is already an integer (and the cast below would
    // saturate), so only smaller ones need work
    if x.abs() < 4_503_599_627_370_496.0 {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "under 2^52, checked just above"
        )]
        let t = x as i64 as f64;
        // truncation rounds toward zero, so negative non-integers need one
        // less. the only zero result from a negative input is floor(-0.0) =
        // -0.0, and `copysign` puts back the sign the cast lost
        (if t > x { t - 1.0 } else { t }).copysign(x)
    } else {
        x
    }
}

/// `x.fract() == 0.0` without the libm `trunc` that `fract` turns into, same
/// as [`floor`]. False for infinities and NaN, true for -0.0.
#[inline]
pub fn is_integer(x: f64) -> bool {
    // from 2^52 up every finite double is an integer
    if x.abs() < 4_503_599_627_370_496.0 {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "under 2^52, checked just above"
        )]
        let t = x as i64 as f64;
        t == x
    } else {
        x.is_finite()
    }
}

/// `i` in decimal, written into the end of `buf`.
pub fn digits(i: i64, buf: &mut [u8; 20]) -> &str {
    let mut at = buf.len();
    let mut u = i.unsigned_abs();
    loop {
        at -= 1;
        buf[at] = b'0' + (u % 10) as u8;
        u /= 10;
        if u == 0 {
            break;
        }
    }
    if i < 0 {
        at -= 1;
        buf[at] = b'-';
    }
    std::str::from_utf8(&buf[at..]).expect("just digits")
}

/// `n` as an integer if its digits are all [`format_number`] prints for it.
/// That's whole numbers under 2^53, but not -0.0, that one keeps its sign.
#[inline]
fn whole(n: f64) -> Option<i64> {
    if n.abs() < 9_007_199_254_740_992.0 && is_integer(n) && !(n == 0.0 && n.is_sign_negative()) {
        #[expect(clippy::cast_possible_truncation, reason = "a whole number under 2^53")]
        return Some(n as i64);
    }
    None
}

/// [`format_number`] onto the end of `out`, without the extra `String` for
/// whole numbers.
pub fn write_number(out: &mut String, n: f64) {
    match whole(n) {
        Some(i) => out.push_str(digits(i, &mut [0; 20])),
        None => out.push_str(&format_number(n)),
    }
}

/// [`write_number`] for a buffer of bytes.
pub fn push_number(out: &mut Vec<u8>, n: f64) {
    match whole(n) {
        Some(i) => out.extend_from_slice(digits(i, &mut [0; 20]).as_bytes()),
        None => out.extend_from_slice(format_number(n).as_bytes()),
    }
}

/// Formats a number like Luau's `tostring`: whole numbers print without a
/// fraction (`3`), others use the shortest form that round-trips (`0.1`), and
/// really big or small ones get an exponent (`1e+21`, `1e-07`).
pub fn format_number(n: f64) -> String {
    // the usual case, and float formatting is slow
    if let Some(i) = whole(n) {
        return digits(i, &mut [0; 20]).to_owned();
    }
    // no sign, which one 0/0 gets depends on the CPU
    if n.is_nan() {
        return "nan".into();
    }
    if n.is_infinite() {
        return if n > 0.0 { "inf".into() } else { "-inf".into() };
    }
    if n == 0.0 {
        return "-0".into();
    }
    if (1e-6..1e21).contains(&n.abs()) {
        let mut s = format!("{n}");
        even_tie(&mut s, 0, n);
        return s;
    }
    // `{:e}` gives "1e21" / "1.5e-7", Luau writes "1e+21" / "1.5e-07"
    let s = format!("{n:e}");
    let (mantissa, exp) = s.split_once('e').expect("`{:e}` always has an exponent");
    let mut mantissa = mantissa.to_owned();
    even_tie(
        &mut mantissa,
        exp.parse().expect("an exponent's a number"),
        n,
    );
    let (sign, digits) = match exp.strip_prefix('-') {
        Some(d) => ('-', d),
        None => ('+', exp),
    };
    format!("{mantissa}e{sign}{digits:0>2}")
}

/// When `n` is right between two shortest forms (1365.74444580078125 is between
/// ..812 and ..813) Rust gives the higher one and Luau the even one. `s` is
/// Rust's digits for `n`, up to the `e` if there's an exponent.
fn even_tie(s: &mut String, e: i32, n: f64) {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "a few hundred digits at most"
    )]
    let decimals = s.find('.').map_or(0, |at| s.len() - at - 1) as i32 - e;
    // a double with k binary places has exactly k decimal ones, and the last is a
    // 5. so with one less than that, the 5 is what got rounded
    let bits = n.to_bits();
    let exponent = ((bits >> 52) & 0x7ff) as i32;
    let fraction = bits & ((1 << 52) - 1);
    let mantissa = if exponent == 0 {
        fraction
    } else {
        fraction | (1 << 52)
    };
    let places = 1075 - exponent.max(1) - mantissa.trailing_zeros() as i32;
    if places != decimals + 1 {
        return;
    }
    let Some(d) = s.pop() else { return };
    // an odd digit never borrows
    let even = (d as u8 & !1) as char;
    s.push(even);
    // the doubles under a power of two are closer together, so there the even one
    // can be a different number
    if format!("{s}e{e}").parse() != Ok(n) {
        s.pop();
        s.push(d);
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn floor_matches_f64_floor_bit_for_bit() {
        let mut xs = vec![
            0.0,
            -0.0,
            0.5,
            -0.5,
            1.0,
            -1.0,
            1.5,
            -1.5,
            2.0f64.powi(52),
            -(2.0f64.powi(52)),
            2.0f64.powi(52) - 0.5,
            -(2.0f64.powi(52)) + 0.5,
            1e300,
            -1e300,
            f64::MIN_POSITIVE,
            -f64::MIN_POSITIVE,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
            f64::MAX,
            f64::MIN,
            9.007199254740993e15,
            -9.007199254740993e15,
            0.9999999999999999,
            -0.9999999999999999,
        ];
        // a deterministic spread over lots of magnitudes
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        for _ in 0..200_000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            xs.push(f64::from_bits(seed));
            xs.push((seed % 2_000_001) as f64 / 1000.0 - 1000.0);
        }
        for x in xs {
            let (want, got) = (x.floor(), floor(x));
            assert!(
                want.to_bits() == got.to_bits() || (want.is_nan() && got.is_nan()),
                "floor({x:e}) = {got:e}, want {want:e}"
            );
            assert_eq!(is_integer(x), x.fract() == 0.0, "is_integer({x:e})");
        }
    }
    use super::*;
    use ArithOp::*;

    #[test]
    fn floor_division_and_modulo_follow_luau() {
        assert_eq!(arith(IDiv, 7.0, 2.0), 3.0);
        assert_eq!(arith(IDiv, -7.0, 2.0), -4.0);
        assert_eq!(arith(Mod, 7.0, 3.0), 1.0);
        assert_eq!(arith(Mod, -7.0, 3.0), 2.0);
        assert_eq!(arith(Mod, 7.0, -3.0), -2.0);
        assert_eq!(arith(Mod, 5.5, 2.0), 1.5);
    }

    #[test]
    fn division_by_zero_is_not_an_error() {
        assert_eq!(arith(Div, 1.0, 0.0), f64::INFINITY);
        assert_eq!(arith(Div, -1.0, 0.0), f64::NEG_INFINITY);
        assert!(arith(Div, 0.0, 0.0).is_nan());
        assert!(arith(Mod, 1.0, 0.0).is_nan());
    }

    #[test]
    fn pow() {
        assert_eq!(arith(Pow, 2.0, 10.0), 1024.0);
        assert_eq!(arith(Pow, 2.0, -1.0), 0.5);
    }

    #[test]
    fn number_formatting() {
        let cases = [
            (3.0, "3"),
            (-3.0, "-3"),
            (0.1, "0.1"),
            (3.5, "3.5"),
            (0.0, "0"),
            (-0.0, "-0"),
            (1e15, "1000000000000000"),
            (1e16, "10000000000000000"),
            (1e20, "100000000000000000000"),
            (2f64.powi(64), "18446744073709552000"),
            (999_999_999_999_999_900_000.0, "999999999999999900000"),
            (1e21, "1e+21"),
            (-1.5e21, "-1.5e+21"),
            (1.5e-7, "1.5e-07"),
            (0.00001, "0.00001"),
            (0.000001, "0.000001"),
            (-0.00000123, "-0.00000123"),
            (9.99e-7, "9.99e-07"),
            (5e-324, "5e-324"),
            (123456.789, "123456.789"),
            (f64::INFINITY, "inf"),
            (f64::NEG_INFINITY, "-inf"),
            (1e300, "1e+300"),
            (2f64.powi(53), "9007199254740992"),
        ];
        for (n, want) in cases {
            assert_eq!(format_number(n), want, "formatting {n:?}");
        }
        assert_eq!(format_number(f64::NAN), "nan");
        assert_eq!(format_number(-f64::NAN), "nan");
    }

    #[test]
    fn ties_go_to_the_even_digit() {
        // all of these are what Luau prints
        for (n, want) in [
            (22_376_357.0 / 16_384.0, "1365.7444458007812"),
            (-13_959_985.0 / 16_384.0, "-852.0498657226562"),
            (2f64.powi(-25), "2.9802322387695312e-08"),
            // the even one would be a different number
            (2f64.powi(-24), "5.960464477539063e-08"),
        ] {
            assert_eq!(format_number(n), want);
        }
        // whatever the digits are, they read back as the same number
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        for i in 0..100_000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let n = (seed >> 11) as f64 / 2f64.powi(i % 90);
            assert_eq!(format_number(n).parse(), Ok(n), "{n:e}");
        }
        for e in -1074..1024 {
            let n = 2f64.powi(e);
            assert_eq!(format_number(n).parse(), Ok(n), "{n:e}");
        }
    }

    #[test]
    fn digits_go_all_the_way() {
        for i in [0, 7, -7, 10, -10, i64::MAX, i64::MIN, i64::MIN + 1] {
            assert_eq!(digits(i, &mut [0; 20]), i.to_string());
        }
    }

    #[test]
    fn write_number_matches_format_number() {
        let mut xs = vec![
            0.0,
            -0.0,
            1.0,
            -1.0,
            9.0,
            10.0,
            -10.0,
            1e15,
            9_007_199_254_740_991.0,
            9_007_199_254_740_992.0,
            -9_007_199_254_740_991.0,
            1e16,
            1e20,
            1e21,
            1e-6,
            0.5,
            f64::NAN,
            f64::INFINITY,
        ];
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        for _ in 0..100_000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            xs.push(f64::from_bits(seed));
            xs.push((seed % 20_000_001) as f64 - 10_000_000.0);
        }
        for x in xs {
            let mut out = String::from("x");
            write_number(&mut out, x);
            let mut bytes = b"x".to_vec();
            push_number(&mut bytes, x);
            assert_eq!(bytes, out.as_bytes());
            assert_eq!(out, format!("x{}", format_number(x)), "writing {x:e}");
            // the digits are the ones float formatting comes up with
            if whole(x).is_some() {
                assert_eq!(out, format!("x{x}"), "writing {x:e}");
            }
        }
    }
}
