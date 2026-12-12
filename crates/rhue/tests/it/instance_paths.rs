//! Reaching an object through a base class: what nonstrict lets through, and
//! hosts that say what's at a path (after 3.9).

use std::cell::RefCell;
use std::rc::Rc;

use rhue::{Engine, TypeMode};

const TREE: &str = "
declare class Node
    Name: string
    Parent: Node?
    function FindFirstChild(self, name: string): Node?
    function WaitForChild(self, name: string): Node
    @class(name) function IsA(self, name: string): boolean
    [string]: Node
end
declare class Part extends Node
    Anchored: boolean
    function Break(self): ()
end
declare class Model extends Node
    PrimaryPart: Part?
end
declare script: Node
declare loose: any
declare part: Part
declare function wantsPart(p: Part): ()
declare function wantsNode(n: Node): ()
declare function seen(f: (Node) -> ()): ()
declare pick: ((Part) -> string) & ((Node) -> number)
";

fn engine() -> Engine {
    let mut e = Engine::new();
    e.load_definitions("tree.d.rhue", TREE).unwrap();
    e
}

fn errors(e: &mut Engine, mode: &str, src: &str) -> Vec<String> {
    match e.check("t", &format!("--!{mode}\n{src}")) {
        Ok(()) => Vec::new(),
        Err(err) => err.diagnostics.into_iter().map(|d| d.message).collect(),
    }
}

/// An engine whose host says what `paths` are.
fn knowing(paths: &'static [(&str, &str)]) -> Engine {
    let mut e = engine();
    e.set_path_type_resolver(move |_, path| {
        let path = path.join(".");
        let found = paths.iter().find(|(p, _)| *p == path);
        found.map(|(_, t)| t.to_string())
    });
    e
}

// ─ Nonstrict ─────────────────────────────────────────────────────────────────

#[test]
fn nonstrict_uses_a_subclasss_members_through_the_base() {
    for src in [
        "script.Parent.Anchored = true",
        "script.Parent:Break()",
        "print(script.Parent.Anchored + 1)",
        "script.Door.Anchored = true",
        "script.Door:Break()",
        "script:FindFirstChild('Door').Anchored = true",
        "local name = 'Door' print(script[name] + 1)",
        "seen(function(n) n.Anchored = true n:Break() end)",
        "seen(function(p: Part) p:Break() end)",
        "wantsPart(script)",
        "wantsPart(script.Parent)",
        "wantsNode(script.Parent)",
        "local p: Part = script:WaitForChild('Door')",
    ] {
        assert_eq!(errors(&mut engine(), "nonstrict", src), [""; 0], "{src}");
    }
}

#[test]
fn nonstrict_still_checks_what_it_knows() {
    for (src, want) in [
        (
            "script.Name = 5",
            "Type 'number' could not be converted into 'string'",
        ),
        (
            "wantsPart(5)",
            "Type 'number' could not be converted into 'Part'",
        ),
        // nothing extends a Part
        ("part.Nope = 1", "Key 'Nope' not found in class 'Part'"),
        // a Part is never a Model
        (
            "local m: Model = part",
            "Type 'Part' could not be converted into 'Model'",
        ),
        // it's a Part from here on, whatever it came from
        (
            "local p: Part = script:WaitForChild('Door') p.Anchored = 5",
            "Type 'number' could not be converted into 'boolean'",
        ),
        (
            "local p: Part = part p = script:WaitForChild('Door') p.Anchored = 5",
            "Type 'number' could not be converted into 'boolean'",
        ),
        // only blames the field that can't work
        (
            "local t: { a: Part, b: string } = { a = script:WaitForChild('Door'), b = 1 }",
            "Type '{ a: Node, b: number }' could not be converted into '{ a: Part, b: string }': \
             field 'b' is 'number', expected 'string'",
        ),
    ] {
        assert_eq!(errors(&mut engine(), "nonstrict", src), [want], "{src}");
    }
}

#[test]
fn nonstrict_picks_the_overload_that_fits_first() {
    assert_eq!(
        errors(
            &mut engine(),
            "nonstrict",
            "local s: string = pick(script:WaitForChild('Door'))"
        ),
        ["Type 'number' could not be converted into 'string'"]
    );
}

#[test]
fn strict_still_wants_proof() {
    for (src, want) in [
        (
            "script.Parent.Anchored = true",
            "Value of type 'Node?' could be nil",
        ),
        (
            "script:WaitForChild('Door').Anchored = true",
            "Key 'Anchored' not found in class 'Node'",
        ),
        (
            "wantsPart(script)",
            "Type 'Node' could not be converted into 'Part'",
        ),
    ] {
        let got = errors(&mut engine(), "strict", src);
        assert_eq!(got.first().map(String::as_str), Some(want), "{src}");
    }
}

#[test]
fn a_class_that_got_another_parent_doesnt_count_for_the_old_one() {
    let mut e = Engine::new();
    e.load_definitions(
        "t.d.rhue",
        "declare class A end
         declare class B end
         declare class C extends A end
         declare a: A",
    )
    .unwrap();
    assert_eq!(errors(&mut e, "nonstrict", "a.x = 1"), [""; 0]);
    e.load_definitions("u.d.rhue", "declare class C extends B end")
        .unwrap();
    assert_eq!(
        errors(&mut e, "nonstrict", "a.x = 1"),
        ["Key 'x' not found in class 'A'"]
    );
}

// ─ Path Types ────────────────────────────────────────────────────────────────

