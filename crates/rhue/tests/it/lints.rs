//! Lints: warnings with codes, fixes, and ways to turn them off.

use rhue::{Diagnostic, Engine, Lint, PathType, Severity};

fn slice(src: &str, s: rhue::Span) -> &str {
    &src[s.start as usize..s.end as usize]
}

/// Each lint as `code: what it's on`.
fn lints(engine: &mut Engine, src: &str) -> Vec<String> {
    engine
        .lint("test", src)
        .iter()
        .map(|d| format!("{}: {}", d.code.unwrap_or("?"), slice(src, d.span())))
        .collect()
}

fn find<'a>(ds: &'a [Diagnostic], code: &str) -> &'a Diagnostic {
    ds.iter()
        .find(|d| d.code == Some(code))
        .unwrap_or_else(|| panic!("no {code} in {ds:?}"))
}

#[test]
fn unused_locals_and_parameters() {
    let src = "local kept = 1
local unused = 2
local _ignored = 3
local written = 4
written = 5
local counted = 0
counted += 1
local function helper(a, _b, c) return c end
local M = {}
function M:method(x) return self end
for i, v in ipairs({}) do print(v) end
print(kept, M)
";
    let mut e = Engine::new();
    assert_eq!(
        lints(&mut e, src),
        [
            "unused: unused",
            "unused: written",
            "unused: helper",
            "unused-parameter: a",
            "unused-parameter: x",
            "unused: i",
        ]
    );
    let ds = e.lint("test", src);
    assert_eq!(find(&ds, "unused").severity, Severity::Warning);
    assert_eq!(
        find(&ds, "unused-parameter").severity,
        Severity::Information
    );
    // the fix renames the declaration and every write
    let written = ds.iter().find(|d| d.message.contains("'written'")).unwrap();
    let fix = &written.fixes[0];
    assert_eq!(fix.title, "Rename to '_written'");
    let spans: Vec<(&str, u32)> = fix
        .edits
        .iter()
        .map(|(s, _)| (slice(src, *s), s.start))
        .collect();
    assert_eq!(spans.len(), 2);
    assert!(fix.edits.iter().all(|(_, t)| t == "_written"));
}

#[test]
fn locals_that_hide_globals() {
    let src = "local print = function(...) end\nlocal function type() end\nprint(type)\nlocal function f(pairs) return pairs end\nf()";
    let mut e = Engine::new();
    // parameters don't count
    assert_eq!(
        lints(&mut e, src),
        ["shadowed-global: print", "shadowed-global: type"]
    );
}

#[test]
fn code_that_cant_run() {
    let src = "if math then
  error('yes')
  print(1)
  print(2)
end
local function f()
  error('no')
  return 1
end
local function g()
  do return end
  print(3)
end
local function h()
  local error = print
  error('fine')
  print(4)
end
f() g() h()
";
    let mut e = Engine::new();
    assert_eq!(
        lints(&mut e, src),
        [
            "unreachable: print(1)\n  print(2)",
            "unreachable: return 1",
            "unreachable: print(3)",
            "shadowed-global: error",
        ]
    );
}

const DEFS: &str = r#"
declare class Node
    Name: string
    @deprecated("Name") name: string
    function Destroy(self): ()
    @deprecated("Destroy") function Remove(self): ()
    @deprecated function Old(self): ()
end
declare class Part extends Node
    Size: number
end
declare Thing: { new: () -> Part }
@deprecated("task.wait") declare function wait(n: number?): number
@deprecated("Thing.new") declare function Thing.make(): Part
declare function spawn(): Part
"#;

