//! 3.x: tasks that pause where they ran out of instructions
//! (`set_pause_on_budget`), or where a debug hook parked them, and pick up at
//! the same instruction.

use std::cell::RefCell;
use std::rc::Rc;

use rhue::{DebugEvent, Engine, HookMask, Pause, Task, TaskState, Value};

fn s(text: &str) -> Value {
    Value::String(text.into())
}

fn pausing(limit: u64) -> Engine {
    let mut e = Engine::new();
    e.set_instruction_limit(Some(limit));
    e.set_pause_on_budget(true);
    e
}

/// Resumes `task` until it finishes, returns how many times it paused.
fn finish(e: &mut Engine, task: &mut Task) -> usize {
    let mut pauses = 0;
    while task.state() == TaskState::Paused {
        pauses += 1;
        // these go nowhere
        e.resume(task, vec![s("junk")])
            .unwrap_or_else(|err| panic!("{}", err.render(false)));
    }
    pauses
}

fn results(task: &Task) -> Vec<Value> {
    match task.state() {
        TaskState::Finished(v) => v,
        other => panic!("not finished: {other:?}"),
    }
}

#[test]
fn a_long_loop_pauses_and_carries_on() {
    let mut e = pausing(1_000);
    let mut task = e
        .spawn(
            "t.rhue",
            "local sum = 0\nfor i = 1, 100000 do sum += i end\nreturn sum",
        )
        .unwrap();
    assert_eq!(task.state(), TaskState::Paused);
    let pauses = finish(&mut e, &mut task);
    assert!(pauses > 10, "only paused {pauses} times");
    assert_eq!(results(&task), [Value::Number(5_000_050_000.0)]);
}

#[test]
fn a_tiny_budget_pauses_everywhere_and_nothing_breaks() {
    // a budget this small lands a pause on most instructions, including calls
    // that take every value before them and table constructors that do too
    let src = "
        local function three(...) return 1, 2, ... end
        local total = 0
        for i = 1, 200 do
            local t = {three(i, i)}
            total += select('#', three(i)) + #t + t[4]
            local s = string.format('%d-%d', three(i))
            if s ~= '1-2' then error('bad format: ' .. s) end
        end
        return total
    ";
    for limit in [1, 2, 3, 5, 8] {
        let mut e = pausing(limit);
        let mut task = e.spawn("t.rhue", src).unwrap();
        let pauses = finish(&mut e, &mut task);
        assert!(pauses > 200, "limit {limit} only paused {pauses} times");
        // 3 + 4 + i, for i = 1..200
        assert_eq!(results(&task), [Value::Number(200.0 * 7.0 + 20_100.0)]);
    }
}

#[test]
fn without_the_switch_running_out_still_kills_it() {
    let mut e = Engine::new();
    e.set_instruction_limit(Some(1_000));
    let err = e.spawn("t.rhue", "while true do end").unwrap_err();
    assert!(
        err.diagnostic().message.contains("instruction limit"),
        "{}",
        err.diagnostic().message
    );
}

#[test]
fn running_out_inside_a_callback_still_kills_it() {
    let mut e = pausing(1_000);
    let err = e
        .spawn(
            "t.rhue",
            "local t = {}\nfor i = 1, 200 do t[i] = 200 - i end\ntable.sort(t, function(a, b) for _ = 1, 100 do end return a < b end)",
        )
        .unwrap_err();
    assert!(
        err.diagnostic().message.contains("instruction limit"),
        "{}",
        err.diagnostic().message
    );
}

#[test]
fn the_main_thread_still_dies() {
    let mut e = pausing(1_000);
    let err = e.eval("while true do end").unwrap_err();
    assert!(
        err.diagnostic().message.contains("instruction limit"),
        "{}",
        err.diagnostic().message
    );
}

