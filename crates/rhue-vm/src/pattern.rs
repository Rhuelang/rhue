//! Lua 5.4 patterns, ported from `lstrlib.c`: character classes (`%a %c %d %g
//! %l %p %s %u %w %x`, upper case for the complement), sets (`[a-z%d]`,
//! `[^...]`), `.`, the quantifiers `* + - ?`, anchors, captures (position
//! captures `()` too), back-references `%1`-`%9`, `%bxy` and the frontier
//! `%f[set]`.
//!
//! Matching works on bytes like Lua's, so classes only know ASCII and `.`
//! matches one byte of a multi-byte character. The matcher backtracks
//! recursively with a depth limit ("pattern too complex"), same as Lua's.
//! Every attempt it makes gets charged to the script's instruction budget
//! through a [`Meter`], since a few `.-` in a row can backtrack for a very long
//! time. Plain scans (how far `.*` reaches, `%b`, looking for where a match can
//! start) are cheaper per byte, they get charged for every 16 of them.

use crate::Meter;

/// How many captures a pattern can have.
pub const MAX_CAPTURES: usize = 32;
/// How deep the matcher can recurse.
const MAX_DEPTH: usize = 200;

/// How many bytes of a plain scan cost what one attempt does.
const SCAN: usize = 16;
/// How far a scan goes before it's charged (a multiple of [`SCAN`]). Whatever's
/// left at the end is free, it's less work than the attempt around it.
const SCAN_CHUNK: usize = 256;

/// Patterns from this long on get their literal parts counted too, in a shorter
/// one they can't add up to more than a few attempts.
const LONG_PATTERN: usize = 64;

const ESC: u8 = b'%';
const SPECIALS: &[u8] = b"^$*+?.([%-";

/// A capture: a byte range of the subject, or a position (`()`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capture {
    Str(usize, usize),
    /// 0-based byte offset (scripts see it 1-based).
    Pos(usize),
}

#[derive(Clone, Copy)]
enum Len {
    Unfinished,
    Position,
    Closed(usize),
}

pub struct Matcher<'a> {
    src: &'a [u8],
    pat: &'a [u8],
    pub(crate) meter: &'a Meter,
    /// Steps taken out of the meter and not spent yet.
    fuel: u32,
    /// Whether the pattern's long enough for its literal parts to add up.
    long: bool,
    /// Items matched in a [`long`](Self::long) pattern, charged every
    /// [`SCAN`].
    items: usize,
    depth: usize,
    level: usize,
    caps: [(usize, Len); MAX_CAPTURES],
}

type M = Result<Option<usize>, String>;

/// What the subject has to have where a match starts, from the pattern's first
/// item, so the places it can't start get skipped without trying them.
#[derive(Clone, Copy)]
pub enum Start {
    /// Could start anywhere (or the first item can match nothing).
    Anywhere,
    Byte(u8),
    /// `%a` and friends.
    Class(u8),
    /// `[...]`, from the `[` to one past the `]`.
    Set(usize, usize),
}

impl Drop for Matcher<'_> {
    fn drop(&mut self) {
        self.meter.give_back(self.fuel);
    }
}

/// Whether `pat` needs the pattern matcher (has a special character).
pub fn has_specials(pat: &[u8]) -> bool {
    pat.iter().any(|c| SPECIALS.contains(c))
}

impl<'a> Matcher<'a> {
    pub fn new(src: &'a [u8], pat: &'a [u8], meter: &'a Meter) -> Self {
        Matcher {
            src,
            pat,
            meter,
            fuel: 0,
            long: pat.len() >= LONG_PATTERN,
            items: 0,
            depth: MAX_DEPTH,
            level: 0,
            caps: [(0, Len::Unfinished); MAX_CAPTURES],
        }
    }

    /// Tries to match the pattern from its byte `p` against the subject at byte
    /// `s`. Gives the end of the match, if there is one.
    pub fn try_at(&mut self, s: usize, p: usize) -> M {
        self.level = 0;
        self.depth = MAX_DEPTH;
        self.do_match(s, p)
    }

