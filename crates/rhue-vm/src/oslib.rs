//! The `utf8` library and the side-effect-free part of `os`: `time`, `clock`,
//! `date` and `difftime`. Nothing in here touches files, processes or the
//! environment, so it's safe in a sandbox. Dates are UTC (there's no time zone
//! database), and `os.clock` counts seconds since the VM was made.

#![expect(
    clippy::cast_possible_truncation,
    reason = "dates and utf8 positions are script numbers turned into indices, range-checked first"
)]

use std::rc::Rc;

use smallvec::smallvec;

use crate::stdlib::{bad_arg, opt_int, str_arg, text_arg};
use crate::{NativeCtx, NativeError, Rets, Table, Value, Vm};

type R = Result<Rets, NativeError>;

pub(crate) fn install(vm: &mut Vm) {
    let os = crate::stdlib::library(
        vm,
        &[
            ("time", Rc::new(os_time)),
            ("clock", Rc::new(os_clock)),
            ("date", Rc::new(os_date)),
            ("difftime", Rc::new(os_difftime)),
        ],
    );
    vm.set_global("os", os);
    let utf8 = crate::stdlib::library(
        vm,
        &[
            ("char", Rc::new(utf8_char)),
            ("codepoint", Rc::new(utf8_codepoint)),
            ("len", Rc::new(utf8_len)),
            ("offset", Rc::new(utf8_offset)),
            ("codes", Rc::new(utf8_codes)),
        ],
    );
    // one character's worth of bytes, as a pattern (Luau's)
    if let Value::Table(t) = utf8 {
        let key = vm.string("charpattern");
        let pattern = Value::String(
            vm.heap_mut()
                .intern_bytes(b"[\0-\x7F\xC2-\xF4][\x80-\xBF]*"),
        );
        vm.heap_mut().with_table(t, |t| {
            let _ = t.set(key, pattern);
        });
    }
    vm.set_global("utf8", utf8);
}

// ─ os ────────────────────────────────────────────────────────────────────────

/// What the error says when there's no clock to read.
const NO_CLOCK: &str =
    "there's no clock to read here, the host needs to give the engine one (Engine::set_clock)";

/// Whole seconds since the Unix epoch.
fn now(ctx: &mut NativeCtx<'_>) -> Result<f64, NativeError> {
    let t = ctx.vm().wall_time().ok_or(NO_CLOCK)?;
    Ok(t.as_secs() as f64)
}

fn os_clock(ctx: &mut NativeCtx<'_>, _: &[Value]) -> R {
    let t = ctx.vm().uptime().ok_or(NO_CLOCK)?;
    Ok(smallvec![Value::Number(t.as_secs_f64())])
}

/// Days since 1970-01-01 for a proleptic Gregorian date (Howard Hinnant's
/// `days_from_civil`). In `i128`, so no date a script can write overflows.
fn days_from_civil(y: i128, m: i128, d: i128) -> i128 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The inverse: (year, month, day).
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if m <= 2 {
            yoe + era * 400 + 1
        } else {
            yoe + era * 400
        },
        m,
        d,
    )
}

/// `os.time([t])`, now or the UTC time a date table describes (fields can be
/// out of range: `{year = 2026, month = 13, day = 1}` is January 2027). `nil`
/// for a day before 1970, or a field that doesn't fit in C's `int`.
fn os_time(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let t = match args.first().copied() {
        None | Some(Value::Nil) => return Ok(smallvec![Value::Number(now(ctx)?)]),
        Some(Value::Table(t)) => t,
        Some(other) => return Err(bad_arg(1, "time", "table", other)),
    };
    let mut fits = true;
    // anything that isn't a number counts as missing, like Luau's
    let mut field = |name: &str, default: Option<i64>| -> Result<i128, NativeError> {
        let key = ctx.string(name);
        let v = ctx.heap().table(t).get(key);
        match crate::stdlib::to_number(ctx.heap(), v) {
            Some(n) => {
                fits &= (f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&n.trunc());
                Ok((n as i64).into())
            }
            None => default.map(i128::from).ok_or_else(|| {
                NativeError::Message(format!("field '{name}' missing in date table"))
            }),
        }
    };
    let year = field("year", None)?;
    let month = field("month", None)?;
    let day = field("day", None)?;
    let hour = field("hour", Some(12))?;
    let min = field("min", Some(0))?;
    let sec = field("sec", Some(0))?;
    // normalize the month so `days_from_civil` sees 1..=12
    let (year, month) = (
        year + (month - 1).div_euclid(12),
        (month - 1).rem_euclid(12) + 1,
    );
    let days = days_from_civil(year, month, 1) + day - 1;
    let secs = days * 86_400 + hour * 3600 + min * 60 + sec;
    if !fits || days < 0 || secs < 0 {
        return Ok(smallvec![Value::Nil]);
    }
    Ok(smallvec![Value::Number(secs as f64)])
}

