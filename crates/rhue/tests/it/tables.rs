//! Milestone 4: tables, indexing, methods, generic `for`, `pcall`/`error`, the
//! standard library and the garbage collector.
//!
//! Every program runs three ways: folded, unfolded, and with the GC collecting
//! before every instruction (so any object the collector fails to see as live
//! gets freed right away and breaks the test).

use std::cell::RefCell;
use std::rc::Rc;

use rhue::{CompileOptions, Engine, ErrorKind, Value};

fn engines() -> [Engine; 4] {
    let mut stressed = Engine::new();
    stressed.set_gc_stress(true);
    let mut stepped = Engine::new();
    stepped.set_gc_step_stress(true);
    [
        Engine::with_options(CompileOptions::new().fold_constants(true)),
        Engine::with_options(
            CompileOptions::new()
                .fold_constants(false)
                .inline_functions(false),
        ),
        stressed,
        stepped,
    ]
}

/// Results rendered as text, so tables and functions compare by shape.
fn render(vals: &[Value]) -> Vec<String> {
    vals.iter()
        .map(|v| match v {
            Value::Table(_) => "<table>".to_string(),
            Value::Function(_) => "<function>".to_string(),
            Value::String(s) => format!("{s:?}"),
            other => other.to_string(),
        })
        .collect()
}

fn run(src: &str) -> Vec<String> {
    let [mut a, mut b, mut c, mut d] = engines();
    let x = a
        .eval(src)
        .unwrap_or_else(|e| panic!("{}", e.render(false)));
    let y = b
        .eval(src)
        .unwrap_or_else(|e| panic!("(unfolded) {}", e.render(false)));
    let z = c
        .eval(src)
        .unwrap_or_else(|e| panic!("(GC stress) {}", e.render(false)));
    let w = d
        .eval(src)
        .unwrap_or_else(|e| panic!("(GC step stress) {}", e.render(false)));
    let (x, y, z, w) = (render(&x), render(&y), render(&z), render(&w));
    assert_eq!(x, y, "folded and unfolded disagree");
    assert_eq!(x, z, "GC stress changed the result");
    assert_eq!(x, w, "GC step stress changed the result");
    x
}

fn one(src: &str) -> String {
    run(src).remove(0)
}

fn err(src: &str) -> rhue::Error {
    let [mut a, _, mut c, mut d] = engines();
    let e = a.eval(src).expect_err("expected an error");
    let e2 = c.eval(src).expect_err("expected an error (GC stress)");
    let e3 = d.eval(src).expect_err("expected an error (GC step stress)");
    assert_eq!(e.to_string(), e2.to_string());
    assert_eq!(e.to_string(), e3.to_string());
    e
}

#[test]
fn constructors_and_indexing() {
    assert_eq!(
        run("local t = {10, 20, 30} return t[1], t[3], t[4], #t"),
        ["10", "30", "nil", "3"]
    );
    assert_eq!(
        run("local t = {x = 1, ['y z'] = 2, [3] = 'three'} return t.x, t['y z'], t[3]"),
        ["1", "2", "\"three\""]
    );
    assert_eq!(
        run("local t = {} t.a = 1 t['b'] = 2 t[1] = 'one' return t.a + t.b, t[1]"),
        ["3", "\"one\""]
    );
    assert_eq!(
        run("local t = {1, 2, [2] = 'x', 3} return t[2]"),
        ["\"x\""],
        "[2] wins over an earlier position"
    );
    assert_eq!(one("local t = {{1, 2}, {3, 4}} return t[2][1]"), "3");
    assert_eq!(
        one("local t = {n = {m = {k = 'deep'}}} return t.n.m.k"),
        "\"deep\""
    );
    assert_eq!(one("local t = {} return t.missing"), "nil");
    // number keys are normalised: 1 and 1.0 are the same key, -0 and 0 too
    assert_eq!(
        one("local t = {} t[1.0] = 'a' t[-0] = 'z' return t[1] .. t[0]"),
        "\"az\""
    );
}

#[test]
fn constructors_expand_trailing_calls_and_varargs() {
    assert_eq!(
        run("local function f() return 1, 2, 3 end local t = {f()} return #t"),
        ["3"]
    );
    assert_eq!(
        run("local function f() return 1, 2, 3 end local t = {f(), f()} return #t, t[4]"),
        ["4", "3"]
    );
    assert_eq!(
        run("local function f(...) return {...} end local t = f('a', 'b') return #t, t[2]"),
        ["2", "\"b\""]
    );
    assert_eq!(
        run("local t = {(function() return 1, 2 end)()} return #t"),
        ["2"]
    );
}

#[test]
fn big_constructors_flush_in_batches() {
    let items: Vec<String> = (1..=130).map(|i| i.to_string()).collect();
    let src = format!(
        "local t = {{{}}} return #t, t[1], t[50], t[51], t[130]",
        items.join(", ")
    );
    assert_eq!(run(&src), ["130", "1", "50", "51", "130"]);
}

#[test]
fn length_and_holes() {
    assert_eq!(
        one("local t = {} for i = 1, 100 do t[i] = i end return #t"),
        "100"
    );
    assert_eq!(one("local t = {1, 2, 3} t[3] = nil return #t"), "2");
    assert_eq!(
        one("local t = {} t[3] = 'x' t[2] = 'y' t[1] = 'z' return #t"),
        "3"
    );
}

