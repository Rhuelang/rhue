//! The standard library: base functions plus the `table`, `string` and `math`
//! libraries (`coroutine` is in `coroutine.rs`). Error messages follow Luau's
//! wording.
//!
//! The pattern functions (`find`, `match`, `gmatch`, `gsub`) are in
//! `strpat.rs`. Not here at all: `io` and the bits of `os` that touch the
//! system.

#![expect(
    clippy::cast_possible_truncation,
    reason = "script numbers become indices and counts all over here, each one range-checked or clamped first"
)]

use std::cell::Cell;
use std::f64::consts;
use std::rc::Rc;

use crate::heap::{Heap, StrRef};
use crate::table::{InvalidKey, SKIPS_PER_INSTRUCTION};
use crate::{BYTES_PER_INSTRUCTION, NativeCtx, NativeError, Rets, Special, Table, Value, Vm};
use smallvec::smallvec;

use crate::meta::Event;

type R = Result<Rets, NativeError>;

pub(crate) fn install(vm: &mut Vm) {
    // ─ Base ──────────────────────────────────────────────────────────────────
    vm.register_native("print", Rc::new(print));
    vm.register_native("type", Rc::new(type_));
    vm.register_native("typeof", Rc::new(typeof_));
    vm.register_native("tostring", Rc::new(tostring));
    vm.register_native("tonumber", Rc::new(tonumber));
    vm.register_native("error", Rc::new(error));
    vm.register_native("assert", Rc::new(assert));
    vm.register_native("select", Rc::new(select));
    vm.register_native("rawequal", Rc::new(rawequal));
    vm.register_native("rawget", Rc::new(rawget));
    vm.register_native("rawset", Rc::new(rawset));
    vm.register_native("rawlen", Rc::new(rawlen));
    vm.register_native("setmetatable", Rc::new(setmetatable));
    vm.register_native("getmetatable", Rc::new(getmetatable));
    vm.register_native("unpack", Rc::new(unpack));
    vm.register_native("collectgarbage", Rc::new(collectgarbage));
    vm.register_native("gcinfo", Rc::new(gcinfo));
    vm.register_special("pcall", Special::Pcall);
    vm.register_special_native("xpcall", Special::Xpcall, Rc::new(xpcall));

    // what Luau has, so scripts that check for it take the Luau branch
    let version = vm.string("Luau");
    vm.set_global("_VERSION", version);

    let next_fn = vm.native("next", Rc::new(next));
    vm.keep_alive(next_fn);
    if let Value::Function(f) = next_fn {
        vm.next_fn = Some(f);
    }
    vm.set_global("next", next_fn);
    vm.register_native(
        "pairs",
        Rc::new(move |_ctx, args| {
            let t = args.first().copied().unwrap_or(Value::Nil);
            if !matches!(t, Value::Table(_)) {
                return Err(bad_arg(1, "pairs", "table", t));
            }
            Ok(smallvec![next_fn, t, Value::Nil])
        }),
    );
    let ipairs_iter = vm.native("ipairs_iter", Rc::new(ipairs_iter));
    vm.keep_alive(ipairs_iter);
    if let Value::Function(f) = ipairs_iter {
        vm.heap_mut().set_fast(f, crate::fastcall::ipairs_iter);
        vm.ipairs_fn = Some(f);
    }
    vm.register_native(
        "ipairs",
        Rc::new(move |_ctx, args| {
            let t = args.first().copied().unwrap_or(Value::Nil);
            if !matches!(t, Value::Table(_)) {
                return Err(bad_arg(1, "ipairs", "table", t));
            }
            Ok(smallvec![ipairs_iter, t, Value::Number(0.0)])
        }),
    );

    // ─ Libraries ─────────────────────────────────────────────────────────────
    let table = library(
        vm,
        &[
            ("insert", Rc::new(table_insert)),
            ("remove", Rc::new(table_remove)),
            ("concat", Rc::new(table_concat)),
            ("unpack", Rc::new(unpack)),
            ("pack", Rc::new(table_pack)),
            ("clear", Rc::new(table_clear)),
            ("find", Rc::new(table_find)),
            ("create", Rc::new(table_create)),
            ("move", Rc::new(table_move)),
            ("sort", Rc::new(table_sort)),
            ("freeze", Rc::new(table_freeze)),
            ("isfrozen", Rc::new(table_isfrozen)),
            ("clone", Rc::new(table_clone)),
        ],
    );
    vm.set_global("table", table);

    let string = library(
        vm,
        &[
            ("len", Rc::new(string_len)),
            ("sub", Rc::new(string_sub)),
            (
                "upper",
                Rc::new(|ctx, args| {
                    string_map(
                        ctx,
                        args,
                        "upper",
                        str::to_uppercase,
                        <[u8]>::to_ascii_uppercase,
                    )
                }),
            ),
            (
                "lower",
                Rc::new(|ctx, args| {
                    string_map(
                        ctx,
                        args,
                        "lower",
                        str::to_lowercase,
                        <[u8]>::to_ascii_lowercase,
                    )
                }),
            ),
            (
                "reverse",
                Rc::new(|ctx, args| {
                    string_map(
                        ctx,
                        args,
                        "reverse",
                        |s| s.chars().rev().collect(),
                        |b| b.iter().rev().copied().collect(),
                    )
                }),
            ),
            ("rep", Rc::new(string_rep)),
            ("byte", Rc::new(string_byte)),
            ("char", Rc::new(string_char)),
            ("find", Rc::new(crate::strpat::string_find)),
            ("match", Rc::new(crate::strpat::string_match)),
            ("gmatch", Rc::new(crate::strpat::string_gmatch)),
            ("gsub", Rc::new(crate::strpat::string_gsub)),
            ("split", Rc::new(string_split)),
            ("format", Rc::new(string_format)),
            ("pack", Rc::new(crate::strpack::string_pack)),
            ("unpack", Rc::new(crate::strpack::string_unpack)),
            ("packsize", Rc::new(crate::strpack::string_packsize)),
        ],
    );
    let Value::Table(string_ref) = string else {
        unreachable!()
    };
    vm.set_string_methods(string_ref);
    vm.set_global("string", string);

    let seed = Rc::new(Cell::new(0x2545_F491_4F6C_DD1Du64));
    let (s1, s2) = (seed.clone(), seed);
    let math = library(
        vm,
        &[
            ("abs", Rc::new(|ctx, a| math1(ctx, a, "abs", f64::abs))),
            (
                "floor",
                Rc::new(|ctx, a| math1(ctx, a, "floor", f64::floor)),
            ),
            ("ceil", Rc::new(|ctx, a| math1(ctx, a, "ceil", f64::ceil))),
            ("sqrt", Rc::new(|ctx, a| math1(ctx, a, "sqrt", f64::sqrt))),
            ("exp", Rc::new(|ctx, a| math1(ctx, a, "exp", f64::exp))),
            ("sin", Rc::new(|ctx, a| math1(ctx, a, "sin", f64::sin))),
            ("cos", Rc::new(|ctx, a| math1(ctx, a, "cos", f64::cos))),
            ("tan", Rc::new(|ctx, a| math1(ctx, a, "tan", f64::tan))),
            ("asin", Rc::new(|ctx, a| math1(ctx, a, "asin", f64::asin))),
            ("acos", Rc::new(|ctx, a| math1(ctx, a, "acos", f64::acos))),
            ("atan", Rc::new(|ctx, a| math1(ctx, a, "atan", f64::atan))),
            (
                "atan2",
                Rc::new(|ctx, a| math2(ctx, a, "atan2", f64::atan2)),
            ),
            ("sinh", Rc::new(|ctx, a| math1(ctx, a, "sinh", f64::sinh))),
            ("cosh", Rc::new(|ctx, a| math1(ctx, a, "cosh", f64::cosh))),
            ("tanh", Rc::new(|ctx, a| math1(ctx, a, "tanh", f64::tanh))),
            ("pow", Rc::new(|ctx, a| math2(ctx, a, "pow", f64::powf))),
            (
                "log10",
                Rc::new(|ctx, a| math1(ctx, a, "log10", f64::log10)),
            ),
            (
                "deg",
                Rc::new(|ctx, a| math1(ctx, a, "deg", f64::to_degrees)),
            ),
            (
                "rad",
                Rc::new(|ctx, a| math1(ctx, a, "rad", f64::to_radians)),
            ),
            ("modf", Rc::new(math_modf)),
            ("frexp", Rc::new(math_frexp)),
            ("ldexp", Rc::new(math_ldexp)),
            ("map", Rc::new(math_map)),
            (
                "round",
                Rc::new(|ctx, a| math1(ctx, a, "round", f64::round)),
            ),
            (
                "sign",
                Rc::new(|ctx, a| {
                    math1(ctx, a, "sign", |x| {
                        if x > 0.0 {
                            1.0
                        } else if x < 0.0 {
                            -1.0
                        } else {
                            0.0
                        }
                    })
                }),
            ),
            (
                "isnan",
                Rc::new(|ctx, a| math_is(ctx, a, "isnan", f64::is_nan)),
            ),
            (
                "isinf",
                Rc::new(|ctx, a| math_is(ctx, a, "isinf", f64::is_infinite)),
            ),
            (
                "isfinite",
                Rc::new(|ctx, a| math_is(ctx, a, "isfinite", f64::is_finite)),
            ),
            ("log", Rc::new(math_log)),
            ("fmod", Rc::new(math_fmod)),
            ("min", Rc::new(|ctx, a| math_fold(ctx, a, "min", smaller))),
            ("max", Rc::new(|ctx, a| math_fold(ctx, a, "max", larger))),
            ("clamp", Rc::new(math_clamp)),
            ("lerp", Rc::new(math_lerp)),
            ("noise", Rc::new(math_noise)),
            ("random", Rc::new(move |ctx, a| math_random(ctx, &s1, a))),
            (
                "randomseed",
                Rc::new(move |ctx, a| {
                    let x = num(ctx, a, 0, "randomseed")?;
                    s2.set((x.to_bits() ^ 0x9E37_79B9_7F4A_7C15) | 1);
                    Ok(smallvec![])
                }),
            ),
        ],
    );
    if let Value::Table(m) = math {
        for (name, n) in [
            ("pi", consts::PI),
            ("tau", consts::TAU),
            ("e", consts::E),
            ("phi", PHI),
            ("sqrt2", consts::SQRT_2),
            ("huge", f64::INFINITY),
            ("nan", f64::NAN),
        ] {
            let key = vm.string(name);
            vm.heap_mut()
                .with_table(m, |t| t.set(key, Value::Number(n)).is_ok());
        }
    }
    vm.set_global("math", math);
    crate::coroutine::install(vm);
    crate::oslib::install(vm);
    crate::bitlib::install(vm);
    crate::buffer::install(vm);
    crate::debuglib::install(vm);
    crate::vectorlib::install(vm);
}

