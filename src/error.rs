//! Compiler errors with colored source pointers.

use std::fmt;

use crate::span::Span;

/// Lexical analysis errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LexError {
    /// A character that does not begin any valid token.
    UnexpectedChar(char),
    /// A `"..."` string ran off the end of the source or the line.
    UnterminatedString,
    /// A `"""..."""` block string ran off the end of the source.
    UnterminatedBlockString,
    /// A `/* ... */` block comment was not closed.
    UnterminatedBlockComment,
    /// An unknown escape sequence like `\q`.
    InvalidEscape(char),
    /// A malformed `\u{...}` or `\x..` escape.
    InvalidUnicodeEscape,
    /// A numeric literal could not be parsed (overflow, empty digits, etc.).
    InvalidNumber(String),
    /// A `'...'` char literal was empty, multi character, or unterminated.
    InvalidCharLit(String),
}

impl fmt::Display for LexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LexError::UnexpectedChar(c) => write!(f, "unexpected character {:?}", c),
            LexError::UnterminatedString => write!(f, "unterminated string literal"),
            LexError::UnterminatedBlockString => write!(f, "unterminated block string literal"),
            LexError::UnterminatedBlockComment => write!(f, "unterminated block comment"),
            LexError::InvalidEscape(c) => write!(f, "invalid escape sequence '\\{}'", c),
            LexError::InvalidUnicodeEscape => write!(f, "invalid unicode escape"),
            LexError::InvalidNumber(s) => write!(f, "invalid numeric literal '{}'", s),
            LexError::InvalidCharLit(s) => write!(f, "invalid character literal: {}", s),
        }
    }
}

/// Parsing errors raised by the recursive descent parser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    UnexpectedToken {
        expected: String,
        found: String,
    },
    UnexpectedEof {
        expected: String,
    },
    InvalidAssignmentTarget,
    /// Comparison operators are not chainable: `a < b < c` is rejected.
    ChainedComparison,
    DuplicateField(String),
    InvalidImportPath,
    UnsupportedTuple,
    InvalidPattern(String),
    Custom(String),
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParseError::UnexpectedToken { expected, found } => {
                write!(f, "expected {}, found {}", expected, found)
            }
            ParseError::UnexpectedEof { expected } => {
                write!(f, "expected {}, found end of file", expected)
            }
            ParseError::InvalidAssignmentTarget => {
                write!(f, "invalid assignment target")
            }
            ParseError::ChainedComparison => {
                write!(f, "comparison operators cannot be chained")
            }
            ParseError::DuplicateField(name) => {
                write!(f, "duplicate field '{}'", name)
            }
            ParseError::InvalidImportPath => {
                write!(f, "invalid import path")
            }
            ParseError::UnsupportedTuple => {
                write!(f, "tuple expressions are not yet supported")
            }
            ParseError::InvalidPattern(msg) => {
                write!(f, "invalid pattern: {}", msg)
            }
            ParseError::Custom(msg) => f.write_str(msg),
        }
    }
}

/// Name resolution errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    UnresolvedName(String),
    /// `first_span` points at the original declaration so the renderer can
    /// surface both locations.
    DuplicateDeclaration {
        name: String,
        first_span: Span,
    },
    UnresolvedImport(String),
    CyclicImport(String),
    AmbiguousName {
        name: String,
        candidates: Vec<Span>,
    },
    SelfOutsideImpl,
    /// `self` used in a method that does not take `self` as its first
    /// parameter. Distinct from `SelfOutsideImpl`: the use is inside an `impl`,
    /// but the enclosing method has no `self` to refer to.
    SelfNotMethodParam,
    /// Assignment inside a lambda to a local the lambda captured by value.
    AssignToCapture(String),
    /// A resolve-stage diagnostic that does not fit the structured variants,
    /// carrying its own message (for example a `@derive(...)` rejection).
    Other(String),
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ResolveError::UnresolvedName(name) => {
                write!(f, "cannot find `{}` in scope", name)
            }
            ResolveError::DuplicateDeclaration { name, .. } => {
                write!(f, "the name `{}` is declared multiple times", name)
            }
            ResolveError::UnresolvedImport(path) => {
                write!(f, "cannot resolve import `{}`", path)
            }
            ResolveError::CyclicImport(path) => {
                write!(f, "cyclic import detected involving `{}`", path)
            }
            ResolveError::AmbiguousName { name, .. } => {
                write!(f, "the name `{}` is ambiguous", name)
            }
            ResolveError::SelfOutsideImpl => {
                write!(f, "`self` or `Self` used outside an `impl` block")
            }
            ResolveError::SelfNotMethodParam => {
                write!(
                    f,
                    "`self` is used here, but this method has no `self` parameter"
                )
            }
            ResolveError::AssignToCapture(name) => {
                write!(
                    f,
                    "cannot assign to `{}` inside a lambda that captured it",
                    name
                )
            }
            ResolveError::Other(msg) => write!(f, "{}", msg),
        }
    }
}

