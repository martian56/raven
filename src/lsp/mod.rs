//! A language server for Raven, spoken over stdio by `raven lsp`.
//!
//! Every analysis runs the real front end (parse, resolve, type check) on the
//! editor's buffer. The parser recovers at item boundaries, so the items that
//! parse still resolve and type check while another one is broken.

pub mod analysis;
mod symbols;
pub mod text;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use serde_json::{json, Value};

use crate::ast::{Decl, DeclKind};
use crate::resolve::Binding;
use analysis::{Analysis, Member, Target};
use text::{range_json, LineIndex};

/// How long the buffer must stay unchanged before it is checked again.
const DEBOUNCE: Duration = Duration::from_millis(200);

/// Serve LSP on stdin and stdout until the client sends `exit`. Returns the
/// process exit code.
pub fn run_stdio() -> std::io::Result<u8> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut input = stdin.lock();
        while let Ok(Some(msg)) = text::read_message(&mut input) {
            if tx.send(msg).is_err() {
                break;
            }
        }
    });
    let mut server = Server::new();
    let stdout = std::io::stdout();
    loop {
        let next = if server.pending() {
            match rx.recv_timeout(DEBOUNCE) {
                Ok(m) => Some(m),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(m) => Some(m),
                Err(_) => break,
            }
        };
        let out = match next {
            Some(msg) => server.handle(msg),
            None => server.flush(),
        };
        let mut w = stdout.lock();
        for msg in &out {
            text::write_message(&mut w, msg)?;
        }
        if let Some(code) = server.exit_code() {
            return Ok(code);
        }
    }
    Ok(1)
}

struct Doc {
    path: PathBuf,
    text: String,
    version: Value,
    dirty: bool,
    analysis: Option<Analysis>,
}

/// The server state. [`Server::handle`] takes one incoming message and
/// returns the messages to send back, so tests can drive it directly.
#[derive(Default)]
pub struct Server {
    docs: HashMap<String, Doc>,
    shutdown: bool,
    exit: Option<u8>,
}

impl Server {
    pub fn new() -> Server {
        Server::default()
    }

    /// Whether a changed document is waiting to be checked.
    pub fn pending(&self) -> bool {
        self.docs.values().any(|d| d.dirty)
    }

    pub fn exit_code(&self) -> Option<u8> {
        self.exit
    }

    /// Check every changed document and publish its diagnostics.
    pub fn flush(&mut self) -> Vec<Value> {
        let uris: Vec<String> = self
            .docs
            .iter()
            .filter(|(_, d)| d.dirty)
            .map(|(u, _)| u.clone())
            .collect();
        uris.iter().filter_map(|u| self.refresh(u)).collect()
    }

    pub fn handle(&mut self, msg: Value) -> Vec<Value> {
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let id = msg.get("id").cloned();
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let mut out = Vec::new();
        let Some(id) = id else {
            self.notification(method, &params, &mut out);
            return out;
        };
        if method.is_empty() {
            // A response to a request we never send.
            return out;
        }
        if self.shutdown {
            out.push(error(id, -32600, "the server is shutting down"));
            return out;
        }
        let result = match method {
            "initialize" => Ok(initialize_result()),
            "shutdown" => {
                self.shutdown = true;
                Ok(Value::Null)
            }
            "textDocument/hover" => Ok(self.at(&params, &mut out, hover)),
            "textDocument/definition" => Ok(self.at(&params, &mut out, definition)),
            "textDocument/references" => {
                let include = params
                    .pointer("/context/includeDeclaration")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                Ok(self.at(&params, &mut out, |a, off| {
                    symbols::references(a, off, include)
                }))
            }
            "textDocument/signatureHelp" => Ok(self.at(&params, &mut out, symbols::signature_help)),
            "textDocument/rename" => {
                let name = params.get("newName").and_then(Value::as_str).unwrap_or("");
                let edits = match self.analysis_at(&params, &mut out) {
                    Some((a, off)) => symbols::rename(a, off, name),
                    None => Err("the document is not open".into()),
                };
                match edits {
                    Ok(v) => Ok(v),
                    Err(why) => {
                        out.push(error(id, -32803, &why));
                        return out;
                    }
                }
            }
            "textDocument/completion" => Ok(self.completion(&params, &mut out)),
            "textDocument/documentSymbol" => Ok(self.symbols(&params, &mut out)),
            "textDocument/formatting" => Ok(self.formatting(&params)),
            _ => Err(()),
        };
        out.push(match result {
            Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
            Err(()) => error(id, -32601, &format!("unhandled method {method}")),
        });
        out
    }

