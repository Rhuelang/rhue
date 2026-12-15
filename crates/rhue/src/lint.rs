//! Lints: warnings about code that runs but probably isn't what was meant.
//! The resolver and the checker notice the problems, this turns them into
//! diagnostics with codes and drops the ones a script or the engine turned
//! off.

use std::collections::HashSet;

use rhue_common::{Diagnostic, Severity, Span};
use rhue_compiler::resolve::{LocalKind, Resolution};
use rhue_types::Env;

/// A lint, by what it warns about. Each has a code (`unused`...) that
/// diagnostics carry and that `--!nolint` takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Lint {
    /// A local that's never read. Locals starting with `_` don't count.
    Unused,
    /// A parameter that's never read (`Severity::Information`).
    UnusedParameter,
    /// A local named like a global, which hides it.
    ShadowedGlobal,
    /// Code after a `break`, `continue`, `error(...)` or `do return end`.
    Unreachable,
    /// Something a definitions file marks `@deprecated`.
    Deprecated,
    /// `script.Parent.Doorr`, where the host says there's nothing by that
    /// name (see [`Engine::set_path_lookup`](crate::Engine::set_path_lookup)).
    UnknownChild,
}

impl Lint {
    /// Every lint.
    pub const ALL: [Lint; 6] = [
        Lint::Unused,
        Lint::UnusedParameter,
        Lint::ShadowedGlobal,
        Lint::Unreachable,
        Lint::Deprecated,
        Lint::UnknownChild,
    ];

    /// What diagnostics and `--!nolint` call it.
    pub fn code(self) -> &'static str {
        match self {
            Lint::Unused => "unused",
            Lint::UnusedParameter => "unused-parameter",
            Lint::ShadowedGlobal => "shadowed-global",
            Lint::Unreachable => "unreachable",
            Lint::Deprecated => "deprecated",
            Lint::UnknownChild => "unknown-child",
        }
    }

    /// The lint with this code.
    pub fn from_code(code: &str) -> Option<Lint> {
        Lint::ALL.into_iter().find(|l| l.code() == code)
    }
}

/// The codes `--!nolint` lines before the first code turn off. `None` is all
/// of them (a bare `--!nolint`).
fn nolint(source: &str) -> Option<HashSet<String>> {
    let mut off = HashSet::new();
    for line in source.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some(rest) = line.strip_prefix("--") else {
            break;
        };
        if rest.starts_with('[') {
            break; // a block comment might hide code
        }
        let Some(rest) = rest.strip_prefix("!nolint") else {
            continue;
        };
        if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
            continue;
        }
        let codes: Vec<&str> = rest.split_whitespace().collect();
        if codes.is_empty() {
            return None;
        }
        off.extend(codes.into_iter().map(str::to_string));
    }
    Some(off)
}

/// Every lint in a resolved chunk, the checker's (`found`) included, minus
/// what `--!nolint` and `disabled` turn off, in source order.
pub(crate) fn lints(
    source: &str,
    res: &Resolution,
    env: &Env,
    found: Vec<Diagnostic>,
    disabled: &HashSet<Lint>,
) -> Vec<Diagnostic> {
    let Some(off) = nolint(source) else {
        return Vec::new();
    };
    let on = |l: Lint| !disabled.contains(&l) && !off.contains(l.code());
    let mut out: Vec<Diagnostic> = found
        .into_iter()
        .filter(|d| d.code.and_then(Lint::from_code).is_none_or(on))
        .collect();
    for (id, local) in res.locals.iter().enumerate() {
        let name = &*local.name;
        let ignored = name.starts_with('_') || (local.kind == LocalKind::Param && name == "self");
        if !local.read && !ignored {
            let param = local.kind == LocalKind::Param;
            let lint = if param {
                Lint::UnusedParameter
            } else {
                Lint::Unused
            };
            if on(lint) {
                let what = match local.kind {
                    LocalKind::Param => "parameter",
                    LocalKind::Function => "function",
                    _ => "local",
                };
                let mut spans: Vec<Span> = res
                    .uses
                    .iter()
                    .filter(|(l, _)| *l as usize == id)
                    .map(|(_, s)| *s)
                    .collect();
                spans.push(local.span);
                spans.sort_by_key(|s| s.start);
                spans.dedup();
                let mut d = Diagnostic::lint(
                    lint.code(),
                    format!("{what} '{name}' is never used"),
                    local.span,
                )
                .with_label("never read")
                .with_fix(
                    format!("Rename to '_{name}'"),
                    spans.into_iter().map(|s| (s, format!("_{name}"))).collect(),
                );
                if param {
                    d = d.with_severity(Severity::Information);
                }
                out.push(d);
            }
        }
        if matches!(local.kind, LocalKind::Local | LocalKind::Function)
            && env.is_host_global(name)
            && on(Lint::ShadowedGlobal)
        {
            out.push(
                Diagnostic::lint(
                    Lint::ShadowedGlobal.code(),
                    format!("local '{name}' hides the global '{name}'"),
                    local.span,
                )
                .with_label("the global can't be reached by this name after here"),
            );
        }
    }
    if on(Lint::Unreachable) {
        for span in &res.unreachable {
            out.push(
                Diagnostic::lint(Lint::Unreachable.code(), "Unreachable code", *span)
                    .with_label("this never runs"),
            );
        }
    }
    out.sort_by_key(|d| (d.primary.span.start, d.primary.span.end));
    out
}
