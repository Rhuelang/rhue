//! The language server's analysis, kept apart from the protocol plumbing in
//! `main.rs` (so it can be tested on plain strings).
//!
//! Requests analyze the document with [`Engine::analyze`] (parse, resolve,
//! check, and record expression types, local definitions and references, and
//! members), which takes a few milliseconds for a normal script. [`Docs`] keeps
//! an engine per document and caches analyses (see there). Modules a document
//! `require`s get found next to it on disk (`a.b` is `a/b.rhue` or
//! `a/b/init.rhue`), preferring the text of documents open in the editor.
//!
//! Every engine reads the host's definitions files first (`.d.rhue`, see
//! [`Docs::definitions`]), so scripts written for a host get checked
//! against what it has. A definitions file that's open gets its own errors
//! as diagnostics.
//!
//! Positions are LSP's, lines and UTF-16 columns.

#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell, RefMut};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::uri::UriExt;
use lsp_types::{
    CompletionItem, CompletionItemKind, Diagnostic, DiagnosticSeverity, DiagnosticTag, Hover,
    HoverContents, Location, MarkupContent, MarkupKind, NumberOrString, ParameterInformation,
    ParameterLabel, Position, Range, SignatureHelp, SignatureInformation, TextEdit, Uri,
    WorkspaceEdit,
};
use rhue::{Analysis, Engine, Outline, Span, TypeMode};

mod actions;
mod crossfile;
mod symbols;
mod tokens;
pub mod uri;

pub use actions::{code_actions, inlay_hints};
pub use symbols::{document_symbols, workspace_symbols};
pub use tokens::{LEGEND_MODIFIERS, LEGEND_TYPES, semantic_tokens};

/// Converts between byte offsets and LSP positions for one text.
pub struct LineIndex<'a> {
    text: &'a str,
    starts: Vec<usize>,
}

impl<'a> LineIndex<'a> {
    pub fn new(text: &'a str) -> Self {
        let mut starts = vec![0];
        starts.extend(text.match_indices('\n').map(|(i, _)| i + 1));
        LineIndex { text, starts }
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "positions in a source, capped at 4 GiB by the lexer"
    )]
    pub fn position(&self, offset: usize) -> Position {
        let offset = offset.min(self.text.len());
        let line = self.starts.partition_point(|&s| s <= offset) - 1;
        let col: usize = self.text[self.starts[line]..offset]
            .chars()
            .map(char::len_utf16)
            .sum();
        Position::new(line as u32, col as u32)
    }

    #[expect(
        clippy::cast_possible_truncation,
        reason = "positions in a source, capped at 4 GiB by the lexer"
    )]
    pub fn offset(&self, pos: Position) -> usize {
        let Some(&start) = self.starts.get(pos.line as usize) else {
            return self.text.len();
        };
        let mut units = 0u32;
        for (i, c) in self.text[start..].char_indices() {
            if units >= pos.character || c == '\n' {
                return start + i;
            }
            units += c.len_utf16() as u32;
        }
        self.text.len()
    }

    pub fn range(&self, span: Span) -> Range {
        Range::new(
            self.position(span.start as usize),
            self.position(span.end as usize),
        )
    }
}

/// The documents open in the editor, and what's been worked out about them.
///
/// Analysis is incremental per file. Each document keeps its own [`Engine`],
/// which remembers the types of the modules it `require`s, so typing in a file
/// only re-checks that file. The last analysis of each document is cached by
/// its text, so the pile of requests an editor sends after a keystroke
/// (diagnostics, then hover, signature help, ...) share one. Changing, opening
/// or closing another document, or a file changing on disk, throws out whatever
/// could depend on it.
#[derive(Default)]
pub struct Docs {
    pub open: HashMap<Uri, String>,
    engines: RefCell<HashMap<Uri, (Engine, Deps)>>,
    analyses: RefCell<HashMap<Uri, (String, Rc<Analysis>)>>,
    /// Outlines of files (open or on disk) by path, with the text each one was
    /// made from.
    outlines: RefCell<HashMap<PathBuf, (String, Rc<Outline>)>>,
    /// The workspace folders, searched for symbols and references.
    pub roots: Vec<PathBuf>,
    /// The definitions files (`.d.rhue`) every engine reads, from the
    /// `rhue.definitions` setting (see [`definitions_setting`]). Empty means
    /// the `*.d.rhue` files at the top of each workspace folder.
    pub definitions: Vec<PathBuf>,
    /// Lints the `rhue.nolint` setting turns off (see [`nolint_setting`]).
    pub nolint: Vec<rhue::Lint>,
    stats: Rc<Stats>,
}

