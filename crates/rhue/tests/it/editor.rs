//! The editor features on `Engine`, by byte offset.

use rhue::{CompletionKind, Engine, RenameError};

/// The source minus its `|`, and where the `|` was.
fn at(src: &str) -> (String, usize) {
    let i = src.find('|').expect("a | in the source");
    (src.replacen('|', "", 1), i)
}

fn slice(src: &str, s: rhue::Span) -> &str {
    &src[s.start as usize..s.end as usize]
}

#[test]
fn completions_after_a_dot_are_members() {
    let (src, i) = at("local t = { count = 1, add = function(a: number) end }\nt.|");
    let mut e = Engine::new();
    let items = e.completions("", &src, i);
    let names: Vec<(&str, CompletionKind)> =
        items.iter().map(|c| (c.name.as_str(), c.kind)).collect();
    assert!(
        names.contains(&("count", CompletionKind::Field)),
        "{names:?}"
    );
    assert!(
        names.contains(&("add", CompletionKind::Function)),
        "{names:?}"
    );
    assert!(items.iter().all(|c| c.kind != CompletionKind::Keyword));
}

#[test]
fn completions_after_a_colon_are_methods() {
    let (src, i) = at("local s = \"hi\"\ns:up|");
    let mut e = Engine::new();
    let items = e.completions("", &src, i);
    assert!(
        items
            .iter()
            .any(|c| c.name == "upper" && c.kind == CompletionKind::Method)
    );
    assert!(items.iter().all(|c| c.kind == CompletionKind::Method));
}

#[test]
fn completions_elsewhere_are_locals_above_globals_and_keywords() {
    let (src, i) = at("local first = 1\nlocal function go() end\nprint(|)\nlocal later = 2");
    let mut e = Engine::new();
    let items = e.completions("", &src, i);
    let kind = |n: &str| items.iter().find(|c| c.name == n).map(|c| c.kind);
    assert_eq!(kind("first"), Some(CompletionKind::Variable));
    assert_eq!(kind("go"), Some(CompletionKind::Function));
    assert_eq!(kind("later"), None);
    assert_eq!(kind("math"), Some(CompletionKind::Module));
    assert_eq!(kind("local"), Some(CompletionKind::Keyword));
    assert_eq!(
        items
            .iter()
            .find(|c| c.name == "first")
            .and_then(|c| c.ty.as_deref()),
        Some("number")
    );
}

#[test]
fn signature_help_names_the_parameters_of_a_local_function() {
    let (src, i) =
        at("local function move(x: number, y: number): boolean return true end\nmove(1, |");
    let mut e = Engine::new();
    let help = e.signature_help("", &src, i).expect("a call");
    assert_eq!(help.signatures.len(), 1);
    let sig = &help.signatures[0];
    assert_eq!(sig.label, "move(x: number, y: number) -> boolean");
    let params: Vec<&str> = sig
        .parameters
        .iter()
        .map(|r| &sig.label[r.clone()])
        .collect();
    assert_eq!(params, ["x: number", "y: number"]);
    assert_eq!(help.active_parameter, 1);
}

#[test]
fn signature_help_finds_names_through_the_local_not_the_text() {
    // a different `f` declared first shouldn't lend its names
    let (src, i) =
        at("do local function f(wrong) end end\nlocal f = function(right: string) end\nf(|)");
    let mut e = Engine::new();
    let help = e.signature_help("", &src, i).expect("a call");
    assert_eq!(help.signatures[0].label, "f(right: string)");
}

#[test]
fn signature_help_drops_self_for_methods() {
    let (src, i) = at("local M = {}\nfunction M:greet(name: string) end\nM:greet(|)");
    let mut e = Engine::new();
    let help = e.signature_help("", &src, i).expect("a call");
    assert_eq!(help.signatures[0].label, "M:greet(name: string)");
    assert_eq!(help.active_parameter, 0);
}

#[test]
fn signature_help_lists_overloads() {
    let mut e = Engine::new();
    e.load_definitions(
        "api.d.rhue",
        "declare function pick(n: number): number\ndeclare function pick(s: string, t: string): string\n",
    )
    .expect("definitions");
    let (src, i) = at("pick(\"a\", |)");
    let Some(help) = e.signature_help("", &src, i) else {
        panic!("no help");
    };
    assert_eq!(help.signatures.len(), 2, "{help:?}");
    assert_eq!(help.active_signature, 1, "{help:?}");
    assert_eq!(help.active_parameter, 1);
}

#[test]
fn definition_and_references_by_offset() {
    let src = "local n = 1\nprint(n + n)\nlocal m = n";
    let mut e = Engine::new();
    let a = e.analyze(src, None);
    let use_at = src.rfind('n').unwrap();
    let decl = a.declaration_at(use_at).expect("a local");
    assert_eq!(decl.start, 6);
    let refs: Vec<u32> = a.references(use_at).iter().map(|s| s.start).collect();
    assert_eq!(refs.len(), 4);
    assert_eq!(refs[0], 6);
    assert!(a.references(src.find("print").unwrap()).is_empty());
    let (span, ty) = a.type_at(use_at).expect("a type");
    assert_eq!((slice(src, span), ty), ("n", "number"));
}

#[test]
fn rename_gives_edits_or_why_not() {
    let src = "local count = 1\nlocal other = 2\nprint(count + other)";
    let mut e = Engine::new();
    let i = src.rfind("count").unwrap();
    let edits = e.rename("", src, i, "total").expect("a rename");
    let spans: Vec<&str> = edits.iter().map(|(s, _)| slice(src, *s)).collect();
    assert_eq!(spans, ["count", "count"]);
    assert!(edits.iter().all(|(_, n)| n == "total"));
    assert_eq!(
        e.rename("", src, i, "other"),
        Err(RenameError::WouldShadow("other".into()))
    );
    assert_eq!(
        e.rename("", src, i, "end"),
        Err(RenameError::NotAName("end".into()))
    );
    assert_eq!(
        e.rename("", src, src.find("print").unwrap(), "x"),
        Err(RenameError::NotALocal)
    );
}

#[test]
fn analysis_has_the_lints_after_the_errors() {
    let mut e = Engine::new();
    let a = e.analyze("--!strict\nlocal n: number = 'x'\nlocal unused = 1", None);
    let codes: Vec<Option<&str>> = a.diagnostics.iter().map(|d| d.code).collect();
    assert_eq!(codes, [None, Some("unused"), Some("unused")]);
    e.set_lint(rhue::Lint::Unused, false);
    let a = e.analyze("--!strict\nlocal n: number = 'x'", None);
    assert_eq!(a.diagnostics.len(), 1);
}
