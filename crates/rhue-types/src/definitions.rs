//! Definitions files (`.d.rhue`): what a host has, in Luau's declaration
//! syntax, so the standalone tools can check scripts written for it. See
//! [`rhue_parser::parse_definitions`] for the syntax.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::rc::Rc;

use rhue_common::Diagnostic;
use rhue_parser::ast::{Access, ClassItem, Declaration, Definitions, TypeExpr};

use crate::check::Checker;
use crate::env::{ClassType, Env};
use crate::portable::{pack_with_names, variadic_with_names, with_names};
use crate::types::{AliasDef, ClosedScope, FnType, GenericVar, Pack, Type};
use crate::{HashMap, intersection};

/// A declared method's overloads, and which argument names a class.
type Overloads = (Vec<Type>, Option<usize>);

/// What one declaration turns into, worked out before anything changes.
enum Change {
    Prop(Rc<str>, Rc<str>, Type, bool),
    Method(Rc<str>, Rc<str>, Type, Option<usize>),
    Index(Rc<str>, Type),
    Global(Rc<str>, Type, Option<usize>, rhue_common::Span),
}

impl Env {
    /// Adds what a definitions file declares: its classes, their members, its
    /// globals, and its aliases (which scripts can name too). `source` is the
    /// file's text, for writing the aliases back out. All or nothing: with
    /// any error nothing changes.
    ///
    /// A member or global the file declares replaces what's there. A
    /// function declared more than once is overloaded (an intersection).
    pub fn load_definitions(
        &mut self,
        defs: &Definitions,
        source: &str,
    ) -> Result<(), Vec<Diagnostic>> {
        let mut env = self.clone();
        let mut errors = Vec::new();
        // every class first, so anything can name any of them
        for item in &defs.items {
            if let Declaration::Class(c) = item {
                env.declare_class(&c.name, None);
            }
        }
        for item in &defs.items {
            let Declaration::Class(c) = item else {
                continue;
            };
            let Some((parent, span)) = &c.parent else {
                continue;
            };
            if env.class(parent).is_none() {
                errors.push(Diagnostic::error(
                    format!("Unknown class '{parent}'"),
                    *span,
                ));
            } else if env.is_subclass(parent, &c.name) {
                errors.push(Diagnostic::error(
                    format!("'{}' can't extend '{parent}', which is under it", c.name),
                    *span,
                ));
            } else {
                env.declare_class(&c.name, Some(parent));
            }
        }

        let scope: Rc<ClosedScope> = Rc::default();
        let mut texts = Vec::new();
        for item in &defs.items {
            let Declaration::Alias(a) = item else {
                continue;
            };
            if scope.borrow().contains_key(&a.name) {
                errors.push(Diagnostic::error(
                    format!("Type '{}' is already defined", a.name),
                    a.name_span,
                ));
                continue;
            }
            let alias = Rc::new(AliasDef {
                name: a.name.clone(),
                generics: a.generics.clone(),
                body: a.ty.clone(),
                scope_depth: 0,
                generic_depth: 0,
                closed: Some(Rc::downgrade(&scope)),
            });
            scope.borrow_mut().insert(a.name.clone(), alias);
            let span = a.name_span.to(a.ty.span);
            let start = source[..span.start as usize]
                .rfind("type")
                .unwrap_or(span.start as usize);
            let text = &source[start..span.end as usize];
            let text = text.strip_prefix("export ").unwrap_or(text);
            texts.push((a.name.clone(), text.to_string()));
        }
        let aliases = scope.borrow().clone();

        let mut changes = Vec::new();
        // (class, or "" for a global; name; whether it's deprecated)
        let mut deprecations: Vec<(Rc<str>, Rc<str>, Option<crate::env::Instead>)> = Vec::new();
        {
            let mut c = Checker::for_declarations(&env);
            check_aliases(&mut c, &aliases);
            let resolve =
                |c: &mut Checker, te: &TypeExpr| c.resolve_with_aliases(aliases.clone(), te);
            for item in &defs.items {
                match item {
                    Declaration::Alias(_) => {}
                    Declaration::Global {
                        name,
                        ty,
                        class_param,
                        span,
                        deprecated,
                    } => {
                        deprecations.push((
                            Rc::from(""),
                            name.clone(),
                            deprecated.as_ref().map(|d| d.instead.clone()),
                        ));
                        let t = resolve(&mut c, ty);
                        let arg = match class_param {
                            Some((p, span)) => match class_arg(&t, ty, p, false) {
                                Ok(i) => Some(i),
                                Err(msg) => {
                                    c.errors.push(Diagnostic::error(msg, *span));
                                    continue;
                                }
                            },
                            None => None,
                        };
                        changes.push(Change::Global(name.clone(), t, arg, *span));
                    }
                    Declaration::Class(class) => {
                        for m in &class.members {
                            let name = class.name.clone();
                            match m {
                                ClassItem::Prop {
                                    name: prop,
                                    span,
                                    ty,
                                    access,
                                    deprecated,
                                } => {
                                    deprecations.push((
                                        name.clone(),
                                        prop.clone(),
                                        deprecated.as_ref().map(|d| d.instead.clone()),
                                    ));
                                    if *access == Access::Write {
                                        c.errors.push(Diagnostic::error(
                                            "a class property can be `read`, not `write`",
                                            *span,
                                        ));
                                        continue;
                                    }
                                    let t = resolve(&mut c, ty);
                                    changes.push(Change::Prop(
                                        name,
                                        prop.clone(),
                                        t,
                                        *access == Access::ReadWrite,
                                    ));
                                }
                                ClassItem::Method {
                                    name: m,
                                    ty,
                                    class_param,
                                    deprecated,
                                    ..
                                } => {
                                    deprecations.push((
                                        name.clone(),
                                        m.clone(),
                                        deprecated.as_ref().map(|d| d.instead.clone()),
                                    ));
                                    let t = resolve(&mut c, ty);
                                    let arg = match class_param {
                                        Some((p, span)) => match class_arg(&t, ty, p, true) {
                                            Ok(i) => Some(i),
                                            Err(msg) => {
                                                c.errors.push(Diagnostic::error(msg, *span));
                                                continue;
                                            }
                                        },
                                        None => None,
                                    };
                                    changes.push(Change::Method(name, m.clone(), t, arg));
                                }
                                ClassItem::Index { key, value, .. } => {
                                    if !matches!(resolve(&mut c, key), Type::String) {
                                        c.errors.push(Diagnostic::error(
                                            "a class can only have a `[string]: T` indexer",
                                            key.span,
                                        ));
                                        continue;
                                    }
                                    changes.push(Change::Index(name, resolve(&mut c, value)));
                                }
                            }
                        }
                    }
                }
            }
            errors.extend(c.errors);
        }
        if !errors.is_empty() {
            errors.sort_by_key(|d| d.primary.span.start);
            return Err(errors);
        }

        // a function declared twice in the file is overloaded
        // (class, method) to its overloads and which argument names a class
        let mut methods: BTreeMap<(Rc<str>, Rc<str>), Overloads> = BTreeMap::new();
        let mut globals: BTreeMap<Rc<str>, (Vec<Type>, Option<usize>, rhue_common::Span)> =
            BTreeMap::new();
        for change in changes {
            match change {
                Change::Prop(class, name, t, writable) => {
                    let c = env.classes.get_mut(&class).expect("declared above");
                    c.props.retain(|(n, _, _)| *n != name);
                    c.props.push((name, t, writable));
                }
                Change::Method(class, name, t, arg) => {
                    let m = methods.entry((class, name)).or_default();
                    m.0.push(t);
                    m.1 = m.1.or(arg);
                }
                Change::Index(class, t) => {
                    env.classes.get_mut(&class).expect("declared above").index = Some(t);
                }
                Change::Global(name, t, arg, span) => {
                    let g = globals
                        .entry(name)
                        .or_insert_with(|| (Vec::new(), None, span));
                    g.0.push(t);
                    g.1 = g.1.or(arg);
                }
            }
        }
        for ((class, name), (ts, arg)) in methods {
            let c = env.classes.get_mut(&class).expect("declared above");
            if crate::env::is_operator(&name) {
                c.operators.retain(|(n, _)| *n != name);
                c.operators.push((name, intersection(ts)));
                continue;
            }
            c.methods.retain(|(n, _)| *n != name);
            c.class_params.retain(|(n, _)| *n != name);
            if let Some(i) = arg {
                c.class_params.push((name.clone(), i));
            }
            c.methods.push((name, intersection(ts)));
        }
        // plain globals first, so `declare T: {...}` is there for `T.f`
        let (fields, plain): (Vec<_>, Vec<_>) =
            globals.into_iter().partition(|(n, _)| n.contains('.'));
        for (name, (ts, arg, _)) in plain.into_iter().chain(fields) {
            if let Some((table, field)) = name.split_once('.') {
                let mut tt = match env.globals.get(table) {
                    Some(Type::Table(tt)) => (**tt).clone(),
                    None => crate::types::TableType::default(),
                    Some(_) => {
                        let span = globals_span(defs, &name);
                        return Err(vec![Diagnostic::error(
                            format!("'{table}' isn't a table, so it can't have '{field}'"),
                            span,
                        )]);
                    }
                };
                tt.props.retain(|(n, _)| &**n != field);
                tt.props.push((Rc::from(field), intersection(ts)));
                env.declare_global_type(table, Type::table(tt));
            } else {
                env.declare_global_type(&name, intersection(ts));
            }
            match arg {
                Some(i) => env.global_class_params.insert(name, i),
                None => env.global_class_params.remove(&name),
            };
        }
        for (class, name, d) in deprecations {
            match d {
                Some(instead) => env.deprecated.insert((class, name), instead),
                None => env.deprecated.remove(&(class, name)),
            };
        }
        env.aliases.extend(aliases);
        env.alias_text.extend(texts);
        env.imported.push(scope);
        *self = env;
        Ok(())
    }

