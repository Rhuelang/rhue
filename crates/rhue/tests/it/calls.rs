//! Milestone 23: performance IV, calls. Cheaper Lua calls and returns, fast
//! paths for common builtins (only when the callee *is* the builtin, so
//! shadowing doesn't need special handling), allocation-free yields and
//! in-place coroutine switches. None of it should be visible, so these tests
//! compare against the slow paths and poke at the edges.

use rhue::{Context, Engine, Function, IntoValue, Table, Value};

// unfrozen so the tests can swap a builtin out from under its fast path
fn run(src: &str) -> String {
    let mut e = Engine::unfrozen();
    let vals: Vec<Value> = e
        .eval_as::<rhue::Variadic<Value>>(src)
        .unwrap_or_else(|err| panic!("{src}\n{}", err.render(false)))
        .0;
    vals.iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Every builtin with a fast path, called both ways on lots of arguments:
/// `f(...)` (the fast path when it applies, the full native when it doesn't)
/// and `pcall(f, ...)` (always the full native). Results and error messages
/// have to match.
#[test]
fn fast_paths_match_the_full_natives() {
    let functions = [
        "math.abs",
        "math.floor",
        "math.ceil",
        "math.sqrt",
        "math.round",
        "math.sign",
        "math.min",
        "math.max",
        "math.clamp",
        "math.lerp",
        "math.noise",
        "type",
        "rawequal",
        "rawget",
        "rawlen",
        "getmetatable",
        "string.len",
        "string.byte",
        "string.sub",
        "next",
    ];
    let args = [
        "",
        "nil",
        "1",
        "-2.5",
        "0/0",
        "1/0",
        "-0",
        "3, 1",
        "1, 2, 3",
        "2, 3, 1",
        "1, 0/0",
        "'abc'",
        "'abc', 2",
        "'abc', -1",
        "'abc', 0",
        "'abc', 9",
        "'abc', 1.5",
        "'abc', 2, 3",
        "'abc', -2, -1",
        "'h\u{e9}llo', 2, 2",
        "'', 1",
        "'abc', nil, 2",
        "5, 'x'",
        "true",
        "{}",
        "{1, 2}",
        "{1, 2}, 1",
        "{x = 1}, 'x'",
        "{x = 1}, 'y'",
        "{1, 2}, 0/0",
        "{x = 1}, 'zz'",
        "setmetatable({}, { __metatable = 'locked' })",
        "setmetatable({}, { __index = function() return 1 end }), 'k'",
        "{}, {}",
        "'a', 'a'",
        "print",
        "print, print",
        "{1, nil, 3}, 2",
    ];
    let mut src = String::from("local out = {}\n");
    for f in functions {
        for a in args {
            src.push_str(&format!(
                "do\n\
                 local fast = table.pack(pcall(function() return {f}({a}) end))\n\
                 local slow = table.pack(pcall({f}{comma}{a}))\n\
                 local function norm(t) local o = {{}} for i = 1, t.n do local v = t[i] if type(v) == 'string' then v = v:gsub('^.-:%d+: ', '') end o[i] = tostring(v) end return table.concat(o, ',') end\n\
                 local x, y = norm(fast), norm(slow)\n\
                 if x ~= y then table.insert(out, [==[{f}({a})]==] .. ': ' .. x .. ' vs ' .. y) end\n\
                 end\n",
                comma = if a.is_empty() { "" } else { ", " },
            ));
        }
    }
    src.push_str("return table.concat(out, '\\n')");
    let diffs = run(&src);
    // NaN prints as `nan` both ways, but a table's identity differs between
    // calls that build one, neither is a real difference
    let real: Vec<&str> = diffs
        .lines()
        .filter(|l| !l.is_empty() && !l.contains("table: "))
        .collect();
    assert!(
        real.is_empty(),
        "fast and full paths disagree:\n{}",
        real.join("\n")
    );
}

#[test]
fn shadowed_builtins_are_called_as_written() {
    assert_eq!(
        run(
            "local real = math.floor\nmath.floor = function(x) return 'mine ' .. x end\nlocal a = math.floor(2.5)\nmath.floor = real\nreturn a, math.floor(2.5)"
        ),
        "mine 2.5 | 2"
    );
    assert_eq!(
        run("local type = function() return 'shadowed' end\nreturn type(1)"),
        "shadowed"
    );
    // a host can replace a builtin too
    let mut e = Engine::new();
    e.register("type", |_: Value| "host".to_string());
    assert_eq!(e.eval_as::<String>("return type(1)").unwrap(), "host");
    // methods on strings reach the same functions
    assert_eq!(
        run("local s = 'hello' return s:len(), s:byte(2), s:sub(2, 3), s:sub(1), s:sub(-3)"),
        "5 | 101 | el | hello | llo"
    );
}

/// The default engine freezes the libraries, so a script can't swap a builtin
/// out from under its fast path at all. The write fails and both ways of
/// calling it still give the real thing.
#[test]
fn frozen_builtins_keep_their_fast_paths() {
    let mut e = Engine::new();
    for write in [
        "math.floor = function(x) return 'mine ' .. x end",
        "rawset(string, 'len', function() return -1 end)",
    ] {
        let err = e.eval(write).expect_err(write);
        assert!(err.to_string().contains("readonly table"), "{write}: {err}");
    }
    assert_eq!(
        e.eval("return math.floor(2.5), select(2, pcall(math.floor, 2.5)), ('abc'):len(), string.len('abc')")
            .unwrap(),
        [
            Value::Number(2.0),
            Value::Number(2.0),
            Value::Number(3.0),
            Value::Number(3.0)
        ]
    );
    // a local with the same name is the script's own, frozen or not
    assert_eq!(
        e.eval_as::<String>(
            "local type = function() return 'shadowed' end
return type(1)"
        )
        .unwrap(),
        "shadowed"
    );
}

#[test]
fn setmetatable_fast_path_keeps_its_rules() {
    assert_eq!(
        run(
            "local t = setmetatable({}, { __metatable = 'no' })\nlocal ok, err = pcall(setmetatable, t, {})\nlocal ok2, err2 = pcall(function() return setmetatable(t, {}) end)\nreturn ok, ok2, (err:gsub('^.-:%d+: ', '')) == (err2:gsub('^.-:%d+: ', '')), getmetatable(t)"
        ),
        "false | false | true | no"
    );
    assert_eq!(
        run(
            "local f = table.freeze({})\nlocal ok, err = pcall(function() setmetatable(f, {}) end)\nreturn ok, err:match('readonly') ~= nil"
        ),
        "false | true"
    );
    assert_eq!(
        run(
            "local mt = {}\nlocal t = setmetatable({}, mt)\nlocal same = getmetatable(t) == mt\nsetmetatable(t, nil)\nreturn same, getmetatable(t)"
        ),
        "true | nil"
    );
}

#[test]
fn iteration_through_next_and_ipairs() {
    assert_eq!(
        run(
            "local t = { 10, 20, 30, x = 1 }\nlocal s, n = 0, 0\nfor i, v in ipairs(t) do s += i * v end\nfor k, v in pairs(t) do n += 1 end\nreturn s, n"
        ),
        "140 | 4"
    );
    // ipairs stops at the first hole, clearing fields during pairs works
    assert_eq!(
        run(
            "local t = { 1, 2, nil, 4 }\nlocal c = 0\nfor _ in ipairs(t) do c += 1 end\nlocal h = { a = 1, b = 2, c = 3 }\nfor k in pairs(h) do h[k] = nil end\nreturn c, next(h)"
        ),
        "2 | nil"
    );
    // errors still come from the full natives
    assert!(
        Engine::new()
            .eval("next({}, 'missing')")
            .unwrap_err()
            .render(false)
            .contains("invalid key to 'next'")
    );
    assert!(
        Engine::new()
            .eval("for _ in ipairs(nil) do end")
            .unwrap_err()
            .render(false)
            .contains("table expected")
    );
    // a metatable-driven iteration (`__iter`) is unaffected
    assert_eq!(
        run(
            "local t = setmetatable({}, { __iter = function() local i = 0 return function() i += 1 if i <= 3 then return i end end end })\nlocal s = 0 for v in t do s += v end return s"
        ),
        "6"
    );
}

#[test]
fn calls_and_returns() {
    // results counted every way a caller can want them
    assert_eq!(
        run(
            "local function none() end\nlocal function three() return 1, 2, 3 end\nlocal function five() return 1, 2, 3, 4, 5 end\nlocal a, b, c, d = three()\nlocal t = { five() }\nlocal u = { none() }\nreturn a, b, c, d, #t, #u, select('#', five()), (five())"
        ),
        "1 | 2 | 3 | nil | 5 | 0 | 5 | 1"
    );
    // varargs, missing and extra arguments
    assert_eq!(
        run(
            "local function f(a, b, ...) return a, b, select('#', ...) end\nlocal x, y, n = f(1)\nlocal p, q, m = f(1, 2, 3, 4, 5)\nreturn x, y, n, p, q, m"
        ),
        "1 | nil | 0 | 1 | 2 | 3"
    );
    // closures over locals still see them after the frame returns
    assert_eq!(
        run(
            "local function counter() local n = 0 return function() n += 1 return n end end\nlocal c = counter() c() c()\nreturn c()"
        ),
        "3"
    );
    // deep recursion still reports a stack overflow
    assert!(
        Engine::new()
            .eval("local function f(n) return 1 + f(n + 1) end return f(1)")
            .unwrap_err()
            .render(false)
            .contains("stack overflow")
    );
}

#[test]
fn coroutines_switch_cleanly() {
    // many yields from a wrapped generator, and a ping-pong
    assert_eq!(
        run(
            "local gen = coroutine.wrap(function() for i = 1, 1000 do coroutine.yield(i) end end)\nlocal s = 0 for _ = 1, 1000 do s += gen() end\nlocal co = coroutine.create(function(v) while true do v = coroutine.yield(v * 2) end end)\nlocal v = 1 for _ = 1, 10 do local _, nv = coroutine.resume(co, v) v = nv end\nreturn s, v"
        ),
        "500500 | 1024"
    );
    // nested coroutines (the outer one is `normal` while the inner runs),
    // errors after yields
    assert_eq!(
        run(
            "local outer\nlocal inner = coroutine.create(function() coroutine.yield(coroutine.status(outer)) error('boom') end)\nouter = coroutine.create(function() local _, s = coroutine.resume(inner) coroutine.yield(s) local ok, err = coroutine.resume(inner) return ok, err:match('boom') end)\nlocal _, a = coroutine.resume(outer)\nlocal _, ok, msg = coroutine.resume(outer)\nreturn a, ok, msg, coroutine.status(inner), coroutine.status(outer)"
        ),
        "normal | false | boom | dead | dead"
    );
    // upvalues opened inside a coroutine are closed when it finishes
    assert_eq!(
        run(
            "local get\nlocal co = coroutine.create(function() local x = 1 get = function() return x end coroutine.yield() x = 2 end)\ncoroutine.resume(co) local a = get() coroutine.resume(co)\nreturn a, get(), coroutine.close(coroutine.create(function() end))"
        ),
        "1 | 2 | true"
    );
    // yielding across a pcall boundary inside the coroutine
    assert_eq!(
        run(
            "local co = coroutine.wrap(function() local ok, v = pcall(function() return coroutine.yield(1) + 1 end) coroutine.yield(v) end)\nreturn co(), co(41)"
        ),
        "1 | 42"
    );
    // the memory limit still sees coroutine stacks
    let mut e = Engine::new();
    e.set_memory_limit(Some(200_000));
    assert!(
        e.eval("local cos = {} for i = 1, 100000 do cos[i] = coroutine.create(function() coroutine.yield() end) coroutine.resume(cos[i]) end")
            .is_err()
    );
}

// ─ The Call Depth Cap ────────────────────────────────────────────────────────

/// How deep `depth()` got before it overflowed, through `pcall`.
const DEPTH: &str = "local deepest = 0
local function down(n)
  deepest = n
  return down(n + 1) + 1
end
local ok, err = pcall(down, 1)
return ok, err, deepest";

#[test]
fn a_host_can_lower_the_call_depth_cap() {
    let mut e = Engine::new();
    e.set_max_call_depth(64);
    let got = e.eval(DEPTH).unwrap();
    assert_eq!(got[0], Value::Bool(false));
    assert!(got[1].to_string().contains("stack overflow"), "{}", got[1]);
    // the main chunk and pcall's frame count too
    let Value::Number(deepest) = got[2] else {
        panic!("{:?}", got[2])
    };
    assert!((60.0..64.0).contains(&deepest), "{deepest}");
    // 63 levels deep is still fine
    e.set_max_call_depth(64);
    let src = "local function down(n) if n == 0 then return 0 end return down(n - 1) + 1 end
return down(50)";
    assert_eq!(e.eval(src).unwrap(), [Value::Number(50.0)]);
}

#[test]
fn the_call_depth_cap_stays_within_its_range() {
    let mut e = Engine::new();
    let deepest = |e: &mut Engine| match e.eval(DEPTH).unwrap()[2] {
        Value::Number(n) => n,
        ref other => panic!("{other:?}"),
    };
    let default = deepest(&mut e);
    assert!(default > 9_000.0, "{default}");
    // higher than the default clamps to it
    e.set_max_call_depth(1_000_000);
    assert_eq!(deepest(&mut e), default);
    // and zero gets raised to 2: the chunk and one call under it
    e.set_max_call_depth(0);
    assert_eq!(
        e.eval("local function f() return 1 end return f()")
            .unwrap(),
        [Value::Number(1.0)]
    );
    let err = e
        .eval("local g = nil g = function() end local function f() g() end f()")
        .unwrap_err();
    assert!(err.to_string().contains("stack overflow"), "{err}");
}

#[test]
fn each_coroutine_gets_its_own_depth() {
    let mut e = Engine::new();
    e.set_max_call_depth(40);
    // 30 deep on the main thread, then 30 more inside a coroutine
    let src = "local function down(n, k) if n == 0 then return k() end return down(n - 1, k) end
return down(30, function()
  local co = coroutine.wrap(function() return down(30, function() return 'ok' end) end)
  return co()
end)";
    assert_eq!(e.eval(src).unwrap(), [Value::String("ok".into())]);
}

/// The dispatch loop keeps a pointer to the running frame's registers and
/// takes it again after anything that might move or write the stack (see
/// `rhue-vm`'s `regs.rs`). Debug builds panic on a missed one, so these go
/// through every spot that has to: `...` growing the stack, writes to an
/// open upvalue, `CLOSE`, closures, globals, collections and budget refills,
/// each followed by more register use in the same frame.
#[test]
fn registers_survive_the_stack_moving_under_a_frame() {
    let scripts = [
        // `...` copied past the end of the stack, then registers used again
        (
            "local t = table.create(7000, 1)
local function f(...)
    local before = 1
    local x = {...}
    return #x + before
end
local s = 0
for k = 50, 7000, 13 do
    s += f(table.unpack(t, 1, k))
end
return s",
            1_884_270.0,
        ),
        // writes to an open upvalue, closing it, closures made in a loop
        (
            "local total = 0
local fs = {}
for i = 1, 300 do
    local n = i
    local function bump() n += 1 total += n end
    bump()
    fs[i] = function() return n end
end
local s = 0
for _, f in fs do s += f() end
return s + total",
            2.0 * 45_450.0,
        ),
        // globals written between register uses
        (
            "for i = 1, 500 do counter = (counter or 0) + i end
local a = counter
counter = nil
return a",
            125_250.0,
        ),
    ];
    for (src, want) in scripts {
        for stress in [false, true] {
            let mut e = Engine::new();
            e.set_gc_stress(stress);
            // with a limit the budget gets refilled slice by slice, in the middle
            // of frames
            e.set_instruction_limit(Some(10_000_000));
            assert_eq!(
                e.eval(src).unwrap_or_else(|err| panic!("{src}\n{err}")),
                [Value::Number(want)],
                "{src} (gc stress {stress})"
            );
        }
    }
}

/// Runs a script and a full collection while it's being converted.
struct Collects;

impl IntoValue for Collects {
    fn into_value(self, cx: &mut Context<'_>) -> Value {
        let f: Function = cx.global("busy").unwrap();
        let n: f64 = cx.call(&f, ()).unwrap();
        Value::Number(n)
    }

    fn luau_type() -> std::borrow::Cow<'static, str> {
        "number".into()
    }
}

