//! Milestone 18: the standard library catches up with Luau's. `bit32`, buffers,
//! frozen and cloned tables, and `debug.traceback`/`debug.info`.

use rhue::{Engine, Value};

/// Runs `src`, returning what it returns as text (`a, b, c`).
fn run(src: &str) -> String {
    let mut e = Engine::new();
    let vals: Vec<Value> = e
        .eval_as::<rhue::Variadic<Value>>(src)
        .unwrap_or_else(|err| panic!("{src}\n{}", err.render(false)))
        .0;
    vals.iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// The message of the error `src` raises.
fn error(src: &str) -> String {
    let mut e = Engine::new();
    match e.eval_as::<Value>(src) {
        Ok(v) => panic!("{src} returned {v}"),
        Err(err) => err.diagnostic().message.clone(),
    }
}

fn check(src: &str) -> Result<(), String> {
    Engine::new()
        .check("t.rhue", &format!("--!strict\n{src}"))
        .map_err(|e| e.render(false))
}

// ─ bit32 ─────────────────────────────────────────────────────────────────────

#[test]
fn bit32_matches_luau() {
    let cases = [
        ("bit32.band(0xFF, 0x0F, 0x3C)", "12"),
        ("bit32.band()", "4294967295"),
        ("bit32.bor(1, 2, 4)", "7"),
        ("bit32.bxor(0xFF, 0x0F)", "240"),
        ("bit32.btest(1, 2)", "false"),
        ("bit32.btest(3, 2)", "true"),
        ("bit32.bnot(0)", "4294967295"),
        // wrapping: negative numbers are their two's complement
        ("bit32.band(-1)", "4294967295"),
        ("bit32.band(2^32 + 5)", "5"),
        ("bit32.band(3.9)", "3"),
        ("bit32.lshift(1, 31)", "2147483648"),
        ("bit32.lshift(1, 32)", "0"),
        ("bit32.lshift(8, -2)", "2"),
        ("bit32.rshift(0x80000000, 31)", "1"),
        ("bit32.rshift(1, -3)", "8"),
        ("bit32.arshift(0x80000000, 4)", "4160749568"),
        ("bit32.arshift(0x80000000, 40)", "4294967295"),
        ("bit32.arshift(0x40000000, 4)", "67108864"),
        ("bit32.lrotate(0x80000001, 1)", "3"),
        ("bit32.rrotate(3, 1)", "2147483649"),
        ("bit32.lrotate(1, -1)", "2147483648"),
        ("bit32.extract(0xABCD, 4, 8)", "188"),
        ("bit32.extract(0x80000000, 31)", "1"),
        ("bit32.replace(0xFFFF, 0, 4, 8)", "61455"),
        ("bit32.replace(0, 0xFF, 28, 4)", "4026531840"),
        ("bit32.countlz(1)", "31"),
        ("bit32.countlz(0)", "32"),
        ("bit32.countrz(8)", "3"),
        ("bit32.byteswap(0x12345678)", "2018915346"),
    ];
    for (expr, want) in cases {
        assert_eq!(run(&format!("return {expr}")), want, "{expr}");
    }
    assert!(error("return bit32.extract(1, 30, 3)").contains("non-existent bits"));
    assert!(error("return bit32.extract(1, -1)").contains("field cannot be negative"));
    assert!(error("return bit32.extract(1, 0, 0)").contains("width must be positive"));
    assert!(error("return bit32.band('x')").contains("number expected, got string"));
    check("local n: number = bit32.band(1, 2)\nlocal b: boolean = bit32.btest(1)").unwrap();
    assert!(check("local s: string = bit32.bor(1)").is_err());
}

// ─ Buffers ───────────────────────────────────────────────────────────────────

#[test]
fn buffers_are_values() {
    assert_eq!(
        run(
            "local b = buffer.create(4)\nreturn type(b), typeof(b), buffer.len(b), tostring(b):sub(1, 7)"
        ),
        "buffer, buffer, 4, buffer:"
    );
    // identity, as table keys, through tables and closures
    assert_eq!(
        run(
            "local a, b = buffer.create(1), buffer.create(1)\nlocal t = { [a] = 'a' }\nreturn a == a, a == b, t[a], t[b]"
        ),
        "true, false, a, nil"
    );
    // zero-filled
    assert_eq!(
        run("local b = buffer.create(3)\nreturn buffer.readu8(b, 0), buffer.readu8(b, 2)"),
        "0, 0"
    );
}

#[test]
fn buffers_read_and_write_numbers() {
    let src = "local b = buffer.create(16)
buffer.writeu8(b, 0, 300)          -- wraps to 44
buffer.writei8(b, 1, -1)
buffer.writei16(b, 2, -2)
buffer.writeu32(b, 4, 0xDEADBEEF)
buffer.writef64(b, 8, math.pi)
return buffer.readu8(b, 0), buffer.readi8(b, 1), buffer.readu8(b, 1), buffer.readi16(b, 2),
  buffer.readu16(b, 2), buffer.readu32(b, 4), buffer.readi32(b, 4), buffer.readf64(b, 8) == math.pi,
  buffer.readu8(b, 4)";
    assert_eq!(
        run(src),
        "44, -1, 255, -2, 65534, 3735928559, -559038737, true, 239",
        "little-endian, wrapped"
    );
    // f32 rounds to single precision
    assert_eq!(
        run(
            "local b = buffer.create(4)\nbuffer.writef32(b, 0, 0.1)\nlocal x = buffer.readf32(b, 0)\nreturn x == 0.1, math.abs(x - 0.1) < 1e-7"
        ),
        "false, true"
    );
    for access in [
        "buffer.readu32(buffer.create(4), 1)",
        "buffer.readu8(buffer.create(4), -1)",
        "buffer.readu8(buffer.create(4), 4)",
        "buffer.writef64(buffer.create(7), 0, 1)",
        "buffer.readu8(buffer.create(0), 0)",
    ] {
        assert_eq!(
            error(&format!("return {access}")),
            "buffer access out of bounds",
            "{access}"
        );
    }
    assert!(error("return buffer.readu8({}, 0)").contains("buffer expected, got table"));
}

#[test]
fn buffers_hold_strings_and_copy() {
    let src = "local s = buffer.fromstring('héllo')
local n = buffer.len(s)
buffer.writestring(s, 0, 'Jx', 1)
local c = buffer.create(8)
buffer.copy(c, 2, s, 3)                -- 'llo'
buffer.copy(c, 0, c, 2, 3)             -- overlapping, within one buffer
buffer.fill(c, 5, 33)                  -- '!!!' to the end
return n, buffer.tostring(s), buffer.readstring(c, 0, 3), buffer.tostring(c)";
    assert_eq!(run(src), "6, Jéllo, llo, llolo!!!");
    // strings are bytes, so what comes out is exactly what's there
    assert_eq!(
        run(
            "local b = buffer.fromstring('é')\nreturn buffer.readstring(b, 0, 1):byte(), #buffer.tostring(b)"
        ),
        "195, 2"
    );
    assert_eq!(
        run(
            "local b = buffer.create(2)\nbuffer.writeu8(b, 0, 255)\nreturn buffer.tostring(b) == '\\xff\\0'"
        ),
        "true"
    );
    assert!(
        error("buffer.writestring(buffer.create(8), 0, 'ab', 3)")
            .contains("string length overflow")
    );
    assert_eq!(
        error("buffer.copy(buffer.create(2), 0, buffer.create(4))"),
        "buffer access out of bounds"
    );
}

#[test]
fn buffers_read_and_write_bits() {
    let src = "local b = buffer.create(4)
buffer.writebits(b, 3, 5, 0xFF)        -- only 5 bits fit
buffer.writebits(b, 10, 12, 0xABC)
buffer.writebits(b, 0, 0, 1)           -- no bits: no change
return buffer.readbits(b, 3, 5), buffer.readbits(b, 10, 12), buffer.readu8(b, 0), buffer.readbits(b, 0, 32) == buffer.readu32(b, 0)";
    assert_eq!(run(src), "31, 2748, 248, true");
    assert!(error("return buffer.readbits(buffer.create(1), 4, 5)").contains("out of bounds"));
    assert!(error("return buffer.readbits(buffer.create(8), 0, 33)").contains("[0, 32]"));
}

#[test]
fn buffers_count_against_memory_and_get_collected() {
    let mut e = Engine::new();
    e.set_memory_limit(Some(4 << 20));
    let err = e
        .eval_as::<Value>("return buffer.create(8 * 1024 * 1024)")
        .unwrap_err();
    assert!(
        err.render(false).contains("not enough memory"),
        "{}",
        err.render(false)
    );
    assert!(error("return buffer.create(-1)").contains("size must be between"));

    let mut e = Engine::new();
    e.set_gc_stress(true);
    let out = e
        .eval_as::<f64>(
            "local kept = buffer.create(8)\nbuffer.writeu32(kept, 0, 7)
for i = 1, 200 do local b = buffer.create(64); buffer.fill(b, 0, i) end
local t = { buffer.fromstring('abc') }
collectgarbage()
return buffer.readu32(kept, 0) + #buffer.tostring(t[1])",
        )
        .unwrap();
    assert_eq!(out, 10.0);
    let before = e.heap_stats().buffers;
    e.eval("collectgarbage()").unwrap();
    assert!(e.heap_stats().buffers < before.max(1) + 1);
}

#[test]
fn hosts_make_and_read_buffers() {
    let mut e = Engine::new();
    let b = e.context().create_buffer(&[1, 2, 3, 250]);
    e.set_global("data", b.clone());
    assert_eq!(
        e.eval_as::<f64>("return buffer.readu8(data, 3) + buffer.len(data)")
            .unwrap(),
        254.0
    );
    e.eval("buffer.writeu16(data, 0, 0x0A0B)").unwrap();
    let mut cx = e.context();
    assert_eq!(cx.buffer_bytes(&b), [0x0B, 0x0A, 3, 250]);
    cx.write_buffer(&b, 2, &[9, 9]).unwrap();
    assert!(cx.write_buffer(&b, 3, &[1, 1]).is_err());
    assert_eq!(cx.buffer_bytes(&b), [0x0B, 0x0A, 9, 9]);
    // natives take and return them
    e.register("sum", |cx: &mut rhue::Context<'_>, b: rhue::Buffer| {
        cx.buffer_bytes(&b)
            .iter()
            .map(|&x| f64::from(x))
            .sum::<f64>()
    });
    assert_eq!(
        e.eval_as::<f64>("return sum(buffer.fromstring('ab'))")
            .unwrap(),
        195.0
    );
}

