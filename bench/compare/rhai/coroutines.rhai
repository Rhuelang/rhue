// No coroutines in Rhai: the generator is a closure over its counter called until it returns (), the ping-pong a closure call.
fn range(n) {
    let i = 0;
    || { if i < n { i += 1; i } else { () } }
}
let next = range(300000);
let sum = 0;
loop {
    let i = next.call();
    if i == () { break; }
    sum += i;
}
let pong = |v| v + 1;
let v = 0;
for r in 1..=150000 { v = pong.call(v); }
[sum, v * 2]
