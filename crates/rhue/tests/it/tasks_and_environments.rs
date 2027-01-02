//! Milestone 19: embedding II. Natives that suspend scripts, tasks the host
//! drives, the `task` library, environments, and serde.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use rhue::{Context, Engine, Function, ScriptError, TaskState, Value, Variadic};

fn s(text: &str) -> Value {
    Value::String(text.into())
}

/// An engine whose `print` lines are collected.
fn engine() -> (Engine, Rc<RefCell<Vec<String>>>) {
    let mut e = Engine::new();
    let out: Rc<RefCell<Vec<String>>> = Rc::default();
    let o = out.clone();
    e.on_print(move |line| o.borrow_mut().push(line.to_string()));
    (e, out)
}

fn take(out: &Rc<RefCell<Vec<String>>>) -> Vec<String> {
    std::mem::take(&mut *out.borrow_mut())
}

// ─ Natives That Yield ────────────────────────────────────────────────────────

#[test]
fn natives_suspend_scripts() {
    let (mut e, out) = engine();
    // a native that asks the host something: the script stops there, and the
    // host's answer becomes the native's result
    e.register("ask", |question: String| -> Result<String, ScriptError> {
        Err(ScriptError::yield_with(vec![Value::String(
            question.into(),
        )]))
    });
    let mut t = e
        .spawn(
            "dialog.rhue",
            "local name = ask('name?')\nprint('hi ' .. name)\nlocal n = ask('age?')\nreturn name, n + 1",
        )
        .unwrap();
    assert_eq!(t.state(), TaskState::Suspended(vec![s("name?")]));
    e.resume(&mut t, vec![s("Aalto")]).unwrap();
    assert_eq!(take(&out), ["hi Aalto"]);
    assert_eq!(t.state(), TaskState::Suspended(vec![s("age?")]));
    e.resume(&mut t, vec![Value::Number(3.0)]).unwrap();
    assert_eq!(
        t.state(),
        TaskState::Finished(vec![s("Aalto"), Value::Number(4.0)])
    );
    assert!(t.is_finished());
    // resuming a finished task is an error
    let err = e.resume(&mut t, vec![]).unwrap_err();
    assert!(
        err.render(false).contains("dead coroutine"),
        "{}",
        err.render(false)
    );
}

#[test]
fn yields_reach_through_script_code_but_not_natives() {
    let (mut e, _) = engine();
    e.register("pause", || -> Result<(), ScriptError> {
        Err(ScriptError::yield_with(vec![]))
    });
    // through Lua functions, loops, metamethods and pcall: fine
    let src = "local log = {}
local mt = { __index = function(_, k) pause() return k .. '!' end }
local t = setmetatable({}, mt)
for i = 1, 2 do
  local ok, v = pcall(function() pause() return t.x end)
  table.insert(log, tostring(ok) .. ' ' .. v)
end
return table.concat(log, ', ')";
    let mut t = e.spawn("y.rhue", src).unwrap();
    let mut n = 0;
    while !t.is_finished() {
        e.resume(&mut t, vec![]).unwrap();
        n += 1;
    }
    assert_eq!(n, 4, "two pauses per iteration");
    assert_eq!(t.state(), TaskState::Finished(vec![s("true x!, true x!")]));
    // from the main thread, or through a native, it's the usual error
    let err = e.eval("pause()").unwrap_err();
    let m = &err.diagnostic().message;
    assert!(
        m.starts_with("attempt to yield from outside a coroutine"),
        "{m}"
    );
    let err = e
        .spawn(
            "n.rhue",
            "return table.sort({2, 1}, function(a, b) pause() return a < b end)",
        )
        .unwrap_err();
    assert!(err.to_string().contains("R-call boundary"), "{err}");
    // right inside pcall it's a plain call, so that one can (2.3)
    let mut t = e.spawn("p.rhue", "return pcall(pause)").unwrap();
    assert!(!t.is_finished());
    e.resume(&mut t, vec![s("done")]).unwrap();
    assert_eq!(
        t.state(),
        TaskState::Finished(vec![Value::Bool(true), s("done")])
    );
}

#[test]
fn tasks_report_errors() {
    let (mut e, _) = engine();
    let err = e.spawn("bad.rhue", "error('nope')").unwrap_err();
    assert!(err.render(false).contains("nope"));
    assert!(e.spawn("syntax.rhue", "local = 1").is_err());
    let f: rhue::Function = e
        .eval_as("return function(a, b) coroutine.yield(a + b) return a * b end")
        .unwrap();
    let mut t = e
        .spawn_function(&f, vec![Value::Number(3.0), Value::Number(4.0)])
        .unwrap();
    assert_eq!(t.state(), TaskState::Suspended(vec![Value::Number(7.0)]));
    e.resume(&mut t, vec![]).unwrap();
    assert_eq!(t.state(), TaskState::Finished(vec![Value::Number(12.0)]));
}

// ─ The Task Library ──────────────────────────────────────────────────────────

#[test]
fn task_wait_and_delay_follow_the_clock() {
    let (mut e, out) = engine();
    e.open_tasks();
    let t = e
        .spawn(
            "main.rhue",
            "print('start')
local waited = task.wait(1)
print('woke after ' .. waited)
task.delay(0.5, function(x) print('delayed ' .. x) end, 'arg')
task.wait()
print('next step')
return 'done'",
        )
        .unwrap();
    assert_eq!(take(&out), ["start"]);
    assert_eq!(e.pending_tasks(), 1);
    assert!(e.step(0.5).is_empty());
    assert!(take(&out).is_empty(), "not yet");
    // steps overshoot: wait reports the time that really passed
    e.step(0.75);
    assert_eq!(take(&out), ["woke after 1.25"]);
    // `task.wait()` waits for the next step, the delay for its time
    e.step(0.25);
    assert_eq!(take(&out), ["next step"]);
    assert!(t.is_finished());
    assert_eq!(t.state(), TaskState::Finished(vec![s("done")]));
    e.step(0.25);
    assert_eq!(take(&out), ["delayed arg"]);
    assert_eq!(e.pending_tasks(), 0);
    assert_eq!(e.task_clock(), 1.75);
}

