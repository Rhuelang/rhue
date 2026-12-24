//! Small local functions get compiled into their callers. Every script here
//! runs with that on and off, and nobody should be able to tell.

use rhue::{CompileOptions, Engine, Value};

fn outcome(src: &str, inline: bool) -> Result<Vec<String>, String> {
    let mut e = Engine::with_options(CompileOptions::new().inline_functions(inline));
    match e.eval_named("t.rhue", src) {
        Ok(vs) => Ok(vs.iter().map(Value::to_string).collect()),
        Err(e) => Err(e.render(false)),
    }
}

/// Runs `src` both ways, they have to agree.
fn same(src: &str) -> Result<Vec<String>, String> {
    let on = outcome(src, true);
    assert_eq!(on, outcome(src, false), "inlining changed {src}");
    on
}

fn ok(src: &str) -> String {
    same(src).unwrap_or_else(|e| panic!("{e}")).join(" ")
}

#[test]
fn arguments_and_results_line_up() {
    let f = "local log = {} local function say(x) table.insert(log, x) return x end
             local function two(a, b) return b, a end
             local function none(a) local _ = a end
             local function one(a) return a end
             local function three() return say(1), say(2), say(3) end ";
    assert_eq!(ok(&format!("{f} return two(1, 2)")), "2 1");
    assert_eq!(ok(&format!("{f} return (two(1, 2))")), "2");
    assert_eq!(
        ok(&format!("{f} local a, b, c = two(1, 2) return a, b, c")),
        "2 1 nil"
    );
    assert_eq!(ok(&format!("{f} return two(1)")), "nil 1");
    assert_eq!(ok(&format!("{f} return two(three())")), "2 1");
    assert_eq!(ok(&format!("{f} return one(), one(nil), 1")), "nil nil 1");
    // extra arguments still run
    assert_eq!(
        ok(&format!(
            "{f} one(1, say(5), say(6)) return #log, log[1], log[2]"
        )),
        "2 5 6"
    );
    assert_eq!(ok(&format!("{f} one(1, three()) return #log")), "3");
    // no values isn't nil
    assert_eq!(ok(&format!("{f} return select('#', none(1))")), "0");
    assert_eq!(
        ok(&format!(
            "{f} return select('#', one(1)), select('#', two(1, 2))"
        )),
        "1 2"
    );
    assert_eq!(
        ok(&format!(
            "{f} return #{{ none(1) }}, #{{ one(1) }}, #{{ two(1, 2) }}"
        )),
        "0 1 2"
    );
    assert_eq!(ok(&format!("{f} local a = none(1) return a")), "nil");
    assert_eq!(ok(&format!("{f} return none(1)")), "");
    // a call in its own arguments
    assert_eq!(ok(&format!("{f} return one(one(one(7)))")), "7");
    assert_eq!(ok(&format!("{f} return two(two(1, 2))")), "1 2");
}

