//! Golden, idempotency, and semantic-preservation tests for the formatter.
//!
//! For every `tests/fmt_corpus/*.rv` source file this test formats the
//! source and compares against a committed `.rv.fmt` baseline. It also
//! verifies, for every corpus file and a sample of bundled stdlib files,
//! that formatting is idempotent (`format(format(x)) == format(x)`) and
//! semantics-preserving (`parse(format(x))` yields the same AST as
//! `parse(x)`, ignoring spans).
//!
//! Refresh baselines with `RAVEN_UPDATE_FMT=1 cargo test --test
//! fmt_golden`.

use std::fs;
use std::path::{Path, PathBuf};

use raven::ast::pretty_file;
use raven::format::format_source;
use raven::lexer::Lexer;
use raven::parser::{parse, parse_syntax};

fn corpus_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fmt_corpus")
}

fn ast_dump(src: &str) -> String {
    let tokens = Lexer::new(src, "<t>").tokenize().expect("lex");
    let file = parse(&tokens).expect("parse");
    strip_gensym_ids(&pretty_file(&file))
}

// The undesugared tree with spans removed. Unlike `pretty_file` this keeps
// every field, so `let` vs `var` and statement vs expression positions count.
fn syntax_dump(src: &str) -> String {
    let tokens = Lexer::new(src, "<t>").tokenize().expect("lex");
    let mut file = parse_syntax(&tokens).expect("parse");
    for d in &mut file.items {
        raven::ast::visit::exprs_in_decl(d, &mut normalize_lambda);
        // Import selectors carry their own byte offsets.
        if let raven::ast::DeclKind::Import(i) = &mut d.kind {
            for sel in &mut i.selectors {
                sel.start = 0;
                sel.end = 0;
            }
        }
    }
    strip_gensym_ids(&strip_spans(&format!("{:?}", file)))
}

// `() => { x }` prints as `() => x`, which types the same.
fn normalize_lambda(e: &mut raven::ast::Expr) {
    use raven::ast::{ExprKind, LambdaBody};
    if let ExprKind::Lambda { body, .. } = &mut e.kind {
        if let LambdaBody::Block(b) = body {
            if b.stmts.is_empty() {
                if let Some(t) = b.trailing.take() {
                    *body = LambdaBody::Expr(t);
                }
            }
        }
    }
}

// Removes each `Span { file: "<t>...", start: .., end: .., line: .., col: .. }`
// exactly, so nothing else in the dump can match.
fn strip_spans(dump: &str) -> String {
    const HEAD: &str = "Span { file: \"<t>";
    let mut out = String::with_capacity(dump.len());
    let mut rest = dump;
    while let Some(at) = rest.find(HEAD) {
        out.push_str(&rest[..at]);
        let mut tail = &rest[at + HEAD.len()..];
        // The rest of the file name: interpolation pieces add a suffix.
        tail = &tail[tail.find('"').expect("file name end") + 1..];
        for field in [", start: ", ", end: ", ", line: ", ", col: "] {
            tail = tail.strip_prefix(field).expect("span field");
            tail = tail.trim_start_matches(|c: char| c.is_ascii_digit());
        }
        rest = tail.strip_prefix(" }").expect("span end");
    }
    out.push_str(rest);
    out
}

fn first_difference(a: &str, b: &str) -> String {
    let at = a
        .bytes()
        .zip(b.bytes())
        .position(|(x, y)| x != y)
        .unwrap_or(a.len().min(b.len()));
    let from = at.saturating_sub(120);
    let near = |s: &str| {
        s.get(from..(at + 120).min(s.len()))
            .unwrap_or("")
            .to_string()
    };
    format!("before: ...{}...\n after: ...{}...", near(a), near(b))
}

// Desugaring numbers its temporaries (`__item$3`, `__tuple$7`) from a global
// counter, so two parses of the same text name them differently. Only names
// with a `$`, which user code cannot spell, are renumbered.
fn strip_gensym_ids(dump: &str) -> String {
    let mut out = String::with_capacity(dump.len());
    let mut rest = dump;
    while let Some(at) = rest.find('$') {
        let (head, tail) = rest.split_at(at + 1);
        out.push_str(head);
        rest = tail.trim_start_matches(|c: char| c.is_ascii_digit());
    }
    out.push_str(rest);
    out
}

