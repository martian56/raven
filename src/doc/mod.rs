//! Generate API documentation from Raven source.
//!
//! `rvpm doc` parses each `.rv` source file in a package, collects its
//! top-level items (`fun`, `class`, `enum`, `trait`, `let` constants) and the
//! methods of its classes, enums and traits, together with the `//` comment
//! block written directly above each, and writes Markdown to
//! `target/doc/<name>.md` or, with `--html`, a browsable site to
//! `target/doc/<name>/`. There is no separate doc-comment syntax in Raven, so
//! any contiguous run of `//` lines immediately above an item is taken as its
//! documentation.

mod html;

use std::fmt;
use std::path::{Path, PathBuf};

use crate::ast::{Decl, DeclKind, Function};
use crate::lexer::Lexer;
use crate::parser::parse_syntax;

/// The result of a `doc` run.
#[derive(Debug, Clone)]
pub struct DocReport {
    pub output: PathBuf,
    pub item_count: usize,
    pub outcome_lines: Vec<String>,
}

/// An error produced while generating documentation.
#[derive(Debug)]
pub enum DocError {
    Io { path: PathBuf, message: String },
    Parse { file: PathBuf, message: String },
}

impl fmt::Display for DocError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DocError::Io { path, message } => {
                write!(f, "{}: {}", path.display(), message)
            }
            DocError::Parse { file, message } => {
                write!(f, "cannot parse '{}': {}", file.display(), message)
            }
        }
    }
}

impl std::error::Error for DocError {}

/// One documented item. The signature already begins with the item keyword
/// (`fun`, `class`, ...).
#[derive(Debug, Clone)]
pub struct DocItem {
    pub name: String,
    pub kind: &'static str,
    pub signature: String,
    pub doc: String,
    /// Methods of a class or enum, members of a trait.
    pub members: Vec<DocItem>,
}

/// The documented items of one source file.
#[derive(Debug, Clone)]
pub struct DocModule {
    /// The file's path relative to the package (`src/main.rv`), or a stdlib
    /// module's name (`std.json`).
    pub title: String,
    /// The comment block at the top of the file.
    pub summary: String,
    pub items: Vec<DocItem>,
}

/// Output format of a `doc` run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DocFormat {
    #[default]
    Markdown,
    Html,
}

fn io_err(path: &Path, e: impl fmt::Display) -> DocError {
    DocError::Io {
        path: path.to_path_buf(),
        message: e.to_string(),
    }
}

/// Generate `target/doc/<package>.md` for the package rooted at `project_dir`.
pub fn generate(project_dir: &Path) -> Result<DocReport, DocError> {
    generate_as(project_dir, DocFormat::Markdown)
}

/// Generate the package's docs in `format`: `target/doc/<package>.md`, or a
/// site whose front page is `target/doc/<package>/index.html`.
pub fn generate_as(project_dir: &Path, format: DocFormat) -> Result<DocReport, DocError> {
    let name = package_name(project_dir);
    let mut modules = Vec::new();
    for file in discover_source_files(project_dir)? {
        let source = std::fs::read_to_string(&file).map_err(|e| io_err(&file, e))?;
        let items = documented_items(&source, &file)?;
        if items.is_empty() {
            continue;
        }
        let rel = file.strip_prefix(project_dir).unwrap_or(&file);
        modules.push(DocModule {
            title: rel_display(rel),
            summary: file_summary(&source),
            items,
        });
    }
    let item_count: usize = modules.iter().map(|m| m.items.len()).sum();
    let out_dir = project_dir.join("target").join("doc");
    let output = match format {
        DocFormat::Markdown => {
            std::fs::create_dir_all(&out_dir).map_err(|e| io_err(&out_dir, e))?;
            let output = out_dir.join(format!("{}.md", name));
            std::fs::write(&output, render_markdown(&name, &modules))
                .map_err(|e| io_err(&output, e))?;
            output
        }
        DocFormat::Html => {
            html::write_site(&out_dir.join(&name), &format!("{name} API"), &modules)?
        }
    };
    Ok(DocReport {
        outcome_lines: vec![format!(
            "Wrote {} ({} item(s) from {} file(s))",
            output.display(),
            item_count,
            modules.len()
        )],
        output,
        item_count,
    })
}