#[test]
fn deprecated_things_from_definitions() {
    let mut e = Engine::new();
    e.load_definitions("defs.d.rhue", DEFS).unwrap();
    let src = "local p = spawn()
p:Remove()
p:Old()
print(p.name, p.Name)
wait(1)
local q = Thing.make()
q:Destroy()
";
    assert_eq!(
        lints(&mut e, src),
        [
            "deprecated: Remove",
            "deprecated: Old",
            "deprecated: name",
            "deprecated: wait",
            "deprecated: Thing.make",
        ]
    );
    let ds = e.lint("test", src);
    let remove = &ds[0];
    assert_eq!(
        remove.message,
        "'Remove' is deprecated, use 'Destroy' instead"
    );
    assert_eq!(remove.fixes[0].title, "Change to 'Destroy'");
    assert_eq!(ds[1].message, "'Old' is deprecated");
    assert!(ds[1].fixes.is_empty());
    assert_eq!(ds[4].fixes[0].edits[0].1, "Thing.new");
    // a script's own `wait` isn't the deprecated one
    assert_eq!(
        lints(&mut e, "local function wait() end\nwait()"),
        ["shadowed-global: wait"]
    );
}

#[test]
fn deprecated_needs_something_to_go_on() {
    let mut e = Engine::new();
    let err = e
        .load_definitions("bad.d.rhue", "@deprecated declare class A end")
        .unwrap_err();
    assert!(
        err.diagnostic()
            .message
            .contains("class can't be `@deprecated`")
    );
    let err = e
        .load_definitions(
            "bad.d.rhue",
            "declare class A @deprecated [string]: number end",
        )
        .unwrap_err();
    assert!(err.diagnostic().message.contains("indexer"));
    // and reloading without it takes it back
    e.load_definitions("a.d.rhue", "@deprecated declare function old(): ()")
        .unwrap();
    assert_eq!(lints(&mut e, "old()"), ["deprecated: old"]);
    e.load_definitions("a.d.rhue", "declare function old(): ()")
        .unwrap();
    assert!(lints(&mut e, "old()").is_empty());
}

#[test]
fn children_the_host_says_arent_there() {
    let mut e = Engine::new();
    e.load_definitions(
        "tree.d.rhue",
        "declare class Node\n    Parent: Node?\n    Name: string\n    [string]: Node\nend\ndeclare script: Node",
    )
    .unwrap();
    e.set_path_lookup(|_, path| match path {
        ["script"] | ["script", "Parent"] | ["script", "Parent", "Door"] => {
            PathType::Type("Node".into())
        }
        ["script", "Parent", _] => PathType::Missing(vec!["Door".into(), "Light".into()]),
        _ => PathType::Unknown,
    });
    let src = "local door = script.Parent.Doorr\nlocal ok = script.Parent.Door\nlocal unsure = script.Other\nprint(door, ok, unsure, script.Parent.Name)";
    assert_eq!(lints(&mut e, src), ["unknown-child: Doorr"]);
    let ds = e.lint("test", src);
    assert_eq!(ds[0].message, "'script.Parent' has nothing named 'Doorr'");
    assert_eq!(ds[0].fixes[0].title, "Change to 'Door'");
    // the declared type stays, no error from the checker
    assert!(e.check("test", &format!("--!strict\n{src}")).is_ok());
}

#[test]
fn turning_lints_off() {
    let src = "local a = 1\nlocal function f(b) end\nf()";
    let mut e = Engine::new();
    assert_eq!(lints(&mut e, src).len(), 2);
    assert!(lints(&mut e, &format!("--!nolint\n{src}")).is_empty());
    assert_eq!(
        lints(&mut e, &format!("--!strict\n--!nolint unused\n{src}")),
        ["unused-parameter: b"]
    );
    assert_eq!(
        lints(&mut e, &format!("--!nolint unused unused-parameter\n{src}")).len(),
        0
    );
    e.set_lint(Lint::UnusedParameter, false);
    assert_eq!(lints(&mut e, src), ["unused: a"]);
    e.set_lint(Lint::UnusedParameter, true);
    assert_eq!(lints(&mut e, src).len(), 2);
    for l in Lint::ALL {
        assert_eq!(Lint::from_code(l.code()), Some(l));
    }
}

