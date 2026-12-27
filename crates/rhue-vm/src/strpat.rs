//! The pattern-matching half of the `string` library: `find`, `match`, `gmatch`
//! and `gsub` (see [`crate::pattern`] for the patterns).
//!
//! Positions are byte offsets, like Lua, and captures are the bytes they
//! cover, even when that cuts through a multi-byte character.

#![expect(
    clippy::cast_possible_truncation,
    reason = "string positions are script numbers, clamped to the string first"
)]

use std::cell::Cell;
use std::rc::Rc;

use smallvec::smallvec;

use crate::callback::Callback;
use crate::pattern::{self, Capture, Matcher, Start};
use crate::{BYTES_PER_INSTRUCTION, Meter, NativeCtx, NativeError, Rets, Value};

use crate::heap::StrRef;
use crate::stdlib::{bad_arg, bytes_arg, find_bytes, opt_int, str_arg};

type R = Result<Rets, NativeError>;

/// `bytes` as a script string, exactly (they don't have to be UTF-8).
fn str_value(ctx: &mut NativeCtx<'_>, bytes: &[u8]) -> Value {
    ctx.string_from_bytes(bytes)
}

fn capture_value(ctx: &mut NativeCtx<'_>, src: &[u8], c: Capture) -> Value {
    match c {
        Capture::Str(a, b) => str_value(ctx, &src[a..b]),
        Capture::Pos(p) => Value::Number((p + 1) as f64),
    }
}

/// [`capture_value`] out of a string the VM has.
fn capture_of(ctx: &mut NativeCtx<'_>, s: StrRef, c: Capture) -> Value {
    match c {
        Capture::Str(a, b) => {
            ctx.spend_bytes(b - a);
            Value::String(ctx.heap_mut().intern_slice(s, a, b))
        }
        Capture::Pos(p) => Value::Number((p + 1) as f64),
    }
}

/// Lua 5.4's `init` for `find`/`match`/`gmatch`: 1-based, negative from the
/// end. `None` when it starts past the end (nothing can match).
fn start_index(len: usize, init: i64) -> Option<usize> {
    let len = len as i64;
    let i = if init > 0 {
        init
    } else if init == 0 || init < -len {
        1
    } else {
        len + init + 1
    };
    (i <= len + 1).then_some((i - 1) as usize)
}

fn find_aux(ctx: &mut NativeCtx<'_>, args: &[Value], find: bool) -> R {
    let fname = if find { "find" } else { "match" };
    // neither gets copied, a script can go through a big string with a lot of
    // these. nothing in here runs the collector
    let s = str_arg(ctx, args, 0, fname)?;
    let pat = str_arg(ctx, args, 1, fname)?;
    let init = opt_int(ctx, args, 2, fname, 1)?;
    let Some(start) = start_index(ctx.heap().bytes(s).len(), init) else {
        return Ok(smallvec![Value::Nil]);
    };
    ctx.spend_bytes(ctx.heap().bytes(pat).len());
    let plain = find && args.get(3).is_some_and(|v| v.is_truthy());
    let meter = ctx.meter();
    let (src, p) = (ctx.heap().bytes(s), ctx.heap().bytes(pat));
    let found = if find && (plain || !pattern::has_specials(p)) {
        let at = if p.is_empty() {
            Ok(Some(start))
        } else {
            find_bytes(src, p, start, |n| meter.charge(n))
        };
        at.map(|at| at.map(|a| (a, a + p.len(), Vec::new())))
    } else {
        pattern::find(src, p, start, &meter)
    };
    ctx.return_budget(&meter);
    match found.map_err(|e| meter.fail(e))? {
        Some((a, b, mut caps)) => {
            let mut out = Rets::new();
            if find {
                out.push(Value::Number((a + 1) as f64));
                out.push(Value::Number(b as f64));
            } else if caps.is_empty() {
                caps.push(Capture::Str(a, b));
            }
            for c in caps {
                out.push(capture_of(ctx, s, c));
            }
            Ok(out)
        }
        None => Ok(smallvec![Value::Nil]),
    }
}

pub(crate) fn string_find(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    find_aux(ctx, args, true)
}

pub(crate) fn string_match(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    find_aux(ctx, args, false)
}