    /// Where matches of the pattern from its byte `p` can start (see
    /// [`Start`]). A malformed first item says anywhere, the match itself
    /// reports it.
    pub fn start(&self, p: usize) -> Start {
        let Some(&c) = self.pat.get(p) else {
            return Start::Anywhere;
        };
        let ep = match c {
            b'(' | b'.' => return Start::Anywhere,
            b'$' if p + 1 == self.pat.len() => return Start::Anywhere,
            ESC => match self.pat.get(p + 1) {
                None | Some(b'b' | b'f' | b'0'..=b'9') => return Start::Anywhere,
                Some(_) => p + 2,
            },
            b'[' => match self.class_end(p) {
                Ok(ep) => ep,
                Err(_) => return Start::Anywhere,
            },
            _ => p + 1,
        };
        // a quantifier that takes zero of it means the next item could start
        if matches!(self.pat_at(ep), b'*' | b'-' | b'?') {
            return Start::Anywhere;
        }
        match c {
            ESC => Start::Class(self.pat[p + 1]),
            b'[' => Start::Set(p, ep),
            _ => Start::Byte(c),
        }
    }

    /// The first byte from `s` on where a match could start, `None` if there's
    /// nowhere left. [`Start::Anywhere`] gives `s` back, even past the end,
    /// since an empty match can go there.
    pub fn next_start(&mut self, start: Start, s: usize) -> M {
        let at = match start {
            Start::Anywhere => return Ok(Some(s)),
            // a byte is a lot quicker to look for than anything else
            Start::Byte(b) => {
                let (chunk, cost) = (SCAN_CHUNK * 16, SCAN_CHUNK / SCAN);
                self.scan(s, chunk, cost, |_, c| c == b)?
            }
            Start::Class(class) => self.scan_class(s, class, true)?,
            Start::Set(p, ep) => {
                let (chunk, cost) = scan_cost(ep - p);
                self.scan(s, chunk, cost, |m, c| m.match_bracket(c, p, ep - 1))?
            }
        };
        Ok((at < self.src.len()).then_some(at))
    }

    /// [`scan`](Self::scan) for the first byte that's in the class `%x` (or
    /// isn't).
    fn scan_class(&mut self, s: usize, class: u8, inside: bool) -> Result<usize, String> {
        let (chunk, cost) = scan_cost(1);
        match class_bit(class) {
            Some((bit, not)) => {
                let want = inside != not;
                self.scan(s, chunk, cost, |_, c| {
                    (CLASSES[c as usize] & bit != 0) == want
                })
            }
            None => self.scan(s, chunk, cost, |_, c| (c == class) == inside),
        }
    }

    /// The first byte from `s` on that `stop` is true for, or the end of the
    /// subject. Charges `cost` for every `chunk` bytes.
    #[inline(always)]
    fn scan(
        &mut self,
        mut s: usize,
        chunk: usize,
        cost: usize,
        stop: impl Fn(&Self, u8) -> bool,
    ) -> Result<usize, String> {
        let src = self.src;
        while let Some(rest) = src.get(s..) {
            let part = &rest[..rest.len().min(chunk)];
            if let Some(i) = part.iter().position(|&c| stop(self, c)) {
                return Ok(s + i);
            }
            s += part.len();
            if part.len() < chunk {
                break;
            }
            self.spend(cost)?;
        }
        Ok(s)
    }

    /// One more item of a long pattern matched.
    #[cold]
    fn long_step(&mut self) -> Result<(), String> {
        self.items += 1;
        if self.items.is_multiple_of(SCAN) {
            self.spend(1)?;
        }
        Ok(())
    }

    /// Charges `n` steps at once.
    fn spend(&mut self, n: usize) -> Result<(), String> {
        let mut n = u32::try_from(n).unwrap_or(u32::MAX);
        while n > self.fuel {
            n -= self.fuel;
            self.fuel = 0;
            self.fuel = self.meter.take_chunk()?;
        }
        self.fuel -= n;
        Ok(())
    }

    /// The pattern's own captures from the last match (none if it has no
    /// parentheses).
    pub fn explicit_captures(&self) -> Result<Vec<Capture>, String> {
        (0..self.level).map(|i| self.capture(i)).collect()
    }

    /// The captures of the last match from `s` to `e`, or the whole match if
    /// the pattern has none.
    pub fn captures(&self, s: usize, e: usize) -> Result<Vec<Capture>, String> {
        if self.level == 0 {
            return Ok(vec![Capture::Str(s, e)]);
        }
        (0..self.level).map(|i| self.capture(i)).collect()
    }

    /// The first capture (or the whole match), what `gsub` indexes a
    /// replacement table with.
    pub fn first_capture(&self, s: usize, e: usize) -> Result<Capture, String> {
        if self.level == 0 {
            Ok(Capture::Str(s, e))
        } else {
            self.capture(0)
        }
    }