#[test]
fn nils_in_a_constructor_count_like_luau() {
    assert_eq!(one("return #{1, nil, 3}"), "3");
    assert_eq!(one("return #{nil, nil, 3}"), "3");
    assert_eq!(one("return #{1, nil, 3, nil}"), "3");
    assert_eq!(one("return #{1, nil, 3, nil, nil, nil}"), "1");
    assert_eq!(one("return #{nil}"), "0");
    assert_eq!(one("return #{name = 'x', 1, nil, 3}"), "3");
    // the constructor's nil wins over the key set before it
    assert_eq!(one("local t = {[2] = 'x', 1, nil, 3} return t[2]"), "nil");
    assert_eq!(
        one("local function f(...) return #{...} end return f(1, nil, 3)"),
        "3"
    );
    assert_eq!(run("return table.unpack({1, nil, 3})"), ["1", "nil", "3"]);
    assert_eq!(
        run("local t = table.pack(1, nil, 3) return #t, t.n"),
        ["3", "3"]
    );
    assert_eq!(one("return #table.move({1, nil, 3}, 1, 3, 1, {})"), "3");
    assert_eq!(
        run("local t = {1, nil, 3} table.insert(t, 4) return #t, t[4], table.remove(t), #t"),
        ["4", "4", "4", "3"]
    );
    // going through it skips the hole
    assert_eq!(
        one(
            "local s = '' for k, v in {1, nil, 3, nil, nil, 6, nil} do s ..= k .. v .. ' ' end return s"
        ),
        "\"11 33 66 \""
    );
}

#[test]
fn a_host_list_keeps_its_nils() {
    let mut e = Engine::new();
    e.set_global("t", vec![Some(1.0), None, Some(3.0)]);
    assert_eq!(e.eval_as::<f64>("return #t").unwrap(), 3.0);
    let back: Vec<Option<f64>> = e.eval_as("return {1, nil, 3}").unwrap();
    assert_eq!(back, [Some(1.0), None, Some(3.0)]);
}

#[test]
fn nils_where_constructor_batches_meet() {
    // batches are 50 long
    let ones = |n: usize| "1, ".repeat(n);
    let a = ones(49);
    assert_eq!(one(&format!("return #{{{a} nil, 1}}")), "51");
    assert_eq!(one(&format!("return #{{{a} nil, nil, nil, 1}}")), "53");
    assert_eq!(one(&format!("return #{{{a} nil}}")), "49");
    assert_eq!(one(&format!("return #{{{a} nil, x = 1}}")), "49");
    let none = "local function none() end";
    assert_eq!(one(&format!("{none} return #{{{a} nil, none()}}")), "49");
    let nils = "nil, ".repeat(120);
    assert_eq!(one(&format!("return #{{{nils} 1}}")), "121");
}

#[test]
fn assignment_to_fields() {
    assert_eq!(one("local t = {n = 1} t.n += 10 t.n *= 2 return t.n"), "22");
    assert_eq!(one("local t = {'a'} t[1] ..= 'b' return t[1]"), "\"ab\"");
    assert_eq!(
        run("local t = {} t.x, t.y = 1, 2 return t.x, t.y"),
        ["1", "2"]
    );
    // `i, t[i] = i + 1, 20` indexes with the old `i` (Lua manual §3.3.3)
    assert_eq!(
        run("local t = {} local i = 3 i, t[i] = i + 1, 20 return i, t[3], t[4]"),
        ["4", "20", "nil"]
    );
    // `t[f()] += 1` evaluates f once
    assert_eq!(
        run(
            "local calls = 0 local t = {0, 0} local function k() calls += 1 return 2 end t[k()] += 5 return calls, t[2]"
        ),
        ["1", "5"]
    );
    // globals holding tables
    assert_eq!(
        one("config = {} config.debug = true return config.debug"),
        "true"
    );
}

