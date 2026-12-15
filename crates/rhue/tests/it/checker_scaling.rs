//! Milestone 15: performance. The VM changes (shared upvalue cells, a constants
//! tree per chunk, `CLOSURE` out of line) can't change behaviour, the checker's
//! join merge has to stay linear, plus the checker fixes that turned up while
//! profiling it.

use rhue::Engine;

fn check(src: &str) -> Result<(), String> {
    Engine::new()
        .check("t.rhue", &format!("--!strict\n{src}"))
        .map_err(|e| e.render(false))
}

#[test]
fn closures_share_upvalues_and_constants() {
    let mut e = Engine::new();
    let out = e
        .eval_as::<(f64, f64, String, f64)>(
            "
local function counter()
  local n = 0
  return function() n += 1 return n end, function() return n end
end
local inc, get = counter()
inc() inc()
local makers = {}
for i = 1, 3 do
  -- each closure has its own `i`, and the same string constants
  makers[i] = function(s) return s .. ':' .. i end
end
local co = coroutine.wrap(function()
  local x = 10
  local function bump() x += 1 return x end
  coroutine.yield(bump())
  return bump() -- the upvalue was open in the coroutine, now closed
end)
co()
return get(), inc(), makers[2]('k') .. makers[3]('k'), co()",
        )
        .unwrap();
    assert_eq!(out, (2.0, 3.0, "k:2k:3".to_string(), 12.0));
}

#[test]
fn closures_survive_collections() {
    let mut e = Engine::new();
    e.set_gc_stress(true);
    let out = e
        .eval_as::<String>(
            "
local fs = {}
for i = 1, 50 do
  local tag = 'item' .. i
  fs[i] = function(suffix) return tag .. suffix .. '!' end
  collectgarbage()
end
local parts = {}
for i = 1, 50, 7 do table.insert(parts, fs[i]('-x')) end
return table.concat(parts, ',')",
        )
        .unwrap();
    assert_eq!(
        out,
        "item1-x!,item8-x!,item15-x!,item22-x!,item29-x!,item36-x!,item43-x!,item50-x!"
    );
}

#[test]
fn a_branchs_condition_still_counts_at_the_join() {
    // `x` isn't changed in the first branch, but its condition says it's a
    // number there, the second branch assigns one
    check("local x: number? = nil\nif x ~= nil then print(x) else x = 0 end\nlocal n: number = x")
        .unwrap();
    check("local x: number? = nil\nif x == nil then x = 0 end\nlocal n: number = x").unwrap();
    assert!(check("local x: number? = nil\nif math.random() > 0.5 then print(x) else x = 0 end\nlocal n: number = x").is_err());
    // nested ifs report what they changed to the outer one
    check("local x: number? = nil\nif math.random() > 0.5 then\n  if math.random() > 0.5 then x = 1 else x = 2 end\nelse\n  x = 3\nend\nlocal n: number = x").unwrap();
}

#[test]
fn falling_back_to_an_empty_table() {
    check(
        "local function f(tags: {string}?)
  for _, t in tags or {} do local s: string = t end
end",
    )
    .unwrap();
    check(
        "local function f(m: {[string]: number}?)
  for k, v in m or {} do local n: number = v end
end",
    )
    .unwrap();
    check(
        "local function f(a: {number}, b: {string})
  for _, v in if math.random() > 0.5 then a else b do local s: number | string = v end
end",
    )
    .unwrap();
    let err = check(
        "local function f(tags: {string}?)
  for _, t in tags or {} do local n: number = t end
end",
    )
    .unwrap_err();
    assert!(
        err.contains("'string' could not be converted into 'number'"),
        "{err}"
    );
    let err = check(
        "local function f(a: {number}, b: {string})
  for _, v in if math.random() > 0.5 then a else b do local n: number = v end
end",
    )
    .unwrap_err();
    assert!(
        err.contains("could not be converted into 'number'"),
        "{err}"
    );
}

#[test]
fn long_functions_check_in_linear_time() {
    // 300 narrowed locals and 3,000 `if`s in one function: merging every live
    // narrowing at every join (as M14 did) took over 30 times longer
    let mut src = String::from("--!strict\nlocal function f(xs: {number?})\n");
    for i in 0..300 {
        src += &format!("  local v{i}: number? = xs[{}]\n", i + 1);
    }
    for i in 0..3000 {
        let j = i % 300;
        src += &format!("  if v{j} == nil then v{j} = {i} end\n  local s{i}: number = v{j} + 1\n");
    }
    src += "end\nreturn f\n";
    let start = std::time::Instant::now();
    Engine::new().check("long.rhue", &src).unwrap();
    let took = start.elapsed();
    // release: ~40 ms (it was ~1.5 s), debug builds are ~10x slower
    assert!(took.as_secs_f64() < 5.0, "took {took:?}");
}