/// Type checking errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeError {
    TypeMismatch {
        expected: String,
        actual: String,
    },
    UndefinedField {
        struct_name: String,
        field: String,
    },
    UndefinedMethod {
        receiver_ty: String,
        method: String,
    },
    AmbiguousMethod {
        receiver_ty: String,
        method: String,
        candidates: Vec<String>,
    },
    WrongArity {
        func: String,
        expected: usize,
        actual: usize,
    },
    NonExhaustiveMatch {
        missing: Vec<String>,
    },
    RedundantPattern,
    UnknownType(String),
    CannotInferType,
    /// Occurs check: a variable cannot unify with a type that contains it
    /// (`?T` with `List<?T>`).
    OccursCheck {
        var: String,
        ty: String,
    },
    BoundNotSatisfied {
        ty: String,
        trait_name: String,
    },
    GenericArityMismatch {
        decl: String,
        expected: usize,
        actual: usize,
    },
    OverlappingImpls {
        ty: String,
        trait_name: String,
        candidates: Vec<String>,
    },
    NotCallable(String),
    /// A binary operator applied to operand types it is not defined for.
    ///
    /// Kept apart from [`TypeError::TypeMismatch`] because the two have
    /// different remedies. A mismatch means one side is the wrong type and a
    /// conversion fixes it; this means the operator has no meaning for these
    /// types at all, and Raven has no operator overloading, so no conversion
    /// helps. Reusing `TypeMismatch` here also rendered the expected and
    /// actual halves identically when both operands shared a type.
    BinaryOpUnsupported {
        /// The operator as written, e.g. `+`.
        op: String,
        /// The left operand's type.
        left: String,
        /// The right operand's type.
        right: String,
        /// What the operator does accept, for the `note:` line.
        accepts: String,
    },
    Custom(String),
}

impl fmt::Display for TypeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TypeError::TypeMismatch { expected, actual } => {
                write!(
                    f,
                    "type mismatch: expected `{}`, found `{}`",
                    expected, actual
                )
            }
            TypeError::UndefinedField { struct_name, field } => {
                write!(f, "class `{}` has no field `{}`", struct_name, field)
            }
            TypeError::UndefinedMethod {
                receiver_ty,
                method,
            } => write!(f, "no method `{}` found for type `{}`", method, receiver_ty),
            TypeError::AmbiguousMethod {
                receiver_ty,
                method,
                candidates,
            } => write!(
                f,
                "ambiguous method `{}` on `{}` (candidates: {})",
                method,
                receiver_ty,
                candidates.join(", ")
            ),
            TypeError::WrongArity {
                func,
                expected,
                actual,
            } => write!(
                f,
                "wrong number of arguments to `{}`: expected {}, found {}",
                func, expected, actual
            ),
            TypeError::NonExhaustiveMatch { missing } => write!(
                f,
                "non exhaustive match: missing {}",
                missing
                    .iter()
                    .map(|s| format!("`{}`", s))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            TypeError::RedundantPattern => {
                write!(f, "unreachable pattern, shadowed by an earlier arm")
            }
            TypeError::UnknownType(name) => write!(f, "unknown type `{}`", name),
            TypeError::CannotInferType => write!(
                f,
                "cannot infer the type of this expression; an annotation is needed"
            ),
            TypeError::OccursCheck { var, ty } => write!(
                f,
                "occurs check failed: `{}` cannot equal `{}` (it contains itself)",
                var, ty
            ),
            TypeError::BoundNotSatisfied { ty, trait_name } => write!(
                f,
                "the trait bound `{}: {}` is not satisfied",
                ty, trait_name
            ),
            TypeError::GenericArityMismatch {
                decl,
                expected,
                actual,
            } => write!(
                f,
                "`{}` takes {} type argument(s), but {} were supplied",
                decl, expected, actual
            ),
            TypeError::OverlappingImpls {
                ty,
                trait_name,
                candidates,
            } => write!(
                f,
                "overlapping impls of `{}` for `{}` (candidates: {})",
                trait_name,
                ty,
                candidates.join(", ")
            ),
            TypeError::NotCallable(actual) => {
                write!(f, "values of type `{}` are not callable", actual)
            }
            TypeError::BinaryOpUnsupported {
                op, left, right, ..
            } => {
                if left == right {
                    write!(f, "`{}` is not defined for `{}`", op, left)
                } else {
                    write!(f, "`{}` is not defined for `{}` and `{}`", op, left, right)
                }
            }
            TypeError::Custom(msg) => f.write_str(msg),
        }
    }
}

