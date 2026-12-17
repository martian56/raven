//! What a name in the document refers to, for references, rename and
//! signature help.

use std::path::PathBuf;

use serde_json::{json, Value};

use super::analysis::{self, Analysis, Member, Target};
use super::text::LineIndex;
use super::{member_at, range_json, resolve_location, word_at};
use crate::ast::DeclKind;
use crate::lexer::{Lexer, TokenKind};
use crate::resolve::Binding;

/// Where a declared name is written.
type Place = (PathBuf, usize);

/// The identifiers of `text` named `name`, inside `${...}` too.
fn occurrences(text: &str, name: &str) -> Vec<(usize, usize)> {
    let (tokens, _) = Lexer::new(text.to_string(), "<lsp>").tokenize_recover();
    let mut out = Vec::new();
    for t in tokens {
        let (s, e) = (t.span.start, t.span.end);
        match &t.kind {
            TokenKind::Identifier(n) if n == name => out.push((s, e)),
            TokenKind::StringLit(_) | TokenKind::BlockStringLit(_) => {
                for (at, piece) in fragments(text.get(s..e).unwrap_or("")) {
                    for (a, b) in occurrences(piece, name) {
                        out.push((s + at + a, s + at + b));
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// The `${...}` pieces of a string literal, with their offsets in it.
fn fragments(lit: &str) -> Vec<(usize, &str)> {
    let b = lit.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i + 1 < b.len() {
        if b[i] == b'\\' {
            i += 2;
        } else if b[i] == b'$' && b[i + 1] == b'{' {
            let start = i + 2;
            let mut depth = 1;
            i = start;
            while i < b.len() && depth > 0 {
                match b[i] {
                    b'{' => depth += 1,
                    b'}' => depth -= 1,
                    _ => {}
                }
                i += 1;
            }
            let end = if depth == 0 { i - 1 } else { i };
            if let Some(piece) = lit.get(start..end) {
                out.push((start, piece));
            }
        } else {
            i += 1;
        }
    }
    out
}

/// What the name at `word` binds to. A class being constructed is recorded
/// for the whole call.
fn binding_of(a: &Analysis, word: (usize, usize)) -> Option<&Binding> {
    let (r, b) = a.binding_at(word.0)?;
    let constructs = r.0 == word.0
        && matches!(b, Binding::Struct(_) | Binding::ImportedItem { .. })
        && a.text[word.1..].starts_with(['(', '[']);
    (r == word || constructs).then_some(b)
}

/// The declaration the name at `word` refers to. A name that uses nothing is
/// taken as a declaration itself.
fn place_of(a: &Analysis, word: (usize, usize)) -> Option<Place> {
    let name = &a.text[word.0..word.1];
    let target = match binding_of(a, word) {
        Some(b) => Some(a.binding_target(b)?),
        None => match member_at(a, word) {
            Some(Member::Field(n, _, span)) => Some(Target {
                span,
                name: Some(n),
            }),
            Some(Member::Method(n, sig)) => Some(Target {
                span: sig.span,
                name: Some(n),
            }),
            Some(Member::Item(t)) => Some(t),
            None => named_argument(a, word),
        },
    };
    match target {
        Some(t) => {
            let (file, src, s, e) = resolve_location(a, &t, name)?;
            // An import alias or a target that does not carry the name.
            (src.get(s..e) == Some(name)).then_some((file, s))
        }
        None => Some(((*a.path).clone(), word.0)),
    }
}

/// `x` in `Point(x: 1)` or `area(width: 2)`: the field or parameter.
fn named_argument(a: &Analysis, word: (usize, usize)) -> Option<Target> {
    if !a.text[word.1..].trim_start().starts_with(':') {
        return None;
    }
    let call = enclosing_call(&a.text, word.0)?;
    let name = &a.text[word.0..word.1];
    let target = |span: &crate::span::Span| Target {
        span: span.clone(),
        name: Some(name.to_string()),
    };
    let b = binding_of(a, call.callee)?;
    match (b, a.item_of(b)?) {
        (Binding::Struct(_), DeclKind::Struct(s)) => s
            .fields
            .iter()
            .find(|f| f.name == name)
            .map(|f| target(&f.span)),
        (Binding::Function(_), DeclKind::Function(f)) => f
            .params
            .iter()
            .find(|p| p.name == name)
            .map(|p| target(&p.span)),
        _ => None,
    }
}

/// Every use of the symbol at `off` in this document, and the place it is
/// declared.
fn uses_of(a: &Analysis, off: usize) -> Option<(Place, Vec<(usize, usize)>)> {
    let word = word_at(&a.text, off)?;
    let name = &a.text[word.0..word.1];
    let all = occurrences(&a.text, name);
    if !all.contains(&word) {
        return None;
    }
    let place = place_of(a, word)?;
    let found = all
        .into_iter()
        .filter(|w| place_of(a, *w).as_ref() == Some(&place))
        .collect();
    Some((place, found))
}

pub fn references(a: &Analysis, off: usize, include_decl: bool) -> Option<Value> {
    let ((file, at), mut ranges) = uses_of(a, off)?;
    let index = LineIndex::new(&a.text);
    let local = file == *a.path;
    ranges.retain(|r| include_decl || !local || r.0 != at);
    let mut out: Vec<Value> = ranges
        .iter()
        .map(|r| json!({ "uri": a.uri, "range": range_json(&index, &a.text, r.0, r.1) }))
        .collect();
    if include_decl && !local {
        let word = word_at(&a.text, off)?;
        let target = Target {
            span: crate::span::Span::new(std::sync::Arc::new(file), at, at + word.1 - word.0, 1, 1),
            name: Some(a.text[word.0..word.1].to_string()),
        };
        if let Some(loc) = super::location(a, &target, "") {
            out.insert(0, loc);
        }
    }
    Some(Value::Array(out))
}

/// The edits that give the symbol at `off` the name `new`, or why not.
pub fn rename(a: &Analysis, off: usize, new: &str) -> Result<Value, String> {
    let ident = matches!(
        Lexer::new(new.to_string(), "<lsp>").tokenize().as_deref(),
        Ok([t, eof]) if matches!(&t.kind, TokenKind::Identifier(n) if n == new)
            && matches!(eof.kind, TokenKind::Eof)
    );
    if !ident || super::KEYWORDS.contains(&new) {
        return Err(format!("`{new}` is not a valid name"));
    }
    let ((file, at), ranges) = uses_of(a, off).ok_or("there is no name to rename here")?;
    if file != *a.path {
        return Err("this name is declared in another file; rename it there".into());
    }
    if !ranges.iter().any(|r| r.0 == at) {
        return Err("the declaration of this name was not found".into());
    }
    let errors = |a: &Analysis| a.diagnostics.iter().filter(|d| !d.warning).count();
    let mut text = a.text.clone();
    for r in ranges.iter().rev() {
        text.replace_range(r.0..r.1, new);
    }
    let after = analysis::analyze(&text, &a.path, super::package_context(&a.path).as_ref());
    if errors(&after) > errors(a) {
        return Err(format!(
            "renaming to `{new}` would break the file: {}",
            after
                .diagnostics
                .iter()
                .find(|d| !d.warning)
                .map_or("", |d| d.message.lines().next().unwrap_or(""))
        ));
    }
    // Each edited name, and nothing else, must still mean this declaration:
    // a shadowing local could have taken some over.
    let grown = new.len() as isize - (ranges[0].1 - ranges[0].0) as isize;
    let moved: Vec<(usize, usize)> = ranges
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let s = (r.0 as isize + i as isize * grown) as usize;
            (s, s + new.len())
        })
        .collect();
    let decl = ranges.iter().position(|r| r.0 == at).unwrap_or(0);
    if uses_of(&after, moved[decl].0).map(|(_, found)| found) != Some(moved) {
        return Err(format!(
            "`{new}` is already used here, so the rename would change what a name refers to"
        ));
    }
    let index = LineIndex::new(&a.text);
    let edits: Vec<Value> = ranges
        .iter()
        .map(|r| json!({ "range": range_json(&index, &a.text, r.0, r.1), "newText": new }))
        .collect();
    Ok(json!({ "changes": { a.uri.clone(): edits } }))
}

struct Call {
    /// The byte range of the called name.
    callee: (usize, usize),
    open: usize,
    /// The text of each argument up to the cursor.
    args: Vec<String>,
}

/// The call whose parentheses hold byte `off`.
fn enclosing_call(text: &str, off: usize) -> Option<Call> {
    let (tokens, _) = Lexer::new(text.get(..off)?.to_string(), "<lsp>").tokenize_recover();
    // Each open bracket, with where its current item starts.
    let mut stack: Vec<(usize, bool, Vec<usize>)> = Vec::new();
    let mut prev: Option<&crate::lexer::Token> = None;
    let mut callee_of = std::collections::HashMap::new();
    for t in &tokens {
        match &t.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => {
                let call = matches!(t.kind, TokenKind::LParen)
                    && matches!(prev.map(|p| &p.kind), Some(TokenKind::Identifier(_)));
                if let (true, Some(p)) = (call, prev) {
                    callee_of.insert(t.span.start, (p.span.start, p.span.end));
                }
                stack.push((t.span.start, call, vec![t.span.end]));
            }
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                stack.pop();
            }
            TokenKind::Comma => {
                if let Some((.., starts)) = stack.last_mut() {
                    starts.push(t.span.end);
                }
            }
            _ => {}
        }
        prev = Some(t);
    }
    let (open, call, starts) = stack.pop()?;
    if !call {
        return None;
    }
    let args = starts
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let end = starts.get(i + 1).map_or(off, |n| n - 1);
            text.get(*s..end).unwrap_or("").trim().to_string()
        })
        .collect();
    Some(Call {
        callee: *callee_of.get(&open)?,
        open,
        args,
    })
}