    fn notification(&mut self, method: &str, params: &Value, out: &mut Vec<Value>) {
        let uri = params
            .pointer("/textDocument/uri")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let version = params
            .pointer("/textDocument/version")
            .cloned()
            .unwrap_or(Value::Null);
        match method {
            "exit" => self.exit = Some(if self.shutdown { 0 } else { 1 }),
            "textDocument/didOpen" => {
                let text = params
                    .pointer("/textDocument/text")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let path = text::uri_to_path(&uri)
                    .unwrap_or_else(|| std::env::temp_dir().join("untitled.rv"));
                self.docs.insert(
                    uri,
                    Doc {
                        path,
                        text: strip_bom(text),
                        version,
                        dirty: true,
                        analysis: None,
                    },
                );
            }
            "textDocument/didChange" => {
                let Some(doc) = self.docs.get_mut(&uri) else {
                    return;
                };
                if let Some(changes) = params.get("contentChanges").and_then(Value::as_array) {
                    for c in changes {
                        apply_change(&mut doc.text, c);
                    }
                }
                doc.version = version;
                doc.dirty = true;
            }
            "textDocument/didSave" => {
                if let Some(doc) = self.docs.get_mut(&uri) {
                    if let Some(t) = params.get("text").and_then(Value::as_str) {
                        doc.text = strip_bom(t);
                    }
                    doc.dirty = true;
                }
            }
            "textDocument/didClose" if self.docs.remove(&uri).is_some() => {
                out.push(publish(&uri, &Value::Null, Vec::new()));
            }
            _ => {}
        }
    }

    /// Check `uri` again if it changed, returning its diagnostics.
    fn refresh(&mut self, uri: &str) -> Option<Value> {
        let doc = self.docs.get_mut(uri)?;
        if !doc.dirty && doc.analysis.is_some() {
            return None;
        }
        let ctx = package_context(&doc.path);
        let mut a = analysis::analyze(&doc.text, &doc.path, ctx.as_ref());
        a.uri = uri.to_string();
        let index = LineIndex::new(&a.text);
        let diags = a
            .diagnostics
            .iter()
            .map(|d| {
                json!({
                    "range": range_json(&index, &a.text, d.start, d.end),
                    "severity": if d.warning { 2 } else { 1 },
                    "source": "raven",
                    "message": d.message,
                })
            })
            .collect();
        doc.analysis = Some(a);
        doc.dirty = false;
        Some(publish(uri, &doc.version, diags))
    }

    /// The analysis of the document a request names, checked first when it
    /// changed, and the byte offset of the request's position.
    fn analysis_at(&mut self, params: &Value, out: &mut Vec<Value>) -> Option<(&Analysis, usize)> {
        let uri = params.pointer("/textDocument/uri")?.as_str()?.to_string();
        if let Some(p) = self.refresh(&uri) {
            out.push(p);
        }
        let a = self.docs.get(&uri)?.analysis.as_ref()?;
        let line = params
            .pointer("/position/line")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let ch = params
            .pointer("/position/character")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let off = LineIndex::new(&a.text).offset(&a.text, line as u32, ch as u32);
        Some((a, off))
    }

    fn at(
        &mut self,
        params: &Value,
        out: &mut Vec<Value>,
        f: impl FnOnce(&Analysis, usize) -> Option<Value>,
    ) -> Value {
        self.analysis_at(params, out)
            .and_then(|(a, off)| f(a, off))
            .unwrap_or(Value::Null)
    }