#[test]
fn task_spawn_defer_and_cancel() {
    let (mut e, out) = engine();
    e.open_tasks();
    e.spawn(
        "main.rhue",
        "task.defer(print, 'deferred runs after this resumption')
local child = task.spawn(function(name)
  print('child ' .. name .. ' starts at once')
  task.wait(1)
  print('child wakes')
end, 'a')
print('back in main, child is ' .. coroutine.status(child))
local doomed = task.delay(1, print, 'never')
local sleeper = task.spawn(function() task.wait(1) print('never either') end)
task.cancel(doomed)
task.cancel(sleeper)
print(coroutine.status(sleeper))",
    )
    .unwrap();
    assert_eq!(
        take(&out),
        [
            "child a starts at once",
            "back in main, child is suspended",
            "dead",
            "deferred runs after this resumption",
        ]
    );
    e.step(1.0);
    assert_eq!(take(&out), ["child wakes"]);
    assert_eq!(e.pending_tasks(), 0);
}

#[test]
fn task_errors_dont_stop_other_tasks() {
    let (mut e, out) = engine();
    e.open_tasks();
    e.spawn(
        "main.rhue",
        "task.spawn(function() task.wait(1) error('first fails') end)
task.spawn(function() task.wait(1) print('second runs') end)
task.defer(function() error('deferred fails') end)",
    )
    .unwrap();
    let errors = e.step(1.0);
    assert_eq!(take(&out), ["second runs"]);
    let messages: Vec<String> = errors
        .iter()
        .map(|e| e.diagnostic().message.clone())
        .collect();
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert!(messages.iter().any(|m| m.contains("deferred fails")));
    assert!(messages.iter().any(|m| m.contains("first fails")));
    assert!(e.step(1.0).is_empty(), "reported once");
}

#[test]
fn task_library_edges() {
    let (mut e, _) = engine();
    assert!(e.eval("return task").unwrap()[0].is_nil(), "opt-in");
    assert!(e.step(1.0).is_empty(), "no scheduler: nothing to do");
    e.open_tasks();
    e.open_tasks();
    let err = e.eval("task.wait(1)").unwrap_err();
    assert!(err.diagnostic().message.contains("Engine::spawn"));
    let err = e.eval("task.spawn(42)").unwrap_err();
    assert!(
        err.diagnostic()
            .message
            .contains("function or thread expected, got number")
    );
    // a task that keeps deferring itself can't hang a step
    e.spawn(
        "loop.rhue",
        "local function again() task.defer(again) end\nagain()",
    )
    .unwrap();
    e.step(0.0);
    assert!(e.pending_tasks() > 0);
    // typed
    e.check("t.rhue", "--!strict\nlocal dt: number = task.wait(0.5)\nlocal th = task.spawn(function(n: number) end, 1)\ntask.cancel(th)").unwrap();
    assert!(
        e.check(
            "t.rhue",
            "--!strict\ntask.spawn(function(n: number) end, 'x')"
        )
        .is_err()
    );
    assert!(
        e.check("t.rhue", "--!strict\nlocal s: string = task.wait()")
            .is_err()
    );
}

// ─ Environments ──────────────────────────────────────────────────────────────

#[test]
fn environments_keep_globals_apart() {
    let (mut e, out) = engine();
    let a = e.create_environment();
    let b = e.create_environment();
    e.eval_in(
        &a,
        "name = 'A'\nfunction hello() print('hi from ' .. name) end",
    )
    .unwrap();
    e.eval_in(&b, "name = 'B'").unwrap();
    e.eval_in(&a, "hello()").unwrap();
    assert_eq!(take(&out), ["hi from A"]);
    // neither sees the other's, and the engine's own globals are untouched
    assert!(e.eval_in(&b, "return hello").unwrap()[0].is_nil());
    assert!(e.global("name").is_nil());
    // functions keep their environment wherever they're called from
    let hello = e.eval_in(&a, "return hello").unwrap().remove(0);
    e.context().set(b.globals(), "borrowed", hello).unwrap();
    e.eval_in(&b, "borrowed()").unwrap();
    assert_eq!(take(&out), ["hi from A"]);
    // the shared library and host globals are visible, shadowing stays local
    e.set_global("version", 7.0);
    let v = e
        .eval_in(
            &a,
            "local v = version\nprint = function() end\nreturn v, math.max(1, 2)",
        )
        .unwrap();
    assert_eq!(v, [Value::Number(7.0), Value::Number(2.0)]);
    e.eval("print('the real print')").unwrap();
    assert_eq!(take(&out), ["the real print"]);
    // the host can read and seed an environment's globals
    let mut cx = e.context();
    assert_eq!(cx.get::<String>(a.globals(), "name").unwrap(), "A");
    cx.set(b.globals(), "seed", 41.0).unwrap();
    assert_eq!(
        e.eval_in(&b, "return seed + 1").unwrap(),
        [Value::Number(42.0)]
    );
}

#[test]
fn environments_are_type_checked_separately() {
    let (mut e, _) = engine();
    let a = e.create_environment();
    let b = e.create_environment();
    e.eval_in(
        &a,
        "--!strict\nlimit = 10\nfunction double(n: number): number return n * 2 end",
    )
    .unwrap();
    // its own environment knows them...
    e.eval_in(&a, "--!strict\nlocal x: number = double(limit)")
        .unwrap();
    let err = e
        .eval_in(&a, "--!strict\nlocal s: string = double(1)")
        .unwrap_err();
    assert!(
        err.render(false)
            .contains("could not be converted into 'string'")
    );
    // ...others don't
    let err = e.eval_in(&b, "--!strict\nprint(double(1))").unwrap_err();
    assert_eq!(err.diagnostic().message, "Unknown global 'double'");
    let err = e.eval("--!strict\nprint(limit)").unwrap_err();
    assert_eq!(err.diagnostic().message, "Unknown global 'limit'");
    // and engine globals defined later are still seen everywhere
    e.eval("--!strict\nshared = 'x'").unwrap();
    e.eval_in(&b, "--!strict\nlocal s: string = shared")
        .unwrap();
}