    /// Everything declared, as a definitions file: aliases from definitions
    /// files, then classes (parents before children), then globals, each
    /// sorted by name so it diffs cleanly. What every engine has (the
    /// standard library) is left out, so a built-in class like `vector` only
    /// shows up with what the host added to it, and a built-in global only if
    /// the host gave it another type.
    pub fn definitions(&self) -> String {
        let base = Env::new();
        let mut out = String::new();
        for text in self.alias_text.values() {
            out.push_str(text);
            out.push('\n');
        }
        if !self.alias_text.is_empty() {
            out.push('\n');
        }
        let mut names: Vec<&Rc<str>> = self.classes.keys().collect();
        names.sort();
        let mut written: Vec<Rc<str>> = Vec::new();
        for name in names {
            self.write_class(&mut out, name, &base, &mut written);
        }
        let mut globals: Vec<(&Rc<str>, &Type)> = self
            .globals
            .iter()
            .filter(|(n, _)| self.host.contains(*n) && self.changes_global(&base, n))
            .collect();
        globals.sort_by(|a, b| a.0.cmp(b.0));
        for (name, t) in globals {
            let class = |path: &str| {
                let class = match self.global_class_param(path) {
                    Some(i) => format!("@class(arg{}) ", i + 1),
                    None => String::new(),
                };
                format!("{}{class}", self.deprecated_attr("", path))
            };
            let goes_apart = |path: &str| {
                self.global_class_param(path).is_some() || self.deprecated_global(path).is_some()
            };
            // a table's functions that take a class name get written apart
            if let Type::Table(tt) = t
                && tt
                    .props
                    .iter()
                    .any(|(f, _)| goes_apart(&format!("{name}.{f}")))
            {
                let mut rest = (**tt).clone();
                let mut apart: Vec<_> = Vec::new();
                rest.props.retain(|(f, ft)| {
                    let path = format!("{name}.{f}");
                    let keep = !goes_apart(&path) || functions(ft).is_none();
                    if !keep {
                        apart.push((path, ft.clone()));
                    }
                    keep
                });
                if !rest.props.is_empty() || rest.indexer.is_some() {
                    let _ = writeln!(out, "declare {name}: {}", with_names(&Type::table(rest)));
                }
                apart.sort_by(|a, b| a.0.cmp(&b.0));
                for (path, ft) in apart {
                    for f in functions(&ft).expect("only functions go apart") {
                        let _ = write!(out, "{}declare function {path}", class(&path));
                        write_signature(&mut out, f, false);
                        out.push('\n');
                    }
                }
                continue;
            }
            match functions(t) {
                Some(fs) => {
                    for f in fs {
                        let _ = write!(out, "{}declare function {name}", class(name));
                        write_signature(&mut out, f, false);
                        out.push('\n');
                    }
                }
                None => {
                    let d = self.deprecated_attr("", name);
                    let _ = writeln!(out, "{d}declare {name}: {}", with_names(t));
                }
            }
        }
        while out.ends_with("\n\n") {
            out.pop();
        }
        out
    }