    fn symbols(&mut self, params: &Value, out: &mut Vec<Value>) -> Value {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return Value::Null;
        };
        let uri = uri.to_string();
        if let Some(p) = self.refresh(&uri) {
            out.push(p);
        }
        let Some(a) = self.docs.get(&uri).and_then(|d| d.analysis.as_ref()) else {
            return Value::Null;
        };
        let Some(outline) = &a.outline else {
            return json!([]);
        };
        let index = LineIndex::new(&a.text);
        Value::Array(decl_symbols(a, &index, &outline.items))
    }

    fn formatting(&mut self, params: &Value) -> Value {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return Value::Null;
        };
        let Some(doc) = self.docs.get(uri) else {
            return Value::Null;
        };
        let (indent, wrap) = fmt_widths_for(&doc.path);
        let Ok(formatted) = crate::format::format_source_with_opts(&doc.text, indent, wrap) else {
            return Value::Null;
        };
        if formatted == doc.text {
            return json!([]);
        }
        let index = LineIndex::new(&doc.text);
        json!([{
            "range": range_json(&index, &doc.text, 0, doc.text.len()),
            "newText": formatted,
        }])
    }

    fn completion(&mut self, params: &Value, out: &mut Vec<Value>) -> Value {
        let Some((a, off)) = self.analysis_at(params, out) else {
            return Value::Null;
        };
        let text = &a.text;
        let line_start = text[..off].rfind('\n').map_or(0, |i| i + 1);
        let line = &text[line_start..off];
        if in_comment_or_string(line) {
            return json!([]);
        }
        if let Some(items) = import_completion(line) {
            return Value::Array(items);
        }
        let word_start = word_start(text, off);
        let before = text[..word_start].trim_end();
        if let Some(recv) = before.strip_suffix('.') {
            let recv_end = recv.trim_end().len();
            if recv_end == 0
                || recv.ends_with(|c: char| c.is_ascii_digit()) && !ends_with_name(recv)
            {
                return json!([]);
            }
            if let Some(items) = member_completion(a, recv_end) {
                return Value::Array(items);
            }
            // `x.` alone does not parse; check a copy with a name after the dot.
            let mut patched = String::with_capacity(text.len() + 8);
            patched.push_str(&text[..word_start]);
            patched.push_str("__rvc");
            patched.push_str(&text[off..]);
            let path = (*a.path).clone();
            let ctx = package_context(&path);
            let b = analysis::analyze(&patched, &path, ctx.as_ref());
            return Value::Array(member_completion(&b, recv_end).unwrap_or_default());
        }
        let mut items = Vec::new();
        for (name, kind) in a.names_in_scope(off) {
            items.push(json!({ "label": name, "kind": kind }));
        }
        for k in KEYWORDS {
            items.push(json!({ "label": k, "kind": 14 }));
        }
        for t in TYPES {
            items.push(json!({ "label": t, "kind": 25 }));
        }
        Value::Array(items)
    }
}

const KEYWORDS: &[&str] = &[
    "let", "var", "fun", "return", "if", "elif", "else", "while", "for", "loop", "in", "break",
    "continue", "match", "case", "class", "enum", "trait", "impl", "import", "from", "as", "pub",
    "extern", "defer", "dyn", "spawn", "macro", "assert", "and", "or", "not", "true", "false",
    "self", "Self", "try", "except", "finally", "raise", "with", "yield", "pass", "None", "div",
];

const TYPES: &[&str] = &[
    "int", "float", "bool", "str", "char", "list", "dict", "set", "Any", "Option", "Result",
];

