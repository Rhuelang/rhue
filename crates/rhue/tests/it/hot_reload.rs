//! Milestone 26: hot reload. Modules swapped over to new source while scripts
//! keep running: functions run the new code through every handle to them,
//! tables and captured locals keep their state, and a broken edit changes
//! nothing. Everything also runs with the collector going at every safe point.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use rhue::{Context, Engine, ErrorKind, Function, TaskState, Value};

fn both(test: impl Fn(&mut Engine)) {
    for stress in [false, true] {
        let mut e = Engine::new();
        e.set_gc_stress(stress);
        test(&mut e);
    }
}

fn text(values: &[Value]) -> String {
    values
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join(" ")
}

fn run(e: &mut Engine, src: &str) -> String {
    match e.eval(src) {
        Ok(v) => text(&v),
        Err(err) => panic!("{}", err.render(false)),
    }
}

const COUNTER_V1: &str = "
    local M = { hits = 0, label = 'v1' }
    local count = 0
    local function bump() count += 1 return count end
    function M.hit() M.hits += 1 return 'one ' .. bump() end
    function M.old_only() return 'still here' end
    return M";

const COUNTER_V2: &str = "
    local M = { hits = 0, label = 'v2', extra = 'new key' }
    local count = 0
    local function bump() count += 10 return count end
    function M.hit() M.hits += 1 return 'two ' .. bump() end
    function M.fresh() return 'brand new' end
    return M";

#[test]
fn functions_swap_and_state_carries_over() {
    both(|e| {
        e.add_module("counter", COUNTER_V1);
        assert_eq!(
            run(e, "c = require('counter') return c.hit(), c.hit()"),
            "one 1 one 2"
        );
        let r = e.reload_module("counter", COUNTER_V2).unwrap();
        assert!(r.was_loaded);
        assert!(r.functions >= 2, "{r:?}");
        // same table, new code, old counts
        assert_eq!(
            run(
                e,
                "return c == require('counter'), c.hit(), c.hits, c.label, c.extra, c.fresh(), c.old_only"
            ),
            "true two 12 3 v1 new key brand new nil"
        );
    });
}

#[test]
fn inlined_helpers_swap_too() {
    // `M.get` has `helper` inlined, but the handle the host kept still has to
    // pick up the new one
    both(|e| {
        let src = |n: u32| {
            format!(
                "local M = {{}} local function helper(x) return x + {n} end
                 function M.get() return helper(0) end
                 held = held or helper return M"
            )
        };
        e.add_module("m", &src(1));
        assert_eq!(run(e, "m = require('m') return m.get(), held(0)"), "1 1");
        e.reload_module("m", &src(2)).unwrap();
        assert_eq!(run(e, "return m.get(), held(0)"), "2 2");
    });
}

#[test]
fn every_handle_runs_the_new_code() {
    both(|e| {
        e.add_module("greet", "return { hi = function(n) return 'hi ' .. n end }");
        run(
            e,
            "local g = require('greet')
             saved = g.hi
             handlers = { g.hi }",
        );
        let held: Function = e.get("saved").unwrap();
        e.reload_module(
            "greet",
            "return { hi = function(n) return 'hey ' .. n end }",
        )
        .unwrap();
        let from_rust: String = e.call(&held, "rust").unwrap();
        assert_eq!(from_rust, "hey rust");
        assert_eq!(
            run(e, "return saved('global'), handlers[1]('table')"),
            "hey global hey table"
        );
    });
}

#[test]
fn a_module_that_returns_a_function() {
    both(|e| {
        e.add_module("f", "local n = 0 return function() n += 1 return n end");
        run(e, "f = require('f') f() f()");
        e.reload_module("f", "local n = 0 return function() n += 100 return n end")
            .unwrap();
        assert_eq!(run(e, "return f(), f == require('f')"), "102 true");
    });
}

