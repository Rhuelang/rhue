//! 3.x: tasks that pause where they ran out of instructions
//! (`set_pause_on_budget`), or where a debug hook parked them, and pick up at
//! the same instruction.

use std::cell::RefCell;
use std::rc::Rc;

use rhue::{DebugEvent, Engine, HookMask, Task, TaskState, Value};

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