#[test]
fn arguments_survive_a_later_one_collecting() {
    let mut e = Engine::unfrozen();
    e.set_gc_stress(true);
    e.eval("function busy() local n = 0 for i = 1, 50 do n += #{ i } end return n end")
        .unwrap();
    let f: Function = e
        .eval_as("return function(t, n, u) return t.x + n + u.x end")
        .unwrap();
    let mut cx = e.context();
    let table = |cx: &mut Context<'_>, x: f64| {
        let t: Table = cx.new_table();
        cx.set(&t, "x", x).unwrap();
        t
    };
    let (t, u) = (table(&mut cx, 1.0), table(&mut cx, 2.0));
    // moved in, so nothing else keeps them
    let n: f64 = cx.call(&f, (t, Collects, u)).unwrap();
    assert_eq!(n, 53.0);
}

#[test]
fn returned_values_survive_a_later_one_collecting() {
    let mut e = Engine::unfrozen();
    e.set_gc_stress(true);
    e.eval("function busy() local n = 0 for i = 1, 50 do n += #{ i } end return n end")
        .unwrap();
    let table = |cx: &mut Context<'_>| {
        let t = cx.new_table();
        cx.set(&t, "x", 1.0).unwrap();
        t
    };
    e.register("two", move |cx: &mut Context<'_>| (table(cx), Collects));
    e.register("nested", move |cx: &mut Context<'_>| {
        ((table(cx), Collects), (table(cx), Collects))
    });
    let n: f64 = e
        .eval_as(
            "local t, a = two()
local u, b, v, c = nested()
return t.x + a + u.x + b + v.x + c",
        )
        .unwrap();
    assert_eq!(n, 153.0);
}

#[test]
fn host_calls_dont_see_the_last_ones_registers() {
    let mut e = Engine::new();
    e.set_gc_stress(true);
    let deep: Function = e
        .eval_as(
            "local function deep(n) local a, b, c = {}, { n }, tostring(n)
    if n == 0 then return 0 end
    return deep(n - 1) + #b + #a + (if c then 0 else 1) end
return deep",
        )
        .unwrap();
    let holes: Function = e
        .eval_as("return function(a, b, ...) local c, d local n = select('#', ...) return a == nil and b == nil and c == nil and d == nil and n == 0 end")
        .unwrap();
    for _ in 0..3 {
        assert_eq!(e.call::<f64>(&deep, 60.0).unwrap(), 60.0);
        e.gc();
        assert!(e.call::<bool>(&holes, ()).unwrap());
    }
}