#[test]
fn broken_code_gets_no_lints() {
    let mut e = Engine::new();
    assert!(lints(&mut e, "local x = ").is_empty());
    assert!(lints(&mut e, "break").is_empty());
}

#[test]
fn written_definitions_keep_deprecated() {
    let mut e = Engine::new();
    e.load_definitions("defs.d.rhue", DEFS).unwrap();
    let text = e.definitions();
    for line in [
        "@deprecated(\"Name\") name: string",
        "@deprecated(\"Destroy\") function Remove(self): ()",
        "@deprecated function Old(self): ()",
        "@deprecated(\"task.wait\") declare function wait(",
        "@deprecated(\"Thing.new\") declare function Thing.make(): Part",
    ] {
        assert!(text.contains(line), "{line} in\n{text}");
    }
    // and it loads back the same
    let mut again = Engine::new();
    again.load_definitions("again.d.rhue", &text).unwrap();
    assert_eq!(again.definitions(), text);
}

// ─ Deprecated From Rust ──────────────────────────────────────────────────────

struct Part;

fn parts(e: &mut Engine) {
    let base = e
        .define_class::<Part>("Base")
        .getter("Name", |_: &Part| "part")
        .getter("name", |_: &Part| "part")
        .deprecated("name", Some("Name"))
        .finish();
    e.define_class::<Part>("Body")
        .parent(&base)
        .property("MaxTorque", |_: &Part| 1.0, |_: &Part, _: f64| {})
        .property("maxTorque", |_: &Part| 1.0, |_: &Part, _: f64| {})
        .method("Spin", |_: &Part| {})
        .method("spin", |_: &Part| {})
        .deprecated("maxTorque", Some("MaxTorque"))
        .deprecated("spin", None)
        .finish();
    e.load_definitions("world.d.rhue", "declare body: Body")
        .unwrap();
}

#[test]
fn deprecated_members_from_class_builders() {
    let mut e = Engine::new();
    parts(&mut e);
    let src = "body.maxTorque = 5
print(body.MaxTorque, body.name, body.Name)
body:spin()
body:Spin()
";
    assert_eq!(
        lints(&mut e, src),
        [
            "deprecated: maxTorque",
            "deprecated: name",
            "deprecated: spin"
        ]
    );
    let ds = e.lint("test", src);
    assert_eq!(
        ds[0].message,
        "'maxTorque' is deprecated, use 'MaxTorque' instead"
    );
    assert_eq!(ds[0].fixes[0].edits[0].1, "MaxTorque");
    assert!(ds[2].fixes.is_empty());
    // and the definitions file says so
    let text = e.definitions();
    for line in [
        "@deprecated(\"Name\") read name: string",
        "@deprecated(\"MaxTorque\") maxTorque: number",
        "@deprecated function spin(self): ()",
    ] {
        assert!(text.contains(line), "{line} in\n{text}");
    }
}

#[test]
fn deprecated_globals_and_registered_types_from_rust() {
    #[derive(rhue::UserData, Clone)]
    struct Gauge {
        level: f64,
    }
    let mut e = Engine::new();
    e.register("wait", |_: f64| 0.0);
    e.deprecate_global("wait", Some("task.wait"));
    e.register_type::<Gauge>()
        .method("read", |g: &Gauge| g.level)
        .method("Read", |g: &Gauge| g.level)
        .deprecated("read", Some("Read"));
    e.load_definitions("g.d.rhue", "declare gauge: Gauge")
        .unwrap();
    assert_eq!(
        lints(&mut e, "wait(1)\nprint(gauge:read(), gauge:Read())"),
        ["deprecated: wait", "deprecated: read"]
    );
}

#[test]
#[should_panic(expected = "Body has no member 'maxTorque' to deprecate")]
fn deprecating_a_member_that_isnt_there() {
    let mut e = Engine::new();
    e.define_class::<Part>("Body")
        .deprecated("maxTorque", Some("MaxTorque"));
}
