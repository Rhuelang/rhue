//! The type representation.

use std::cell::OnceCell;
use std::fmt;
use std::rc::Rc;

pub use rhue_parser::ast::Access;
use std::sync::atomic::{AtomicU32, Ordering};

use rhue_parser::ast::TypeExpr;

use crate::budget::{grow, scan, step};

/// A type. Cheap to clone, compound types are behind `Rc`.
#[derive(Clone, Debug)]
pub enum Type {
    /// Opts out of checking, compatible with everything both ways.
    Any,
    /// Every value is an `unknown`, but you can't do anything with one until
    /// it's refined (`type(x) == "number"`).
    Unknown,
    /// No value (what `error(...)` returns).
    Never,
    /// The type of something that already caused an error. Acts like `any` so
    /// one mistake doesn't cascade.
    Error,
    Nil,
    Boolean,
    Number,
    String,
    /// `true` / `false` as types.
    BoolLit(bool),
    /// `"on"` as a type.
    StrLit(Rc<str>),
    Function(Rc<FnType>),
    Table(Rc<TableType>),
    /// A host (userdata) type, by name. Its members live in the
    /// [`Env`](crate::Env).
    Class(Rc<str>),
    /// Normalised: flat, no duplicates, at least two members.
    Union(Rc<[Type]>),
    /// Used for overloaded functions.
    Intersection(Rc<[Type]>),
    /// A generic parameter (`T` inside `function f<T>(x: T)`).
    Generic(Rc<GenericVar>),
    /// A reference to a type alias, expanded on demand (aliases can be
    /// recursive: `type List = { value: number, next: List? }`).
    Named(Rc<NamedType>),
}

#[derive(Debug)]
pub struct GenericVar {
    pub name: Rc<str>,
    pub id: u32,
    /// A generic type pack (`T...`). Stands for any number of types, and only
    /// ever shows up as a variadic (a function's `...` or a result pack's
    /// tail).
    pub pack: bool,
}

static NEXT_GENERIC: AtomicU32 = AtomicU32::new(0);

impl GenericVar {
    pub fn fresh(name: Rc<str>) -> Rc<Self> {
        Self::new(name, false)
    }

    pub fn new(name: Rc<str>, pack: bool) -> Rc<Self> {
        Rc::new(GenericVar {
            name,
            id: NEXT_GENERIC.fetch_add(1, Ordering::Relaxed),
            pack,
        })
    }

    /// `T` or `T...`.
    pub fn display(&self) -> String {
        if self.pack {
            format!("{}...", self.name)
        } else {
            self.name.to_string()
        }
    }
}

/// A type alias as declared. Its body gets resolved when a use is expanded.
#[derive(Debug)]
pub struct AliasDef {
    pub name: Rc<str>,
    /// Its parameters as written (types, then packs, maybe with defaults).
    pub generics: Vec<rhue_parser::ast::GenericParam>,
    pub body: TypeExpr,
    /// How many alias scopes were open where it got declared.
    pub scope_depth: usize,
    /// How many generic scopes were open there (aliases inside a generic
    /// function can mention its parameters).
    pub generic_depth: usize,
    /// For an alias imported with a module's types (see
    /// [`Env::import`](crate::Env::import)), the aliases its body can name,
    /// which is all it can name (besides host types). Expanding it in any
    /// checker resolves the body there instead of in the checker's scopes.
    pub closed: Option<std::rc::Weak<ClosedScope>>,
}

/// The aliases imported along with one module's (or chunk's) types, by name.
pub type ClosedScope = std::cell::RefCell<crate::HashMap<Rc<str>, Rc<AliasDef>>>;

#[derive(Debug)]
pub struct NamedType {
    pub alias: Rc<AliasDef>,
    /// One per type parameter (defaults filled in).
    pub args: Vec<Type>,
    /// One per pack parameter.
    pub packs: Vec<Pack>,
    pub expanded: OnceCell<Type>,
    /// See `MAX_DEPTH`.
    depth: u32,
}