/// Write HTML docs for every bundled stdlib module into `out_dir`.
pub fn generate_std(out_dir: &Path) -> Result<DocReport, DocError> {
    let mut modules = Vec::new();
    for (module, source) in crate::resolve::stdlib::BUNDLED_MODULES {
        if module.starts_with('_') {
            continue;
        }
        let path = PathBuf::from(format!("<bundled>/std/{module}.rv"));
        let items = documented_items(source, &path)?;
        modules.push(DocModule {
            title: format!("std.{}", module.replace('/', ".")),
            summary: file_summary(source),
            items,
        });
    }
    modules.sort_by(|a, b| a.title.cmp(&b.title));
    let item_count = modules.iter().map(|m| m.items.len()).sum();
    let output = html::write_site(
        out_dir,
        &format!("Raven {} standard library", env!("CARGO_PKG_VERSION")),
        &modules,
    )?;
    Ok(DocReport {
        outcome_lines: vec![format!(
            "Wrote {} ({} item(s) from {} module(s))",
            output.display(),
            item_count,
            modules.len()
        )],
        output,
        item_count,
    })
}

fn render_markdown(name: &str, modules: &[DocModule]) -> String {
    let item_count: usize = modules.iter().map(|m| m.items.len()).sum();
    let mut md = format!("# {} API\n\n", name);
    if item_count == 0 {
        md.push_str("No documented top-level items were found.\n");
        return md;
    }
    md.push_str(&format!(
        "{} item(s) across {} file(s).\n\n",
        item_count,
        modules.len()
    ));
    for m in modules {
        md.push_str(&format!("## {}\n\n", m.title));
        for it in &m.items {
            md.push_str(&format!("### {}\n\n", it.name));
            md.push_str(&format!("```rust\n{}\n```\n\n", it.signature));
            if !it.doc.is_empty() {
                md.push_str(&it.doc);
                md.push_str("\n\n");
            }
            for mem in &it.members {
                md.push_str(&format!("#### {}.{}\n\n", it.name, mem.name));
                md.push_str(&format!("```rust\n{}\n```\n\n", mem.signature));
                if !mem.doc.is_empty() {
                    md.push_str(&mem.doc);
                    md.push_str("\n\n");
                }
            }
        }
    }
    md
}

/// The package name from `rv.toml`, falling back to the directory name.
fn package_name(project_dir: &Path) -> String {
    if let Ok(text) = std::fs::read_to_string(project_dir.join("rv.toml")) {
        if let Ok(manifest) = crate::manifest::Manifest::from_toml_str(&text) {
            return manifest.package.name;
        }
    }
    project_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("package")
        .to_string()
}

/// Collect every `.rv` source file under `project_dir`, skipping `*_test.rv`
/// files, the build output, and hidden or VCS directories.
fn discover_source_files(project_dir: &Path) -> Result<Vec<PathBuf>, DocError> {
    let mut out = Vec::new();
    collect_source_files(project_dir, &mut out)?;
    out.sort();
    Ok(out)
}

fn collect_source_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), DocError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return Ok(()),
    };
    for entry in entries {
        let entry = entry.map_err(|e| DocError::Io {
            path: dir.to_path_buf(),
            message: e.to_string(),
        })?;
        // Do not follow a link out of the package (a symlink, or a Windows
        // junction), which would pull in sources from another tree.
        if crate::ops::is_link_entry(&entry) {
            continue;
        }
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if path.is_dir() {
            if name == "target" || name.starts_with('.') {
                continue;
            }
            collect_source_files(&path, out)?;
        } else if name.ends_with(".rv") && !name.ends_with("_test.rv") {
            out.push(path);
        }
    }
    Ok(())
}

/// Parse `source` and collect its documented items in source order. Items
/// whose name begins with `_` are treated as internal and skipped.
fn documented_items(source: &str, file: &Path) -> Result<Vec<DocItem>, DocError> {
    let parse_err = |message: String| DocError::Parse {
        file: file.to_path_buf(),
        message,
    };
    let tokens = Lexer::new(source.to_string(), file.to_path_buf())
        .tokenize()
        .map_err(|e| parse_err(format!("{}", e)))?;
    let parsed = parse_syntax(&tokens).map_err(|e| parse_err(format!("{}", e)))?;
    let lines: Vec<&str> = source.lines().collect();
    Ok(parsed
        .items
        .iter()
        .filter_map(|d| decl_item(source, &lines, d))
        .collect())
}