#[test]
fn buffers_are_typed() {
    check(
        "local b: buffer = buffer.create(4)
buffer.writeu8(b, 0, 1)
local n: number = buffer.readu8(b, 0) + buffer.len(b)
local s: string = buffer.readstring(b, 0, 1)
local function size(x: buffer | string): number
  if type(x) == 'buffer' then return buffer.len(x) end
  return #x
end",
    )
    .unwrap();
    for bad in [
        "local s: string = buffer.readu8(buffer.create(1), 0)",
        "buffer.len('x')",
        "local b: buffer = {}",
        "local n: number = buffer.create(1)",
    ] {
        assert!(check(bad).is_err(), "{bad}");
    }
}

// ─ Tables ────────────────────────────────────────────────────────────────────

#[test]
fn frozen_tables_refuse_every_write() {
    let setup = "local t = table.freeze({ a = 1, 10, 20 })\n";
    for write in [
        "t.a = 2",
        "t.new = 1",
        "t[1] = 5",
        "t[3] = 30",
        "t.a = nil",
        "rawset(t, 'a', 3)",
        "table.insert(t, 4)",
        "table.insert(t, 1, 4)",
        "table.remove(t)",
        "table.sort(t)",
        "table.clear(t)",
        "setmetatable(t, {})",
    ] {
        assert_eq!(
            error(&format!("{setup}{write}")),
            "attempt to modify a readonly table",
            "{write}"
        );
    }
    // reads still work, and the table is unchanged
    assert_eq!(
        run(&format!(
            "{setup}pcall(function() t.a = 9 end)\nreturn t.a, #t, t[2], table.isfrozen(t), table.isfrozen({{}})"
        )),
        "1, 2, 20, true, false"
    );
    // a field written through `__newindex` isn't a write to the table
    assert_eq!(
        run(
            "local log = {}\nlocal t = table.freeze(setmetatable({}, { __newindex = function(_, k) table.insert(log, k) end }))\nt.x = 1\nreturn log[1], rawget(t, 'x')"
        ),
        "x, nil"
    );
    assert!(error("table.freeze(table.freeze({}))").contains("already frozen"));
    assert!(
        error("table.freeze(setmetatable({}, { __metatable = 'no' }))")
            .contains("protected metatable")
    );
}

