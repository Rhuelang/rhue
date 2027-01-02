//! `coroutine.finally`: callbacks for when a coroutine's done.

use rhue::{Engine, ScriptError, TaskState, Thread, Value};

/// What `src` passes to `log`, a line each.
fn logged_in(e: &mut Engine, src: &str) -> String {
    let src = format!(
        "local out = {{}}
        local function log(...)
            local line = table.pack(...)
            for i = 1, line.n do line[i] = tostring(line[i]) end
            table.insert(out, table.concat(line, ' '))
        end
        local function gives(...)
            local values = table.pack(...)
            return coroutine.create(function() return table.unpack(values, 1, values.n) end)
        end
        local resume, close, finally = coroutine.resume, coroutine.close, coroutine.finally
        {src}
        return table.concat(out, '\\n')"
    );
    e.eval_as(&src).unwrap()
}

fn logged(src: &str) -> String {
    logged_in(&mut Engine::new(), src)
}

// ─ Ending ────────────────────────────────────────────────────────────────────

#[test]
fn callbacks_get_how_it_ended() {
    let got = logged(
        "local co = gives(1, nil, 'x', nil)
        finally(co, function(...) log('first', select('#', ...), ...) end)
        finally(co, function(...) log('last', ...) end)
        log(resume(co))
        log(resume(co))

        co = coroutine.create(function() error('bad', 0) end)
        finally(co, log)
        log(resume(co))
        log(close(co))

        co = coroutine.create(function() coroutine.yield(1) end)
        finally(co, log)
        log(resume(co))
        log(close(co, 'extra'))
        log(close(co))",
    );
    assert_eq!(
        got,
        "last finished 1 nil x nil
first 5 finished 1 nil x nil
true 1 nil x nil
false cannot resume dead coroutine
error bad
false bad
false bad
true 1
cancelled
true
true"
    );
}

#[test]
fn a_callback_that_fails_is_the_last_one() {
    let got = logged(
        "local function fails() error('callback', 0) end
        local co = gives(1)
        finally(co, log)
        finally(co, fails)
        log(resume(co))

        co = coroutine.create(function() error('body', 0) end)
        finally(co, fails)
        log(resume(co))

        co = gives(1)
        finally(co, fails)
        log(close(co))
        log(coroutine.status(co))

        -- these already catch it, so the ones around them don't
        local function h(e) return 'handled ' .. e end
        co = gives(1)
        finally(co, fails)
        log(xpcall(resume, h, co))
        co = gives(1)
        finally(co, fails)
        log(pcall(pcall, close, co))

        co = gives(1)
        finally(co, 5)
        local ok, e = resume(co)
        log(ok, e:match('attempt.*'))",
    );
    assert_eq!(
        got,
        "false callback
false callback
false callback
dead
true false callback
true true false callback
false attempt to call a number value"
    );
}

#[test]
fn whats_called_wrong_says_so() {
    let got = logged(
        "local function try(...)
            local _, e = pcall(finally, ...)
            log((e:gsub('^.-:%d+: ', '')))
        end
        local dead = gives()
        resume(dead)
        try()
        try({}, log)
        try(gives())
        try(dead, log)
        try(coroutine.running(), log)

        local co
        local f = coroutine.wrap(function() co = coroutine.running() finally(co, log) end)
        local _, e = pcall(f)
        log((e:gsub('^.-:%d+: ', '')))
        log(close(co))

        -- it's over by the time these run
        co = gives()
        finally(co, function() try(co, log) end)
        resume(co)",
    );
    assert_eq!(
        got,
        "invalid argument #1 to 'finally' (thread expected, got no value)
invalid argument #1 to 'finally' (thread expected, got table)
missing argument #2 to 'finally'
cannot register a finalizer on dead coroutine
cannot register a finalizer on the main thread
cannot run finalizers from a wrapped coroutine
true
cannot register a finalizer on dead coroutine"
    );
}

// ─ Where They Run ────────────────────────────────────────────────────────────