#[test]
fn big_tables_of_methods_check_quickly() {
    // what a module returns used to have every method's `self` written out,
    // with every earlier method's `self` in that. 24 methods took 8 minutes
    let plain = |body: &str| {
        let methods: String = (0..60)
            .map(|i| format!("function t:M{i}() {body} end\n"))
            .collect();
        format!("--!strict\nlocal t = {{ n = 1 }}\n{methods}return t")
    };
    let class: String = (0..60)
        .map(|i| format!("function C:M{i}() self.x = {i} return self end\n"))
        .collect();
    let start = std::time::Instant::now();
    for src in [
        plain(""),
        plain("return self"),
        plain("return { owner = self }"),
        // returns the whole table so far, no `self` in it
        plain("return t"),
        format!(
            "--!strict\nlocal C = {{}}\nC.__index = C\nfunction C.new() return setmetatable({{ x = 0 }}, C) end\n{class}return C"
        ),
    ] {
        Engine::new().compile("big.rhue", &src).unwrap();
    }
    let took = start.elapsed();
    assert!(took.as_secs_f64() < 20.0, "took {took:?}");
}

#[test]
fn methods_still_know_their_table() {
    let t = "local t = { n = 1 }
function t:get() return self.n end
function t:chain() return self end
function t:both(): number return self:get() + self:chain().n end
";
    check(&format!(
        "{t}local n: number = t:both() + t:chain().n\nt.get(t)"
    ))
    .unwrap();
    // `self` is still a table
    let err = check(&format!("{t}t.get(5)")).unwrap_err();
    assert!(err.contains("'number' could not be converted"), "{err}");
    let err = check(&format!("{t}local s: string = t:get()")).unwrap_err();
    assert!(err.contains("into 'string'"), "{err}");

    // and through `require`
    let mut e = Engine::new();
    e.add_module("m", &format!("--!strict\n{t}return t"));
    e.check(
        "ok.rhue",
        "--!strict\nlocal m = require('m')\nlocal n: number = m:both() + m:chain().n + m.get(m)",
    )
    .unwrap();
    for bad in ["m.get(5)", "local s: string = m:get()"] {
        e.check(
            "bad.rhue",
            &format!("--!strict\nlocal m = require('m')\n{bad}"),
        )
        .unwrap_err();
    }
}

/// `local {name}1 = { a = {name}0, b = {name}0 }` and so on, each one holding
/// the last twice.
fn doubling(name: &str, levels: usize) -> String {
    let mut src = format!("local {name}0 = {{ v = 1 }}\n");
    for i in 1..levels {
        let last = i - 1;
        src += &format!("local {name}{i} = {{ a = {name}{last}, b = {name}{last} }}\n");
    }
    src
}

#[test]
fn types_that_share_parts_check_quickly() {
    // written out these are 2^60 tables, each one used to take twice as long as
    // the one before
    let n = 60;
    let last = n - 1;
    let aliases = |p: &str| -> String {
        let rest = (1..n).map(|i| {
            let last = i - 1;
            format!("type {p}{i} = {{ a: {p}{last}, b: {p}{last} }}\n")
        });
        format!("type {p}0 = {{ v: number }}\n{}", rest.collect::<String>())
    };
    // every alias mentions others, all the way around
    let web = |p: &str| -> String {
        let one = |i: usize| {
            let (a, b, c) = ((i + 1) % n, (i * 7 + 3) % n, (i * 5 + 1) % n);
            format!("type {p}{i} = {{ a: {p}{a}?, b: {p}{b}?, c: {p}{c}? }}\n")
        };
        (0..n).map(one).collect()
    };
    let calls: String = (1..n)
        .map(|i| format!("local t{i} = pair(t{})\n", i - 1))
        .collect();
    let start = std::time::Instant::now();
    for src in [
        // against itself, and against another one just like it
        format!("{}local u: typeof(t{last}) = t{last}", doubling("t", n)),
        format!(
            "{}{}local u: typeof(t{last}) = s{last}",
            doubling("t", n),
            doubling("s", n)
        ),
        format!("{}return table.clone(t{last})", doubling("t", n)),
        format!(
            "local function pair<T>(x: T) return {{ a = x, b = x }} end\nlocal t0 = 1\n{calls}"
        ),
        // a generic function's result has its `T` in all of them
        format!(
            "local function f<T>(v: T)\n{}local u = {{ t{last}, v }}\nreturn u\nend\nreturn f(1), f('a')",
            doubling("t", n)
        ),
        format!(
            "{}{}local function f(x: A{last}): B{last} return x end",
            aliases("A"),
            aliases("B")
        ),
        format!(
            "{}{}local function f(x: A0): B0 return x end",
            web("A"),
            web("B")
        ),
    ] {
        check(&src).unwrap();
    }
    let took = start.elapsed();
    assert!(took.as_secs_f64() < 10.0, "took {took:?}");
}