#[test]
fn clones_are_shallow_and_writable() {
    let src = "local inner = {}
local mt = { __index = function() return 'default' end }
local t = table.freeze(setmetatable({ x = 1, inner = inner, 5, 6 }, mt))
local c = table.clone(t)
c.x = 2
c[3] = 7
return t.x, c.x, #t, #c, c.inner == inner, getmetatable(c) == mt, c.missing, table.isfrozen(c)";
    assert_eq!(run(src), "1, 2, 2, 3, true, true, default, false");
    assert!(
        error("table.clone(setmetatable({}, { __metatable = 'no' }))")
            .contains("protected metatable")
    );
    // `table.clear` keeps the metatable
    assert_eq!(
        run(
            "local mt = {}\nlocal t = setmetatable({ 1, 2, a = 3 }, mt)\ntable.clear(t)\nreturn #t, t.a, getmetatable(t) == mt"
        ),
        "0, nil, true"
    );
    check("local t = table.freeze({ x = 1 })\nlocal n: number = t.x\nlocal c = table.clone(t)\nlocal m: number = c.x\nlocal b: boolean = table.isfrozen(c)").unwrap();
}

// ─ Debug ─────────────────────────────────────────────────────────────────────

#[test]
fn debug_info_describes_levels_and_functions() {
    let src = "local function inner(a, b, ...)
  local s, l, n = debug.info(1, 'sln')
  local _, l2, n2 = debug.info(2, 'sln')
  local fn = debug.info(1, 'f')
  return s, l, n, l2, n2, fn == inner, select('#', debug.info(100, 'sln')), debug.info(0, 'n')
end
local function outer() local r = { inner(1, 2) } return r end
return table.unpack(outer())";
    assert_eq!(run(src), "<eval>, 2, inner, 7, outer, true, 0, info");
    let defs = "local function f(a, b, ...) end\nlocal function g(x) end\n";
    for (query, want) in [
        ("f, 'sln'", "<eval>, 1, f"),
        ("f, 'a'", "2, true"),
        ("g, 'la'", "2, 1, false"),
        ("print, 'sna'", "[C], print, 0, true"),
        ("f, 'f'", "function: "),
    ] {
        let got = run(&format!("{defs}return debug.info({query})"));
        assert!(got.starts_with(want), "{query}: {got}");
    }
    // the main chunk has no name
    assert_eq!(run("return debug.info(1, 'n')"), "nil");
    assert!(error("return debug.info(1, 'x')").contains("invalid option 'x'"));
    assert!(error("return debug.info(1, 'll')").contains("duplicate option"));
    assert!(error("return debug.info('x', 's')").contains("function or level expected"));
}