#[test]
fn parameters_are_copies() {
    assert_eq!(
        ok("local function f(x) x += 1 return x end local a = 1 local b = f(a) return a, b"),
        "1 2"
    );
    // the body writes the variable that was passed
    assert_eq!(
        ok("local n = 1 local function f(x) n = 10 return x end return f(n), n"),
        "1 10"
    );
    assert_eq!(
        ok("local n = 1 local function f(x) n += 1 return x + n end
            local function g() return f(n) end return g(), g(), n"),
        "3 5 3"
    );
    // a later argument changes it
    assert_eq!(
        ok("local n = 1 local function set() n = 5 return 2 end
            local function f(a, b) return a, b end return f(n, set())"),
        "1 2"
    );
    // a metamethod does
    assert_eq!(
        ok("local n = 1
            local t = setmetatable({}, { __index = function() n = 7 return 0 end })
            local function f(x) return t.k + x end return f(n), n"),
        "1 7"
    );
    assert_eq!(
        ok(
            "local function swap(a, b) return b, a end local a, b = 1, 2 a, b = swap(a, b) return a, b"
        ),
        "2 1"
    );
}

#[test]
fn every_way_out_goes_to_the_right_place() {
    let f = "local function sign(x)
               if x > 0 then return 'plus' elseif x < 0 then return 'minus' end
               do local y = x if y ~= y then return 'nan' end end
               return 'zero'
             end
             local function maybe(x) if x then return x end end ";
    assert_eq!(
        ok(&format!(
            "{f} return sign(1), sign(-1), sign(0), (sign(0/0))"
        )),
        "plus minus zero nan"
    );
    assert_eq!(ok(&format!("{f} return sign(0)")), "zero");
    assert_eq!(
        ok(&format!(
            "{f} local a, b = maybe(false), maybe(3) return a, b"
        )),
        "nil 3"
    );
    assert_eq!(ok(&format!("{f} return select('#', maybe(false))")), "0");
    assert_eq!(
        ok(&format!(
            "{f} local s = '' for i = -1, 1 do s ..= sign(i) if maybe(i == 0) then continue end s ..= ',' end return s"
        )),
        "minus,zeroplus,"
    );
    // closures around it still get their own variables
    assert_eq!(
        ok("local function id(x) return x end local fs = {}
            for i = 1, 3 do local v = id(i) fs[i] = function() v += 1 return v end end
            return fs[1](), fs[1](), fs[2](), fs[3]()"),
        "2 3 3 4"
    );
}

#[test]
fn functions_that_change_arent_inlined() {
    assert_eq!(
        ok(
            "local function f() return 1 end local a = f() f = function() return 2 end return a, f()"
        ),
        "1 2"
    );
    // globals can change under one that is
    assert_eq!(
        ok("x = 1 local function f() return x end local a = f() x = 2 return a, f()"),
        "1 2"
    );
    assert_eq!(
        ok("x = 1 local function set(v) x = v end set(5) return x"),
        "5"
    );
}

#[test]
fn errors_look_the_same() {
    let plain = "local function bad(t)
  return t.x.y
end
local function outer(t)
  local v = bad(t)
  return v
end
local r = outer({})
return r";
    let err = same(plain).unwrap_err();
    assert!(err.contains("in `bad` (t.rhue:2:"), "{err}");
    assert!(err.contains("called from `outer` (t.rhue:5:"), "{err}");
    let tail = "local function bad(t)
  return t.x.y
end
local function outer(t)
  return bad(t)
end
local r = outer({})
return r";
    let err = same(tail).unwrap_err();
    assert!(
        err.contains("called from `outer` (tail call) (t.rhue:5:"),
        "{err}"
    );
    // straight in the main chunk, and in an anonymous function
    same("local function bad(t) return t.x.y end return bad({})").unwrap_err();
    same("local bad = function(t) return t.x.y end local x = bad({}) return x").unwrap_err();
    // an argument's error isn't in the function yet
    let err =
        same("local function id(x) return x end local t = {} return (id(t.a.b))").unwrap_err();
    assert!(!err.contains("`id`"), "{err}");
}

#[test]
fn metamethods_see_the_same_stack() {
    for call in [
        "local v = get(t) return v",
        "return get(t)",
        "return (get(t))",
    ] {
        for look in [
            "return debug.traceback()",
            "local s = '' for i = 1, 5 do
               local n, l, a = debug.info(i, 'nla') s ..= `{n}:{l}:{a},`
             end return s",
            "error('no', 1)",
            "error('no', 2)",
            "error('no', 3)",
            "error('no', 4)",
        ] {
            let _ = same(&format!(
                "local t = setmetatable({{}}, {{ __index = function(_, k)\n {look}\n end }})
                 local function get(t)\n return t.x\n end
                 local function outer()\n {call}\n end
                 local ok, r = pcall(function()\n local r = outer() return r\n end)
                 return ok, r"
            ));
        }
    }
}

#[test]
fn saved_chunks_keep_their_tracebacks() {
    let src = "local function bad(t)\n return t.x.y\nend\nlocal v = bad({})\nreturn v";
    let mut e = Engine::new();
    let chunk = e.compile("t.rhue", src).unwrap();
    let bytes = chunk.to_bytes();
    let mut e = Engine::new();
    let chunk = e.load(&bytes).unwrap();
    let err = e.run(&chunk).unwrap_err();
    let names: Vec<_> = err
        .traceback()
        .iter()
        .map(|f| (f.function.as_str(), f.line))
        .collect();
    assert_eq!(names, [("bad", 2), ("<main>", 4)]);
}

#[test]
fn a_function_too_big_with_it_compiles_without() {
    // 240 locals fit, but not with an inlined body's on top
    let locals: String = (0..240).map(|i| format!("local v{i} = {i}\n")).collect();
    let src = format!(
        "local function f(a, b, c, d, e) local g, h, i, j, k = a, b, c, d, e return g, h, i, j, k end
         {locals} local x = f(1, 2, 3, 4) return x, v239"
    );
    assert_eq!(ok(&src), "1 239");
}
