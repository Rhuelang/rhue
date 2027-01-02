//! `string.pack`, `string.unpack` and `string.packsize`, ported from Lua 5.3's
//! `lstrlib.c` like Luau's. Numbers are doubles, so integer options take the
//! number truncated toward zero and give back a double. Sizes are Luau's on
//! every machine (`l` is 8 bytes, `j`, `T`, `i` and the length of `s` are 4) and
//! native order is little-endian.

#![expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    reason = "packing is all about turning doubles into fixed-width integers and back"
)]

use smallvec::smallvec;

use crate::heap::StrRef;
use crate::stdlib::{bytes_arg, num, opt_int, str_arg};
use crate::{NativeCtx, NativeError, Rets, Value};

type R = Result<Rets, NativeError>;

/// The biggest integer an `i`/`I` option can be, in bytes.
const MAX_INT_SIZE: usize = 16;
/// What `!` with no number aligns to.
const NATIVE_ALIGN: usize = 8;
/// The biggest string `pack` builds, same as `string.rep`'s.
const MAX_RESULT: usize = 1 << 28;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Int {
        signed: bool,
    },
    Float,
    Double,
    /// `s[n]`, a string after its length.
    Sized,
    /// `c[n]`, exactly `n` bytes.
    Fixed,
    /// `z`, ends at a zero byte.
    Zero,
    /// `x`, one zero byte.
    Padding,
    /// `Xop`, lines up for `op`.
    Align,
    /// Changes how the rest reads (`<`, `>`, `=`, `!`, ` `).
    Nothing,
}

struct Format<'a> {
    fmt: &'a [u8],
    at: usize,
    little: bool,
    max_align: usize,
    fname: &'static str,
}

/// One option: what it is, its size, and the padding before it.
struct Item {
    kind: Kind,
    size: usize,
    pad: usize,
}

impl<'a> Format<'a> {
    fn new(fmt: &'a [u8], fname: &'static str) -> Self {
        Format {
            fmt,
            at: 0,
            little: true,
            max_align: 1,
            fname,
        }
    }

    fn err(&self, msg: &str) -> NativeError {
        NativeError::Message(format!("invalid argument #1 to '{}' ({msg})", self.fname))
    }

    fn number(&mut self, default: usize) -> Option<usize> {
        let start = self.at;
        let mut n: usize = 0;
        while let Some(d) = self.fmt.get(self.at).filter(|d| d.is_ascii_digit()) {
            n = n.saturating_mul(10).saturating_add((d - b'0') as usize);
            self.at += 1;
        }
        if self.at == start {
            Some(default)
        } else {
            Some(n)
        }
    }

    fn int_size(&mut self, default: usize) -> Result<usize, NativeError> {
        let n = self.number(default).unwrap_or(default);
        if n == 0 || n > MAX_INT_SIZE {
            return Err(self.err(&format!(
                "integral size ({n}) out of limits [1,{MAX_INT_SIZE}]"
            )));
        }
        Ok(n)
    }

    /// The next option and its size, `None` at the end.
    fn option(&mut self) -> Result<Option<(Kind, usize)>, NativeError> {
        let Some(&c) = self.fmt.get(self.at) else {
            return Ok(None);
        };
        self.at += 1;
        let int = |signed, size| (Kind::Int { signed }, size);
        Ok(Some(match c {
            b'b' => int(true, 1),
            b'B' => int(false, 1),
            b'h' => int(true, 2),
            b'H' => int(false, 2),
            b'l' => int(true, 8),
            b'L' => int(false, 8),
            b'j' => int(true, 4),
            b'J' | b'T' => int(false, 4),
            b'f' => (Kind::Float, 4),
            b'd' | b'n' => (Kind::Double, 8),
            b'i' => int(true, self.int_size(4)?),
            b'I' => int(false, self.int_size(4)?),
            b's' => (Kind::Sized, self.int_size(4)?),
            b'c' => {
                let start = self.at;
                let n = self.number(0).unwrap_or(0);
                if self.at == start {
                    return Err(self.err("missing size for format option 'c'"));
                }
                (Kind::Fixed, n)
            }
            b'z' => (Kind::Zero, 0),
            b'x' => (Kind::Padding, 1),
            b'X' => (Kind::Align, 0),
            b' ' => (Kind::Nothing, 0),
            b'<' | b'=' => {
                self.little = true;
                (Kind::Nothing, 0)
            }
            b'>' => {
                self.little = false;
                (Kind::Nothing, 0)
            }
            b'!' => {
                self.max_align = self.int_size(NATIVE_ALIGN)?;
                (Kind::Nothing, 0)
            }
            other => {
                return Err(self.err(&format!("invalid format option '{}'", other.escape_ascii())));
            }
        }))
    }

