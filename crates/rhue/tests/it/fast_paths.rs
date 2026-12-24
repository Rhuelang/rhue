//! Milestone 7: performance work that can't change behaviour. Inline caches
//! meeting tables of different shapes, the `..K` comparisons and fused jumps,
//! the instruction budget's new accounting, the register window and spare stack
//! slots under the collector, natives that never touch the VM, and where the
//! verifier sits in the pipeline.

use rhue::{Context, Engine, ErrorKind, Function, ScriptError, Value};

fn engines() -> Vec<Engine> {
    let plain = Engine::new();
    let mut stressed = Engine::new();
    stressed.set_gc_stress(true);
    let mut stepped = Engine::new();
    stepped.set_gc_step_stress(true);
    vec![plain, stressed, stepped]
}

fn each(test: impl Fn(&mut Engine)) {
    for mut e in engines() {
        test(&mut e);
    }
}

fn eval_str(e: &mut Engine, src: &str) -> String {
    e.eval(src)
        .unwrap_or_else(|err| panic!("{}", err.render(false)))
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join(" ")
}

// ─ Inline Caches ─────────────────────────────────────────────────────────────

#[test]
fn field_caches_survive_tables_of_different_shapes() {
    each(|e| {
        // one GETFIELD site sees `x` at a different position in each table, and
        // in tables that lack it entirely
        let src = "
            local shapes = {
                {x = 1},
                {a = 0, x = 2},
                {a = 0, b = 0, c = 0, x = 3},
                {a = 0},
                {},
                {a = 0, b = 0, c = 0, d = 0, e = 0, f = 0, g = 0, h = 0, i = 0, x = 4},
            }
            local out = {}
            for round = 1, 3 do
                for i, t in ipairs(shapes) do
                    out[#out + 1] = t.x or 'nil'
                end
            end
            return table.concat(out, ',')";
        assert_eq!(
            eval_str(e, src),
            "1,2,3,nil,nil,4,1,2,3,nil,nil,4,1,2,3,nil,nil,4"
        );
    });
}

#[test]
fn field_caches_follow_deletes_and_reinserts() {
    each(|e| {
        let src = "
            local t = {a = 1, b = 2, c = 3}
            local seen = {}
            for i = 1, 4 do
                seen[#seen + 1] = tostring(t.c)
                if i == 1 then t.a = nil end      -- tombstone before c
                if i == 2 then t.c = nil end      -- c itself gone
                if i == 3 then t.c = 30 end       -- back, maybe elsewhere
            end
            -- Enough churn to compact the tombstones and move entries.
            for i = 1, 40 do t['k' .. i] = i end
            for i = 1, 40 do t['k' .. i] = nil end
            for i = 41, 60 do t['k' .. i] = i end
            seen[#seen + 1] = tostring(t.c)
            seen[#seen + 1] = tostring(t.b)
            return table.concat(seen, ',')";
        assert_eq!(eval_str(e, src), "3,3,nil,30,30,2");
    });
}

#[test]
fn set_field_caches_only_overwrite_existing_keys() {
    each(|e| {
        let src = "
            local function mark(t) t.seen = true t.count = (t.count or 0) + 1 return t end
            local a = mark(mark({}))
            local b = mark({count = 10, other = 1})
            local c = mark({other = 1, seen = false})
            return a.count, b.count, c.count, a.seen, c.seen, b.other";
        assert_eq!(eval_str(e, src), "2 11 1 true true 1");
    });
}

#[test]
fn global_caches_follow_removal_and_redefinition() {
    each(|e| {
        let src = "
            g1, g2, g3 = 1, 2, 3
            local function read() return tostring(g1) .. tostring(g2) .. tostring(g3) end
            local out = {read()}
            g1 = nil             -- removal moves another global into its slot
            out[#out + 1] = read()
            g1 = 10
            out[#out + 1] = read()
            return table.concat(out, ' ')";
        assert_eq!(eval_str(e, src), "123 nil23 1023");
    });
}

#[test]
fn small_tables_grow_into_hashed_ones_without_losing_order() {
    each(|e| {
        let src = "
            local t = {}
            for i = 1, 20 do t['k' .. i] = i end
            local order = {}
            for k, v in pairs(t) do order[#order + 1] = v end
            local s = 0
            for i = 1, 20 do s += t['k' .. i] end
            return table.concat(order, ','), s";
        assert_eq!(
            eval_str(e, src),
            "1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20 210"
        );
    });
}

// ─ Comparisons Against Constants ─────────────────────────────────────────────

#[test]
fn constant_comparisons_match_register_comparisons() {
    let mut e = Engine::new();
    // each comparison written with the constant on the right, on the left, and
    // with both sides in registers must agree, NaN and strings included
    let values = ["-1", "0", "1", "2.5", "0/0", "math.huge", "-math.huge"];
    let constants = ["0", "1", "2.5", "-1"];
    let ops = ["==", "~=", "<", "<=", ">", ">="];
    for v in values {
        for k in constants {
            for op in ops {
                let src = format!(
                    "local v = {v} local k = {k}
                     return (v {op} {k}), ({k} {op} v), (v {op} k), (k {op} v)"
                );
                let got = eval_str(&mut e, &src);
                let parts: Vec<&str> = got.split(' ').collect();
                assert_eq!(parts[0], parts[2], "{v} {op} {k}: {got}");
                assert_eq!(parts[1], parts[3], "{k} {op} {v}: {got}");
            }
        }
    }
    let src = "local s = 'b'
               return s < 'c', 'a' < s, s >= 'b', 'b' == s, s ~= 'b', s > 'a'";
    assert_eq!(eval_str(&mut e, src), "true true true true false true");
}

#[test]
fn constant_comparison_errors_read_like_lua() {
    let mut e = Engine::new();
    let cases = [
        (
            "local x = 's' return x < 1",
            "attempt to compare string < number",
        ),
        (
            "local x = 's' return 1 < x",
            "attempt to compare number < string",
        ),
        (
            "local x = 's' return x > 1",
            "attempt to compare number < string",
        ),
        (
            "local x = {} return x >= 1",
            "attempt to compare number <= table",
        ),
        (
            "local x = {} return 1 >= x",
            "attempt to compare table <= number",
        ),
        (
            "local x = nil return x <= 'a'",
            "attempt to compare nil <= string",
        ),
    ];
    for (src, want) in cases {
        let err = e.eval(src).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Runtime);
        assert_eq!(err.to_string(), want, "{src}");
    }
    // equality never errors
    assert_eq!(
        eval_str(&mut e, "local t = {} return t == 1, 'a' ~= t"),
        "false true"
    );
}

#[test]
fn comparisons_drive_loops_and_branches() {
    let mut e = Engine::new();
    let src = "
        local n, steps = 27, 0
        while n ~= 1 do
            if n % 2 == 0 then n = n // 2 else n = 3 * n + 1 end
            steps += 1
        end
        local hits = 0
        for i = 1, 100 do
            if i > 10 and i <= 20 or i == 50 then hits += 1 end
        end
        repeat steps -= 100 until steps < 0
        return steps, hits";
    assert_eq!(eval_str(&mut e, src), "-89 11");
}

// ─ The Instruction Budget ────────────────────────────────────────────────────

#[test]
fn every_kind_of_loop_is_stopped_by_the_instruction_limit() {
    let loops = [
        "while true do end",
        "repeat local x = 1 until false",
        "for i = 1, math.huge do end",
        "local t = {} for i = 1, 10 do t[i] = i end while true do for _ in t do end end",
        "local t = setmetatable and {} or {} while true do for _, v in ipairs({1, 2, 3}) do end end",
        "local function f() return f() end f()",
        "local function f(n) if n > 0 then return f(n - 1) end return f(100) end f(1)",
        "local x = 0 while x >= 0 do x = x + 1 if x > 5 then x = 0 end end",
        "local t = {} while true do table.sort({3, 2, 1}, function(a, b) return a < b end) end",
    ];
    for src in loops {
        let mut e = Engine::new();
        e.set_instruction_limit(Some(50_000));
        let err = e.eval(src).expect_err(src);
        assert!(
            err.to_string().contains("instruction limit")
                || err.to_string().contains("stack overflow"),
            "{src}: {err}"
        );
    }
}

#[test]
fn the_instruction_limit_is_roughly_an_instruction_count() {
    // a loop body of a few instructions, run 1000 times, fits in a budget a
    // little above its size and not in one well below it
    let src = "local s = 0 for i = 1, 1000 do s += i * 2 end return s";
    let mut e = Engine::new();
    e.set_instruction_limit(Some(10_000));
    assert_eq!(eval_str(&mut e, src), "1001000");
    e.set_instruction_limit(Some(1_000));
    assert!(e.eval(src).is_err());
}

// ─ The Stack ─────────────────────────────────────────────────────────────────

#[test]
fn natives_calling_scripts_in_a_loop_reuse_the_stack() {
    each(|e| {
        e.register(
            "sum_with",
            |cx: &mut Context, f: Function, n: i64| -> Result<f64, ScriptError> {
                let mut total = 0.0;
                for i in 1..=n {
                    total += cx.call::<f64>(&f, (i,))?;
                }
                Ok(total)
            },
        );
        let src = "
            local junk = {}
            local total = sum_with(function(i)
                junk[i % 7] = {i, tostring(i)}   -- garbage between calls
                return i * 2
            end, 2000)
            return total, #junk";
        assert_eq!(eval_str(e, src), "4002000 6");
    });
}

#[test]
fn deep_and_wide_frames_keep_their_values_under_collection() {
    each(|e| {
        // frames at many depths, each with many registers live, while natives
        // and the collector run in between
        let mut src = String::from("local function f(n)\n");
        for i in 0..60 {
            src.push_str(&format!("local v{i} = {{n = n + {i}}}\n"));
        }
        src.push_str("if n > 0 then f(n - 1) end\nlocal s = 0\n");
        for i in 0..60 {
            src.push_str(&format!("s += v{i}.n\n"));
        }
        src.push_str("tostring(s) return s\nend\nreturn f(20)");
        assert_eq!(eval_str(e, &src), "2970");
    });
}

#[test]
fn many_results_and_arguments_cross_the_register_window() {
    each(|e| {
        let src = "
            local function many(n) local t = {} for i = 1, n do t[i] = i end return table.unpack(t) end
            local function count(...) return select('#', ...) end
            local function sum(...) local s = 0 for _, v in {...} do s += v end return s end
            return count(many(600)), sum(many(600)), #{many(300), many(300)}";
        assert_eq!(eval_str(e, src), "600 180300 301");
    });
}

// ─ Natives ───────────────────────────────────────────────────────────────────

#[test]
fn typed_natives_convert_arguments_lazily_and_report_the_right_index() {
    let mut e = Engine::new();
    e.register("pair", |a: f64, b: String| format!("{a}:{b}"));
    e.register("count", |n: i64| n + 1);
    e.register("tail", |first: f64, rest: rhue::Variadic<f64>| {
        first + rest.iter().sum::<f64>()
    });
    assert_eq!(
        eval_str(&mut e, "return pair(1, 'x'), count(41), tail(1, 2, 3)"),
        "1:x 42 6"
    );
    let err = e.eval("return pair(1, 2)").unwrap_err();
    assert_eq!(
        err.to_string(),
        "invalid argument #2 to 'pair' (string expected, got number)"
    );
    let err = e.eval("return tail(1, 2, 'x')").unwrap_err();
    assert_eq!(
        err.to_string(),
        "invalid argument #3 to 'tail' (number expected, got string)"
    );
    let err = e.eval("return count()").unwrap_err();
    assert_eq!(
        err.to_string(),
        "invalid argument #1 to 'count' (number expected, got nil)"
    );
    // results of several kinds come back intact
    e.register("three", || (1, "two", Value::Bool(true)));
    assert_eq!(eval_str(&mut e, "return three()"), "1 two true");
}

// ─ The Verifier ──────────────────────────────────────────────────────────────

#[test]
fn compiled_chunks_verify() {
    let mut e = Engine::new();
    let p = e
        .compile(
            "v",
            "local t = {...} local function f(a, ...) return a, ... end
             for k, v in pairs(t) do print(k, v) end
             return f(table.unpack(t))",
        )
        .unwrap();
    rhue_bytecode::verify(p.proto()).unwrap();
}

#[test]
fn hand_built_backward_branches_are_charged_too() {
    use rhue_bytecode::{Instr, Op, Proto};
    use std::rc::Rc;
    // `JMPIF` jumping back to itself: the compiler never emits a backward
    // conditional jump, but the budget must still hold for any bytecode that
    // verifies
    let code = vec![
        Instr::abc(Op::LoadB, 0, 1, 0),
        Instr::asbx(Op::JmpIf, 0, -1),
        Instr::abc(Op::Return, 0, 0, 0),
    ];
    let p = Proto {
        spans: vec![rhue::Span::default(); code.len()],
        code,
        max_stack: 1,
        is_vararg: true,
        ..Proto::default()
    };
    rhue_bytecode::verify(&p).unwrap();
    let mut e = Engine::new();
    e.set_instruction_limit(Some(10_000));
    let err = e.run(&rhue::Chunk::from_proto(Rc::new(p))).unwrap_err();
    assert!(err.to_string().contains("instruction limit"), "{err}");
}

#[test]
fn unpack_ranges_that_overflow_are_rejected() {
    let mut e = Engine::new();
    for src in [
        "return table.unpack({1, 2}, -1e300, 1e300)",
        "return table.unpack({1, 2}, -9e18, 9e18)",
    ] {
        let err = e.eval(src).unwrap_err();
        assert_eq!(err.to_string(), "too many results to unpack");
    }
}

#[test]
fn the_engine_refuses_bytecode_that_does_not_verify() {
    use rhue_bytecode::{Instr, Op, Proto};
    use std::rc::Rc;
    let code = vec![
        Instr::abc(Op::Move, 9, 0, 0),
        Instr::abc(Op::Return, 0, 0, 0),
    ];
    let p = Proto {
        spans: vec![rhue::Span::default(); code.len()],
        code,
        max_stack: 2,
        ..Proto::default()
    };
    let mut e = Engine::new();
    let err = e.run(&rhue::Chunk::from_proto(Rc::new(p))).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Compile);
    assert_eq!(
        err.to_string(),
        "invalid bytecode in <main> at 0: target register R9 is beyond max_stack 2"
    );
    // compiled chunks are marked verified, so running them again is free
    let p = e.compile("ok", "return 1").unwrap();
    assert!(p.proto().verified.get());
}

#[test]
fn imports_follow_the_globals_they_came_from() {
    each(|e| {
        // cached in the loop, then the global it came through gets replaced
        assert_eq!(
            eval_str(
                e,
                "local m = math
local function f() return math.floor(2.5) end
local a = 0
for _ = 1, 3 do a += f() end
math = {floor = function() return 7 end}
local b = f()
math = m
return a, b, f()"
            ),
            "6 7 2"
        );
        // a frozen table of the script's own, replaced and then removed
        assert_eq!(
            eval_str(
                e,
                "M = table.freeze({x = 1})
local function g() return M.x end
local a = g() + g()
M = table.freeze({x = 5})
local b = g()
M = nil
return a, b, pcall(g)"
            ),
            "2 5 false <eval>:2: attempt to index nil with 'x'"
        );
        // the host replacing it between runs
        e.eval("L = table.freeze({v = 1})\nfunction h() return L.v end")
            .unwrap();
        assert_eq!(eval_str(e, "return h(), h()"), "1 1");
        e.set_global("L", Value::Nil);
        assert_eq!(eval_str(e, "return (pcall(h))"), "false");
        // fields that aren't there, and ones behind a metatable
        assert_eq!(eval_str(e, "return math.nope"), "nil");
        assert_eq!(
            eval_str(
                e,
                "P = setmetatable({}, {__index = {x = 3}})\nreturn P.x, P.x"
            ),
            "3 3"
        );
    });
}

#[test]
fn imports_of_tables_that_can_change() {
    // tables that aren't frozen never get cached
    let mut e = Engine::unfrozen();
    assert_eq!(
        eval_str(
            &mut e,
            "local function f() return math.floor(2.5) end
local a = f() + f()
math.floor = function() return 9 end
return a, f()"
        ),
        "4 9"
    );
    let mut e = Engine::new();
    assert_eq!(
        eval_str(
            &mut e,
            "T = {x = 1}
local function g() return T.x end
local a = g() + g()
T.x = 2
return a, g()"
        ),
        "2 2"
    );
}

#[test]
fn imports_in_environments_and_shared_chunks() {
    let mut e = Engine::new();
    // an environment's own `math` wins, the engine's stays the library
    let env = e.create_environment();
    e.eval("local _ = math.floor(1.5)").unwrap();
    let v = e
        .eval_in(
            &env,
            "math = {floor = function() return 1 end}
local function f() return math.floor(5.5) end
return f() + f()",
        )
        .unwrap();
    assert_eq!(v, [Value::Number(2.0)]);
    assert_eq!(eval_str(&mut e, "return math.floor(5.5)"), "5");
    // one compiled chunk run by two engines, each with its own `lib`
    let mut a = Engine::new();
    let mut b = Engine::new();
    a.eval("lib = table.freeze({v = 1})").unwrap();
    b.eval("lib = table.freeze({v = 2})").unwrap();
    let chunk = a.compile("shared", "return lib.v").unwrap();
    for _ in 0..3 {
        assert_eq!(a.run(&chunk).unwrap(), [Value::Number(1.0)]);
        assert_eq!(b.run(&chunk).unwrap(), [Value::Number(2.0)]);
    }
}

// ─ Reused Closures ───────────────────────────────────────────────────────────

/// Makes piles of closures that die, keeps a few, and checks the kept ones
/// still have their own variables after the rest got reused.
#[test]
fn new_closures_dont_disturb_old_ones() {
    each(|e| {
        let src = "
            local kept = {}
            local function pair(n)
                local shared = n
                return function(by) shared += by return shared end, function() return shared end
            end
            local bad = 0
            for i = 1, 300 do
                local a, b, c = i, i * 2, i * 3
                local copies = function() return a + b + c end
                local n = i
                local count = function() n += 1 return n end
                local add, get = pair(i)
                add(1)
                if i % 60 == 0 then
                    kept[#kept + 1] = { copies, count, add, get, i }
                end
                if copies() ~= i * 6 or count() ~= i + 1 or n ~= i + 1 or get() ~= i + 1 then
                    bad += 1
                end
                if i % 50 == 0 then collectgarbage() end
            end
            for _, k in kept do
                local i = k[5]
                k[3](10)
                if k[1]() ~= i * 6 or k[2]() ~= i + 2 or k[4]() ~= i + 11 then bad += 1 end
            end
            return bad, #kept";
        assert_eq!(eval_str(e, src), "0 5");
    });
}

/// Same, with variables that are still on a coroutine's stack when the
/// closures around them come and go.
#[test]
fn reused_closures_with_variables_on_a_paused_stack() {
    each(|e| {
        let src = "
            local bad = 0
            for i = 1, 40 do
                local get, set
                local co = coroutine.create(function()
                    local x, y = i, 0
                    get = function() return x + y end
                    set = function(v) y = v end
                    coroutine.yield()
                    y += 1
                    coroutine.yield()
                end)
                coroutine.resume(co)
                for j = 1, 20 do
                    local z = j
                    local f = function() z += 1 return z end
                    if f() ~= j + 1 then bad += 1 end
                end
                collectgarbage()
                set(100)
                if get() ~= i + 100 then bad += 1 end
                coroutine.resume(co)
                if get() ~= i + 101 then bad += 1 end
                coroutine.resume(co)
                co = nil
                collectgarbage()
                if get() ~= i + 101 then bad += 1 end
            end
            return bad";
        assert_eq!(eval_str(e, src), "0");
    });
}

// ─ Class Lookups ─────────────────────────────────────────────────────────────

/// One call site and one field read, while what they find keeps moving.
#[test]
fn class_lookups_notice_when_things_move() {
    each(|e| {
        let src = "
            local Base = { name = 'base' }
            Base.__index = Base
            function Base.who() return 'base' end
            local Class = setmetatable({}, Base)
            Class.__index = Class
            local o = setmetatable({ a = 1 }, Class)
            local out = {}
            local function look() out[#out + 1] = o:who() .. '/' .. tostring(o.name) end
            local function twice() look() look() end

            twice()                                         -- inherited
            function Class.who() return 'class' end
            Class.name = 'class'
            twice()                                         -- overridden
            o.who = function() return 'own' end
            o.name = 'own'
            twice()                                         -- on the object
            o.who, o.name = nil, nil
            twice()                                         -- gone again
            Class.who, Class.name = nil, nil
            twice()                                         -- back to the parent
            for i = 1, 20 do Base['m' .. i] = i end
            twice()                                         -- the parent grew
            Class.__index = { who = function() return 'other' end }
            twice()                                         -- another class
            Class.__index = function(_, k) return if k == 'who' then function() return 'fn' end else k end
            twice()                                         -- a function
            Class.__index = setmetatable({}, { __index = function(_, k)
                return if k == 'who' then function() return 'deep' end else k
            end })
            twice()                                         -- a function further up
            Class.__index = Base
            setmetatable(Class, nil)
            twice()
            setmetatable(o, { x = 1, y = 2, __index = Base })
            twice()                                         -- `__index` somewhere else
            return table.concat(out, ' ')";
        let twice = |s: &str| format!("{s} {s}");
        let want = [
            "base/base",
            "class/class",
            "own/own",
            "class/class",
            "base/base",
            "base/base",
            "other/nil",
            "fn/name",
            "deep/name",
            "base/base",
            "base/base",
        ];
        assert_eq!(eval_str(e, src), want.map(twice).join(" "));
    });
}

#[test]
fn class_lookups_that_find_nothing() {
    each(|e| {
        let src = "
            local a, b = {}, {}
            a.__index, b.__index = b, a
            setmetatable(a, a) setmetatable(b, b)
            local loop = select(2, pcall(function() return setmetatable({}, a).nope end))
            local none = setmetatable({}, { __add = 1 }).nope
            local C = setmetatable({}, { __index = {} })
            C.__index = C
            local missing = select(2, pcall(function() return setmetatable({}, C):nope() end))
            return loop, none, missing";
        let out = eval_str(e, src);
        assert!(
            out.contains("'__index' chain too long; possible loop"),
            "{out}"
        );
        assert!(out.contains(" nil "), "{out}");
        assert!(out.contains("attempt to call a nil value"), "{out}");
    });
}

#[test]
fn objects_filled_in_by_a_constructor() {
    each(|e| {
        // the same instruction writes a field that's nil, one that isn't, and
        // one that has to go to `__newindex`
        let src = "
            local log = {}
            local hook = { __newindex = function(_, k, v) table.insert(log, `{k}={v}`) end }
            local function put(o, v) o.x = v return rawget(o, 'x') end
            local out = {}
            local function make(x) return { x = x, y = 2 } end
            for _ = 1, 3 do
                table.insert(out, tostring(put(make(nil), 1)))
                table.insert(out, tostring(put(make(5), 6)))
                table.insert(out, tostring(put(setmetatable(make(nil), hook), 7)))
                table.insert(out, tostring(put(setmetatable(make(5), hook), 8)))
                table.insert(out, tostring(pcall(put, table.freeze(make(nil)), 9)))
            end
            -- keys in a constructor that's gone over many times, then cleared
            local o = make(nil)
            for i = 1, 100 do
                o.x = i
                o.x = nil
                o['k' .. i] = i
                o['k' .. i] = nil
            end
            local n = 0
            for _ in o do n += 1 end
            return table.concat(out, ' '), table.concat(log, ' '), n, o.y";
        let round = "1 6 nil 8 false";
        let want = format!("{round} {round} {round} x=7 x=7 x=7 1 2");
        assert_eq!(eval_str(e, src), want);
    });
}

#[test]
fn objects_from_reused_memory_start_clean() {
    each(|e| {
        // enough of them that the collector runs a few times
        let src = "
            local C = { __index = function() return 'missing' end }
            local bad = 0
            for i = 1, 20000 do
                local o = { a = i, b = nil }
                local p = { a = nil, b = i, c = o }
                if o.b ~= nil or getmetatable(o) or table.isfrozen(o) then bad += 1 end
                if p.a ~= nil or p.c.a ~= i or #p ~= 0 then bad += 1 end
                setmetatable(o, C)
                if o.b ~= 'missing' then bad += 1 end
                table.freeze(p)
            end
            return bad";
        assert_eq!(eval_str(e, src), "0");
    });
}

#[test]
fn only_real_array_slots_take_the_array_path() {
    each(|e| {
        // near misses for slots 1 to 3, they're all keys of their own
        let src = "
            local t, out = { 'a', 'b', 'c' }, {}
            local keys = { 0, -0, -1, 1.5, 3.0000001, 4294967296, 4294967297, 4294967298, 2^53, 1e300, math.huge, -math.huge }
            for _, k in keys do if t[k] ~= nil then table.insert(out, `read {k}`) end end
            if t[0/0] ~= nil then table.insert(out, 'read nan') end
            for _, k in keys do t[k] = k end
            for _, k in keys do if t[k] ~= k then table.insert(out, `lost {k}`) end end
            if pcall(function() t[0/0] = 1 end) then table.insert(out, 'wrote nan') end
            return t[1], t[2], t[3], #t, #out";
        assert_eq!(eval_str(e, src), "a b c 3 0");
        // holes and the ends ask the metatable, slots that hold something don't
        let src = "
            local log = {}
            local t = setmetatable({ 1, nil, 3 }, {
                __index = function(_, k) return 'i' .. k end,
                __newindex = function(_, k, v) table.insert(log, `{k}={v}`) end,
            })
            local r = `{t[1]} {t[2]} {t[3]} {t[4]} {t[0]}`
            t[1] = 10 t[2] = 20 t[4] = 40 t[0] = 0
            return r, t[1], table.concat(log, ' ')";
        assert_eq!(eval_str(e, src), "1 i2 3 i4 i0 10 2=20 4=40 0=0");
        // nil takes one out, and frozen tables don't change
        let src = "
            local t = { 1, 2, 3 }
            t[3] = nil
            local n = #t
            t[3] = 'back' t[4] = 'new'
            table.freeze(t)
            local ok = pcall(function() t[1] = 5 end)
            local ok2 = pcall(function() t[5] = 5 end)
            return n, #t, t[1], t[3], t[4], ok, ok2";
        assert_eq!(eval_str(e, src), "2 4 1 back new false false");
    });
}

#[test]
fn every_way_through_a_table_agrees() {
    each(|e| {
        // arrays, holes, hashes small and big, both parts, and keys that look
        // like slots
        let src = "
            local big, half = {}, { 1, 2, 3 }
            for i = 1, 40 do big['k' .. i] = i end
            for i = 1, 40, 3 do big['k' .. i] = nil end
            half.x = 'x' half[0] = 'zero' half[1.5] = 'float' half[true] = 'bool'
            local bad = 0
            for _, t in { {}, { 1, 2, 3 }, { 1, nil, 3 }, { nil, nil, 3 }, { a = 1, b = 2, c = 3 }, big, half } do
                local want, k, v = {}, next(t)
                while k ~= nil do
                    table.insert(want, `{k}={v}`)
                    k, v = next(t, k)
                end
                local want = table.concat(want, ' ')
                local a, b, c, d = {}, {}, {}, {}
                for k, v in t do table.insert(a, `{k}={v}`) end
                for k, v in pairs(t) do table.insert(b, `{k}={v}`) end
                for k, v in next, t do table.insert(c, `{k}={v}`) end
                for k in t do table.insert(d, `{k}={t[k]}`) end
                for _, got in { a, b, c, d } do
                    if table.concat(got, ' ') ~= want then bad += 1 end
                end
            end
            local n = 0
            for i, v in ipairs({ 1, 2, nil, 4 }) do n += i * v end
            local three = {}
            for k, v, extra in pairs({ 7 }) do table.insert(three, `{k} {v} {extra}`) end
            return bad, n, three[1]";
        assert_eq!(eval_str(e, src), "0 5 1 7 nil");
    });
}

#[test]
fn loops_put_up_with_the_table_changing() {
    each(|e| {
        let src = "
            -- clearing as it goes
            local t, n = {}, 0
            for i = 1, 30 do t['k' .. i] = i end
            for k in t do t[k] = nil n += 1 end
            -- the same loop at different spots in different tables
            local function walk(node)
                local sum = 0
                for k, v in node do
                    sum += if type(v) == 'table' then walk(v) else v
                end
                return sum
            end
            local tree = walk({ a = 1, b = { a = 2, x = { q = 3 }, c = 4 }, c = { 5, { z = 6 } }, d = 7 })
            -- `__iter` still wins, and `pairs` doesn't ask it
            local o = setmetatable({ 1, 2 }, { __iter = function() return next, { 'it' } end })
            local got = {}
            for _, v in o do table.insert(got, v) end
            for _, v in pairs(o) do table.insert(got, v) end
            return n, next(t), tree, table.concat(got, ' ')";
        assert_eq!(eval_str(e, src), "30 nil 28 it 1 2");
        let err = e
            .eval("local t = { a = 1 } for k in next, t, 'nope' do end")
            .unwrap_err();
        assert!(err.to_string().contains("invalid key to 'next'"), "{err}");
        // `ipairs`' own iterator only counts
        for from in ["nil", "'a'"] {
            let src = format!("for k in ipairs({{}}), {{ a = 1, b = 2 }}, {from} do end");
            let err = e.eval(&src).unwrap_err();
            assert!(err.to_string().contains("ipairs"), "{err}");
        }
    });
}

#[test]
fn arrays_from_reused_memory_start_clean() {
    each(|e| {
        // every way to make one, growing through a few sizes, with enough of
        // them that the collector hands storage back
        let src = "
            local bad = 0
            local function check(t, n)
                if #t ~= n or t[n + 1] ~= nil or next(t, if n > 0 then n else nil) ~= nil then bad += 1 end
                for i = 1, n do if t[i] ~= i then bad += 1 end end
            end
            for round = 1, 400 do
                local n = round % 40
                local a, b, c = {}, {}, table.create(n)
                for i = 1, n do a[i] = i table.insert(b, i) c[i] = i end
                check(a, n) check(b, n) check(c, n)
                check({ 1, 2, 3 }, 3) check({ table.unpack(a) }, n) check(table.create(n), 0)
                local full = table.create(n, 7)
                if #full ~= n or full[n + 1] ~= nil or (n > 0 and full[n] ~= 7) then bad += 1 end
            end
            -- holes and nils in a constructor
            local h = { nil, 2, nil, 4, nil }
            local n = 0
            for _ in h do n += 1 end
            local frozen = table.freeze({ 1, 2, 3, 4 })
            local ok = pcall(function() frozen[5] = 5 end)
            return bad, n, h[2], h[4], h[5], ok, #frozen";
        assert_eq!(eval_str(e, src), "0 2 2 4 nil false 4");
    });
}