#[test]
fn classes_keep_their_instances() {
    both(|e| {
        e.add_module(
            "acct",
            "local Account = {}
             Account.__index = Account
             function Account.new(b) return setmetatable({ balance = b }, Account) end
             function Account:describe() return 'balance ' .. self.balance end
             return Account",
        );
        run(e, "local A = require('acct') a = A.new(5)");
        e.reload_module(
            "acct",
            "local Account = {}
             Account.__index = Account
             function Account.new(b) return setmetatable({ balance = b }, Account) end
             function Account:describe() return 'has $' .. self.balance end
             function Account:double() self.balance *= 2 return self end
             return Account",
        )
        .unwrap();
        assert_eq!(
            run(
                e,
                "local A = require('acct')
                 return a:describe(), a:double():describe(), getmetatable(a) == A, A.new(1):describe()"
            ),
            "has $5 has $10 true has $1"
        );
    });
}

#[test]
fn nested_tables_merge_too() {
    both(|e| {
        e.add_module(
            "cfg",
            "return { stats = { kills = 0 }, util = { name = function() return 'a' end } }",
        );
        run(
            e,
            "local c = require('cfg') c.stats.kills = 7 stats = c.stats",
        );
        e.reload_module(
            "cfg",
            "return { stats = { kills = 0, deaths = 0 }, util = { name = function() return 'b' end } }",
        )
        .unwrap();
        assert_eq!(
            run(
                e,
                "local c = require('cfg') return c.stats == stats, c.stats.kills, c.stats.deaths, c.util.name()"
            ),
            "true 7 0 b"
        );
    });
}

#[test]
fn broken_edits_change_nothing() {
    both(|e| {
        e.add_module("m", "return { v = function() return 1 end }");
        run(e, "m = require('m')");

        let err = e
            .reload_module("m", "return { v = function( }")
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Syntax);
        let err = e
            .reload_module("m", "--!strict\nlocal x: number = 'no' return {}")
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Type);
        let err = e
            .reload_module("m", "error('boom') return { v = function() return 2 end }")
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Runtime);
        assert!(err.to_string().contains("boom"), "{err}");

        assert_eq!(run(e, "return m.v(), m == require('m')"), "1 true");
    });
}

#[test]
fn before_the_first_require_it_just_waits() {
    both(|e| {
        e.add_module("later", "return 'old'");
        let r = e.reload_module("later", "return 'new'").unwrap();
        assert!(!r.was_loaded);
        assert_eq!(run(e, "return require('later')"), "new");
    });
}

#[test]
fn reload_asks_the_loader_again() {
    both(|e| {
        let files = Rc::new(RefCell::new(HashMap::from([(
            "lib.shapes".to_string(),
            "return { area = function(w, h) return w * h end }".to_string(),
        )])));
        let reader = files.clone();
        e.set_module_loader(move |name| reader.borrow().get(name).cloned());
        assert_eq!(
            run(e, "shapes = require('lib.shapes') return shapes.area(2, 3)"),
            "6"
        );
        assert_eq!(e.loaded_modules(), ["lib.shapes"]);

        files.borrow_mut().insert(
            "lib.shapes".to_string(),
            "return { area = function(w, h) return w * h / 2 end }".to_string(),
        );
        e.reload("lib.shapes").unwrap();
        assert_eq!(run(e, "return shapes.area(2, 3)"), "3");
        assert!(e.reload("nope").is_err());
    });
}

#[test]
fn checked_code_sees_the_new_type() {
    let mut e = Engine::new();
    e.add_module(
        "t",
        "--!strict\nreturn { n = function(): number return 1 end }",
    );
    run(&mut e, "--!strict\nlocal x: number = require('t').n()");
    e.reload_module(
        "t",
        "--!strict\nreturn { n = function(): string return 'one' end }",
    )
    .unwrap();
    let err = e
        .check("main.rhue", "--!strict\nlocal x: number = require('t').n()")
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Type);
    assert!(
        e.check("main.rhue", "--!strict\nlocal x: string = require('t').n()")
            .is_ok()
    );
}