#[test]
fn methods_and_self() {
    assert_eq!(
        one("local Counter = {count = 0}
             function Counter:inc(by) self.count += by or 1 return self end
             Counter:inc():inc(5)
             return Counter.count"),
        "6"
    );
    assert_eq!(
        one("local obj = {name = 'aalto'}
             function obj.greet(self, greeting) return greeting .. ', ' .. self.name end
             return obj:greet('hi')"),
        "\"hi, aalto\""
    );
    assert_eq!(
        one("local a = {b = {}} function a.b.c() return 'nested' end return a.b.c()"),
        "\"nested\""
    );
}

#[test]
fn class_pattern_with_closures() {
    assert_eq!(
        run("local function Stack()
               local items, n = {}, 0
               local s = {}
               function s.push(v) n += 1 items[n] = v end
               function s.pop() local v = items[n] items[n] = nil n -= 1 return v end
               function s.size() return n end
               return s
             end
             local s = Stack()
             s.push('a') s.push('b') s.push('c')
             local top = s.pop()
             return top, s.size()"),
        ["\"c\"", "2"]
    );
}

/// `a .. f()` uses `a` from before `f` ran, like Luau (arithmetic doesn't).
#[test]
fn concat_reads_a_local_before_the_right_side_runs() {
    let mut e = Engine::new();
    e.eval(
        r#"
        --!nolint
        local a, b = 1, 5
        local function f() a += 1 b += 1 return "x" end
        assert(a .. f() == "1x")
        assert(a .. b .. f() == "26x")
        assert(a .. f() .. b == "3x8")
        assert(f() .. a == "x5")
        assert((a) .. (f()) == "5x")
        a = "s"
        local g = function() a = "t" return "x" end
        a ..= g()
        assert(a == "sx")
        local t = setmetatable({}, { __index = function() a = "u" return "x" end })
        assert(a .. t.k == "sxx" and a == "u")
        local n = 1
        local function h() n = 2 return 10 end
        assert(n + h() == 12)
        "#,
    )
    .unwrap_or_else(|err| panic!("{}", err.render(false)));
}

/// Positions outside the list aren't errors, like Luau: `insert` sets that key
/// and `remove` does nothing.
#[test]
fn insert_and_remove_outside_the_list() {
    let mut e = Engine::new();
    e.eval(
        r##"
        --!nolint
        local t = { 1, 2 }
        table.insert(t, 100, "far")
        table.insert(t, 0, "zero")
        table.insert(t, -5, "minus")
        assert(#t == 2 and t[100] == "far" and t[0] == "zero" and t[-5] == "minus")
        table.insert(t, 3, 3)
        table.insert(t, 1, 0)
        assert(table.concat(t, " ") == "0 1 2 3")

        for _, at in { -1, 0, 5, 100, math.huge, -math.huge } do
            assert(select("#", table.remove(t, at)) == 0)
        end
        assert(#t == 4 and t[100] == "far" and t[0] == "zero")
        assert(select("#", table.remove({})) == 0 and table.remove({}) == nil)
        assert(table.remove(t, 4) == 3 and table.remove(t) == 2 and #t == 2)

        -- still can't change a frozen one, but there's nothing to change here
        local frozen = table.freeze({ 1 })
        assert(select("#", table.remove(frozen, 5)) == 0)
        assert(not pcall(table.remove, frozen, 1))
        assert(not pcall(table.insert, frozen, 5, 1))
        "##,
    )
    .unwrap_or_else(|err| panic!("{}", err.render(false)));
}

#[test]
fn string_methods() {
    assert_eq!(one("return ('hello'):upper()"), "\"HELLO\"");
    assert_eq!(
        one("local s = 'Hello' return s:lower() .. s:len()"),
        "\"hello5\""
    );
    assert_eq!(one("local s = 'abcdef' return s:sub(2, 4)"), "\"bcd\"");
    assert_eq!(
        run("return ('abc'):sub(-2), ('abc'):byte(1), string.char(72, 105)"),
        ["\"bc\"", "97", "\"Hi\""]
    );
    assert_eq!(
        run("return ('a,b,,c'):split(',')[3], #('a,b,,c'):split(',')"),
        ["\"\"", "4"]
    );
    assert_eq!(
        run("return ('hello world'):find('o w', 1, true)"),
        ["5", "7"]
    );
    // no separator, like Luau
    assert_eq!(one("return ('ab'):rep(3, '-')"), "\"ababab\"");
    assert_eq!(one("return ('stressed'):reverse()"), "\"desserts\"");
    assert_eq!(one("return (''):rep(1e12)"), "\"\"");
    assert_eq!(
        one("return string.format('%5.2f|%-4d|%03d|%x|%s|%q', 3.14159, 7, 5, 255, 1.5, 'a\"b')"),
        "\" 3.14|7   |005|ff|1.5|\\\"a\\\\\\\"b\\\"\""
    );
    assert_eq!(one("return ('%d items'):format(3)"), "\"3 items\"");
    // the ends of 64 bits
    assert_eq!(
        one("return string.format('%d|%5.3d|%x|%X|%o', -2^63, -7, 2^63 - 1024, -1, 8)"),
        "\"-9223372036854775808| -007|7ffffffffffffc00|FFFFFFFFFFFFFFFF|10\""
    );
    // what doesn't fit is the closest that does
    assert_eq!(
        one("return string.format('%d|%d|%d|%i', 2^63, -2^64, 0/0, 1/0)"),
        "\"9223372036854775807|-9223372036854775808|0|9223372036854775807\""
    );
    // (Patterns arrived in milestone 10.)
    assert_eq!(one("return ('xa.b'):find('a.b')"), "2");
    assert_eq!(
        err("return ('x'):find('[a')").to_string(),
        "malformed pattern (missing ']')"
    );
}

#[test]
fn generic_for() {
    assert_eq!(
        one("local s = 0 for i, v in ipairs({10, 20, 30}) do s += i * v end return s"),
        "140"
    );
    assert_eq!(
        one("local n = 0 for k, v in pairs({a = 1, b = 2, 3}) do n += v end return n"),
        "6"
    );
    // luau's generalized iteration: iterate a table directly
    assert_eq!(
        one("local n = 0 for k, v in {x = 5, y = 6} do n += v end return n"),
        "11"
    );
    // insertion order is preserved for the hash part, array part first
    assert_eq!(
        one("local out = '' for k in {1, 2, z = 0, a = 0} do out ..= tostring(k) end return out"),
        "\"12za\""
    );
    // ipairs stops at the first nil
    assert_eq!(
        one("local c = 0 for _ in ipairs({1, 2, nil, 4}) do c += 1 end return c"),
        "2"
    );
    // a custom iterator function
    assert_eq!(
        one("local function range(n) local i = 0 return function() i += 1 if i <= n then return i end end end
             local s = 0 for i in range(5) do s += i end return s"),
        "15"
    );
    // stateless iterator with explicit state and control
    assert_eq!(
        one(
            "local function iter(t, i) i += 1 if t[i] then return i, t[i] end end
             local s = '' for i, v in iter, {'a', 'b'}, 0 do s ..= i .. v end return s"
        ),
        "\"1a2b\""
    );
    assert_eq!(
        err("for x in 5 do end").to_string(),
        "attempt to iterate over a number value"
    );
}

#[test]
fn clearing_fields_while_iterating() {
    assert_eq!(
        one("local t = {a = 1, b = 2, c = 3, d = 4}
             for k in pairs(t) do t[k] = nil end
             return next(t) == nil"),
        "true"
    );
}

#[test]
fn generic_for_captures_fresh_variables() {
    assert_eq!(
        run("local fs = {}
             for i, v in ipairs({'a', 'b', 'c'}) do fs[i] = function() return v end end
             return fs[1](), fs[3]()"),
        ["\"a\"", "\"c\""]
    );
    assert_eq!(
        one(
            "local f for k, v in pairs({x = 1}) do f = function() return k end break end return f()"
        ),
        "\"x\""
    );
}

#[test]
fn table_library() {
    assert_eq!(
        one(
            "local t = {} table.insert(t, 'a') table.insert(t, 'c') table.insert(t, 2, 'b') return table.concat(t, ',')"
        ),
        "\"a,b,c\""
    );
    assert_eq!(
        run("local t = {1, 2, 3} local x = table.remove(t, 1) return x, table.concat(t, ' '), #t"),
        ["1", "\"2 3\"", "2"]
    );
    assert_eq!(
        run("local t = {1, 2, 3} return table.remove(t), #t"),
        ["3", "2"]
    );
    assert_eq!(run("return table.unpack({1, 2, 3})"), ["1", "2", "3"]);
    assert_eq!(
        run("local p = table.pack(1, nil, 3) return p.n, p[3]"),
        ["3", "3"]
    );
    assert_eq!(
        one("local t = {5, 2, 8, 1} table.sort(t) return table.concat(t, ' ')"),
        "\"1 2 5 8\""
    );
    assert_eq!(
        one("local t = {'pear', 'apple', 'fig'} table.sort(t) return table.concat(t, ' ')"),
        "\"apple fig pear\""
    );
    assert_eq!(
        run("return table.find({'a', 'b', 'c'}, 'b'), table.find({'a'}, 'z')"),
        ["2", "nil"]
    );
    assert_eq!(
        one("local t = table.create(3, 0) return table.concat(t, '')"),
        "\"000\""
    );
    assert_eq!(
        one("local t = {1, 2, x = 3} table.clear(t) return next(t) == nil"),
        "true"
    );
    assert_eq!(
        one(
            "local t = {3, 1, 2} table.sort(t, function(a, b) return a > b end) return table.concat(t, ' ')"
        ),
        "\"3 2 1\""
    );
}

/// Values from Luau itself (mlua's vendored build), as %.17g so they're exact.
#[test]
fn math_noise_and_lerp_match_luau() {
    let f = |src: &str| {
        let s = one(&format!("return string.format('%.17g', {src})"));
        s.trim_matches('"').to_string()
    };
    assert_eq!(f("math.noise(1.158, 6.4)"), "0.018487945199012756");
    assert_eq!(f("math.noise(-0.25, 7.75, -3.5)"), "0.1861872673034668");
    assert_eq!(f("math.noise(255.5, 256.5, -256.5)"), "-0.125");
    assert_eq!(f("math.noise(1e9, -1e9, 3.3)"), "0.25107598304748535");
    assert_eq!(f("math.noise(1, nil, 0.5)"), "-0.5");
    // whole numbers always land on 0
    assert_eq!(f("math.noise(3)"), "0");
    assert_eq!(f("math.lerp(1, 5, 0.25)"), "2");
    // t == 1 gives b exactly, a + (b - a) * 1 would be 0.70000000000000007
    assert_eq!(f("math.lerp(0.1, 0.7, 1)"), "0.69999999999999996");
    assert_eq!(f("math.lerp(1, 5, -1)"), "-3");
}

#[test]
fn math_library() {
    assert_eq!(
        run(
            "return math.floor(3.7), math.ceil(3.2), math.abs(-4), math.max(1, 9, 3), math.min(4, -2)"
        ),
        ["3", "4", "4", "9", "-2"]
    );
    assert_eq!(
        run(
            "return math.sqrt(16), math.clamp(15, 0, 10), math.sign(-3), math.round(2.5), math.huge"
        ),
        ["4", "10", "-1", "3", "inf"]
    );
    assert_eq!(one("return math.pi > 3.14 and math.pi < 3.15"), "true");
    assert_eq!(
        one(
            "math.randomseed(7) local a = math.random(1, 6) math.randomseed(7) return a == math.random(1, 6)"
        ),
        "true"
    );
    assert_eq!(
        one(
            "for i = 1, 200 do local r = math.random(3, 5) if r < 3 or r > 5 then return false end end return true"
        ),
        "true"
    );
    assert_eq!(one("return math.log(8, 2)"), "3");
}

#[test]
fn pcall_and_error() {
    assert_eq!(
        run("return pcall(function() return 1, 2 end)"),
        ["true", "1", "2"]
    );
    assert_eq!(
        run("local ok, e = pcall(function() error('boom') end) return ok, e"),
        ["false", "\"<eval>:1: boom\""]
    );
    assert_eq!(
        run("local ok, e = pcall(function() error('boom', 0) end) return e"),
        ["\"boom\""],
        "level 0: no position"
    );
    assert_eq!(
        run("local ok, e = pcall(function() local x = nil + 1 end) return ok, e"),
        [
            "false",
            "\"<eval>:1: attempt to perform arithmetic (add) on nil\""
        ]
    );
    // non-string error values pass through untouched
    assert_eq!(
        run("local ok, e = pcall(error, {code = 42}) return e.code"),
        ["42"]
    );
    assert_eq!(run("return pcall(error)"), ["false", "nil"]);
    // pcall a native directly
    assert_eq!(run("return pcall(tonumber, '12')"), ["true", "12"]);
    assert_eq!(
        run("return pcall(nil)"),
        ["false", "\"attempt to call a nil value\""]
    );
    // errors unwind through several frames and close their upvalues
    assert_eq!(
        run("local get
             local ok = pcall(function()
               local captured = 'kept'
               get = function() return captured end
               local function deeper() error('fail') end
               deeper()
             end)
             return ok, get()"),
        ["false", "\"kept\""]
    );
    // execution continues normally after a caught error
    assert_eq!(
        one(
            "local n = 0 for i = 1, 5 do local ok = pcall(function() if i % 2 == 0 then error('even') end end) if ok then n += 1 end end return n"
        ),
        "3"
    );
    // nested pcalls
    assert_eq!(
        run(
            "return pcall(function() local ok, e = pcall(error, 'inner', 0) error(e .. '+outer', 0) end)"
        ),
        ["false", "\"inner+outer\""]
    );
}

#[test]
fn xpcall_gives_one_result_from_its_handler() {
    let fails = "local function f() error('e', 0) end";
    assert_eq!(
        run(&format!(
            "{fails} return xpcall(f, function(e) return e, 2, 3 end)"
        )),
        ["false", "\"e\""]
    );
    assert_eq!(
        run(&format!("{fails} return xpcall(f, function() end)")),
        ["false", "nil"]
    );
    // nested, through the plain native
    assert_eq!(
        run(&format!(
            "{fails} return pcall(xpcall, f, function(e) return e, 2, 3 end)"
        )),
        ["true", "false", "\"e\""]
    );
    assert_eq!(
        run("return xpcall(function() return 1, 2, 3 end, print)"),
        ["true", "1", "2", "3"]
    );
}

#[test]
fn xpcall_handlers_see_where_it_failed() {
    let where_from = "local function where()
             local s = ''
             for level = 2, 5 do s ..= tostring((debug.info(level, 'n'))) .. (debug.info(level, 'l')) .. ' ' end
             return s
         end
         local function inner()
             local x = nil
             return x.y
         end
         local function outer() inner() return 1 end
         local function start() outer() return 1 end
         ";
    for call in [
        "local _, s = xpcall(start, where) return s",
        "local co = coroutine.wrap(function()
             local _, s = xpcall(function() coroutine.yield() start() end, where)
             return s
         end) co() return co()",
    ] {
        let got = one(&format!("{where_from}{call}"));
        assert!(
            got.starts_with("\"inner8 outer10 start11 "),
            "{call}: {got}"
        );
    }
    // an error of its own points at the right line, and so does the caller's
    let got = one(&format!(
        "{where_from}local _, s = xpcall(function() start() end, debug.traceback) return s"
    ));
    for part in [":8:", ":10:", ":11:", ":12:"] {
        assert!(got.contains(part), "{part} in {got}");
    }
}

#[test]
fn xpcall_handlers_share_variables_with_what_failed() {
    assert_eq!(
        run("local seen
             local ok, r = xpcall(function()
                 local v = 1
                 seen = function() return v end
                 v = 2
                 error('x')
             end, function()
                 local junk = {}
                 for i = 1, 20 do junk[i] = {i} end
                 return seen()
             end)
             return ok, r, seen()"),
        ["false", "2", "2"]
    );
}

#[test]
fn xpcall_handlers_still_run_after_a_stack_overflow() {
    let src = "local function r() return 1 + r() end
               return xpcall(r, function(e)
                   local function deep(n) return if n == 0 then e else deep(n - 1) end
                   return (deep(3))
               end)";
    let mut e = Engine::new();
    let got: (bool, String) = e.eval_as(src).unwrap();
    assert!(!got.0 && got.1.contains("stack overflow"), "{}", got.1);
}

#[test]
fn an_xpcall_handler_can_run_out_of_instructions() {
    let mut e = Engine::new();
    e.set_instruction_limit(Some(10_000));
    let err = e
        .eval("return xpcall(function() local function f() error('x') end f() end, function() while true do end end)")
        .unwrap_err();
    assert!(err.to_string().contains("instruction"), "{err}");
    // and the engine's fine after
    assert_eq!(e.eval_as::<f64>("return 1 + 1").unwrap(), 2.0);
}

#[test]
fn error_levels_point_at_the_caller() {
    let mut e = Engine::new();
    let src = "local function check(x)\n  if type(x) ~= 'number' then error('expected a number', 2) end\nend\ncheck('oops')";
    let err = e.eval_named("lvl.rhue", src).unwrap_err();
    assert_eq!(err.to_string(), "expected a number");
    assert_eq!(
        err.diagnostic().span().text(src),
        "check('oops')",
        "level 2 blames the call site"
    );
}

#[test]
fn uncaught_error_objects() {
    assert_eq!(
        err("error({})").to_string(),
        "(error object is a table value)"
    );
    assert_eq!(err("error('plain message')").to_string(), "plain message");
}

#[test]
fn stack_overflow_can_be_caught_but_the_instruction_limit_cannot() {
    assert_eq!(
        run(
            "local function f() return f() + 1 end local ok, e = pcall(f) return ok, e:find('stack overflow', 1, true) ~= nil"
        ),
        ["false", "true"]
    );
    let mut e = Engine::new();
    e.set_instruction_limit(Some(100_000));
    let err = e
        .eval("return pcall(function() while true do end end)")
        .unwrap_err();
    assert!(err.to_string().contains("instruction limit"));
}

#[test]
fn indexing_errors() {
    assert_eq!(
        err("local t = nil return t.x").to_string(),
        "attempt to index nil with 'x'"
    );
    assert_eq!(
        err("local n = 5 n.x = 1").to_string(),
        "attempt to index number with 'x'"
    );
    assert_eq!(
        err("local t = {} t[nil] = 1").to_string(),
        "table index is nil"
    );
    assert_eq!(
        err("local t = {} t[0/0] = 1").to_string(),
        "table index is NaN"
    );
    assert_eq!(
        err("local t = {} t.x.y = 1").to_string(),
        "attempt to index nil with 'y'"
    );
    assert_eq!(
        err("local t = {} t:nope()").to_string(),
        "attempt to call a nil value"
    );
}

#[test]
fn raw_functions_and_next() {
    assert_eq!(
        run(
            "local t = {} rawset(t, 'k', 'v') return rawget(t, 'k'), rawlen({1, 2}), rawequal(t, t)"
        ),
        ["\"v\"", "2", "true"]
    );
    assert_eq!(run("local t = {7} return next(t)"), ["1", "7"]);
    assert_eq!(
        err("next({}, 'missing')").to_string(),
        "invalid key to 'next'"
    );
}

#[test]
fn arrays_can_be_cleared_while_looping() {
    for iter in ["t", "pairs(t)", "next, t"] {
        let count = |body: &str| {
            run(&format!(
                "local t, n = {{ 1, 2, 3, 4, 5, x = 6 }}, 0 for k in {iter} do n += 1 {body} end return n"
            ))
        };
        // the one it's on, the ones ahead, all of them, and from the end
        assert_eq!(count("t[k] = nil"), ["6"], "{iter}");
        assert_eq!(
            count("if k ~= 'x' then t[6 - k] = nil end"),
            ["4"],
            "{iter}"
        );
        assert_eq!(count("for i = 1, 5 do t[i] = nil end"), ["2"], "{iter}");
        assert_eq!(
            count("if k == 5 then t[5] = nil t[4] = nil end"),
            ["6"],
            "{iter}"
        );
    }
    // 3 was never in the array part here, so it doesn't start the rest over
    assert_eq!(
        run(
            "local t, n = table.create(8), 0 t[1] = 1 t.a = 1 t.b = 1 t[3] = 1 t.c = 1 for k in t do n += 1 if k == 3 then t[3] = nil end if n > 20 then break end end return n"
        ),
        ["5"]
    );
    assert_eq!(
        err("next({ 1, 2 }, 1000)").to_string(),
        "invalid key to 'next'"
    );
}

#[test]
fn clearing_a_number_that_moved_into_the_array() {
    // 2 starts out between the names and moves once there's a 1
    for names in [2, 20] {
        for iter in ["t", "pairs(t)", "next, t"] {
            assert_eq!(
                run(&format!(
                    "local t, n = {{}}, 0
                     for i = 1, {names} do t['a' .. i] = i end
                     t[2] = 2
                     for i = 1, {names} do t['b' .. i] = i end
                     t[1] = 1
                     for k in {iter} do n += 1 t[k] = nil end
                     return n, next(t)"
                )),
                [(names * 2 + 2).to_string().as_str(), "nil"],
                "{iter}, {names}"
            );
        }
    }
    // same when it goes back and forth
    assert_eq!(
        run("local t, n = { a = 1, b = 2 }, 0
             for i = 1, 30 do t[2] = i t[1] = i t[2] = nil t[1] = nil end
             t.c = 3 t[2] = 2 t[1] = 1
             for k in t do n += 1 t[k] = nil end
             return n, next(t)"),
        ["5", "nil"]
    );
}

#[test]
fn tables_compare_by_identity_and_print_as_addresses() {
    assert_eq!(
        run("local a, b = {}, {} return a == b, a == a"),
        ["false", "true"]
    );
    let mut e = Engine::new();
    let out = Rc::new(RefCell::new(Vec::new()));
    let sink = out.clone();
    e.on_print(move |l| sink.borrow_mut().push(l.to_string()));
    e.eval("print({})").unwrap();
    assert!(out.borrow()[0].starts_with("table: 0x"));
}

// ─ Garbage Collection ────────────────────────────────────────────────────────

#[test]
fn garbage_is_collected_and_memory_stays_bounded() {
    let mut e = Engine::new();
    e.eval("for i = 1, 200000 do local t = {i, tostring(i), {nested = i}} end")
        .unwrap();
    let stats = e.heap_stats();
    assert!(
        stats.collections > 0,
        "the loop should have triggered collections"
    );
    e.gc();
    let after = e.heap_stats();
    assert!(after.tables < 50, "garbage tables were freed: {after:?}");
    assert!(after.bytes < 2_000_000, "memory stays bounded: {after:?}");
}

#[test]
fn closures_and_strings_are_collected_too() {
    let mut e = Engine::new();
    e.eval("for i = 1, 50000 do local f = function() return i .. '!' end f() end")
        .unwrap();
    e.gc();
    let s = e.heap_stats();
    assert!(s.functions < 200 && s.strings < 2000, "{s:?}");
}

#[test]
fn reachable_data_survives_collection() {
    let mut e = Engine::new();
    e.eval("keep = {} for i = 1, 1000 do keep[i] = {id = i, name = 'item' .. i} end")
        .unwrap();
    e.gc();
    e.eval("for i = 1, 100000 do local junk = {i} end").unwrap();
    e.gc();
    assert_eq!(
        e.eval("return keep[500].name, #keep").unwrap(),
        [Value::from("item500"), Value::Number(1000.0)]
    );
}

#[test]
fn cycles_are_collected() {
    let mut e = Engine::new();
    e.gc();
    let before = e.heap_stats().tables;
    e.eval("for i = 1, 1000 do local a, b = {}, {} a.other = b b.other = a end")
        .unwrap();
    e.gc();
    assert_eq!(e.heap_stats().tables, before);
}

#[test]
fn collectgarbage_from_scripts() {
    assert_eq!(
        one("local before = collectgarbage('count') return type(before)"),
        "\"number\""
    );
    assert_eq!(
        one("for i = 1, 1000 do local t = {} end collectgarbage() return 1"),
        "1"
    );
    assert_eq!(err("collectgarbage('bogus')").kind, ErrorKind::Runtime);
}

// ─ Incremental Collection ────────────────────────────────────────────────────

#[test]
fn collectgarbage_step_finishes_a_cycle_eventually() {
    let mut e = Engine::new();
    e.set_auto_gc(false);
    let out = e
        .eval(
            "for i = 1, 5000 do local t = {i} end
             local steps = 0
             repeat steps += 1 until collectgarbage('step')
             return steps",
        )
        .unwrap();
    assert!(matches!(out[0], Value::Number(n) if n >= 1.0), "{out:?}");
    assert_eq!(e.heap_stats().collections, 1);
    assert!(e.heap_stats().tables < 50, "{:?}", e.heap_stats());
}

#[test]
fn incremental_collection_keeps_up_with_garbage() {
    let mut e = Engine::new();
    e.set_incremental_gc(true);
    e.eval(
        "keep = {}
         for i = 1, 20000 do keep[i] = {tostring(i)} end
         for i = 1, 300000 do local t = {i, {i}} end",
    )
    .unwrap();
    let stats = e.heap_stats();
    assert!(stats.collections > 0, "{stats:?}");
    assert!(stats.tables < 200000, "{stats:?}");
    assert_eq!(
        e.eval_expr("keep[12345][1]").unwrap(),
        Value::String("12345".into())
    );
}

#[test]
fn gc_step_frees_garbage_and_keeps_the_rest() {
    let mut e = Engine::new();
    e.set_auto_gc(false);
    e.eval(
        "keep = {}
         for i = 1, 2000 do keep[i] = {i} end
         for i = 1, 20000 do local t = {i} end",
    )
    .unwrap();
    let mut steps = 0;
    while !e.gc_step(4) {
        steps += 1;
    }
    assert!(
        steps > 1,
        "one step did the whole cycle, make the heap bigger"
    );
    let stats = e.heap_stats();
    assert_eq!(stats.collections, 1);
    assert!(stats.tables < 2100, "{stats:?}");
    assert_eq!(e.eval_expr("#keep").unwrap(), Value::Number(2000.0));
}

// the script runs between steps and stores new objects into tables, upvalues
// and coroutines marking already went over, which is what the barriers cover
#[test]
fn stores_between_steps_are_seen() {
    let mut e = Engine::new();
    e.set_auto_gc(false);
    e.eval(
        "keep = {}
         for i = 1, 3000 do keep[i] = {} end
         local held
         function hold(v) held = v end
         function get() return held end
         co = coroutine.wrap(function()
             local mine
             while true do
                 local cmd, v = coroutine.yield(mine)
                 if cmd == 'set' then mine = v end
             end
         end)
         co()",
    )
    .unwrap();
    // into the middle of marking
    for _ in 0..20 {
        assert!(!e.gc_step(1));
    }
    e.eval(
        "for i = 1, 3000 do keep[i].x = {tostring(i)} end
         hold({'upvalue'})
         co('set', {'coroutine'})",
    )
    .unwrap();
    while !e.gc_step(1) {}
    // and a second cycle, so anything the first one missed is gone by now
    e.gc();
    assert_eq!(
        e.eval_expr("keep[2999].x[1]").unwrap(),
        Value::String("2999".into())
    );
    assert_eq!(
        e.eval_expr("get()[1]").unwrap(),
        Value::String("upvalue".into())
    );
    assert_eq!(
        e.eval_expr("co('get')[1]").unwrap(),
        Value::String("coroutine".into())
    );
}

#[test]
fn weak_tables_clear_under_incremental_collection() {
    let mut e = Engine::new();
    e.set_auto_gc(false);
    e.eval(
        "cache = setmetatable({}, {__mode = 'v'})
         kept = {}
         for i = 1, 100 do
             local t = {i}
             cache[i] = t
             if i % 2 == 0 then kept[i] = t end
         end",
    )
    .unwrap();
    while !e.gc_step(1) {}
    assert_eq!(
        e.eval("local n = 0 for _ in cache do n += 1 end return n")
            .unwrap()[0],
        Value::Number(50.0)
    );
}

#[test]
fn automatic_collection_can_be_turned_off() {
    let mut e = Engine::new();
    e.set_auto_gc(false);
    let garbage = "for i = 1, 200000 do local t = {i, tostring(i)} end";
    e.eval(garbage).unwrap();
    let piled = e.heap_stats();
    assert_eq!(piled.collections, 0, "{piled:?}");
    assert!(piled.tables >= 200000, "{piled:?}");
    // the host collects when it suits it, between frames
    e.gc();
    let after = e.heap_stats();
    assert_eq!(after.collections, 1);
    assert!(after.tables < 50, "{after:?}");
    // and back on, it collects on its own again
    e.set_auto_gc(true);
    e.eval(garbage).unwrap();
    assert!(e.heap_stats().collections > 1);
}

#[test]
fn the_memory_limit_still_collects_with_automatic_collection_off() {
    let mut e = Engine::new();
    e.set_auto_gc(false);
    e.set_memory_limit(Some(4 << 20));
    // far more garbage than the limit, but little of it live at once
    e.eval("for i = 1, 200000 do local t = {i, {i}} end")
        .unwrap();
    assert!(e.heap_stats().collections > 0);
    assert!(e.memory_used() <= 4 << 20);
    // live data over the limit still stops the script
    let err = e
        .eval("keep = {} for i = 1, 200000 do keep[i] = {i} end")
        .unwrap_err();
    assert_eq!(err.to_string(), "not enough memory");
}

#[test]
fn collectgarbage_still_collects_with_automatic_collection_off() {
    let mut e = Engine::new();
    e.set_auto_gc(false);
    e.eval("for i = 1, 1000 do local t = {} end collectgarbage()")
        .unwrap();
    assert_eq!(e.heap_stats().collections, 1);
}

#[test]
fn values_held_by_the_host_survive_collection() {
    let mut e = Engine::new();
    let t = e.eval("return {answer = 42}").unwrap().remove(0);
    let f = e
        .eval("return function(x) return x * 2 end")
        .unwrap()
        .remove(0);
    for _ in 0..3 {
        e.eval("for i = 1, 50000 do local junk = {i} end").unwrap();
        e.gc();
    }
    e.set_global("t", t.clone());
    e.set_global("double", f.clone());
    assert_eq!(
        e.eval_expr("double(t.answer)").unwrap(),
        Value::Number(84.0)
    );
    // once the host drops them (and the globals are cleared), they can go
    e.set_global("t", Value::Nil);
    e.set_global("double", Value::Nil);
    drop((t, f));
    e.gc();
}

#[test]
#[should_panic(expected = "from one Engine was passed to another")]
fn handles_cannot_cross_engines() {
    let mut a = Engine::new();
    let mut b = Engine::new();
    let t = a.eval("return {}").unwrap().remove(0);
    b.set_global("t", t);
}

#[test]
fn deep_structures_do_not_overflow_the_collector() {
    let mut e = Engine::new();
    e.eval("local list = nil for i = 1, 200000 do list = {next = list} end keep_list = list")
        .unwrap();
    e.gc();
    assert!(e.heap_stats().tables >= 200000);
    e.eval("keep_list = nil").unwrap();
    e.gc();
    assert!(e.heap_stats().tables < 100);
}

// ─ Weak Tables ───────────────────────────────────────────────────────────────

/// Fills `w` from a function (so nothing's left in this frame's registers),
/// collects, and returns what's left in it, sorted.
const WEAK: &str = "
local keep = {}
-- the string stores go last so no register still holds a table when it
-- returns (the collector scans the stack up to its top)
local function fill(w)
    w[{}] = 'gone key'
    w[1] = {}
    w.gone = {}
    w[keep] = 'kept key'
    w.kept = keep
    w.text = 'strings stay'
end
local function left(w)
    local out = {}
    for k, v in pairs(w) do
        local name = if k == keep then 'keep' elseif type(k) == 'table' then 'table' else tostring(k)
        table.insert(out, name .. '=' .. type(v))
    end
    table.sort(out)
    return table.concat(out, ' ')
end
";

#[test]
fn weak_tables_drop_what_nothing_else_holds() {
    let src = |mode: &str| {
        format!(
            "{WEAK} local w = setmetatable({{}}, {{__mode = '{mode}'}}) fill(w) collectgarbage() return left(w)"
        )
    };
    // weak keys: the table key nothing holds goes, values are held
    assert_eq!(
        one(&src("k")),
        "\"1=table gone=table keep=string kept=table text=string\""
    );
    // weak values: the table and function values nothing holds go
    assert_eq!(
        one(&src("v")),
        "\"keep=string kept=table table=string text=string\""
    );
    assert_eq!(one(&src("kv")), "\"keep=string kept=table text=string\"");
    // and a plain table keeps everything
    assert_eq!(
        one(&format!(
            "{WEAK} local w = {{}} fill(w) collectgarbage() return left(w)"
        )),
        "\"1=table gone=table keep=string kept=table table=string text=string\""
    );
}

#[test]
fn the_mode_counts_at_each_collection() {
    // read off the metatable when collecting, like Luau, so it can change
    assert_eq!(
        one(&format!(
            "{WEAK} local mt = {{}} local w = setmetatable({{}}, mt)
             fill(w) collectgarbage() local before = left(w)
             mt.__mode = 'v' collectgarbage() return before .. ' | ' .. left(w)"
        )),
        "\"1=table gone=table keep=string kept=table table=string text=string | keep=string kept=table table=string text=string\""
    );
}

#[test]
fn frozen_weak_tables_still_get_cleared() {
    assert_eq!(
        one(&format!(
            "{WEAK} local w = setmetatable({{}}, {{__mode = 'k'}}) fill(w) table.freeze(w)
             collectgarbage() return left(w)"
        )),
        "\"1=table gone=table keep=string kept=table text=string\""
    );
}

#[test]
fn a_weak_cache_lets_its_keys_go() {
    let mut e = Engine::new();
    e.eval(
        "cache = setmetatable({}, {__mode = 'k'})
         for i = 1, 10000 do cache[{}] = {i} end",
    )
    .unwrap();
    e.gc();
    assert_eq!(e.eval("return next(cache)").unwrap(), [Value::Nil]);
    // weak keys, not ephemerons: the values were marked through their entries,
    // so they go on the collection after the entries do
    e.gc();
    assert!(e.heap_stats().tables < 50, "{:?}", e.heap_stats());
}

/// The last one written wins, whichever way it's written.
#[test]
fn constructor_keys_and_positions_go_in_order() {
    for (src, want) in [
        ("{1, 2, [2] = 9, 3}", "1 9 3"),
        ("{1, [1] = 5}", "5"),
        ("{[1] = 5, 1}", "1"),
        ("{10, [k] = 20, 30, [k + 1] = 40}", "20 40"),
        ("{1, 2, [3] = 9, table.unpack({3, 4, 5})}", "1 2 3 4 5"),
        ("{1, x = 1, 2, y = 2, 3}", "1 2 3"),
        ("{f(1), [f(2)] = f(3), f(4)}", "1 4"),
    ] {
        let src =
            format!("local k = 1 local function f(x) return x end return table.concat({src}, ' ')");
        assert_eq!(one(&src), format!("{want:?}"), "{src}");
    }
    assert_eq!(
        run("local t = {1, nil, [5] = 5, 3} return #t, t[3], t[5]"),
        ["3", "3", "5"]
    );
}