#[test]
fn environments_with_tasks_and_frozen_tables() {
    let (mut e, out) = engine();
    e.open_tasks();
    let sandbox = e.create_environment();
    e.spawn_in(
        &sandbox,
        "bot.rhue",
        "count = 0\nwhile true do count += 1 task.wait(1) end",
    )
    .unwrap();
    for _ in 0..3 {
        e.step(1.0);
    }
    assert_eq!(
        e.context().get::<f64>(sandbox.globals(), "count").unwrap(),
        4.0
    );
    assert!(e.global("count").is_nil());
    // a frozen environment table makes its globals read-only
    let locked = e.create_environment();
    e.context().set(locked.globals(), "x", 1.0).unwrap();
    e.set_global("lock", locked.globals().clone());
    e.eval("table.freeze(lock)").unwrap();
    let err = e.eval_in(&locked, "x = 2").unwrap_err();
    assert_eq!(
        err.diagnostic().message,
        "attempt to modify a readonly table"
    );
    assert_eq!(
        e.eval_in(&locked, "return x").unwrap(),
        [Value::Number(1.0)]
    );
    let _ = take(&out);
}

#[test]
fn environment_globals_survive_collection() {
    let (mut e, _) = engine();
    e.set_gc_stress(true);
    let env = e.create_environment();
    e.eval_in(&env, "data = { 1, 2, 3 }\nfunction sum() local s = 0 for _, v in data do s += v end return s end").unwrap();
    let f: rhue::Function = e
        .eval_in(&env, "return sum")
        .unwrap()
        .remove(0)
        .try_into_function();
    drop(env);
    e.gc();
    // the function still reaches its environment
    assert_eq!(e.call::<f64>(&f, ()).unwrap(), 6.0);
}

trait IntoFunction {
    fn try_into_function(self) -> rhue::Function;
}

impl IntoFunction for Value {
    fn try_into_function(self) -> rhue::Function {
        match self {
            Value::Function(f) => f,
            other => panic!("not a function: {other:?}"),
        }
    }
}

// ─ serde ─────────────────────────────────────────────────────────────────────

#[cfg(feature = "serde")]
mod serde_tests {
    use super::*;
    use serde::{Deserialize, Serialize};

    #[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
    enum Shape {
        Dot,
        Circle(f64),
        Rect { w: f64, h: f64 },
        Pair(u8, u8),
    }

    #[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
    struct Scene {
        name: String,
        layers: u32,
        visible: bool,
        offset: (i32, i32),
        shapes: Vec<Shape>,
        tags: std::collections::BTreeMap<String, i64>,
        note: Option<String>,
        #[serde(with = "bytes")]
        data: Vec<u8>,
    }

    /// `Vec<u8>` as bytes (a buffer), like `serde_bytes`.
    mod bytes {
        pub fn serialize<S: serde::Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
            s.serialize_bytes(v)
        }
        pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
            struct V;
            impl serde::de::Visitor<'_> for V {
                type Value = Vec<u8>;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("bytes")
                }
                fn visit_bytes<E>(self, v: &[u8]) -> Result<Vec<u8>, E> {
                    Ok(v.to_vec())
                }
                fn visit_byte_buf<E>(self, v: Vec<u8>) -> Result<Vec<u8>, E> {
                    Ok(v)
                }
            }
            d.deserialize_bytes(V)
        }
    }

    fn scene() -> Scene {
        Scene {
            name: "intro".into(),
            layers: 3,
            visible: true,
            offset: (-4, 9),
            shapes: vec![
                Shape::Dot,
                Shape::Circle(1.5),
                Shape::Rect { w: 2.0, h: 3.0 },
                Shape::Pair(1, 2),
            ],
            tags: [("a".to_string(), 1), ("b".to_string(), -2)].into(),
            note: None,
            data: vec![0, 255, 7],
        }
    }

    #[test]
    fn rust_values_round_trip() {
        let mut e = Engine::new();
        let mut cx = e.context();
        let v = rhue::serde::to_value(&mut cx, &scene()).unwrap();
        let back: Scene = rhue::serde::from_value(&mut cx, v).unwrap();
        assert_eq!(back, scene());
    }

    #[test]
    fn scripts_see_plain_tables() {
        let mut e = Engine::new();
        let v = rhue::serde::to_value(&mut e.context(), &scene()).unwrap();
        e.set_global("scene", v);
        let out: String = e
            .eval_as(
                "local s = scene
local kinds = {}
for _, shape in s.shapes do
  table.insert(kinds, if type(shape) == 'string' then shape else next(shape))
end
return `{s.name} {s.layers} {s.offset[1]},{s.offset[2]} {table.concat(kinds, '/')} `
  .. `{s.shapes[3].Rect.h} {s.tags.b} {tostring(s.note)} {buffer.readu8(s.data, 1)}`",
            )
            .unwrap();
        assert_eq!(out, "intro 3 -4,9 Dot/Circle/Rect/Pair 3 -2 nil 255");
        // and script-made tables read back
        e.eval(
            "scene.layers += 1\nscene.note = 'edited'\ntable.insert(scene.shapes, { Circle = 9 })",
        )
        .unwrap();
        let v = e.global("scene");
        let back: Scene = rhue::serde::from_value(&mut e.context(), v).unwrap();
        assert_eq!(back.layers, 4);
        assert_eq!(back.note.as_deref(), Some("edited"));
        assert_eq!(back.shapes.last(), Some(&Shape::Circle(9.0)));
    }

    #[test]
    fn mismatches_are_errors() {
        let mut e = Engine::new();
        let mut from = |src: &str| -> Result<Scene, rhue::serde::Error> {
            let v = e.eval(src).unwrap().remove(0);
            rhue::serde::from_value(&mut e.context(), v)
        };
        let err = from("return { name = 1 }").unwrap_err();
        assert!(err.to_string().contains("expected a string"), "{err}");
        let err = from("return 'x'").unwrap_err();
        assert!(err.to_string().contains("expected a table"), "{err}");
        let mut e = Engine::new();
        let v = e.eval("return 1.5").unwrap().remove(0);
        assert!(rhue::serde::from_value::<u32>(&mut e.context(), v).is_err());
        let v = e.eval("return -1").unwrap().remove(0);
        assert!(rhue::serde::from_value::<u8>(&mut e.context(), v).is_err());
        let v = e.eval("return print").unwrap().remove(0);
        let err = rhue::serde::from_value::<String>(&mut e.context(), v).unwrap_err();
        assert!(err.to_string().contains("function"), "{err}");
        // maps with keys that aren't 1..n read as maps, not sequences
        let v = e.eval("return { [1] = 'a', [3] = 'c' }").unwrap().remove(0);
        let m: std::collections::BTreeMap<u32, String> =
            rhue::serde::from_value(&mut e.context(), v).unwrap();
        assert_eq!(m.len(), 2);
        // a natives' conversion error becomes a script error
        e.register(
            "parse",
            |cx: &mut rhue::Context<'_>, v: Value| -> Result<u32, ScriptError> {
                Ok(rhue::serde::from_value::<u32>(cx, v)?)
            },
        );
        let err = e.eval("parse('x')").unwrap_err();
        assert!(
            err.diagnostic().message.contains("invalid type"),
            "{}",
            err.diagnostic().message
        );
    }
}