/// The parameters of the call around `off`, with the one being written.
pub fn signature_help(a: &Analysis, off: usize) -> Option<Value> {
    let call = enclosing_call(&a.text, off)?;
    let shown = signature_of(a, call.callee).or_else(|| {
        // The unfinished call does not parse; put only what it calls in its
        // place and look again.
        let start = expr_start(&a.text, call.callee.0);
        let line = a.text[..start].rfind('\n').map_or(0, |i| i + 1);
        let end = a.text[off..].find('\n').map_or(a.text.len(), |i| off + i);
        let patched = format!(
            "{}    {}{}",
            &a.text[..line],
            &a.text[start..call.open],
            &a.text[end..]
        );
        let shift = |at: usize| at - start + line + 4;
        let b = analysis::analyze(&patched, &a.path, super::package_context(&a.path).as_ref());
        signature_of(&b, (shift(call.callee.0), shift(call.callee.1)))
    })?;
    let (head, params, tail) = shown;
    let current = call.args.len().checked_sub(1)?;
    let named = call.args[current].split_once(':').and_then(|(n, _)| {
        params
            .iter()
            .position(|p| param_name(p) == n.trim() && !p.starts_with('*'))
    });
    let rest = params
        .iter()
        .position(|p| p.starts_with('*') && !p.starts_with("**") && p.len() > 1);
    let active = match (named, rest) {
        (Some(i), _) => i,
        (None, Some(r)) if current > r => r,
        _ => current,
    };
    let labels: Vec<Value> = params.iter().map(|p| json!({ "label": p })).collect();
    Some(json!({
        "signatures": [{
            "label": format!("{head}({}){tail}", params.join(", ")),
            "parameters": labels,
        }],
        "activeSignature": 0,
        "activeParameter": active,
    }))
}