impl Drop for NamedType {
    /// Expanding an alias hangs the result off it, and `x = x.next` over and
    /// over makes that as long a chain as there are lines.
    fn drop(&mut self) {
        if let Some(t) = self.expanded.take() {
            grow(|| drop(t));
        }
    }
}

/// How deep types nest. One that'd go deeper is `any` instead, so walking (or
/// dropping) one never runs out of stack. Nothing a person writes gets close,
/// but `x = wrap(x)` or a few hundred functions returning each other's results
/// in a table do.
pub const MAX_DEPTH: u32 = 200;

#[derive(Clone, Debug, Default)]
pub struct Pack {
    pub types: Vec<Type>,
    /// `...T`: any number of further values.
    pub variadic: Option<Type>,
}

impl Pack {
    pub fn one(t: Type) -> Self {
        Pack {
            types: vec![t],
            variadic: None,
        }
    }

    pub fn empty() -> Self {
        Pack::default()
    }

    /// Any number of `any`s.
    pub fn any() -> Self {
        Pack {
            types: Vec::new(),
            variadic: Some(Type::Any),
        }
    }

    /// The type of value `i`, `nil` past the end of a fixed pack. A value from
    /// a generic pack (`T...`) could be anything, nil included.
    pub fn get(&self, i: usize) -> Type {
        match self.types.get(i) {
            Some(t) => t.clone(),
            None => match &self.variadic {
                Some(v) if v.pack_var().is_some() => Type::Unknown,
                Some(v) => v.clone(),
                None => Type::Nil,
            },
        }
    }

    fn depth(&self) -> u32 {
        let types = self.types.iter().chain(&self.variadic);
        types.map(Type::depth).max().unwrap_or(0)
    }

    /// The first value, the way a single expression uses it.
    pub fn first(&self) -> Type {
        self.get(0)
    }
}

#[derive(Clone, Debug)]
pub struct FnType {
    pub generics: Vec<Rc<GenericVar>>,
    pub params: Vec<Type>,
    pub variadic: Option<Type>,
    pub rets: Pack,
    /// See `MAX_DEPTH`, [`Type::function`] fills it in.
    pub depth: u32,
}

