//! The editor features `rhue-lsp` has, on [`Engine::analyze`] with byte
//! offsets, so any editor with its own engine can use them.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::ops::Range;

use crate::{Analysis, Engine, Span};

// ─ Types ─────────────────────────────────────────────────────────────────────

/// What a [`Completion`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CompletionKind {
    /// A function, a local or global or a field after `.`.
    Function,
    /// A function after `:`.
    Method,
    /// Anything else after `.`.
    Field,
    /// A local or global that isn't a function.
    Variable,
    /// A global table, like `math`.
    Module,
    /// `local`, `function`...
    Keyword,
}

/// Something that can go at an offset; see [`Engine::completions`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Completion {
    /// What gets inserted.
    pub name: String,
    /// Its type as text, `None` for keywords and locals the checker didn't type.
    pub ty: Option<String>,
    /// What it is, for an icon.
    pub kind: CompletionKind,
}

/// One way to call a function; see [`SignatureHelp`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Signature {
    /// `f(a: number, b: string) -> boolean`
    pub label: String,
    /// Where each parameter is in `label`, in bytes.
    pub parameters: Vec<Range<usize>>,
}

/// The call an offset's in; see [`Engine::signature_help`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SignatureHelp {
    /// One per overload, most callees have one.
    pub signatures: Vec<Signature>,
    /// The overload that fits the arguments so far.
    pub active_signature: usize,
    /// The parameter the offset is at.
    pub active_parameter: usize,
}

/// Why [`Engine::rename`] won't.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RenameError {
    /// Only locals get renamed, globals and fields may be used elsewhere.
    NotALocal,
    /// The new name isn't an identifier (or it's a keyword).
    NotAName(String),
    /// It'd change what another name refers to, shadowing something or
    /// getting shadowed.
    WouldShadow(String),
}

impl fmt::Display for RenameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotALocal => {
                f.write_str("only locals can be renamed (globals and fields may be used elsewhere)")
            }
            Self::NotAName(n) => write!(f, "`{n}` isn't a valid name"),
            Self::WouldShadow(n) => write!(
                f,
                "renaming to `{n}` would change what another name refers to"
            ),
        }
    }
}

impl std::error::Error for RenameError {}

// ─ Analysis ──────────────────────────────────────────────────────────────────

fn contains(span: Span, offset: usize) -> bool {
    (span.start as usize) <= offset && offset <= span.end as usize
}

fn smallest<T>(items: impl Iterator<Item = (Span, T)>, offset: usize) -> Option<(Span, T)> {
    items
        .filter(|(s, _)| contains(*s, offset))
        .min_by_key(|(s, _)| (s.end - s.start, s.start))
}

impl Analysis {
    /// The smallest typed expression or name at `offset`, and its type.
    pub fn type_at(&self, offset: usize) -> Option<(Span, &str)> {
        smallest(self.types.iter().map(|(s, t)| (*s, t.as_str())), offset)
    }

    /// Where the local named at `offset` is declared (the offset can be on
    /// the declaration itself).
    pub fn declaration_at(&self, offset: usize) -> Option<Span> {
        smallest(self.refs.iter().copied(), offset)
            .map(|(_, decl)| decl)
            .or_else(|| {
                self.locals
                    .iter()
                    .find(|(_, s)| contains(*s, offset))
                    .map(|(_, s)| *s)
            })
    }

    /// The name of a local at `offset`, a use or its declaration.
    pub fn local_name_at(&self, offset: usize) -> Option<Span> {
        self.declaration_at(offset)?;
        smallest(self.refs.iter().map(|(s, _)| (*s, ())), offset)
            .map(|(s, _)| s)
            .or_else(|| {
                self.locals
                    .iter()
                    .find(|(_, s)| contains(*s, offset))
                    .map(|(_, s)| *s)
            })
    }

    /// The local at `offset`'s declaration and every use of it, in source
    /// order. Empty if there's no local there.
    pub fn references(&self, offset: usize) -> Vec<Span> {
        let Some(decl) = self.declaration_at(offset) else {
            return Vec::new();
        };
        self.uses_of(decl)
    }

    /// `decl` and every name that refers to it, in source order.
    fn uses_of(&self, decl: Span) -> Vec<Span> {
        let mut spans = vec![decl];
        spans.extend(
            self.refs
                .iter()
                .filter(|(_, d)| *d == decl)
                .map(|(s, _)| *s),
        );
        spans.sort_by_key(|s| (s.start, s.end));
        spans.dedup();
        spans
    }
}