/// Where the expression `a.b(c).name` starts, given the start of its last
/// name.
fn expr_start(text: &str, name: usize) -> usize {
    let b = text.as_bytes();
    let mut at = name;
    while at > 0 && b[at - 1] == b'.' {
        at -= 1;
        let mut depth = 0;
        while at > 0 {
            match b[at - 1] {
                b')' | b']' | b'}' => depth += 1,
                b'(' | b'[' | b'{' if depth > 0 => depth -= 1,
                b'"' if depth == 0 => {
                    at = text[..at - 1].rfind('"').unwrap_or(0) + 1;
                }
                c if depth == 0 && !(c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80) => break,
                _ => {}
            }
            at -= 1;
        }
    }
    at
}

fn param_name(p: &str) -> &str {
    p.split(':').next().unwrap_or(p).trim()
}

/// The name, parameters and return type of what is called at `callee`.
fn signature_of(a: &Analysis, callee: (usize, usize)) -> Option<(String, Vec<String>, String)> {
    let name = a.text.get(callee.0..callee.1)?.to_string();
    let target = match binding_of(a, callee) {
        Some(b) => {
            if let Some(DeclKind::Struct(s)) = a.item_of(b) {
                let fields = s
                    .fields
                    .iter()
                    .filter(|f| !f.name.starts_with('_'))
                    .map(|f| {
                        let ty = crate::format::type_text(&f.ty);
                        match &f.default {
                            Some(d) => {
                                format!("{}: {ty} = {}", f.name, crate::format::expr_text(d))
                            }
                            None => format!("{}: {ty}", f.name),
                        }
                    })
                    .collect();
                return Some((name, fields, String::new()));
            }
            a.binding_target(b)?
        }
        None => match member_at(a, callee)? {
            Member::Method(n, sig) => {
                let target = Target {
                    span: sig.span.clone(),
                    name: Some(n),
                };
                return written_signature(a, &target, &name).or_else(|| {
                    let params = sig.params.iter().skip(usize::from(sig.has_self));
                    Some((
                        name.clone(),
                        params.map(|p| p.to_string()).collect(),
                        format!(" -> {}", sig.ret),
                    ))
                });
            }
            Member::Item(t) => t,
            Member::Field(..) => return None,
        },
    };
    written_signature(a, &target, &name)
}

