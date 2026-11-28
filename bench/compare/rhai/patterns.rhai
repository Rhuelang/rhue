// No Lua patterns in Rhai: match, gmatch and gsub are hand-rolled scans over each line's chars, building the same captures and strings.
fn is_alpha(c) { (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') }
fn is_digit(c) { c >= '0' && c <= '9' }
fn is_space(c) { c == ' ' || c == '\t' }
// ^(%w+)%s*=%s*(.-)%s*;  -> [k, v], or () on no match
fn match_kv(line, cs) {
    let n = cs.len();
    let i = 0;
    while i < n && (is_alpha(cs[i]) || is_digit(cs[i])) { i += 1; }
    if i == 0 { return (); }
    let k = line.sub_string(0, i);
    while i < n && is_space(cs[i]) { i += 1; }
    if i >= n || cs[i] != '=' { return (); }
    i += 1;
    while i < n && is_space(cs[i]) { i += 1; }
    let start = i;
    let p = start;
    while p < n && cs[p] != ';' { p += 1; }
    if p >= n { return (); }
    let e = p;
    while e > start && is_space(cs[e - 1]) { e -= 1; }
    [k, line.sub_string(start, e - start)]
}
// gmatch("%a+")
fn count_words(cs) {
    let n = cs.len();
    let words = 0;
    let i = 0;
    while i < n {
        if is_alpha(cs[i]) {
            let s = i;
            while i < n && is_alpha(cs[i]) { i += 1; }
            let w = cs.extract(s, i - s);
            words += 1;
        } else { i += 1; }
    }
    words
}
// gsub("%d+", function(d) return #d end) -> [string, count]
fn gsub_digits(cs) {
    let n = cs.len();
    let out = "";
    let count = 0;
    let i = 0;
    while i < n {
        if is_digit(cs[i]) {
            let s = i;
            while i < n && is_digit(cs[i]) { i += 1; }
            out += (i - s).to_string();
            count += 1;
        } else {
            out += cs[i];
            i += 1;
        }
    }
    [out, count]
}
// gsub("flag", "f") -> [string, count]
fn gsub_flag(line) {
    let out = "";
    let count = 0;
    let from = 0;
    loop {
        let at = line.index_of("flag", from);
        if at < 0 { break; }
        out += line.sub_string(from, at - from) + "f";
        count += 1;
        from = at + 4;
    }
    out += line.sub_string(from);
    [out, count]
}
let lines = [];
for i in 1..=40000 { lines.push(`key${i % 97} = value ${i} ; flag${i % 3}`); }
let parsed = 0;
let words = 0;
let rewrites = 0;
for line in lines {
    let cs = line.to_chars();
    let kv = match_kv(line, cs);
    if kv != () { parsed += 1; }
    words += count_words(cs);
    let n = gsub_digits(cs)[1];
    let m = gsub_flag(line)[1];
    rewrites += n - m;
}
[parsed, words, rewrites]