// ─ Host Data on Threads and Environments ─────────────────────────────────────

#[test]
fn threads_work_as_map_keys() {
    use std::collections::HashMap;
    let names: Rc<RefCell<HashMap<rhue::Thread, String>>> = Rc::default();
    let mut e = Engine::new();
    let seen = names.clone();
    e.register("whoami", move |cx: &mut rhue::Context<'_>| -> String {
        let me = cx.current_thread().expect("a task");
        seen.borrow().get(&me).cloned().unwrap_or_default()
    });
    e.register("pause", || -> Result<(), ScriptError> {
        Err(ScriptError::yield_with(vec![]))
    });
    let mut tasks = Vec::new();
    for name in ["alice", "bob"] {
        let t = e.spawn("t.rhue", "pause() return whoami()").unwrap();
        names
            .borrow_mut()
            .insert(t.thread().clone(), name.to_string());
        tasks.push(t);
    }
    for t in &mut tasks {
        e.resume(t, vec![]).unwrap();
    }
    assert_eq!(tasks[0].state(), TaskState::Finished(vec![s("alice")]));
    assert_eq!(tasks[1].state(), TaskState::Finished(vec![s("bob")]));
}

#[test]
fn a_thread_carries_host_data() {
    let mut e = Engine::new();
    e.register("whoami", |cx: &mut rhue::Context<'_>| -> String {
        let Some(me) = cx.current_thread() else {
            return "main".into();
        };
        match cx.thread_data::<String>(&me) {
            Some(name) => name.to_string(),
            None => "nobody".into(),
        }
    });
    e.register("pause", || -> Result<(), ScriptError> {
        Err(ScriptError::yield_with(vec![]))
    });
    let mut t = e
        .spawn(
            "t.rhue",
            "pause() local a = whoami() pause() return a, whoami()",
        )
        .unwrap();
    e.context().set_thread_data(t.thread(), "alice".to_string());
    e.resume(&mut t, vec![]).unwrap();
    // the wrong type reads as nothing
    e.context().set_thread_data(t.thread(), 7_u32);
    e.resume(&mut t, vec![]).unwrap();
    assert_eq!(
        t.state(),
        TaskState::Finished(vec![s("alice"), s("nobody")])
    );
    assert_eq!(e.eval("return whoami()").unwrap(), [s("main")]);
}

#[test]
fn a_native_knows_its_callers_environment() {
    let mut e = Engine::new();
    e.register("owner", |cx: &mut rhue::Context<'_>| -> String {
        match cx.caller_environment() {
            Some(env) => env
                .data::<String>()
                .map_or("unnamed".into(), |n| n.to_string()),
            None => "engine".into(),
        }
    });
    let a = e.create_environment();
    let b = e.create_environment();
    a.set_data("plugin A".to_string());
    b.set_data("plugin B".to_string());
    assert_eq!(e.eval_in(&a, "return owner()").unwrap(), [s("plugin A")]);
    assert_eq!(e.eval_in(&b, "return owner()").unwrap(), [s("plugin B")]);
    assert_eq!(e.eval("return owner()").unwrap(), [s("engine")]);
    // a function keeps the environment it was defined in, wherever it's called
    e.eval_in(&a, "function report() return owner() end")
        .unwrap();
    let report = e.context().get::<Value>(a.globals(), "report").unwrap();
    e.context().set(b.globals(), "report", report).unwrap();
    assert_eq!(e.eval_in(&b, "return report()").unwrap(), [s("plugin A")]);
    // one with no data still gets found
    let c = e.create_environment();
    assert_eq!(e.eval_in(&c, "return owner()").unwrap(), [s("unnamed")]);
    assert!(a != b && a == a.clone());
}

#[test]
fn a_native_run_as_a_coroutine_knows_who_made_it() {
    let mut e = Engine::new();
    e.open_tasks();
    let seen: Rc<RefCell<Vec<Option<String>>>> = Rc::default();
    let log = seen.clone();
    e.register("owner", move |cx: &mut Context<'_>| {
        let env = cx.caller_environment();
        log.borrow_mut().push(
            env.and_then(|env| env.data::<String>())
                .map(|n| n.to_string()),
        );
    });
    e.register("run", |cx: &mut Context<'_>, f: Function| {
        let t = cx.create_thread(&f);
        cx.resume::<Value>(&t, ()).map(drop)
    });
    e.eval("shared = {}").unwrap();
    let (a, b) = (e.create_environment(), e.create_environment());
    a.set_data("a".to_string());
    b.set_data("b".to_string());
    for src in [
        "owner()",
        "pcall(owner)",
        "coroutine.wrap(owner)()",
        "coroutine.resume(coroutine.create(owner))",
        "coroutine.wrap(coroutine.wrap(owner))()",
        "coroutine.wrap(pcall)(owner)",
        "coroutine.wrap(coroutine.wrap)(owner)()",
        "coroutine.wrap(function() coroutine.wrap(owner)() end)()",
        "task.spawn(owner)",
        "task.defer(owner)",
        "task.delay(0, owner)",
        "task.defer(task.defer, owner)",
        "task.defer(pcall, owner)",
        "run(owner)",
    ] {
        // once with a script on the main thread, once with the host resuming
        e.eval_in(&a, src).unwrap();
        e.step(0.1);
        e.spawn_in(&a, "a", src).unwrap();
        e.step(0.1);
        assert_eq!(seen.take(), vec![Some("a".to_string()); 2], "{src}");
        e.eval(src).unwrap();
        e.step(0.1);
        assert_eq!(seen.take(), [None], "{src}");
    }

    // whoever made it, not whoever runs it
    let held = "shared.f = coroutine.wrap(owner) shared.co = coroutine.create(owner)";
    let run = "shared.f() coroutine.resume(shared.co)";
    e.eval_in(&a, held).unwrap();
    e.eval_in(&b, run).unwrap();
    e.eval_in(&a, held).unwrap();
    e.eval(run).unwrap();
    assert_eq!(seen.take(), vec![Some("a".to_string()); 4]);

    // it keeps the environment around until it's run
    for incremental in [false, true] {
        e.set_incremental_gc(incremental);
        let gone = e.create_environment();
        gone.set_data("gone".to_string());
        e.eval_in(&gone, held).unwrap();
        drop(gone);
        e.gc();
        e.gc();
        e.eval(run).unwrap();
        assert_eq!(seen.take(), vec![Some("gone".to_string()); 2]);
    }
}