pub(crate) fn library(vm: &mut Vm, entries: &[(&str, crate::NativeFn)]) -> Value {
    let mut table = Table::default();
    for (name, func) in entries {
        let key = vm.string(name);
        let f = vm.native(name, func.clone());
        let _ = table.set(key, f);
    }
    let t = vm.heap_mut().alloc_table(table);
    vm.add_library(t);
    Value::Table(t)
}

// ─ Deprecated ────────────────────────────────────────────────────────────────

/// Luau functions Luau itself deprecated. Nothing in here is there unless the
/// host turns it on with [`Vm::allow_deprecated`], one at a time, for older
/// scripts that still use them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Deprecated {
    /// `table.getn(t)`, the same as `#t`.
    TableGetn,
    /// `table.maxn(t)`, the biggest positive number key (0 if there's none).
    TableMaxn,
    /// `table.foreach(t, f)`, `f(k, v)` for each pair, stopping at the first
    /// call that returns something other than nil, and returning that.
    TableForeach,
    /// `table.foreachi(t, f)`, the same as `foreach` over `1..#t`.
    TableForeachi,
}

impl Deprecated {
    /// Every one of them.
    pub const ALL: [Self; 4] = [
        Self::TableGetn,
        Self::TableMaxn,
        Self::TableForeach,
        Self::TableForeachi,
    ];

    /// The library it goes in and its name there.
    pub const fn path(self) -> (&'static str, &'static str) {
        match self {
            Self::TableGetn => ("table", "getn"),
            Self::TableMaxn => ("table", "maxn"),
            Self::TableForeach => ("table", "foreach"),
            Self::TableForeachi => ("table", "foreachi"),
        }
    }

    /// Its type, in Luau syntax.
    pub const fn luau_type(self) -> &'static str {
        match self {
            Self::TableGetn => "<T>({T}) -> number",
            Self::TableMaxn => "<K, V>({[K]: V}) -> number",
            Self::TableForeach => "<K, V>({[K]: V}, (K, V) -> any) -> any",
            Self::TableForeachi => "<T>({T}, (number, T) -> any) -> any",
        }
    }

    pub(crate) fn native(self) -> crate::NativeFn {
        match self {
            Self::TableGetn => Rc::new(table_getn),
            Self::TableMaxn => Rc::new(table_maxn),
            Self::TableForeach => Rc::new(table_foreach),
            Self::TableForeachi => Rc::new(table_foreachi),
        }
    }
}

fn table_getn(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let t = table_arg(args, 0, "getn")?;
    Ok(smallvec![Value::Number(ctx.heap().table(t).len() as f64)])
}

fn table_maxn(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let t = table_arg(args, 0, "maxn")?;
    ctx.spend_bytes(ctx.heap().table(t).bytes());
    let mut max = 0.0f64;
    ctx.heap().table(t).for_each_entry(|k, _| {
        if let Value::Number(n) = k
            && n > max
        {
            max = n;
        }
    });
    Ok(smallvec![Value::Number(max)])
}

fn table_foreach(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let t = table_arg(args, 0, "foreach")?;
    let f = function_arg(args, 1, "foreach")?;
    ctx.with_callback(f, |ctx, f| {
        let mut key = Value::Nil;
        loop {
            let Some((k, v)) = next_entry(ctx, t, key)? else {
                return Ok(smallvec![]);
            };
            // f can take them out of the table
            ctx.root(k);
            ctx.root(v);
            let r = ctx.callback(f, &[k, v], |&r| r)?;
            if r != Value::Nil {
                return Ok(smallvec![r]);
            }
            key = k;
        }
    })
}

fn table_foreachi(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let t = table_arg(args, 0, "foreachi")?;
    let f = function_arg(args, 1, "foreachi")?;
    // the length is taken once up front, like Lua's
    let n = ctx.heap().table(t).len();
    ctx.with_callback(f, |ctx, f| {
        for i in 1..=n {
            let v = ctx.heap().table(t).get_int(i);
            ctx.root(v);
            let r = ctx.callback(f, &[Value::Number(i as f64), v], |&r| r)?;
            if r != Value::Nil {
                return Ok(smallvec![r]);
            }
        }
        Ok(smallvec![])
    })
}

fn function_arg(args: &[Value], i: usize, fname: &str) -> Result<Value, NativeError> {
    match args.get(i).copied().unwrap_or(Value::Nil) {
        f @ Value::Function(_) => Ok(f),
        other => Err(bad_arg(i + 1, fname, "function", other)),
    }
}

// ─ Argument Helpers ──────────────────────────────────────────────────────────

pub(crate) fn bad_arg(n: usize, fname: &str, expected: &str, got: Value) -> NativeError {
    NativeError::Message(format!(
        "invalid argument #{n} to '{fname}' ({expected} expected, got {})",
        got.type_name()
    ))
}

pub(crate) fn arg(args: &[Value], i: usize, fname: &str) -> Result<Value, NativeError> {
    args.get(i)
        .copied()
        .ok_or_else(|| NativeError::Message(format!("missing argument #{} to '{fname}'", i + 1)))
}

/// A number, or a string that `tonumber` would turn into one.
#[inline]
pub(crate) fn num(
    ctx: &NativeCtx<'_>,
    args: &[Value],
    i: usize,
    fname: &str,
) -> Result<f64, NativeError> {
    match args.get(i) {
        Some(Value::Number(n)) => Ok(*n),
        other => num_from(ctx.heap(), other.copied().unwrap_or(Value::Nil), i, fname),
    }
}

#[cold]
#[inline(never)]
fn num_from(heap: &Heap, v: Value, i: usize, fname: &str) -> Result<f64, NativeError> {
    to_number(heap, v).ok_or_else(|| bad_arg(i + 1, fname, "number", v))
}

/// The longest string arithmetic and builtins take as a number. They don't
/// charge for reading it, so it can't be huge (`tonumber` takes any).
const MAX_NUMBER_TEXT: usize = 1024;

/// `v` as a number, if it's one or a string that holds one.
pub(crate) fn to_number(heap: &Heap, v: Value) -> Option<f64> {
    match v {
        Value::Number(n) => Some(n),
        Value::String(s) if heap.bytes(s).len() <= MAX_NUMBER_TEXT => parse_number(heap.text(s)?),
        _ => None,
    }
}

/// [`num`] with the fraction cut off, like Luau. NaN is 0, and anything too big
/// is the closest that fits.
#[expect(
    clippy::cast_possible_truncation,
    reason = "cutting it off is the point"
)]
pub(crate) fn int(
    ctx: &NativeCtx<'_>,
    args: &[Value],
    i: usize,
    fname: &str,
) -> Result<i64, NativeError> {
    Ok(num(ctx, args, i, fname)? as i64)
}

pub(crate) fn opt_int(
    ctx: &NativeCtx<'_>,
    args: &[Value],
    i: usize,
    fname: &str,
    default: i64,
) -> Result<i64, NativeError> {
    match args.get(i) {
        None | Some(Value::Nil) => Ok(default),
        _ => int(ctx, args, i, fname),
    }
}

/// Strings, plus numbers converted to strings (Lua coerces them for the string
/// library).
pub(crate) fn text_arg(
    ctx: &mut NativeCtx<'_>,
    args: &[Value],
    i: usize,
    fname: &str,
) -> Result<String, NativeError> {
    match args.get(i).copied().unwrap_or(Value::Nil) {
        Value::String(s) => {
            ctx.spend_bytes(ctx.heap().bytes(s).len());
            Ok(ctx.heap().get(s).to_string())
        }
        Value::Number(n) => Ok(rhue_bytecode::format_number(n)),
        other => Err(bad_arg(i + 1, fname, "string", other)),
    }
}

/// [`text_arg`] in bytes, exactly what the string holds.
pub(crate) fn bytes_arg(
    ctx: &mut NativeCtx<'_>,
    args: &[Value],
    i: usize,
    fname: &str,
) -> Result<Vec<u8>, NativeError> {
    match args.get(i).copied().unwrap_or(Value::Nil) {
        Value::String(s) => {
            ctx.spend_bytes(ctx.heap().bytes(s).len());
            Ok(ctx.heap().bytes(s).to_vec())
        }
        Value::Number(n) => Ok(rhue_bytecode::format_number(n).into_bytes()),
        other => Err(bad_arg(i + 1, fname, "string", other)),
    }
}

/// [`bytes_arg`] without copying it out, for functions that only look at some
/// of the string. Calling them over and over on a big one has to stay cheap.
pub(crate) fn str_arg(
    ctx: &mut NativeCtx<'_>,
    args: &[Value],
    i: usize,
    fname: &str,
) -> Result<StrRef, NativeError> {
    match args.get(i).copied().unwrap_or(Value::Nil) {
        Value::String(s) => Ok(s),
        Value::Number(n) => Ok(ctx.number_string(n)),
        other => Err(bad_arg(i + 1, fname, "string", other)),
    }
}

/// A table argument the function's going to change, so not a frozen one.
fn writable_arg(
    ctx: &NativeCtx<'_>,
    args: &[Value],
    i: usize,
    fname: &str,
) -> Result<crate::TableRef, NativeError> {
    let t = table_arg(args, i, fname)?;
    if ctx.heap().table(t).is_frozen() {
        return Err("attempt to modify a readonly table".into());
    }
    Ok(t)
}

fn table_arg(args: &[Value], i: usize, fname: &str) -> Result<crate::TableRef, NativeError> {
    match args.get(i).copied().unwrap_or(Value::Nil) {
        Value::Table(t) => Ok(t),
        other => Err(bad_arg(i + 1, fname, "table", other)),
    }
}