#[test]
fn callbacks_can_yield() {
    let got = logged(
        "local meta = setmetatable({}, { __add = close })
        local function waits(status) coroutine.yield('wait ' .. status) end
        local function with(...) local co = gives(...) finally(co, waits) finally(co, waits) return co end
        local outer = coroutine.create(function()
            log(resume(with(1, 2)))
            log(close(with()))
            log(pcall(pcall, resume, with(3)))
            log(with() + meta)
            for ok, v in resume, with(4) do log(ok, v) break end
            return resume(with(5))
        end)
        while coroutine.status(outer) ~= 'dead' do log(resume(outer, 'ignored')) end",
    );
    assert_eq!(
        got,
        "true wait finished
true wait finished
true 1 2
true wait cancelled
true wait cancelled
true
true wait finished
true wait finished
true true true 3
true wait cancelled
true wait cancelled
true
true wait finished
true wait finished
true 4
true wait finished
true wait finished
true true 5"
    );
}

#[test]
fn nested_resumes_run_them_too() {
    let got = logged(
        "local co = gives(1)
        finally(co, log)
        local other = gives(2)
        finally(other, log)
        table.sort({ 2, 1 }, function(a, b)
            if co then log(resume(co)) log(close(other)) co = nil end
            return a < b
        end)
        -- one of its own, that ends another
        co = coroutine.create(function()
            finally(coroutine.running(), function(status)
                local inner = gives(3)
                finally(inner, log)
                log(status, resume(inner))
            end)
            return 4
        end)
        log(resume(co))",
    );
    assert_eq!(
        got,
        "finished 1
true 1
cancelled
true
finished 3
finished true 3
true 4"
    );
}

#[test]
fn values_stay_alive_while_they_run() {
    let mut e = Engine::new();
    e.set_gc_stress(true);
    let got = logged_in(
        &mut e,
        "local function churn(_, t)
            local junk = {} for i = 1, 20 do junk[i] = { tostring(i) } end
            log(t and t[1])
        end
        local outer = coroutine.create(function()
            local co = coroutine.create(function() return { 'kept' .. 1 } end)
            finally(co, churn)
            finally(co, function(s, t) coroutine.yield() churn(s, t) end)
            log(select(2, resume(co))[1])
            co = coroutine.create(function() error({ 'err' .. 1 }) end)
            finally(co, function(s, t) coroutine.yield() churn(s, t) end)
            log(select(2, resume(co))[1])
        end)
        while coroutine.status(outer) ~= 'dead' do log(resume(outer)) end",
    );
    assert_eq!(got, "true\nkept1\nkept1\nkept1\ntrue\nerr1\nerr1\ntrue");
}

// ─ Limits ────────────────────────────────────────────────────────────────────

#[test]
fn a_long_list_of_natives_doesnt_nest() {
    let got = logged(
        "local function many(...)
            local co = gives(...)
            for i = 1, 50000 do finally(co, type) end
            return co
        end
        log(resume(many(1)))
        log(close(many()))
        log(pcall(pcall, resume, many(2)))
        table.sort({ 2, 1 }, function(a, b) log(close(many())) return a < b end)",
    );
    assert!(
        got.starts_with("true 1\ntrue\ntrue true true 2\ntrue"),
        "{got}"
    );
}

#[test]
fn limits_count_what_callbacks_cost() {
    let mut e = Engine::new();
    // copying 5,000 values for each of these is the expensive part
    e.set_instruction_limit(Some(2_000_000));
    let src =
        "local co = coroutine.create(function() return table.unpack(table.create(5000, 1)) end)
        for i = 1, 10000 do coroutine.finally(co, type) end
        pcall(coroutine.resume, co)
        return 'finished'";
    let err = e.eval(src).unwrap_err().to_string();
    assert!(err.contains("instruction"), "{err}");

    let err = e
        .eval(
            "local co = coroutine.create(function() end)
            coroutine.finally(co, function() while true do end end)
            pcall(coroutine.close, co)",
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("instruction"), "{err}");

    let mut e = Engine::new();
    e.set_memory_limit(Some(4 << 20));
    let err = e
        .eval(
            "local co = coroutine.create(function() end)
            while true do coroutine.finally(co, print) end",
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("memory"), "{err}");
}

// ─ The Host ──────────────────────────────────────────────────────────────────

const ON_ITSELF: &str = "coroutine.finally(coroutine.running(), function(...) record(...) end)\n";

