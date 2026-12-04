//! `ScriptError::call_then`: a native calls a script function that can yield,
//! since the call runs in the script's own dispatch loop and the native picks
//! up in a continuation (3.3).

use rhue::{Context, Engine, Function, ScriptError, Task, TaskState, Value, Variadic};

fn s(text: &str) -> Value {
    Value::String(text.into())
}

fn n(x: f64) -> Value {
    Value::Number(x)
}

fn num(values: &[Value]) -> f64 {
    values.first().and_then(Value::as_number).unwrap_or(0.0)
}

/// `f(1) + f(2) + ... + f(n)`, one `call_then` after another.
fn sum_from(f: Function, i: f64, n: f64, sum: f64) -> ScriptError {
    ScriptError::call_then(&f.clone(), vec![Value::Number(i)], move |_, r| {
        let sum = sum + num(&r);
        if i >= n {
            Ok(sum)
        } else {
            Err(sum_from(f, i + 1.0, n, sum))
        }
    })
}

/// `pause()` yields to the host, `invoke(f, ...)` calls `f(...)` through
/// `call_then` and gives back its results, `double(f, x)` gives back
/// `2 * f(x)`, `sum(f, n)` adds up `f(1)` to `f(n)`, `relay(f)` calls `f()`,
/// yields what it returned, and gives back what the resume passes.
fn engine() -> Engine {
    let mut e = Engine::new();
    e.register("pause", || -> Result<(), ScriptError> {
        Err(ScriptError::yield_with(vec![]))
    });
    e.register(
        "invoke",
        |f: Value, args: Variadic<Value>| -> Result<(), ScriptError> {
            let Value::Function(f) = f else {
                return Err(ScriptError::new("not a function"));
            };
            Err(ScriptError::call_then(&f, args.0, |_, r| Variadic(r)))
        },
    );
    e.register(
        "double",
        |f: Function, x: f64| -> Result<f64, ScriptError> {
            Err(ScriptError::call_then(&f, vec![n(x)], |_, r| {
                Ok::<_, ScriptError>(num(&r) * 2.0)
            }))
        },
    );
    e.register("sum", |f: Function, n: f64| -> Result<f64, ScriptError> {
        if n < 1.0 {
            return Ok(0.0);
        }
        Err(sum_from(f, 1.0, n, 0.0))
    });
    e.register("relay", |f: Function| -> Result<(), ScriptError> {
        Err(ScriptError::call_then(&f, vec![], |_, r| {
            Err::<(), _>(ScriptError::yield_with(r))
        }))
    });
    e
}

fn finished(t: &Task) -> Vec<Value> {
    match t.state() {
        TaskState::Finished(v) => v,
        other => panic!("not finished: {other:?}"),
    }
}

/// Runs `src` as a task, resuming it with each of `resumes` in turn, and
/// gives back what it finished with.
fn run(e: &mut Engine, src: &str, resumes: Vec<Vec<Value>>) -> Vec<Value> {
    let mut t = e.spawn("t.rhue", src).unwrap();
    for values in resumes {
        assert!(!t.is_finished(), "finished early: {:?}\n{src}", t.state());
        e.resume(&mut t, values).unwrap();
    }
    finished(&t)
}

// ─ Plain Calls ───────────────────────────────────────────────────────────────

#[test]
fn the_continuation_gets_the_results() {
    let mut e = engine();
    let got = e
        .eval("return double(function(x) return x + 1 end, 4)")
        .unwrap();
    assert_eq!(got, [n(10.0)]);
    let got = e
        .eval("return invoke(function(a, b) return b, a end, 1, 2)")
        .unwrap();
    assert_eq!(got, [n(2.0), n(1.0)]);
    // a fixed number of results, padded and cut, and all of them in a table
    let src = "local a, b, c = invoke(function() return 1, 2 end)
local t = { invoke(function() return 3, 4, 5 end) }
local x = invoke(function() return 6, 7 end)
return a, b, c, #t, t[3], x";
    let got = e.eval(src).unwrap();
    assert_eq!(got, [n(1.0), n(2.0), Value::Nil, n(3.0), n(5.0), n(6.0)]);
}

#[test]
fn a_native_as_the_callee() {
    let mut e = engine();
    assert_eq!(e.eval("return double(math.abs, -3)").unwrap(), [n(6.0)]);
    assert_eq!(
        e.eval("return invoke(invoke, math.max, 1, 5)").unwrap(),
        [n(5.0)]
    );
}

#[test]
fn a_tail_call_in_the_callback_still_reaches_the_continuation() {
    let mut e = engine();
    let src = "local function inc(x) return x + 1 end
return double(function(x) return inc(x) end, 4)";
    assert_eq!(e.eval(src).unwrap(), [n(10.0)]);
}