/// Top level compiler error.
///
/// The type error variant is boxed because `TypeError` carries richer
/// payloads than the other stages (lists of candidate names, structured
/// fields). Boxing keeps `RavenError` itself small so that pervasive
/// `Result<_, RavenError>` returns elsewhere in the compiler do not
/// inflate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RavenError {
    /// A lexer error with the offending span and an optional hint.
    Lex(LexError, Span, Option<String>),
    /// A parser error with the offending span and an optional hint.
    Parse(ParseError, Span, Option<String>),
    /// A resolver error with the offending span and an optional hint.
    Resolve(ResolveError, Span, Option<String>),
    /// A type checker error with the offending span and an optional
    /// hint. Boxed to keep the enum compact.
    Type(Box<TypeError>, Span, Option<String>),
}

impl RavenError {
    /// Construct a lex error.
    pub fn lex(kind: LexError, span: Span) -> Self {
        RavenError::Lex(kind, span, None)
    }

    /// Construct a parse error.
    pub fn parse(kind: ParseError, span: Span) -> Self {
        RavenError::Parse(kind, span, None)
    }

    /// Construct a resolve error.
    pub fn resolve(kind: ResolveError, span: Span) -> Self {
        RavenError::Resolve(kind, span, None)
    }

    /// Construct a type error.
    pub fn ty(kind: TypeError, span: Span) -> Self {
        RavenError::Type(Box::new(kind), span, None)
    }