#[test]
fn a_script_cant_resume_a_paused_task() {
    let mut e = pausing(1_000);
    let mut task = e
        .spawn("t.rhue", "for i = 1, 100000 do end\nreturn 'done'")
        .unwrap();
    assert_eq!(task.state(), TaskState::Paused);
    e.set_global("co", Value::Thread(task.thread().clone()));
    let out = e
        .eval("local ok, err = coroutine.resume(co)\nreturn ok, err, coroutine.status(co)")
        .unwrap();
    assert_eq!(
        out,
        [
            Value::Bool(false),
            s("cannot resume a coroutine the host paused"),
            s("suspended"),
        ]
    );
    finish(&mut e, &mut task);
    assert_eq!(results(&task), [s("done")]);
}

#[test]
fn step_picks_up_paused_tasks() {
    let mut e = pausing(1_000);
    e.open_tasks();
    let task = e
        .spawn(
            "t.rhue",
            "local n = 0\nfor i = 1, 50000 do n += 1 end\ntask.wait(1)\nreturn n",
        )
        .unwrap();
    let mut steps = 0;
    while task.state() == TaskState::Paused {
        assert!(e.step(0.0).is_empty());
        steps += 1;
    }
    assert!(steps > 1);
    // now it's in task.wait, a normal yield
    assert!(matches!(task.state(), TaskState::Suspended(_)));
    assert!(e.step(1.0).is_empty());
    assert_eq!(results(&task), [Value::Number(50_000.0)]);
}

#[test]
fn resume_error_raises_where_it_paused() {
    // with a position, same as one raised into a yield
    let mut e = pausing(1_000);
    let mut task = e
        .spawn(
            "t.rhue",
            "local ok, err = pcall(function() while true do end end)\nreturn ok, err",
        )
        .unwrap();
    assert_eq!(task.state(), TaskState::Paused);
    e.resume_error(&mut task, "stop").unwrap();
    assert_eq!(results(&task), [Value::Bool(false), s("t.rhue:1: stop")]);
}

/// Only a script's `error(5)` turns into text, the host's number stays one.
#[test]
fn resume_error_keeps_a_number() {
    let mut e = pausing(1_000);
    let mut task = e
        .spawn("t.rhue", "return pcall(function() while true do end end)")
        .unwrap();
    e.resume_error(&mut task, 5).unwrap();
    assert_eq!(results(&task), [Value::Bool(false), Value::Number(5.0)]);
}

#[test]
fn a_paused_task_can_be_cancelled() {
    let mut e = pausing(1_000);
    let task = e.spawn("t.rhue", "while true do end").unwrap();
    assert_eq!(task.state(), TaskState::Paused);
    assert!(e.context().cancel_thread(task.thread()));
    assert_eq!(e.context().thread_status(task.thread()), "dead");
}

/// A hook that parks on `line` and records every line it sees.
fn park_on(e: &mut Engine, line: u32) -> Rc<RefCell<Vec<u32>>> {
    let seen = Rc::new(RefCell::new(Vec::new()));
    let log = seen.clone();
    e.set_debug_hook(HookMask::new().line(true), move |dbg, ev| {
        if let DebugEvent::Line(l) = ev {
            log.borrow_mut().push(l);
            if l == line {
                dbg.park()?;
            }
        }
        Ok(())
    });
    seen
}

#[test]
fn a_hook_parks_a_task_and_it_picks_up_without_a_second_event() {
    let mut e = Engine::new();
    let seen = park_on(&mut e, 2);
    let mut task = e
        .spawn("t.rhue", "local a = 1\nlocal b = a + 1\nreturn a + b")
        .unwrap();
    assert_eq!(task.state(), TaskState::Paused);
    assert_eq!(*seen.borrow(), [1, 2]);
    e.resume(&mut task, vec![s("junk")]).unwrap();
    assert_eq!(*seen.borrow(), [1, 2, 3]);
    assert_eq!(results(&task), [Value::Number(3.0)]);
}

