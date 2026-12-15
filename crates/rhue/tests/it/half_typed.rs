//! Analysis of files that don't parse yet: what's there still gets hover types,
//! definitions and an outline, and only the syntax errors get reported.

use rhue::{Engine, Span};

fn find(src: &str, needle: &str, nth: usize) -> Span {
    let at = src.match_indices(needle).nth(nth).expect("in the source").0;
    #[expect(clippy::cast_possible_truncation, reason = "test sources are small")]
    Span::new(at as u32, (at + needle.len()) as u32)
}

fn type_at(a: &rhue::Analysis, span: Span) -> Option<&str> {
    a.types
        .iter()
        .rev()
        .find(|(s, _)| *s == span)
        .map(|(_, t)| t.as_str())
}

#[test]
fn locals_survive_a_half_typed_line() {
    // (with `print(label)` next instead, it'd be `count.print(label)`)
    let src = "local count = 1
local label = 'x'
local y = count.
local z = label
";
    let a = Engine::new().analyze(src, None);
    assert_eq!(a.diagnostics.len(), 1, "{:?}", a.diagnostics);
    let names: Vec<&str> = a.locals.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["count", "label", "y", "z"]);
    // `label` on the last line still goes to its declaration
    let used = find(src, "label", 1);
    assert!(a.refs.contains(&(used, find(src, "label", 0))));
    assert_eq!(type_at(&a, find(src, "count", 1)), Some("number"));
}

#[test]
fn a_missing_end_keeps_the_function() {
    let src = "local function area(w: number, h: number)
  local a = w * h

local size = area(2, 3)
";
    let a = Engine::new().analyze(src, None);
    assert_eq!(a.diagnostics.len(), 1, "{:?}", a.diagnostics);
    assert!(
        a.diagnostics[0].message.contains("`end`"),
        "{}",
        a.diagnostics[0].message
    );
    let names: Vec<&str> = a.locals.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["area", "w", "h", "a", "size"]);
    assert_eq!(type_at(&a, find(src, "w", 1)), Some("number"));
}

#[test]
fn unfinished_calls_and_tables() {
    for src in [
        "local t = { a = 1, b = \nlocal n = 2\nprint(n)",
        "local n = 2\nprint(n, \n",
        "local n = 2\nlocal s = (n + \n",
        "local n = 2\nif n == then\n  print(n)\nend",
        "local n = 2\nlocal m = n:\n",
    ] {
        let a = Engine::new().analyze(src, None);
        assert!(!a.diagnostics.is_empty(), "{src}");
        assert!(
            a.locals.iter().any(|(n, _)| n == "n"),
            "lost `n` in {src:?}"
        );
        // later `n`s still refer to it
        let decl = a.locals.iter().find(|(n, _)| n == "n").unwrap().1;
        assert!(a.refs.iter().any(|(_, d)| *d == decl), "no refs in {src:?}");
    }
}

#[test]
fn type_errors_wait_for_the_syntax() {
    let src = "--!strict\nlocal n: number = 'one'\nlocal x = \n";
    let a = Engine::new().analyze(src, None);
    assert_eq!(a.diagnostics.len(), 1);
    assert!(
        a.diagnostics[0]
            .message
            .starts_with("expected an expression")
    );
    // fixed, the type error shows up
    let a = Engine::new().analyze("--!strict\nlocal _n: number = 'one'\n", None);
    assert_eq!(a.diagnostics.len(), 1);
    assert!(!a.diagnostics[0].message.starts_with("expected"));
}

#[test]
fn outline_of_a_broken_file() {
    let src =
        "local M = {}\nfunction M.greet(name: string)\n  print(name\nend\nfunction M.other()\n";
    let o = rhue::outline(src);
    let m = o.symbols.iter().find(|s| s.name == "M").expect("M");
    let kids: Vec<&str> = m.children.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(kids, ["greet", "other"]);
}

/// Every prefix of the examples, which is most of what a file looks like
/// while it's being typed. Nothing panics, and a prefix that parses gets the
/// same tree both ways.
#[test]
fn every_prefix_of_the_examples() {
    let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples");
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "rhue"))
        .collect();
    files.sort();
    assert!(!files.is_empty());
    let mut engine = Engine::new();
    for path in files {
        let src = std::fs::read_to_string(&path).unwrap();
        let ends: Vec<usize> = src
            .char_indices()
            .map(|(i, _)| i)
            .step_by(7)
            .chain([src.len()])
            .collect();
        for end in ends {
            let prefix = &src[..end];
            let (tree, errors) = rhue_parser::parse_chunk_partial(prefix);
            match rhue_parser::parse_chunk(prefix) {
                Ok(full) => {
                    assert!(errors.is_empty());
                    assert_eq!(full, tree);
                }
                // the partial parse gets past lexer errors, so it can have more
                Err(full) => assert!(
                    full.iter().all(|d| errors.contains(d)),
                    "{}:{end}",
                    path.display()
                ),
            }
            engine.analyze(prefix, None);
            rhue::outline(prefix);
        }
    }
}