    /// Attach a hint string to this error.
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        match &mut self {
            RavenError::Lex(_, _, h) => *h = Some(hint.into()),
            RavenError::Parse(_, _, h) => *h = Some(hint.into()),
            RavenError::Resolve(_, _, h) => *h = Some(hint.into()),
            RavenError::Type(_, _, h) => *h = Some(hint.into()),
        }
        self
    }

    /// Point this error's span at `file`, for errors raised while parsing
    /// text under a placeholder name.
    pub fn set_file(&mut self, file: &std::path::Path) {
        let sp = match self {
            RavenError::Lex(_, sp, _)
            | RavenError::Parse(_, sp, _)
            | RavenError::Resolve(_, sp, _)
            | RavenError::Type(_, sp, _) => sp,
        };
        sp.file = std::sync::Arc::new(file.to_path_buf());
    }

    /// The span associated with this error.
    pub fn span(&self) -> &Span {
        match self {
            RavenError::Lex(_, sp, _) => sp,
            RavenError::Parse(_, sp, _) => sp,
            RavenError::Resolve(_, sp, _) => sp,
            RavenError::Type(_, sp, _) => sp,
        }
    }

    /// Render this error for the CLI: a colored, multi-line diagnostic
    /// anchored at the offending span. Color is enabled only when stderr is
    /// a terminal and `NO_COLOR` is unset.
    pub fn display(&self, source: &str) -> String {
        self.render(source, color_for_stderr())
    }

    /// Render the diagnostic, choosing color explicitly. The layout is a
    /// friendly headline, a box-drawing source pointer with an inline label,
    /// and any `help:`/`note:` lines:
    ///
    /// ```text
    /// error: this should be `Int`, but it's `String`
    ///   ┌─ src/main.rv:3:18
    ///   │
    /// 3 │     let count: Int = "42"
    ///   │                      ^^^^ this is `String`
    ///   │
    ///   help: write the value as an Int, like 42
    ///   note: Raven has no implicit conversions
    /// ```
    pub fn render(&self, source: &str, color: bool) -> String {
        self.render_level(source, color, false)
    }

    fn render_level(&self, source: &str, color: bool, warning: bool) -> String {
        let p = Palette::new(color);
        let (level, mark) = if warning {
            ("warning", p.warn)
        } else {
            ("error", p.err)
        };
        let d = self.diagnostic();
        let mut span = self.span().clone();
        // A span inside a `${...}` fragment points into the fragment's own
        // text; map it back onto the file so the pointer lands on the source.
        if let Some((file, offset)) = span.interpolation_origin() {
            if offset <= source.len() && source.is_char_boundary(offset) {
                let before = &source[..offset];
                let line = before.matches('\n').count() as u32 + 1;
                let col = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) as u32 + 1;
                let len = span.len();
                span = Span::new(std::sync::Arc::new(file), offset, offset + len, line, col);
            }
        }
        let span = &span;
        let line_no = span.line.max(1);
        let g = line_no.to_string().len();
        let pad = " ".repeat(g);

        let mut out = String::new();
        // Headline.
        out.push_str(&format!("{}{}{}: {}\n", mark, level, p.reset, d.headline));
        // Location, with the box arm aligned under the gutter bar.
        out.push_str(&format!(
            "{}{} \u{250c}\u{2500}{} {}\n",
            pad, p.gutter, p.reset, span
        ));
        out.push_str(&format!("{}{} \u{2502}{}\n", pad, p.gutter, p.reset));

        // Source line and caret underline.
        if let Some(text) = source.lines().nth((line_no.saturating_sub(1)) as usize) {
            out.push_str(&format!(
                "{}{:>w$} \u{2502}{} {}\n",
                p.gutter,
                line_no,
                p.reset,
                text,
                w = g
            ));
            let start_col = span.col.saturating_sub(1) as usize;
            let lead = " ".repeat(start_col);
            // Cap the underline to the visible part of the line so a span that
            // covers several lines (a whole `match`, say) does not run a long
            // ribbon of carets past the end of the source line.
            let avail = text.chars().count().saturating_sub(start_col).max(1);
            let carets = "^".repeat(span.len().max(1).min(avail));
            let label = match &d.label {
                Some(l) => format!(" {}", l),
                None => String::new(),
            };
            out.push_str(&format!(
                "{}{} \u{2502}{} {}{}{}{}{}\n",
                pad, p.gutter, p.reset, lead, mark, carets, label, p.reset
            ));
        }

        // help: and note: lines, after a closing gutter bar.
        if !d.helps.is_empty() || !d.notes.is_empty() {
            out.push_str(&format!("{}{} \u{2502}{}\n", pad, p.gutter, p.reset));
            for h in &d.helps {
                out.push_str(&format!("{} {}help{}: {}\n", pad, p.help, p.reset, h));
            }
            for n in &d.notes {
                out.push_str(&format!("{} {}note{}: {}\n", pad, p.note, p.reset, n));
            }
        }

        out
    }

    /// The diagnostic as plain text for an editor: the headline, the caret
    /// label, then the `help:` and `note:` lines.
    pub fn plain_message(&self) -> String {
        let d = self.diagnostic();
        let mut out = d.headline;
        if let Some(l) = d.label {
            out.push_str(&format!("\n{l}"));
        }
        for h in &d.helps {
            out.push_str(&format!("\nhelp: {h}"));
        }
        for n in &d.notes {
            out.push_str(&format!("\nnote: {n}"));
        }
        out
    }

    /// Build the friendly headline, the inline caret label, and the
    /// `help:`/`note:` lines for this error. Any attached hint becomes the
    /// first `help:` line.
    fn diagnostic(&self) -> Diag {
        let hint = match self {
            RavenError::Lex(_, _, h)
            | RavenError::Parse(_, _, h)
            | RavenError::Resolve(_, _, h)
            | RavenError::Type(_, _, h) => h.clone(),
        };
        let (headline, label, notes) = match self {
            RavenError::Type(te, _, _) => type_diagnostic(te),
            RavenError::Lex(k, _, _) => (format!("{}", k), None, Vec::new()),
            RavenError::Parse(k, _, _) => (format!("{}", k), None, Vec::new()),
            RavenError::Resolve(k, _, _) => (format!("{}", k), None, Vec::new()),
        };
        let mut notes = notes;
        let mut helps = Vec::new();
        if let Some(h) = hint {
            // A specific fix makes the general conversion note noise.
            if !h.contains(".to_") {
                notes.retain(|n| !n.starts_with("Raven has no implicit conversions"));
            }
            helps.push(h);
        }
        Diag {
            headline,
            label,
            helps,
            notes,
        }
    }
}