#[test]
fn a_hook_parks_in_a_loop_every_time_round() {
    let mut e = Engine::new();
    let seen = park_on(&mut e, 3);
    let mut task = e
        .spawn(
            "t.rhue",
            "local n = 0\nfor i = 1, 3 do\n  n += i\nend\nreturn n",
        )
        .unwrap();
    let pauses = finish(&mut e, &mut task);
    assert_eq!(pauses, 3);
    assert_eq!(seen.borrow().iter().filter(|&&l| l == 3).count(), 3);
    assert_eq!(results(&task), [Value::Number(6.0)]);
}

#[test]
fn park_says_why_it_cant() {
    let mut e = Engine::new();
    let why = Rc::new(RefCell::new(Vec::new()));
    let log = why.clone();
    e.set_debug_hook(HookMask::new().line(true), move |dbg, ev| {
        if ev == DebugEvent::Line(3) {
            assert!(!dbg.can_park());
            log.borrow_mut().push(dbg.park().unwrap_err());
        }
        Ok(())
    });
    // on the main thread
    e.eval("local t = {3, 1, 2}\ntable.sort(t, function(a, b)\n  return a < b\nend)")
        .unwrap();
    // in a task, but inside a native's callback
    let task = e
        .spawn(
            "t.rhue",
            "local t = {3, 1, 2}\ntable.sort(t, function(a, b)\n  return a < b\nend)\nreturn t[1]",
        )
        .unwrap();
    assert_eq!(results(&task), [Value::Number(1.0)]);
    let why = why.borrow();
    assert!(why[0].contains("main thread"), "{}", why[0]);
    let last = why.last().unwrap();
    assert!(last.contains("sort"), "{last}");
}

// ─ Inside Coroutines ─────────────────────────────────────────────────────────

/// Spawns `src` parking on `line`, and gives back what it returns, the lines
/// the hook saw and how many times it paused.
fn parked(src: &str, line: u32) -> (Vec<Value>, Vec<u32>, usize) {
    let mut e = Engine::new();
    let seen = park_on(&mut e, line);
    let mut task = e
        .spawn("t.rhue", src)
        .unwrap_or_else(|err| panic!("{}", err.render(false)));
    let pauses = finish(&mut e, &mut task);
    let seen = seen.borrow().clone();
    (results(&task), seen, pauses)
}

/// The same script with nothing parking it.
fn straight(src: &str) -> (Vec<Value>, Vec<u32>) {
    let (out, seen, pauses) = parked(src, 0);
    assert_eq!(pauses, 0);
    (out, seen)
}

#[test]
fn a_hook_parks_in_a_coroutine_the_script_resumed() {
    for src in [
        // what it gives back, in one value, all of them and none
        "local v = coroutine.wrap(function(a)\n  local b = a + 1\n  return b, 'x'\nend)(1)\nreturn v",
        "return coroutine.wrap(function(a)\n  local b = a + 1\n  return b, 'x'\nend)(1)",
        "coroutine.wrap(function(a)\n  local b = a + 1\n  return b, 'x'\nend)(1)\nreturn 'after'",
        "local co = coroutine.create(function(a)\n  local b = a + 1\n  coroutine.yield(b)\n  return 'end'\nend)\nlocal t = {coroutine.resume(co, 1)}\nlocal ok, v = coroutine.resume(co)\nreturn #t, t[2], ok, v, coroutine.status(co)",
        // the script resumes it a bunch of times
        "local n = 0\nfor i in coroutine.wrap(function() for i = 1, 4 do\n  n += 0\n  coroutine.yield(i) end end) do\n  n += i\nend\nreturn n",
        // deeper, and through the pcalls
        "local function body()\n  local x = 1\n  return x\nend\nlocal outer = coroutine.wrap(function()\n  local ok, v = pcall(coroutine.wrap(body))\n  local a, b, c = pcall(coroutine.resume, coroutine.create(body))\n  return ok, v, a, b, c\nend)\nreturn outer()",
        // as a metamethod
        "local w = coroutine.wrap(function(a) while true do\n  local x = 'v'\n  coroutine.yield(x) end end)\nlocal t = setmetatable({}, {__index = w, __lt = w, __newindex = w, __add = w})\nt.z = 1\nlocal less, more = t < t, not (t < t)\nreturn t.a, t + 1, less, more, rawget(t, 'z')",
        // errors coming out of it
        "local function body()\n  local x = nil\n  return x.y\nend\nlocal ok, e = coroutine.resume(coroutine.create(body))\nlocal ok2, e2 = pcall(coroutine.wrap(body))\nlocal ok3, e3 = pcall(function() return coroutine.wrap(body)() end)\nlocal ok4, e4 = xpcall(coroutine.wrap(body), function(m) return 'h: ' .. m end)\nreturn ok, e, ok2, e2, ok3, e3, ok4, e4",
        // what it captured from the one that's waiting
        "local n = 1\nlocal add = coroutine.wrap(function() while true do\n  n += 1\n  coroutine.yield() end end)\nadd()\nn *= 10\nadd()\nreturn n",
    ] {
        let want = straight(src);
        let (out, seen, pauses) = parked(src, 2);
        assert!(pauses > 0, "never parked: {src}");
        assert_eq!((out, seen), want, "{src}");
    }
}