    /// The next option with the padding it needs when `total` bytes came
    /// before it.
    fn item(&mut self, total: usize) -> Result<Option<Item>, NativeError> {
        let Some((kind, size)) = self.option()? else {
            return Ok(None);
        };
        let mut align = size;
        if kind == Kind::Align {
            match self.option()? {
                Some((next, s)) if next != Kind::Fixed && s != 0 => align = s,
                _ => return Err(self.err("invalid next option for option 'X'")),
            }
        }
        let pad = if align <= 1 || kind == Kind::Fixed {
            0
        } else {
            let align = align.min(self.max_align);
            if !align.is_power_of_two() {
                return Err(self.err("format asks for alignment not power of 2"));
            }
            (align - (total & (align - 1))) & (align - 1)
        };
        Ok(Some(Item { kind, size, pad }))
    }
}

/// `n` as `size` bytes in the format's order, sign-extended past 8.
fn put_int(out: &mut Vec<u8>, n: u64, negative: bool, size: usize, little: bool) {
    let mut bytes: Vec<u8> = (0..size)
        .map(|i| {
            if i < 8 {
                (n >> (8 * i)) as u8
            } else if negative {
                0xFF
            } else {
                0
            }
        })
        .collect();
    if !little {
        bytes.reverse();
    }
    out.extend_from_slice(&bytes);
}

fn get_int(
    data: &[u8],
    size: usize,
    little: bool,
    signed: bool,
    fname: &str,
) -> Result<f64, NativeError> {
    let byte = |i: usize| if little { data[i] } else { data[size - 1 - i] };
    let mut n: u64 = 0;
    for i in 0..size.min(8) {
        n |= u64::from(byte(i)) << (8 * i);
    }
    if size < 8 {
        if signed {
            let shift = 64 - 8 * size as u32;
            return Ok(((n << shift) as i64 >> shift) as f64);
        }
        return Ok(n as f64);
    }
    if size > 8 {
        // the rest has to be what sign extension would put there
        let fill = if signed && (n as i64) < 0 { 0xFF } else { 0 };
        if (8..size).any(|i| byte(i) != fill) {
            return Err(NativeError::Message(format!(
                "invalid argument #2 to '{fname}' ({size}-byte integer does not fit into Lua Integer)"
            )));
        }
    }
    Ok(if signed { n as i64 as f64 } else { n as f64 })
}

pub(crate) fn string_pack(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let fmt = bytes_arg(ctx, args, 0, "pack")?;
    let mut f = Format::new(&fmt, "pack");
    let mut out: Vec<u8> = Vec::new();
    let mut arg = 1;
    ctx.charge(fmt.len() as u64)?;
    while let Some(item) = f.item(out.len())? {
        let grow = item.pad + item.size;
        if out.len() + grow > MAX_RESULT {
            return Err(f.err("format result too large"));
        }
        ctx.reserve(out.len() + grow)?;
        out.resize(out.len() + item.pad, 0);
        match item.kind {
            Kind::Int { signed } => {
                let x = num(ctx, args, arg, "pack")?;
                let size = item.size;
                let n = if !signed && x >= 9_223_372_036_854_775_808.0 {
                    x as u64
                } else {
                    (x as i64) as u64
                };
                if size < 8 {
                    let fits = if signed {
                        let lim = 1i64 << (size * 8 - 1);
                        (-lim..lim).contains(&(n as i64))
                    } else {
                        n < 1u64 << (size * 8)
                    };
                    if !fits {
                        let what = if signed { "integer" } else { "unsigned" };
                        return Err(NativeError::Message(format!(
                            "invalid argument #{} to 'pack' ({what} overflow)",
                            arg + 1
                        )));
                    }
                }
                put_int(&mut out, n, signed && (n as i64) < 0, size, f.little);
                arg += 1;
            }
            Kind::Float | Kind::Double => {
                let x = num(ctx, args, arg, "pack")?;
                let mut bytes = if item.kind == Kind::Float {
                    (x as f32).to_le_bytes().to_vec()
                } else {
                    x.to_le_bytes().to_vec()
                };
                if !f.little {
                    bytes.reverse();
                }
                out.extend_from_slice(&bytes);
                arg += 1;
            }
            Kind::Fixed => {
                let s = bytes_arg(ctx, args, arg, "pack")?;
                if s.len() > item.size {
                    return Err(NativeError::Message(format!(
                        "invalid argument #{} to 'pack' (string longer than given size)",
                        arg + 1
                    )));
                }
                out.extend_from_slice(&s);
                out.resize(out.len() + item.size - s.len(), 0);
                arg += 1;
            }
            Kind::Sized => {
                let s = bytes_arg(ctx, args, arg, "pack")?;
                if item.size < 8 && s.len() as u64 >= 1u64 << (item.size * 8) {
                    return Err(NativeError::Message(format!(
                        "invalid argument #{} to 'pack' (string length does not fit in given size)",
                        arg + 1
                    )));
                }
                if out.len() + item.size + s.len() > MAX_RESULT {
                    return Err(f.err("format result too large"));
                }
                ctx.reserve(out.len() + item.size + s.len())?;
                ctx.charge(s.len() as u64 / 64)?;
                put_int(&mut out, s.len() as u64, false, item.size, f.little);
                out.extend_from_slice(&s);
                arg += 1;
            }
            Kind::Zero => {
                let s = bytes_arg(ctx, args, arg, "pack")?;
                if s.contains(&0) {
                    return Err(NativeError::Message(format!(
                        "invalid argument #{} to 'pack' (string contains zeros)",
                        arg + 1
                    )));
                }
                if out.len() + s.len() + 1 > MAX_RESULT {
                    return Err(f.err("format result too large"));
                }
                ctx.reserve(out.len() + s.len() + 1)?;
                ctx.charge(s.len() as u64 / 64)?;
                out.extend_from_slice(&s);
                out.push(0);
                arg += 1;
            }
            Kind::Padding => out.push(0),
            Kind::Align | Kind::Nothing => {}
        }
    }
    Ok(smallvec![ctx.string_from_bytes(&out)])
}