#[test]
fn continuations_chain() {
    let mut e = engine();
    let got = e
        .eval("return sum(function(i) return i * i end, 4)")
        .unwrap();
    assert_eq!(got, [n(30.0)]);
    // deep enough that it'd overflow if each step nested
    let got = e
        .eval("return sum(function(i) return 1 end, 5000)")
        .unwrap();
    assert_eq!(got, [n(5000.0)]);
}

// ─ Yielding ──────────────────────────────────────────────────────────────────

#[test]
fn the_callback_can_yield() {
    let mut e = engine();
    let src = "return double(function(x) local y = pause() return x + y end, 4)";
    let got = run(&mut e, src, vec![vec![n(3.0)]]);
    assert_eq!(got, [n(14.0)]);
    // with coroutine.yield too, a few times, and the script carries on after
    let src = "local a = invoke(function()
  local p = coroutine.yield('first')
  local q = coroutine.yield('second')
  return p .. q
end)
return a .. '!'";
    let mut t = e.spawn("t.rhue", src).unwrap();
    assert_eq!(t.state(), TaskState::Suspended(vec![s("first")]));
    e.resume(&mut t, vec![s("a")]).unwrap();
    assert_eq!(t.state(), TaskState::Suspended(vec![s("second")]));
    e.resume(&mut t, vec![s("b")]).unwrap();
    assert_eq!(finished(&t), [s("ab!")]);
}

#[test]
fn every_link_in_a_chain_can_yield() {
    let mut e = engine();
    let src = "return sum(function(i) return pause() * i end, 3)";
    let got = run(
        &mut e,
        src,
        vec![vec![n(1.0)], vec![n(10.0)], vec![n(100.0)]],
    );
    assert_eq!(got, [n(321.0)]);
}

#[test]
fn the_continuation_can_yield() {
    let mut e = engine();
    let src = "local v = relay(function() return 'out' end)
return v";
    let mut t = e.spawn("t.rhue", src).unwrap();
    assert_eq!(t.state(), TaskState::Suspended(vec![s("out")]));
    e.resume(&mut t, vec![s("back")]).unwrap();
    assert_eq!(finished(&t), [s("back")]);
}

#[test]
fn inside_coroutines_the_script_made() {
    let mut e = engine();
    let src = "local co = coroutine.wrap(function()
  return double(function(x) return coroutine.yield(x) end, 1)
end)
local first = co()
local second = co(21)
return first, second";
    assert_eq!(e.eval(src).unwrap(), [n(1.0), n(42.0)]);
}

// ─ Errors ────────────────────────────────────────────────────────────────────

#[test]
fn an_error_in_the_callback_goes_up_through_the_native() {
    let mut e = engine();
    let err = e
        .eval("return double(function() error('boom') end, 1)")
        .unwrap_err();
    assert!(err.to_string().contains("boom"), "{err}");
    // a pcall in the script catches it, with the value as raised
    let src = "local ok, v = pcall(function()
  return double(function() error({ code = 7 }) end, 1)
end)
return ok, v.code";
    assert_eq!(e.eval(src).unwrap(), [Value::Bool(false), n(7.0)]);
}

#[test]
fn pcall_right_around_the_native() {
    let mut e = engine();
    let got = e
        .eval("return pcall(double, function(x) return x end, 5)")
        .unwrap();
    assert_eq!(got, [Value::Bool(true), n(10.0)]);
    let got = e
        .eval("return pcall(double, function() error('boom', 0) end, 5)")
        .unwrap();
    assert_eq!(got, [Value::Bool(false), s("boom")]);
    // after a yield, both ways
    let src = "return pcall(double, function(x) return pause() + x end, 1)";
    let got = run(&mut e, src, vec![vec![n(2.0)]]);
    assert_eq!(got, [Value::Bool(true), n(6.0)]);
    let src = "return pcall(double, function() pause() error('late', 0) end, 1)";
    let got = run(&mut e, src, vec![vec![]]);
    assert_eq!(got, [Value::Bool(false), s("late")]);
    // a whole chain under one pcall
    let src = "return pcall(sum, function(i) pause() return i end, 3)";
    let got = run(&mut e, src, vec![vec![], vec![], vec![]]);
    assert_eq!(got, [Value::Bool(true), n(6.0)]);
}

#[test]
fn xpcall_right_around_the_native() {
    let mut e = engine();
    let src = "return xpcall(double, function(m) return 'handled ' .. m end,
  function() pause() error('late', 0) end, 1)";
    let got = run(&mut e, src, vec![vec![]]);
    assert_eq!(got, [Value::Bool(false), s("handled late")]);
    let src = "return xpcall(double, function(m) return m end, function(x) return x end, 3)";
    assert_eq!(e.eval(src).unwrap(), [Value::Bool(true), n(6.0)]);
}