#[test]
fn parking_everywhere_changes_nothing() {
    let src = "
        local function gen(n)
            return coroutine.wrap(function()
                for i = 1, n do
                    coroutine.yield(i, coroutine.wrap(function() return i * 2 end)())
                end
            end)
        end
        local log = {}
        for a, b in gen(3) do
            table.insert(log, a .. '/' .. b)
        end
        local t = setmetatable({}, {__index = function(_, k)
            return coroutine.wrap(function() return k .. '!' end)()
        end})
        table.insert(log, t.hey)
        return table.concat(log, ' ')
    ";
    let mask = HookMask::new().line(true).call(true).ret(true);
    let run = |park: bool, stress: bool| {
        let mut e = Engine::new();
        e.set_gc_stress(stress);
        let seen = Rc::new(RefCell::new(Vec::new()));
        let log = seen.clone();
        e.set_debug_hook(mask, move |dbg, ev| {
            log.borrow_mut().push(format!("{ev:?}"));
            if park {
                dbg.park()?;
            }
            Ok(())
        });
        let mut task = e.spawn("t.rhue", src).unwrap();
        let pauses = finish(&mut e, &mut task);
        let seen = seen.borrow().clone();
        (results(&task), seen, pauses)
    };
    let (out, events, _) = run(false, false);
    assert_eq!(out, [s("1/2 2/4 3/6 hey!")]);
    for stress in [false, true] {
        let (parked, seen, pauses) = run(true, stress);
        assert_eq!((&parked, &seen), (&out, &events));
        assert_eq!(pauses, events.len());
    }
}

#[test]
fn a_coroutine_that_runs_out_pauses_its_task() {
    let src = "
        local total = 0
        local function double(i) return coroutine.wrap(function() return i, i end)() end
        for i in coroutine.wrap(function() for i = 1, 50 do coroutine.yield(i) end end) do
            local t = {double(i)}
            local ok, v = pcall(coroutine.wrap(function() return i end))
            total += #t + t[2] + v
        end
        return total
    ";
    for limit in [1, 2, 3, 5, 8, 1000] {
        let mut e = pausing(limit);
        let mut task = e.spawn("t.rhue", src).unwrap();
        let pauses = finish(&mut e, &mut task);
        assert!(limit > 8 || pauses > 50, "limit {limit}: {pauses} pauses");
        assert_eq!(results(&task), [Value::Number(100.0 + 2.0 * 1275.0)]);
    }
}

