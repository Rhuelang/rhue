//! Builtins calling script functions over and over (`table.sort`,
//! `string.gsub`, `table.foreach`). They keep one frame around between calls,
//! so this is mostly about what a callback can do to it.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use rhue::{Context, DebugEvent, Deprecated, Engine, Function, HookMask, Table, Variadic};

fn each(test: impl Fn(&mut Engine)) {
    for stress in [false, true] {
        let mut e = Engine::new();
        e.set_gc_stress(stress);
        test(&mut e);
    }
}

fn run(e: &mut Engine, src: &str) -> String {
    match e.eval_named("t.rhue", src) {
        Ok(v) => v
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join(" "),
        Err(err) => panic!("{}", err.render(false)),
    }
}

// ─ Kinds of Callbacks ────────────────────────────────────────────────────────

#[test]
fn natives_work_as_callbacks() {
    each(|e| {
        let calls = Rc::new(Cell::new(0));
        let c = calls.clone();
        e.register("host_less", move |a: f64, b: f64| {
            c.set(c.get() + 1);
            a < b
        });
        assert_eq!(
            run(
                e,
                "local t = {3, 1, 2} table.sort(t, host_less) return table.concat(t)"
            ),
            "123"
        );
        assert!(calls.get() >= 2);
        assert_eq!(run(e, "return (('abc'):gsub('%w', string.upper))"), "ABC");
        // `pcall` calls its arguments, so these are `false, message`
        assert_eq!(
            run(e, "return (('ab'):gsub('%w', pcall))"),
            "ab",
            "a false keeps the match"
        );
        assert_eq!(
            run(
                e,
                "local f = coroutine.wrap(function(x) while true do x = coroutine.yield(x .. x) end end)
                 return (('abc'):gsub('%w', f))"
            ),
            "aabbcc"
        );
    });
}

#[test]
fn callable_tables_are_still_tables() {
    each(|e| {
        let (ok, err): (bool, String) = e
            .eval_as(
                "local f = setmetatable({}, { __call = function(_, a, b) return a < b end })
                 return pcall(table.sort, {2, 1}, f)",
            )
            .unwrap();
        assert!(!ok && err.contains("function expected"), "{err}");
        // gsub looks the match up in it
        assert_eq!(
            run(
                e,
                "local f = setmetatable({a = 'x'}, { __call = function() return 'called' end })
                 return (('ab'):gsub('%w', f))"
            ),
            "xb"
        );
        // from inside a callback they work like anywhere
        assert_eq!(
            run(
                e,
                "local less = setmetatable({}, { __call = function(_, a, b) return a < b end })
                 local t = {3, 1, 2}
                 table.sort(t, function(a, b) return less(a, b) end)
                 return table.concat(t)"
            ),
            "123"
        );
    });
}

