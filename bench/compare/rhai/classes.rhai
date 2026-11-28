// No metatables or script operator overloading in Rhai: methods are function pointers on each object map, and + and == are method calls.
fn vec_new(x, y) { #{ x: x, y: y, plus: Fn("vec_plus"), same: Fn("vec_same"), len2: Fn("vec_len2") } }
fn vec_plus(b) { vec_new(this.x + b.x, this.y + b.y) }
fn vec_same(b) { this.x == b.x && this.y == b.y }
fn vec_len2() { this.x * this.x + this.y * this.y }
let acc = vec_new(0, 0);
let step = vec_new(1, -1);
let s = 0;
let same = 0;
for i in 1..=400000 {
    acc = acc.plus(step);
    s += acc.len2() % 13;
    if acc.same(vec_new(i, -i)) { same += 1; }
}
[s, same]