#[test]
fn a_running_task_finishes_on_the_old_code() {
    both(|e| {
        e.open_tasks();
        e.add_module(
            "npc",
            "local M = {}
             function M.talk()
                 local first = 'old start'
                 task.wait(1)
                 return first .. ', old end'
             end
             return M",
        );
        let t = e
            .spawn(
                "main",
                "local npc = require('npc') return npc.talk(), npc.talk()",
            )
            .unwrap();
        e.reload_module(
            "npc",
            "local M = {}
             function M.talk()
                 task.wait(1)
                 return 'new'
             end
             return M",
        )
        .unwrap();
        for _ in 0..3 {
            let errors = e.step(1.0);
            assert!(errors.is_empty(), "{}", errors[0].render(false));
        }
        // the call that was mid-wait finishes the old way, the next one's new
        assert_eq!(
            t.state(),
            TaskState::Finished(vec![Value::from("old start, old end"), Value::from("new")])
        );
    });
}

#[test]
fn natives_can_reload_from_inside_a_script() {
    both(|e| {
        e.add_module("m", "return { v = function() return 'old' end }");
        e.register(
            "swap",
            |cx: &mut Context, src: String| -> Result<f64, String> {
                let r = cx.reload_module("m", &src).map_err(|e| e.to_string())?;
                Ok(r.functions as f64)
            },
        );
        assert_eq!(
            run(
                e,
                "local m = require('m')
                 local before = m.v()
                 local swapped = swap(\"return { v = function() return 'new' end }\")
                 return before, swapped, m.v()"
            ),
            "old 1 new"
        );
    });
}

#[test]
fn plain_values_get_replaced() {
    both(|e| {
        e.add_module("n", "return 1");
        run(e, "n = require('n')");
        e.reload_module("n", "return 2").unwrap();
        assert_eq!(run(e, "return n, require('n')"), "1 2");
    });
}

#[test]
fn a_module_cant_reload_itself_mid_load() {
    let mut e = Engine::new();
    e.register("swap", |cx: &mut Context| -> Result<(), String> {
        cx.reload_module("self", "return 2")
            .map(|_| ())
            .map_err(|e| e.to_string())
    });
    e.add_module("self", "swap() return 1");
    let err = e.eval("return require('self')").unwrap_err();
    assert!(err.to_string().contains("still loading"), "{err}");
}

#[test]
fn one_function_in_two_fields_can_split_up() {
    both(|e| {
        e.add_module(
            "m",
            "local function f() return 'old' end return { a = f, b = f }",
        );
        run(e, "m = require('m') held = m.a");
        let r = e
            .reload_module(
                "m",
                "return { a = function() return 'a' end, b = function() return 'b' end }",
            )
            .unwrap();
        assert_eq!(r.functions, 1);
        assert_eq!(run(e, "return m.a(), m.b()"), "a b");
        // whoever kept the old one gets one of the two
        assert_eq!(run(e, "return held() ~= 'old', m.a == m.b"), "true false");
        // and they're separate from here on
        e.reload_module(
            "m",
            "return { a = function() return 'a2' end, b = function() return 'b2' end }",
        )
        .unwrap();
        assert_eq!(run(e, "return m.a(), m.b()"), "a2 b2");
    });
}

#[test]
fn a_split_functions_new_half_keeps_the_state() {
    both(|e| {
        e.add_module(
            "m",
            "local count = 0
             local function f() count += 1 return count end
             return { a = f, b = f }",
        );
        run(e, "m = require('m') m.a() m.b()");
        e.reload_module(
            "m",
            "local count = 0
             return { a = function() count += 10 return count end, b = function() count += 100 return count end }",
        )
        .unwrap();
        assert_eq!(run(e, "return m.a(), m.b(), m.a()"), "12 112 122");
    });
}

#[test]
fn two_functions_can_become_one() {
    both(|e| {
        e.add_module(
            "m",
            "return { a = function() return 'a' end, b = function() return 'b' end }",
        );
        run(e, "m = require('m') a, b = m.a, m.b");
        let r = e
            .reload_module(
                "m",
                "local M = {}
                 function M.mk() return function() return 'new' end end
                 M.a = M.mk()
                 M.b = M.a
                 return M",
            )
            .unwrap();
        assert_eq!(r.functions, 2);
        assert_eq!(
            run(
                e,
                "return a(), b(), m.a(), m.b(), m.a == m.b, m.mk() == m.a"
            ),
            "new new new new true true"
        );
    });
}

// everything the old code uses besides its registers: a captured table, a
// string constant and a nested function's
const WAITS: &str = "
    local tag = { 'boxed' }
    local M = {}
    function M.talk(wait)
        wait(1)
        local function inner() return 'only the old code says this' end
        return tag[1], 'so does this', inner()
    end
    return M";

const WAITED: &str = "boxed so does this only the old code says this";

fn churn(e: &mut Engine) {
    run(
        e,
        "for i = 1, 300 do local t = { 'x' .. i } end collectgarbage()",
    );
}

#[test]
fn a_waiting_calls_old_code_survives_the_collector() {
    for incremental in [false, true] {
        both(|e| {
            e.set_incremental_gc(incremental);
            e.open_tasks();
            e.add_module("npc", WAITS);
            let t = e
                .spawn("main", "return require('npc').talk(task.wait)")
                .unwrap();
            e.reload_module("npc", "return { talk = function() return 'new' end }")
                .unwrap();
            churn(e);
            let errors = e.step(1.0);
            assert!(errors.is_empty(), "{}", errors[0].render(false));
            let TaskState::Finished(v) = t.state() else {
                panic!("{:?}", t.state())
            };
            assert_eq!(text(&v), WAITED);
        });
    }
}

// a reload in the middle of a cycle, after marking went over some of it
#[test]
fn a_reload_between_collection_steps_keeps_the_old_code() {
    for before in 0..40 {
        let mut e = Engine::new();
        e.set_auto_gc(false);
        e.set_incremental_gc(true);
        e.open_tasks();
        e.add_module("npc", WAITS);
        let t = e
            .spawn("main", "return require('npc').talk(task.wait)")
            .unwrap();
        for _ in 0..before {
            e.gc_step(1);
        }
        e.reload_module("npc", "return { talk = function() return 'new' end }")
            .unwrap();
        for _ in 0..2 {
            while !e.gc_step(1) {}
        }
        churn(&mut e);
        assert!(e.step(1.0).is_empty());
        let TaskState::Finished(v) = t.state() else {
            panic!("{:?}", t.state())
        };
        assert_eq!(text(&v), WAITED, "{before} steps in");
    }
}

// the same without a task: the call's still on the running stack
#[test]
fn a_running_calls_old_code_survives_the_collector() {
    both(|e| {
        e.add_module("npc", WAITS);
        e.register("swap", |cx: &mut Context, _: f64| -> Result<(), String> {
            cx.reload_module("npc", "return { talk = function() return 'new' end }")
                .map_err(|e| e.to_string())?;
            let churn: Function = cx.global("churn").map_err(|e| e.to_string())?;
            cx.call(&churn, ()).map_err(|e| e.to_string())
        });
        assert_eq!(
            run(
                e,
                "function churn() for i = 1, 300 do local t = { 'x' .. i } end collectgarbage() end
                 return require('npc').talk(swap)"
            ),
            WAITED
        );
    });
}

const SHARED: &str = "
    local t = { hits = 0, deep = { n = 1 }, f = function() return 'old' end }
    return { a = t, b = t }";

#[test]
fn one_table_in_two_fields_can_split_up() {
    both(|e| {
        e.add_module("m", SHARED);
        run(
            e,
            "m = require('m') held = m.a m.a.hits = 5 m.a.deep.n = 7 m.a.added = 'at runtime'",
        );
        let r = e
            .reload_module(
                "m",
                "return {
                     a = { hits = 0, deep = { n = 1 }, f = function() return 'a' end },
                     b = { hits = 0, deep = { n = 1 }, f = function() return 'b' end, new = 1 },
                 }",
            )
            .unwrap();
        assert!(r.was_loaded);
        assert_eq!(run(e, "return m.a.f(), m.b.f(), m.a == m.b"), "a b false");
        // both start from the state the one table had
        assert_eq!(
            run(
                e,
                "return m.a.hits, m.b.hits, m.a.deep.n, m.b.deep.n, m.a.added, m.b.added, m.b.new"
            ),
            "5 5 7 7 at runtime at runtime 1"
        );
        // whoever kept the old one has one of the two, and they don't share
        // anything the new code doesn't
        assert_eq!(
            run(
                e,
                "m.b.hits = 9 return m.a.hits, held == m.a or held == m.b"
            ),
            "5 true"
        );
    });
}