// ─ Base ──────────────────────────────────────────────────────────────────────

fn print(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let mut line = String::new();
    for (i, &v) in args.iter().enumerate() {
        let v = ctx.tostring_meta(v)?.unwrap_or(v);
        // the same big string can be in here thousands of times
        if let Value::String(s) = v {
            let len = ctx.heap().bytes(s).len();
            ctx.reserve(line.len() + len)?;
            ctx.charge((len / BYTES_PER_INSTRUCTION) as u64)?;
        }
        if i > 0 {
            line.push('\t');
        }
        match v {
            Value::String(s) => line.push_str(ctx.heap().get(s)),
            v => line.push_str(&ctx.display(v)),
        }
    }
    ctx.print(&line);
    Ok(smallvec![])
}

fn type_(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let v = arg(args, 0, "type")?;
    Ok(smallvec![ctx.string(v.type_name())])
}

/// Luau's `typeof`: like `type`, but userdata report their own type name.
fn typeof_(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let v = arg(args, 0, "typeof")?;
    let name = match v {
        Value::UserData(u) => ctx.heap().userdata_type_name(u).to_string(),
        other => other.type_name().to_string(),
    };
    Ok(smallvec![ctx.string(&name)])
}

fn tostring(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let v = arg(args, 0, "tostring")?;
    if let Value::Number(n) = v {
        return Ok(smallvec![Value::String(ctx.number_string(n))]);
    }
    if let Some(s) = ctx.tostring_meta(v)? {
        return Ok(smallvec![s]);
    }
    // already a string, no need to copy it out and intern it again
    if let Value::String(_) = v {
        return Ok(smallvec![v]);
    }
    let s = ctx.display(v);
    Ok(smallvec![ctx.string(&s)])
}

/// `setmetatable(t, mt)` sets (or with nil, removes) `t`'s metatable and
/// returns `t`. A metatable with a `__metatable` field is protected.
fn setmetatable(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let t = writable_arg(ctx, args, 0, "setmetatable")?;
    let meta = match args.get(1).copied().unwrap_or(Value::Nil) {
        Value::Nil => None,
        Value::Table(m) => Some(m),
        other => return Err(bad_arg(2, "setmetatable", "nil or table", other)),
    };
    if ctx.vm.metamethod(Value::Table(t), Event::Metatable) != Value::Nil {
        return Err("cannot change a protected metatable".into());
    }
    ctx.heap_mut().table_mut(t).set_meta(meta);
    Ok(smallvec![Value::Table(t)])
}

/// `getmetatable(v)`, `v`'s metatable (strings share one), or its `__metatable`
/// field when it has one.
fn getmetatable(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let v = arg(args, 0, "getmetatable")?;
    let Some(meta) = ctx.vm.metatable_of(v) else {
        return Ok(smallvec![Value::Nil]);
    };
    match ctx.vm.metamethod(v, Event::Metatable) {
        Value::Nil => Ok(smallvec![Value::Table(meta)]),
        protected => Ok(smallvec![protected]),
    }
}

fn tonumber(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let v = arg(args, 0, "tonumber")?;
    let base = match args.get(1) {
        None | Some(Value::Nil) => None,
        Some(_) => match int(ctx, args, 1, "tonumber")? {
            b @ 2..=36 => Some(b as u32),
            _ => return Err("invalid argument #2 to 'tonumber' (base out of range)".into()),
        },
    };
    if let Value::String(s) = v {
        ctx.spend(ctx.heap().bytes(s).len() as u64 / 16);
    }
    let result = match (v, base) {
        (_, Some(b)) if b != 10 => {
            let s = str_arg(ctx, args, 0, "tonumber")?;
            parse_digits(ctx.heap().get(s), b)
        }
        (Value::Number(n), _) => Some(n),
        (Value::String(_), _) => parse_number(ctx.str(v).expect("is a string")),
        _ => None,
    };
    Ok(smallvec![result.map_or(Value::Nil, Value::Number)])
}

/// A whole number in some other base, with a sign and spaces around it if it
/// likes. Hex can start with `0x`.
fn parse_digits(s: &str, base: u32) -> Option<f64> {
    let s = s.trim();
    let (neg, digits) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let digits = match digits.strip_prefix("0x").or(digits.strip_prefix("0X")) {
        Some(rest) if base == 16 => rest,
        _ => digits,
    };
    // it'd take another sign
    if digits.starts_with(['+', '-']) {
        return None;
    }
    let n = u64::from_str_radix(digits, base).ok()? as f64;
    Some(if neg { -n } else { n })
}

/// Luau's number syntax: decimal, hex (with a fraction and a `p` exponent if it
/// likes), `inf`, `infinity` and `nan` in any case. Whitespace around it is
/// fine.
fn parse_number(s: &str) -> Option<f64> {
    let s = s.trim_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    let (neg, body) = match s.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let value = if let Some(hex) = body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
        parse_hex(hex.as_bytes())?
    } else if body.starts_with(|c: char| c.is_ascii_digit() || c == '.') {
        // Rust takes the same decimals C does
        body.parse::<f64>().ok()?
    } else if body.eq_ignore_ascii_case("inf") || body.eq_ignore_ascii_case("infinity") {
        f64::INFINITY
    } else if body.eq_ignore_ascii_case("nan") {
        f64::NAN
    } else {
        return None;
    };
    Some(if neg { -value } else { value })
}

/// The part after `0x`: digits, maybe a `.` in there, maybe a `p` exponent.
fn parse_hex(s: &[u8]) -> Option<f64> {
    let (digits, exponent) = match s.iter().position(|c| matches!(c, b'p' | b'P')) {
        Some(at) => (&s[..at], Some(&s[at + 1..])),
        None => (s, None),
    };
    // the first 60 bits or so. a float only keeps 53, so past that it's enough to
    // know there was something, that goes in the lowest bit
    let (mut mantissa, mut scale) = (0u64, 0f64);
    let (mut any, mut point) = (false, false);
    for &c in digits {
        if c == b'.' && !point {
            point = true;
            continue;
        }
        let d = u64::from((c as char).to_digit(16)?);
        any = true;
        if mantissa >> 60 == 0 {
            mantissa = (mantissa << 4) | d;
            scale -= if point { 4.0 } else { 0.0 };
        } else {
            mantissa |= u64::from(d != 0);
            scale += if point { 0.0 } else { 4.0 };
        }
    }
    if !any {
        return None;
    }
    if let Some(e) = exponent {
        let digits = e.strip_prefix(b"-").or(e.strip_prefix(b"+")).unwrap_or(e);
        if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
            return None;
        }
        // as a float, so one with a lot of digits is just big
        scale += std::str::from_utf8(e).ok()?.parse::<f64>().ok()?;
    }
    Some(ldexp(mantissa as f64, scale))
}

fn error(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let value = args.first().copied().unwrap_or(Value::Nil);
    let level = match args.get(1) {
        None | Some(Value::Nil) => 1,
        Some(&v) => match to_number(ctx.heap(), v) {
            Some(n) if n >= 0.0 => n as u32,
            _ => return Err(bad_arg(2, "error", "number", v)),
        },
    };
    let value = if level > 0 { raised(ctx, value) } else { value };
    Err(NativeError::Raise { value, level })
}

/// What a script's own error carries when it gets a position. That's text, so
/// a number turns into it, like Luau's.
fn raised(ctx: &mut NativeCtx<'_>, value: Value) -> Value {
    match value {
        Value::Number(_) => {
            let text = value.display(ctx.heap());
            ctx.string(&text)
        }
        v => v,
    }
}

/// `xpcall(f, handler, ...)`, like `pcall` but the error value goes through
/// `handler` first. This one's for natives and the host calling it, a script's
/// goes through `Vm::xpcall`. The frames that failed are gone by the time the
/// handler runs here.
fn xpcall(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let f = arg(args, 0, "xpcall")?;
    let handler = match args.get(1) {
        Some(&h @ Value::Function(_)) => h,
        Some(&other) => return Err(bad_arg(2, "xpcall", "function", other)),
        None => return Err("missing argument #2 to 'xpcall'".into()),
    };
    match ctx.call(f, &args[2..]) {
        Ok(mut values) => {
            values.insert(0, Value::Bool(true));
            Ok(values)
        }
        Err(NativeError::Rethrow(r)) if r.catchable() => {
            let mut out = smallvec![Value::Bool(false)];
            match ctx.call(handler, &[r.value()]) {
                Ok(values) => out.push(values.first().copied().unwrap_or(Value::Nil)),
                Err(NativeError::Rethrow(h)) if h.catchable() => out.push(h.value()),
                Err(e) => return Err(e),
            }
            Ok(out)
        }
        Err(e) => Err(e),
    }
}

fn assert(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let v = arg(args, 0, "assert")?;
    if v.is_truthy() {
        Ok(Rets::from_slice(args))
    } else {
        match args.get(1) {
            Some(&m) => Err(NativeError::Raise {
                value: raised(ctx, m),
                level: 1,
            }),
            None => Err("assertion failed!".into()),
        }
    }
}

fn select(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let n = arg(args, 0, "select")?;
    let rest = &args[1..];
    if ctx.str(n) == Some("#") {
        return Ok(smallvec![Value::Number(rest.len() as f64)]);
    }
    let i = int(ctx, args, 0, "select")?;
    let len = rest.len() as i64;
    let start = if i < 0 { len + i } else { i - 1 };
    if i == 0 || start < 0 {
        return Err("invalid argument #1 to 'select' (index out of range)".into());
    }
    Ok(rest
        .get(start as usize..)
        .map(Rets::from_slice)
        .unwrap_or_default())
}

fn rawequal(_ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let (a, b) = (arg(args, 0, "rawequal")?, arg(args, 1, "rawequal")?);
    Ok(smallvec![Value::Bool(a.raw_eq(b))])
}

fn rawget(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let t = table_arg(args, 0, "rawget")?;
    let k = arg(args, 1, "rawget")?;
    Ok(smallvec![ctx.heap().table(t).get(k)])
}

fn rawset(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let t = table_arg(args, 0, "rawset")?;
    let (k, v) = (arg(args, 1, "rawset")?, arg(args, 2, "rawset")?);
    ctx.heap_mut()
        .with_table(t, |tbl| tbl.set(k, v))
        .map_err(|e| NativeError::Message(e.message().into()))?;
    Ok(smallvec![args[0]])
}