/// `string.gmatch(s, pattern [, init])`: an iterator over the matches.
pub(crate) fn string_gmatch(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let s = bytes_arg(ctx, args, 0, "gmatch")?;
    let pat = bytes_arg(ctx, args, 1, "gmatch")?;
    let init = opt_int(ctx, args, 2, "gmatch", 1)?;
    let start = start_index(s.len(), init).unwrap_or(s.len() + 1);
    let src: Rc<[u8]> = Rc::from(s);
    let pat: Rc<[u8]> = Rc::from(pat);
    let pos = Cell::new(start);
    let last: Cell<Option<usize>> = Cell::new(None);
    let iter = move |ctx: &mut NativeCtx<'_>, _: &[Value]| -> R {
        let meter = ctx.meter();
        let found = next_match(&src, &pat, pos.get(), last.get(), &meter);
        ctx.return_budget(&meter);
        match found.map_err(|e| meter.fail(e))? {
            Some((_, e, caps)) => {
                pos.set(e);
                last.set(Some(e));
                Ok(caps
                    .into_iter()
                    .map(|c| capture_value(ctx, &src, c))
                    .collect())
            }
            None => {
                pos.set(src.len() + 1);
                Ok(smallvec![Value::Nil])
            }
        }
    };
    Ok(smallvec![ctx.vm().native("gmatch_iter", Rc::new(iter))])
}

/// The next match for `gmatch` from byte `from`, skipping an empty one that
/// ends where the last match did.
fn next_match(
    src: &[u8],
    pat: &[u8],
    from: usize,
    last: Option<usize>,
    meter: &Meter,
) -> Result<Option<(usize, usize, Vec<Capture>)>, String> {
    let mut m = Matcher::new(src, pat, meter);
    let start = m.start(0);
    let mut s = from;
    while s <= src.len() {
        match m.next_start(start, s)? {
            Some(next) => s = next,
            None => break,
        }
        if let Some(e) = m.try_at(s, 0)?
            && Some(e) != last
        {
            return Ok(Some((s, e, m.captures(s, e)?)));
        }
        s += 1;
    }
    Ok(None)
}

/// `string.gsub(s, pattern, repl [, n])`.
pub(crate) fn string_gsub(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let s = bytes_arg(ctx, args, 0, "gsub")?;
    let pat = bytes_arg(ctx, args, 1, "gsub")?;
    let repl = args.get(2).copied().unwrap_or(Value::Nil);
    let repl_text = match repl {
        Value::String(_) | Value::Number(_) => Some(bytes_arg(ctx, args, 2, "gsub")?),
        Value::Table(_) | Value::Function(_) => None,
        other => return Err(bad_arg(3, "gsub", "string/function/table", other)),
    };
    let src = s.as_slice();
    let max = match args.get(3) {
        None | Some(Value::Nil) => usize::MAX,
        Some(_) => opt_int(ctx, args, 3, "gsub", 0)?.max(0) as usize,
    };
    let (anchor, p) = if pat.first() == Some(&b'^') {
        (true, 1)
    } else {
        (false, 0)
    };
    let meter = ctx.meter();
    let result = ctx.with_callback(repl, |ctx, repl| {
        gsub_loop(
            ctx,
            &meter,
            src,
            pat.as_slice(),
            p,
            anchor,
            max,
            repl,
            repl_text.as_deref(),
        )
    });
    ctx.return_budget(&meter);
    let (out, n) = result?;
    ctx.reserve(out.len())?;
    // nothing replaced, the subject comes back as it was
    let result = match args[0] {
        Value::String(_) if n == 0 => args[0],
        _ => str_value(ctx, &out),
    };
    Ok(smallvec![result, Value::Number(n as f64)])
}