struct DateParts {
    year: i64,
    month: i64,
    day: i64,
    hour: i64,
    min: i64,
    sec: i64,
    /// 1 = Sunday
    wday: i64,
    yday: i64,
}

fn date_parts(t: i64) -> DateParts {
    let days = t.div_euclid(86_400);
    let rem = t.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    DateParts {
        year,
        month,
        day,
        hour: rem / 3600,
        min: rem % 3600 / 60,
        sec: rem % 60,
        // 1970-01-01 was a Thursday (5 with Sunday = 1)
        wday: (days + 4).rem_euclid(7) + 1,
        yday: (i128::from(days) - days_from_civil(year.into(), 1, 1) + 1) as i64,
    }
}

const DAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];
const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// `os.date([format [, time]])`, always UTC (a leading `!` is fine). `*t` gives
/// a table, otherwise `strftime`-style `%` directives: `a A b B c d H I j m M p
/// S U w W x X y Y z Z %`. `nil` for a time it can't do: a year
/// past about 30 million, or one before 1970 without the `!`.
fn os_date(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let fmt = match args.first() {
        None | Some(Value::Nil) => "%c".to_string(),
        Some(_) => text_arg(ctx, args, 0, "date")?,
    };
    let (utc, fmt) = match fmt.strip_prefix('!') {
        Some(rest) => (true, rest),
        None => (false, fmt.as_str()),
    };
    let t = match args.get(1) {
        None | Some(Value::Nil) => now(ctx)?,
        Some(_) => crate::stdlib::num(ctx, args, 1, "date")?.trunc(),
    };
    // about the year 30 million, so the sums below can't overflow
    if !(-1e15..=1e15).contains(&t) || (t < 0.0 && !utc) {
        return Ok(smallvec![Value::Nil]);
    }
    let d = date_parts(t as i64);
    if fmt == "*t" {
        let mut table = Table::with_capacity(0, 9);
        for (name, v) in [
            ("year", d.year),
            ("month", d.month),
            ("day", d.day),
            ("hour", d.hour),
            ("min", d.min),
            ("sec", d.sec),
            ("wday", d.wday),
            ("yday", d.yday),
        ] {
            let k = ctx.string(name);
            let _ = table.set(k, Value::Number(v as f64));
        }
        let k = ctx.string("isdst");
        let _ = table.set(k, Value::Bool(false));
        return Ok(smallvec![ctx.new_table(table)]);
    }
    let mut out = String::new();
    let mut chars = fmt.chars();
    ctx.spend(fmt.len() as u64 / 4);
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let day_name = DAYS[(d.wday - 1) as usize];
        let month_name = MONTHS[(d.month - 1) as usize];
        let hour12 = if d.hour % 12 == 0 { 12 } else { d.hour % 12 };
        // some of these are a lot longer than what they're written as
        ctx.reserve(out.len())?;
        match chars.next() {
            Some('a') => out.push_str(&day_name[..3]),
            Some('A') => out.push_str(day_name),
            Some('b') => out.push_str(&month_name[..3]),
            Some('B') => out.push_str(month_name),
            Some('c') => out.push_str(&format!(
                "{} {} {:2} {:02}:{:02}:{:02} {}",
                &day_name[..3],
                &month_name[..3],
                d.day,
                d.hour,
                d.min,
                d.sec,
                d.year
            )),
            Some('d') => out.push_str(&format!("{:02}", d.day)),
            Some('H') => out.push_str(&format!("{:02}", d.hour)),
            Some('I') => out.push_str(&format!("{hour12:02}")),
            Some('j') => out.push_str(&format!("{:03}", d.yday)),
            Some('m') => out.push_str(&format!("{:02}", d.month)),
            Some('M') => out.push_str(&format!("{:02}", d.min)),
            Some('p') => out.push_str(if d.hour < 12 { "AM" } else { "PM" }),
            Some('S') => out.push_str(&format!("{:02}", d.sec)),
            // weeks of the year, from its first Sunday (`W` is Monday)
            Some('U') => out.push_str(&format!("{:02}", (d.yday + 7 - d.wday) / 7)),
            Some('W') => out.push_str(&format!("{:02}", (d.yday + 6 - (d.wday + 5) % 7) / 7)),
            Some('w') => out.push_str(&(d.wday - 1).to_string()),
            Some('x') => out.push_str(&format!(
                "{:02}/{:02}/{:02}",
                d.month,
                d.day,
                d.year.rem_euclid(100)
            )),
            Some('X') => out.push_str(&format!("{:02}:{:02}:{:02}", d.hour, d.min, d.sec)),
            Some('y') => out.push_str(&format!("{:02}", d.year.rem_euclid(100))),
            Some('Y') => out.push_str(&d.year.to_string()),
            Some('z') => out.push_str("+0000"),
            Some('Z') => out.push_str("GMT"),
            // one at the very end is just a `%`
            Some('%') | None => out.push('%'),
            Some(other) => {
                return Err(NativeError::Message(format!(
                    "invalid conversion specifier '%{other}'"
                )));
            }
        }
    }
    Ok(smallvec![ctx.string(&out)])
}