fn initialize_result() -> Value {
    json!({
        "capabilities": {
            "textDocumentSync": {
                "openClose": true,
                "change": 1,
                "save": { "includeText": false },
            },
            "hoverProvider": true,
            "definitionProvider": true,
            "referencesProvider": true,
            "renameProvider": true,
            "signatureHelpProvider": { "triggerCharacters": ["(", ","] },
            "documentSymbolProvider": true,
            "documentFormattingProvider": true,
            "completionProvider": { "triggerCharacters": ["."] },
        },
        "serverInfo": { "name": "raven", "version": env!("CARGO_PKG_VERSION") },
    })
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn publish(uri: &str, version: &Value, diagnostics: Vec<Value>) -> Value {
    let mut params = json!({ "uri": uri, "diagnostics": diagnostics });
    if version.is_i64() {
        params["version"] = version.clone();
    }
    json!({ "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": params })
}

fn strip_bom(text: &str) -> String {
    text.strip_prefix('\u{feff}').unwrap_or(text).to_string()
}

/// Apply one `contentChanges` entry: a whole new text, or a ranged edit.
fn apply_change(text: &mut String, change: &Value) {
    let Some(new) = change.get("text").and_then(Value::as_str) else {
        return;
    };
    let Some(range) = change.get("range") else {
        *text = strip_bom(new);
        return;
    };
    let index = LineIndex::new(text);
    let pos = |p: &str| -> usize {
        let line = range.pointer(&format!("/{p}/line")).and_then(Value::as_u64);
        let ch = range
            .pointer(&format!("/{p}/character"))
            .and_then(Value::as_u64);
        index.offset(text, line.unwrap_or(0) as u32, ch.unwrap_or(0) as u32)
    };
    let (s, e) = (pos("start"), pos("end"));
    let (s, e) = (s.min(e), s.max(e));
    text.replace_range(s..e, new);
}

/// The package context of the package `path` belongs to, when it has a lock
/// file, so `github.com/...` imports resolve from the rvpm cache.
fn package_context(path: &Path) -> Option<crate::resolve::PackageContext> {
    let dir = package_dir(path)?;
    let lock = crate::lock::LockFile::load(dir.join(crate::lock::LOCK_FILE_NAME)).ok()?;
    Some(crate::resolve::PackageContext::new(
        crate::pkg::cache_root(),
        &lock,
    ))
}

fn package_dir(path: &Path) -> Option<PathBuf> {
    let abs = std::path::absolute(path).ok()?;
    abs.ancestors()
        .skip(1)
        .find(|d| d.join("rv.toml").is_file())
        .map(Path::to_path_buf)
}

fn fmt_widths_for(path: &Path) -> (u32, u32) {
    let defaults = (
        crate::manifest::DEFAULT_INDENT_WIDTH,
        crate::format::DEFAULT_WRAP_WIDTH,
    );
    package_dir(path)
        .and_then(|d| crate::manifest::Manifest::load(d.join("rv.toml")).ok())
        .map(|m| (m.fmt.indent_width, m.fmt.wrap_width))
        .unwrap_or(defaults)
}

fn is_name_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn ends_with_name(s: &str) -> bool {
    let start = s.trim_end_matches(is_name_char).len();
    s[start..].starts_with(|c: char| c.is_alphabetic() || c == '_')
}

fn word_start(text: &str, off: usize) -> usize {
    text[..off].trim_end_matches(is_name_char).len()
}

/// The identifier around `off`, as a byte range.
fn word_at(text: &str, off: usize) -> Option<(usize, usize)> {
    let off = off.min(text.len());
    if !text.is_char_boundary(off) {
        return None;
    }
    let s = word_start(text, off);
    let e = off + text[off..].len() - text[off..].trim_start_matches(is_name_char).len();
    (e > s).then_some((s, e))
}

/// A whole-word occurrence of `name` in `text`.
fn find_word(text: &str, name: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(i) = text[from..].find(name) {
        let at = from + i;
        let end = at + name.len();
        let before = text[..at].chars().next_back().is_some_and(is_name_char);
        let after = text[end..].chars().next().is_some_and(is_name_char);
        if !before && !after {
            return Some(at);
        }
        from = end;
    }
    None
}

fn in_comment_or_string(line: &str) -> bool {
    let mut quote: Option<char> = None;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                if c == '\\' {
                    chars.next();
                } else if c == q {
                    quote = None;
                }
            }
            None => {
                if c == '"' || c == '\'' {
                    quote = Some(c);
                } else if c == '/' && chars.peek() == Some(&'/') {
                    return true;
                }
            }
        }
    }
    quote.is_some()
}

