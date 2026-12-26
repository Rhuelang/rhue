//! Host functions that only take and return numbers, booleans and vectors, which
//! scripts call without a context. They have to act like any other native.

use std::cell::Cell;
use std::rc::Rc;

use rhue::{Context, Engine};

/// `add` both ways: plain, and with a context so it goes the long way.
fn engine() -> Engine {
    let mut e = Engine::new();
    e.register("add", |a: f64, b: f64| a + b);
    e.register("add_cx", |_: &mut Context, a: f64, b: f64| a + b);
    e.register("byte", |n: u8| n);
    e.register("byte_cx", |_: &mut Context, n: u8| n);
    e.register("or_one", |n: Option<f64>| n.unwrap_or(1.0));
    e.register("or_one_cx", |_: &mut Context, n: Option<f64>| {
        n.unwrap_or(1.0)
    });
    e.register("maybe", |yes: bool| yes.then_some(3.0));
    e.register("maybe_cx", |_: &mut Context, yes: bool| yes.then_some(3.0));
    e.register("nothing", |_: f64| {});
    e.register("nothing_cx", |_: &mut Context, _: f64| {});
    e.register("flip", |v: [f32; 3]| [v[2], v[1], v[0]]);
    e.register("flip_cx", |_: &mut Context, v: [f32; 3]| [v[2], v[1], v[0]]);
    e
}

/// Runs `script` with each function, and checks both do the same.
fn both(name: &str, script: &str) -> Result<Vec<String>, String> {
    let run = |name: &str| {
        engine()
            .eval(&script.replace('$', name))
            .map(|vs| {
                vs.iter()
                    .map(|v| v.to_string().replace("_cx", ""))
                    .collect::<Vec<_>>()
            })
            .map_err(|e| e.to_string().replace("_cx", ""))
    };
    let plain = run(name);
    let long = run(&format!("{name}_cx"));
    assert_eq!(plain, long, "{script}");
    plain
}

#[test]
fn plain_natives_return_what_the_others_do() {
    let ok = |name, script| both(name, script).unwrap().join(" ");
    assert_eq!(ok("add", "return $(1, 2)"), "3");
    // more arguments than it takes, and more results wanted than there are
    assert_eq!(ok("add", "return $(1, 2, 3, 4, 5)"), "3");
    assert_eq!(
        ok("add", "local a, b, c = $(1, 2) return a, b, c"),
        "3 nil nil"
    );
    assert_eq!(ok("add", "$(1, 2) return $($(1, 2), $(3, 4))"), "10");
    assert_eq!(ok("add", "return select('#', $(1, 2), $(1, 2))"), "2");
    assert_eq!(ok("add", "return pcall($, 1, 2)"), "true 3");
    assert_eq!(ok("byte", "return $(255)"), "255");
    assert_eq!(ok("or_one", "return $(), $(nil), $(5)"), "1 1 5");
    assert_eq!(ok("maybe", "return $(true), $(false)"), "3 nil");
    assert_eq!(ok("maybe", "return select('#', $(false))"), "1");
    // no results is different from one nil
    assert_eq!(ok("nothing", "return select('#', $(1))"), "0");
    assert_eq!(ok("nothing", "local a, b = $(1) return a, b"), "nil nil");
    assert_eq!(
        ok(
            "flip",
            "local v = $(vector.create(1, 2, 3)) return v.x, v.y, v.z"
        ),
        "3 2 1"
    );
}

#[test]
fn plain_natives_make_the_same_errors() {
    for (name, script) in [
        ("add", "$(1)"),
        ("add", "$(1, 'x')"),
        ("add", "$({}, 2)"),
        ("add", "return pcall($, 1)"),
        ("byte", "$(1.5)"),
        ("byte", "$(256)"),
        ("byte", "$(-1)"),
        ("byte", "$(0/0)"),
        ("maybe", "$(1)"),
        ("flip", "$(1)"),
    ] {
        let out = both(name, script);
        assert!(out.is_err() || script.contains("pcall"), "{script}");
    }
    assert!(
        both("add", "$(1, 'x')")
            .unwrap_err()
            .contains("invalid argument #2 to 'add'")
    );
}

#[test]
fn plain_natives_run_once_per_call() {
    let mut e = Engine::new();
    let calls = Rc::new(Cell::new(0));
    let count = calls.clone();
    e.register("tick", move |_: f64| count.set(count.get() + 1));
    e.eval("for i = 1, 10 do tick(i) end").unwrap();
    assert_eq!(calls.get(), 10);
    // the wrong argument doesn't get as far
    e.eval("tick('x')").unwrap_err();
    assert_eq!(calls.get(), 10);
}