/// Spawns a task that's parked inside `co`, a global.
fn parked_inside(e: &mut Engine) -> Task {
    park_on(e, 2);
    let task = e
        .spawn(
            "t.rhue",
            "co = coroutine.create(function()\n  local a = 1\n  return a\nend)\nlocal ok, v = coroutine.resume(co)\nreturn ok, v",
        )
        .unwrap();
    assert_eq!(task.state(), TaskState::Paused);
    task
}

fn co(e: &mut Engine) -> rhue::Thread {
    match e.eval("return co").unwrap().remove(0) {
        Value::Thread(t) => t,
        other => panic!("{other:?}"),
    }
}

#[test]
fn nobody_else_gets_to_resume_the_inner_one() {
    let mut e = Engine::new();
    let mut task = parked_inside(&mut e);
    assert_eq!(
        e.eval("return coroutine.resume(co)").unwrap(),
        [
            Value::Bool(false),
            s("cannot resume a coroutine the host paused"),
        ]
    );
    // the outer one too, and asking doesn't take it away from the host
    e.set_global("outer", Value::Thread(task.thread().clone()));
    assert_eq!(
        e.eval("return (coroutine.resume(outer))").unwrap(),
        [Value::Bool(false)]
    );
    let inner = co(&mut e);
    let err = e
        .context()
        .resume::<rhue::Variadic<Value>>(&inner, ())
        .unwrap_err();
    assert!(
        err.message().contains("paused inside another one"),
        "{}",
        err.message()
    );
    e.resume(&mut task, vec![]).unwrap();
    assert_eq!(results(&task), [Value::Bool(true), Value::Number(1.0)]);
}

#[test]
fn resuming_itself_doesnt_stop_a_task_from_pausing() {
    let mut e = Engine::new();
    park_on(&mut e, 2);
    let src = "local ok = coroutine.resume(coroutine.running())\nreturn ok";
    let mut task = e.spawn("t.rhue", src).unwrap();
    assert_eq!(task.state(), TaskState::Paused);
    e.resume(&mut task, vec![]).unwrap();
    assert_eq!(results(&task), [Value::Bool(false)]);
}

#[test]
fn killing_the_inner_one_while_its_parked() {
    for (kill, message) in [(true, "thread killed"), (false, "thread cancelled")] {
        let mut e = Engine::new();
        let mut task = parked_inside(&mut e);
        let inner = co(&mut e);
        if kill {
            assert!(e.context().kill_thread(&inner));
        } else {
            assert!(e.context().cancel_thread(&inner));
        }
        e.resume(&mut task, vec![]).unwrap();
        assert_eq!(results(&task), [Value::Bool(false), s(message)]);
    }
    // an error for it lands on the call that was waiting
    let mut e = Engine::new();
    let mut task = parked_inside(&mut e);
    let inner = co(&mut e);
    e.context().kill_thread(&inner);
    let err = e.resume_error(&mut task, "stop").unwrap_err();
    assert_eq!(err.diagnostic().message, "stop");
    assert_eq!(err.traceback()[0].line, 5);
}

#[test]
fn killing_the_task_takes_the_inner_one_with_it() {
    let mut e = Engine::new();
    let task = parked_inside(&mut e);
    assert!(e.context().kill_thread(task.thread()));
    assert_eq!(e.eval("return coroutine.status(co)").unwrap(), [s("dead")]);
}

#[test]
fn resume_error_raises_in_the_inner_one() {
    let mut e = Engine::new();
    let mut task = parked_inside(&mut e);
    e.resume_error(&mut task, "stop").unwrap();
    assert_eq!(results(&task), [Value::Bool(false), s("t.rhue:2: stop")]);
}

#[test]
fn the_inner_one_survives_a_collection() {
    let mut e = Engine::new();
    park_on(&mut e, 3);
    // nothing but the task holds on to it
    let mut task = e
        .spawn(
            "t.rhue",
            "local t = {coroutine.resume(coroutine.create(function()\n  local a = {'kept'}\n  local b = a\n  return b[1]\nend))}\nreturn t[2]",
        )
        .unwrap();
    assert_eq!(task.state(), TaskState::Paused);
    e.eval("for i = 1, 20000 do local _ = {i, {}} end").unwrap();
    e.gc();
    e.eval("for i = 1, 2000 do local _ = {i, {}} end").unwrap();
    e.resume(&mut task, vec![]).unwrap();
    assert_eq!(results(&task), [s("kept")]);
}