fn os_difftime(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let a = crate::stdlib::num(ctx, args, 0, "difftime")?;
    let b = match args.get(1) {
        None | Some(Value::Nil) => 0.0,
        Some(_) => crate::stdlib::num(ctx, args, 1, "difftime")?,
    };
    // whole seconds, like Luau's
    Ok(smallvec![Value::Number(a.trunc() - b.trunc())])
}

// ─ utf8 ──────────────────────────────────────────────────────────────────────

fn utf8_char(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let mut out = String::new();
    for i in 0..args.len() {
        let c = crate::stdlib::int(ctx, args, i, "char")?;
        let ch = u32::try_from(c)
            .ok()
            .and_then(char::from_u32)
            .ok_or_else(|| {
                NativeError::Message(format!(
                    "invalid argument #{} to 'char' (value out of range)",
                    i + 1
                ))
            })?;
        out.push(ch);
    }
    Ok(smallvec![ctx.string(&out)])
}

/// The character starting at byte `k`, if a valid one does.
fn char_at(b: &[u8], k: usize) -> Option<char> {
    let n = match *b.get(k)? {
        0..=0x7F => 1,
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => return None,
    };
    std::str::from_utf8(b.get(k..k + n)?).ok()?.chars().next()
}

/// 1-based, negative from the end (Lua's `posrelat`), as a 0-based offset that
/// might be one past the end or negative.
fn rel(i: i64, len: usize) -> i64 {
    if i >= 0 { i - 1 } else { len as i64 + i }
}

fn utf8_codepoint(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let s = str_arg(ctx, args, 0, "codepoint")?;
    let s = ctx.heap().bytes(s);
    let i = opt_int(ctx, args, 1, "codepoint", 1)?;
    let i0 = rel(i, s.len());
    let j0 = rel(opt_int(ctx, args, 2, "codepoint", i)?, s.len());
    if i0 < 0 {
        return Err("bad argument #2 to 'codepoint' (out of bounds)".into());
    }
    if j0 >= s.len() as i64 {
        return Err("bad argument #3 to 'codepoint' (out of bounds)".into());
    }
    let mut out = Rets::new();
    let mut k = i0 as usize;
    while (k as i64) <= j0 {
        let Some(c) = char_at(s, k) else {
            return Err("invalid UTF-8 code".into());
        };
        out.push(Value::Number(c as u32 as f64));
        k += c.len_utf8();
    }
    ctx.spend(out.len() as u64 / 8);
    Ok(out)
}