#[test]
fn the_host_says_what_a_path_is() {
    let mut e = knowing(&[
        ("script.Parent", "Part"),
        ("script.Door", "Part"),
        ("loose.Door", "Part"),
    ]);
    for src in [
        "script.Parent.Anchored = true",
        "script.Parent:Break()",
        "local p = script.Parent p.Anchored = true",
        "local p: Part = script.Parent",
        "script:FindFirstChild('Door').Anchored = true",
        "script:WaitForChild('Door'):Break()",
        "local s = script s.Door.Anchored = true",
        "assert(script.Parent).Anchored = true",
        "seen(function() script.Parent.Anchored = true end)",
        "if script.Parent then script.Parent.Anchored = true end",
    ] {
        assert_eq!(errors(&mut e, "strict", src), [""; 0], "{src}");
    }
    for mode in ["strict", "nonstrict"] {
        for (src, want) in [
            (
                "script.Parent.Anchored = 5",
                "Type 'number' could not be converted into 'boolean'",
            ),
            (
                "script.Parent.Anchord = true",
                "Key 'Anchord' not found in class 'Part'",
            ),
            (
                "loose.Door.Anchored = 5",
                "Type 'number' could not be converted into 'boolean'",
            ),
        ] {
            assert_eq!(errors(&mut e, mode, src), [want], "{src}");
        }
    }
}

#[test]
fn the_host_can_say_what_the_global_is() {
    let mut e = knowing(&[("script", "Part")]);
    assert_eq!(errors(&mut e, "strict", "script.Anchored = true"), [""; 0]);
}

#[test]
fn any_locals_and_casts_are_left_alone() {
    let mut e = knowing(&[("script.Parent", "Part"), ("script.Parent.Door", "Part")]);
    for src in [
        "local p: any = script.Parent p.Door.Whatever = 1",
        "(script :: any).Parent.Whatever = 1",
    ] {
        assert_eq!(errors(&mut e, "strict", src), [""; 0], "{src}");
    }
    let src = "local p = script.Parent p.Door.Whatever = 1";
    assert_eq!(errors(&mut e, "nonstrict", src), [""; 0]);
}

#[test]
fn an_assigned_path_goes_back_to_its_declared_type() {
    let mut e = knowing(&[("script.Parent", "Part"), ("script.Parent.Door", "Part")]);
    for src in [
        "script.Parent = part.Parent
         script.Parent.Anchored = true",
        "local s = script
         s.Parent = part.Parent
         script.Parent.Anchored = true",
    ] {
        assert_eq!(
            errors(&mut e, "strict", src).first().map(String::as_str),
            Some("Value of type 'Node?' could be nil"),
            "{src}"
        );
    }
    let src = "script.Parent = script:WaitForChild('Other')
         script.Parent.Door.Anchored = true";
    assert_eq!(
        errors(&mut e, "strict", src),
        ["Key 'Anchored' not found in class 'Node'"]
    );
    // a member of it doesn't change what it is
    let src = "script.Parent.Anchored = true script.Parent.Anchored = false";
    assert_eq!(errors(&mut e, "strict", src), [""; 0]);
}

#[test]
fn isa_beats_what_the_host_said() {
    let mut e = knowing(&[("script.Parent", "Part")]);
    for src in [
        "if script.Parent:IsA('Model') then print(script.Parent.PrimaryPart) end",
        "local p = script.Parent if p:IsA('Model') then print(p.PrimaryPart) end",
    ] {
        assert_eq!(errors(&mut e, "strict", src), [""; 0], "{src}");
    }
}

#[test]
fn a_type_that_doesnt_resolve_is_the_declared_one() {
    let mut e = knowing(&[("script.Parent", "Nonsense"), ("script.Door", "{{{")]);
    assert_eq!(
        errors(&mut e, "strict", "local p: Part = script.Parent"),
        ["Type 'Node?' could not be converted into 'Part'"]
    );
    assert_eq!(
        errors(&mut e, "strict", "local p: Part = script.Door"),
        ["Type 'Node' could not be converted into 'Part'"]
    );
}

#[test]
fn paths_get_asked_about_once_and_only_where_an_object_could_be() {
    let mut e = engine();
    e.set_default_type_mode(TypeMode::Strict);
    let asked = Rc::new(RefCell::new(Vec::new()));
    let log = asked.clone();
    e.set_path_type_resolver(move |chunk, path| {
        log.borrow_mut()
            .push(format!("{chunk}: {}", path.join(".")));
        None
    });
    e.compile(
        "door",
        "print(script.Name, script.Door, script.Door.Name)
         local moved = script
         moved = script.Door
         print(moved.Door, math.pi)",
    )
    .unwrap();
    assert_eq!(*asked.borrow(), ["door: script", "door: script.Door"]);
}

#[cfg(feature = "tooling")]
#[test]
fn tooling_sees_path_types() {
    let mut e = engine();
    e.set_path_type_resolver(|chunk, path| {
        (chunk == "door" && path == ["script", "Parent"]).then(|| "Part".to_string())
    });
    let src = "local p = script.Parent";
    let at = Some(u32::try_from(src.len()).unwrap());
    let a = e.analyze_named("door", src, at);
    let names: Vec<_> = a.members.unwrap().into_iter().map(|(n, _)| n).collect();
    assert!(names.iter().any(|n| n == "Anchored"), "{names:?}");
    assert!(a.types.iter().any(|(_, t)| t == "Part"));
    // another script's `Parent` is something else
    let a = e.analyze_named("window", src, at);
    assert!(!a.types.iter().any(|(_, t)| t == "Part"));
}