/// A diagnostic that is reported like an error, labelled `warning:`, but
/// never stops the build.
#[derive(Debug, Clone)]
pub struct Warning(RavenError);

impl Warning {
    pub fn new(message: impl Into<String>, span: Span, help: impl Into<String>) -> Self {
        Warning(RavenError::Type(
            Box::new(TypeError::Custom(message.into())),
            span,
            Some(help.into()),
        ))
    }

    pub fn span(&self) -> &Span {
        self.0.span()
    }

    /// Render like [`RavenError::render`], with a `warning:` headline.
    pub fn render(&self, source: &str, color: bool) -> String {
        self.0.render_level(source, color, true)
    }

    pub fn display(&self, source: &str) -> String {
        self.render(source, color_for_stderr())
    }

    pub fn plain_message(&self) -> String {
        self.0.plain_message()
    }
}

impl fmt::Display for Warning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

thread_local! {
    static WARNINGS: std::cell::RefCell<Vec<Warning>> = const { std::cell::RefCell::new(Vec::new()) };
    static PARSE_WARNINGS: std::cell::RefCell<Vec<Warning>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Record a warning found while parsing; type checking reports it with its
/// own warnings.
pub fn warn_parse(w: Warning) {
    PARSE_WARNINGS.with(|ws| ws.borrow_mut().push(w));
}

/// Drop parse warnings left from an earlier run.
pub fn clear_parse_warnings() {
    PARSE_WARNINGS.with(|ws| ws.borrow_mut().clear());
}

/// Start a type check's warnings with the ones parsing found.
pub fn reset_warnings() {
    let parsed = PARSE_WARNINGS.with(|ws| std::mem::take(&mut *ws.borrow_mut()));
    WARNINGS.with(|ws| *ws.borrow_mut() = parsed);
}

/// Record a warning for the current compilation.
pub fn warn(w: Warning) {
    WARNINGS.with(|ws| ws.borrow_mut().push(w));
}

/// Take the warnings recorded so far, in source order without duplicates.
pub fn take_warnings() -> Vec<Warning> {
    let mut ws = WARNINGS.with(|ws| std::mem::take(&mut *ws.borrow_mut()));
    // A span inside `${...}` is relative to the fragment; order by where the
    // fragment sits in its file.
    let key = |w: &Warning| {
        let s = w.span();
        match s.interpolation_origin() {
            Some((file, offset)) => (file, offset),
            None => (s.file.to_path_buf(), s.start),
        }
    };
    ws.sort_by_key(key);
    ws.dedup_by(|a, b| a.span() == b.span() && a.to_string() == b.to_string());
    ws
}

/// The rendered parts of one error.
struct Diag {
    /// The `error: <headline>` sentence.
    headline: String,
    /// An optional short annotation printed next to the caret.
    label: Option<String>,
    /// `help:` lines (actionable suggestions).
    helps: Vec<String>,
    /// `note:` lines (explanatory context).
    notes: Vec<String>,
}

/// ANSI color codes, or empty strings when color is disabled.
struct Palette {
    err: &'static str,
    warn: &'static str,
    gutter: &'static str,
    help: &'static str,
    note: &'static str,
    reset: &'static str,
}

impl Palette {
    fn new(color: bool) -> Self {
        if color {
            Palette {
                err: "\x1b[1;31m",
                warn: "\x1b[1;33m",
                gutter: "\x1b[36m",
                help: "\x1b[1;32m",
                note: "\x1b[1;36m",
                reset: "\x1b[0m",
            }
        } else {
            Palette {
                err: "",
                warn: "",
                gutter: "",
                help: "",
                note: "",
                reset: "",
            }
        }
    }
}

/// Whether colored output suits stderr: it is a terminal and `NO_COLOR` is
/// unset (see https://no-color.org).
fn color_for_stderr() -> bool {
    use std::io::IsTerminal;
    std::env::var_os("NO_COLOR").is_none() && std::io::stderr().is_terminal()
}

/// The friendly headline, caret label, and notes for a type error. The
/// common cases get hand-written wording; the rest fall back to the
/// variant's own `Display`.
fn type_diagnostic(te: &TypeError) -> (String, Option<String>, Vec<String>) {
    match te {
        TypeError::TypeMismatch { expected, actual } => {
            let scalar = |t: &str| matches!(t, "int" | "float" | "str" | "bool" | "char");
            let notes = if scalar(expected) && scalar(actual) {
                vec!["Raven has no implicit conversions; convert explicitly".into()]
            } else {
                Vec::new()
            };
            (
                format!("this should be `{}`, but it's `{}`", expected, actual),
                Some(format!("this is `{}`", actual)),
                notes,
            )
        }
        TypeError::UnknownType(name) => (
            format!("cannot find the type `{}` in scope", name),
            Some("not a type in scope".into()),
            vec!["the built-in types are int, float, bool, str and char".into()],
        ),
        TypeError::UndefinedMethod {
            receiver_ty,
            method,
        } => (
            format!("`{}` has no method `{}`", receiver_ty, method),
            Some("no such method".into()),
            Vec::new(),
        ),
        TypeError::UndefinedField { struct_name, field } => (
            format!("`{}` has no field `{}`", struct_name, field),
            Some("no such field".into()),
            Vec::new(),
        ),
        TypeError::WrongArity {
            func,
            expected,
            actual,
        } => (
            format!(
                "`{}` takes {} argument{}, but got {}",
                func,
                expected,
                if *expected == 1 { "" } else { "s" },
                actual
            ),
            Some(format!("called with {} here", actual)),
            Vec::new(),
        ),
        TypeError::NonExhaustiveMatch { missing } => (
            "this match does not cover every case".into(),
            Some(format!("missing: {}", missing.join(", "))),
            vec!["add the missing arms, or `case _ { ... }` to catch the rest".into()],
        ),
        TypeError::BoundNotSatisfied { ty, trait_name } => (
            format!("`{}` does not implement `{}`", ty, trait_name),
            Some(format!("needs `{}`", trait_name)),
            Vec::new(),
        ),
        TypeError::CannotInferType => (
            "the type here cannot be inferred".into(),
            Some("add a type annotation".into()),
            Vec::new(),
        ),
        TypeError::NotCallable(ty) => (
            format!("`{}` is not a function", ty),
            Some("not callable".into()),
            Vec::new(),
        ),
        TypeError::BinaryOpUnsupported {
            op,
            left,
            right,
            accepts,
        } => {
            // Naming one type reads better than repeating it when both
            // operands agree, which is the common case for a user-defined
            // type: `V + V` should say "not defined for `V`", not
            // "not defined for `V` and `V`".
            let (headline, label) = if left == right {
                (
                    format!("`{}` is not defined for `{}`", op, left),
                    format!("both operands are `{}`", left),
                )
            } else {
                (
                    format!("`{}` is not defined for `{}` and `{}`", op, left, right),
                    format!("`{}` and `{}`", left, right),
                )
            };
            (
                headline,
                Some(label),
                vec![format!("`{}` works on {}", op, accepts)],
            )
        }
        other => (format!("{}", other), None, Vec::new()),
    }
}

impl fmt::Display for RavenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RavenError::Lex(k, s, _) => write!(f, "{}: {}", s, k),
            RavenError::Parse(k, s, _) => write!(f, "{}: {}", s, k),
            RavenError::Resolve(k, s, _) => write!(f, "{}: {}", s, k),
            RavenError::Type(k, s, _) => write!(f, "{}: {}", s, k),
        }
    }
}