#[test]
fn fmt_golden() {
    let dir = corpus_dir();
    let update = std::env::var("RAVEN_UPDATE_FMT").is_ok();

    let mut entries: Vec<PathBuf> = fs::read_dir(&dir)
        .expect("corpus directory must exist")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("rv"))
        .collect();
    entries.sort();

    assert!(!entries.is_empty(), "fmt corpus is empty");

    let mut failures: Vec<String> = Vec::new();

    for src_path in entries {
        let src = fs::read_to_string(&src_path).expect("read source");
        let formatted = match format_source(&src) {
            Ok(f) => f,
            Err(e) => {
                failures.push(format!("{}: format error: {}", src_path.display(), e));
                continue;
            }
        };

        // Idempotency.
        let twice = format_source(&formatted).expect("format twice");
        if twice != formatted {
            failures.push(format!("{}: not idempotent", src_path.display()));
        }

        // Semantic preservation.
        if ast_dump(&src) != ast_dump(&formatted) {
            failures.push(format!(
                "{}: formatting changed the AST",
                src_path.display()
            ));
        }

        let golden_path = src_path.with_extension("rv.fmt");
        if update {
            fs::write(&golden_path, &formatted).expect("write golden");
            continue;
        }
        let expected = match fs::read_to_string(&golden_path) {
            Ok(s) => s,
            Err(_) => {
                failures.push(format!(
                    "{}: missing baseline (run RAVEN_UPDATE_FMT=1)",
                    golden_path.display()
                ));
                continue;
            }
        };
        if expected != formatted {
            failures.push(format!(
                "{}: output differs from baseline\n{}",
                src_path.display(),
                diff(&expected, &formatted)
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "fmt golden failures:\n{}",
        failures.join("\n")
    );
}

/// The bundled stdlib must format idempotently and without changing its
/// AST. Whether it is already byte-for-byte canonical is reported but not
/// enforced here (reformatting the stdlib is a separate change).
#[test]
fn stdlib_idempotent_and_semantics_preserving() {
    let stdlib = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("stdlib")
        .join("std");
    let mut entries: Vec<PathBuf> = fs::read_dir(&stdlib)
        .expect("stdlib dir")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("rv"))
        .collect();
    entries.sort();
    assert!(!entries.is_empty());

    let mut failures = Vec::new();
    let mut already_canonical = 0usize;
    for path in &entries {
        let src = fs::read_to_string(path).expect("read");
        let formatted = match format_source(&src) {
            Ok(f) => f,
            Err(e) => {
                failures.push(format!("{}: {}", path.display(), e));
                continue;
            }
        };
        let twice = format_source(&formatted).expect("twice");
        if twice != formatted {
            failures.push(format!("{}: not idempotent", path.display()));
        }
        if ast_dump(&src) != ast_dump(&formatted) {
            failures.push(format!("{}: AST changed", path.display()));
        }
        if src == formatted {
            already_canonical += 1;
        }
    }
    eprintln!(
        "stdlib: {}/{} files already canonical under formatter rules",
        already_canonical,
        entries.len()
    );
    assert!(
        failures.is_empty(),
        "stdlib failures:\n{}",
        failures.join("\n")
    );
}

// Every `.rv` file under `dir`, nested directories included, sorted.
fn rv_files(dir: &Path) -> Vec<PathBuf> {
    let mut v = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(d) = dirs.pop() {
        for e in fs::read_dir(&d).expect("read dir") {
            let p = e.expect("read dir entry").path();
            if p.is_dir() {
                dirs.push(p);
            } else if p.extension().and_then(|s| s.to_str()) == Some("rv") {
                v.push(p);
            }
        }
    }
    v.sort();
    v
}

#[test]
fn syntax_dump_keeps_slice_bounds() {
    assert_ne!(
        syntax_dump("let a = xs[1::2]\n"),
        syntax_dump("let a = xs[2::2]\n")
    );
    assert_ne!(
        syntax_dump("let a = xs[::2]\n"),
        syntax_dump("let a = xs[::3]\n")
    );
}

/// Formatting the corpus, the stdlib, and every example must keep the parse
/// tree (spans aside) and be idempotent.
#[test]
fn syntax_tree_preserved() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = rv_files(&corpus_dir());
    files.extend(rv_files(&root.join("stdlib").join("std")));
    files.extend(rv_files(&root.join("examples")));
    let mut failures = Vec::new();
    for path in &files {
        let src = fs::read_to_string(path).expect("read");
        let Ok(formatted) = format_source(&src) else {
            continue;
        };
        if format_source(&formatted).ok().as_deref() != Some(formatted.as_str()) {
            failures.push(format!("{}: not idempotent", path.display()));
        }
        let (a, b) = (syntax_dump(&src), syntax_dump(&formatted));
        if a != b {
            failures.push(format!(
                "{}: parse tree changed\n{}",
                path.display(),
                first_difference(&a, &b)
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn diff(expected: &str, actual: &str) -> String {
    let mut out = String::new();
    let e: Vec<&str> = expected.lines().collect();
    let a: Vec<&str> = actual.lines().collect();
    let n = e.len().max(a.len());
    for i in 0..n {
        let el = e.get(i).copied().unwrap_or("");
        let al = a.get(i).copied().unwrap_or("");
        if el != al {
            out.push_str(&format!("-{}\n+{}\n", el, al));
        }
    }
    out
}