/// Completions on an `import std.` or `from std.x import` line.
fn import_completion(line: &str) -> Option<Vec<Value>> {
    let t = line.trim_start();
    let module_item = |m: &str| json!({ "label": m, "kind": 9, "detail": format!("std.{m}") });
    if let Some(rest) = t
        .strip_prefix("import ")
        .or_else(|| t.strip_prefix("from "))
    {
        let rest = rest.trim_start();
        if let Some((module, tail)) = rest.split_once(" import ") {
            let module = module.trim().strip_prefix("std.")?;
            if t.starts_with("from ") && !tail.contains(')') {
                let names = bundled_exports(module)?;
                return Some(
                    names
                        .into_iter()
                        .map(|(n, kind)| json!({ "label": n, "kind": kind }))
                        .collect(),
                );
            }
            return None;
        }
        if let Some(partial) = rest.strip_prefix("std.") {
            if partial.chars().all(is_name_char) {
                return Some(
                    crate::resolve::STDLIB_MODULES
                        .iter()
                        .map(|m| module_item(m))
                        .collect(),
                );
            }
        }
        if !rest.contains(' ') && "std".starts_with(rest) {
            return Some(vec![json!({ "label": "std", "kind": 9 })]);
        }
    }
    None
}

/// The public top-level names of a bundled stdlib module, with their
/// completion kinds.
fn bundled_exports(module: &str) -> Option<Vec<(String, u32)>> {
    let src = crate::resolve::stdlib::bundled_source(module)?;
    let path = PathBuf::from(format!("<bundled>/std/{module}.rv"));
    let tokens = crate::lexer::Lexer::new(src.to_string(), path)
        .tokenize()
        .ok()?;
    let (file, _) = crate::parser::parse_syntax_partial(&tokens);
    let externs = file.items.iter().flat_map(|d| match &d.kind {
        DeclKind::Extern(x) => x.items.iter().map(|f| (f.name.clone(), 3)).collect(),
        _ => Vec::new(),
    });
    let mut names: Vec<(String, u32)> = file
        .items
        .iter()
        .filter_map(|d| {
            let kind = match &d.kind {
                DeclKind::Function(_) => 3,
                DeclKind::Struct(_) => 7,
                DeclKind::Enum(_) => 13,
                DeclKind::Trait(_) => 8,
                DeclKind::Const(_) | DeclKind::Let(_) => 21,
                _ => return None,
            };
            let n = analysis::decl_name(d)?;
            Some((n.to_string(), kind))
        })
        .collect();
    names.extend(externs);
    names.retain(|(n, _)| !n.starts_with('_'));
    Some(names)
}

/// The members of the value or module that ends at `recv_end`.
fn member_completion(a: &Analysis, recv_end: usize) -> Option<Vec<Value>> {
    if let Some(imp) = a.module_ending_at(recv_end) {
        if let crate::resolve::ImportTarget::StdlibModule { segments } = &imp.target {
            let names = bundled_exports(&segments.join("/"))?;
            return Some(
                names
                    .into_iter()
                    .map(|(n, kind)| json!({ "label": n, "kind": kind }))
                    .collect(),
            );
        }
        if let crate::resolve::ImportTarget::LocalModule { module_names, .. } = &imp.target {
            return Some(
                module_names
                    .iter()
                    .filter(|n| !n.starts_with('_'))
                    .map(|n| json!({ "label": n, "kind": 3 }))
                    .collect(),
            );
        }
        return None;
    }
    let ty = a.type_ending_at(recv_end)?;
    let on_type = a.binding_at(recv_end).is_some_and(|((_, e), b)| {
        e == recv_end
            && matches!(
                b,
                Binding::Struct(_) | Binding::Enum(_) | Binding::ImportedItem { .. }
            )
    });
    Some(
        a.members(ty, on_type)
            .into_iter()
            .map(|(name, method, detail)| {
                json!({ "label": name, "kind": if method { 2 } else { 5 }, "detail": detail })
            })
            .collect(),
    )
}