    /// Capture `i` (0-based). `%0` in a replacement is the whole match.
    pub fn capture_or_whole(&self, i: usize, s: usize, e: usize) -> Result<Capture, String> {
        if i == 0 && self.level == 0 {
            return Ok(Capture::Str(s, e));
        }
        if i >= self.level {
            return Err(format!("invalid capture index %{}", i + 1));
        }
        self.capture(i)
    }

    fn capture(&self, i: usize) -> Result<Capture, String> {
        let (init, len) = self.caps[i];
        match len {
            Len::Unfinished => Err("unfinished capture".into()),
            Len::Position => Ok(Capture::Pos(init)),
            Len::Closed(n) => Ok(Capture::Str(init, init + n)),
        }
    }

    fn pat_at(&self, p: usize) -> u8 {
        self.pat.get(p).copied().unwrap_or(0)
    }

    fn src_at(&self, s: usize) -> u8 {
        self.src.get(s).copied().unwrap_or(0)
    }

    fn do_match(&mut self, s: usize, p: usize) -> M {
        if self.fuel == 0 {
            self.fuel = self.meter.take_chunk()?;
        }
        self.fuel -= 1;
        if self.depth == 0 {
            return Err("pattern too complex".into());
        }
        self.depth -= 1;
        let r = self.match_inner(s, p);
        self.depth += 1;
        r
    }

    fn match_inner(&mut self, mut s: usize, mut p: usize) -> M {
        loop {
            if p == self.pat.len() {
                return Ok(Some(s));
            }
            match self.pat[p] {
                b'(' => {
                    return if self.pat_at(p + 1) == b')' {
                        self.start_capture(s, p + 2, Len::Position)
                    } else {
                        self.start_capture(s, p + 1, Len::Unfinished)
                    };
                }
                b')' => return self.end_capture(s, p + 1),
                b'$' if p + 1 == self.pat.len() => {
                    return Ok((s == self.src.len()).then_some(s));
                }
                ESC if self.pat_at(p + 1) == b'b' => match self.match_balance(s, p + 2)? {
                    Some(e) => {
                        s = e;
                        p += 4;
                        continue;
                    }
                    None => return Ok(None),
                },
                ESC if self.pat_at(p + 1) == b'f' => {
                    p += 2;
                    if self.pat_at(p) != b'[' {
                        return Err("missing '[' after '%f' in pattern".into());
                    }
                    let ep = self.class_end(p)?;
                    self.spend(check_cost(ep - p))?;
                    let prev = if s == 0 { 0 } else { self.src[s - 1] };
                    let cur = self.src_at(s);
                    if !self.match_bracket(prev, p, ep - 1) && self.match_bracket(cur, p, ep - 1) {
                        p = ep;
                        continue;
                    }
                    return Ok(None);
                }
                ESC if self.pat_at(p + 1).is_ascii_digit() => {
                    match self.match_capture(s, self.pat_at(p + 1))? {
                        Some(e) => {
                            s = e;
                            p += 2;
                            continue;
                        }
                        None => return Ok(None),
                    }
                }
                _ => {
                    let ep = self.class_end(p)?;
                    if ep - p >= LONG_SET {
                        self.spend(check_cost(ep - p))?;
                    }
                    let next = self.pat_at(ep);
                    if !self.single_match(s, p, ep) {
                        if matches!(next, b'*' | b'?' | b'-') && ep < self.pat.len() {
                            p = ep + 1;
                            continue;
                        }
                        return Ok(None);
                    }
                    match next {
                        b'?' if ep < self.pat.len() => {
                            if let Some(e) = self.do_match(s + 1, ep + 1)? {
                                return Ok(Some(e));
                            }
                            p = ep + 1;
                        }
                        b'+' if ep < self.pat.len() => return self.max_expand(s + 1, p, ep),
                        b'*' if ep < self.pat.len() => return self.max_expand(s, p, ep),
                        b'-' if ep < self.pat.len() => return self.min_expand(s, p, ep),
                        _ => {
                            s += 1;
                            p = ep;
                            // a long run of these goes around here without
                            // recursing
                            if self.long {
                                self.long_step()?;
                            }
                        }
                    }
                }
            }
        }
    }