/// `owner()` gives what's hung on the caller's environment.
fn with_owner(e: &mut Engine) {
    e.register("owner", |cx: &mut rhue::Context<'_>| -> Option<String> {
        let data = cx.caller_environment()?.data::<Owner>()?;
        Some(data.name.clone())
    });
}

/// Says when it's dropped, and lets go of a value it holds then.
struct Owner {
    name: String,
    gone: Rc<Cell<bool>>,
    _holds: Option<Value>,
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.gone.set(true);
    }
}

#[test]
fn environment_data_outlives_the_handle() {
    let mut e = waiter();
    with_owner(&mut e);
    e.eval("shared = {}").unwrap();
    let gone = Rc::new(Cell::new(false));
    let env = e.create_environment();
    env.set_data(Owner {
        name: "Door".into(),
        gone: gone.clone(),
        _holds: None,
    });
    // a handler, and a script that's still waiting
    let mut task = e
        .spawn_in(
            &env,
            "Door",
            "shared.f = function() return owner() end\npause()\nreturn owner()",
        )
        .unwrap();
    drop(env);
    e.gc();
    // making more doesn't sweep it out either
    let other = e.create_environment();
    assert_eq!(e.eval("return shared.f()").unwrap(), [s("Door")]);
    assert_eq!(e.eval_in(&other, "return owner()").unwrap(), [Value::Nil]);
    e.resume(&mut task, vec![]).unwrap();
    assert_eq!(task.state(), TaskState::Finished(vec![s("Door")]));

    // the same environment as before, going by a handle from a native
    let found = Rc::new(RefCell::new(Vec::new()));
    let log = found.clone();
    e.register("look", move |cx: &mut rhue::Context<'_>| {
        log.borrow_mut().extend(cx.caller_environment());
    });
    e.eval_in(&other, "shared.g = function() look() end")
        .unwrap();
    drop(other);
    e.eval("shared.g() shared.g()").unwrap();
    assert!(found.borrow()[0] == found.borrow()[1]);
    assert!(!gone.get());
}

#[test]
fn environment_data_goes_once_nothing_uses_it() {
    for incremental in [false, true] {
        let mut e = Engine::new();
        with_owner(&mut e);
        e.set_incremental_gc(incremental);
        e.eval("shared = {}").unwrap();
        e.gc();
        let before = e.heap_stats().tables;
        let gone = Rc::new(Cell::new(false));
        let env = e.create_environment();
        // its own handle to something of the engine's goes while collecting
        let held = e.eval("return {}").unwrap().remove(0);
        env.set_data(Owner {
            name: "Door".into(),
            gone: gone.clone(),
            _holds: Some(held),
        });
        e.eval_in(&env, "shared.f = function() return owner() end")
            .unwrap();
        let collect = |e: &mut Engine| {
            if incremental {
                while !e.gc_step(1) {}
                while !e.gc_step(1) {}
            } else {
                e.gc();
            }
        };
        drop(env);
        collect(&mut e);
        assert!(!gone.get());
        assert_eq!(e.eval("return shared.f()").unwrap(), [s("Door")]);
        e.eval("shared.f = nil").unwrap();
        collect(&mut e);
        assert!(gone.get());
        // and what it held after that
        collect(&mut e);
        assert_eq!(e.heap_stats().tables, before);
    }
}

#[test]
fn replacing_environment_data_drops_the_old_right_away() {
    let mut e = Engine::new();
    let gone = Rc::new(Cell::new(false));
    let env = e.create_environment();
    env.set_data(Owner {
        name: "Door".into(),
        gone: gone.clone(),
        _holds: None,
    });
    env.set_data(());
    assert!(gone.get());
}

// ─ One Chunk, Many Tasks ─────────────────────────────────────────────────────

fn waiter() -> Engine {
    let mut e = Engine::new();
    e.register("pause", || -> Result<(), ScriptError> {
        Err(ScriptError::yield_with(vec![]))
    });
    e
}

#[test]
fn one_chunk_spawns_in_many_environments() {
    let mut e = waiter();
    let envs: Vec<_> = (0..3).map(|_| e.create_environment()).collect();
    for (i, env) in envs.iter().enumerate() {
        e.context()
            .set(env.globals(), "script", Value::from(format!("script {i}")))
            .unwrap();
    }
    // compiled once, against the first environment
    let chunk = e
        .compile_in(
            &envs[0],
            "per.rhue",
            "seen = script pause() return seen .. ' done'",
        )
        .unwrap();
    let mut tasks: Vec<_> = envs
        .iter()
        .map(|env| e.spawn_chunk_in(env, &chunk).unwrap())
        .collect();
    for t in &mut tasks {
        assert!(!t.is_finished());
        e.resume(t, vec![]).unwrap();
    }
    let done: Vec<_> = tasks.iter().map(|t| t.state()).collect();
    assert_eq!(
        done,
        (0..3)
            .map(|i| TaskState::Finished(vec![Value::from(format!("script {i} done"))]))
            .collect::<Vec<_>>()
    );
    // each kept its own `seen`, and none of them leaked into the engine
    for (i, env) in envs.iter().enumerate() {
        let seen: Value = e.context().get(env.globals(), "seen").unwrap();
        assert_eq!(seen, Value::from(format!("script {i}")));
    }
    assert_eq!(e.global("seen"), Value::Nil);
}