#[test]
fn an_error_in_the_continuation() {
    let mut e = engine();
    e.register("check", |f: Function| -> Result<(), ScriptError> {
        Err(ScriptError::call_then(&f, vec![], |_, r| {
            if num(&r) > 0.0 {
                Ok(())
            } else {
                Err(ScriptError::new("not positive"))
            }
        }))
    });
    let got = e
        .eval("return pcall(check, function() return -1 end)")
        .unwrap();
    assert_eq!(got[0], Value::Bool(false));
    assert!(got[1].to_string().contains("not positive"), "{:?}", got[1]);
    let err = e.eval("check(function() return -1 end)").unwrap_err();
    assert!(err.to_string().contains("not positive"), "{err}");
}

#[test]
fn the_engine_is_fine_after_a_callback_fails_or_dies() {
    let mut e = engine();
    // fails while waiting in a task
    let src = "return double(function() pause() error('boom') end, 1)";
    let mut t = e.spawn("t.rhue", src).unwrap();
    assert!(e.resume(&mut t, vec![]).is_err());
    // runs out of instructions in the callback
    e.set_instruction_limit(Some(10_000));
    assert!(
        e.eval("return double(function() while true do end end, 1)")
            .is_err()
    );
    e.set_instruction_limit(None);
    // killed while waiting in the callback
    let mut t = e
        .spawn(
            "t.rhue",
            "return double(function() pause() return 1 end, 1)",
        )
        .unwrap();
    let thread = t.thread().clone();
    e.context().kill_thread(&thread);
    let _ = e.resume(&mut t, vec![]);
    // and nothing's left over for the next ones
    assert_eq!(
        e.eval("return double(function(x) return x end, 2)")
            .unwrap(),
        [n(4.0)]
    );
    let got = run(
        &mut e,
        "return double(function(x) return pause() end, 1)",
        vec![vec![n(5.0)]],
    );
    assert_eq!(got, [n(10.0)]);
}

// ─ Other Callers ─────────────────────────────────────────────────────────────

#[test]
fn called_from_another_native_it_runs_nested() {
    let mut e = engine();
    e.register(
        "through",
        |cx: &mut Context, native: Function, f: Function| -> Result<f64, ScriptError> {
            cx.call(&native, (f, 4.0))
        },
    );
    let got = e
        .eval("return through(double, function(x) return x + 1 end)")
        .unwrap();
    assert_eq!(got, [n(10.0)]);
    // so the callback can't yield there
    let src = "return pcall(through, double, function(x) return pause() end)";
    let got = run(&mut e, src, vec![]);
    assert_eq!(got[0], Value::Bool(false));
    assert!(got[1].to_string().contains("yield across"), "{:?}", got[1]);
    // and from the host
    let double = match e.global("double") {
        Value::Function(f) => f,
        other => panic!("{other:?}"),
    };
    let inc = e.eval("return function(x) return x + 1 end").unwrap();
    let got: f64 = e.call(&double, (inc[0].clone(), 1.0)).unwrap();
    assert_eq!(got, 4.0);
}

#[test]
fn as_a_metamethod() {
    let mut e = engine();
    // `__index` and `__lt` as natives that ask a script function
    let src = "function look(k) return k .. '!' end
function less(a, b) return a.n < b.n end";
    e.eval(src).unwrap();
    e.register(
        "index",
        |cx: &mut Context, _t: Value, k: String| -> Result<(), ScriptError> {
            let look: Function = cx.global("look")?;
            Err(ScriptError::call_then(
                &look,
                vec![Value::from(k)],
                |_, r| Variadic(r),
            ))
        },
    );
    e.register(
        "lt",
        |cx: &mut Context, a: Value, b: Value| -> Result<(), ScriptError> {
            let less: Function = cx.global("less")?;
            Err(ScriptError::call_then(&less, vec![a, b], |_, r| {
                Variadic(r)
            }))
        },
    );
    let src = "local mt = { __index = index, __lt = lt }
local t = setmetatable({}, mt)
local a, b = setmetatable({ n = 1 }, mt), setmetatable({ n = 2 }, mt)
local x = t.hello
local y
if a < b then y = 'less' else y = 'not' end
local z = if b < a then 'less' else 'not'
return x, y, z";
    assert_eq!(e.eval(src).unwrap(), [s("hello!"), s("less"), s("not")]);
    // and the script functions behind them can yield
    e.eval(
        "function look(k) return k .. pause() end
function less(a, b) pause() return a.n < b.n end",
    )
    .unwrap();
    let src = "local mt = { __index = index, __lt = lt }
local t = setmetatable({}, mt)
local a, b = setmetatable({ n = 1 }, mt), setmetatable({ n = 2 }, mt)
local x = t.hello
local y = if a < b then 'less' else 'not'
return x, y";
    let got = run(&mut e, src, vec![vec![s("?")], vec![]]);
    assert_eq!(got, [s("hello?"), s("less")]);
}