#[test]
fn debug_traceback_lists_the_stack() {
    let src = "local function c() return debug.traceback('here') end
local function b() return (c()) end
local function a() return (b()) end
local t = a()
return t";
    let t = run(src);
    let lines: Vec<&str> = t.lines().collect();
    assert_eq!(lines[0], "here");
    assert_eq!(lines[1], "stack traceback:");
    assert!(lines[2].contains("in `c` (<eval>:1:"), "{t}");
    assert!(lines[3].contains("called from `b` (<eval>:2:"), "{t}");
    assert!(lines[4].contains("called from `a` (<eval>:3:"), "{t}");
    assert!(lines[5].contains("called from <main> (<eval>:4:"), "{t}");
    // a level skips frames, no message gives just the trace
    let t = run("local function f() return debug.traceback(nil, 2) end\nreturn (f())");
    assert!(t.starts_with("stack traceback:\n  in <main>"), "{t}");
    // non-string messages come back as they are
    assert_eq!(run("local t = {}\nreturn debug.traceback(t) == t"), "true");
    // a suspended coroutine's stack
    let src = "local co = coroutine.create(function()
  local function deep() coroutine.yield() end
  deep()
end)
coroutine.resume(co)
return debug.traceback(co, 'co'), debug.info(co, 0, 'n')";
    let t = run(src);
    assert!(t.starts_with("co\nstack traceback:\n  in `deep`"), "{t}");
    assert!(t.ends_with(", deep"), "{t}");
    check("local s: string = debug.traceback('x', 1)\nlocal t: string = debug.traceback((coroutine.running()))").unwrap();
    assert!(check("local n: number = debug.traceback()").is_err());
}

// ─ Math ──────────────────────────────────────────────────────────────────────

#[test]
fn math_catches_up_with_luau() {
    let cases = [
        ("math.atan2(1, 1) == math.pi / 4", "true"),
        ("math.atan2(0, -1) == math.pi", "true"),
        ("math.atan(1) == math.pi / 4", "true"),
        ("math.asin(1) == math.pi / 2, math.acos(1)", "true, 0"),
        ("math.sinh(0), math.cosh(0), math.tanh(0)", "0, 1, 0"),
        ("math.pow(2, 10), math.pow(4, 0.5)", "1024, 2"),
        ("math.log10(1000), math.log10(0)", "3, -inf"),
        ("math.deg(math.pi), math.rad(180) == math.pi", "180, true"),
        ("math.modf(3.75)", "3, 0.75"),
        ("math.modf(-3.75)", "-3, -0.75"),
        ("math.modf(math.huge)", "inf, 0"),
        ("math.frexp(8)", "0.5, 4"),
        ("math.frexp(-0.75)", "-0.75, 0"),
        ("math.frexp(0)", "0, 0"),
        // a subnormal still comes back with 0.5 <= |m| < 1
        ("math.frexp(5e-324)", "0.5, -1073"),
        ("math.ldexp(0.5, 4), math.ldexp(1, -1)", "8, 0.5"),
        ("math.ldexp(5e-324, 1074), math.ldexp(1, 1024)", "1, inf"),
        ("math.ldexp(2^1000, -1100) == 2^-100", "true"),
        (
            "local m, e = math.frexp(123.456)\nreturn math.ldexp(m, e)",
            "123.456",
        ),
        (
            "math.map(5, 0, 10, 0, 100), math.map(0.5, 0, 1, 10, 20)",
            "50, 15",
        ),
        ("math.map(2, 0, 10, 10, 0)", "8"),
    ];
    for (src, want) in cases {
        let src = if src.contains("return") {
            src.to_string()
        } else {
            format!("return {src}")
        };
        assert_eq!(run(&src), want, "{src}");
    }
    assert_eq!(
        error("return math.atan2(1)"),
        "invalid argument #2 to 'atan2' (number expected, got nil)"
    );
    assert_eq!(
        error("return math.map(1, 2, 3, 4)"),
        "invalid argument #5 to 'map' (number expected, got nil)"
    );
    check(
        "local a: number = math.atan2(1, 2) + math.deg(1) + math.map(1, 0, 2, 0, 4)
local w: number, f: number = math.modf(1.5)
local m: number, e: number = math.frexp(3)",
    )
    .unwrap();
    assert!(check("local s: string = math.pow(2, 2)").is_err());
}

#[test]
fn version_and_gcinfo() {
    assert_eq!(run("return _VERSION"), "Luau");
    assert_eq!(
        run("local k = gcinfo()\nreturn type(k), k == math.floor(k), k > 0"),
        "number, true, true"
    );
    check("local v: string = _VERSION\nlocal k: number = gcinfo()").unwrap();
}

// ─ Deprecated ────────────────────────────────────────────────────────────────

/// An engine with every deprecated function on.
fn with_deprecated() -> Engine {
    let mut e = Engine::new();
    for d in rhue::Deprecated::ALL {
        e.allow_deprecated(d);
    }
    e
}

#[test]
fn deprecated_functions_are_off_by_default() {
    assert_eq!(
        run("return table.getn, table.maxn, table.foreach, table.foreachi"),
        "nil, nil, nil, nil"
    );
    assert!(check("local n = table.getn({})").is_err());
}