fn rawlen(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    match arg(args, 0, "rawlen")? {
        Value::Table(t) => Ok(smallvec![Value::Number(ctx.heap().table(t).len() as f64)]),
        Value::String(s) => Ok(smallvec![Value::Number(ctx.heap().bytes(s).len() as f64)]),
        other => Err(bad_arg(1, "rawlen", "table or string", other)),
    }
}

fn next(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let t = table_arg(args, 0, "next")?;
    let key = args.get(1).copied().unwrap_or(Value::Nil);
    Ok(match next_entry(ctx, t, key)? {
        Some((k, v)) => smallvec![k, v],
        None => smallvec![Value::Nil],
    })
}

/// The entry after `key`, charged for the empty slots on the way there.
fn next_entry(
    ctx: &mut NativeCtx<'_>,
    t: crate::TableRef,
    key: Value,
) -> Result<Option<(Value, Value)>, NativeError> {
    let (entry, skipped) = ctx
        .heap()
        .table(t)
        .step(key, &std::cell::Cell::new(0))
        .map_err(|InvalidKey| NativeError::from("invalid key to 'next'"))?;
    ctx.spend((skipped / SKIPS_PER_INSTRUCTION) as u64);
    Ok(entry)
}

fn ipairs_iter(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let t = table_arg(args, 0, "ipairs")?;
    let i = (num(ctx, args, 1, "ipairs")? as usize).saturating_add(1);
    match ctx.heap().table(t).get_int(i) {
        Value::Nil => Ok(smallvec![Value::Nil]),
        v => Ok(smallvec![Value::Number(i as f64), v]),
    }
}

fn unpack(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let t = table_arg(args, 0, "unpack")?;
    let i = opt_int(ctx, args, 1, "unpack", 1)?;
    let j = opt_int(ctx, args, 2, "unpack", ctx.heap().table(t).len() as i64)?;
    if j.saturating_sub(i) >= 8000 {
        return Err("too many results to unpack".into());
    }
    if j > i {
        ctx.spend(j.abs_diff(i) / 8);
    }
    let tbl = ctx.heap().table(t);
    Ok((i..=j)
        .map(|k| {
            if k >= 1 {
                tbl.get_int(k as usize)
            } else {
                tbl.get(Value::Number(k as f64))
            }
        })
        .collect())
}

fn collectgarbage(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let opt = match args.first() {
        None | Some(Value::Nil) => "collect".to_string(),
        Some(&v) => ctx
            .str(v)
            .ok_or_else(|| bad_arg(1, "collectgarbage", "string", v))?
            .to_string(),
    };
    match opt.as_str() {
        "count" => Ok(smallvec![Value::Number(
            ctx.heap().stats().bytes as f64 / 1024.0,
        )]),
        // runs at the VM's next safe point (right after this call returns)
        "collect" => {
            ctx.spend_bytes(ctx.heap().stats().bytes);
            ctx.heap_mut().request_collection();
            Ok(smallvec![Value::Number(0.0)])
        }
        // a step now (the caller's parked, so the collector sees its frame).
        // the size is in KB like Lua's, 0 or none for one normal step
        "step" => {
            let kb = match args.get(1) {
                None | Some(Value::Nil) => 0.0,
                Some(_) => num(ctx, args, 1, "collectgarbage")?,
            };
            let heap = ctx.heap().stats().bytes;
            let vm = ctx.vm();
            let work = if kb >= 1.0 {
                (kb * 1024.0) as usize
            } else {
                vm.heap.auto_step_work()
            };
            vm.spend_bytes(work.min(heap));
            Ok(smallvec![Value::Bool(vm.gc_step(work))])
        }
        other => Err(
            format!("invalid argument #1 to 'collectgarbage' (invalid option '{other}')").into(),
        ),
    }
}

/// Memory in use in KB, rounded down (Luau's, from Lua 5.0).
fn gcinfo(ctx: &mut NativeCtx<'_>, _: &[Value]) -> R {
    Ok(smallvec![Value::Number(
        (ctx.heap().stats().bytes / 1024) as f64
    )])
}

// ─ table ─────────────────────────────────────────────────────────────────────

fn table_insert(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let t = writable_arg(ctx, args, 0, "insert")?;
    match args.len() {
        2 => {
            let end = Value::Number((ctx.heap().table(t).len() + 1) as f64);
            ctx.heap_mut()
                .set_growing(t, end, args[1])
                .map_err(|e| NativeError::Message(e.message().into()))?;
        }
        3 => {
            let n = ctx.heap().table(t).len() as i64;
            let pos = int(ctx, args, 1, "insert")?;
            let v = args[2];
            // nothing to move up past the ends, it's just `t[pos] = v`
            if pos < 1 || pos > n {
                return ctx
                    .heap_mut()
                    .set_growing(t, Value::Number(pos as f64), v)
                    .map(|()| smallvec![])
                    .map_err(|e| NativeError::Message(e.message().into()));
            }
            ctx.charge((n - pos + 1) as u64 / 4)?;
            ctx.heap_mut().with_table(t, |tbl| {
                let mut i = n;
                while i >= pos {
                    let moved = tbl.get_int(i as usize);
                    let _ = tbl.set(Value::Number((i + 1) as f64), moved);
                    i -= 1;
                }
                let _ = tbl.set(Value::Number(pos as f64), v);
            });
        }
        _ => return Err("wrong number of arguments to 'insert'".into()),
    }
    Ok(smallvec![])
}

fn table_remove(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let t = table_arg(args, 0, "remove")?;
    let n = ctx.heap().table(t).len() as i64;
    let pos = opt_int(ctx, args, 1, "remove", n)?;
    // outside the list there's nothing to take out
    if pos < 1 || pos > n {
        return Ok(smallvec![]);
    }
    writable_arg(ctx, args, 0, "remove")?;
    ctx.charge((n - pos) as u64 / 4)?;
    let removed = ctx.heap().table(t).get_int(pos as usize);
    ctx.heap_mut().with_table(t, |tbl| {
        for i in pos..n {
            let next = tbl.get_int((i + 1) as usize);
            let _ = tbl.set(Value::Number(i as f64), next);
        }
        let _ = tbl.set(Value::Number(n as f64), Value::Nil);
    });
    Ok(smallvec![removed])
}

fn table_concat(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let t = table_arg(args, 0, "concat")?;
    let sep = match args.get(1) {
        None | Some(Value::Nil) => Vec::new(),
        Some(_) => bytes_arg(ctx, args, 1, "concat")?,
    };
    let sep = String::from_utf8(sep).map_err(|e| e.into_bytes());
    let n = ctx.heap().table(t).len() as i64;
    let i = opt_int(ctx, args, 2, "concat", 1)?;
    let j = opt_int(ctx, args, 3, "concat", n)?;
    let mut out = StrBuf::default();
    let mut last = 0;
    for k in i..=j {
        // charged as it goes, a huge j only costs what's actually there before
        // the loop hits a hole and errors
        ctx.charge(1 + ((out.len() - last) / BYTES_PER_INSTRUCTION) as u64)?;
        last = out.len();
        // checked as it grows (the final size isn't known up front)
        ctx.reserve(out.len())?;
        match ctx.heap().table(t).get(Value::Number(k as f64)) {
            Value::String(s) => match ctx.heap().text(s) {
                Some(text) => out.push_str(text),
                None => out.push_bytes(ctx.heap().bytes(s)),
            },
            Value::Number(x) => out.push_number(x),
            other => {
                return Err(format!(
                    "invalid value (at index {k}) in table for 'concat' (string expected, got {})",
                    other.type_name()
                )
                .into());
            }
        }
        if k < j {
            match &sep {
                Ok(text) => out.push_str(text),
                Err(bytes) => out.push_bytes(bytes),
            }
        }
    }
    Ok(smallvec![out.finish(ctx)])
}

/// A string being built that stays a `String` until a piece that isn't UTF-8
/// shows up, so joining text never has to check it all again at the end.
enum StrBuf {
    Text(String),
    Bytes(Vec<u8>),
}

impl Default for StrBuf {
    fn default() -> Self {
        StrBuf::Text(String::new())
    }
}

impl StrBuf {
    fn len(&self) -> usize {
        match self {
            StrBuf::Text(t) => t.len(),
            StrBuf::Bytes(b) => b.len(),
        }
    }

    fn push_str(&mut self, s: &str) {
        match self {
            StrBuf::Text(t) => t.push_str(s),
            StrBuf::Bytes(b) => b.extend_from_slice(s.as_bytes()),
        }
    }

    fn push_number(&mut self, n: f64) {
        match self {
            StrBuf::Text(t) => rhue_bytecode::write_number(t, n),
            StrBuf::Bytes(b) => b.extend_from_slice(rhue_bytecode::format_number(n).as_bytes()),
        }
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        match self {
            StrBuf::Text(t) => {
                let mut b = std::mem::take(t).into_bytes();
                b.extend_from_slice(bytes);
                *self = StrBuf::Bytes(b);
            }
            StrBuf::Bytes(b) => b.extend_from_slice(bytes),
        }
    }

    // halves of a character can still add up to text, `string_from_bytes`
    // sorts that out
    fn finish(self, ctx: &mut NativeCtx<'_>) -> Value {
        match self {
            StrBuf::Text(t) => ctx.string(&t),
            StrBuf::Bytes(b) => ctx.string_from_bytes(&b),
        }
    }
}

fn table_pack(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    ctx.spend(args.len() as u64 / 8);
    let mut t = Table::with_capacity(args.len(), 1);
    let _ = t.set_run(1, args, false);
    let n = ctx.string("n");
    let _ = t.set(n, Value::Number(args.len() as f64));
    Ok(smallvec![ctx.new_table(t)])
}

fn table_freeze(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let t = table_arg(args, 0, "freeze")?;
    if ctx.heap().table(t).is_frozen() {
        return Err("invalid argument #1 to 'freeze' (table is already frozen)".into());
    }
    if ctx.vm.metamethod(Value::Table(t), Event::Metatable) != Value::Nil {
        return Err("invalid argument #1 to 'freeze' (table has a protected metatable)".into());
    }
    ctx.heap_mut().table_mut(t).freeze();
    Ok(smallvec![Value::Table(t)])
}

