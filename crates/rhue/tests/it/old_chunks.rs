//! U-10: chunks saved by older releases still load. The files in
//! `tests/chunks` are `saved.rhue` compiled by each release's own `rhue compile
//! --strict`, so they're the real bytes and not this build's with the version
//! byte swapped. A format only stops loading in a major (see docs/embedding.md).

use rhue::Engine;
use rhue_bytecode::{FORMAT_VERSION, MAGIC, OLDEST_FORMAT};

const SAVED: &[(&str, u8, &[u8])] = &[
    ("3.0.0", 4, include_bytes!("../chunks/v3.0.0.rhuec")),
    ("3.1.0", 5, include_bytes!("../chunks/v3.1.0.rhuec")),
    ("3.2.0", 6, include_bytes!("../chunks/v3.2.0.rhuec")),
    ("3.14.3", 7, include_bytes!("../chunks/v3.14.3.rhuec")),
];

const RAN: &str = "6 6,7,8 -1 3 done";

#[test]
fn each_release_saved_the_format_we_think() {
    for &(release, format, bytes) in SAVED {
        assert_eq!(bytes[MAGIC.len()], format, "{release}");
        assert!(
            (OLDEST_FORMAT..=FORMAT_VERSION).contains(&format),
            "{release}"
        );
    }
}

#[test]
fn old_chunks_still_run() {
    for &(release, _, bytes) in SAVED {
        let mut e = Engine::new();
        e.add_module_bytes("saved", bytes)
            .unwrap_or_else(|err| panic!("{release}: {err}"));
        let got: String = e.eval_as("return require('saved').run()").unwrap();
        assert_eq!(got, RAN, "{release}");
        // the class still works from outside
        let n: f64 = e
            .eval_as("local c = require('saved').Counter.new(2) c:bump() return c:bump()")
            .unwrap();
        assert_eq!(n, 4.0, "{release}");
    }
}

#[test]
fn old_chunks_keep_their_types() {
    for &(release, _, bytes) in SAVED {
        let mut e = Engine::new();
        e.add_module_bytes("saved", bytes).unwrap();
        e.check(
            "ok.rhue",
            "--!strict
local s: string = require('saved').run()",
        )
        .unwrap_or_else(|err| panic!("{release}: {err}"));
        let err = e
            .check(
                "bad.rhue",
                "--!strict
local c = require('saved').Counter.new(1)
c:bump('x')",
            )
            .unwrap_err();
        assert!(err.to_string().contains("argument"), "{release}: {err}");
    }
}

#[test]
fn old_chunks_load_as_the_main_chunk() {
    for &(release, _, bytes) in SAVED {
        let mut e = Engine::new();
        let chunk = e
            .load(bytes)
            .unwrap_or_else(|err| panic!("{release}: {err}"));
        e.run(&chunk).unwrap();
    }
}

#[test]
fn every_format_has_a_saved_chunk() {
    // one chunk per format from OLDEST_FORMAT up. a branch that bumps
    // FORMAT_VERSION can't have one for the new format yet, so the newest can
    // be one behind. after the release that first writes it, compile saved.rhue
    // with that release (from inside tests/chunks, so the name stays
    // saved.rhue) and add it to SAVED
    let formats: Vec<u8> = SAVED.iter().map(|s| s.1).collect();
    let newest = *formats.last().unwrap();
    assert_eq!(formats, (OLDEST_FORMAT..=newest).collect::<Vec<_>>());
    assert!(
        newest + 1 >= FORMAT_VERSION,
        "no saved chunk for format {} yet",
        newest + 1
    );
}

#[test]
fn saved_rhue_still_runs_from_source() {
    let mut e = Engine::new();
    e.add_module("saved", include_str!("../chunks/saved.rhue"));
    let got: String = e.eval_as("return require('saved').run()").unwrap();
    assert_eq!(got, RAN);
}