impl FnType {
    /// `(...any) -> ...any`
    pub fn any() -> Self {
        FnType {
            generics: Vec::new(),
            params: Vec::new(),
            variadic: Some(Type::Any),
            rets: Pack::any(),
            depth: 0,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct TableType {
    /// In declaration order.
    pub props: Vec<(Rc<str>, Type)>,
    pub indexer: Option<(Type, Type)>,
    /// Built from a table literal. Assigning a new field to the local holding
    /// it adds the field.
    pub unsealed: bool,
    /// Set by `setmetatable`. Fields this table doesn't have get looked up
    /// through the metatable's `__index`, and operators use its metamethods.
    pub meta: Option<Meta>,
    /// `T.__index = T` (the usual class), this table is its own `__index`.
    pub index_self: bool,
    /// Might have fields it doesn't list, which read and write as `any`. That's
    /// `self` inside a class's methods (an instance whose fields past the
    /// constructor's aren't known).
    pub open: bool,
    /// Properties that are only readable or only writable (`read x: T`, `write
    /// y: T`), every other property is both.
    pub access: Vec<(Rc<str>, Access)>,
    /// See `MAX_DEPTH`, [`Type::table`] fills it in.
    pub depth: u32,
}

/// A table's metatable, as the checker knows it.
#[derive(Clone, Debug)]
pub enum Meta {
    /// The table held by a local, looked up when needed. A class table keeps
    /// gaining methods after instances get made with it.
    Local { id: u32, name: Rc<str> },
    /// Any other metatable, by its type at the `setmetatable` call.
    Type(Type),
}

impl TableType {
    /// What property `name` allows.
    pub fn access(&self, name: &str) -> Access {
        self.access
            .iter()
            .find(|(n, _)| &**n == name)
            .map_or(Access::ReadWrite, |(_, a)| *a)
    }

    pub fn prop(&self, name: &str) -> Option<&Type> {
        self.props
            .iter()
            .find(|(n, _)| &**n == name)
            .map(|(_, t)| t)
    }

    /// `{}` from a literal. Nothing's known yet, so it fits any table type.
    pub fn is_empty_literal(&self) -> bool {
        self.unsealed && self.props.is_empty() && self.indexer.is_none()
    }
}

impl Type {
    /// A function type, or `any` if it'd nest past `MAX_DEPTH`.
    pub fn function(mut f: FnType) -> Type {
        let inside = f.params.iter().chain(&f.variadic).map(Type::depth);
        f.depth = inside.fold(f.rets.depth(), u32::max) + 1;
        if f.depth > MAX_DEPTH {
            return Type::Any;
        }
        Type::Function(Rc::new(f))
    }

    /// A table type, or `any` if it'd nest past `MAX_DEPTH`.
    pub fn table(mut t: TableType) -> Type {
        scan(t.props.len());
        let props = t.props.iter().map(|(_, p)| p.depth());
        let indexer = t.indexer.iter().map(|(k, v)| k.depth().max(v.depth()));
        let meta = match &t.meta {
            Some(Meta::Type(m)) => m.depth(),
            _ => 0,
        };
        t.depth = props.chain(indexer).fold(meta, u32::max) + 1;
        if t.depth > MAX_DEPTH {
            return Type::Any;
        }
        Type::Table(Rc::new(t))
    }

    /// A use of `alias`, or `any` if its arguments nest past `MAX_DEPTH`.
    pub fn named(alias: Rc<AliasDef>, args: Vec<Type>, packs: Vec<Pack>) -> Type {
        let args_depth = args.iter().map(Type::depth);
        let depth = packs.iter().map(Pack::depth).chain(args_depth).max();
        let depth = depth.unwrap_or(0) + 1;
        if depth > MAX_DEPTH {
            return Type::Any;
        }
        Type::Named(Rc::new(NamedType {
            alias,
            args,
            packs,
            expanded: OnceCell::new(),
            depth,
        }))
    }

    /// How deep it nests. What an alias expands to doesn't count, that's only
    /// there once something looks.
    pub fn depth(&self) -> u32 {
        match self {
            Type::Function(f) => f.depth,
            Type::Table(t) => t.depth,
            Type::Named(n) => n.depth,
            // flat, so this doesn't go further than one level
            Type::Union(ts) | Type::Intersection(ts) => {
                ts.iter().map(Type::depth).max().unwrap_or(0) + 1
            }
            _ => 0,
        }
    }

    /// `{T}`
    pub fn array(elem: Type) -> Type {
        Type::table(TableType {
            props: Vec::new(),
            indexer: Some((Type::Number, elem)),
            ..TableType::default()
        })
    }

    pub fn optional(t: Type) -> Type {
        union([t, Type::Nil])
    }

    /// The generic pack this is, if it is one (`T...`).
    pub fn pack_var(&self) -> Option<&Rc<GenericVar>> {
        match self {
            Type::Generic(g) if g.pack => Some(g),
            _ => None,
        }
    }

    /// `any` and the error type switch checking off.
    pub fn is_any(&self) -> bool {
        matches!(self, Type::Any | Type::Error)
    }

    /// Structural identity, for de-duplicating unions (not subtyping).
    pub fn same(&self, other: &Type) -> bool {
        use Type::*;
        match (self, other) {
            (Any, Any) | (Unknown, Unknown) | (Never, Never) | (Error, Error) => true,
            (Nil, Nil) | (Boolean, Boolean) | (Number, Number) | (String, String) => true,
            (BoolLit(a), BoolLit(b)) => a == b,
            (StrLit(a), StrLit(b)) => a == b,
            (Function(a), Function(b)) => Rc::ptr_eq(a, b),
            (Table(a), Table(b)) => Rc::ptr_eq(a, b),
            (Class(a), Class(b)) => a == b,
            (Generic(a), Generic(b)) => a.id == b.id,
            (Named(a), Named(b)) => {
                Rc::ptr_eq(a, b)
                    || !step()
                    || Rc::ptr_eq(&a.alias, &b.alias)
                        && a.args.len() == b.args.len()
                        && a.args.iter().zip(&b.args).all(|(x, y)| x.same(y))
            }
            (Union(a), Union(b)) | (Intersection(a), Intersection(b)) => {
                a.len() == b.len() && a.iter().all(|x| b.iter().any(|y| x.same(y)))
            }
            _ => false,
        }
    }

    /// The members of a union, or the type itself.
    pub fn members(&self) -> Vec<Type> {
        match self {
            Type::Union(ts) => ts.to_vec(),
            t => vec![t.clone()],
        }
    }

    pub fn can_be_nil(&self) -> bool {
        match self {
            Type::Nil | Type::Unknown => true,
            Type::Union(ts) => ts.iter().any(|t| t.can_be_nil()),
            _ => false,
        }
    }

    /// The type without `nil`.
    pub fn strip_nil(&self) -> Type {
        match self {
            Type::Union(ts) => union(ts.iter().filter(|t| !matches!(t, Type::Nil)).cloned()),
            Type::Nil => Type::Never,
            t => t.clone(),
        }
    }

    /// What's left when a value of this type is truthy.
    pub fn truthy(&self) -> Type {
        match self {
            Type::Nil | Type::BoolLit(false) => Type::Never,
            Type::Boolean => Type::BoolLit(true),
            Type::Union(ts) => union(ts.iter().map(|t| t.truthy())),
            t => t.clone(),
        }
    }

    /// What's left when a value of this type is falsy (`nil` or `false`).
    pub fn falsy(&self) -> Type {
        match self {
            Type::Nil | Type::BoolLit(false) => self.clone(),
            Type::Boolean => Type::BoolLit(false),
            Type::Any | Type::Error => self.clone(),
            Type::Unknown => union([Type::Nil, Type::BoolLit(false)]),
            Type::Union(ts) => union(ts.iter().map(|t| t.falsy())),
            _ => Type::Never,
        }
    }

    /// The type a variable gets from this starting value. Literals widen
    /// (`local s = "a"` is a `string`, not `"a"`).
    pub fn widen(&self) -> Type {
        match self {
            Type::BoolLit(_) => Type::Boolean,
            Type::StrLit(_) => Type::String,
            Type::Union(ts) => union(ts.iter().map(|t| t.widen())),
            t => t.clone(),
        }
    }
}

/// Builds a normalised union.
pub fn union(types: impl IntoIterator<Item = Type>) -> Type {
    let mut out: Vec<Type> = Vec::new();
    let add = |t: Type, out: &mut Vec<Type>| {
        scan(out.len());
        if !out.iter().any(|o| o.same(&t)) {
            out.push(t);
        }
    };
    for t in types {
        match t {
            Type::Union(ts) => ts.iter().for_each(|t| add(t.clone(), &mut out)),
            Type::Never => {}
            t => add(t, &mut out),
        }
    }
    if let Some(e) = out.iter().find(|t| matches!(t, Type::Error | Type::Any)) {
        return e.clone();
    }
    if out.iter().any(|t| matches!(t, Type::Unknown)) {
        return Type::Unknown;
    }
    // literals get absorbed by their base type, `true | false` is `boolean`
    let has = |out: &[Type], f: fn(&Type) -> bool| out.iter().any(f);
    if has(&out, |t| matches!(t, Type::String)) {
        out.retain(|t| !matches!(t, Type::StrLit(_)));
    }
    if has(&out, |t| matches!(t, Type::BoolLit(true)))
        && has(&out, |t| matches!(t, Type::BoolLit(false)))
    {
        out.retain(|t| !matches!(t, Type::BoolLit(_)));
        out.push(Type::Boolean);
    }
    if has(&out, |t| matches!(t, Type::Boolean)) {
        out.retain(|t| !matches!(t, Type::BoolLit(_)));
    }
    match out.len() {
        0 => Type::Never,
        1 => out.pop().unwrap(),
        _ => Type::Union(out.into()),
    }
}

pub fn intersection(types: impl IntoIterator<Item = Type>) -> Type {
    let mut out: Vec<Type> = Vec::new();
    for t in types {
        match t {
            Type::Intersection(ts) => out.extend(ts.iter().cloned()),
            Type::Unknown => {}
            t if !out.iter().any(|o| o.same(&t)) => out.push(t),
            _ => {}
        }
    }
    match out.len() {
        0 => Type::Unknown,
        1 => out.pop().unwrap(),
        _ => Type::Intersection(out.into()),
    }
}

// ─ Display, in Luau's Notation ───────────────────────────────────────────────

/// How many types get written before the rest is `...`. Plenty for a message
/// or a hover, and a type that holds another one twice, and that one another
/// twice, is enormous written out.
const MAX_SHOWN: u32 = 1000;

impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Printer::show(f, |p| p.ty(self))
    }
}

impl fmt::Display for FnType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Printer::show(f, |p| p.function(self))
    }
}