/// The module files an engine has read (directly or not).
type Deps = Rc<RefCell<HashSet<PathBuf>>>;

/// How much work the server's done (for tests and logging).
#[derive(Default, Debug)]
pub struct Stats {
    /// Documents analyzed (cache misses).
    pub analyses: Cell<u32>,
    /// Module sources read while checking `require`s.
    pub module_loads: Cell<u32>,
}

impl Docs {
    /// A document got opened, or its whole text replaced. Returns the other
    /// open documents whose analysis might have changed.
    pub fn set_text(&mut self, uri: &Uri, text: String) -> Vec<Uri> {
        self.open.insert(uri.clone(), text);
        self.invalidate(uri)
    }

    /// Applies an editor's change to a document, either a range swapped for new
    /// text or (no range) the whole text. Returns the other open documents
    /// whose analysis might have changed (they `require` it).
    pub fn apply_change(&mut self, uri: &Uri, range: Option<Range>, new_text: &str) -> Vec<Uri> {
        let Some(text) = self.open.get_mut(uri) else {
            return Vec::new();
        };
        match range {
            Some(r) => {
                let idx = LineIndex::new(text);
                let (start, end) = (idx.offset(r.start), idx.offset(r.end));
                let end = end.max(start);
                text.replace_range(start..end, new_text);
            }
            None => *text = new_text.to_string(),
        }
        self.invalidate(uri)
    }

    /// Closes a document (modules read its file on disk from now on).
    pub fn close(&mut self, uri: &Uri) -> Vec<Uri> {
        self.open.remove(uri);
        self.engines.borrow_mut().remove(uri);
        self.analyses.borrow_mut().remove(uri);
        self.invalidate(uri)
    }

    /// Files changed on disk (saved, or changed outside the editor). Every
    /// document that read a module might see new types, so those get returned.
    /// With definitions files around, one of them might have changed, so
    /// that's every document.
    pub fn files_changed(&mut self) -> Vec<Uri> {
        if !self.definition_files().is_empty() {
            return self.forget_all();
        }
        let mut affected: Vec<Uri> = self
            .engines
            .borrow()
            .iter()
            .filter(|(_, (_, deps))| !deps.borrow().is_empty())
            .map(|(u, _)| u.clone())
            .collect();
        affected.sort();
        for u in &affected {
            self.engines.borrow_mut().remove(u);
            self.analyses.borrow_mut().remove(u);
        }
        affected
    }

    /// `changed` has new text: forget its analysis, plus the engines and
    /// analyses of documents that read it as a module. Its own engine stays,
    /// the modules *it* requires didn't change.
    fn invalidate(&mut self, changed: &Uri) -> Vec<Uri> {
        self.analyses.borrow_mut().remove(changed);
        let Ok(path) = changed.to_file_path() else {
            return Vec::new();
        };
        if self.definition_files().contains(&path) {
            let mut all = self.forget_all();
            all.retain(|u| u != changed);
            return all;
        }
        let mut affected: Vec<Uri> = self
            .engines
            .borrow()
            .iter()
            .filter(|(u, (_, deps))| *u != changed && deps.borrow().contains(&path))
            .map(|(u, _)| u.clone())
            .collect();
        affected.sort();
        for u in &affected {
            self.engines.borrow_mut().remove(u);
            self.analyses.borrow_mut().remove(u);
        }
        affected
    }

    /// Uses `files` as the definitions files from now on (the setting
    /// changed). Returns the open documents, which all get checked again.
    pub fn set_definitions(&mut self, files: Vec<PathBuf>) -> Vec<Uri> {
        self.definitions = files;
        self.forget_all()
    }