/// The source text of the file `span` points into.
fn source_of(a: &Analysis, file: &Path) -> Option<String> {
    if *file == *a.path {
        return Some(a.text.clone());
    }
    let name = file.to_str()?;
    if let Some(m) = name
        .strip_prefix("<bundled>/std/")
        .and_then(|m| m.strip_suffix(".rv"))
    {
        return crate::resolve::stdlib::bundled_source(m).map(str::to_string);
    }
    if name.starts_with('<') {
        return None;
    }
    std::fs::read_to_string(file).ok()
}

/// A bundled module written to disk so the editor can open it.
fn bundled_on_disk(module: &str) -> Option<PathBuf> {
    let src = crate::resolve::stdlib::bundled_source(module)?;
    let path = std::env::temp_dir()
        .join(format!("raven-lsp-{}", env!("CARGO_PKG_VERSION")))
        .join("std")
        .join(format!("{module}.rv"));
    if std::fs::read_to_string(&path).ok().as_deref() != Some(src) {
        std::fs::create_dir_all(path.parent()?).ok()?;
        std::fs::write(&path, src).ok()?;
    }
    Some(path)
}

/// The file of `t` with its source, and the byte range of its name there.
fn resolve_location(
    a: &Analysis,
    t: &Target,
    fallback_name: &str,
) -> Option<(PathBuf, String, usize, usize)> {
    let (file, start, end) = match t.span.interpolation_origin() {
        Some((f, off)) => (f, off, off + t.span.len()),
        None => (
            (*t.span.file).clone(),
            t.span.source_start(),
            t.span.source_start() + t.span.len(),
        ),
    };
    let src = source_of(a, &file)?;
    let start = start.min(src.len());
    let end = end.clamp(start, src.len());
    let name = t.name.as_deref().unwrap_or(fallback_name);
    let (s, e) = match src
        .get(start..end.max(start))
        .and_then(|body| find_word(body, name))
    {
        Some(i) => (start + i, start + i + name.len()),
        None => (start, start),
    };
    Some((file, src, s, e))
}

/// The location of `t`, narrowed to its name when it has one.
fn location(a: &Analysis, t: &Target, fallback_name: &str) -> Option<Value> {
    let (file, src, s, e) = resolve_location(a, t, fallback_name)?;
    let index = LineIndex::new(&src);
    let range = range_json(&index, &src, s, e);
    if file == *a.path {
        return Some(json!({ "uri": a.uri, "range": range }));
    }
    let disk = match file
        .to_str()
        .and_then(|f| f.strip_prefix("<bundled>/std/"))
        .and_then(|f| f.strip_suffix(".rv"))
    {
        Some(m) => bundled_on_disk(m)?,
        None => std::path::absolute(&file).ok()?,
    };
    Some(json!({ "uri": text::path_to_uri(&disk), "range": range }))
}

/// The receiver end of a `.name` access whose name starts at `word_start`.
fn receiver_end(text: &str, word_start: usize) -> Option<usize> {
    let before = text[..word_start].trim_end();
    let recv = before.strip_suffix('.')?;
    let end = recv.trim_end().len();
    (end > 0).then_some(end)
}

fn member_at(a: &Analysis, word: (usize, usize)) -> Option<Member> {
    let name = &a.text[word.0..word.1];
    let recv_end = receiver_end(&a.text, word.0)?;
    if let Some(imp) = a.module_ending_at(recv_end) {
        return a.module_member(imp, name).map(Member::Item);
    }
    let ty = a.type_ending_at(recv_end)?;
    a.member(ty, name)
}