fn decl_item(source: &str, lines: &[&str], d: &Decl) -> Option<DocItem> {
    let start = d.span.start;
    let (name, kind, signature, members) = match &d.kind {
        DeclKind::Function(f) => (&f.name, "fun", header_text(source, start), Vec::new()),
        DeclKind::Struct(s) => {
            let rows: Vec<String> = s
                .fields
                .iter()
                .map(|f| {
                    let end = f.default.as_ref().map_or(f.span.end, |d| d.span.end);
                    span_line(source, f.span.start, end.max(f.span.end))
                })
                .collect();
            let kind = if s.is_class { "class" } else { "struct" };
            (
                &s.name,
                kind,
                block_signature(source, start, &rows),
                method_items(source, lines, &s.methods),
            )
        }
        DeclKind::Enum(e) => {
            let rows: Vec<String> = e
                .variants
                .iter()
                .map(|v| span_line(source, v.span.start, v.span.end))
                .collect();
            (
                &e.name,
                "enum",
                block_signature(source, start, &rows),
                method_items(source, lines, &e.methods),
            )
        }
        DeclKind::Trait(t) => (
            &t.name,
            "trait",
            header_text(source, start),
            method_items(source, lines, &t.members),
        ),
        DeclKind::Const(c) => (&c.name, "const", first_line(source, start), Vec::new()),
        DeclKind::Let(l) if !l.mutable => (&l.name, "let", first_line(source, start), Vec::new()),
        _ => return None,
    };
    if name.starts_with('_') {
        return None;
    }
    Some(DocItem {
        name: name.clone(),
        kind,
        signature,
        doc: doc_comment_above(lines, d.span.line),
        members,
    })
}

fn method_items(source: &str, lines: &[&str], fs: &[Function]) -> Vec<DocItem> {
    fs.iter()
        .filter(|f| !f.name.starts_with('_'))
        .map(|f| DocItem {
            name: f.name.clone(),
            kind: "fun",
            signature: header_text(source, f.span.start),
            doc: doc_comment_above(lines, f.span.line),
            members: Vec::new(),
        })
        .collect()
}

/// A class or enum header with one row per field or variant.
fn block_signature(source: &str, start: usize, rows: &[String]) -> String {
    let head = header_text(source, start);
    if rows.is_empty() {
        return head;
    }
    let mut s = format!("{head} {{\n");
    for r in rows {
        s.push_str(&format!("    {r}\n"));
    }
    s.push('}');
    s
}

fn span_line(source: &str, start: usize, end: usize) -> String {
    let text = source.get(start..end.max(start)).unwrap_or("");
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_end_matches(',')
        .to_string()
}

fn first_line(source: &str, start: usize) -> String {
    skip_attributes(&source[start..])
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .to_string()
}

/// `text` after any `@attribute` lines it starts with.
fn skip_attributes(mut text: &str) -> &str {
    while text.starts_with('@') {
        text = text.split_once('\n').map_or("", |(_, r)| r).trim_start();
    }
    text
}

/// The comment block at the top of a file, before its first item.
fn file_summary(source: &str) -> String {
    let mut out = Vec::new();
    for line in source.lines() {
        let t = line.trim();
        match t.strip_prefix("//") {
            Some(rest) => out.push(rest.trim().to_string()),
            None if t.is_empty() && !out.is_empty() => break,
            None if t.is_empty() => continue,
            None => break,
        }
    }
    out.join("\n")
}