    /// Turns off these lints from now on (the setting changed). Returns the
    /// open documents, which all get checked again.
    pub fn set_nolint(&mut self, lints: Vec<rhue::Lint>) -> Vec<Uri> {
        self.nolint = lints;
        self.forget_all()
    }

    /// Throws out every engine and analysis, returns the open documents.
    fn forget_all(&mut self) -> Vec<Uri> {
        self.engines.borrow_mut().clear();
        self.analyses.borrow_mut().clear();
        let mut open: Vec<Uri> = self.open.keys().cloned().collect();
        open.sort();
        open
    }

    /// The definitions files engines read: the setting's, or the `*.d.rhue`
    /// files at the top of each workspace folder.
    pub fn definition_files(&self) -> Vec<PathBuf> {
        if !self.definitions.is_empty() {
            return self.definitions.clone();
        }
        let mut out = Vec::new();
        for root in &self.roots {
            let Ok(entries) = std::fs::read_dir(root) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if is_definitions(&path) && path.is_file() {
                    out.push(path);
                }
            }
        }
        out.sort();
        out
    }

    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    /// `uri`'s analysis of `text` (with no member query), cached.
    pub fn analyze(&self, uri: &Uri, text: &str) -> Rc<Analysis> {
        if let Some((t, a)) = self.analyses.borrow().get(uri)
            && t == text
        {
            return a.clone();
        }
        let a = Rc::new(self.engine_for(uri).analyze(text, None));
        self.stats.analyses.set(self.stats.analyses.get() + 1);
        self.analyses
            .borrow_mut()
            .insert(uri.clone(), (text.to_string(), a.clone()));
        a
    }

    /// The path of the module `name` as `uri`'s document would `require` it, if
    /// there is one (open in the editor or on disk).
    pub fn module_path(&self, uri: &Uri, name: &str) -> Option<PathBuf> {
        if !rhue::is_module_name(name) {
            return None;
        }
        let dir = uri.to_file_path().ok()?.parent()?.to_path_buf();
        rhue::module_paths(&dir, name)
            .into_iter()
            .find(|p| self.text_at(p).is_some())
    }

    /// The outline of the file at `path` (its open text if it's open), and that
    /// text. Cached by text.
    pub fn outline_at(&self, path: &Path) -> Option<(String, Rc<Outline>)> {
        let text = self.text_at(path)?;
        if let Some((t, o)) = self.outlines.borrow().get(path)
            && *t == text
        {
            return Some((text, o.clone()));
        }
        let o = Rc::new(rhue::outline(&text));
        self.outlines
            .borrow_mut()
            .insert(path.to_path_buf(), (text.clone(), o.clone()));
        Some((text, o))
    }

    /// Every `.rhue` file in the workspace folders (skipping hidden folders,
    /// `target` and `node_modules`), plus every open document.
    pub fn workspace_files(&self) -> Vec<PathBuf> {
        const MAX_FILES: usize = 20_000;
        let mut out: Vec<PathBuf> = self
            .open
            .keys()
            .filter_map(|u| u.to_file_path().ok())
            .collect();
        let mut stack: Vec<PathBuf> = self.roots.clone();
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let name = entry.file_name();
                let name = name.to_string_lossy();
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if kind.is_dir() {
                    if !name.starts_with('.') && name != "target" && name != "node_modules" {
                        stack.push(path);
                    }
                } else if name.ends_with(".rhue")
                    && !name.ends_with(".d.rhue")
                    && out.len() < MAX_FILES
                {
                    out.push(path);
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }

    fn text_at(&self, path: &Path) -> Option<String> {
        let open = crate::uri::from_file_path(path)
            .ok()
            .and_then(|u| self.open.get(&u).cloned());
        open.or_else(|| std::fs::read_to_string(path).ok())
    }

    /// The engine that analyzes `uri`. Unchecked files get checked non-strictly
    /// (annotations are checked, nothing else), and modules resolve next to the
    /// document. It's kept until something it might depend on changes. Don't
    /// hold onto it across a call to [`analyze`](Self::analyze).
    pub fn engine_for(&self, uri: &Uri) -> RefMut<'_, Engine> {
        RefMut::map(self.engines.borrow_mut(), |engines| {
            &mut engines
                .entry(uri.clone())
                .or_insert_with(|| self.new_engine(uri))
                .0
        })
    }

    fn new_engine(&self, uri: &Uri) -> (Engine, Deps) {
        let mut engine = Engine::new();
        engine.set_default_type_mode(TypeMode::NonStrict);
        for lint in &self.nolint {
            engine.set_lint(*lint, false);
        }
        // a broken one gets reported when it's open, the rest still count
        for path in self.definition_files() {
            if let Some(text) = self.text_at(&path) {
                let _ = engine.load_definitions(&path.to_string_lossy(), &text);
            }
        }
        let snapshot: HashMap<PathBuf, String> = self
            .open
            .iter()
            .filter_map(|(u, t)| Some((u.to_file_path().ok()?, t.clone())))
            .collect();
        let dir = uri
            .to_file_path()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf));
        let stats = self.stats.clone();
        let deps: Deps = Rc::default();
        let seen = deps.clone();
        engine.set_module_loader(move |name| {
            let dir = dir.as_ref()?;
            if !rhue::is_module_name(name) {
                return None;
            }
            stats.module_loads.set(stats.module_loads.get() + 1);
            let candidates = rhue::module_paths(dir, name);
            // both candidates count, creating the missing one changes things
            seen.borrow_mut().extend(candidates.iter().cloned());
            candidates.iter().find_map(|p| {
                snapshot
                    .get(p)
                    .cloned()
                    .or_else(|| std::fs::read_to_string(p).ok())
            })
        });
        (engine, deps)
    }
}