fn hover(a: &Analysis, off: usize) -> Option<Value> {
    let word = word_at(&a.text, off)?;
    let name = &a.text[word.0..word.1];
    let mut range = word;
    let mut md: Option<String> = None;
    if let Some((r, b)) = a.binding_at(off) {
        range = r;
        md = match b {
            Binding::Local(_) | Binding::Param(_) | Binding::PatternBinding(_) => a
                .type_at(r.0)
                .map(|(_, t)| code(&crate::tycheck::tidy(&format!("{name}: {t}")))),
            _ => a.binding_target(b).and_then(|t| describe(a, &t)),
        };
    } else if let Some(m) = member_at(a, word) {
        md = match m {
            Member::Field(n, t, _) => Some(code(&format!("{n}: {t}"))),
            Member::Method(n, sig) => describe(
                a,
                &Target {
                    span: sig.span.clone(),
                    name: Some(n.clone()),
                },
            )
            .or_else(|| Some(code(&format!("{n}: {}", analysis::fn_detail(&sig))))),
            Member::Item(t) => describe(a, &t),
        };
    }
    if md.is_none() {
        if let Some((r, t)) = a.type_at(off) {
            range = r;
            md = Some(code(&t.to_string()));
        }
    }
    let index = LineIndex::new(&a.text);
    Some(json!({
        "contents": { "kind": "markdown", "value": md? },
        "range": range_json(&index, &a.text, range.0, range.1),
    }))
}

fn code(s: &str) -> String {
    format!("```raven\n{s}\n```")
}

/// The declaration's signature and the comment above it, as markdown.
fn describe(a: &Analysis, t: &Target) -> Option<String> {
    if crate::resolve::derive::is_implicit_span(&t.span) {
        return None;
    }
    let src = source_of(a, &t.span.file)?;
    let start = t.span.source_start();
    if start >= src.len() || !src.is_char_boundary(start) {
        return None;
    }
    let sig = signature_at(&src, start);
    if sig.is_empty() {
        return None;
    }
    let line = src[..start].matches('\n').count() as u32 + 1;
    let lines: Vec<&str> = src.lines().collect();
    let doc = crate::doc::doc_comment_above(&lines, line);
    let mut md = code(&sig);
    if !doc.is_empty() {
        md.push_str("\n\n");
        md.push_str(&doc);
    }
    Some(md)
}

/// The declaration header that starts at `start`: up to its body, its
/// initializer, or the end of its line, with whitespace collapsed.
fn signature_at(src: &str, start: usize) -> String {
    let mut rest = &src[start..];
    while rest.starts_with('@') {
        rest = rest.split_once('\n').map_or("", |(_, r)| r).trim_start();
    }
    let b = rest.as_bytes();
    let mut depth = 0i32;
    let mut end = rest.len();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'"' | b'\'' => {
                let q = b[i];
                i += 1;
                while i < b.len() && b[i] != q && b[i] != b'\n' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
            }
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth -= 1,
            b'{' | b'\n' if depth <= 0 => {
                end = i;
                break;
            }
            b'/' if depth <= 0 && b.get(i + 1) == Some(&b'/') => {
                end = i;
                break;
            }
            b'=' if depth <= 0
                && b.get(i + 1) != Some(&b'=')
                && !matches!(b.get(i.wrapping_sub(1)), Some(b'=' | b'!' | b'<' | b'>')) =>
            {
                end = i;
                break;
            }
            _ => {}
        }
        i += 1;
    }
    let sig = rest[..end.min(rest.len())]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let sig = sig.trim_end_matches([',', ':']).trim_end();
    sig.chars().take(400).collect()
}

fn definition(a: &Analysis, off: usize) -> Option<Value> {
    let word = word_at(&a.text, off)?;
    let name = a.text[word.0..word.1].to_string();
    let target = match a.binding_at(off) {
        Some((_, b)) => a.binding_target(b)?,
        None => match member_at(a, word)? {
            Member::Field(n, _, span) => Target {
                span,
                name: Some(n),
            },
            Member::Method(n, sig) => Target {
                span: sig.span,
                name: Some(n),
            },
            Member::Item(t) => t,
        },
    };
    location(a, &target, &name)
}

fn decl_symbols(a: &Analysis, index: &LineIndex, items: &[Decl]) -> Vec<Value> {
    let mut out = Vec::new();
    for d in items {
        if let Some(s) = decl_symbol(a, index, d) {
            out.push(s);
        }
    }
    out
}