    /// One past the end of the single-character class at `p`.
    fn class_end(&self, mut p: usize) -> Result<usize, String> {
        let c = self.pat[p];
        p += 1;
        if c == ESC {
            if p >= self.pat.len() {
                return Err("malformed pattern (ends with '%')".into());
            }
            return Ok(p + 1);
        }
        if c == b'[' {
            if self.pat_at(p) == b'^' {
                p += 1;
            }
            // look for the `]`, the first character might be a `]` itself
            loop {
                if p >= self.pat.len() {
                    return Err("malformed pattern (missing ']')".into());
                }
                let c = self.pat[p];
                p += 1;
                if c == ESC && p < self.pat.len() {
                    p += 1;
                }
                if self.pat_at(p) == b']' {
                    break;
                }
            }
            return Ok(p + 1);
        }
        Ok(p)
    }

    fn single_match(&self, s: usize, p: usize, ep: usize) -> bool {
        let Some(&c) = self.src.get(s) else {
            return false;
        };
        match self.pat[p] {
            b'.' => true,
            ESC => match_class(c, self.pat[p + 1]),
            b'[' => self.match_bracket(c, p, ep - 1),
            pc => pc == c,
        }
    }

    /// `c` against the set `[...]` from `p` (the `[`) to `ec` (the `]`).
    fn match_bracket(&self, c: u8, mut p: usize, ec: usize) -> bool {
        let mut sig = true;
        if self.pat_at(p + 1) == b'^' {
            sig = false;
            p += 1;
        }
        p += 1;
        while p < ec {
            if self.pat[p] == ESC {
                p += 1;
                if match_class(c, self.pat_at(p)) {
                    return sig;
                }
            } else if self.pat_at(p + 1) == b'-' && p + 2 < ec {
                if self.pat[p] <= c && c <= self.pat[p + 2] {
                    return sig;
                }
                p += 2;
            } else if self.pat[p] == c {
                return sig;
            }
            p += 1;
        }
        !sig
    }

    fn max_expand(&mut self, s: usize, p: usize, ep: usize) -> M {
        // how far it goes, one scan instead of a `single_match` for each
        let (chunk, cost) = scan_cost(ep - p);
        let end = match self.pat[p] {
            b'.' => self.src.len().max(s),
            ESC => self.scan_class(s, self.pat[p + 1], false)?,
            b'[' => self.scan(s, chunk, cost, |m, c| !m.match_bracket(c, p, ep - 1))?,
            b => self.scan(s, chunk, cost, |_, c| c != b)?,
        };
        let mut i = end - s;
        loop {
            if let Some(e) = self.do_match(s + i, ep + 1)? {
                return Ok(Some(e));
            }
            if i == 0 {
                return Ok(None);
            }
            i -= 1;
        }
    }

    fn min_expand(&mut self, mut s: usize, p: usize, ep: usize) -> M {
        let cost = check_cost(ep - p);
        loop {
            if cost > 0 {
                self.spend(cost)?;
            }
            if let Some(e) = self.do_match(s, ep + 1)? {
                return Ok(Some(e));
            }
            if self.single_match(s, p, ep) {
                s += 1;
            } else {
                return Ok(None);
            }
        }
    }

    fn start_capture(&mut self, s: usize, p: usize, what: Len) -> M {
        if self.level >= MAX_CAPTURES {
            return Err("too many captures".into());
        }
        self.caps[self.level] = (s, what);
        self.level += 1;
        let r = self.do_match(s, p)?;
        if r.is_none() {
            self.level -= 1;
        }
        Ok(r)
    }

    fn end_capture(&mut self, s: usize, p: usize) -> M {
        let Some(l) = (0..self.level)
            .rev()
            .find(|&i| matches!(self.caps[i].1, Len::Unfinished))
        else {
            return Err("invalid pattern capture".into());
        };
        self.caps[l].1 = Len::Closed(s - self.caps[l].0);
        let r = self.do_match(s, p)?;
        if r.is_none() {
            self.caps[l].1 = Len::Unfinished;
        }
        Ok(r)
    }

    fn match_capture(&mut self, s: usize, digit: u8) -> M {
        let l = (digit as usize).wrapping_sub(b'1' as usize);
        let bad = || format!("invalid capture index %{}", digit as char);
        if l >= self.level {
            return Err(bad());
        }
        let (init, len) = self.caps[l];
        let n = match len {
            Len::Closed(n) => n,
            _ => return Err(bad()),
        };
        self.spend(n / (SCAN * 4))?;
        let cap = &self.src[init..init + n];
        Ok((self.src.len() - s >= n && &self.src[s..s + n] == cap).then_some(s + n))
    }