/// A function's signature as its source writes it.
fn written_signature(
    a: &Analysis,
    t: &Target,
    name: &str,
) -> Option<(String, Vec<String>, String)> {
    let src = super::source_of(a, &t.span.file)?;
    let sig = super::signature_at(&src, t.span.source_start());
    let sig = sig.strip_prefix("fun ")?;
    let open = match sig.find('[') {
        // Type parameters come before the parentheses.
        Some(b) if b < sig.find('(')? => b + matching(&sig[b..])? + 1,
        _ => sig.find('(')?,
    };
    let close = open + matching(&sig[open..])?;
    let params = split_commas(&sig[open + 1..close])
        .into_iter()
        .filter(|p| p != "self")
        .collect();
    Some((name.to_string(), params, sig[close + 1..].to_string()))
}

/// The offset of the bracket that closes the one `s` starts with.
fn matching(s: &str) -> Option<usize> {
    let mut depth = 0;
    for (i, c) in s.char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

fn split_commas(s: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut depth = 0;
    let mut quoted = false;
    for c in s.chars() {
        match c {
            '"' => quoted = !quoted,
            '(' | '[' | '{' if !quoted => depth += 1,
            ')' | ']' | '}' if !quoted => depth -= 1,
            ',' if depth == 0 && !quoted => {
                out.push(String::new());
                continue;
            }
            _ => {}
        }
        out.last_mut().expect("one part").push(c);
    }
    out.into_iter()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect()
}