fn table_isfrozen(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let t = table_arg(args, 0, "isfrozen")?;
    Ok(smallvec![Value::Bool(ctx.heap().table(t).is_frozen())])
}

/// A shallow copy with the same metatable, not frozen.
fn table_clone(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let t = table_arg(args, 0, "clone")?;
    if ctx.vm.metamethod(Value::Table(t), Event::Metatable) != Value::Nil {
        return Err("invalid argument #1 to 'clone' (table has a protected metatable)".into());
    }
    ctx.reserve(ctx.heap().table(t).bytes())?;
    ctx.spend_bytes(ctx.heap().table(t).bytes());
    let mut copy = ctx.heap().table(t).clone();
    copy.unfreeze_copy();
    Ok(smallvec![ctx.new_table(copy)])
}

fn table_clear(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let t = writable_arg(ctx, args, 0, "clear")?;
    ctx.heap_mut().with_table(t, Table::clear);
    Ok(smallvec![])
}

fn table_find(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let t = table_arg(args, 0, "find")?;
    let needle = arg(args, 1, "find")?;
    let start = opt_int(ctx, args, 2, "find", 1)?.max(1) as usize;
    let tbl = ctx.heap().table(t);
    let mut i = start;
    let found = loop {
        let v = tbl.get_int(i);
        if v == Value::Nil {
            break Value::Nil;
        }
        if v.raw_eq(needle) {
            break Value::Number(i as f64);
        }
        i += 1;
    };
    ctx.spend((i - start) as u64 / 8);
    Ok(smallvec![found])
}

fn table_create(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let n = int(ctx, args, 0, "create")?;
    if !(0..=1 << 26).contains(&n) {
        return Err("invalid argument #1 to 'create' (size out of range)".into());
    }
    let v = args.get(1).copied().unwrap_or(Value::Nil);
    ctx.reserve(n as usize * 16)?;
    ctx.charge(n as u64 / 16)?;
    let t = ctx.heap_mut().filled_table(n as usize, v);
    Ok(smallvec![ctx.new_table(t)])
}

/// `table.move(a1, f, e, t, a2?)`: `a2[t..] = a1[f..=e]`, raw, as if it went
/// through a temporary (so overlapping moves in one table work). Returns `a2`.
fn table_move(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    const MAX_MOVE: i64 = 1 << 26;
    let a1 = table_arg(args, 0, "move")?;
    let f = int(ctx, args, 1, "move")?;
    let e = int(ctx, args, 2, "move")?;
    let t = int(ctx, args, 3, "move")?;
    let a2 = match args.get(4) {
        None | Some(Value::Nil) => a1,
        Some(_) => writable_arg(ctx, args, 4, "move")?,
    };
    if ctx.heap().table(a2).is_frozen() {
        return Err("attempt to modify a readonly table".into());
    }
    if e >= f {
        // the ends can be ±2^63, so `e - f` can overflow
        if e.checked_sub(f).is_none_or(|n| n >= MAX_MOVE) {
            return Err("invalid argument #3 to 'move' (too many elements to move)".into());
        }
        let count = (e - f + 1) as usize;
        if t > (1i64 << 53) - count as i64 {
            return Err("invalid argument #4 to 'move' (destination wrap around)".into());
        }
        ctx.reserve(count * 16)?;
        // copying is cheap, about 8 elements for one instruction's worth
        ctx.charge(count as u64 / 8)?;
        let values = ctx.heap().table(a1).get_run(f, count);
        ctx.heap_mut()
            .with_table(a2, |tbl| tbl.set_run(t, &values, false))
            .map_err(|e| NativeError::Message(e.message().into()))?;
    }
    Ok(smallvec![Value::Table(a2)])
}

fn table_sort(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let t = writable_arg(ctx, args, 0, "sort")?;
    let comparator = match args.get(1) {
        None | Some(Value::Nil) => None,
        Some(&f @ Value::Function(_)) => Some(f),
        Some(&other) => return Err(bad_arg(2, "sort", "function", other)),
    };
    let n = ctx.heap().table(t).len();
    ctx.charge(n as u64 / 8)?;
    let mut items: Vec<Value> = (1..=n).map(|i| ctx.heap().table(t).get_int(i)).collect();
    let same = |kind: fn(&Value) -> bool| items.iter().all(kind);
    let plain = items.len() <= 1
        || same(|v| matches!(v, Value::Number(_)))
        || same(|v| matches!(v, Value::String(_)));
    let comparator = match comparator {
        None if !plain => {
            // objects that all have the same `__lt` go by that
            let first = items[0];
            let lt = ctx.vm().shared_lt(first, first).filter(|_| {
                let vm = ctx.vm();
                items.iter().all(|&v| vm.shared_lt(first, v).is_some())
            });
            let Some(lt) = lt else {
                return Err(
                    "attempt to compare mixed types in 'sort' (all numbers or all strings expected)"
                        .into(),
                );
            };
            ctx.root(lt);
            Some(lt)
        }
        given => given,
    };
    match comparator {
        Some(f) => {
            // the comparator might change the table, so the items get rooted
            // separately from it
            for &v in &items {
                ctx.root(v);
            }
            ctx.with_callback(f, |ctx, less| {
                merge_sort(&mut items, &mut |a, b| {
                    ctx.callback(less, &[a, b], |v| v.is_truthy())
                })
            })?;
        }
        None => {
            let meter = ctx.meter();
            let heap = ctx.heap();
            // comparing two costs about what going over 16 bytes does, plus
            // the strings themselves
            let mut seen = 0;
            let sorted = merge_sort(&mut items, &mut |a, b| {
                seen += 16;
                let less = match (a, b) {
                    (Value::Number(x), Value::Number(y)) => x < y,
                    (Value::String(x), Value::String(y)) => {
                        let (x, y) = (heap.get(x), heap.get(y));
                        seen += x.len().min(y.len()) / 4;
                        x < y
                    }
                    _ => unreachable!("checked above"),
                };
                if seen >= 4096 {
                    let n = std::mem::take(&mut seen) / BYTES_PER_INSTRUCTION;
                    meter.charge(n as u64).map_err(|e| meter.fail(e))?;
                }
                Ok(less)
            });
            ctx.return_budget(&meter);
            sorted?;
        }
    }
    ctx.heap_mut().with_table(t, |tbl| {
        for (i, v) in items.into_iter().enumerate() {
            let _ = tbl.set(Value::Number((i + 1) as f64), v);
        }
    });
    Ok(smallvec![])
}

/// A stable merge sort over a fallible "less than". Unlike `slice::sort_by` it
/// never panics when a script's comparator is inconsistent (`a < b` and `b < a`
/// both true). The order's unspecified then, but every item stays.
fn merge_sort(
    items: &mut [Value],
    lt: &mut dyn FnMut(Value, Value) -> Result<bool, NativeError>,
) -> Result<(), NativeError> {
    if items.len() <= 1 {
        return Ok(());
    }
    // insertion sort for short runs
    if items.len() <= 12 {
        for i in 1..items.len() {
            let mut j = i;
            while j > 0 && lt(items[j], items[j - 1])? {
                items.swap(j, j - 1);
                j -= 1;
            }
        }
        return Ok(());
    }
    let mid = items.len() / 2;
    merge_sort(&mut items[..mid], lt)?;
    merge_sort(&mut items[mid..], lt)?;
    let (left, right) = (items[..mid].to_vec(), items[mid..].to_vec());
    let (mut i, mut j, mut k) = (0, 0, 0);
    while i < left.len() && j < right.len() {
        // only take from the right when it's strictly less, keeps it stable
        if lt(right[j], left[i])? {
            items[k] = right[j];
            j += 1;
        } else {
            items[k] = left[i];
            i += 1;
        }
        k += 1;
    }
    for &v in left[i..].iter().chain(&right[j..]) {
        items[k] = v;
        k += 1;
    }
    Ok(())
}

// ─ string ────────────────────────────────────────────────────────────────────

fn string_len(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let s = str_arg(ctx, args, 0, "len")?;
    Ok(smallvec![Value::Number(ctx.heap().bytes(s).len() as f64)])
}

/// `upper`, `lower` and `reverse`: `text` for UTF-8 strings, `bytes` (ASCII
/// only, like Luau) for the rest.
fn string_map(
    ctx: &mut NativeCtx<'_>,
    args: &[Value],
    fname: &str,
    text: impl Fn(&str) -> String,
    bytes: impl Fn(&[u8]) -> Vec<u8>,
) -> R {
    // text in, text out, so only the bytes side needs checking again
    if let Some(&Value::String(s)) = args.first() {
        let len = ctx.heap().bytes(s).len();
        ctx.reserve(len)?;
        // a character at a time, slower than a copy
        ctx.spend(len as u64 / 16);
        let out = match ctx.heap().text(s) {
            Some(t) => Ok(text(t)),
            None => Err(bytes(ctx.heap().bytes(s))),
        };
        return Ok(smallvec![match out {
            Ok(t) => ctx.string(&t),
            Err(b) => ctx.string_from_bytes(&b),
        }]);
    }
    let s = bytes_arg(ctx, args, 0, fname)?;
    let out = match std::str::from_utf8(&s) {
        Ok(t) => ctx.string(&text(t)),
        Err(_) => ctx.string_from_bytes(&bytes(&s)),
    };
    Ok(smallvec![out])
}

/// Lua's index rules: negative counts from the end, then clamp to the string.
/// Returns a 0-based half-open byte range.
pub(crate) fn byte_range(len: usize, i: i64, j: i64) -> (usize, usize) {
    let len = len as i64;
    let start = if i < 0 {
        (len + i + 1).max(1)
    } else {
        i.max(1)
    };
    let end = if j < 0 { len + j + 1 } else { j.min(len) };
    if start > end {
        (0, 0)
    } else {
        ((start - 1) as usize, end as usize)
    }
}