    fn match_balance(&mut self, s: usize, p: usize) -> M {
        if p + 1 >= self.pat.len() {
            return Err("malformed pattern (missing arguments to '%b')".into());
        }
        let (b, e) = (self.pat[p], self.pat[p + 1]);
        if self.src.get(s) != Some(&b) {
            return Ok(None);
        }
        let mut depth = 1;
        let mut i = s + 1;
        while i < self.src.len() {
            let c = self.src[i];
            if c == e {
                depth -= 1;
                if depth == 0 {
                    return Ok(Some(i + 1));
                }
            } else if c == b {
                depth += 1;
            }
            i += 1;
            if (i - s).is_multiple_of(SCAN_CHUNK) {
                self.spend(SCAN_CHUNK / SCAN)?;
            }
        }
        Ok(None)
    }
}

/// A set shorter than this costs the same as a single character.
const LONG_SET: usize = 32;

/// How many bytes to check against a class `len` long before charging, and how
/// much. Every byte goes over the whole set, so a long one gets charged sooner.
fn scan_cost(len: usize) -> (usize, usize) {
    if len < LONG_SET {
        (SCAN_CHUNK, SCAN_CHUNK / SCAN)
    } else {
        let chunk = (SCAN_CHUNK / len).max(1);
        (chunk, chunk * len / LONG_SET)
    }
}

/// What a single check against a class `len` long costs on top of the attempt
/// it's in.
fn check_cost(len: usize) -> usize {
    if len < LONG_SET { 0 } else { len / SCAN }
}

/// The letters `%x` classes go by, in the order of their bits in [`CLASSES`].
const CLASS_LETTERS: &[u8; 10] = b"acdglpsuwx";

/// Which classes each byte is in (C locale: ASCII only), a bit for each.
static CLASSES: [u16; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 128 {
        #[expect(clippy::cast_possible_truncation, reason = "under 128")]
        let c = i as u8;
        let is = [
            c.is_ascii_alphabetic(),
            c.is_ascii_control(),
            c.is_ascii_digit(),
            c.is_ascii_graphic(),
            c.is_ascii_lowercase(),
            c.is_ascii_punctuation(),
            matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c),
            c.is_ascii_uppercase(),
            c.is_ascii_alphanumeric(),
            c.is_ascii_hexdigit(),
        ];
        let mut bit = 0;
        while bit < is.len() {
            table[i] |= (is[bit] as u16) << bit;
            bit += 1;
        }
        i += 1;
    }
    table
};

/// A class by its letter: its bit, and whether it's the complement (upper
/// case). `None` for an escaped character that's just itself (`%.`).
fn class_bit(class: u8) -> Option<(u16, bool)> {
    static BITS: [u16; 256] = {
        let mut table = [0; 256];
        let mut i = 0;
        while i < CLASS_LETTERS.len() {
            let c = CLASS_LETTERS[i];
            table[c as usize] = 1 << i;
            table[c.to_ascii_uppercase() as usize] = 1 << i;
            i += 1;
        }
        table
    };
    let bit = BITS[class as usize];
    (bit != 0).then_some((bit, class.is_ascii_uppercase()))
}

/// Whether `c` is in the class `%x`, or is that character.
fn match_class(c: u8, class: u8) -> bool {
    match class_bit(class) {
        Some((bit, not)) => (CLASSES[c as usize] & bit != 0) != not,
        None => class == c,
    }
}