// ─ Completions ───────────────────────────────────────────────────────────────

const KEYWORDS: &[&str] = &[
    "and", "break", "const", "continue", "do", "else", "elseif", "end", "export", "false", "for",
    "function", "if", "in", "local", "nil", "not", "or", "repeat", "return", "then", "true",
    "type", "typeof", "until", "while",
];

fn is_function(ty: &str) -> bool {
    ty.starts_with('(') || ty.starts_with('<')
}

fn kind_of(ty: &str) -> CompletionKind {
    if is_function(ty) {
        CompletionKind::Function
    } else {
        CompletionKind::Variable
    }
}

fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

impl Engine {
    /// What can go at byte `offset` in `source`: members after `expr.` /
    /// `expr:` (only methods after `:`), otherwise locals declared above it,
    /// globals and keywords. Half-typed code gets patched so it parses.
    /// `chunk` is the name [`analyze_named`](Self::analyze_named) gets.
    ///
    /// Needs the `tooling` feature, which isn't covered by semver.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "positions in a source, capped at 4 GiB by the lexer"
    )]
    pub fn completions(&mut self, chunk: &str, source: &str, offset: usize) -> Vec<Completion> {
        let offset = offset.min(source.len());
        let word_start = source[..offset]
            .rfind(|c: char| !is_word(c))
            .map_or(0, |i| i + 1);
        if let Some(sep @ ('.' | ':')) = source[..word_start].chars().next_back() {
            let dot = word_start - 1;
            // make the code parse: a name after the separator, and call
            // parentheses (a method needs them, and they make `obj.name` a
            // statement)
            let mut patched = String::with_capacity(source.len() + 16);
            patched.push_str(&source[..offset]);
            if word_start == offset {
                patched.push_str("__complete");
            }
            patched.push_str("()");
            patched.push_str(&source[offset..]);
            let analysis = self.analyze_named(chunk, &patched, Some(dot as u32));
            return analysis
                .members
                .unwrap_or_default()
                .into_iter()
                .filter(|(_, ty)| sep == '.' || is_function(ty))
                .map(|(name, ty)| Completion {
                    kind: if sep == ':' {
                        CompletionKind::Method
                    } else if is_function(&ty) {
                        CompletionKind::Function
                    } else {
                        CompletionKind::Field
                    },
                    name,
                    ty: Some(ty),
                })
                .collect();
        }
        let mut analysis = self.analyze_named(chunk, source, None);
        if analysis.locals.is_empty() && !analysis.diagnostics.is_empty() {
            // half-edited code that doesn't parse, try with a name there
            let patched = format!("{}__complete{}", &source[..offset], &source[offset..]);
            let retry = self.analyze_named(chunk, &patched, None);
            if !retry.locals.is_empty() {
                analysis = retry;
            }
        }
        let types: HashMap<Span, &String> = analysis.types.iter().map(|(s, t)| (*s, t)).collect();
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for (name, span) in analysis.locals.iter().rev() {
            if (span.start as usize) < word_start && seen.insert(name.clone()) {
                let ty = types.get(span).map(|t| (*t).clone());
                out.push(Completion {
                    kind: ty.as_deref().map_or(CompletionKind::Variable, kind_of),
                    name: name.clone(),
                    ty,
                });
            }
        }
        for (name, ty) in &analysis.globals {
            if seen.insert(name.clone()) {
                out.push(Completion {
                    kind: if ty.starts_with('{') {
                        CompletionKind::Module
                    } else {
                        kind_of(ty)
                    },
                    name: name.clone(),
                    ty: Some(ty.clone()),
                });
            }
        }
        out.extend(KEYWORDS.iter().map(|kw| Completion {
            name: (*kw).to_string(),
            ty: None,
            kind: CompletionKind::Keyword,
        }));
        out
    }
}

// ─ Rename ────────────────────────────────────────────────────────────────────

fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(is_word)
        && !KEYWORDS.contains(&name)
}

