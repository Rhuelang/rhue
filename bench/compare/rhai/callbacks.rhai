// `check` returns its first string rather than three (Rhai has no multiple returns); otherwise as callbacks.rhue.
fn each(t, f) {
    for i in 0..t.len() { f.call(t[i]); }
}
let items = [];
for i in 1..=200 { items.push(#{ name: "item" + i, value: i }); }
let total = 0;
let labels = 0;
for round in 1..=400 {
    for i in range(0, items.len(), 10) {
        let item = items[i];
        let describe = |prefix| prefix + ": " + item.name + " = " + item.value.to_string();
        let check = |x| if x.value > 100 { "big" } else { "small" };
        total += item.value * 2 + check.call(item).len();
        labels += if describe.call("label") != "" { 1 } else { 0 };
    }
    each(items, |x| total += x.value % 2);
}
[total, labels]