impl fmt::Display for Pack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Printer::show(f, |p| match (&self.types[..], &self.variadic) {
            ([one], None) => p.ty(one),
            _ => p.pack(self),
        })
    }
}

impl fmt::Display for TableType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Printer::show(f, |p| p.table(self))
    }
}

struct Printer {
    out: String,
    left: u32,
}

impl Printer {
    fn show(f: &mut fmt::Formatter<'_>, write: impl FnOnce(&mut Printer)) -> fmt::Result {
        let mut p = Printer {
            out: String::new(),
            left: MAX_SHOWN,
        };
        write(&mut p);
        f.write_str(&p.out)
    }

    /// Writes `items` with `sep` in between, and `...` for what doesn't fit.
    fn list<T>(
        &mut self,
        sep: &str,
        items: impl IntoIterator<Item = T>,
        mut write: impl FnMut(&mut Self, T),
    ) {
        for (i, item) in items.into_iter().enumerate() {
            if i > 0 {
                self.out.push_str(sep);
            }
            if self.left == 0 {
                self.out.push_str("...");
                return;
            }
            write(self, item);
        }
    }

    fn ty(&mut self, t: &Type) {
        if self.left == 0 {
            self.out.push_str("...");
            return;
        }
        self.left -= 1;
        grow(|| self.ty_inner(t));
    }

