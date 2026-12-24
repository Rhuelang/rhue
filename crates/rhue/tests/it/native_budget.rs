//! Natives that loop on their own (the pattern matcher, `table.move`...) draw
//! on the same instruction budget scripts do, and interrupts reach them.

use std::time::{Duration, Instant};

use rhue::Engine;

/// Six lazy wildcards and a letter that's never there, about 600⁶ tries.
const BACKTRACK: &str = r#"return string.find(string.rep("a", 600), string.rep(".-", 6) .. "b")"#;

#[test]
fn the_limit_stops_a_backtracking_pattern() {
    let mut e = Engine::new();
    e.set_instruction_limit(Some(1_000_000));
    let t = Instant::now();
    let err = e.eval(BACKTRACK).unwrap_err();
    assert!(err.to_string().contains("instruction limit"), "{err}");
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    // and pcall can't catch it
    let err = e
        .eval(&format!("return pcall(function() {} end)", &BACKTRACK[7..]))
        .unwrap_err();
    assert!(err.to_string().contains("instruction limit"), "{err}");
}

#[test]
fn an_interrupt_reaches_a_backtracking_pattern() {
    let mut e = Engine::new();
    let handle = e.interrupt_handle();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        handle.interrupt();
    });
    let t = Instant::now();
    let err = e.eval(BACKTRACK).unwrap_err();
    assert!(err.to_string().contains("interrupted"), "{err}");
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
}

#[test]
fn an_interrupt_reaches_a_loop_of_pattern_calls() {
    // each call is cheap, but they have to keep using up the slice or the
    // interrupt never gets looked at
    for src in [
        r#"while true do string.match("x", "x") end"#,
        r#"while true do string.gsub("x", "x", function(c) return c end) end"#,
        r#"while true do for _ in string.gmatch("xx", "x") do end end"#,
    ] {
        let mut e = Engine::new();
        let handle = e.interrupt_handle();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            handle.interrupt();
        });
        let t = Instant::now();
        let err = e.eval(src).unwrap_err();
        assert!(err.to_string().contains("interrupted"), "{src}: {err}");
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "{src}: {:?}",
            t.elapsed()
        );
    }
}

#[test]
fn the_budget_comes_back_after_a_pattern_error() {
    let mut e = Engine::new();
    e.set_instruction_limit(Some(1_000_000));
    let got: f64 = e
        .eval_as(
            "local ok = pcall(string.find, 'a', '%') \
             local n = 0 for i = 1, 1000 do n += #string.gsub('abc', '%w', function(c) return c .. c end) end \
             return if ok then -1 else n",
        )
        .unwrap();
    assert_eq!(got, 6000.0);
}

#[test]
fn gmatch_and_gsub_are_charged_too() {
    for src in [
        r#"for _ in string.gmatch(string.rep("a", 600), string.rep(".-", 6) .. "b") do end"#,
        r#"string.gsub(string.rep("a", 600), string.rep(".-", 6) .. "b", "")"#,
    ] {
        let mut e = Engine::new();
        e.set_instruction_limit(Some(1_000_000));
        let err = e.eval(src).unwrap_err();
        assert!(
            err.to_string().contains("instruction limit"),
            "{src}: {err}"
        );
    }
}

#[test]
fn big_table_moves_are_charged() {
    let mut e = Engine::new();
    e.set_instruction_limit(Some(1_000_000));
    // 2^20 elements is 131072 instructions' worth, so a handful of these runs out
    let err = e
        .eval("local t = table.create(1048576, 0) for i = 1, 100 do table.move(t, 1, #t, 1) end")
        .unwrap_err();
    assert!(err.to_string().contains("instruction limit"), "{err}");
}

#[test]
fn host_natives_can_charge_the_budget() {
    let mut e = Engine::new();
    e.set_instruction_limit(Some(100_000));
    e.register(
        "spin",
        |cx: &mut rhue::Context, n: f64| -> Result<f64, rhue::ScriptError> {
            let mut i = 0.0;
            while i < n {
                cx.charge(1)?;
                i += 1.0;
            }
            Ok(i)
        },
    );
    assert_eq!(e.eval_as::<f64>("return spin(1000)").unwrap(), 1000.0);
    let err = e.eval("return pcall(spin, 1e12)").unwrap_err();
    assert!(err.to_string().contains("instruction limit"), "{err}");
}

