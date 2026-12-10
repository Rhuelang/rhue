//! Small scripts for running under Miri (`cargo +nightly miri test -p rhue
//! --features unsafe-dispatch --test it miri::`), which checks the dispatch
//! loop's unchecked bits (`rhue-vm`'s `regs.rs` and its instruction fetch)
//! against Rust's aliasing rules. Each one goes through the spots that take the pointer again: calls
//! and returns, `...` growing the stack, open upvalues, `CLOSE`, closures,
//! globals, collections, budget refills, metamethods and coroutines. They're
//! kept short since Miri runs about a thousand times slower. They also run
//! as normal tests.

use rhue::{Engine, Value};

fn check(src: &str, want: f64) {
    for stress in [false, true] {
        let mut e = Engine::new();
        e.set_gc_stress(stress);
        e.set_instruction_limit(Some(1_000_000));
        assert_eq!(
            e.eval(src).unwrap_or_else(|err| panic!("{src}\n{err}")),
            [Value::Number(want)],
            "{src} (gc stress {stress})"
        );
    }
}

#[test]
fn calls_and_returns() {
    check(
        "local function fib(n) if n < 2 then return n end return fib(n - 1) + fib(n - 2) end
return fib(10)",
        55.0,
    );
}

#[test]
fn varargs_growing_the_stack() {
    check(
        "local t = table.create(300, 1)
local function f(...)
    local before = 1
    local x = {...}
    return #x + before
end
local s = 0
for k = 10, 300, 70 do
    s += f(table.unpack(t, 1, k))
end
return s",
        // k = 10, 80, 150, 220, 290
        755.0,
    );
}

#[test]
fn upvalues_and_closures() {
    check(
        "local total = 0
local fs = {}
for i = 1, 5 do
    local n = i
    local function bump() n += 1 total += n end
    bump()
    fs[i] = function() return n end
end
local s = 0
for _, f in fs do s += f() end
return s + total",
        40.0,
    );
}

#[test]
fn globals() {
    check(
        "for i = 1, 10 do counter = (counter or 0) + i end
local a = counter
counter = nil
return a",
        55.0,
    );
}

#[test]
fn metamethods_and_coroutines() {
    check(
        "local V = {}
V.__index = V
V.__add = function(a, b) return setmetatable({x = a.x + b.x}, V) end
function V.new(x) return setmetatable({x = x}, V) end
local gen = coroutine.wrap(function()
    for i = 1, 4 do coroutine.yield(V.new(i)) end
end)
local acc = V.new(0)
for _ = 1, 4 do acc = acc + gen() end
return acc.x",
        10.0,
    );
}