fn symbol(
    a: &Analysis,
    index: &LineIndex,
    name: &str,
    kind: u32,
    span: &crate::span::Span,
    children: Vec<Value>,
) -> Option<Value> {
    let (s, e) = a.local_range(span)?;
    let sel = a
        .text
        .get(s..e)
        .and_then(|body| find_word(body, name.rsplit('.').next().unwrap_or(name)))
        .map_or((s, s), |i| {
            (s + i, s + i + name.rsplit('.').next().unwrap_or(name).len())
        });
    let mut v = json!({
        "name": name,
        "kind": kind,
        "range": range_json(index, &a.text, s, e),
        "selectionRange": range_json(index, &a.text, sel.0, sel.1),
    });
    if !children.is_empty() {
        v["children"] = Value::Array(children);
    }
    Some(v)
}

fn fn_symbols(a: &Analysis, index: &LineIndex, fs: &[crate::ast::Function]) -> Vec<Value> {
    fs.iter()
        .filter_map(|f| symbol(a, index, &f.name, 6, &f.span, Vec::new()))
        .collect()
}

fn decl_symbol(a: &Analysis, index: &LineIndex, d: &Decl) -> Option<Value> {
    match &d.kind {
        DeclKind::Function(f) => symbol(a, index, &f.name, 12, &d.span, Vec::new()),
        DeclKind::Struct(s) => {
            let mut children: Vec<Value> = s
                .fields
                .iter()
                .filter_map(|f| symbol(a, index, &f.name, 8, &f.span, Vec::new()))
                .collect();
            children.extend(fn_symbols(a, index, &s.methods));
            children.extend(decl_symbols(a, index, &s.nested));
            symbol(a, index, &s.name, 5, &d.span, children)
        }
        DeclKind::Enum(e) => {
            let mut children: Vec<Value> = e
                .variants
                .iter()
                .filter_map(|v| symbol(a, index, &v.name, 22, &v.span, Vec::new()))
                .collect();
            children.extend(fn_symbols(a, index, &e.methods));
            symbol(a, index, &e.name, 10, &d.span, children)
        }
        DeclKind::Trait(t) => {
            let children = fn_symbols(a, index, &t.members);
            symbol(a, index, &t.name, 11, &d.span, children)
        }
        DeclKind::Impl(i) => {
            let path = |p: &crate::ast::TypePath| {
                p.segments
                    .iter()
                    .map(|s| s.name.as_str())
                    .collect::<Vec<_>>()
                    .join(".")
            };
            let name = match &i.for_type {
                Some(t) => format!("impl {} for {}", path(&i.trait_or_type), path(t)),
                None => format!("impl {}", path(&i.trait_or_type)),
            };
            let children = fn_symbols(a, index, &i.items);
            let (s, e) = a.local_range(&d.span)?;
            let mut v = json!({
                "name": name,
                "kind": 2,
                "range": range_json(index, &a.text, s, e),
                "selectionRange": range_json(index, &a.text, s, s),
            });
            if !children.is_empty() {
                v["children"] = Value::Array(children);
            }
            Some(v)
        }
        DeclKind::Const(c) => symbol(a, index, &c.name, 14, &d.span, Vec::new()),
        DeclKind::Let(l) => symbol(a, index, &l.name, 13, &d.span, Vec::new()),
        DeclKind::Macro(m) => symbol(a, index, &m.name, 12, &d.span, Vec::new()),
        DeclKind::Extern(x) => {
            let children: Vec<Value> = x
                .items
                .iter()
                .filter_map(|f| symbol(a, index, &f.name, 12, &f.span, Vec::new()))
                .collect();
            let (s, e) = a.local_range(&d.span)?;
            Some(json!({
                "name": format!("extern \"{}\"", x.abi),
                "kind": 2,
                "range": range_json(index, &a.text, s, e),
                "selectionRange": range_json(index, &a.text, s, s),
                "children": children,
            }))
        }
        _ => None,
    }
}