    fn ty_inner(&mut self, t: &Type) {
        let word = match t {
            Type::Any => "any",
            Type::Unknown => "unknown",
            Type::Never => "never",
            Type::Error => "*error-type*",
            Type::Nil => "nil",
            Type::Boolean => "boolean",
            Type::Number => "number",
            Type::String => "string",
            Type::BoolLit(true) => "true",
            Type::BoolLit(false) => "false",
            Type::Class(name) => name,
            Type::StrLit(s) => {
                self.out.push('"');
                self.out.push_str(s);
                "\""
            }
            Type::Generic(g) => return self.out.push_str(&g.display()),
            Type::Function(f) => return self.function(f),
            Type::Table(t) => return self.table(t),
            Type::Named(n) => return self.named(n),
            Type::Union(ts) => {
                let mut non_nil = ts.iter().filter(|t| !matches!(t, Type::Nil));
                if let (2, Some(one), None) = (ts.len(), non_nil.next(), non_nil.next()) {
                    self.paren(one);
                    "?"
                } else {
                    return self.list(" | ", ts.iter(), Self::paren);
                }
            }
            Type::Intersection(ts) => return self.list(" & ", ts.iter(), Self::paren),
        };
        self.out.push_str(word);
    }

    /// Parenthesises function types (and nested unions) inside `|`, `&`, `?`.
    fn paren(&mut self, t: &Type) {
        if matches!(
            t,
            Type::Function(_) | Type::Union(_) | Type::Intersection(_)
        ) {
            self.out.push('(');
            self.ty(t);
            self.out.push(')');
        } else {
            self.ty(t);
        }
    }

