// No table.create/table.move in Rhai: pad, extract and append do the bulk copies, shift+push slides the window.
let total = 0;
for r in 1..=1000 {
    let t = [];
    t.pad(100, 1);
    for i in 0..100 { t[i] = i; }
    let copy = t.extract(0, 100);
    for i in 0..copy.len() { total += copy[i]; }
}
let shifted = 0;
let window = [];
window.pad(1000, 0);
for i in 0..1000 { window[i] = i + 1; }
for r in 1..=500 {
    window.shift();
    window.push(0);
    shifted += window[0];
}
let queue = [];
for i in 1..=2500 { queue.push(i % 2); }
let ones = 0;
for v in queue { ones += v; }
let merged = [1, 2, 3].extract(0, 3);
merged.append([70, 1]);
let merged_sum = 0;
for v in merged { merged_sum += v; }
[total, shifted, ones, merged_sum]