impl Engine {
    /// Renames the local at byte `offset` everywhere it's used, as edits to
    /// `source` in source order. Refused for anything but a local, for names
    /// that aren't identifiers, and when the new name would change what some
    /// name refers to.
    ///
    /// Needs the `tooling` feature, which isn't covered by semver.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        clippy::cast_sign_loss,
        reason = "positions in a source, capped at 4 GiB by the lexer"
    )]
    pub fn rename(
        &mut self,
        chunk: &str,
        source: &str,
        offset: usize,
        new_name: &str,
    ) -> Result<Vec<(Span, String)>, RenameError> {
        if !is_identifier(new_name) {
            return Err(RenameError::NotAName(new_name.to_string()));
        }
        let analysis = self.analyze_named(chunk, source, None);
        let decl = analysis
            .declaration_at(offset)
            .ok_or(RenameError::NotALocal)?;
        let sites = analysis.uses_of(decl);

        // apply it and make sure every name still means what it did
        let mut renamed = String::with_capacity(source.len());
        let mut last = 0;
        for s in &sites {
            renamed.push_str(&source[last..s.start as usize]);
            renamed.push_str(new_name);
            last = s.end as usize;
        }
        renamed.push_str(&source[last..]);
        let delta = new_name.len() as i64 - i64::from(sites[0].end - sites[0].start);
        let shift = |off: u32| -> u32 {
            let before = sites.iter().filter(|s| s.start < off).count() as i64;
            (i64::from(off) + delta * before) as u32
        };
        let moved = |s: Span| -> Span {
            let start = shift(s.start);
            let end = if sites.iter().any(|x| x.start == s.start) {
                start + new_name.len() as u32
            } else {
                shift(s.end)
            };
            Span::new(start, end)
        };
        let mut expected: Vec<(Span, Span)> = analysis
            .refs
            .iter()
            .map(|(r, d)| (moved(*r), moved(*d)))
            .collect();
        let mut actual = self.analyze_named(chunk, &renamed, None).refs;
        expected.sort_by_key(|(r, d)| (r.start, r.end, d.start));
        actual.sort_by_key(|(r, d)| (r.start, r.end, d.start));
        expected.dedup();
        actual.dedup();
        if expected != actual {
            return Err(RenameError::WouldShadow(new_name.to_string()));
        }
        Ok(sites
            .into_iter()
            .map(|s| (s, new_name.to_string()))
            .collect())
    }
}

// ─ Signature Help ────────────────────────────────────────────────────────────