    fn named(&mut self, n: &NamedType) {
        self.out.push_str(&n.alias.name);
        if n.args.is_empty() && n.packs.is_empty() {
            return;
        }
        self.out.push('<');
        self.list(", ", &n.args, Self::ty);
        if !n.args.is_empty() && !n.packs.is_empty() {
            self.out.push_str(", ");
        }
        self.list(", ", &n.packs, |p, pack| {
            match (&pack.types[..], &pack.variadic) {
                ([], Some(v)) if v.pack_var().is_some() => p.ty(v),
                _ => p.pack(pack),
            }
        });
        self.out.push('>');
    }

    /// A pack in parentheses.
    fn pack(&mut self, p: &Pack) {
        self.values(&p.types, p.variadic.as_ref());
    }

    fn values(&mut self, types: &[Type], variadic: Option<&Type>) {
        self.out.push('(');
        self.list(", ", types, Self::ty);
        if let Some(v) = variadic {
            if !types.is_empty() {
                self.out.push_str(", ");
            }
            self.variadic(v);
        }
        self.out.push(')');
    }

    /// A variadic slot as written: `...T`, or a generic pack `T...` as-is.
    fn variadic(&mut self, v: &Type) {
        match v.pack_var() {
            Some(g) => self.out.push_str(&g.display()),
            None => {
                self.out.push_str("...");
                self.ty(v);
            }
        }
    }

    fn function(&mut self, f: &FnType) {
        if !f.generics.is_empty() {
            let g: Vec<String> = f.generics.iter().map(|g| g.display()).collect();
            self.out.push_str(&format!("<{}>", g.join(", ")));
        }
        self.values(&f.params, f.variadic.as_ref());
        self.out.push_str(" -> ");
        match (&f.rets.types[..], &f.rets.variadic) {
            ([one], None) => self.paren(one),
            ([], Some(v)) => self.variadic(v),
            _ => self.pack(&f.rets),
        }
    }

    fn table(&mut self, t: &TableType) {
        self.fields(t);
        match &t.meta {
            Some(Meta::Local { name, .. }) => {
                self.out.push_str(" with metatable ");
                self.out.push_str(name);
            }
            Some(Meta::Type(m)) => {
                self.out.push_str(" with metatable ");
                self.ty(m);
            }
            None => {}
        }
    }

    fn fields(&mut self, t: &TableType) {
        if t.props.is_empty() && !t.index_self && !t.open {
            match &t.indexer {
                None => return self.out.push_str("{}"),
                Some((Type::Number, v)) => {
                    self.out.push('{');
                    self.ty(v);
                    return self.out.push('}');
                }
                _ => {}
            }
        }
        self.out.push_str("{ ");
        let start = self.out.len();
        if t.index_self {
            self.out.push_str("__index: <self>");
            if !t.props.is_empty() {
                self.out.push_str(", ");
            }
        }
        self.list(", ", &t.props, |p, (n, ty)| {
            p.out.push_str(t.access(n).prefix());
            p.out.push_str(n);
            p.out.push_str(": ");
            p.ty(ty);
        });
        if let Some((k, v)) = &t.indexer {
            if self.out.len() > start {
                self.out.push_str(", ");
            }
            self.out.push('[');
            self.ty(k);
            self.out.push_str("]: ");
            self.ty(v);
        }
        if t.open {
            if self.out.len() > start {
                self.out.push_str(", ");
            }
            self.out.push_str("...");
        }
        self.out.push_str(" }");
    }
}