#[test]
fn types_that_share_parts_still_get_compared() {
    let n = 40;
    let last = n - 1;
    let wrong = doubling("s", n).replace("v = 1", "v = 'one'");
    let err = check(&format!(
        "{}{wrong}local u: typeof(t{last}) = s{last}",
        doubling("t", n)
    ))
    .unwrap_err();
    assert!(err.contains("could not be converted into"), "{err}");
    // and the message stops somewhere (this was 50 MB with 20 of them)
    assert!(err.contains("..."));
    assert!(err.len() < 200_000, "{} bytes", err.len());

    // a guess about one recursive alias doesn't stick when it turns out wrong.
    // `A` fits `B` as far as `next` goes, `v` is what's off
    let types = "type A = { next: A?, v: number }\ntype B = { next: B?, v: string }\ntype C = { next: A?, v: number }\n";
    for (from, to, fits) in [
        ("A", "B", false),
        ("A", "C", true),
        ("C", "A", true),
        ("C", "B", false),
    ] {
        let f = format!("local function f(x: {from}): {to} return x end\n");
        // the second time it's remembered
        let g = format!("local function g(x: {from}): {to} return x end\n");
        assert_eq!(
            check(&format!("{types}{f}")).is_ok(),
            fits,
            "{from} to {to}"
        );
        let both = check(&format!("{types}{f}{g}"));
        let errors = both.err().map_or(0, |e| e.matches("Error:").count());
        assert_eq!(errors, if fits { 0 } else { 2 }, "{from} to {to}");
    }
}

#[test]
fn deep_nesting_doesnt_run_out_of_stack() {
    // these took the whole process down. the last argument of a call went
    // around the check that makes room on the stack
    for mode in ["strict", "nonstrict"] {
        for (open, close) in [("w(", ")"), ("t:f(", ")"), ("{ a = ", " }")] {
            let src = format!(
                "--!{mode}\nlocal function w(x) return x end\nlocal t = {{}}\nfunction t:f(x) return x end\nlocal y = {}1{}",
                open.repeat(900),
                close.repeat(900)
            );
            Engine::new().check("deep.rhue", &src).unwrap();
        }
    }
    // and types as deep as the script is long
    let chain: String = (1..3000)
        .map(|i| format!("function g{i}() return {{ a = g{}() }} end\n", i - 1))
        .collect();
    check(&format!(
        "function g0() return {{ a = 1 }} end\n{chain}local x: typeof(g2999()) = g2999()\nreturn g2999()"
    ))
    .unwrap();
    // an alias that gets followed over and over
    let walk = "x = x.next\n".repeat(5000);
    check(&format!(
        "type L = {{ next: L, v: number }}\nlocal function f(l: L)\nlocal x\nx = l\n{walk}end"
    ))
    .unwrap();
}

#[test]
fn what_cant_be_checked_in_time_is_an_error() {
    // aliases with arguments that grow every time around, so no two are alike
    let n = 12;
    let aliases = |p: &str| -> String {
        let one = |i: usize| {
            let (a, b, c) = ((i + 1) % n, (i * 7 + 3) % n, (i * 5 + 1) % n);
            format!("type {p}{i}<T> = {{ a: {p}{a}<{{T}}>?, b: {p}{b}<T?>?, c: {p}{c}<T>? }}\n")
        };
        (0..n).map(one).collect()
    };
    let src = format!(
        "{}{}local function f(x: A0<number>): B0<number> return x end\nlocal s: string = 5",
        aliases("A"),
        aliases("B")
    );
    let err = check(&src).unwrap_err();
    assert!(err.contains("too complex to type-check"), "{err}");
    // nothing after it gets checked, so nothing made up gets reported
    assert_eq!(err.matches("Error:").count(), 1, "{err}");
    // the next script starts over
    check("local n: number = 5").unwrap();
    assert!(check("local n: number = 'a'").is_err());
}