    /// `@deprecated("...") ` if `name` (of `class`, `""` for globals) is, or
    /// nothing.
    fn deprecated_attr(&self, class: &str, name: &str) -> String {
        match self.deprecated.get(&(Rc::from(class), Rc::from(name))) {
            Some(Some(i)) => format!("@deprecated({i:?}) "),
            Some(None) => "@deprecated ".to_string(),
            None => String::new(),
        }
    }

    /// Whether global `name` isn't in `base`, or has another type there.
    fn changes_global(&self, base: &Env, name: &str) -> bool {
        match (self.global(name), base.global(name)) {
            (Some(mine), Some(theirs)) => with_names(mine) != with_names(theirs),
            (mine, _) => mine.is_some(),
        }
    }

    /// Class `name` without what `base` already has of it, or `None` if
    /// there's nothing else to it.
    fn beyond(&self, base: &Env, name: &str) -> Option<ClassType> {
        let mut c = self.class(name)?.clone();
        let Some(b) = base.class(name) else {
            return Some(c);
        };
        c.props
            .retain(|(n, ..)| b.props.iter().all(|(m, ..)| m != n));
        c.methods
            .retain(|(n, _)| b.methods.iter().all(|(m, _)| m != n));
        c.operators
            .retain(|(n, _)| b.operators.iter().all(|(m, _)| m != n));
        let added = c.parent.is_some()
            || c.index.is_some()
            || !(c.props.is_empty() && c.methods.is_empty() && c.operators.is_empty());
        added.then_some(c)
    }