fn string_sub(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    // bytes, like Luau, so a cut through a character keeps the bytes it got
    if let Some(&Value::String(s)) = args.first() {
        let i = opt_int(ctx, args, 1, "sub", 1)?;
        let j = opt_int(ctx, args, 2, "sub", -1)?;
        let (a, b) = byte_range(ctx.heap().bytes(s).len(), i, j);
        ctx.spend_bytes(b - a);
        return Ok(smallvec![Value::String(
            ctx.heap_mut().intern_slice(s, a, b)
        )]);
    }
    let s = bytes_arg(ctx, args, 0, "sub")?;
    let i = opt_int(ctx, args, 1, "sub", 1)?;
    let j = opt_int(ctx, args, 2, "sub", -1)?;
    let (a, b) = byte_range(s.len(), i, j);
    Ok(smallvec![ctx.string_from_bytes(&s[a..b])])
}

/// `string.rep(s, n)`. Lua's third argument, a separator, isn't in Luau.
fn string_rep(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let s = bytes_arg(ctx, args, 0, "rep")?;
    let n = int(ctx, args, 1, "rep")?.max(0) as usize;
    let size = s.len().saturating_mul(n);
    if size > 1 << 28 {
        return Err("resulting string too large".into());
    }
    ctx.reserve(size)?;
    // ("", 1e12) is empty, there's nothing to go over
    if size > 0 {
        ctx.charge(n as u64 + size as u64 / 64)?;
    }
    let out = if size > 0 { s.repeat(n) } else { Vec::new() };
    Ok(smallvec![ctx.string_from_bytes(&out)])
}

fn string_byte(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let s = str_arg(ctx, args, 0, "byte")?;
    let i = opt_int(ctx, args, 1, "byte", 1)?;
    let j = opt_int(ctx, args, 2, "byte", i)?;
    let (a, b) = byte_range(ctx.heap().bytes(s).len(), i, j);
    ctx.reserve((b - a) * size_of::<Value>())?;
    ctx.charge((b - a) as u64 / 8)?;
    let s = ctx.heap().bytes(s);
    Ok(s[a..b].iter().map(|&c| Value::Number(c as f64)).collect())
}

fn string_char(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let mut out = Vec::with_capacity(args.len());
    for i in 0..args.len() {
        let c = int(ctx, args, i, "char")?;
        let byte = u8::try_from(c).map_err(|_| {
            NativeError::Message(format!(
                "invalid argument #{} to 'char' (value out of range)",
                i + 1
            ))
        })?;
        out.push(byte);
    }
    Ok(smallvec![ctx.string_from_bytes(&out)])
}

fn string_split(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let s = bytes_arg(ctx, args, 0, "split")?;
    let sep = match args.get(1) {
        None | Some(Value::Nil) => b",".to_vec(),
        Some(_) => bytes_arg(ctx, args, 1, "split")?,
    };
    let mut parts: Vec<&[u8]> = Vec::new();
    let mut add = |ctx: &mut NativeCtx<'_>, part| {
        // a list of these and then a table, both can get a lot bigger than
        // the string
        if parts.len().is_multiple_of(1024) {
            ctx.reserve((parts.len() + 1024) * 2 * size_of::<Value>())?;
        }
        parts.push(part);
        ctx.charge(1)
    };
    if sep.is_empty() {
        // characters for text, bytes for anything else
        match std::str::from_utf8(&s) {
            Ok(t) => {
                for (i, c) in t.char_indices() {
                    add(ctx, &s[i..i + c.len_utf8()])?;
                }
            }
            Err(_) => {
                for part in s.chunks(1) {
                    add(ctx, part)?;
                }
            }
        }
    } else {
        let mut start = 0;
        while let Some(at) = find_bytes(&s, &sep, start, |n| ctx.charge(n))? {
            add(ctx, &s[start..at])?;
            start = at + sep.len();
        }
        add(ctx, &s[start..])?;
    }
    let mut t = Table::with_capacity(parts.len(), 0);
    let table = t.bytes();
    for (i, p) in parts.iter().enumerate() {
        ctx.reserve(table + p.len())?;
        let v = ctx.string_from_bytes(p);
        let _ = t.set(Value::Number((i + 1) as f64), v);
    }
    Ok(smallvec![ctx.new_table(t)])
}

/// Where `needle` (which isn't empty) is in `s`, from byte `from` on. `charge`
/// gets called every so often with what looking for it cost.
pub(crate) fn find_bytes<E>(
    s: &[u8],
    needle: &[u8],
    from: usize,
    mut charge: impl FnMut(u64) -> Result<(), E>,
) -> Result<Option<usize>, E> {
    const CHECK: usize = 1 << 16;
    let first = needle[0];
    // past this there's no room for it anymore
    let Some(end) = (s.len() + 1).checked_sub(needle.len()) else {
        return Ok(None);
    };
    let mut at = from;
    let mut seen = 0;
    let found = loop {
        if at >= end {
            break None;
        }
        let stop = end.min(at + CHECK);
        match s[at..stop].iter().position(|&c| c == first) {
            Some(skip) => {
                at += skip;
                seen += skip + needle.len();
                if &s[at..at + needle.len()] == needle {
                    break Some(at);
                }
                at += 1;
            }
            None => {
                seen += stop - at;
                at = stop;
            }
        }
        if seen >= CHECK {
            charge((seen / BYTES_PER_INSTRUCTION) as u64)?;
            seen = 0;
        }
    };
    charge((seen / BYTES_PER_INSTRUCTION) as u64)?;
    Ok(found)
}

/// A number for `format`, or a string `tonumber` can read one from.
fn format_num(ctx: &NativeCtx<'_>, args: &[Value], i: usize) -> Result<f64, NativeError> {
    let text = args.get(i).and_then(|&v| ctx.str(v));
    match text.and_then(parse_number) {
        Some(n) => Ok(n),
        None => num(ctx, args, i, "format"),
    }
}

/// The whole number `%d` prints. C leaves it open what one that doesn't fit
/// turns into, here it's the closest that does (and 0 for `nan`), same as Luau
/// on ARM.
fn format_int(ctx: &NativeCtx<'_>, args: &[Value], i: usize) -> Result<i64, NativeError> {
    Ok(format_num(ctx, args, i)? as i64)
}

/// The one `%u`, `%x` and `%o` print, where a negative one wraps around.
fn format_uint(ctx: &NativeCtx<'_>, args: &[Value], i: usize) -> Result<u64, NativeError> {
    let n = format_num(ctx, args, i)?;
    Ok(if n < 0.0 { n as i64 as u64 } else { n as u64 })
}

/// The widest `string.format` pads something to, same as `string.rep`'s biggest
/// result.
const MAX_WIDTH: usize = 1 << 28;
/// The most digits it prints. Rust's formatter panics past 65535.
const MAX_PRECISION: usize = 1 << 15;