/// Closest candidate by edit distance, for "did you mean" hints.
pub fn closest_match<'a, I>(name: &str, candidates: I) -> Option<&'a str>
where
    I: IntoIterator<Item = &'a str>,
{
    let limit = (name.chars().count() / 3).max(1);
    let lower = name.to_lowercase();
    candidates
        .into_iter()
        .filter(|c| *c != name)
        .map(|c| (edit_distance(&lower, &c.to_lowercase()), c))
        .filter(|(d, _)| *d <= limit)
        .min_by_key(|(d, c)| (*d, *c))
        .map(|(_, c)| c)
}

/// Edit distance where swapping two adjacent characters counts as one edit.
fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut d = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, row) in d.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in d[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (d[i - 1][j] + 1)
                .min(d[i][j - 1] + 1)
                .min(d[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(d[i - 2][j - 2] + 1);
            }
            d[i][j] = best;
        }
    }
    d[a.len()][b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn file() -> Arc<PathBuf> {
        Arc::new(PathBuf::from("test.rv"))
    }

    #[test]
    fn unexpected_char_renders_pointer() {
        let src = "let x = @\nlet y = 1\n";
        // The `@` is at byte 8, line 1, col 9.
        let span = Span::new(file(), 8, 9, 1, 9);
        let err = RavenError::lex(LexError::UnexpectedChar('@'), span);
        let rendered = err.render(src, false);

        // Header has the error text.
        assert!(rendered.contains("unexpected character"));
        // Source line is included.
        assert!(rendered.contains("let x = @"));
        // Caret row is present.
        assert!(rendered.contains('^'));
        // File location is included.
        assert!(rendered.contains("test.rv:1:9"));
    }

    #[test]
    fn hint_is_rendered_when_present() {
        let src = "let x = 0xZ\n";
        let span = Span::new(file(), 8, 11, 1, 9);
        let err = RavenError::lex(LexError::InvalidNumber("0xZ".into()), span)
            .with_hint("hexadecimal literals must contain only 0-9 and a-f");
        let rendered = err.render(src, false);
        assert!(rendered.contains("help:"));
        assert!(rendered.contains("hexadecimal literals"));
    }

    #[test]
    fn display_formats_location_then_kind() {
        let span = Span::new(file(), 0, 1, 3, 5);
        let err = RavenError::lex(LexError::UnterminatedString, span);
        let s = format!("{}", err);
        assert_eq!(s, "test.rv:3:5: unterminated string literal");
    }

    #[test]
    fn parse_error_renders_with_carets_and_hint() {
        let src = "fun add(a int)\n";
        // The bad spot is the missing colon between `a` and `Int`.
        let span = Span::new(file(), 10, 13, 1, 11);
        let err = RavenError::parse(
            ParseError::UnexpectedToken {
                expected: "`:`".into(),
                found: "`int`".into(),
            },
            span,
        )
        .with_hint("parameters need a type annotation: `a: int`");
        let rendered = err.render(src, false);
        assert!(rendered.contains("expected `:`, found `int`"));
        assert!(rendered.contains("fun add(a int)"));
        assert!(rendered.contains('^'));
        assert!(rendered.contains("help:"));
        assert!(rendered.contains("type annotation"));
    }

    #[test]
    fn parse_error_display_formats_location_then_kind() {
        let span = Span::new(file(), 0, 1, 2, 3);
        let err = RavenError::parse(ParseError::ChainedComparison, span);
        let s = format!("{}", err);
        assert_eq!(s, "test.rv:2:3: comparison operators cannot be chained");
    }

    #[test]
    fn resolve_error_renders_with_carets_and_hint() {
        let src = "fun main() { println(\"hi\") }\n";
        // `println` starts at byte 13, col 14.
        let span = Span::new(file(), 13, 20, 1, 14);
        let err = RavenError::resolve(ResolveError::UnresolvedName("println".into()), span)
            .with_hint("did you mean to `from std.io import println`?");
        let rendered = err.render(src, false);
        assert!(rendered.contains("cannot find `println` in scope"));
        assert!(rendered.contains("fun main() { println"));
        assert!(rendered.contains('^'));
        assert!(rendered.contains("help:"));
    }

    #[test]
    fn resolve_error_display_formats_location_then_kind() {
        let span = Span::new(file(), 0, 1, 4, 7);
        let err = RavenError::resolve(ResolveError::SelfOutsideImpl, span);
        let s = format!("{}", err);
        assert_eq!(
            s,
            "test.rv:4:7: `self` or `Self` used outside an `impl` block"
        );
    }

    #[test]
    fn type_error_renders_with_carets_and_hint() {
        let src = "let x: int = 1.5\n";
        // The `1.5` literal sits at byte 13, line 1, col 14.
        let span = Span::new(file(), 13, 16, 1, 14);
        let err = RavenError::ty(
            TypeError::TypeMismatch {
                expected: "int".into(),
                actual: "float".into(),
            },
            span,
        )
        .with_hint("did you mean to call `.to_int()`?");
        let rendered = err.render(src, false);
        assert!(rendered.contains("this should be `int`, but it's `float`"));
        assert!(rendered.contains("let x: int = 1.5"));
        assert!(rendered.contains('^'));
        assert!(rendered.contains("help:"));
    }

    #[test]
    fn type_error_display_formats_location_then_kind() {
        let span = Span::new(file(), 0, 1, 7, 2);
        let err = RavenError::ty(
            TypeError::UndefinedField {
                struct_name: "Point".into(),
                field: "z".into(),
            },
            span,
        );
        let s = format!("{}", err);
        assert_eq!(s, "test.rv:7:2: class `Point` has no field `z`");
    }

    #[test]
    fn rich_format_has_box_pointer_label_and_note() {
        let src = "    let count: int = \"42\"\n";
        // `"42"` starts at col 22.
        let span = Span::new(file(), 21, 25, 1, 22);
        let err = RavenError::ty(
            TypeError::TypeMismatch {
                expected: "int".into(),
                actual: "str".into(),
            },
            span,
        );
        let r = err.render(src, false);
        assert!(r.contains("error: this should be `int`, but it's `str`"));
        assert!(r.contains('\u{250c}')); // box arm ┌
        assert!(r.contains('\u{2502}')); // gutter bar │
        assert!(r.contains("^^^^"));
        assert!(r.contains("this is `str`")); // inline caret label
        assert!(r.contains("note: Raven has no implicit conversions"));
        // No ANSI escapes when color is disabled.
        assert!(!r.contains('\u{1b}'));
    }

    #[test]
    fn render_with_color_emits_ansi() {
        let span = Span::new(file(), 8, 9, 1, 9);
        let err = RavenError::lex(LexError::UnexpectedChar('@'), span);
        let r = err.render("let x = @\n", true);
        assert!(r.contains("\u{1b}[1;31m")); // bold red headline
        assert!(r.contains("\u{1b}[36m")); // cyan gutter
        assert!(r.contains("\u{1b}[0m")); // reset
    }

    #[test]
    fn closest_match_counts_a_swap_as_one_edit() {
        assert_eq!(closest_match("coutn", ["count", "other"]), Some("count"));
        assert_eq!(closest_match("upperr", ["upper", "lower"]), Some("upper"));
        assert_eq!(closest_match("nope1", ["None", "print"]), None);
    }

    #[test]
    fn a_specific_hint_drops_the_conversion_note() {
        let span = Span::new(file(), 0, 1, 1, 1);
        let mismatch = || {
            RavenError::ty(
                TypeError::TypeMismatch {
                    expected: "bool".into(),
                    actual: "int".into(),
                },
                span.clone(),
            )
        };
        let r = mismatch()
            .with_hint("Raven has no truthiness; write `n != 0`")
            .render("n\n", false);
        assert!(!r.contains("implicit conversions"), "{r}");
        let r = mismatch()
            .with_hint("did you mean to call `.to_int()`?")
            .render("n\n", false);
        assert!(r.contains("implicit conversions"), "{r}");
    }

    #[test]
    fn carets_do_not_overrun_the_source_line() {
        // A span covering a multi-line construct must not print more carets
        // than the visible part of the first line.
        let src = "match c {\n  case A { 1 }\n}\n";
        let span = Span::new(file(), 0, 21, 1, 1);
        let err = RavenError::ty(
            TypeError::NonExhaustiveMatch {
                missing: vec!["B".into()],
            },
            span,
        );
        let r = err.render(src, false);
        let caret_line = r.lines().find(|l| l.contains('^')).expect("a caret line");
        let carets = caret_line.chars().filter(|c| *c == '^').count();
        assert!(
            carets <= "match c {".len(),
            "carets overran the line: {carets}"
        );
    }
}