pub(crate) fn string_packsize(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let fmt = bytes_arg(ctx, args, 0, "packsize")?;
    ctx.charge(fmt.len() as u64)?;
    let mut f = Format::new(&fmt, "packsize");
    let mut total: usize = 0;
    while let Some(item) = f.item(total)? {
        if matches!(item.kind, Kind::Sized | Kind::Zero) {
            return Err(f.err("variable-length format"));
        }
        total += item.pad + item.size;
        if total > MAX_RESULT {
            return Err(f.err("format result too large"));
        }
    }
    Ok(smallvec![Value::Number(total as f64)])
}

/// Bytes `a..b` of `s` as a string of their own.
fn slice(ctx: &mut NativeCtx<'_>, s: StrRef, a: usize, b: usize) -> Value {
    ctx.spend_bytes(b - a);
    Value::String(ctx.heap_mut().intern_slice(s, a, b))
}

pub(crate) fn string_unpack(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let fmt = bytes_arg(ctx, args, 0, "unpack")?;
    let data = str_arg(ctx, args, 1, "unpack")?;
    ctx.root(Value::String(data));
    let init = opt_int(ctx, args, 2, "unpack", 1)?;
    let len = ctx.heap().bytes(data).len() as i64;
    // before the start is the start
    let start = (if init < 0 { len + init + 1 } else { init } - 1).max(0);
    if start > len {
        return Err("invalid argument #3 to 'unpack' (initial position out of string)".into());
    }
    let mut pos = start as usize;
    let mut f = Format::new(&fmt, "unpack");
    let mut out = Rets::new();
    ctx.charge(fmt.len() as u64)?;
    let short =
        || NativeError::Message("invalid argument #2 to 'unpack' (data string too short)".into());
    while let Some(item) = f.item(pos)? {
        let bytes = ctx.heap().bytes(data);
        if item.pad + item.size > bytes.len() - pos {
            return Err(short());
        }
        pos += item.pad;
        let here = &bytes[pos..];
        match item.kind {
            Kind::Int { signed } => {
                out.push(Value::Number(get_int(
                    here, item.size, f.little, signed, "unpack",
                )?));
            }
            Kind::Float => {
                let mut b: [u8; 4] = here[..4].try_into().expect("4 bytes");
                if !f.little {
                    b.reverse();
                }
                out.push(Value::Number(f64::from(f32::from_le_bytes(b))));
            }
            Kind::Double => {
                let mut b: [u8; 8] = here[..8].try_into().expect("8 bytes");
                if !f.little {
                    b.reverse();
                }
                out.push(Value::Number(f64::from_le_bytes(b)));
            }
            Kind::Fixed => {
                out.push(slice(ctx, data, pos, pos + item.size));
            }
            Kind::Sized => {
                let n = get_int(here, item.size, f.little, false, "unpack")? as usize;
                if n > here.len() - item.size {
                    return Err(short());
                }
                out.push(slice(ctx, data, pos + item.size, pos + item.size + n));
                pos += n;
            }
            Kind::Zero => {
                let Some(n) = here.iter().position(|&b| b == 0) else {
                    return Err(NativeError::Message(
                        "invalid argument #2 to 'unpack' (unfinished string for format 'z')".into(),
                    ));
                };
                out.push(slice(ctx, data, pos, pos + n));
                pos += n + 1;
            }
            Kind::Padding | Kind::Align | Kind::Nothing => {}
        }
        pos += item.size;
    }
    out.push(Value::Number((pos + 1) as f64));
    Ok(out)
}