fn recording() -> Engine {
    let mut e = Engine::new();
    e.eval(
        "seen = {}
        function record(...)
            local line = table.pack(...)
            for i = 1, line.n do line[i] = tostring(line[i]) end
            table.insert(seen, table.concat(line, ' '))
        end",
    )
    .unwrap();
    e.register("pause", || -> Result<(), ScriptError> {
        Err(ScriptError::yield_with(vec![]))
    });
    e
}

fn seen(e: &mut Engine) -> String {
    e.eval_as("local all = table.concat(seen, '|') table.clear(seen) return all")
        .unwrap()
}

#[test]
fn tasks_run_them() {
    let mut e = recording();
    let mut t = e
        .spawn("t.rhue", &format!("{ON_ITSELF} pause() return 1, 2"))
        .unwrap();
    assert_eq!(seen(&mut e), "");
    e.resume(&mut t, vec![]).unwrap();
    assert_eq!(seen(&mut e), "finished 1 2");
    let want = vec![Value::Number(1.0), Value::Number(2.0)];
    assert_eq!(t.state(), TaskState::Finished(want));

    let _ = e.spawn("t.rhue", &format!("{ON_ITSELF} error('no', 0)"));
    assert_eq!(seen(&mut e), "error no");

    // a callback's error is the task's
    let src = "coroutine.finally(coroutine.running(), function() error('late') end) return 1";
    let failed = match e.spawn("t.rhue", src) {
        Ok(t) => format!("{:?}", t.state()),
        Err(err) => err.to_string(),
    };
    assert!(failed.contains("late"), "{failed}");
    assert_eq!(e.eval_as::<f64>("return 1 + 1").unwrap(), 2.0);
}

#[test]
fn a_coroutine_paused_partway_still_runs_them() {
    let mut e = recording();
    e.set_instruction_limit(Some(2_000));
    e.set_pause_on_budget(true);
    for (call, want) in [
        ("return coroutine.resume(co)", "true 7"),
        (
            "return pcall(pcall, coroutine.resume, co)",
            "true true true 7",
        ),
        (
            "return co + setmetatable({}, { __add = coroutine.resume })",
            "true",
        ),
    ] {
        let src = format!(
            "local function slow() for i = 1, 5000 do end end
            local co = coroutine.create(function() slow() return 7 end)
            coroutine.finally(co, function(...) slow() record(...) end)
            coroutine.finally(co, type)
            local function go() {call} end
            record(go())"
        );
        let mut t = e.spawn("t.rhue", &src).unwrap();
        let mut pauses = 0;
        while !t.is_finished() {
            pauses += 1;
            e.resume(&mut t, vec![]).unwrap();
        }
        assert!(pauses > 3, "{call}: {pauses}");
        assert_eq!(seen(&mut e), format!("finished 7|{want}"), "{call}");
    }
}

#[test]
fn hosts_closing_and_killing() {
    let mut e = recording();
    let src = format!("return coroutine.create(function() {ON_ITSELF} coroutine.yield() end)");
    let closed: Thread = e.eval_as(&src).unwrap();
    let killed: Thread = e.eval_as(&src).unwrap();
    let mut cx = e.context();
    let _: Value = cx.resume(&closed, ()).unwrap();
    let _: Value = cx.resume(&killed, ()).unwrap();
    cx.close_thread(&closed).unwrap();
    cx.kill_thread(&killed);
    // killing one runs none of its code
    assert_eq!(seen(&mut e), "cancelled");

    e.open_tasks();
    e.eval(
        "local t = task.delay(5, function() end)
        coroutine.finally(t, record)
        task.cancel(t)",
    )
    .unwrap();
    assert_eq!(seen(&mut e), "cancelled");
}

#[test]
fn the_checker_knows_it() {
    let mut e = Engine::new();
    let mut check = |src: &str| e.check("t.rhue", &format!("--!strict\n{src}"));
    check(
        "local co = coroutine.create(function() end)
        coroutine.finally(co, function(status, ...) local s: string = status print(s, ...) end)
        coroutine.finally(co, function() end)
        coroutine.finally(co, print)",
    )
    .unwrap();
    assert!(check("coroutine.finally(5, print)").is_err());
}