pub fn diagnostics(docs: &Docs, uri: &Uri, text: &str) -> Vec<Diagnostic> {
    let idx = LineIndex::new(text);
    if uri.to_file_path().is_ok_and(|p| is_definitions(&p)) {
        return match Engine::new().load_definitions("definitions", text) {
            Ok(()) => Vec::new(),
            Err(e) => e.diagnostics.iter().map(|d| to_lsp(&idx, d)).collect(),
        };
    }
    let analysis = docs.analyze(uri, text);
    analysis
        .diagnostics
        .iter()
        .map(|d| to_lsp(&idx, d))
        .collect()
}

/// Whether `path` is a definitions file, `*.d.rhue`.
pub fn is_definitions(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|n| n.to_string_lossy().ends_with(".d.rhue"))
}

/// The definitions files a client's settings name, from initialization
/// options or a configuration change: `{ "rhue": { "definitions": ... } }`
/// or just `{ "definitions": ... }`, a path or a list of them. Relative
/// paths are from the first workspace folder. `None` if the settings don't
/// say.
pub fn definitions_setting(
    settings: &serde_json::Value,
    roots: &[PathBuf],
) -> Option<Vec<PathBuf>> {
    let v = settings
        .get("rhue")
        .and_then(|r| r.get("definitions"))
        .or_else(|| settings.get("definitions"))?;
    let paths: Vec<&str> = match v {
        serde_json::Value::String(s) => vec![s.as_str()],
        serde_json::Value::Array(a) => a.iter().filter_map(|p| p.as_str()).collect(),
        _ => return None,
    };
    Some(
        paths
            .into_iter()
            .map(|p| match roots.first() {
                Some(root) if Path::new(p).is_relative() => root.join(p),
                _ => PathBuf::from(p),
            })
            .collect(),
    )
}

/// The lints a client's settings turn off for the whole project, `{ "rhue":
/// { "nolint": ["unused", ...] } }` (or just `{ "nolint": ... }`), by code.
/// `None` if the settings don't say.
pub fn nolint_setting(settings: &serde_json::Value) -> Option<Vec<rhue::Lint>> {
    let v = settings
        .get("rhue")
        .and_then(|r| r.get("nolint"))
        .or_else(|| settings.get("nolint"))?;
    let codes: Vec<&str> = match v {
        serde_json::Value::String(s) => vec![s.as_str()],
        serde_json::Value::Array(a) => a.iter().filter_map(|c| c.as_str()).collect(),
        _ => return None,
    };
    Some(
        codes
            .into_iter()
            .filter_map(rhue::Lint::from_code)
            .collect(),
    )
}

