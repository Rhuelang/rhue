//! `bit32`, same as Luau: bitwise ops on numbers treated as unsigned 32-bit
//! integers (truncated toward zero, then wrapped mod 2^32).

#![expect(
    clippy::cast_possible_truncation,
    reason = "bit32 works on numbers truncated to 32 bits, that's what it's for"
)]

use std::rc::Rc;

use smallvec::smallvec;

use crate::stdlib::num;
use crate::{NativeCtx, NativeError, Rets, Value, Vm};

type R = Result<Rets, NativeError>;

/// A number as `bit32` sees it.
pub(crate) fn to_u32(n: f64) -> u32 {
    // rust's float-to-int casts saturate (NaN is 0), wrapping through i64
    // matches Luau for everything an integer can hold
    (n.trunc() as i64) as u32
}

fn u(ctx: &NativeCtx<'_>, args: &[Value], i: usize, f: &str) -> Result<u32, NativeError> {
    num(ctx, args, i, f).map(to_u32)
}

fn ret(x: u32) -> R {
    Ok(smallvec![Value::Number(f64::from(x))])
}

fn fold(
    ctx: &NativeCtx<'_>,
    args: &[Value],
    f: &str,
    init: u32,
    op: fn(u32, u32) -> u32,
) -> Result<u32, NativeError> {
    let mut acc = init;
    for i in 0..args.len() {
        acc = op(acc, u(ctx, args, i, f)?);
    }
    Ok(acc)
}

/// Shifts left by `d` (right when it's negative), 0 past 31 bits.
/// A shift amount. Anything past 32 either way shifts everything out, so it's
/// held to ±64 here, which keeps `-d` from overflowing on -2^63.
fn amount(ctx: &NativeCtx<'_>, args: &[Value], i: usize, f: &str) -> Result<i64, NativeError> {
    Ok((num(ctx, args, i, f)? as i64).clamp(-64, 64))
}

fn shift(x: u32, d: i64) -> u32 {
    match d {
        0 => x,
        d if d <= -32 || d >= 32 => 0,
        d if d > 0 => x << d,
        d => x >> -d,
    }
}

/// `field` and `width` checked the way Luau does.
fn field(
    ctx: &NativeCtx<'_>,
    args: &[Value],
    fi: usize,
    f: &str,
) -> Result<(u32, u32), NativeError> {
    let fld = num(ctx, args, fi, f)?.trunc() as i64;
    let width = match args.get(fi + 1) {
        None | Some(Value::Nil) => 1,
        Some(_) => num(ctx, args, fi + 1, f)?.trunc() as i64,
    };
    if fld < 0 {
        return Err(NativeError::Message(format!(
            "invalid argument #{} to '{f}' (field cannot be negative)",
            fi + 1
        )));
    }
    if width <= 0 {
        return Err(NativeError::Message(format!(
            "invalid argument #{} to '{f}' (width must be positive)",
            fi + 2
        )));
    }
    if fld.saturating_add(width) > 32 {
        return Err(NativeError::Message(
            "trying to access non-existent bits".into(),
        ));
    }
    Ok((fld as u32, width as u32))
}

fn mask(width: u32) -> u32 {
    if width >= 32 {
        u32::MAX
    } else {
        (1 << width) - 1
    }
}

pub(crate) fn install(vm: &mut Vm) {
    let entries: &[(&str, crate::NativeFn)] = &[
        (
            "band",
            Rc::new(|ctx, a| ret(fold(ctx, a, "band", u32::MAX, |x, y| x & y)?)),
        ),
        (
            "bor",
            Rc::new(|ctx, a| ret(fold(ctx, a, "bor", 0, |x, y| x | y)?)),
        ),
        (
            "bxor",
            Rc::new(|ctx, a| ret(fold(ctx, a, "bxor", 0, |x, y| x ^ y)?)),
        ),
        (
            "btest",
            Rc::new(|ctx, a| {
                let x = fold(ctx, a, "btest", u32::MAX, |x, y| x & y)?;
                Ok(smallvec![Value::Bool(x != 0)])
            }),
        ),
        ("bnot", Rc::new(|ctx, a| ret(!u(ctx, a, 0, "bnot")?))),
        (
            "lshift",
            Rc::new(|ctx, a| ret(shift(u(ctx, a, 0, "lshift")?, amount(ctx, a, 1, "lshift")?))),
        ),
        (
            "rshift",
            Rc::new(|ctx, a| {
                ret(shift(
                    u(ctx, a, 0, "rshift")?,
                    -amount(ctx, a, 1, "rshift")?,
                ))
            }),
        ),
        (
            "arshift",
            Rc::new(|ctx, a| {
                let x = u(ctx, a, 0, "arshift")?;
                let d = amount(ctx, a, 1, "arshift")?;
                if d < 0 || x & 0x8000_0000 == 0 {
                    return ret(shift(x, -d));
                }
                // negative, shift in ones
                ret(if d >= 32 {
                    u32::MAX
                } else {
                    ((x as i32) >> d) as u32
                })
            }),
        ),
        (
            "lrotate",
            Rc::new(|ctx, a| {
                let d = (num(ctx, a, 1, "lrotate")? as i64).rem_euclid(32) as u32;
                ret(u(ctx, a, 0, "lrotate")?.rotate_left(d))
            }),
        ),
        (
            "rrotate",
            Rc::new(|ctx, a| {
                let d = (num(ctx, a, 1, "rrotate")? as i64).rem_euclid(32) as u32;
                ret(u(ctx, a, 0, "rrotate")?.rotate_right(d))
            }),
        ),
        (
            "extract",
            Rc::new(|ctx, a| {
                let x = u(ctx, a, 0, "extract")?;
                let (f, w) = field(ctx, a, 1, "extract")?;
                ret((x >> f) & mask(w))
            }),
        ),
        (
            "replace",
            Rc::new(|ctx, a| {
                let x = u(ctx, a, 0, "replace")?;
                let v = u(ctx, a, 1, "replace")?;
                let (f, w) = field(ctx, a, 2, "replace")?;
                let m = mask(w);
                ret((x & !(m << f)) | ((v & m) << f))
            }),
        ),
        (
            "countlz",
            Rc::new(|ctx, a| ret(u(ctx, a, 0, "countlz")?.leading_zeros())),
        ),
        (
            "countrz",
            Rc::new(|ctx, a| ret(u(ctx, a, 0, "countrz")?.trailing_zeros())),
        ),
        (
            "byteswap",
            Rc::new(|ctx, a| ret(u(ctx, a, 0, "byteswap")?.swap_bytes())),
        ),
    ];
    let lib = crate::stdlib::library(vm, entries);
    vm.set_global("bit32", lib);
}
