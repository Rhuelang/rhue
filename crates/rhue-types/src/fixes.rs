//! Fixes the checker attaches to its errors for editors to offer, the name you
//! probably meant or a nil check, and the lints only the checker can see.

use rhue_common::{Diagnostic, Span, closest};
use rhue_parser::ast::{Expr, ExprKind};

use crate::check::Checker;
use crate::types::Type;

impl Checker<'_> {
    /// Errors since `from` saying `name` isn't a member of `ot` (reading or
    /// adding it) get the closest member as a suggestion, replacing `key` (the
    /// name as written, not for `t["name"]`).
    pub(crate) fn suggest_member(&mut self, from: usize, ot: &Type, name: &str, key: Span) {
        if (key.end - key.start) as usize != name.len() {
            return;
        }
        let missing = |m: &str| {
            m.starts_with(&format!("Key '{name}' not found"))
                || m.starts_with(&format!("Cannot add property '{name}'"))
        };
        if !self.errors[from.min(self.errors.len())..]
            .iter()
            .any(|d| missing(&d.message))
        {
            return;
        }
        let members = self.members_of(ot);
        let Some(best) = closest(name, members.iter().map(|(n, _)| &**n)) else {
            return;
        };
        let best = best.to_string();
        for d in &mut self.errors[from..] {
            if missing(&d.message) && d.fixes.is_empty() {
                d.help = Some(format!("did you mean '{best}'?"));
                d.fixes.push(rhue_common::Fix {
                    title: format!("Change to '{best}'"),
                    edits: vec![(key, best.clone())],
                });
            }
        }
    }

    /// The closest name a misspelled global could've meant, a global or a local
    /// declared before it.
    pub(crate) fn suggest_global(&self, name: &str, at: Span) -> Option<String> {
        let mut names: Vec<&str> = self.env.globals().map(|(n, _)| &**n).collect();
        names.extend(self.chunk_globals.keys().map(|n| &**n));
        if let Some(res) = self.res {
            names.extend(
                res.locals
                    .iter()
                    .filter(|l| l.span.end <= at.start)
                    .map(|l| &*l.name),
            );
        }
        closest(name, names).map(str::to_string)
    }

    /// Errors since `from` at `at` saying a value could be nil get a fix that
    /// wraps `operand` (the value) in `assert(...)`, which makes it non-nil.
    pub(crate) fn suggest_assert(&mut self, from: usize, at: Span, operand: Span) {
        let from = from.min(self.errors.len());
        for d in &mut self.errors[from..] {
            if d.primary.span == at && d.message.ends_with("could be nil") && d.fixes.is_empty() {
                d.fixes.push(rhue_common::Fix {
                    title: "Assert that it isn't nil".into(),
                    edits: vec![
                        (Span::new(operand.start, operand.start), "assert(".into()),
                        (Span::new(operand.end, operand.end), ")".into()),
                    ],
                });
            }
        }
    }
}

// ─ Lints ─────────────────────────────────────────────────────────────────────

impl Checker<'_> {
    /// `what` is deprecated, `span` is what gets swapped for `instead`.
    pub(crate) fn lint_deprecated(&mut self, what: &str, instead: Option<&str>, span: Span) {
        let mut d = match instead {
            Some(i) => Diagnostic::lint(
                "deprecated",
                format!("'{what}' is deprecated, use '{i}' instead"),
                span,
            )
            .with_fix(format!("Change to '{i}'"), vec![(span, i.to_string())]),
            None => Diagnostic::lint("deprecated", format!("'{what}' is deprecated"), span),
        };
        d = d.with_label("deprecated");
        self.lints.push(d);
    }

    /// `object.name` or `object:name()` reading a deprecated member of a
    /// class, or a deprecated `Table.f` global. `whole` is the expression,
    /// `name_span` the name.
    pub(crate) fn lint_deprecated_member(
        &mut self,
        object: &Expr,
        ot: &Type,
        name: &str,
        whole: Span,
        name_span: Span,
    ) {
        if !self.linting {
            return;
        }
        if let ExprKind::Name(n) = &object.kind
            && self.local_id(n).is_none()
            && !self.chunk_globals.contains_key(&n.text)
        {
            let full = format!("{}.{name}", n.text);
            if let Some(instead) = self.env.deprecated_global(&full) {
                let instead = instead.map(str::to_string);
                self.lint_deprecated(&full, instead.as_deref(), whole);
                return;
            }
        }
        let found = self.expand(ot).members().into_iter().find_map(|m| match m {
            Type::Class(c) => self
                .env
                .deprecated_member(&c, name)
                .map(|i| (c.clone(), i.map(str::to_string))),
            _ => None,
        });
        if let Some((_, instead)) = found {
            self.lint_deprecated(name, instead.as_deref(), name_span);
        }
    }

    /// `script.Parent.Doorr` where the host says the parent's there and has
    /// nothing by that name.
    pub(crate) fn lint_missing_child(&mut self, e: &Expr, ot: &Type, name: &str, key: Span) {
        if (key.end - key.start) as usize != name.len() {
            return;
        }
        let Some(path) = self.name_path(e) else {
            return;
        };
        let Some(children) = self.env.path_missing(&path) else {
            return;
        };
        let parent: Vec<&str> = path[..path.len() - 1].iter().map(|n| &**n).collect();
        let mut d = Diagnostic::lint(
            "unknown-child",
            format!("'{}' has nothing named '{name}'", parent.join(".")),
            key,
        )
        .with_label("not a child or member");
        let members = self.members_of(ot);
        let names = children
            .iter()
            .map(String::as_str)
            .chain(members.iter().map(|(n, _)| &**n));
        if let Some(best) = closest(name, names) {
            d.help = Some(format!("did you mean '{best}'?"));
            d = d.with_fix(format!("Change to '{best}'"), vec![(key, best.to_string())]);
        }
        self.lints.push(d);
    }
}