/// `string.find`/`match` on `src` from byte `init`: the match's range and the
/// pattern's own captures (empty if it has none). `^...` patterns only try
/// `init`.
pub fn find(
    src: &[u8],
    pat: &[u8],
    init: usize,
    meter: &Meter,
) -> Result<Option<(usize, usize, Vec<Capture>)>, String> {
    let (anchor, p) = if pat.first() == Some(&b'^') {
        (true, 1)
    } else {
        (false, 0)
    };
    let mut m = Matcher::new(src, pat, meter);
    let start = m.start(p);
    let mut s = init;
    loop {
        if !anchor {
            match m.next_start(start, s)? {
                Some(next) => s = next,
                None => return Ok(None),
            }
        }
        if let Some(e) = m.try_at(s, p)? {
            return Ok(Some((s, e, m.explicit_captures()?)));
        }
        s += 1;
        if anchor || s > src.len() {
            return Ok(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(src: &str, pat: &str) -> Option<Vec<String>> {
        let (s, e, mut caps) =
            find(src.as_bytes(), pat.as_bytes(), 0, &Meter::unlimited()).unwrap()?;
        if caps.is_empty() {
            caps.push(Capture::Str(s, e));
        }
        Some(
            caps.into_iter()
                .map(|c| match c {
                    Capture::Str(a, b) => src[a..b].to_string(),
                    Capture::Pos(p) => format!("@{}", p + 1),
                })
                .collect(),
        )
    }

    #[test]
    fn skipping_ahead_finds_what_trying_everywhere_finds() {
        // `find` jumps to where the first item can match. trying every
        // position has to give the same answer
        let pats = [
            "flag",
            "%d+",
            "%a+",
            "%w",
            "[aeiou]+",
            "[^a-z ]",
            "[%d%-]+",
            "%%",
            "%]",
            "x*y",
            "a-b",
            "b?c",
            "%s%d",
            "%Ua",
            ".a",
            "(%a)%1",
            "%f[%w]%w+",
            "%bxy",
            "a$",
            "$a",
            "[]]",
            "[a-]",
            "%.",
            "k%d*=",
        ];
        let subjects = [
            "",
            "a",
            "flag",
            "key1 = value 22 ; flag0",
            "xx yy %% ]] -12-",
            "AaBb aab cc",
            "no digits here",
            "x(y)z bxyy",
            "$a a$",
            "a-b ab b",
            "k= k12=",
        ];
        let meter = Meter::unlimited();
        for pat in pats {
            for src in subjects {
                for init in 0..=src.len() {
                    let got = find(src.as_bytes(), pat.as_bytes(), init, &meter).unwrap();
                    let mut m = Matcher::new(src.as_bytes(), pat.as_bytes(), &meter);
                    let want = (init..=src.len()).find_map(|s| {
                        m.try_at(s, 0)
                            .unwrap()
                            .map(|e| (s, e, m.explicit_captures().unwrap()))
                    });
                    assert_eq!(got, want, "find({src:?}, {pat:?}, {init})");
                }
            }
        }
    }

    #[test]
    fn classes_sets_and_quantifiers() {
        assert_eq!(caps("hello world", "%a+"), Some(vec!["hello".into()]));
        assert_eq!(
            caps("  x = 42;", "(%w+)%s*=%s*(%d+)"),
            Some(vec!["x".into(), "42".into()])
        );
        assert_eq!(caps("[[x]]", "%[(.-)%]"), Some(vec!["[x".into()]));
        assert_eq!(caps("aaab", "a-b"), Some(vec!["aaab".into()]));
        assert_eq!(
            caps("key=val", "^(%w+)=(%w*)$"),
            Some(vec!["key".into(), "val".into()])
        );
        assert_eq!(caps("x", "^y"), None);
        assert_eq!(caps("f(a(b)c)d", "%b()"), Some(vec!["(a(b)c)".into()]));
        assert_eq!(
            caps("THE (quick) fox", "%f[%a]%a+%f[%A]"),
            Some(vec!["THE".into()])
        );
        assert_eq!(
            caps("hello", "()ll()"),
            Some(vec!["@3".into(), "@5".into()])
        );
        assert_eq!(caps("abcabc", "(abc)%1"), Some(vec!["abc".into()]));
        assert_eq!(caps("a]b", "[]]"), Some(vec!["]".into()]));
        assert_eq!(caps("a-b", "[a%-]+"), Some(vec!["a-".into()]));
        assert_eq!(caps("0x1F", "[^%d]"), Some(vec!["x".into()]));
        assert_eq!(caps("ab", "a?b"), Some(vec!["ab".into()]));
        assert_eq!(caps("b", "a?b"), Some(vec!["b".into()]));
    }

    #[test]
    fn malformed_patterns() {
        for (pat, want) in [
            ("%", "malformed pattern (ends with '%')"),
            ("[a", "malformed pattern (missing ']')"),
            ("(a", "unfinished capture"),
            ("a)", "invalid pattern capture"),
            ("%1", "invalid capture index %1"),
            ("%f", "missing '[' after '%f' in pattern"),
            ("%b", "malformed pattern (missing arguments to '%b')"),
        ] {
            assert_eq!(
                find(b"a", pat.as_bytes(), 0, &Meter::unlimited()).unwrap_err(),
                want,
                "{pat}"
            );
        }
        let deep = "a?".repeat(300) + &"a".repeat(300);
        assert_eq!(
            find(&[b'a'; 300], deep.as_bytes(), 0, &Meter::unlimited()).unwrap_err(),
            "pattern too complex"
        );
    }
}