fn to_lsp(idx: &LineIndex<'_>, d: &rhue::Diagnostic) -> Diagnostic {
    let mut message = d.message.clone();
    for note in d.notes.iter().chain(&d.help) {
        message.push('\n');
        message.push_str(note);
    }
    Diagnostic {
        range: idx.range(d.primary.span),
        severity: Some(match d.severity {
            rhue::Severity::Error => DiagnosticSeverity::ERROR,
            rhue::Severity::Warning => DiagnosticSeverity::WARNING,
            _ => DiagnosticSeverity::INFORMATION,
        }),
        code: d.code.map(|c| NumberOrString::String(c.to_string())),
        source: Some("rhue".into()),
        message,
        // editors fade unused code and strike through deprecated names
        tags: match d.code {
            Some("unused" | "unused-parameter" | "unreachable") => {
                Some(vec![DiagnosticTag::UNNECESSARY])
            }
            Some("deprecated") => Some(vec![DiagnosticTag::DEPRECATED]),
            _ => None,
        },
        ..Diagnostic::default()
    }
}

/// Drops repeated locations, keeping the first of each.
fn dedup(locations: &mut Vec<Location>) {
    let mut seen = Vec::new();
    locations.retain(|l| {
        let key = (l.uri.clone(), l.range);
        let new = !seen.contains(&key);
        if new {
            seen.push(key);
        }
        new
    });
}

fn contains(span: Span, offset: usize) -> bool {
    (span.start as usize) <= offset && offset <= span.end as usize
}

/// The type of what's under the cursor, a name or the smallest expression.
pub fn hover(docs: &Docs, uri: &Uri, text: &str, pos: Position) -> Option<Hover> {
    let idx = LineIndex::new(text);
    let analysis = docs.analyze(uri, text);
    let (span, ty) = analysis.type_at(idx.offset(pos))?;
    let snippet = &text[span.start as usize..span.end as usize];
    let is_name = !snippet.is_empty()
        && snippet
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !snippet.starts_with(|c: char| c.is_ascii_digit());
    let shown = if is_name {
        format!("{snippet}: {ty}")
    } else {
        ty.to_string()
    };
    Some(Hover {
        contents: HoverContents::Markup(MarkupContent {
            kind: MarkupKind::Markdown,
            value: format!("```luau\n{shown}\n```"),
        }),
        range: Some(idx.range(span)),
    })
}

/// The string literal of a `require("...")` call under the cursor.
fn require_at(text: &str, offset: usize) -> Option<String> {
    let start = text[..offset].rfind(['"', '\''])?;
    let quote = text.as_bytes()[start] as char;
    let end = offset + text[offset..].find(quote)?;
    let before = text[..start].trim_end();
    let before = before.strip_suffix('(').unwrap_or(before).trim_end();
    if !before.ends_with("require") {
        return None;
    }
    let name = &text[start + 1..end];
    (!name.contains(['\n', ' '])).then(|| name.to_string())
}

/// Where the local under the cursor is declared, or the file a `require("...")`
/// under the cursor loads.
pub fn definition(docs: &Docs, uri: &Uri, text: &str, pos: Position) -> Option<Location> {
    let idx = LineIndex::new(text);
    let offset = idx.offset(pos);
    if let Some(name) = require_at(text, offset) {
        let path = docs.module_path(uri, &name)?;
        return Some(Location::new(
            crate::uri::from_file_path(path).ok()?,
            Range::default(),
        ));
    }
    if let Some(l) = crossfile::definition(docs, uri, text, offset) {
        return Some(l);
    }
    let decl = docs.analyze(uri, text).declaration_at(offset)?;
    Some(Location::new(uri.clone(), idx.range(decl)))
}

/// Every use of the local under the cursor (and its declaration), or of the
/// module field under it, across the workspace.
pub fn references(docs: &Docs, uri: &Uri, text: &str, pos: Position) -> Vec<Location> {
    let idx = LineIndex::new(text);
    let offset = idx.offset(pos);
    let across = crossfile::references(docs, uri, text, offset);
    let local: Vec<Location> = docs
        .analyze(uri, text)
        .references(offset)
        .into_iter()
        .map(|s| Location::new(uri.clone(), idx.range(s)))
        .collect();
    match across {
        // a local a module returns as a field (`return { f = f }`), so both
        Some(mut across) => {
            across.extend(local);
            dedup(&mut across);
            across
        }
        None => local,
    }
}