    fn write_class(
        &self,
        out: &mut String,
        name: &Rc<str>,
        base: &Env,
        written: &mut Vec<Rc<str>>,
    ) {
        if written.contains(name) {
            return;
        }
        written.push(name.clone());
        let Some(c) = self.beyond(base, name) else {
            return;
        };
        if let Some(p) = &c.parent {
            self.write_class(out, p, base, written);
        }
        out.push_str("declare class ");
        out.push_str(name);
        if let Some(p) = &c.parent {
            out.push_str(" extends ");
            out.push_str(p);
        }
        out.push('\n');
        let mut props: Vec<_> = c.props.iter().collect();
        props.sort_by(|a, b| a.0.cmp(&b.0));
        for (n, t, writable) in props {
            let read = if *writable { "" } else { "read " };
            let d = self.deprecated_attr(name, n);
            let _ = writeln!(out, "    {d}{read}{n}: {}", with_names(t));
        }
        let mut methods: Vec<_> = c.methods.iter().collect();
        methods.sort_by(|a, b| a.0.cmp(&b.0));
        for (n, t) in methods {
            let fs = functions(t).filter(|fs| fs.iter().all(|f| !f.params.is_empty()));
            let class = match c.class_params.iter().find(|(m, _)| m == n) {
                Some((_, i)) => format!("@class(arg{}) ", i + 1),
                None => String::new(),
            };
            let class = format!("{}{class}", self.deprecated_attr(name, n));
            match fs {
                Some(fs) => {
                    for f in fs {
                        let _ = write!(out, "    {class}function {n}");
                        write_signature(out, f, true);
                        out.push('\n');
                    }
                }
                None => {
                    let _ = writeln!(out, "    function {n}(self, ...: any): ...any");
                }
            }
        }
        let mut ops: Vec<_> = c.operators.iter().collect();
        ops.sort_by(|a, b| a.0.cmp(&b.0));
        for (n, t) in ops {
            for f in functions(t).into_iter().flatten() {
                // `self` when the object comes first, every operand named when
                // it doesn't (`2 * v`)
                let method = matches!(f.params.first(), Some(Type::Class(c)) if c == name);
                let _ = write!(out, "    function {n}");
                write_signature(out, f, method);
                out.push('\n');
            }
        }
        if let Some(t) = &c.index {
            let _ = writeln!(out, "    [string]: {}", with_names(t));
        }
        out.push_str("end\n\n");
    }