/// The signature of a declaration: the source from `start` up to its body
/// (`{`, or `=` for a single-expression function) at bracket depth zero, with
/// runs of whitespace collapsed. A `=` inside the parameter list (a default
/// value) does not end it.
fn header_text(source: &str, start: usize) -> String {
    let rest = skip_attributes(&source[start..]);
    let bytes = rest.as_bytes();
    let mut depth = 0i32;
    let mut cut = rest.len();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(next) = skip_non_code(bytes, i) {
            i = next;
            continue;
        }
        match bytes[i] {
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth -= 1,
            b'{' if depth <= 0 => {
                cut = i;
                break;
            }
            b'\n' if depth <= 0 => {
                cut = i;
                break;
            }
            b'=' if depth <= 0
                && bytes.get(i + 1) != Some(&b'=')
                && bytes.get(i + 1) != Some(&b'>')
                && !matches!(
                    i.checked_sub(1).map(|j| bytes[j]),
                    Some(b'=' | b'!' | b'<' | b'>')
                ) =>
            {
                cut = i;
                break;
            }
            _ => {}
        }
        i += 1;
    }
    rest[..cut].split_whitespace().collect::<Vec<_>>().join(" ")
}

/// If `bytes[i]` begins a comment, string, or char literal, return the index
/// just past it; otherwise `None`. Lets a brace/`=` scanner skip non-code.
fn skip_non_code(bytes: &[u8], i: usize) -> Option<usize> {
    match bytes[i] {
        b'/' if bytes.get(i + 1) == Some(&b'/') => {
            let mut j = i + 2;
            while j < bytes.len() && bytes[j] != b'\n' {
                j += 1;
            }
            Some(j)
        }
        b'/' if bytes.get(i + 1) == Some(&b'*') => {
            let mut j = i + 2;
            while j + 1 < bytes.len() && !(bytes[j] == b'*' && bytes[j + 1] == b'/') {
                j += 1;
            }
            Some((j + 2).min(bytes.len()))
        }
        b'"' | b'\'' => {
            let quote = bytes[i];
            let mut j = i + 1;
            while j < bytes.len() && bytes[j] != quote {
                if bytes[j] == b'\\' {
                    j += 1;
                }
                j += 1;
            }
            Some((j + 1).min(bytes.len()))
        }
        _ => None,
    }
}

/// The contiguous `//` comment block immediately above the item starting at
/// `item_line` (1-based), with `//` markers stripped. Attribute lines (`@...`)
/// between the comment and the item are skipped.
pub(crate) fn doc_comment_above(lines: &[&str], item_line: u32) -> String {
    if item_line < 2 {
        return String::new();
    }
    let mut idx = (item_line as usize) - 2; // 0-based index of the line above
    let mut collected: Vec<String> = Vec::new();
    loop {
        if idx >= lines.len() {
            break;
        }
        let line = lines[idx].trim();
        if line.starts_with('@') {
            // An attribute decorates the item; keep scanning above it.
        } else if let Some(rest) = line.strip_prefix("//") {
            collected.push(rest.trim().to_string());
        } else {
            break;
        }
        if idx == 0 {
            break;
        }
        idx -= 1;
    }
    collected.reverse();
    collected.join("\n")
}

/// Render a relative path with forward slashes for stable Markdown output.
fn rel_display(rel: &Path) -> String {
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_items_with_doc_comments() {
        let src = "// Add two integers.\n\
                   // Returns their sum.\n\
                   fun add(a: int, b: int) -> int {\n    return a + b\n}\n\
                   \n\
                   fun _internal() {}\n\
                   \n\
                   // A 2D point.\n\
                   class Point {\n    x: float,\n    y: float,\n}\n";
        let items = documented_items(src, Path::new("a.rv")).unwrap();
        assert_eq!(items.len(), 2, "internal _ item should be skipped");
        assert_eq!(items[0].name, "add");
        assert_eq!(items[0].signature, "fun add(a: int, b: int) -> int");
        assert!(items[0].doc.contains("Add two integers."));
        assert!(items[0].doc.contains("Returns their sum."));
        assert_eq!(items[1].name, "Point");
        assert!(items[1].signature.starts_with("class Point {"));
        assert!(items[1].signature.ends_with("}"));
        assert!(items[1].doc.contains("A 2D point."));
    }

    #[test]
    fn single_expression_function_signature_stops_at_equals() {
        let src = "fun double(x: int) -> int = x * 2\n";
        let items = documented_items(src, Path::new("a.rv")).unwrap();
        assert_eq!(items[0].signature, "fun double(x: int) -> int");
        assert!(items[0].doc.is_empty());
    }
}