/// What can go at the cursor: members after `expr.` / `expr:`, otherwise locals
/// declared above, globals and keywords.
pub fn completion(docs: &Docs, uri: &Uri, text: &str, pos: Position) -> Vec<CompletionItem> {
    let offset = LineIndex::new(text).offset(pos);
    docs.engine_for(uri)
        .completions("", text, offset)
        .into_iter()
        .map(|c| CompletionItem {
            kind: Some(match c.kind {
                rhue::CompletionKind::Function => CompletionItemKind::FUNCTION,
                rhue::CompletionKind::Method => CompletionItemKind::METHOD,
                rhue::CompletionKind::Field => CompletionItemKind::FIELD,
                rhue::CompletionKind::Module => CompletionItemKind::MODULE,
                rhue::CompletionKind::Keyword => CompletionItemKind::KEYWORD,
                _ => CompletionItemKind::VARIABLE,
            }),
            label: c.name,
            detail: c.ty,
            ..CompletionItem::default()
        })
        .collect()
}

/// The whole document formatted (`None` if it doesn't parse or is already
/// formatted).
pub fn formatting(text: &str, insert_spaces: bool, tab_size: u32) -> Option<Vec<TextEdit>> {
    let options = rhue_fmt::FormatOptions {
        indent: if insert_spaces {
            " ".repeat(tab_size as usize)
        } else {
            "\t".into()
        },
    };
    let out = rhue_fmt::format(text, &options).ok()?;
    if out == text {
        return Some(Vec::new());
    }
    let idx = LineIndex::new(text);
    Some(vec![TextEdit::new(
        Range::new(Position::new(0, 0), idx.position(text.len())),
        out,
    )])
}

/// The name a rename at the cursor would change, a local or nothing.
pub fn prepare_rename(docs: &Docs, uri: &Uri, text: &str, pos: Position) -> Option<Range> {
    let idx = LineIndex::new(text);
    let span = docs.analyze(uri, text).local_name_at(idx.offset(pos))?;
    Some(idx.range(span))
}

/// Renames the local under the cursor everywhere it's used. Refused for globals
/// and fields (other files might use them), for names that aren't identifiers,
/// and when the new name would change what some name points at (shadowing, or
/// getting shadowed by, another variable).
pub fn rename(
    docs: &Docs,
    uri: &Uri,
    text: &str,
    pos: Position,
    new_name: &str,
) -> Result<WorkspaceEdit, String> {
    let idx = LineIndex::new(text);
    let edits = docs
        .engine_for(uri)
        .rename("", text, idx.offset(pos), new_name)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|(s, name)| TextEdit::new(idx.range(s), name))
        .collect();
    Ok(WorkspaceEdit {
        changes: Some(HashMap::from([(uri.clone(), edits)])),
        ..WorkspaceEdit::default()
    })
}

/// The signatures of the call the cursor's in, with the argument it's at.
#[expect(
    clippy::cast_possible_truncation,
    reason = "positions in a short label or a source capped at 4 GiB"
)]
pub fn signature_help(docs: &Docs, uri: &Uri, text: &str, pos: Position) -> Option<SignatureHelp> {
    let offset = LineIndex::new(text).offset(pos);
    let help = docs.engine_for(uri).signature_help("", text, offset)?;
    let utf16 = |s: &str| s.encode_utf16().count() as u32;
    let active = help.active_parameter as u32;
    let signatures = help
        .signatures
        .into_iter()
        .map(|sig| {
            let parameters = sig
                .parameters
                .iter()
                .map(|r| ParameterInformation {
                    label: ParameterLabel::LabelOffsets([
                        utf16(&sig.label[..r.start]),
                        utf16(&sig.label[..r.end]),
                    ]),
                    documentation: None,
                })
                .collect();
            SignatureInformation {
                label: sig.label,
                documentation: None,
                parameters: Some(parameters),
                active_parameter: Some(active),
            }
        })
        .collect();
    Some(SignatureHelp {
        signatures,
        active_signature: Some(help.active_signature as u32),
        active_parameter: Some(active),
    })
}