    /// What a definitions file declares that this env doesn't have: classes,
    /// parents, members, properties scripts can set, index types and
    /// globals, as `Node`, `Shape extends Node`, `Node.Name`, `Node.Name can
    /// be set`, `Node:Destroy`, `Node[string]` and `world`. Only names get
    /// compared, not types.
    pub fn check_definitions(
        &self,
        defs: &Definitions,
        source: &str,
    ) -> Result<Vec<String>, Vec<Diagnostic>> {
        let mut file = Env::new();
        file.load_definitions(defs, source)?;
        let base = Env::new();
        let mut missing = Vec::new();
        let mut classes: Vec<_> = file
            .classes
            .keys()
            .filter_map(|n| Some((n, file.beyond(&base, n)?)))
            .collect();
        classes.sort_by(|a, b| a.0.cmp(b.0));
        for (name, fc) in classes {
            let Some(mine) = self.class(name) else {
                missing.push(name.to_string());
                continue;
            };
            if let Some(p) = &fc.parent
                && mine.parent.as_ref() != Some(p)
            {
                missing.push(format!("{name} extends {p}"));
            }
            for (n, _, writable) in &fc.props {
                match self.class_member(name, n, false) {
                    Some(crate::ClassMember::Prop(_, w)) => {
                        if *writable && !w {
                            missing.push(format!("{name}.{n} can be set"));
                        }
                    }
                    _ => missing.push(format!("{name}.{n}")),
                }
            }
            for (n, _) in &fc.methods {
                if !matches!(
                    self.class_member(name, n, true),
                    Some(crate::ClassMember::Method(_))
                ) {
                    missing.push(format!("{name}:{n}"));
                } else if let Some(i) = file.class_param(name, n)
                    && self.class_param(name, n) != Some(i)
                {
                    missing.push(format!("{name}:{n} takes a class name"));
                }
            }
            for (n, _) in &fc.operators {
                if self.class_operator(name, n).is_none() {
                    missing.push(format!("{name} {n}"));
                }
            }
            if fc.index.is_some() && self.class_index(name).is_none() {
                missing.push(format!("{name}[string]"));
            }
        }
        let mut globals: Vec<_> = file
            .globals
            .keys()
            .filter(|n| file.changes_global(&base, n) && self.global(n).is_none())
            .map(|n| n.to_string())
            .collect();
        globals.sort();
        missing.extend(globals);
        let mut params: Vec<_> = file.global_class_params.iter().collect();
        params.sort();
        for (path, i) in params {
            if self.global_path(path).is_none() {
                missing.push(path.to_string());
            } else if self.global_class_param(path) != Some(*i) {
                missing.push(format!("{path} takes a class name"));
            }
        }
        Ok(missing)
    }
}

/// Which argument (0 is the first, after `self` for a method) `@class(param)`
/// means, for a function whose type is `t` as written in `te`. It has to be a
/// string.
fn class_arg(t: &Type, te: &TypeExpr, param: &str, method: bool) -> Result<usize, String> {
    let rhue_parser::ast::TypeKind::Function { params, .. } = &te.kind else {
        unreachable!("a declared function is a function type");
    };
    let skip = usize::from(method);
    let Some(j) = params
        .iter()
        .skip(skip)
        .position(|p| p.name.as_deref() == Some(param))
    else {
        return Err(format!("'{param}' isn't one of the function's parameters"));
    };
    match t {
        Type::Function(f) if matches!(f.params.get(j + skip), Some(Type::String)) => Ok(j),
        _ => Err(format!("`@class({param})` needs '{param}' to be a string")),
    }
}

/// Where `declare function name` is in the file, for an error about it.
fn globals_span(defs: &Definitions, name: &str) -> rhue_common::Span {
    defs.items
        .iter()
        .find_map(|d| match d {
            Declaration::Global { name: n, span, .. } if &**n == name => Some(*span),
            _ => None,
        })
        .unwrap_or_default()
}

/// Every alias once, so a broken one fails here (like [`Env::import`]).
fn check_aliases(c: &mut Checker, aliases: &HashMap<Rc<str>, Rc<AliasDef>>) {
    for alias in aliases.values() {
        let mut args = Vec::new();
        let mut packs = Vec::new();
        for g in &alias.generics {
            let var = Type::Generic(GenericVar::new(g.name.clone(), g.pack));
            if g.pack {
                packs.push(Pack {
                    types: Vec::new(),
                    variadic: Some(var),
                });
            } else {
                args.push(var);
            }
        }
        c.expand(&Type::named(alias.clone(), args, packs));
    }
}

/// A function type's overloads, if it's a function (or an intersection of
/// them).
fn functions(t: &Type) -> Option<Vec<&FnType>> {
    match t {
        Type::Function(f) => Some(vec![f]),
        Type::Intersection(ts) => ts
            .iter()
            .map(|t| match t {
                Type::Function(f) => Some(&**f),
                _ => None,
            })
            .collect(),
        _ => None,
    }
}

/// `<T>(self, arg1: T, ...: U): R` after a declared function's name. Types
/// don't keep parameter names, so they're numbered.
fn write_signature(out: &mut String, f: &FnType, method: bool) {
    if !f.generics.is_empty() {
        let g: Vec<String> = f.generics.iter().map(|g| g.display()).collect();
        let _ = write!(out, "<{}>", g.join(", "));
    }
    out.push('(');
    let mut params = f.params.iter();
    let mut first = true;
    if method {
        params.next();
        out.push_str("self");
        first = false;
    }
    for (i, p) in params.enumerate() {
        if !first {
            out.push_str(", ");
        }
        first = false;
        let _ = write!(out, "arg{}: {}", i + 1, with_names(p));
    }
    if let Some(v) = &f.variadic {
        if !first {
            out.push_str(", ");
        }
        out.push_str("...: ");
        variadic_with_names(out, v);
    }
    out.push_str("): ");
    pack_with_names(out, &f.rets);
}
