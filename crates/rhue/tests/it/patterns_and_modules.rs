//! Milestone 10: Lua patterns (`find`, `match`, `gmatch`, `gsub`), the `utf8`
//! library and the sandbox-safe part of `os`, and `require` with host-provided
//! modules (typed, when the requiring chunk is checked). Runtime tests also run
//! with the collector going at every safe point.

use std::cell::RefCell;
use std::rc::Rc;

use rhue::{Engine, ErrorKind};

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

fn run(e: &mut Engine, src: &str) -> String {
    e.eval(src)
        .unwrap_or_else(|err| panic!("{}\n{src}", err.render(false)))
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join(" ")
}

fn fails(e: &mut Engine, src: &str) -> String {
    e.eval(src).expect_err(src).to_string()
}

fn type_errors(e: &mut Engine, src: &str) -> Vec<String> {
    match e.check("t", src) {
        Ok(()) => Vec::new(),
        Err(err) => {
            assert_eq!(err.kind, ErrorKind::Type, "{err}");
            err.diagnostics.into_iter().map(|d| d.message).collect()
        }
    }
}

// ─ Patterns ──────────────────────────────────────────────────────────────────

#[test]
fn find_and_match() {
    each(|e| {
        let src = r##"
            local out = {}
            local function add(...) out[#out + 1] = table.concat(table.pack(...), ",", 1, select("#", ...)) end
            local function s(...) local t = table.pack(...) for i = 1, t.n do t[i] = tostring(t[i]) end return table.unpack(t, 1, t.n) end
            add(s(("hello world"):find("o w")))
            add(s(("hello world"):find("(o)%s(w)")))
            add(s(("hello"):find("l+")))
            add(s(("hello"):find("xyz")))
            add(s(("a.b"):find(".", 1, true)))
            add(s(("abc"):find("b", -1)))
            add(s(("abc"):find("", 10)))
            add(s(("key = value"):match("(%w+)%s*=%s*(%w+)")))
            add(s(("2026-11-17"):match("(%d+)-(%d+)-(%d+)")))
            add(s(("  trim me  "):match("^%s*(.-)%s*$")))
            add(s(("hello"):match("()ll()")))
            add(s(("f(a(b)c)d"):match("%b()")))
            add(s(("THE (quick) fox"):match("%f[%a]%a+%f[%A]", 5)))
            add(s(("abcabc"):match("(abc)%1")))
            add(s(("x=1"):match("^(%a)=(%d)$")))
            return table.concat(out, " | ")"##;
        assert_eq!(
            run(e, src),
            "5,7 | 5,7,o,w | 3,4 | nil | 2,2 | nil | nil | key,value | 2026,11,17 | trim me \
             | 3,5 | (a(b)c) | quick | abc | x,1"
        );
    });
}

#[test]
fn gmatch_iterates() {
    each(|e| {
        let src = r##"
            local pairs_, words, empties = {}, {}, 0
            for k, v in ("a=1, b=2, c=3"):gmatch("(%w+)=(%w+)") do pairs_[#pairs_ + 1] = k .. v end
            for w in ("The quick  brown fox"):gmatch("%a+") do words[#words + 1] = w end
            for _ in ("abc"):gmatch("x*") do empties += 1 end
            local after = {}
            for w in ("one two three"):gmatch("%a+", 5) do after[#after + 1] = w end
            return table.concat(pairs_, ","), table.concat(words, ","), empties, table.concat(after, ",")"##;
        assert_eq!(run(e, src), "a1,b2,c3 The,quick,brown,fox 4 two,three");
    });
}

#[test]
fn gsub_with_every_kind_of_replacement() {
    each(|e| {
        let src = r##"
            local out = {}
            local function add(s, n) out[#out + 1] = s .. "#" .. n end
            add(("hello world"):gsub("o", "0"))
            add(("hello world"):gsub("(%w+)", "<%1>"))
            add(("hello world"):gsub("%w+", "%0 %0", 1))
            add(("$name is $age"):gsub("%$(%w+)", {name = "Aalto", age = 3}))
            add(("$name $missing"):gsub("%$(%w+)", {name = "x"}))
            add(("abc"):gsub("%w", function(c) return c:upper() .. "." end))
            add(("abc"):gsub("%w", function(c) if c == "b" then return false end return 1 end))
            add(("abc"):gsub("", "-"))
            add(("hello"):gsub("l*", "x"))
            add(("abc"):gsub("^a", "X"))
            add(("50%"):gsub("%%", "%%%%"))
            add(("hello"):gsub("()l", "%1"))
            return table.concat(out, " | ")"##;
        assert_eq!(
            run(e, src),
            "hell0 w0rld#2 | <hello> <world>#2 | hello hello world#1 | Aalto is 3#2 \
             | x $missing#2 | A.B.C.#3 | 1b1#3 | -a-b-c-#4 | xhxexox#4 | Xbc#1 | 50%%#1 | he34o#2"
        );
    });
}

#[test]
fn gsub_callbacks_can_do_anything() {
    each(|e| {
        // a callback that allocates, raises, and is a closure over state
        let src = r##"
            local seen = {}
            local s, n = ("a b c d e"):gsub("%a", function(c)
                seen[#seen + 1] = {c}
                return string.rep(c, #seen)
            end)
            local ok, err = pcall(string.gsub, "abc", "b", function() error("no b", 0) end)
            return s, n, ok, err"##;
        assert_eq!(run(e, src), "a bb ccc dddd eeeee 5 false no b");
    });
}

#[test]
fn pattern_errors() {
    let mut e = Engine::new();
    for (src, want) in [
        ("return ('x'):find('[a')", "malformed pattern (missing ']')"),
        (
            "return ('x'):match('%')",
            "malformed pattern (ends with '%')",
        ),
        ("return ('x'):match('(x')", "unfinished capture"),
        ("return ('x'):match('x)')", "invalid pattern capture"),
        ("return ('x'):gsub('x', '%2')", "invalid capture index %2"),
        (
            "return ('x'):gsub('x', '%z')",
            "invalid use of '%' in replacement string",
        ),
        (
            "return ('x'):gsub('x', true)",
            "invalid argument #3 to 'gsub' (string/function/table expected, got boolean)",
        ),
        (
            "return ('x'):gsub('x', function() return {} end)",
            "invalid replacement value (a table)",
        ),
        (
            "return (string.rep('a', 400)):match(string.rep('a?', 400) .. string.rep('a', 400))",
            "pattern too complex",
        ),
    ] {
        let err = fails(&mut e, src);
        assert!(err.contains(want), "{src}: {err}");
    }
}

#[test]
fn patterns_work_on_bytes() {
    let mut e = Engine::new();
    // `.` is one byte, so `é` (two bytes) takes two, and a lone half is just
    // that byte, as with `string.sub`. Whole characters survive
    assert_eq!(run(&mut e, "return ('héllo'):gsub('.', '-')"), "------ 6");
    assert_eq!(run(&mut e, "return ('héllo'):match('h(.+)o')"), "éll");
    assert_eq!(run(&mut e, "return ('héllo'):find('l')"), "4 4");
    assert_eq!(
        run(&mut e, "return #('é'):match('.'), ('é'):match('.'):byte()"),
        "1 195"
    );
    // and the halves put back together are the character again
    assert_eq!(
        run(
            &mut e,
            "local a, b = ('é'):match('(.)(.)')\nreturn a .. b == 'é'"
        ),
        "true"
    );
    // patterns can hold bytes that aren't UTF-8 too
    assert_eq!(
        run(&mut e, "return ('a\\xffb\\xfe'):gsub('[\\xfe-\\xff]', '.')"),
        "a.b. 2"
    );
}

// ─ utf8 and os ───────────────────────────────────────────────────────────────

#[test]
fn utf8_library() {
    each(|e| {
        let src = r##"
            local cps = {}
            for p, c in utf8.codes("aé😀") do cps[#cps + 1] = p .. ":" .. c end
            return utf8.char(72, 233, 0x1F600), utf8.len("héllo"), select(2, utf8.len("héllo", 3)),
                table.concat({utf8.codepoint("héllo", 1, -1)}, ","), table.concat(cps, " "),
                utf8.offset("aé😀b", 3), utf8.offset("aé😀b", -1), utf8.offset("aé😀b", 0, 3),
                utf8.offset("ab", 5)"##;
        assert_eq!(
            run(e, src),
            "Hé😀 5 3 104,233,108,108,111 1:97 2:233 4:128512 4 8 2 nil"
        );
    });
    let mut e = Engine::new();
    assert!(fails(&mut e, "return utf8.char(-1)").contains("value out of range"));
    assert!(fails(&mut e, "return utf8.codepoint('é', 2)").contains("invalid UTF-8 code"));
    assert!(fails(&mut e, "return utf8.offset('é', 1, 2)").contains("continuation byte"));
}

#[test]
fn os_dates_are_utc() {
    let mut e = Engine::new();
    let src = r##"
        local t = os.time({year = 2026, month = 11, day = 17, hour = 0})
        local d = os.date("*t", t)
        return t, os.date("!%Y-%m-%d %H:%M:%S %A %j %p", t + 6 * 86400 + 13 * 3600),
            d.year, d.month, d.day, d.wday, d.yday, d.isdst,
            os.date("%c", 0), os.date("%x %X %I %y %%", 86400 * 365 + 3661),
            os.time({year = 2026, month = 13, day = 1}) == os.time({year = 2027, month = 1, day = 1}),
            os.time({year = 2024, month = 3, day = 0, hour = 0}) == os.time({year = 2024, month = 2, day = 29, hour = 0}),
            os.difftime(10, 4), type(os.clock()), os.time() > 1.7e9"##;
    assert_eq!(
        run(&mut e, src),
        "1794873600 2026-11-23 13:00:00 Monday 327 PM 2026 11 17 3 321 false \
         Thu Jan  1 00:00:00 1970 01/01/71 01:01:01 01 71 % true true 6 number true"
    );
    assert!(fails(&mut e, "return os.time({year = 2026})").contains("field 'month' missing"));
    assert!(fails(&mut e, "return os.date('%Q')").contains("invalid conversion specifier '%Q'"));
    // nothing in `os` reaches outside the sandbox
    assert_eq!(
        run(
            &mut e,
            "return os.execute, os.getenv, os.remove, os.exit, io"
        ),
        "nil nil nil nil nil"
    );
}

// ─ require ───────────────────────────────────────────────────────────────────

#[test]
fn require_runs_a_module_once_and_caches_it() {
    each(|e| {
        e.add_module(
            "counter",
            "local name = ...
            loads = (loads or 0) + 1
            local M = {name = name, n = 0}
            function M.bump() M.n += 1 return M.n end
            return M",
        );
        e.add_module("flag", "x_loaded = true");
        let src = "
            local a = require('counter')
            local b = require('counter')
            a.bump() b.bump()
            return a == b, a.n, a.name, loads, require('flag'), x_loaded";
        assert_eq!(run(e, src), "true 2 counter 1 true true");
        // still cached in a later chunk, and after a collection
        e.gc();
        assert_eq!(run(e, "return require('counter').n, loads"), "2 1");
    });
}

#[test]
fn the_loader_finds_modules_by_name() {
    let mut e = Engine::new();
    let asked = Rc::new(RefCell::new(Vec::new()));
    let log = asked.clone();
    e.set_module_loader(move |name| {
        log.borrow_mut().push(name.to_string());
        match name {
            "util.math" => Some("return { double = function(x) return x * 2 end }".into()),
            "util.both" => Some("return require('util.math').double(21)".into()),
            _ => None,
        }
    });
    e.add_module("local", "return 'from add_module'");
    let src = "return require('util.both'), require('util.math').double(5), require('local')";
    assert_eq!(run(&mut e, src), "42 10 from add_module");
    assert_eq!(*asked.borrow(), ["util.both", "util.math"]);
    let err = fails(&mut e, "require('missing.thing')");
    assert!(err.contains("module 'missing.thing' not found"), "{err}");
}

#[test]
fn module_errors_and_cycles() {
    let mut e = Engine::new();
    e.add_module("a", "return require('b')");
    e.add_module("b", "return require('c')");
    e.add_module("c", "return require('a')");
    e.add_module("syntax", "return 1 +");
    e.add_module("typed", "--!strict\nlocal n: number = 'no'\nreturn n");
    e.add_module(
        "boom",
        "local function f() error('inside module') end\nf()\nreturn 1",
    );
    let err = fails(&mut e, "require('a')");
    assert!(
        err.contains("cyclic module dependency: a -> b -> c -> a"),
        "{err}"
    );
    let err = fails(&mut e, "require('syntax')");
    assert!(
        err.contains("error loading module 'syntax': syntax:1: expected an expression"),
        "{err}"
    );
    let err = fails(&mut e, "require('typed')");
    assert!(
        err.contains("error loading module 'typed': typed:2: Type '\"no\"'"),
        "{err}"
    );
    // a runtime error keeps its traceback through the module
    let err = e.eval_named("main.rhue", "require('boom')").unwrap_err();
    let r = err.render(false);
    assert!(r.contains("inside module"), "{r}");
    assert!(r.contains("boom:1:"), "{r}");
    assert!(r.contains("main.rhue:1:"), "{r}");
    // a failed module isn't cached: fixing it makes require work
    e.add_module("boom", "return 'fixed'");
    assert_eq!(run(&mut e, "return require('boom')"), "fixed");
}

#[test]
fn required_modules_are_typed() {
    let mut e = Engine::new();
    e.add_module(
        "vec",
        "--!strict
        local Vec = {}
        Vec.__index = Vec
        function Vec.new(x: number, y: number) return setmetatable({x = x, y = y}, Vec) end
        function Vec:len(): number return math.sqrt(self.x * self.x + self.y * self.y) end
        function Vec.__add(a, b) return Vec.new(a.x + b.x, a.y + b.y) end
        return Vec",
    );
    e.add_module(
        "config",
        "--!strict\nreturn { name = 'rhue', debug = false, retries = 3 }",
    );
    e.add_module("untyped", "return { anything = 1 }");
    let src = "--!strict
        local Vec = require('vec')
        local config = require('config')
        local v = Vec.new(3, 4) + Vec.new(1, 1)
        local n: number = v:len()
        local s: string = v.x
        local d: boolean = config.debug
        local r: string = config.retries
        local nope = config.missing
        local u: string = require('untyped').whatever
        Vec.new('3', 4)";
    assert_eq!(
        type_errors(&mut e, src),
        [
            "Type 'number' could not be converted into 'string'",
            "Type 'number' could not be converted into 'string'",
            "Key 'missing' not found in table '{ name: string, debug: boolean, retries: number }'",
            "Type '\"3\"' could not be converted into 'number'",
        ]
    );
    // the module was compiled while checking, and runs once when required
    let ok = "--!strict
        local Vec = require('vec')
        return Vec.new(3, 4):len(), (Vec.new(1, 2) + Vec.new(1, 1)).y";
    assert_eq!(run(&mut e, ok), "5 3");
}

#[test]
fn required_paths_are_typed_by_the_host() {
    let mut e = Engine::new();
    e.declare("script", "any").unwrap();
    e.declare("require", "(any) -> any").unwrap();
    e.add_module(
        "Gun",
        "--!strict
return { damage = 10 }",
    );
    e.add_module(
        "Util",
        "--!strict
return { name = 'util' }",
    );
    let asked = Rc::new(RefCell::new(Vec::new()));
    let log = asked.clone();
    e.set_module_path_resolver(move |from, path| {
        log.borrow_mut().push(format!("{from}: {}", path.join(".")));
        match path {
            ["script", "Parent", "Gun"] => Some("Gun".into()),
            ["script", "Util"] => Some("Util".into()),
            _ => None,
        }
    });
    let src = "--!strict
        local gun = require(script.Parent.Gun)
        local util = require(script:WaitForChild('Util'))
        local d: string = gun.damage
        local n: number = util.name
        local other: string = require(script.Parent['Other']).whatever
        local s = script
        local fromLocal: string = require(s.Parent.Gun).damage
        local found = script:FindFirstChild('Util')
        local fromFound: number = require(found).name
        local moved = script.Parent
        moved = script
        local reassigned: string = require(moved.Gun).damage
        local deep: string = require(script:FindFirstChild('Gun', true)).damage";
    assert_eq!(
        type_errors(&mut e, src),
        [
            "Type 'number' could not be converted into 'string'",
            "Type 'string' could not be converted into 'number'",
            "Type 'number' could not be converted into 'string'",
            "Type 'string' could not be converted into 'number'",
        ]
    );
    // each path asked once, locals set once follow their path, reassigned
    // locals and recursive finds never get asked
    assert_eq!(
        *asked.borrow(),
        [
            "t: script.Parent.Gun",
            "t: script.Util",
            "t: script.Parent.Other",
        ]
    );
}

struct Part(&'static str);

impl rhue::UserData for Part {
    const NAME: &'static str = "Part";
}

#[test]
fn require_takes_host_values() {
    each(|e| {
        e.add_module("Gun", "loads = (loads or 0) + 1 return { ammo = 6 }");
        e.set_module_value_resolver(|v| match v {
            rhue::Value::UserData(u) => u.downcast::<Part>().and_then(|p| {
                let name = p.borrow().0;
                (name != "Floor").then(|| name.to_string())
            }),
            _ => None,
        });
        e.set_global("gun", Part("Gun"));
        e.set_global("floor", Part("Floor"));
        e.set_global("missing", Part("Missing"));
        // the value and the name share one cache, the module runs once
        let (same, loads): (bool, f64) = e
            .eval_as(
                "return require(gun) == require('Gun') and require(gun) == require(gun), loads",
            )
            .unwrap();
        assert!(same);
        assert_eq!(loads, 1.0);
        let err = e.eval("require(floor)").unwrap_err().to_string();
        assert!(err.contains("no module for this Part"), "{err}");
        let err = e.eval("require({})").unwrap_err().to_string();
        assert!(err.contains("no module for this table"), "{err}");
        let err = e.eval("require(missing)").unwrap_err().to_string();
        assert!(err.contains("module 'Missing' not found"), "{err}");
    });
}

#[test]
fn require_wants_a_string_without_a_value_resolver() {
    let mut e = Engine::new();
    let err = e.eval("require({})").unwrap_err().to_string();
    assert!(
        err.contains("invalid argument #1 to 'require' (string expected, got table)"),
        "{err}"
    );
    // and the checker still says so
    assert_eq!(
        type_errors(
            &mut e,
            "--!strict
local m = require(5)"
        ),
        ["Type 'number' could not be converted into 'string'"]
    );
}

#[test]
fn required_values_run_with_their_checked_types() {
    let mut e = Engine::new();
    e.add_module(
        "Gun",
        "--!strict
return { ammo = 6 }",
    );
    e.set_module_path_resolver(|_, path| (path == ["gun"]).then(|| "Gun".to_string()));
    e.set_module_value_resolver(|v| match v {
        rhue::Value::UserData(u) => u.downcast::<Part>().map(|p| p.borrow().0.to_string()),
        _ => None,
    });
    e.declare("gun", "Part").unwrap();
    e.set_global("gun", Part("Gun"));
    assert_eq!(
        type_errors(
            &mut e,
            "--!strict
local s: string = require(gun).ammo"
        ),
        ["Type 'number' could not be converted into 'string'"]
    );
    let ammo: f64 = e
        .eval_as(
            "--!strict
local n: number = require(gun).ammo return n",
        )
        .unwrap();
    assert_eq!(ammo, 6.0);
}

#[test]
fn string_library_types() {
    let mut e = Engine::new();
    let src = "--!strict
        local a, b = string.match('k=v', '(%w+)=(%w+)')
        for w in ('a b'):gmatch('%a+') do local s: string = w end
        local out: string, n: number = ('x'):gsub('x', { x = 'y' })
        local _ = ('x'):gsub('x', function(c: string) return c end)
        local bad = ('x'):gsub('x', true)
        local t: number = os.time({ year = 2026, month = 1, day = 1 })
        local c: string = utf8.char(65)";
    assert_eq!(
        type_errors(&mut e, src),
        [
            "Type 'true' could not be converted into 'string | number | { [string]: any } | ((...string) -> any)'"
        ]
    );
}

#[test]
fn a_changed_module_gets_its_new_type() {
    let a = "--!strict\nprint(require('m').a)";
    let b = "--!strict\nprint(require('m').b)";
    let mut e = Engine::new();
    e.set_default_type_mode(rhue::TypeMode::NonStrict);
    e.add_module("m", "return { a = 1 }");
    e.compile("t", a).unwrap();
    e.add_module("m", "return { b = 1 }");
    e.compile("t", b).unwrap();
    assert_eq!(
        type_errors(&mut e, a),
        ["Key 'a' not found in table '{ b: number }'"]
    );
    // given as bytes, with a type and then without one
    let bytes = e
        .compile_to_bytes("m", "--!strict\nreturn { a = 1 }")
        .unwrap();
    e.add_module_bytes("m", &bytes).unwrap();
    e.compile("t", a).unwrap();
    // there's nothing to ask again, so it keeps its type
    e.forget_module("m");
    assert_eq!(type_errors(&mut e, b).len(), 1);
    let untyped = e.compile("m", "return { c = 1 }").unwrap().to_bytes();
    e.add_module_bytes("m", &untyped).unwrap();
    e.compile("t", b).unwrap();

    // a loader's stay until they're forgotten, from a native too
    let source = Rc::new(RefCell::new("return { a = 1 }"));
    let mut e = Engine::new();
    e.set_default_type_mode(rhue::TypeMode::NonStrict);
    let current = source.clone();
    e.set_module_loader(move |n| (n == "m").then(|| current.borrow().to_string()));
    e.register("forget", |cx: &mut rhue::Context<'_>, name: String| {
        cx.forget_module(&name)
    });
    e.compile("t", a).unwrap();
    *source.borrow_mut() = "return { b = 1 }";
    e.eval("forget('m')").unwrap();
    e.compile("t", b).unwrap();
    // the code compiled while checking goes with the type
    *source.borrow_mut() = "return { b = 2 }";
    e.forget_module("m");
    assert_eq!(run(&mut e, "return require('m').b"), "2");
    // one that's loaded stays loaded
    *source.borrow_mut() = "return { b = 3 }";
    e.forget_module("m");
    assert_eq!(run(&mut e, "return require('m').b"), "2");
}

#[test]
fn require_paths_go_through_assert() {
    let mut e = Engine::new();
    e.load_definitions(
        "d",
        "declare class Inst\n  Parent: Inst?\n  function FindFirstChild(self, name: string): Inst?\nend\ndeclare script: Inst\n",
    )
    .unwrap();
    e.declare("require", "(any) -> any").unwrap();
    e.add_module("Gun", "--!strict\nreturn { damage = 10 }");
    let asked = Rc::new(RefCell::new(Vec::new()));
    let log = asked.clone();
    e.set_module_path_resolver(move |_, path| {
        log.borrow_mut().push(path.join("."));
        (path.last() == Some(&"Gun")).then(|| "Gun".into())
    });
    let wrong = ["Type 'number' could not be converted into 'string'"];
    for src in [
        "local p = assert(script.Parent)\nlocal gun = require(p:FindFirstChild('Gun'))",
        "local p = assert(script.Parent, 'no parent')\nlocal gun = require(p:FindFirstChild('Gun'))",
        "local gun = require(assert(assert(script.Parent):FindFirstChild('Gun')))",
    ] {
        asked.borrow_mut().clear();
        let src = format!("--!strict\n{src}\nlocal d: string = gun.damage");
        assert_eq!(type_errors(&mut e, &src), wrong, "{src}");
        assert_eq!(*asked.borrow(), ["script.Parent.Gun"], "{src}");
    }
    // someone else's assert could give back anything
    asked.borrow_mut().clear();
    let own = "--!strict
        local function assert(x: any): any return x end
        local d: string = require(assert(script.Parent).Gun).damage";
    e.compile("t", own).unwrap();
    assert!(asked.borrow().is_empty());
}

#[test]
fn os_time_takes_any_date() {
    let mut e = Engine::new();
    let src = "
        local out = {}
        for _, field in {'year', 'month', 'day', 'hour', 'min', 'sec'} do
            for _, v in {1e15, -1e15, 2^31, 2^53, 2^62, -2^63, 1e300, -1e300, 0/0} do
                local t = {year = 2020, month = 1, day = 1}
                t[field] = v
                table.insert(out, tostring(os.time(t)))
            end
        end
        for _, v in {1e16, -1e16, 2^62, -2^63, 1e300, -1e300, 0/0} do
            table.insert(out, tostring(os.date('!*t', v)))
        end
        return #out, (table.concat(out):gsub('nil', ''))";
    assert_eq!(run(&mut e, src), "61 ");
    // the biggest ones that fit, and a day before 1970
    let src = "
        local function at(y, m, d, h, s) return os.time({year = y, month = m, day = d, hour = h, sec = s}) end
        return at(2^31 - 1, 1, 1), at(2020, 1, 2^31 - 1), at(1970, 1, 1, 0), at(1970, 1, 1, 0, -1),
            at(1969, 12, 31, 24), at(1970, 1, 2, -24), at(2020, -3, 1), at(2020, 1, 1, 'x')";
    assert_eq!(
        run(&mut e, src),
        "67767976202040000 185544164894400 0 nil nil 0 1567339200 1577880000"
    );
    assert!(
        fails(&mut e, "return os.time({year = 'x', month = 1, day = 1})")
            .contains("field 'year' missing")
    );
}

#[test]
fn os_date_like_luau() {
    let mut e = Engine::new();
    let src = "
        local weeks = {}
        -- the 1st was a Monday, a Sunday, a Saturday
        for _, year in {2024, 2023, 2022} do
            for _, day in {1, 2, 3, 366} do
                table.insert(weeks, os.date('!%U-%W', os.time({year = year, month = 1, day = day})))
            end
        end
        return table.concat(weeks, ' '), os.date('!%z %Z', 0), os.date('!5%', 0), os.date('*tx', 0),
            os.date('%Y', -1), os.date('!%Y', -1)";
    assert_eq!(
        run(&mut e, src),
        "00-01 00-01 00-01 52-53 01-00 01-01 01-01 00-01 00-00 01-00 01-01 01-00 +0000 GMT 5% *tx nil 1969"
    );
}

#[test]
fn whole_number_formats_take_any_number() {
    let mut e = Engine::new();
    let src = "
        local out = {}
        for _, v in {2^62, 2^63, 2^70, -2^70, 1/0, 0/0, -1.9} do
            table.insert(out, ('%d %i %u %x'):format(v, v, v, v))
        end
        return table.concat(out, '|')";
    assert_eq!(
        run(&mut e, src),
        "4611686018427387904 4611686018427387904 4611686018427387904 4000000000000000\
         |9223372036854775807 9223372036854775807 9223372036854775808 8000000000000000\
         |9223372036854775807 9223372036854775807 18446744073709551615 ffffffffffffffff\
         |-9223372036854775808 -9223372036854775808 9223372036854775808 8000000000000000\
         |9223372036854775807 9223372036854775807 18446744073709551615 ffffffffffffffff\
         |0 0 0 0|-1 -1 18446744073709551615 ffffffffffffffff"
    );
}