#[test]
fn arguments_and_results_of_every_count() {
    each(|e| {
        for (f, want) in [
            ("function() end", "a-b"),
            ("function() return nil, 'x' end", "a-b"),
            ("function() return 'x', 'y', 'z', 'w', 'v' end", "x-x"),
            ("function(a, b, c) return tostring(c) end", "nil-nil"),
            ("function(...) return select('#', ...) .. ... end", "1a-1b"),
            ("function(a, ...) return select('#', ...) end", "0-0"),
        ] {
            assert_eq!(
                run(e, &format!("return (('a-b'):gsub('%w', {f}))")),
                want,
                "{f}"
            );
        }
        // leftovers of a bigger call don't show up in a smaller one
        assert_eq!(
            run(
                e,
                "local n, out = 0, {}
                 local s = ('abcd'):gsub('(%w)(%w)', function(a, b, c, ...)
                     n += 1
                     out[#out + 1] = tostring(c) .. select('#', ...)
                     c = 'left over'
                     return b .. a
                 end)
                 return s, table.concat(out, ' ')"
            ),
            "badc nil0 nil0"
        );
        assert_eq!(
            run(
                e,
                "local t = {5, 3, 4, 1, 2}
                 table.sort(t, function(...) local a, b = ... return a < b end)
                 return table.concat(t)"
            ),
            "12345"
        );
    });
}

#[test]
fn a_tail_call_leaves_the_frame_with_another_function() {
    each(|e| {
        assert_eq!(
            run(
                e,
                "local function less(a, b, ...) return a < b and select('#', ...) == 1 end
                 local function big(x, ...) local a, b, c, d, e, f = x, x, x, x, x, x return less(x, ...) end
                 local t = {5, 3, 4, 1, 2}
                 table.sort(t, function(a, b) return big(a, b, 'more') end)
                 return table.concat(t)"
            ),
            "12345"
        );
    });
}

#[test]
fn captured_arguments_stay_apart() {
    each(|e| {
        assert_eq!(
            run(
                e,
                "local kept = {}
                 local _ = ('abc'):gsub('%w', function(c)
                     local n = #kept
                     kept[n + 1] = function() n += 1 return c .. n end
                 end)
                 return kept[1](), kept[2](), kept[3](), kept[1]()"
            ),
            "a1 b2 c3 a2"
        );
    });
}

// ─ Nesting ───────────────────────────────────────────────────────────────────

#[test]
fn callbacks_inside_callbacks() {
    each(|e| {
        assert_eq!(
            run(
                e,
                "local t = {'cab', 'bca', 'aaa'}
                 local function sorted(s)
                     local cs = {}
                     s:gsub('%w', function(c) cs[#cs + 1] = c end)
                     table.sort(cs, function(a, b) return a > b end)
                     return table.concat(cs)
                 end
                 table.sort(t, function(a, b)
                     return sorted(a) .. a < sorted(b) .. b
                 end)
                 return table.concat(t, ' ')"
            ),
            "aaa bca cab"
        );
    });
}

#[test]
fn sorting_inside_its_own_comparator_hits_the_nesting_limit() {
    // on a thread with a small stack, it has to grow
    std::thread::Builder::new()
        .stack_size(512 * 1024)
        .spawn(|| {
            let mut e = Engine::new();
            let got = run(
                &mut e,
                "local deepest, depth = 0, 0
                 local function less(a, b)
                     depth += 1
                     deepest = math.max(deepest, depth)
                     table.sort({2, 1}, less)
                     return a < b
                 end
                 local ok, err = pcall(table.sort, {2, 1}, less)
                 return ok, deepest, (string.match(err, 'stack overflow.*'))",
            );
            assert_eq!(got, "false 200 stack overflow (natives nested too deeply)");
            // and it's fine after
            assert_eq!(
                run(
                    &mut e,
                    "local t = {2, 1} table.sort(t, function(a, b) return a < b end) return t[1]"
                ),
                "1"
            );
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn the_call_depth_limit_counts_the_callback() {
    each(|e| {
        e.set_max_call_depth(20);
        // recurses until sort can't fit its callback, then sorts one level up
        let src = "
            local function at(n)
                if n > 0 then return (at(n - 1)) end
                local t = {2, 1}
                table.sort(t, function(a, b) return a < b end)
                return t[1]
            end
            local fits = 0
            for n = 0, 30 do
                local ok, err = pcall(at, n)
                if ok then fits = n
                elseif not string.find(err, 'stack overflow', 1, true) then return err end
            end
            return fits";
        assert_eq!(run(e, src), "16");
        assert_eq!(run(e, src), "16");
    });
}

#[test]
fn recursion_in_a_callback_overflows_like_anywhere() {
    each(|e| {
        e.set_max_call_depth(100);
        assert_eq!(
            run(
                e,
                "local n = 0
                 local function deep() n += 1 return 1 + deep() end
                 local t = {3, 1, 2}
                 table.sort(t, function(a, b)
                     local ok, err = pcall(deep)
                     assert(not ok and string.find(err, 'stack overflow', 1, true))
                     return a < b
                 end)
                 return table.concat(t)"
            ),
            "123"
        );
    });
}

// ─ Errors ────────────────────────────────────────────────────────────────────

#[test]
fn an_error_after_a_few_calls_has_the_whole_traceback() {
    each(|e| {
        let err = e
            .eval_named(
                "t.rhue",
                "local n = 0
local function less(a, b)
    n += 1
    if n == 4 then error('fourth') end
    return a < b
end
local function sorts() table.sort({5, 4, 3, 2, 1}, less) end
sorts()",
            )
            .unwrap_err();
        assert_eq!(err.to_string(), "fourth");
        let trace = err.render(false);
        for part in ["less", "sorts", "t.rhue:4", "t.rhue:7", "t.rhue:8"] {
            assert!(trace.contains(part), "no {part} in {trace}");
        }
    });
}

#[test]
fn errors_caught_inside_and_outside() {
    each(|e| {
        // the value comes through as it is, and the next builtin starts clean
        assert_eq!(
            run(
                e,
                "local thrown, n = {}, 0
                 local ok, got = pcall(string.gsub, 'abc', '%w', function(c)
                     n += 1
                     if c == 'b' then error(thrown) end
                 end)
                 return ok, got == thrown, n, (('abc'):gsub('%w', function(c) return c .. c end))"
            ),
            "false true 2 aabbcc"
        );
        // caught before it gets to the builtin, and that call carries on
        assert_eq!(
            run(
                e,
                "return (('abc'):gsub('%w', function(c)
                     local ok, err = pcall(function() if c == 'b' then error('no', 0) end return c end)
                     return if ok then '.' else err
                 end))"
            ),
            ".no."
        );
        // the callback itself is a protected frame's function
        assert_eq!(
            run(
                e,
                "local t = {3, 1, 2}
                 table.sort(t, function(a, b)
                     return select(2, xpcall(function() error('x') end, function() return a < b end))
                 end)
                 return table.concat(t)"
            ),
            "123"
        );
    });
}

#[test]
fn an_error_closes_what_the_callback_captured() {
    each(|e| {
        assert_eq!(
            run(
                e,
                "local kept
                 pcall(string.gsub, 'ab', '%w', function(c)
                     local mine = c .. '!'
                     if c == 'b' then
                         kept = function() mine ..= '?' return mine end
                         error('stop')
                     end
                 end)
                 local _ = ('xyz'):gsub('%w', function(c) local mine = c end)
                 return kept(), kept()"
            ),
            "b!? b!??"
        );
    });
}

#[test]
fn a_bad_replacement_after_good_ones() {
    each(|e| {
        let (ok, err, again): (bool, String, String) = e
            .eval_as(
                "local ok, err = pcall(string.gsub, 'abc', '%w', function(c)
                     return if c == 'c' then {} else c
                 end)
                 return ok, err, (('ab'):gsub('%w', function(c) return c .. c end))",
            )
            .unwrap();
        assert!(!ok && err.contains("invalid replacement value"), "{err}");
        assert_eq!(again, "aabb");
    });
}

// ─ Yielding ──────────────────────────────────────────────────────────────────

#[test]
fn a_refused_yield_leaves_the_coroutine_usable() {
    each(|e| {
        assert_eq!(
            run(
                e,
                "local co = coroutine.wrap(function()
                     local n = 0
                     local ok = pcall(table.sort, {3, 2, 1}, function(a, b)
                         n += 1
                         if n == 2 then coroutine.yield() end
                         return a < b
                     end)
                     local x = coroutine.yield(ok, n)
                     -- a coroutine of its own can yield in there
                     return (('abc'):gsub('%w', function(c)
                         local g = coroutine.wrap(function() coroutine.yield(c) coroutine.yield(x) end)
                         return g() .. g()
                     end))
                 end)
                 local ok, n = co()
                 return ok, n, co('-')"
            ),
            "false 2 a-b-c-"
        );
    });
}

// ─ From the Host ─────────────────────────────────────────────────────────────

/// `table.sort` called from Rust, so there's no script waiting under it.
#[test]
fn a_builtin_the_host_calls() {
    each(|e| {
        let f: Vec<Function> = e
            .eval_as::<Variadic<Function>>(
                "return table.sort, function(a, b) return #a.name < #b.name end,
                     function(a, b) error('no') end, function() while true do end end,
                     function() return {{name = 'xxx' .. 1}, {name = 'x' .. 1}, {name = 'xx' .. 1}} end,
                     function(t) return t[1].name .. t[2].name .. t[3].name end",
            )
            .unwrap()
            .0;
        e.set_instruction_limit(Some(100_000));
        let [sort, less, bad, forever, make, show] = &f[..] else {
            panic!("{} functions", f.len());
        };
        for _ in 0..3 {
            let t: Table = e.call(make, ()).unwrap();
            let err = e.call::<()>(sort, (t.clone(), bad.clone())).unwrap_err();
            assert!(err.to_string().contains("no"), "{err}");
            let err = e
                .call::<()>(sort, (t.clone(), forever.clone()))
                .unwrap_err();
            assert!(err.to_string().contains("instruction limit"), "{err}");
            e.call::<()>(sort, (t.clone(), less.clone())).unwrap();
            assert_eq!(e.call::<String>(show, t).unwrap(), "x1xx1xxx1");
        }
    });
}

// ─ Limits ────────────────────────────────────────────────────────────────────

#[test]
fn callbacks_run_on_the_scripts_budget() {
    for src in [
        "table.sort({2, 1}, function() while true do end end)",
        "string.gsub('a', 'a', function() while true do end end)",
        // each call is short, all of them together aren't
        "local t = table.create(20000, 0) table.sort(t, function(a, b) for i = 1, 20 do end return a < b end)",
        "string.gsub(string.rep('a', 20000), 'a', function() for i = 1, 20 do end end)",
    ] {
        let mut e = Engine::new();
        e.set_instruction_limit(Some(200_000));
        let err = e
            .eval(&format!("return pcall(function() {src} end)"))
            .unwrap_err();
        assert!(
            err.to_string().contains("instruction limit"),
            "{src}: {err}"
        );
        // a new run gets a new budget
        assert_eq!(
            run(
                &mut e,
                "return (('ab'):gsub('%w', function(c) return c .. c end))"
            ),
            "aabb"
        );
    }
}

#[test]
fn an_interrupt_stops_a_sort() {
    let mut e = Engine::new();
    let handle = e.interrupt_handle();
    e.register("stop", move || handle.interrupt());
    let err = e
        .eval(
            "local n = 0
             return pcall(table.sort, {3, 2, 1}, function(a, b)
                 n += 1
                 if n == 2 then stop() while true do end end
                 return a < b
             end)",
        )
        .unwrap_err();
    assert!(err.to_string().contains("interrupted"), "{err}");
}

#[test]
fn running_out_of_memory_in_a_callback() {
    let mut e = Engine::new();
    e.set_memory_limit(Some(2 << 20));
    let (ok, err): (bool, String) = e
        .eval_as(
            "local keep = {}
             return pcall(table.sort, {3, 2, 1}, function(a, b)
                 for i = 1, 1e6 do keep[#keep + 1] = {i} end
                 return a < b
             end)",
        )
        .unwrap_or_else(|e| (false, e.to_string()));
    assert!(!ok && err.contains("not enough memory"), "{err}");
    assert_eq!(
        run(
            &mut e,
            "local t = {2, 1} table.sort(t, function(a, b) return a < b end) return t[1]"
        ),
        "1"
    );
}

// ─ Changing Things Mid-Sort ──────────────────────────────────────────────────

#[test]
fn inconsistent_comparators_lose_nothing() {
    each(|e| {
        for f in [
            "function() return true end",
            "function() return false end",
            "function() flip = not flip return flip end",
            "function(a, b) return a <= b end",
            "function(a, b) return (a * 7 + b * 13) % 3 == 0 end",
        ] {
            assert_eq!(
                run(
                    e,
                    &format!(
                        "local t, seen, n = {{}}, {{}}, 0
                         for i = 1, 60 do t[i] = i end
                         table.sort(t, {f})
                         for _, v in t do if not seen[v] then seen[v] = true n += 1 end end
                         return #t, n"
                    )
                ),
                "60 60",
                "{f}"
            );
        }
    });
}

#[test]
fn comparators_that_grow_or_freeze_the_table() {
    each(|e| {
        // what they add past the end stays, the rest gets the sorted items
        assert_eq!(
            run(
                e,
                "local t, n = {3, 1, 2}, 0
                 table.sort(t, function(a, b)
                     n += 1
                     if n == 1 then t[4] = 'new' t[1] = 'gone' end
                     return a < b
                 end)
                 return table.concat(t, ' ')"
            ),
            "1 2 3 new"
        );
        assert_eq!(
            run(
                e,
                "local t = {3, 1, 2}
                 table.sort(t, function(a, b)
                     if not table.isfrozen(t) then table.freeze(t) end
                     return a < b
                 end)
                 return table.concat(t, ' ')"
            ),
            "3 1 2"
        );
    });
}

#[test]
fn garbage_and_stack_growth_during_callbacks() {
    each(|e| {
        e.set_incremental_gc(true);
        assert_eq!(
            run(
                e,
                "local function deep(n) if n == 0 then return 0 end return 1 + deep(n - 1) end
                 local n = 0
                 local out = ('abcdef'):gsub('%w', function(c)
                     n += 1
                     local s = c .. 'x'
                     -- moves the stack, and drops the spare frames
                     if n == 3 then deep(3000) end
                     for i = 1, 20 do local _ = {s, i} end
                     return s
                 end)
                 return out"
            ),
            "axbxcxdxexfx"
        );
    });
}

#[test]
fn a_reload_mid_sort_switches_the_next_call() {
    each(|e| {
        e.add_module(
            "order",
            "local M = { calls = 0 }
             function M.less(a, b) M.calls += 1 reload() return a < b, 'old' end
             function M.twice(c) reload() return c .. 'old ' end
             return M",
        );
        let done = Rc::new(Cell::new(false));
        let d = done.clone();
        e.register("reload", move |cx: &mut Context| {
            if !d.replace(true) {
                cx.reload_module(
                    "order",
                    "local M = { calls = 0 }
                     local up = 'new '
                     function M.less(a, b) M.calls += 100 local x, y, z = a, b, up return x > y end
                     function M.twice(...) return ... .. up end
                     return M",
                )
                .unwrap();
            }
        });
        // one call on the old code, the rest on the new
        assert_eq!(
            run(
                e,
                "local M = require('order')
                 local t = {1, 2, 3}
                 table.sort(t, M.less)
                 return table.concat(t), M.calls"
            ),
            "312 201"
        );
        done.set(false);
        e.add_module(
            "order2",
            "local M = {} function M.twice(c) reload2() return c .. 'old ' end return M",
        );
        let d = done.clone();
        e.register("reload2", move |cx: &mut Context| {
            if !d.replace(true) {
                cx.reload_module(
                    "order2",
                    "local M = {} local up = 'new ' function M.twice(...) return ... .. up end return M",
                )
                .unwrap();
            }
        });
        assert_eq!(
            run(e, "return (('abc'):gsub('%w', require('order2').twice))"),
            "aold bnew cnew "
        );
    });
}

// ─ Debug Hooks ───────────────────────────────────────────────────────────────

#[test]
fn hooks_hear_about_every_callback() {
    let mut e = Engine::new();
    let log = Rc::new(RefCell::new(Vec::new()));
    let l = log.clone();
    let mask = HookMask::new().line(true).call(true).ret(true);
    e.set_debug_hook(mask, move |dbg, ev| {
        if dbg.depth() == 2 {
            l.borrow_mut().push(match ev {
                DebugEvent::Line(n) => format!("line {n}"),
                DebugEvent::Call => "call".into(),
                _ => "return".into(),
            });
        }
        Ok(())
    });
    e.eval_named(
        "t.rhue",
        "local s = ('abc'):gsub('%w', function(c)\n  return c .. c\nend)\nreturn s",
    )
    .unwrap();
    assert_eq!(log.borrow().join(" "), ["call line 2 return"; 3].join(" "));
}

#[test]
fn a_hook_stopping_the_script_in_a_callback() {
    let mut e = Engine::new();
    let n = Rc::new(Cell::new(0));
    let c = n.clone();
    e.set_debug_hook(HookMask::new().call(true), move |dbg, _| {
        c.set(c.get() + 1);
        if dbg.depth() == 2 && c.get() > 3 {
            return Err("that's enough".into());
        }
        Ok(())
    });
    let err = e
        .eval("return pcall(table.sort, {5, 4, 3, 2, 1}, function(a, b) return a < b end)")
        .unwrap_err();
    assert!(err.to_string().contains("that's enough"), "{err}");
    e.clear_debug_hook();
    assert_eq!(
        run(
            &mut e,
            "local t = {2, 1} table.sort(t, function(a, b) return a < b end) return t[1]"
        ),
        "1"
    );
}

// ─ The Old Loops ─────────────────────────────────────────────────────────────

#[test]
fn foreach_stops_at_the_first_result() {
    each(|e| {
        e.allow_deprecated(Deprecated::TableForeach);
        e.allow_deprecated(Deprecated::TableForeachi);
        assert_eq!(
            run(
                e,
                "local seen = {}
                 local r = table.foreachi({'a', 'b', 'c'}, function(i, v)
                     seen[#seen + 1] = i .. v
                     if i == 2 then return false, 'more' end
                 end)
                 local k = table.foreach({x = 1}, function(k, v) return k .. v end)
                 return table.concat(seen), r, k"
            ),
            "1a2b false x1"
        );
        assert_eq!(
            e.eval("return table.foreach({1}, function() end)").unwrap(),
            []
        );
    });
}