/// `utf8.len(s [, i [, j]])`, characters starting in bytes `i..=j`, or `nil,
/// position` if `i` is inside a character.
fn utf8_len(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let s = str_arg(ctx, args, 0, "len")?;
    let s = ctx.heap().bytes(s);
    let i0 = rel(opt_int(ctx, args, 1, "len", 1)?, s.len());
    let j0 = rel(opt_int(ctx, args, 2, "len", -1)?, s.len());
    if i0 < 0 || i0 > s.len() as i64 {
        return Err("bad argument #2 to 'len' (initial position out of bounds)".into());
    }
    if j0 >= s.len() as i64 {
        return Err("bad argument #3 to 'len' (final position out of bounds)".into());
    }
    let mut n = 0u64;
    let mut k = i0 as usize;
    while (k as i64) <= j0 {
        match char_at(s, k) {
            Some(c) => {
                n += 1;
                k += c.len_utf8();
            }
            None => {
                ctx.spend(n / 8);
                return Ok(smallvec![Value::Nil, Value::Number((k + 1) as f64)]);
            }
        }
    }
    ctx.spend(n / 8);
    Ok(smallvec![Value::Number(n as f64)])
}

/// `utf8.offset(s, n [, i])`, the byte position where the `n`-th character
/// (counting from the one at `i`) starts.
fn utf8_offset(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let s = str_arg(ctx, args, 0, "offset")?;
    let b = ctx.heap().bytes(s);
    let len = b.len() as i64;
    let mut n = crate::stdlib::int(ctx, args, 1, "offset")?;
    let default = if n >= 0 { 1 } else { len + 1 };
    let mut i = rel(opt_int(ctx, args, 2, "offset", default)?, b.len());
    if i < 0 || i > len {
        return Err("bad argument #3 to 'offset' (position out of bounds)".into());
    }
    let cont = |i: i64| i < len && (b[i as usize] & 0xC0) == 0x80;
    let from = i;
    if n == 0 {
        while i > 0 && cont(i) {
            i -= 1;
        }
        ctx.spend(from.abs_diff(i) / 8);
        return Ok(smallvec![Value::Number((i + 1) as f64)]);
    }
    if cont(i) {
        return Err("initial position is a continuation byte".into());
    }
    if n < 0 {
        while n < 0 && i > 0 {
            i -= 1;
            while i > 0 && cont(i) {
                i -= 1;
            }
            n += 1;
        }
    } else {
        n -= 1;
        while n > 0 && i < len {
            i += 1;
            while cont(i) {
                i += 1;
            }
            n -= 1;
        }
    }
    ctx.spend(from.abs_diff(i) / 8);
    Ok(if n == 0 {
        smallvec![Value::Number((i + 1) as f64)]
    } else {
        smallvec![Value::Nil]
    })
}

/// `for pos, code in utf8.codes(s)`.
fn utf8_codes(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let s = Value::String(str_arg(ctx, args, 0, "codes")?);
    ctx.root(s);
    let iter = ctx.vm().native(
        "codes_iter",
        Rc::new(|ctx: &mut NativeCtx<'_>, args: &[Value]| -> R {
            let s = str_arg(ctx, args, 0, "codes")?;
            let s = ctx.heap().bytes(s);
            let pos = crate::stdlib::int(ctx, args, 1, "codes")?;
            // skip the character at `pos` (1-based), then report the next
            let mut k = pos.max(0) as usize;
            if pos > 0 {
                let Some(c) = char_at(s, k - 1) else {
                    return Err("invalid UTF-8 code".into());
                };
                k = k - 1 + c.len_utf8();
            }
            match char_at(s, k) {
                Some(c) => Ok(smallvec![
                    Value::Number((k + 1) as f64),
                    Value::Number(c as u32 as f64)
                ]),
                None if k < s.len() => Err("invalid UTF-8 code".into()),
                None => Ok(smallvec![Value::Nil]),
            }
        }),
    );
    Ok(smallvec![iter, s, Value::Number(0.0)])
}