#[test]
fn a_native_further_out_still_gets_in_the_way() {
    let mut e = Engine::new();
    let why = Rc::new(RefCell::new(Vec::new()));
    let log = why.clone();
    e.set_debug_hook(HookMask::new().line(true), move |dbg, ev| {
        if ev == DebugEvent::Line(2) {
            assert!(!dbg.can_park());
            log.borrow_mut().push(dbg.park().unwrap_err());
        }
        Ok(())
    });
    // `sort` is waiting on the task, not on the coroutine
    let src = "local function less(a, b) return coroutine.wrap(function()\n  return a < b\nend)() end\nlocal t = {2, 1}\ntable.sort(t, less)\nreturn t[1]";
    let task = e.spawn("t.rhue", src).unwrap();
    assert_eq!(results(&task), [Value::Number(1.0)]);
    e.eval("coroutine.wrap(function()\n  local a = 1\nend)()")
        .unwrap();
    let why = why.borrow();
    assert!(why[0].contains("'sort' called this"), "{}", why[0]);
    let last = why.last().unwrap();
    assert!(last.contains("main thread"), "{last}");
}

#[test]
fn a_host_resumed_thread_says_why_it_stopped() {
    let mut e = pausing(1_000);
    let src = "
        local n = 0
        for i = 1, 5000 do n += 1 end
        coroutine.yield('done counting')
        return n
    ";
    let env = e.create_environment();
    let chunk = e.compile_in(&env, "t.rhue", src).unwrap();
    let mut cx = e.context();
    let f = cx.load_in(&env, &chunk).unwrap();
    let co = cx.create_thread(&f);
    assert_eq!(cx.thread_paused(&co), None);

    // out of instructions, over and over, then a yield of its own
    let mut pauses = 0;
    let first = loop {
        let out: Option<String> = cx.resume(&co, ()).unwrap();
        assert_eq!(cx.thread_status(&co), "suspended");
        match cx.thread_paused(&co) {
            Some(Pause::Budget) => {
                assert_eq!(out, None);
                pauses += 1;
            }
            None => break out,
            other => panic!("{other:?}"),
        }
    };
    assert!(pauses > 3, "only paused {pauses} times");
    assert_eq!(first.as_deref(), Some("done counting"));

    let n: f64 = cx.resume(&co, ()).unwrap();
    assert_eq!(n, 5000.0);
    assert_eq!(cx.thread_status(&co), "dead");
    assert_eq!(cx.thread_paused(&co), None);
}

#[test]
fn a_host_resumed_thread_parked_by_a_hook_says_so() {
    let mut e = Engine::new();
    let parked = Rc::new(RefCell::new(false));
    let once = parked.clone();
    e.set_debug_hook(HookMask::new().line(true), move |dbg, ev| {
        if ev == DebugEvent::Line(3) && !*once.borrow() {
            *once.borrow_mut() = true;
            dbg.park()?;
        }
        Ok(())
    });
    let env = e.create_environment();
    let src = "local a = 1\nlocal b = 2\nreturn a + b";
    let chunk = e.compile_in(&env, "t.rhue", src).unwrap();
    let mut cx = e.context();
    let f = cx.load_in(&env, &chunk).unwrap();
    let co = cx.create_thread(&f);
    cx.resume::<()>(&co, ()).unwrap();
    assert_eq!(cx.thread_paused(&co), Some(Pause::Hook));
    let sum: f64 = cx.resume(&co, ()).unwrap();
    assert_eq!(sum, 3.0);
    assert_eq!(cx.thread_paused(&co), None);
}