#[allow(clippy::too_many_arguments)]
fn gsub_loop(
    ctx: &mut NativeCtx<'_>,
    meter: &Meter,
    src: &[u8],
    pat: &[u8],
    p: usize,
    anchor: bool,
    max: usize,
    repl: &mut Callback,
    repl_text: Option<&[u8]>,
) -> Result<(Vec<u8>, usize), NativeError> {
    let mut m = Matcher::new(src, pat, meter);
    let start = if anchor { Start::Anywhere } else { m.start(p) };
    let mut out: Vec<u8> = Vec::with_capacity(src.len());
    let mut paid = src.len();
    let (mut i, mut n) = (0usize, 0usize);
    let mut last: Option<usize> = None;
    while n < max {
        // copy over what can't start a match in one go
        match m.next_start(start, i).map_err(|e| meter.fail(e))? {
            Some(next) => {
                out.extend_from_slice(&src[i..next.min(src.len())]);
                i = next;
            }
            None => {
                out.extend_from_slice(&src[i..]);
                i = src.len();
                break;
            }
        }
        let found = m.try_at(i, p).map_err(|e| meter.fail(e))?;
        match found {
            Some(e) if Some(e) != last => {
                n += 1;
                add_value(ctx, &m, src, i, e, repl, repl_text, &mut out, &mut paid)?;
                i = e;
                last = Some(e);
            }
            _ if i < src.len() => {
                out.push(src[i]);
                i += 1;
            }
            _ => break,
        }
        if anchor {
            break;
        }
    }
    out.extend_from_slice(&src[i.min(src.len())..]);
    Ok((out, n))
}

/// `gsub`'s result is about to be `len` bytes long. A short replacement can
/// make it a lot bigger than the subject, so it's checked against the memory
/// limit and charged while it grows. `paid` is how much of it already was.
fn grow(
    ctx: &NativeCtx<'_>,
    meter: &Meter,
    len: usize,
    paid: &mut usize,
) -> Result<(), NativeError> {
    let new = len.saturating_sub(*paid);
    if new >= 4096 {
        ctx.reserve(len)?;
        meter
            .charge((new / BYTES_PER_INSTRUCTION) as u64)
            .map_err(|e| meter.fail(e))?;
        *paid = len;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn add_value(
    ctx: &mut NativeCtx<'_>,
    m: &Matcher<'_>,
    src: &[u8],
    s: usize,
    e: usize,
    repl: &mut Callback,
    repl_text: Option<&[u8]>,
    out: &mut Vec<u8>,
    paid: &mut usize,
) -> Result<(), NativeError> {
    if let Some(r) = repl_text {
        grow(ctx, m.meter, out.len() + r.len(), paid)?;
        // a long one can be a lot of captures that don't add up to much
        if r.len() >= 16 {
            m.meter
                .charge(r.len() as u64 / 16)
                .map_err(|e| m.meter.fail(e))?;
        }
        let mut k = 0;
        while k < r.len() {
            let c = r[k];
            k += 1;
            if c != b'%' {
                out.push(c);
                continue;
            }
            let d = r.get(k).copied().unwrap_or(0);
            k += 1;
            if d == b'%' {
                out.push(b'%');
            } else if d.is_ascii_digit() {
                let cap = if d == b'0' {
                    Capture::Str(s, e)
                } else {
                    m.capture_or_whole((d - b'1') as usize, s, e)?
                };
                match cap {
                    Capture::Str(a, b) => {
                        grow(ctx, m.meter, out.len() + b - a, paid)?;
                        out.extend_from_slice(&src[a..b]);
                    }
                    Capture::Pos(p) => out.extend_from_slice((p + 1).to_string().as_bytes()),
                }
            } else {
                return Err("invalid use of '%' in replacement string".into());
            }
        }
        return Ok(());
    }
    let value = match repl.func {
        Value::Table(t) => {
            let key = capture_value(ctx, src, m.first_capture(s, e)?);
            ctx.heap().table(t).get(key)
        }
        _ => {
            let caps: Vec<Value> = m
                .captures(s, e)?
                .into_iter()
                .map(|c| capture_value(ctx, src, c))
                .collect();
            // the replacement function runs on the script's budget, so it goes
            // back to the VM for the call
            ctx.return_budget(m.meter);
            let called = ctx.callback(repl, &caps, |&v| v);
            ctx.refill(m.meter);
            called?
        }
    };
    match value {
        Value::Nil | Value::Bool(false) => out.extend_from_slice(&src[s..e]),
        Value::String(r) => {
            let len = ctx.heap().bytes(r).len();
            grow(ctx, m.meter, out.len() + len, paid)?;
            out.extend_from_slice(ctx.heap().bytes(r));
        }
        Value::Number(x) => out.extend_from_slice(rhue_bytecode::format_number(x).as_bytes()),
        other => {
            return Err(NativeError::Message(format!(
                "invalid replacement value (a {})",
                other.type_name()
            )));
        }
    }
    Ok(())
}