#[test]
fn empty_and_bad_arguments_stay_cheap() {
    let mut e = Engine::new();
    e.set_instruction_limit(Some(1_000_000));
    // an empty result doesn't build 10^12 empty pieces
    assert_eq!(
        e.eval_as::<String>(r#"return string.rep("", 1e12)"#)
            .unwrap(),
        ""
    );
    assert_eq!(
        e.eval_as::<String>(r#"return string.rep("", 1e12, "")"#)
            .unwrap(),
        ""
    );
    // a j way past the end is still an error pcall catches, not the limit
    let ok: bool = e
        .eval_as(r#"return (pcall(table.concat, {}, "", 1, 1e15))"#)
        .unwrap();
    assert!(!ok);
}

#[test]
fn concat_is_charged_for_what_it_joins() {
    // #t is 0 when t[1] is nil, so a run starting at 2 has to be charged as
    // it goes, not by the table's length
    let mut e = Engine::new();
    e.set_instruction_limit(Some(5_000_000));
    // count the calls rather than time them: each joins about 200k pieces,
    // so the limit allows about 25, and undercharging let it run thousands
    let err = e
        .eval(
            "local t = {} for i = 2, 200000 do t[i] = 'x' end \
             calls = 0 \
             while true do calls += 1 table.concat(t, '', 2, 200000) end",
        )
        .unwrap_err();
    assert!(err.to_string().contains("instruction limit"), "{err}");
    let calls = e.eval("return calls").unwrap();
    let rhue::Value::Number(calls) = calls[0] else {
        panic!("{calls:?}")
    };
    assert!((1.0..=40.0).contains(&calls), "{calls} calls");
}

/// Runs `src` with 2 million instructions and 64 MB, and an interrupt after 20
/// seconds so a broken charge fails instead of hanging the suite.
fn limited(src: &str) -> Result<Vec<rhue::Value>, String> {
    let mut e = Engine::new();
    e.set_instruction_limit(Some(2_000_000));
    e.set_memory_limit(Some(64 << 20));
    let handle = e.interrupt_handle();
    let (done, wait) = std::sync::mpsc::channel::<()>();
    let watchdog = std::thread::spawn(move || {
        if wait.recv_timeout(Duration::from_secs(20)).is_err() {
            handle.interrupt();
        }
    });
    let out = e.eval(src).map_err(|e| e.to_string());
    let _ = done.send(());
    watchdog.join().unwrap();
    out
}

#[test]
fn builtins_are_charged_for_the_work_they_do() {
    // one call each of these goes over a lot of memory, so a loop of them has
    // to run out long before the 20 seconds do
    let setup = "local s = string.rep('a', 2^20) local s2 = string.rep('a', 2^20 - 1) .. 'b' \
                 local t = table.create(1e5, 1) local b = buffer.create(1e6) \
                 local e = {} for i = 1, 1e4 do e['k' .. i] = i end \
                 for i = 1, 1e4 do e['k' .. i] = nil end ";
    for body in [
        "table.find(t, 2)",
        "table.insert(t, 1, 1) table.remove(t, 1)",
        "table.clone(t)",
        "table.create(1e5, 1)",
        "table.sort(t)",
        "table.sort({s, s2, s, s2})",
        "next(e)",
        "for _ in e do end",
        "buffer.fill(b, 0, 1)",
        "buffer.copy(b, 0, b, 1, 9e5)",
        "buffer.tostring(b)",
        "string.split(s, 'b')",
        "string.find(s, 'b', 1, true)",
        "string.match(s, '[xyz]')",
        "string.upper(s)",
        "string.format('%s', s)",
        "local x = s .. i",
        "local x = `{s}{i}`",
        "local x = s < s2",
        "tonumber(s)",
        "utf8.len(s)",
        "os.date(s)",
        "pcall(error, s)",
        "collectgarbage()",
    ] {
        let err = limited(&format!("{setup} for i = 1, 1e9 do {body} end")).unwrap_err();
        assert!(err.contains("instruction limit"), "{body}: {err}");
    }
}

#[test]
fn one_call_cant_run_away_either() {
    let s = "local s = string.rep('a', 2^20) ";
    for src in [
        // these all used to go over the string once for every byte in it
        "return string.find(string.rep('(', 2^20), '%b()')",
        "return string.find(s, string.rep('a', 2^19) .. 'b', 1, true)",
        "return string.find(s, string.rep('a', 2^19) .. 'b.')",
        "return string.find(s, '[' .. string.rep('b', 2^18) .. 'c]')",
        "return string.find(s, '%f[' .. string.rep('b', 2^18) .. ']')",
        "return string.find(s, '(a*)%1b')",
        "return string.split(s, string.rep('a', 2^19) .. 'b')",
    ] {
        let err = limited(&format!("{s}{src}")).unwrap_err();
        assert!(err.contains("instruction limit"), "{src}: {err}");
    }
}

#[test]
fn results_are_checked_against_the_memory_limit_while_they_grow() {
    // each of these asks for gigabytes
    let s = "local s = string.rep('a', 2^20) ";
    for src in [
        "return string.gsub(s, 'a', string.rep('%0', 1000))",
        "return string.gsub(s, 'a*', string.rep('%0', 10000))",
        "return string.format(string.rep('%s', 7000), table.unpack(table.create(7000, s)))",
        "return string.split(string.rep(s, 32), '')",
        "print(table.unpack(table.create(7000, s)))",
        "return string.format('%200000000d', 1)",
        "local t = setmetatable({}, {__tostring = function() return s end}) \
         return `{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}{t}`",
    ] {
        let err = limited(&format!("{s}{src}")).unwrap_err();
        assert!(
            err.contains("not enough memory") || err.contains("instruction limit"),
            "{src}: {err}"
        );
    }
}

#[test]
fn huge_widths_and_precisions_are_errors() {
    let mut e = Engine::new();
    for spec in [
        "%.70000f",
        "%.70000e",
        "%.70000g",
        "%.70000d",
        "%99999999999999999999999d",
        "%99999999999999999999999s",
    ] {
        let (ok, message): (bool, String) = e
            .eval_as(&format!("return pcall(string.format, '{spec}', 1)"))
            .unwrap();
        assert!(!ok && message.contains("too long"), "{spec}: {message}");
    }
    // cutting a string is fine with any, and there's room for a lot of digits
    assert_eq!(
        e.eval_as::<String>("return string.format('%.99999999s', 'abc')")
            .unwrap(),
        "abc"
    );
    assert_eq!(
        e.eval_as::<f64>("return #string.format('%.30000f', 1) + #string.format('%.300d', 7)")
            .unwrap(),
        30302.0
    );
}

#[test]
fn error_handlers_cant_nest_forever() {
    for src in [
        "local function b() xpcall(nil, b) end pcall(b) return true",
        "local function f() return pcall(pcall, f) end f() return true",
    ] {
        limited(src).unwrap();
    }
}

#[test]
fn errors_deep_in_the_stack_are_charged() {
    let err = limited(
        "local function deep(n) if n > 0 then deep(n - 1) return end \
         while true do pcall(error, 'x') end end deep(5000)",
    )
    .unwrap_err();
    assert!(err.contains("instruction limit"), "{err}");
}

#[test]
fn looking_at_a_big_string_is_cheap() {
    // none of these copy it, so going through one piece by piece still works
    // with a limit
    let mut e = Engine::new();
    e.set_instruction_limit(Some(3_000_000));
    let n: f64 = e
        .eval_as(
            "local s = string.rep('ab,', 30000) local n, at = 0, 1 \
             while true do local a, b = string.find(s, ',', at, true) \
             if not a then break end \
             n += string.byte(s, a) + utf8.codepoint(s, a) + #string.match(s, '^%a+', at) \
             at = b + 1 end return n",
        )
        .unwrap();
    assert_eq!(n, 30000.0 * (44.0 + 44.0 + 2.0));
}