/// `string.format` with `%d %i %u %c %x %X %o %e %E %f %g %G %q %s %%`,
/// flags `-+ #0`, width and precision. Works in bytes, so strings that aren't
/// UTF-8 go through as they are. Widths and `%.Ns` count characters for text
/// and bytes for everything else.
fn string_format(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let fmt = bytes_arg(ctx, args, 0, "format")?;
    ctx.charge(fmt.len() as u64 / 16)?;
    let mut out: Vec<u8> = Vec::new();
    let mut at = 0;
    let peek = |at: usize| fmt.get(at).copied();
    let mut argn = 1;
    while let Some(c) = peek(at) {
        at += 1;
        if c != b'%' {
            out.push(c);
            continue;
        }
        // `%d` and `%s` with nothing in between, right into `out`
        match (peek(at), args.get(argn)) {
            (Some(b'd'), Some(Value::Number(_))) => {
                ctx.reserve(out.len())?;
                let n = format_int(ctx, args, argn)?;
                out.extend_from_slice(rhue_bytecode::digits(n, &mut [0; 20]).as_bytes());
                (at, argn) = (at + 1, argn + 1);
                continue;
            }
            (Some(b's'), Some(&Value::String(s))) => {
                let size = ctx.heap().bytes(s).len();
                ctx.reserve(out.len() + size)?;
                ctx.charge(size as u64 / 8)?;
                out.extend_from_slice(ctx.heap().bytes(s));
                (at, argn) = (at + 1, argn + 1);
                continue;
            }
            // whatever it is, the way `tostring` does it
            (Some(b'*'), _) => {
                let v = arg(args, argn, "format")?;
                let v = ctx.tostring_meta(v)?.unwrap_or(v);
                if let Value::String(s) = v {
                    let size = ctx.heap().bytes(s).len();
                    ctx.reserve(out.len() + size)?;
                    ctx.charge(size as u64 / 8)?;
                    out.extend_from_slice(ctx.heap().bytes(s));
                } else {
                    ctx.reserve(out.len())?;
                    out.extend_from_slice(ctx.display(v).as_bytes());
                }
                (at, argn) = (at + 1, argn + 1);
                continue;
            }
            _ => {}
        }
        let mut flags = String::new();
        while let Some(f) = peek(at).filter(|f| b"-+ #0".contains(f)) {
            flags.push(f as char);
            at += 1;
        }
        let mut width = 0usize;
        while let Some(d) = peek(at).filter(u8::is_ascii_digit) {
            width = width.saturating_mul(10).saturating_add((d - b'0') as usize);
            at += 1;
        }
        let mut precision: Option<usize> = None;
        if peek(at) == Some(b'.') {
            at += 1;
            let mut p = 0usize;
            while let Some(d) = peek(at).filter(u8::is_ascii_digit) {
                p = p.saturating_mul(10).saturating_add((d - b'0') as usize);
                at += 1;
            }
            precision = Some(p);
        }
        let Some(conv) = peek(at) else {
            return Err("invalid conversion '%' to 'format'".into());
        };
        at += 1;
        let conv = conv as char;
        if conv == '%' {
            out.push(b'%');
            continue;
        }
        if width > MAX_WIDTH {
            return Err("invalid format (width too long)".into());
        }
        // `%s` only cuts with it, the rest prints that many digits
        if conv != 's' && precision.is_some_and(|p| p > MAX_PRECISION) {
            return Err("invalid format (precision too long)".into());
        }
        let i = argn;
        argn += 1;
        // checked before building it, the same big string can go in here over
        // and over (quoted it's up to twice as long)
        let size = match args.get(i) {
            Some(&Value::String(s)) => ctx.heap().bytes(s).len() * 2,
            _ => 0,
        } + if conv == 's' {
            width
        } else {
            width + precision.unwrap_or(0)
        };
        ctx.reserve(out.len() + size)?;
        ctx.charge(size as u64 / 16)?;
        let body: Vec<u8> = match conv {
            'u' => {
                let n = format_uint(ctx, args, i)?;
                least_digits(n.to_string(), precision).into_bytes()
            }
            'd' | 'i' => {
                let n = format_int(ctx, args, i)?;
                let s = least_digits(n.unsigned_abs().to_string(), precision);
                (sign(n < 0, &flags) + &s).into_bytes()
            }
            // a byte, like C's
            'c' => vec![format_int(ctx, args, i)? as u8],
            'x' | 'X' | 'o' => {
                let n = format_uint(ctx, args, i)?;
                let s = match conv {
                    'x' => format!("{:x}", n),
                    'X' => format!("{:X}", n),
                    _ => format!("{:o}", n),
                };
                let s = least_digits(s, precision);
                let s = if flags.contains('#') && n != 0 {
                    (match conv {
                        'x' => "0x",
                        'X' => "0X",
                        _ => "0",
                    })
                    .to_string()
                        + &s
                } else {
                    s
                };
                s.into_bytes()
            }
            'f' | 'F' => {
                let n = format_num(ctx, args, i)?;
                let s = if n.is_finite() {
                    let s = format!("{:.*}", precision.unwrap_or(6), n.abs());
                    keep_point(s, &flags)
                } else {
                    not_finite(n)
                };
                (sign(is_negative(n), &flags) + &s).into_bytes()
            }
            'e' | 'E' => {
                let n = format_num(ctx, args, i)?;
                let s = keep_point(c_exponent(n.abs(), precision.unwrap_or(6)), &flags);
                let s = if conv == 'E' { s.to_uppercase() } else { s };
                (sign(is_negative(n), &flags) + &s).into_bytes()
            }
            'g' | 'G' => {
                let n = format_num(ctx, args, i)?;
                let s = c_general(n.abs(), precision.unwrap_or(6), flags.contains('#'));
                let s = keep_point(s, &flags);
                let s = if conv == 'G' { s.to_uppercase() } else { s };
                (sign(is_negative(n), &flags) + &s).into_bytes()
            }
            's' => {
                let v = arg(args, i, "format")?;
                let s = match v {
                    Value::String(sr) => ctx.heap().bytes(sr).to_vec(),
                    other => ctx.display(other).into_bytes(),
                };
                match (precision, std::str::from_utf8(&s)) {
                    (Some(p), Ok(text)) => text.chars().take(p).collect::<String>().into_bytes(),
                    (Some(p), Err(_)) => s[..p.min(s.len())].to_vec(),
                    (None, _) => s,
                }
            }
            'q' => {
                let v = arg(args, i, "format")?;
                match v {
                    Value::String(sr) => quote(ctx.heap().bytes(sr)),
                    other => ctx.display(other).into_bytes(),
                }
            }
            '*' => return Err("'%*' doesn't take a width or flags".into()),
            other => return Err(format!("invalid conversion '%{other}' to 'format'").into()),
        };
        let pad = if width == 0 {
            0
        } else {
            let len = match std::str::from_utf8(&body) {
                Ok(text) => text.chars().count(),
                Err(_) => body.len(),
            };
            width.saturating_sub(len)
        };
        if flags.contains('-') {
            out.extend_from_slice(&body);
            out.extend(std::iter::repeat_n(b' ', pad));
        } else if flags.contains('0')
            // C drops the `0` when a whole number has a precision, and for `inf`
            && match conv {
                'd' | 'i' | 'u' | 'x' | 'X' | 'o' => precision.is_none(),
                'e' | 'E' | 'f' | 'F' | 'g' | 'G' => body.iter().any(u8::is_ascii_digit),
                _ => false,
            }
        {
            let (sign_part, digits) = match body.first() {
                Some(b'-' | b'+' | b' ') => body.split_at(1),
                _ if body.starts_with(b"0x") || body.starts_with(b"0X") => body.split_at(2),
                _ => (&body[..0], &body[..]),
            };
            out.extend_from_slice(sign_part);
            out.extend(std::iter::repeat_n(b'0', pad));
            out.extend_from_slice(digits);
        } else {
            out.extend(std::iter::repeat_n(b' ', pad));
            out.extend_from_slice(&body);
        }
    }
    Ok(smallvec![ctx.string_from_bytes(&out)])
}

fn sign(negative: bool, flags: &str) -> String {
    if negative {
        "-".into()
    } else if flags.contains('+') {
        "+".into()
    } else if flags.contains(' ') {
        " ".into()
    } else {
        String::new()
    }
}

/// Whether it gets a `-`. `-0` does, NaN doesn't.
fn is_negative(n: f64) -> bool {
    n.is_sign_negative() && !n.is_nan()
}

fn not_finite(n: f64) -> String {
    if n.is_nan() { "nan" } else { "inf" }.into()
}

/// `digits` with zeros in front up to a whole number's precision. C prints
/// nothing for 0 with a precision of 0.
fn least_digits(digits: String, precision: Option<usize>) -> String {
    match precision {
        Some(0) if digits == "0" => String::new(),
        Some(p) if p > digits.len() => "0".repeat(p - digits.len()) + &digits,
        _ => digits,
    }
}

/// `#` keeps the point even when there's nothing after it.
fn keep_point(s: String, flags: &str) -> String {
    if !flags.contains('#') || s.contains('.') || s.starts_with(['i', 'n']) {
        return s;
    }
    match s.split_once('e') {
        Some((m, e)) => format!("{m}.e{e}"),
        None => s + ".",
    }
}

/// C's `%e`: `1.500000e+02`.
fn c_exponent(n: f64, precision: usize) -> String {
    if !n.is_finite() {
        return not_finite(n);
    }
    let s = format!("{:.*e}", precision, n);
    let (mantissa, exp) = s.split_once('e').expect("has an exponent");
    let exp: i32 = exp.parse().expect("integer exponent");
    format!(
        "{mantissa}e{}{:02}",
        if exp < 0 { '-' } else { '+' },
        exp.abs()
    )
}

/// C's `%g`: the shorter of `%e` and `%f` at `precision` significant digits,
/// trailing zeros removed (unless `#`).
fn c_general(n: f64, precision: usize, keep_zeros: bool) -> String {
    if !n.is_finite() {
        return not_finite(n);
    }
    let p = precision.max(1);
    // the exponent once it's rounded, 999999.9 is 1e+06
    let short = c_exponent(n, p - 1);
    let exp: i32 = short
        .split_once('e')
        .and_then(|(_, e)| e.parse().ok())
        .expect("has an exponent");
    let s = if exp < -4 || exp >= p as i32 {
        short
    } else {
        format!("{:.*}", (p as i32 - 1 - exp).max(0) as usize, n)
    };
    if keep_zeros || !s.contains('.') {
        return s;
    }
    match s.split_once('e') {
        Some((m, e)) => format!("{}e{e}", m.trim_end_matches('0').trim_end_matches('.')),
        None => s.trim_end_matches('0').trim_end_matches('.').to_string(),
    }
}

fn quote(s: &[u8]) -> Vec<u8> {
    let mut out = vec![b'"'];
    for &c in s {
        match c {
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\0' => out.extend_from_slice(b"\\0"),
            c => out.push(c),
        }
    }
    out.push(b'"');
    out
}

// ─ Math ──────────────────────────────────────────────────────────────────────

fn math1(ctx: &NativeCtx<'_>, args: &[Value], fname: &str, f: impl Fn(f64) -> f64) -> R {
    Ok(smallvec![Value::Number(f(num(ctx, args, 0, fname)?))])
}

fn math2(ctx: &NativeCtx<'_>, args: &[Value], fname: &str, f: impl Fn(f64, f64) -> f64) -> R {
    let (a, b) = (num(ctx, args, 0, fname)?, num(ctx, args, 1, fname)?);
    Ok(smallvec![Value::Number(f(a, b))])
}

fn math_fold(ctx: &NativeCtx<'_>, args: &[Value], fname: &str, f: impl Fn(f64, f64) -> f64) -> R {
    let mut acc = num(ctx, args, 0, fname)?;
    for i in 1..args.len() {
        acc = f(acc, num(ctx, args, i, fname)?);
    }
    Ok(smallvec![Value::Number(acc)])
}

fn math_log(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let x = num(ctx, args, 0, "log")?;
    Ok(smallvec![Value::Number(match args.get(1) {
        None | Some(Value::Nil) => x.ln(),
        _ => {
            let b = num(ctx, args, 1, "log")?;
            if b == 2.0 {
                x.log2()
            } else if b == 10.0 {
                x.log10()
            } else {
                x.ln() / b.ln()
            }
        }
    })])
}

fn math_fmod(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let (a, b) = (num(ctx, args, 0, "fmod")?, num(ctx, args, 1, "fmod")?);
    Ok(smallvec![Value::Number(a % b)])
}

/// The whole part (rounded toward zero) and what's left.
fn math_modf(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let x = num(ctx, args, 0, "modf")?;
    let whole = x.trunc();
    let frac = if x.is_infinite() { 0.0 } else { x - whole };
    Ok(smallvec![Value::Number(whole), Value::Number(frac)])
}

/// `m, e` with `x == m * 2^e` and `0.5 <= |m| < 1` (0, inf and nan come back
/// as they are, with `e` 0).
fn math_frexp(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let (m, e) = frexp(num(ctx, args, 0, "frexp")?);
    Ok(smallvec![Value::Number(m), Value::Number(f64::from(e))])
}

pub(crate) fn frexp(x: f64) -> (f64, i32) {
    if x == 0.0 || !x.is_finite() {
        return (x, 0);
    }
    // subnormals don't have the leading bit set, so scale them up first
    let (x, bias) = if x.abs() < f64::MIN_POSITIVE {
        (x * 2f64.powi(64), -64)
    } else {
        (x, 0)
    };
    let bits = x.to_bits();
    let exp = ((bits >> 52) & 0x7FF) as i32;
    let m = f64::from_bits((bits & !(0x7FF << 52)) | (1022 << 52));
    (m, exp - 1022 + bias)
}