/// The innermost unclosed `(` before `offset`, and how many top-level commas
/// come after it (skipping strings, comments and nested brackets).
fn open_call(text: &str, offset: usize) -> Option<(usize, usize)> {
    let b = text.as_bytes();
    let mut stack: Vec<(u8, usize, usize)> = Vec::new();
    let mut i = 0;
    let long_bracket = |i: usize| -> Option<(usize, usize)> {
        // `[==[` at i, gives (level, length of the opener)
        if b.get(i) != Some(&b'[') {
            return None;
        }
        let mut j = i + 1;
        while b.get(j) == Some(&b'=') {
            j += 1;
        }
        (b.get(j) == Some(&b'[')).then(|| (j - i - 1, j - i + 1))
    };
    let skip_long = |from: usize, level: usize| -> usize {
        let close = format!("]{}]", "=".repeat(level));
        text[from..]
            .find(&close)
            .map_or(text.len(), |k| from + k + close.len())
    };
    while i < offset.min(b.len()) {
        match b[i] {
            b'-' if b.get(i + 1) == Some(&b'-') => {
                if let Some((level, len)) = long_bracket(i + 2) {
                    i = skip_long(i + 2 + len, level);
                } else {
                    i = text[i..].find('\n').map_or(text.len(), |k| i + k);
                }
                continue;
            }
            q @ (b'"' | b'\'' | b'`') => {
                i += 1;
                while i < b.len() && b[i] != q && b[i] != b'\n' {
                    if b[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            b'[' => {
                if let Some((level, len)) = long_bracket(i) {
                    i = skip_long(i + len, level);
                    continue;
                }
                stack.push((b'[', i, 0));
            }
            c @ (b'(' | b'{') => stack.push((c, i, 0)),
            b')' | b']' | b'}' => {
                stack.pop();
            }
            b',' => {
                if let Some(top) = stack.last_mut() {
                    top.2 += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    if i > offset {
        return None; // inside a string or comment
    }
    let (_, at, commas) = stack.pop().filter(|(c, _, _)| *c == b'(')?;
    Some((at, commas))
}

/// The comma-separated items of a list that starts right after an opening
/// bracket, up to its closing one, and what comes after that.
fn split_list(s: &str) -> Option<(Vec<&str>, &str)> {
    let mut depth = 0;
    let mut items = Vec::new();
    let mut start = 0;
    for (i, c) in s.char_indices() {
        match c {
            '(' | '{' | '[' | '<' => depth += 1,
            ')' if depth == 0 => {
                let last = s[start..i].trim();
                if !last.is_empty() {
                    items.push(last);
                }
                return Some((items, &s[i + 1..]));
            }
            // `->` isn't a closing bracket
            '>' if s[..i].ends_with('-') => {}
            ')' | '}' | ']' | '>' => depth -= 1,
            ',' if depth == 0 => {
                items.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    None
}

/// Skips a `<T, U>` generic list at the start of `s`.
fn skip_generics(s: &str) -> Option<&str> {
    let s = s.trim_start();
    if !s.starts_with('<') {
        return Some(s);
    }
    let mut depth = 0;
    let (end, _) = s.char_indices().find(|&(_, c)| {
        match c {
            '<' => depth += 1,
            '>' => depth -= 1,
            _ => {}
        }
        depth == 0
    })?;
    Some(s[end + 1..].trim_start())
}

/// Splits `(a, b) -> r` (or `<T>(a) -> r`) into its parameters and the rest.
fn split_function_type(ty: &str) -> Option<(Vec<String>, String)> {
    let s = skip_generics(ty)?.strip_prefix('(')?;
    let (params, rest) = split_list(s)?;
    Some((
        params.into_iter().map(str::to_string).collect(),
        rest.trim().to_string(),
    ))
}

/// The overloads of an intersection of function types (`((number) -> ()) &
/// ((string) -> ())`), or the one function type.
fn overloads(ty: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0;
    let mut start = 0;
    for (i, c) in ty.char_indices() {
        match c {
            '(' | '{' | '[' | '<' => depth += 1,
            '>' if ty[..i].ends_with('-') => {}
            ')' | '}' | ']' | '>' => depth -= 1,
            '&' if depth == 0 => {
                parts.push(ty[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(ty[start..].trim());
    if parts.len() == 1 {
        return parts;
    }
    // each one's wrapped in parentheses
    parts
        .into_iter()
        .map(|p| {
            p.strip_prefix('(')
                .and_then(|inner| {
                    let (_, rest) = split_list(inner)?;
                    rest.trim().is_empty().then(|| &inner[..inner.len() - 1])
                })
                .unwrap_or(p)
        })
        .collect()
}

/// The names of the parameters in a list written right after a function's
/// opening `(`.
fn names_in(list: &str) -> Option<Vec<String>> {
    let (items, _) = split_list(list)?;
    Some(
        items
            .into_iter()
            .map(|p| p.split(':').next().unwrap_or("").trim().to_string())
            .filter(|p| !p.is_empty())
            .collect(),
    )
}

/// The parameter names of the function a local's bound to, going by its
/// declaration (`local function f(`, `local f = function(`).
fn names_at_declaration(source: &str, decl: Span) -> Option<Vec<String>> {
    let mut rest = source.get(decl.end as usize..)?.trim_start();
    if let Some(r) = rest.strip_prefix('=') {
        rest = r.trim_start().strip_prefix("function")?;
    }
    names_in(skip_generics(rest)?.strip_prefix('(')?)
}

/// The parameter names of the function `callee` (`M.f`, `M:f`) is defined as
/// in `text` (`function M.f(...)` or `M.f = function(...)`), if it is one.
fn names_by_definition(text: &str, callee: &str) -> Option<Vec<String>> {
    let defs = [format!("function {callee}"), format!("{callee} = function")];
    let open = defs.iter().find_map(|d| {
        text.match_indices(d.as_str())
            .find(|(i, _)| {
                !text[..*i]
                    .chars()
                    .next_back()
                    .is_some_and(|c| is_word(c) || c == '.' || c == ':')
            })
            .map(|(i, _)| i + d.len())
    })?;
    names_in(skip_generics(&text[open..])?.strip_prefix('(')?)
}

/// Builds a signature's label from its parameters (with their names, where
/// those line up) and what it returns.
fn signature(callee: &str, params: &[String], names: &[String], rest: &str) -> Signature {
    let mut label = format!("{callee}(");
    let mut parameters = Vec::new();
    for (i, ty) in params.iter().enumerate() {
        if i > 0 {
            label.push_str(", ");
        }
        let start = label.len();
        match names.get(i) {
            Some(n) if names.len() == params.len() && n != "..." => {
                label.push_str(n);
                label.push_str(": ");
                label.push_str(ty);
            }
            _ => label.push_str(ty),
        }
        parameters.push(start..label.len());
    }
    label.push(')');
    if !rest.is_empty() && rest != "-> ()" {
        label.push(' ');
        label.push_str(rest);
    }
    Signature { label, parameters }
}

impl Engine {
    /// The call byte `offset` is in: the callee's signatures (one per
    /// overload), the one that fits the arguments so far and the parameter
    /// the offset's at. Parameter names come from where the callee's defined
    /// in `source`, a callee from elsewhere gets its parameter types only.
    ///
    /// Needs the `tooling` feature, which isn't covered by semver.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "positions in a source, capped at 4 GiB by the lexer"
    )]
    pub fn signature_help(
        &mut self,
        chunk: &str,
        source: &str,
        offset: usize,
    ) -> Option<SignatureHelp> {
        let offset = offset.min(source.len());
        let (paren, commas) = open_call(source, offset)?;
        let callee_end = source[..paren].trim_end().len();
        let callee_start = source[..callee_end]
            .rfind(|c: char| !(is_word(c) || c == '.' || c == ':'))
            .map_or(0, |i| i + 1);
        let callee = &source[callee_start..callee_end];
        if callee.is_empty() || callee.starts_with(|c: char| c.is_ascii_digit()) {
            return None;
        }
        let sep = callee.rfind(['.', ':']).map(|i| callee_start + i);
        let method = sep.is_some_and(|i| source.as_bytes()[i] == b':');

        // half-edited calls rarely parse, try a name there, then a `)`
        let candidates = [
            source.to_string(),
            format!("{}__complete{}", &source[..offset], &source[offset..]),
            format!("{}__complete){}", &source[..offset], &source[offset..]),
        ];
        let (ty, mut names) = candidates.iter().find_map(|src| match sep {
            Some(dot) => {
                let analysis = self.analyze_named(chunk, src, Some(dot as u32));
                let name = &source[dot + 1..callee_end];
                let ty = analysis
                    .members?
                    .into_iter()
                    .find(|(n, _)| n == name)
                    .map(|(_, t)| t)?;
                Some((ty, names_by_definition(source, callee)))
            }
            None => {
                let analysis = self.analyze_named(chunk, src, None);
                let ty = analysis
                    .types
                    .iter()
                    .find(|(s, _)| s.start as usize == callee_start && s.end as usize == callee_end)
                    .map(|(_, t)| t.clone())?;
                let names = analysis
                    .declaration_at(callee_start)
                    .and_then(|decl| names_at_declaration(src, decl));
                Some((ty, names))
            }
        })?;
        if method
            && names
                .as_ref()
                .is_some_and(|n| n.first().is_some_and(|n| n == "self"))
        {
            // `function M.m(self, ...)` called as `M:m(...)`
            if let Some(n) = &mut names {
                n.remove(0);
            }
        }
        let names = names.unwrap_or_default();
        let mut signatures = Vec::new();
        let mut fits = Vec::new();
        for ty in overloads(&ty) {
            let Some((mut params, rest)) = split_function_type(ty) else {
                continue;
            };
            // `obj:m(...)` passes `obj` as the first parameter
            if method && !params.is_empty() {
                params.remove(0);
            }
            let variadic = params.last().is_some_and(|p| p.starts_with("..."));
            fits.push(variadic || commas < params.len().max(1));
            signatures.push((
                signature(callee, &params, &names, &rest),
                params.len(),
                variadic,
            ));
        }
        if signatures.is_empty() {
            return None;
        }
        let active_signature = fits.iter().position(|f| *f).unwrap_or(0);
        let (_, count, variadic) = &signatures[active_signature];
        let active_parameter = if *variadic {
            commas.min(count.saturating_sub(1))
        } else {
            commas
        };
        Some(SignatureHelp {
            signatures: signatures.into_iter().map(|(s, _, _)| s).collect(),
            active_signature,
            active_parameter,
        })
    }
}