#[test]
fn spawn_chunk_runs_on_the_engine_globals() {
    let mut e = waiter();
    let chunk = e
        .compile(
            "count.rhue",
            "count = (count or 0) + 1 pause() return count",
        )
        .unwrap();
    let mut a = e.spawn_chunk(&chunk).unwrap();
    let mut b = e.spawn_chunk(&chunk).unwrap();
    e.resume(&mut a, vec![]).unwrap();
    e.resume(&mut b, vec![]).unwrap();
    // two tasks, one set of globals
    assert_eq!(a.state(), TaskState::Finished(vec![Value::Number(2.0)]));
    assert_eq!(b.state(), TaskState::Finished(vec![Value::Number(2.0)]));
    // and a chunk loaded from bytes works the same
    let bytes = e.compile_to_bytes("b.rhue", "return 'from bytes'").unwrap();
    let loaded = e.load(&bytes).unwrap();
    let t = e.spawn_chunk(&loaded).unwrap();
    assert_eq!(
        t.state(),
        TaskState::Finished(vec![Value::from("from bytes")])
    );
}

// ─ Compiling From Natives ────────────────────────────────────────────────────

/// A `require` the way a host would write its own: every module gets an
/// environment with its own `script`, runs once, and can pause.
fn requirer(modules: &'static [(&'static str, &'static str)]) -> Engine {
    let mut e = waiter();
    let cache: Rc<RefCell<Vec<(String, Value)>>> = Rc::default();
    e.register(
        "require",
        move |cx: &mut Context<'_>, name: String| -> Result<Value, ScriptError> {
            if let Some((_, v)) = cache.borrow().iter().find(|(n, _)| *n == name) {
                return Ok(v.clone());
            }
            let source = modules
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, s)| *s)
                .ok_or_else(|| ScriptError::new(format!("no module '{name}'")))?;
            let env = cx.create_environment();
            cx.set(env.globals(), "script", name.as_str())?;
            let chunk = cx
                .compile_in(&env, &name, source)
                .map_err(|e| ScriptError::new(format!("{}: {e}", e.location())))?;
            let module = cx.load_in(&env, &chunk)?;
            let cache = cache.clone();
            Err(ScriptError::call_then(&module, vec![], move |_, r| {
                let v = r.into_iter().next().unwrap_or(Value::Nil);
                cache.borrow_mut().push((name, v.clone()));
                v
            }))
        },
    );
    e
}

#[test]
fn a_native_can_compile_and_load_a_module() {
    let mut e = requirer(&[
        (
            "gun",
            "runs = (runs or 0) + 1 return { name = script, runs = runs, bag = require('bag') }",
        ),
        ("bag", "return script"),
    ]);
    // each module sees its own `script`, and runs once
    assert_eq!(
        e.eval("local g = require('gun') return g.name, g.bag, g == require('gun'), g.runs")
            .unwrap(),
        [s("gun"), s("bag"), Value::Bool(true), Value::Number(1.0)]
    );
    // nothing a module sets leaks out
    assert_eq!(
        e.eval("return script, runs").unwrap(),
        [Value::Nil, Value::Nil]
    );
}

#[test]
fn a_module_loaded_by_a_native_can_pause() {
    let mut e = requirer(&[("slow", "pause() return script .. ' done'")]);
    let mut t = e.spawn("main.rhue", "return require('slow')").unwrap();
    assert!(!t.is_finished());
    e.gc();
    e.resume(&mut t, vec![]).unwrap();
    assert_eq!(t.state(), TaskState::Finished(vec![s("slow done")]));
}

#[test]
fn a_native_sees_why_a_module_didnt_compile() {
    let mut e = requirer(&[
        ("syntax", "local x = 1\nlocal = 2"),
        ("types", "--!strict\nlocal n: number = 'no'\nreturn n"),
        ("boom", "error('boom')"),
    ]);
    let mut fails = |name: &str| -> String {
        let src = format!("local ok, err = pcall(require, '{name}') assert(not ok) return err");
        e.eval_as(&src).unwrap()
    };
    assert!(fails("syntax").contains("syntax:2: "));
    assert!(fails("types").contains("types:2: "));
    assert!(fails("boom").contains("boom:1: boom"));
    // and the engine's fine after
    assert_eq!(e.eval("return 1 + 1").unwrap(), [Value::Number(2.0)]);
}

#[test]
fn load_in_runs_nothing_until_its_called() {
    let mut e = Engine::new();
    let mut cx = e.context();
    let (a, b) = (cx.create_environment(), cx.create_environment());
    let chunk = cx
        .compile_in(&a, "count.rhue", "n = (n or 0) + ... return n")
        .unwrap();
    let f = cx.load_in(&a, &chunk).unwrap();
    let g = cx.load_in(&b, &chunk).unwrap();
    assert_eq!(cx.get::<Value>(a.globals(), "n").unwrap(), Value::Nil);
    // the arguments are the chunk's `...`, and the globals are per environment
    assert_eq!(cx.call::<f64>(&f, 2.0).unwrap(), 2.0);
    assert_eq!(cx.call::<f64>(&f, 3.0).unwrap(), 5.0);
    assert_eq!(cx.call::<f64>(&g, 1.0).unwrap(), 1.0);
}

#[test]
fn compile_in_from_a_native_checks_against_the_environment() {
    let mut e = Engine::new();
    let mut cx = e.context();
    let (a, b) = (cx.create_environment(), cx.create_environment());
    cx.compile_in(
        &a,
        "def.rhue",
        "--!strict\nfunction twice(x: number): number return x * 2 end",
    )
    .unwrap();
    let bad = "--!strict\nlocal s: string = twice(1)";
    let err = cx.compile_in(&a, "use.rhue", bad).unwrap_err();
    assert_eq!(err.kind, rhue::ErrorKind::Type);
    assert_eq!(err.location(), "use.rhue:2");
    // `twice` is only a's
    let err = cx.compile_in(&b, "use.rhue", bad).unwrap_err();
    assert!(err.to_string().contains("twice"), "{err}");
}

