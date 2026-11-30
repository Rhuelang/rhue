//! How long the collector stops a script, the full collector against the
//! incremental one.
//!
//! ```text
//! cargo run --release -p rhue --example gc_pause -- [LIVE]
//! ```
//!
//! Keeps `LIVE` tables alive (default 300000) and runs a few hundred "frames"
//! that each make garbage, the way a game's update loop does. Reports the
//! slowest frame, which is where a collection landed, and the total.

use std::time::{Duration, Instant};

use rhue::Engine;

const FRAMES: usize = 600;

fn run(live: usize, incremental: bool) -> (Duration, Duration, u64) {
    let mut engine = Engine::new();
    engine.set_incremental_gc(incremental);
    engine
        .eval(&format!(
            "keep = {{}}
             for i = 1, {live} do keep[i] = {{i, tostring(i)}} end
             function frame(n)
                 for i = 1, 2000 do
                     local t = {{n, i, {{i}}}}
                 end
                 -- and a few writes into the old stuff
                 for i = 1, 50 do keep[(n * 50 + i) % {live} + 1][1] = {{n}} end
             end"
        ))
        .expect("setup");
    let frame = engine.global("frame");
    // a round first, so the heap's slabs have grown as big as they'll get
    // (growing one copies it, a stop that isn't the collector's)
    for n in 0..FRAMES {
        engine.call_value::<()>(&frame, n as f64).expect("frame");
    }
    // then from a clean heap, so both runs see the same thing
    engine.gc();
    let before = engine.heap_stats().collections;
    let mut worst = Duration::ZERO;
    let start = Instant::now();
    for n in 0..FRAMES {
        let t = Instant::now();
        engine.call_value::<()>(&frame, n as f64).expect("frame");
        worst = worst.max(t.elapsed());
    }
    let total = start.elapsed();
    (worst, total, engine.heap_stats().collections - before)
}

fn main() {
    let live = std::env::args()
        .nth(1)
        .map_or(300_000, |s| s.parse().expect("LIVE is a number"));
    println!("{live} live tables, {FRAMES} frames");
    println!(
        "{:<12} {:>14} {:>12} {:>12}",
        "collector", "slowest frame", "total", "cycles"
    );
    for (name, incremental) in [("full", false), ("incremental", true)] {
        let (worst, total, cycles) = run(live, incremental);
        println!(
            "{name:<12} {:>12.2}ms {:>10.1}ms {cycles:>12}",
            worst.as_secs_f64() * 1000.0,
            total.as_secs_f64() * 1000.0
        );
    }
}