fn math_ldexp(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let m = num(ctx, args, 0, "ldexp")?;
    let e = num(ctx, args, 1, "ldexp")?;
    Ok(smallvec![Value::Number(ldexp(m, e))])
}

/// `m * 2^e`, done in steps so a big `e` with a small `m` (or the other way
/// round) doesn't overflow halfway.
pub(crate) fn ldexp(m: f64, e: f64) -> f64 {
    // past this every finite m is already 0 or inf
    let mut e = e.trunc().clamp(-2200.0, 2200.0) as i32;
    let mut x = m;
    while e > 1000 {
        x *= 2f64.powi(1000);
        e -= 1000;
    }
    while e < -1000 {
        x *= 2f64.powi(-1000);
        e += 1000;
    }
    x * 2f64.powi(e)
}

/// `x` moved from the range `in_min..in_max` to `out_min..out_max`.
fn math_map(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let x = num(ctx, args, 0, "map")?;
    let (a, b) = (num(ctx, args, 1, "map")?, num(ctx, args, 2, "map")?);
    let (c, d) = (num(ctx, args, 3, "map")?, num(ctx, args, 4, "map")?);
    Ok(smallvec![Value::Number(c + (x - a) * (d - c) / (b - a))])
}

/// The bigger one, `a` when neither is. Not `f64::max`, that skips NaN and can
/// pick either zero. Luau keeps the first.
#[inline]
pub(crate) fn larger(a: f64, b: f64) -> f64 {
    if b > a { b } else { a }
}

/// The smaller one, see [`larger`].
#[inline]
pub(crate) fn smaller(a: f64, b: f64) -> f64 {
    if b < a { b } else { a }
}

fn math_clamp(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let (x, lo, hi) = (
        num(ctx, args, 0, "clamp")?,
        num(ctx, args, 1, "clamp")?,
        num(ctx, args, 2, "clamp")?,
    );
    if lo > hi || lo.is_nan() || hi.is_nan() {
        return Err(
            "invalid argument #3 to 'clamp' (max must be greater than or equal to min)".into(),
        );
    }
    Ok(smallvec![Value::Number(smaller(larger(x, lo), hi))])
}

/// The golden ratio, `consts` only has it on newer Rusts.
const PHI: f64 = 1.618_033_988_749_895;

/// `math.isnan` and the other two.
fn math_is(ctx: &mut NativeCtx<'_>, args: &[Value], fname: &str, is: fn(f64) -> bool) -> R {
    Ok(smallvec![Value::Bool(is(num(ctx, args, 0, fname)?))])
}

fn math_lerp(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let (a, b, t) = (
        num(ctx, args, 0, "lerp")?,
        num(ctx, args, 1, "lerp")?,
        num(ctx, args, 2, "lerp")?,
    );
    Ok(smallvec![Value::Number(lerp(a, b, t))])
}

/// Luau's `math.lerp`, exact at both ends (`t == 1` gives `b`, not `a + (b - a)`).
pub(crate) fn lerp(a: f64, b: f64, t: f64) -> f64 {
    if t == 1.0 { b } else { a + (b - a) * t }
}

fn math_noise(ctx: &mut NativeCtx<'_>, args: &[Value]) -> R {
    let x = num(ctx, args, 0, "noise")?;
    let mut yz = [0.0; 2];
    for (i, slot) in yz.iter_mut().enumerate() {
        match args.get(i + 1).copied().unwrap_or(Value::Nil) {
            Value::Nil => {}
            _ => *slot = num(ctx, args, i + 1, "noise")?,
        }
    }
    Ok(smallvec![Value::Number(noise(x, yz[0], yz[1]))])
}

// ─ Perlin Noise ──────────────────────────────────────────────────────────────

/// Ken Perlin's permutation, the one Luau uses, so scripts get the same values.
const PERM: [u8; 256] = [
    151, 160, 137, 91, 90, 15, 131, 13, 201, 95, 96, 53, 194, 233, 7, 225, 140, 36, 103, 30, 69,
    142, 8, 99, 37, 240, 21, 10, 23, 190, 6, 148, 247, 120, 234, 75, 0, 26, 197, 62, 94, 252, 219,
    203, 117, 35, 11, 32, 57, 177, 33, 88, 237, 149, 56, 87, 174, 20, 125, 136, 171, 168, 68, 175,
    74, 165, 71, 134, 139, 48, 27, 166, 77, 146, 158, 231, 83, 111, 229, 122, 60, 211, 133, 230,
    220, 105, 92, 41, 55, 46, 245, 40, 244, 102, 143, 54, 65, 25, 63, 161, 1, 216, 80, 73, 209, 76,
    132, 187, 208, 89, 18, 169, 200, 196, 135, 130, 116, 188, 159, 86, 164, 100, 109, 198, 173,
    186, 3, 64, 52, 217, 226, 250, 124, 123, 5, 202, 38, 147, 118, 126, 255, 82, 85, 212, 207, 206,
    59, 227, 47, 16, 58, 17, 182, 189, 28, 42, 223, 183, 170, 213, 119, 248, 152, 2, 44, 154, 163,
    70, 221, 153, 101, 155, 167, 43, 172, 9, 129, 22, 39, 253, 19, 98, 108, 110, 79, 113, 224, 232,
    178, 185, 112, 104, 218, 246, 97, 228, 251, 34, 242, 193, 238, 210, 144, 12, 191, 179, 162,
    241, 81, 51, 145, 235, 249, 14, 239, 107, 49, 192, 214, 31, 181, 199, 106, 157, 184, 84, 204,
    176, 115, 121, 50, 45, 127, 4, 150, 254, 138, 236, 205, 93, 222, 114, 67, 29, 24, 72, 243, 141,
    128, 195, 78, 66, 215, 61, 156, 180,
];

/// 3D Perlin noise, done in f32 like Luau so the results match bit for bit.
pub(crate) fn noise(x: f64, y: f64, z: f64) -> f64 {
    let (x, y, z) = (x as f32, y as f32, z as f32);
    let (xf, yf, zf) = (x.floor(), y.floor(), z.floor());
    // Luau's table is 512 long, the second half a copy, so wrapping is the same thing
    let p = |i: i32| PERM[(i & 255) as usize] as i32;
    let (xi, yi, zi) = (xf as i32 & 255, yf as i32 & 255, zf as i32 & 255);
    let (x, y, z) = (x - xf, y - yf, z - zf);
    let (u, v, w) = (fade(x), fade(y), fade(z));

    let a = p(xi) + yi;
    let (aa, ab) = (p(a) + zi, p(a + 1) + zi);
    let b = p(xi + 1) + yi;
    let (ba, bb) = (p(b) + zi, p(b + 1) + zi);

    let r = lerp32(
        w,
        lerp32(
            v,
            lerp32(u, grad(p(aa), x, y, z), grad(p(ba), x - 1.0, y, z)),
            lerp32(
                u,
                grad(p(ab), x, y - 1.0, z),
                grad(p(bb), x - 1.0, y - 1.0, z),
            ),
        ),
        lerp32(
            v,
            lerp32(
                u,
                grad(p(aa + 1), x, y, z - 1.0),
                grad(p(ba + 1), x - 1.0, y, z - 1.0),
            ),
            lerp32(
                u,
                grad(p(ab + 1), x, y - 1.0, z - 1.0),
                grad(p(bb + 1), x - 1.0, y - 1.0, z - 1.0),
            ),
        ),
    );
    r as f64
}

fn fade(t: f32) -> f32 {
    t * t * t * (t * (t * 6.0 - 15.0) + 10.0)
}

fn lerp32(t: f32, a: f32, b: f32) -> f32 {
    a + t * (b - a)
}

fn grad(hash: i32, x: f32, y: f32, z: f32) -> f32 {
    let h = hash & 15;
    let u = if h < 8 { x } else { y };
    let v = if h < 4 {
        y
    } else if h == 12 || h == 14 {
        x
    } else {
        z
    };
    (if h & 1 != 0 { -u } else { u }) + (if h & 2 != 0 { -v } else { v })
}

/// xorshift64*. Small, fast, deterministic per seed. Not cryptographic.
fn math_random(ctx: &NativeCtx<'_>, state: &Cell<u64>, args: &[Value]) -> R {
    let mut x = state.get();
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    state.set(x);
    let r = (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 / (1u64 << 53) as f64;
    match args.len() {
        0 => Ok(smallvec![Value::Number(r)]),
        _ => {
            let (lo, hi) = if args.len() == 1 {
                (1.0, num(ctx, args, 0, "random")?)
            } else {
                (num(ctx, args, 0, "random")?, num(ctx, args, 1, "random")?)
            };
            let (lo, hi) = (lo.trunc(), hi.trunc());
            if lo > hi {
                return Err("invalid argument #2 to 'random' (interval is empty)".into());
            }
            Ok(smallvec![Value::Number(lo + (r * (hi - lo + 1.0)).floor())])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn number_parsing() {
        assert_eq!(parse_number(" 42 "), Some(42.0));
        assert_eq!(parse_number("-3.5e2"), Some(-350.0));
        assert_eq!(parse_number(".5"), Some(0.5));
        assert_eq!(parse_number("0x1F"), Some(31.0));
        assert_eq!(parse_number("-inf"), Some(f64::NEG_INFINITY));
        assert!(parse_number("nan").is_some_and(f64::is_nan));
        assert_eq!(parse_number("0x1.8p1"), Some(3.0));
        assert_eq!(parse_number("12abc"), None);
        assert_eq!(parse_number(""), None);
    }

    #[test]
    fn byte_ranges_follow_lua() {
        assert_eq!(byte_range(5, 2, 4), (1, 4));
        assert_eq!(byte_range(5, -3, -1), (2, 5));
        assert_eq!(byte_range(5, 0, 100), (0, 5));
        assert_eq!(byte_range(5, 4, 2), (0, 0));
    }

    #[test]
    fn c_style_number_formats() {
        assert_eq!(c_exponent(150.0, 6), "1.500000e+02");
        assert_eq!(c_general(0.0001, 6, false), "0.0001");
        assert_eq!(c_general(1e20, 6, false), "1e+20");
        assert_eq!(c_general(1.23456, 3, false), "1.23");
        assert_eq!(c_general(100.0, 6, false), "100");
    }
}