#[test]
fn tables_split_when_the_difference_is_further_in() {
    both(|e| {
        e.add_module(
            "m",
            "local t = { util = { f = function() return 'old' end } } return { a = t, b = t }",
        );
        run(e, "m = require('m')");
        e.reload_module(
            "m",
            "return {
                 a = { util = { f = function() return 'a' end } },
                 b = { util = { f = function() return 'b' end } },
             }",
        )
        .unwrap();
        assert_eq!(run(e, "return m.a.util.f(), m.b.util.f()"), "a b");
    });
}

#[test]
fn classes_split_up_too() {
    both(|e| {
        e.add_module(
            "m",
            "local C = {} C.__index = C function C:who() return 'old' end
             local t = setmetatable({ n = 1 }, C)
             return { a = t, b = t }",
        );
        run(e, "m = require('m') m.a.n = 4");
        e.reload_module(
            "m",
            "local A = {} A.__index = A function A:who() return 'A' .. self.n end
             local B = {} B.__index = B function B:who() return 'B' .. self.n end
             return { a = setmetatable({ n = 1 }, A), b = setmetatable({ n = 1 }, B) }",
        )
        .unwrap();
        assert_eq!(run(e, "return m.a:who(), m.b:who()"), "A4 B4");
    });
}

// the script put one object in two spots while it ran. That's state, the new
// code making two of them doesn't mean they should come apart
#[test]
fn aliases_made_at_runtime_stay_together() {
    both(|e| {
        let src = |v: &str| {
            format!(
                "local P = {{}} P.__index = P
                 function P:hp() return '{v}', self.n end
                 local function new(n) return setmetatable({{ n = n, own = function() return '{v}' end }}, P) end
                 local none = {{}}
                 return {{ current = new(0), empty = none, players = {{ bob = new(1) }} }}"
            )
        };
        e.add_module("m", &src("old"));
        run(
            e,
            "m = require('m') m.current = m.players.bob m.empty = m.players.bob m.current.n = 8",
        );
        for v in ["new", "newer"] {
            e.reload_module("m", &src(v)).unwrap();
            assert_eq!(
                run(
                    e,
                    "return m.current == m.players.bob, m.empty == m.current, m.current:hp()"
                ),
                format!("true true {v} 8")
            );
            assert_eq!(run(e, "return m.current.own()"), v);
        }
    });
}

#[test]
fn two_tables_can_become_one() {
    both(|e| {
        e.add_module(
            "m",
            "return {
                 a = { n = 0, f = function() return 'a' end },
                 b = { n = 0, f = function() return 'b' end },
             }",
        );
        run(e, "m = require('m') a, b = m.a, m.b a.n = 1 b.n = 2");
        e.reload_module(
            "m",
            "local t = { n = 0, f = function() return 'new' end } return { a = t, b = t }",
        )
        .unwrap();
        // a handle to either runs the new code and still has its own state
        assert_eq!(
            run(e, "return m.a == m.b, a.f(), b.f(), a.n, b.n"),
            "true new new 1 2"
        );
    });
}