#[test]
fn a_native_can_declare_a_type_for_what_it_compiles() {
    let mut e = Engine::new();
    e.declare("script", "{ Name: string }?").unwrap();
    e.register(
        "load",
        |cx: &mut Context<'_>, declare: bool| -> Result<Value, ScriptError> {
            let fail = |e: rhue::Error| ScriptError::new(format!("{}: {e}", e.location()));
            let env = cx.create_environment();
            let script = cx.new_table();
            cx.set(&script, "Name", "gun")?;
            cx.set(env.globals(), "script", script)?;
            if declare {
                cx.declare("script", "{ Name: string }").map_err(fail)?;
            }
            let src = "--!strict\nlocal name: string = script.Name\nreturn name";
            let chunk = cx.compile_in(&env, "gun", src);
            cx.declare("script", "{ Name: string }?").map_err(fail)?;
            let module = cx.load_in(&env, &chunk.map_err(fail)?)?;
            cx.call(&module, ())
        },
    );
    let err = e.eval("return load(false)").unwrap_err();
    assert!(err.to_string().contains("gun:2: "), "{err}");
    assert!(err.to_string().contains("could be nil"), "{err}");
    assert_eq!(e.eval("return load(true)").unwrap(), [s("gun")]);
    // put back, so everything else still sees the old type
    assert_eq!(e.global_type("script").unwrap(), "{ Name: string }?");
    let err = e.context().declare("script", "{ Name: ").unwrap_err();
    assert_eq!(err.kind, rhue::ErrorKind::Syntax);
}

#[test]
fn script_errors_have_a_traceback() {
    let frames = |e: &ScriptError| -> Vec<(String, String, u32)> {
        e.traceback()
            .into_iter()
            .map(|f| (f.function, f.source, f.line))
            .collect()
    };
    let at = |f: &str, line: u32| (f.to_string(), "a.rhue".to_string(), line);
    let mut e = Engine::new();
    // the same frames a task's `Error` has
    let src = "local function boom()\n  local t = nil\n  return t.x\nend\nlocal function outer() boom() end\nouter()";
    let want = [at("boom", 3), at("outer", 5), at("<main>", 6)];
    let spawned: Vec<_> = (e.spawn("a.rhue", src).err().unwrap().traceback().iter())
        .map(|f| (f.function.clone(), f.source.clone(), f.line))
        .collect();
    assert_eq!(spawned, want);
    let mut failing = |src: &str, error: Option<&str>| -> ScriptError {
        let env = e.create_environment();
        let chunk = e.compile_in(&env, "a.rhue", src).unwrap();
        let mut cx = e.context();
        let body = cx.load_in(&env, &chunk).unwrap();
        let t = cx.create_thread(&body);
        match cx.resume::<Variadic<Value>>(&t, ()) {
            Err(e) => e,
            Ok(_) => match error {
                Some(m) => cx.resume_error::<Variadic<Value>>(&t, m),
                None => cx.resume::<Variadic<Value>>(&t, ()),
            }
            .unwrap_err(),
        }
    };
    assert_eq!(frames(&failing(src, None)), want);
    // after a pause too
    let later = src.replace("local t = nil", "local t = coroutine.yield()");
    assert_eq!(frames(&failing(&later, None)), want);
    // raised at the call it's waiting in
    let waiting = "local function wait()\n  coroutine.yield()\nend\nwait()";
    let err = failing(waiting, Some("no"));
    assert_eq!(err.message(), "no");
    assert_eq!(frames(&err), [at("wait", 2), at("<main>", 4)]);
    // `error('no')` keeps its message, the place is in the traceback
    let err = failing("error('no')", None);
    assert_eq!(
        (err.message().as_str(), frames(&err)),
        ("no", vec![at("<main>", 1)])
    );
    // an error value that isn't a string
    assert_eq!(frames(&failing("error({})", None)), [at("<main>", 1)]);

    // `call` has it, and passing it on through a native keeps it
    e.register("invoke", |cx: &mut Context<'_>, f: Function| {
        let err = cx.call::<Variadic<Value>>(&f, ()).unwrap_err();
        assert_eq!(err.traceback()[0].line, 2);
        Err::<(), _>(err)
    });
    let err = e
        .eval_named("a.rhue", "invoke(function()\n  error('no')\nend)")
        .unwrap_err();
    assert_eq!(err.traceback()[0].line, 2);
    // nobody's thrown these
    assert!(ScriptError::new("x").traceback().is_empty());
    assert!(ScriptError::raise(Value::Nil).traceback().is_empty());
}

#[test]
fn an_environment_names_what_runs_in_it() {
    let (mut e, out) = engine();
    let src = "local function boom() error('no') end
function handler() boom() end
function tail() return boom() end
print(debug.info(1, 's'), debug.info(boom, 's'), select(2, pcall(boom)))
print((string.match(debug.traceback(), '%((.-):')))
coroutine.yield()
boom()";
    let chunk = e.compile("Door", src).unwrap();
    let mut doors = Vec::new();
    for name in ["Door1", "Door2"] {
        let env = e.create_environment();
        assert_eq!(env.name(), None);
        env.set_name(name);
        assert_eq!(env.name().as_deref(), Some(name));
        let task = e.spawn_chunk_in(&env, &chunk).unwrap();
        doors.push((name, env, task));
    }
    assert_eq!(
        *out.borrow(),
        [
            "Door1\tDoor1\tDoor1:1: no",
            "Door1",
            "Door2\tDoor2\tDoor2:1: no",
            "Door2"
        ]
    );
    let sources = |frames: &[rhue::StackFrame]| -> Vec<(String, u32)> {
        frames.iter().map(|f| (f.source.clone(), f.line)).collect()
    };
    for (name, env, mut task) in doors {
        let at = |line: u32| (name.to_string(), line);
        // after a pause
        let err = e.resume(&mut task, vec![]).unwrap_err();
        assert_eq!(sources(err.traceback()), [at(1), at(7)]);
        assert_eq!(
            (err.source_name(), err.location()),
            (name, format!("{name}:1"))
        );
        // a function it made, called by the host, with a tail call in between
        for (f, line) in [("handler", 2), ("tail", 3)] {
            let mut cx = e.context();
            let f: Function = cx.get(env.globals(), f).unwrap();
            let err = cx.call::<Variadic<Value>>(&f, ()).unwrap_err();
            assert_eq!(sources(&err.traceback()), [at(1), at(line)]);
        }
        // called from code outside it, each frame has its own
        let mut cx = e.context();
        let f: Function = cx.get(env.globals(), "handler").unwrap();
        cx.set_global("handler", f);
        let err = e.eval_named("main", "handler()").unwrap_err();
        assert_eq!(
            sources(err.traceback()),
            [at(1), at(2), ("main".to_string(), 1)]
        );
    }
    // without a name it's the chunk's
    let env = e.create_environment();
    let mut task = e.spawn_chunk_in(&env, &chunk).unwrap();
    let err = e.resume(&mut task, vec![]).unwrap_err();
    assert_eq!(err.traceback()[0].source, "Door");
}