#[test]
fn deprecated_functions_behind_their_flags() {
    let mut e = Engine::new();
    e.allow_deprecated(rhue::Deprecated::TableGetn);
    // only the one that got turned on, and the library stays frozen
    let (n, maxn, frozen): (f64, Value, bool) = e
        .eval_as("return table.getn({1, 2, 3}), table.maxn, table.isfrozen(table)")
        .unwrap();
    assert_eq!((n, maxn, frozen), (3.0, Value::Nil, true));

    let mut e = with_deprecated();
    let mut eval = |src: &str| -> String {
        let vals: Vec<Value> = e
            .eval_as::<rhue::Variadic<Value>>(src)
            .unwrap_or_else(|err| panic!("{src}\n{}", err.render(false)))
            .0;
        vals.iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    assert_eq!(
        eval(
            "local t = {1, 2, nil, 4}
return table.getn({}), table.getn({1, 2}), table.getn(t) == #t"
        ),
        "0, 2, true"
    );
    assert_eq!(
        eval("return table.maxn({}), table.maxn({1, 2, [10] = 1, [2.5] = 1, x = 1, [-4] = 1})"),
        "0, 10"
    );
    // foreach goes over every pair and stops at the first non-nil result
    assert_eq!(
        eval(
            "local n = 0
table.foreach({a = 1, b = 2, 3}, function(k, v) n += v end)
return n, table.foreach({5, 6, 7}, function(k, v) if v == 6 then return k end end)"
        ),
        "6, 2"
    );
    assert_eq!(
        eval(
            "local seen = {}
local r = table.foreachi({'a', 'b', 'c'}, function(i, v) table.insert(seen, i .. v) end)
return table.concat(seen, ' '), r,
  table.foreachi({1, 2, 3}, function(i, v) if v > 1 then return v * 10 end end)"
        ),
        "1a 2b 3c, nil, 20"
    );
    // removing pairs from inside foreach is fine
    assert_eq!(
        eval(
            "local t = {a = 1, b = 2, c = 3}
table.foreach(t, function(k) t[k] = nil end)
return next(t)"
        ),
        "nil"
    );
    let err = e.eval_as::<Value>("table.foreach({}, 1)").unwrap_err();
    assert_eq!(
        err.diagnostic().message,
        "invalid argument #2 to 'foreach' (function expected, got number)"
    );
    // and the checker knows them
    e.check(
        "t.rhue",
        "--!strict\nlocal n: number = table.getn({1}) + table.maxn({})\ntable.foreachi({'a'}, function(i: number, s: string) end)",
    )
    .unwrap();
    // the rest of the table library's types are still there
    e.check("t.rhue", "--!strict\nlocal s: string = table.concat({'a'})")
        .unwrap();
}

#[test]
fn huge_whole_numbers_dont_overflow() {
    // each of these turned ±2^63 into an i64 and then did arithmetic with it,
    // which panics in a debug build
    assert_eq!(
        run(
            "return bit32.rshift(1, -2^63), bit32.arshift(0x80000000, -2^63), bit32.lshift(1, 2^63)"
        ),
        "0, 0, 0"
    );
    assert_eq!(
        error("table.move({1, 2, 3}, -2^63, 2^63, 1)"),
        "invalid argument #3 to 'move' (too many elements to move)"
    );
    assert!(error("buffer.fill(buffer.create(8), -2^63, 0)").contains("out of bounds"));
    assert!(
        error("local b = buffer.create(8) buffer.copy(b, 0, b, -2^63)").contains("out of bounds")
    );
    assert_eq!(run("local f = ipairs({}) return f({}, 1e300)"), "nil");
    assert_eq!(
        run("return string.find('abc', 'a', -2^63), string.match('abc', 'c', -2^63)"),
        "1, c"
    );
    assert_eq!(
        error("bit32.extract(1, 2^62, 2^62)"),
        "trying to access non-existent bits"
    );
}

/// Bare `%d` and `%s` have their own way through `format`. A width of 1 does
/// nothing to anything with a character in it, but goes the long way.
#[test]
fn bare_format_specs_match_the_long_way() {
    let mut e = Engine::new();
    let src = r##"
        --!nolint
        local ints = { 0, -0, 7, -7, 1e15, 2^53, -2^53, 1e18, -2^63, 2^63, -1e300, 1/0, 0/0 }
        for _, n in ints do
            local quick, long = string.format("%d", n), string.format("%1d", n)
            assert(quick == long, quick .. " / " .. long)
        end
        for _, s in { "x", "\200\255", "héé", 12, 0.5, "nil" } do
            assert(string.format("<%s>", s) == string.format("<%1s>", s))
        end
        assert(string.format("%s", "") == "")
        for _, s in { true, {}, print } do
            assert(not pcall(string.format, "%s", s) and not pcall(string.format, "%1s", s))
        end
        for _, bad in { "x", {} } do
            -- on one line, it's in the message
            local e1, e2 = select(2, pcall(string.format, "%s%d", 1, bad)), select(2, pcall(string.format, "%s%1d", 1, bad))
            assert(e1 == e2 and e1:find("argument #3"), e1 .. " / " .. e2)
        end
        assert(not pcall(string.format, "%d"))
        assert(not pcall(string.format, "%s"))
        -- -0 keeps its sign everywhere but in %d
        assert(tostring(-0) == "-0" and tostring(0) == "0")
        assert(table.concat({ 1, -0, 2.5, 1e21, -3 }, " ") == "1 -0 2.5 1e+21 -3")
        assert(table.concat({ "\200", 12, "\201" }) == "\20012\201")
        assert(string.rep(12, 2) == "1212")
        return string.format("%d%% of %s, %5d|%-3s|%d", 50, "it", 42, "a", -9)
    "##;
    let out = e
        .eval(src)
        .unwrap_or_else(|err| panic!("{}", err.render(false)));
    assert_eq!(out[0].to_string(), "50% of it,    42|a  |-9");
}

/// Like Luau, the number formats take a string with a number in it.
#[test]
fn format_reads_numbers_from_strings() {
    let cases = [
        (r#"string.format("%d", "12")"#, "12"),
        (r#"string.format("%5d|%-4d|", " -3 ", "7")"#, "   -3|7   |"),
        (r#"string.format("%.2f", "1.5")"#, "1.50"),
        (r#"string.format("%x %d", "255", "0x10")"#, "ff 16"),
        (r#"string.format("%g", "1e3")"#, "1000"),
        (r#"string.format("%s %q", "12", "12")"#, "12 \"12\""),
    ];
    for (src, want) in cases {
        assert_eq!(run(&format!("return {src}")), want, "{src}");
    }
    for bad in ["''", "'x'", "'12x'", "'nano'"] {
        let e = error(&format!("return string.format('%d', {bad})"));
        assert!(e.contains("number expected, got string"), "{bad}: {e}");
    }
    assert_eq!(run("return string.format('%d %d', '1.5', -5.9)"), "1 -5");
}

/// Every one of these is what Luau gives.
#[test]
fn format_flags_match_c() {
    let cases = [
        (
            "'%.4x|%#08x|%#.4X|%8.4x|%-6.4x|', 255, 255, 255, 255, 255",
            "00ff|0x0000ff|0X00FF|    00ff|00ff  |",
        ),
        (
            "'%.0d|%.0x|%08.4d|%05d|%u', 0, 0, -1, -7, -1",
            "||   -0001|-0007|18446744073709551615",
        ),
        (
            "'%.4o|%#o|%08x|%#x', 255, 255, 255, 0",
            "0377|0377|000000ff|0",
        ),
        (
            "'%.1f|%g|%e|%08.2f|%+.1f', -0, -0, -0, -0, -0",
            "-0.0|-0|-0.000000e+00|-0000.00|-0.0",
        ),
        (
            "'%f|%08.2f|%+08.1f|%G', 1/0, 1/0, -1/0, 1/0",
            "inf|     inf|    -inf|INF",
        ),
        (
            "'%#.0f|%#g|%#.0e|%.0f', 1.25, 100000, 1, 1.25",
            "1.|100000.|1.e+00|1",
        ),
        (
            "'%g|%.3g|%g|%g', 999999.9, 999.9, 0.0001, 0.00001",
            "1e+06|1e+03|0.0001|1e-05",
        ),
    ];
    for (args, want) in cases {
        assert_eq!(
            run(&format!("return string.format({args})")),
            want,
            "{args}"
        );
    }
    // Luau's is whatever C has there, this is the same everywhere
    assert_eq!(
        run("return string.format('%f %+g %05.1f', 0/0, 0/0, 0/0)"),
        "nan +nan   nan"
    );
}

#[test]
fn min_max_and_clamp_with_nan_and_zeros() {
    let cases = [
        (
            "math.max(0/0, 1) ~= math.max(0/0, 1), math.min(0/0, 1) ~= math.min(0/0, 1)",
            "true, true",
        ),
        ("math.max(1, 0/0, 2), math.min(2, 0/0, 1)", "2, 1"),
        (
            "1 / math.max(0, -0), 1 / math.max(-0, 0), 1 / math.min(-0, 0)",
            "inf, -inf, -inf",
        ),
        (
            "math.clamp(5, 0, 3), math.clamp(-5, 0, 3), 1 / math.clamp(-0, 0, 1)",
            "3, 0, -inf",
        ),
        ("math.clamp(0/0, 0, 1) ~= math.clamp(0/0, 0, 1)", "true"),
        ("math.max('3', 0/0), math.min('0x10', 20)", "3, 16"),
    ];
    for (src, want) in cases {
        assert_eq!(run(&format!("return {src}")), want, "{src}");
    }
    for bad in ["1, 0/0, 2", "1, 0, 0/0", "1, 2, 0"] {
        let e = error(&format!("return math.clamp({bad})"));
        assert!(e.contains("max must be greater"), "{bad}: {e}");
    }
}

#[test]
fn tonumber_reads_what_luau_does() {
    let cases = [
        ("'inf'", "inf"),
        ("' -Infinity '", "-inf"),
        ("'0x1p4'", "16"),
        ("'0x1P-2'", "0.25"),
        ("'0x.8'", "0.5"),
        ("'-0x1.8p+1'", "-3"),
        ("'0x8.'", "8"),
        ("'0x20000000000001'", "9007199254740992"),
        ("'0x20000000000003'", "9007199254740996"),
        ("'\\v5\\f'", "5"),
        ("'0x1p99999999999999999999'", "inf"),
        ("'0x1p-99999999999999999999'", "0"),
        ("'0x' .. ('0'):rep(100) .. '7'", "7"),
        ("'0x1' .. ('0'):rep(20) .. 'p-80'", "1"),
        ("'0x0.' .. ('0'):rep(20) .. '1p84'", "1"),
    ];
    for (src, want) in cases {
        assert_eq!(run(&format!("return tonumber({src})")), want, "{src}");
    }
    assert_eq!(
        run("local n: any = tonumber('NaN') return n ~= n, '0x1p4' + 1"),
        "true, 17"
    );
    // just past 64 bits, where the last digit decides which way it rounds
    assert_eq!(
        run(
            "return tonumber('0x20000000000001000') == 2^65, tonumber('0x20000000000001001') == 2^65 + 2^13"
        ),
        "true, true"
    );
    for bad in [
        "''",
        "'0x'",
        "'0x.'",
        "'0xp4'",
        "'0x1p'",
        "'0x1p+'",
        "'0x1p1.5'",
        "'0x1.2.3'",
        "'0x-1'",
        "'infin'",
        "'e5'",
        "'- 1'",
        "'--1'",
        "'1e'",
        "'1_000'",
        "'\\u{a0}5'",
        "'.'",
    ] {
        assert_eq!(run(&format!("return tonumber({bad})")), "nil", "{bad}");
    }
}

// ─ Numbers in Strings ────────────────────────────────────────────────────────

/// Luau takes a string with a number in it wherever a number goes, and cuts
/// fractions off where it needs a whole one.
#[test]
fn builtins_read_numbers_from_strings() {
    let cases = [
        (
            "math.floor('12.5'), math.max('3', 2), math.sqrt(' 9 ')",
            "12, 3, 3",
        ),
        ("math.clamp('5', '1', '3'), math.abs('-0x10')", "3, 16"),
        ("('x'):rep('3'), ('x'):rep(2.9)", "xxx, xx"),
        ("('hello'):sub(1.9, 3.9), ('hello'):sub('-2')", "hel, lo"),
        (
            "('hello'):sub(0/0, 2), ('hello'):sub(1, math.huge)",
            "he, hello",
        ),
        ("('hello'):byte('2'), string.char('65', 66.9)", "101, AB"),
        (
            "('hello'):find('l', '4'), ('aaa'):gsub('a', 'b', '2')",
            "4, bba, 2",
        ),
        (
            "bit32.band('7', 3.9), bit32.lshift(1, '3'), bit32.extract(255, '2', '3')",
            "3, 8, 7",
        ),
        (
            "table.concat({'a', 'b', 'c'}, '-', '2'), table.remove({1, 2}, '1')",
            "b-c, 1",
        ),
        ("table.unpack({1, 2, 3}, '2', 3.5)", "2, 3"),
        (
            "#table.create(2.7, 0), table.find({1, 2, 1}, 1, '2')",
            "2, 3",
        ),
        ("select('2', 1, 2, 3)", "2, 3"),
        ("tonumber('10', '16'), utf8.char('65', 66.5)", "16, AB"),
        ("vector.create('1', 2, '3')", "1, 2, 3"),
        (
            "#string.pack('i4', '5'), buffer.len(buffer.create('8'))",
            "4, 8",
        ),
        (
            "os.time({ year = '2020', month = 1.9, day = '2' })",
            "1577966400",
        ),
    ];
    for (src, want) in cases {
        assert_eq!(run(&format!("return {src}")), want, "{src}");
    }
    for bad in ["'x'", "''", "'1_000'", "'1 2'", "true", "{}"] {
        let e = error(&format!("return math.floor({bad})"));
        assert!(e.contains("number expected, got"), "{bad}: {e}");
    }
    // one that's huge isn't worth reading
    let e = error("return math.floor(('1'):rep(2000))");
    assert!(e.contains("number expected, got string"), "{e}");
}

#[test]
fn operators_read_numbers_from_strings() {
    let cases = [
        ("s + 1, 1 + s, s + s", "6, 6, 10"),
        (
            "s - 1, s * 2, s / 2, s // 2, s % 3, s ^ 2",
            "4, 10, 2.5, 2, 2, 25",
        ),
        ("-s, -'0x10', ' 3 ' + 1", "-5, -16, 4"),
        ("vector.create(1, 2, 3) * s", "5, 10, 15"),
        // not for comparing, and concatenation stays text
        ("s == 5, s .. 1", "false, 51"),
    ];
    for (src, want) in cases {
        assert_eq!(
            run(&format!("local s: any = '5' return {src}")),
            want,
            "{src}"
        );
    }
    assert_eq!(
        run("local n = 0 for i = '1', '5', '2' do n += i end return n"),
        "9"
    );
    for bad in [
        "'x' + 1",
        "1 + 'x'",
        "'5' + {}",
        "nil + '5'",
        "-'x'",
        "'x' + '5'",
    ] {
        let e = error(&format!("return {bad}"));
        assert!(e.contains("attempt to perform arithmetic"), "{bad}: {e}");
    }
    let e = error("for i = 1, 'x' do end");
    assert!(e.contains("invalid 'for' limit"), "{e}");
    let e = error("for i = 2, 1, '0' do end");
    assert!(e.contains("step is zero"), "{e}");
    assert!(error("return '5' < 6").contains("attempt to compare"));
}

#[test]
fn math_constants_and_checks() {
    for (expr, want) in [
        ("math.e, math.tau == 2 * math.pi", "2.718281828459045, true"),
        (
            "math.phi, math.sqrt2",
            "1.618033988749895, 1.4142135623730951",
        ),
        ("math.nan, math.nan == math.nan", "nan, false"),
        (
            "math.isnan(math.nan), math.isnan(1), math.isnan(math.huge)",
            "true, false, false",
        ),
        (
            "math.isinf(-math.huge), math.isinf(1), math.isinf(math.nan)",
            "true, false, false",
        ),
        (
            "math.isfinite('5'), math.isfinite(-math.huge), math.isfinite(math.nan)",
            "true, false, false",
        ),
    ] {
        assert_eq!(run(&format!("return {expr}")), want, "{expr}");
    }
}

#[test]
fn format_anything() {
    let src = r#"local t = setmetatable({}, { __tostring = function() return "hey" end })
return string.format("%*|%*|%*|%*|%*x%d%%", 1.5, nil, true, "a", t, 3)"#;
    assert_eq!(run(src), "1.5|nil|true|a|heyx3%");
    // bytes come through as they are
    assert_eq!(run(r#"return #string.format("%*", "a\0\xff")"#), "3");
    for (call, message) in [
        ("('%*'):format()", "missing argument #2"),
        ("('%5*'):format(1)", "doesn't take"),
        (
            "('%*'):format(setmetatable({}, { __tostring = function() error('boom') end }))",
            "boom",
        ),
    ] {
        let got = run(&format!(
            "return select(2, pcall(function() return {call} end))"
        ));
        assert!(got.contains(message), "{call}: {got}");
    }
}

#[test]
fn tonumber_with_a_base() {
    for (args, want) in [
        ("12, 16", "18"),
        ("12, 10", "12"),
        ("1.5, 10", "1.5"),
        ("1.5, 16", "nil"),
        ("true, 10", "nil"),
        ("'1e1', 10", "10"),
        ("'0x1F', 10", "31"),
        ("'0x1F', 16", "31"),
        ("' -0X1f ', 16", "-31"),
        ("'0x', 16", "nil"),
        ("'0x1', 8", "nil"),
        ("'-+1', 8", "nil"),
        ("'++1', 8", "nil"),
        ("'z', 36", "35"),
    ] {
        assert_eq!(run(&format!("return tonumber({args})")), want, "{args}");
    }
    assert!(error("return tonumber(true, 16)").contains("string expected, got boolean"));
}

#[test]
fn numbers_as_strings_everywhere() {
    assert_eq!(run("return string.unpack('bb', 12)"), "49, 50, 3");
    assert_eq!(
        run("local s = '' for i, c in utf8.codes(12) do s ..= i .. ':' .. c .. ' ' end return s"),
        "1:49 2:50 "
    );
}

#[test]
fn escapes_like_luau() {
    for (src, want) in [
        ("return \"a\\z\n\n   b\"", "ab"),
        ("return \"a\\z\r\n   b\"", "ab"),
        ("return \"a\\\r\nb\"", "a\nb"),
        ("return `a\\z\n   b{1}\\z  \n`", "ab1"),
        ("return `{\"a\\z\n b\"}`", "ab"),
        ("return `\\u{41}{1}\\u{42}`, `{`\\u{43}`}`", "A1B, C"),
        ("return `\\{\\`\\\"\\w`", "{`\"w"),
        ("return '\\q\\-\\X41'", "q-X41"),
        ("return ('\\u{D800}'):byte(1, -1)", "237, 160, 128"),
    ] {
        assert_eq!(run(src), want, "{src}");
    }
    assert!(error("return `\\u{{41}}`").contains("unterminated"));
}

#[test]
fn attributes_run() {
    assert_eq!(
        run("@native function f() return 1 end
            @[deprecated{use = 'f'}] local function g() return 2 end
            return f(), g(), (@checked function() return 3 end)()"),
        "1, 2, 3"
    );
}

/// Calls Luau doesn't take, even where it'd be easy to guess what they meant.
#[test]
fn refuses_what_luau_refuses() {
    let mut e = Engine::new();
    for (src, want) in [
        ("setmetatable({})", "missing argument #2 to 'setmetatable'"),
        (
            "('hello'):sub()",
            "invalid argument #2 to 'sub' (number expected, got nil)",
        ),
        (
            "string.sub('hello', nil, 2)",
            "invalid argument #2 to 'sub' (number expected, got nil)",
        ),
        (
            "string.sub(12)",
            "invalid argument #2 to 'sub' (number expected, got nil)",
        ),
        (
            "math.random(1, 2, 3)",
            "wrong number of arguments to 'random'",
        ),
        (
            "table.find({1}, 1, 0)",
            "invalid argument #3 to 'find' (index out of range)",
        ),
        (
            "table.find({1}, 1, -5)",
            "invalid argument #3 to 'find' (index out of range)",
        ),
        (
            "vector.create(1, 2, nil)",
            "invalid argument #3 to 'create' (number expected, got nil)",
        ),
        (
            "('%s'):format(nil)",
            "invalid argument #2 to 'format' (string expected, got nil)",
        ),
        (
            "('%5s'):format(true)",
            "invalid argument #2 to 'format' (string expected, got boolean)",
        ),
        (
            "('%q'):format({})",
            "invalid argument #2 to 'format' (string expected, got table)",
        ),
        ("('%s'):format()", "missing argument #2 to 'format'"),
        ("('%5%'):format(1)", "invalid conversion '%%' to 'format'"),
        ("('%------d'):format(1)", "invalid format (repeated flags)"),
    ] {
        // as a call the compiler knows, and as one it doesn't
        for src in [
            format!("return {src}"),
            format!("return pcall(function() return {src} end)"),
        ] {
            let got = match e.eval(&src) {
                Ok(values) => {
                    assert_eq!(values[0], Value::Bool(false), "{src}");
                    values[1].to_string()
                }
                Err(err) => err.to_string(),
            };
            assert!(got.ends_with(want), "{src}: {got}");
        }
    }
    let fine = "return setmetatable({}, nil) ~= nil, ('hello'):sub(2), table.find({1, 2}, 2, 9),
        vector.create(1, 2), ('%q %s %*'):format(5, 1.5, nil), ('%-+ #05d'):format(7)";
    assert_eq!(
        e.eval(fine)
            .unwrap()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("|"),
        "true|ello|nil|1, 2, 0|\"5\" 1.5 nil|+7   "
    );
}
