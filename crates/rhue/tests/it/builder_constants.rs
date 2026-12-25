//! `constant` on the type, class and vector builders.

use rhue::{Engine, Operator, UserData, Value};

#[derive(UserData, Clone)]
struct Vec2 {
    x: f64,
    y: f64,
}

struct Handle;

fn host() -> Engine {
    let mut e = Engine::new();
    e.register_type::<Vec2>()
        .constant("ZERO", Vec2 { x: 0.0, y: 0.0 })
        .function("new", |x: f64, y: f64| Vec2 { x, y })
        .constant("AXES", 2)
        .constant("NAMES", vec!["x", "y"])
        .operator(Operator::Add, |a: Vec2, b: Vec2| Vec2 {
            x: a.x + b.x,
            y: a.y + b.y,
        });
    // constants don't count as members, so the parent can still come after
    let node = e.define_class::<Handle>("Node").finish();
    let part = e
        .define_class::<Handle>("Part")
        .constant("MaxSize", 2048)
        .parent(&node)
        .getter("Name", |_: &Handle| "part")
        .finish();
    e.extend_class(&part).constant("Kind", "solid");
    let obj = e.context().create_object(&part, Handle);
    e.set_global("part", obj);
    e.vector()
        .constant("Vector3", "xAxis", [1.0, 0.0, 0.0])
        .constructor("Vector3")
        .constant("Vector3", "Dimensions", 3);
    e
}

fn strict(e: &mut Engine, src: &str) -> Result<(), String> {
    e.check("t.rhue", &format!("--!strict\n{src}"))
        .map_err(|e| e.diagnostic().message.clone())
}

#[test]
fn scripts_read_them() {
    let mut e = host();
    e.gc();
    let v = e
        .eval(
            "local v = Vec2.new(1, 2) + Vec2.ZERO
             return Vec2.AXES, Vec2.NAMES[2], v.y, Part.MaxSize, Part.Kind, part.Name,
                 Vector3.xAxis.x, Vector3.Dimensions, Vector3.new(1, 2, 3).z",
        )
        .unwrap();
    let n = Value::Number;
    assert_eq!(
        v,
        [
            n(2.0),
            "y".into(),
            n(2.0),
            n(2048.0),
            "solid".into(),
            "part".into(),
            n(1.0),
            n(3.0),
            n(3.0)
        ]
    );
}

#[test]
fn the_checker_knows_them() {
    let mut e = host();
    strict(
        &mut e,
        "local a: number, z: Vec2, s: {string} = Vec2.AXES, Vec2.ZERO, Vec2.NAMES
         local m: number, k: string = Part.MaxSize, Part.Kind
         local x: vector, d: number = Vector3.xAxis, Vector3.Dimensions
         local made: Vec2 = Vec2.new(1, 2)",
    )
    .unwrap();
    assert!(strict(&mut e, "local s: string = Vec2.AXES").is_err());
    for src in [
        "Vec2.AXES = 3",
        "Part.MaxSize = 1",
        "Vector3.xAxis = Vector3.one",
        "Vector3.zero = Vector3.one",
        "Vector3.one = Vector3.zero",
    ] {
        let err = strict(&mut e, src).expect_err(src);
        assert!(err.contains("read-only"), "{src}: {err}");
    }
}

/// Setting one again replaces it, and a function by that name isn't read-only
/// anymore.
#[test]
fn the_last_one_wins() {
    let mut e = host();
    e.register_type::<Vec2>().constant("AXES", "two");
    assert_eq!(e.eval_as::<String>("return Vec2.AXES").unwrap(), "two");
    strict(&mut e, "local s: string = Vec2.AXES").unwrap();
    e.register_type::<Vec2>().function("AXES", || 2.0);
    strict(
        &mut e,
        "local n: number = Vec2.AXES() Vec2.AXES = function() return 3 end",
    )
    .unwrap();
}

/// They come out of `definitions()` still read-only, and load back.
#[test]
fn definitions_keep_them() {
    let out = host().definitions();
    let mut e = Engine::new();
    e.load_definitions("host.d.rhue", &out)
        .unwrap_or_else(|err| panic!("{out}\n{}", err.render(false)));
    strict(&mut e, "local n: number = Part.MaxSize").unwrap();
    let err = strict(&mut e, "Part.MaxSize = 1").expect_err(&out);
    assert!(err.contains("read-only"), "{err}");
    let err = strict(&mut e, "Vec2.AXES = 1").expect_err(&out);
    assert!(err.contains("read-only"), "{err}");
}