#[test]
fn an_environments_name_outlives_the_handle_and_can_change() {
    let mut e = Engine::new();
    let chunk = e
        .compile("Door", "shared.f = function() error('no') end")
        .unwrap();
    e.eval("shared = {}").unwrap();
    let env = e.create_environment();
    env.set_name("Old");
    e.run_in(&env, &chunk).unwrap();
    let blamed = |e: &mut Engine| {
        let err = e.eval_named("main", "shared.f()").unwrap_err();
        err.traceback()[0].source.clone()
    };
    assert_eq!(blamed(&mut e), "Old");
    env.set_name("New");
    assert_eq!(blamed(&mut e), "New");
    // a debug hook sees the same name
    let seen: Rc<RefCell<Vec<String>>> = Rc::default();
    let log = seen.clone();
    e.set_debug_hook(rhue::HookMask::new().call(true), move |d, _| {
        log.borrow_mut().push(d.frame(0).unwrap().source);
        Ok(())
    });
    blamed(&mut e);
    e.clear_debug_hook();
    assert_eq!(seen.borrow().last().unwrap(), "New");
    // only the script's function holds it now
    drop(env);
    for _ in 0..3 {
        e.gc();
    }
    assert_eq!(blamed(&mut e), "New");
    // and a table that gets its slot once it's gone doesn't get the name
    e.eval("shared.f = nil").unwrap();
    e.gc();
    for _ in 0..8 {
        let env = e.create_environment();
        e.run_in(&env, &chunk).unwrap();
        assert_eq!(blamed(&mut e), "Door");
    }
}

const THREE: &str = "return math.random(1, 1e9), math.random(1, 1e9), math.random(1, 1e9)";

#[test]
fn environments_have_their_own_random_numbers() {
    let mut e = Engine::new();
    let [a, b, same_a, same_b] = {
        let mut made = || {
            e.eval("math.randomseed(5)").unwrap();
            [e.create_environment(), e.create_environment()]
        };
        let ([a, b], [c, d]) = (made(), made());
        [a, b, c, d]
    };
    let engines = e.eval(THREE).unwrap();
    // different from each other and the engine's, the same again for the same seed
    let first = e.eval_in(&a, THREE).unwrap();
    let second = e.eval_in(&b, THREE).unwrap();
    assert_ne!(first, second);
    assert_ne!(first, engines);
    assert_eq!(e.eval_in(&same_a, THREE).unwrap(), first);
    assert_eq!(e.eval_in(&same_b, THREE).unwrap(), second);
    // a seed means the same thing everywhere
    let mut seeded = |env: Option<&rhue::Environment>| {
        let src = format!("math.randomseed(9) {THREE}");
        match env {
            Some(env) => e.eval_in(env, &src).unwrap(),
            None => e.eval(&src).unwrap(),
        }
    };
    let nine = seeded(None);
    assert_eq!(seeded(Some(&a)), nine);
    assert_eq!(seeded(Some(&b)), nine);
}

#[test]
fn seeding_one_environment_leaves_the_rest_alone() {
    let run = |attack: Option<&str>| {
        let mut e = Engine::new();
        e.open_tasks();
        let held: Rc<RefCell<Vec<Function>>> = Rc::default();
        let h = held.clone();
        e.register("later", move |f: Function| h.borrow_mut().push(f));
        e.register(
            "now",
            |cx: &mut Context<'_>, f: Function, n: f64| -> Result<(), ScriptError> {
                cx.call(&f, n)
            },
        );
        let (bad, good) = (e.create_environment(), e.create_environment());
        e.eval_in(&good, "function shared() return math.random(1, 1e9) end")
            .unwrap();
        let mut seen = Vec::new();
        for _ in 0..2 {
            if let Some(src) = attack {
                // running it as a task too, so the host is what resumes it
                e.eval_in(&bad, src).unwrap();
                e.spawn_in(&bad, "bad", src).unwrap();
                e.step(0.1);
                for f in held.take() {
                    e.call::<Value>(&f, 1.0).unwrap();
                }
            }
            seen.push(e.eval(THREE).unwrap());
            seen.push(e.eval_in(&good, THREE).unwrap());
            seen.push(e.eval_in(&good, "return shared()").unwrap());
            let new = e.create_environment();
            seen.push(e.eval_in(&new, THREE).unwrap());
        }
        seen
    };
    let alone = run(None);
    for attack in [
        "math.randomseed(1)",
        "math.random() math.random(5)",
        "return math.randomseed(1)",
        "pcall(math.randomseed, 1)",
        "pcall(pcall, math.randomseed, 1)",
        "xpcall(math.randomseed, print, 1)",
        "coroutine.wrap(math.randomseed)(1)",
        "coroutine.wrap(coroutine.wrap(math.randomseed))(1)",
        "coroutine.resume(coroutine.create(math.random))",
        "coroutine.wrap(function() math.randomseed(1) end)()",
        "task.spawn(math.randomseed, 1)",
        "task.defer(math.randomseed, 1)",
        "task.delay(0, math.randomseed, 1)",
        "later(math.randomseed) later(math.random)",
        "later(function() math.randomseed(1) end)",
        "now(math.randomseed, 1)",
        "setmetatable({}, { __index = math.randomseed }).x = 1",
        "table.sort({ 3, 2, 1 }, function() math.randomseed(1) return false end)",
        "('123'):gsub('%d', math.random)",
    ] {
        assert_eq!(run(Some(attack)), alone, "{attack}");
    }
}
