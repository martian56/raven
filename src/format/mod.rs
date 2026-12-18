//! Canonical source formatter for the Raven grammar.
//!
//! There are no style options. Given any parseable source, the formatter
//! emits a single canonical rendering that re-parses to an equivalent AST
//! and is idempotent: formatting an already-formatted file is a no-op.
//!
//! The pipeline lexes and parses the input, then walks the AST emitting
//! canonical text. Line comments are recovered from the source separately
//! (the lexer drops them) and woven back in by source position.

use std::fmt::Write as _;

use crate::ast::{
    AssignOp, BinaryOp, Block, Const, Decl, DeclKind, ElseBranch, Enum, Expr, ExprKind, Extern,
    ExternFn, File, Function, FunctionBody, GenericParam, Impl, Import, ImportSource, LambdaBody,
    LambdaParam, LetDecl, LiteralPattern, MacroDef, MacroDelim, MatchArm, Param, ParamKind,
    Pattern, PatternKind, Stmt, StmtKind, StrFragment, Struct, StructField, Trait, Type, TypeKind,
    TypePath, UnaryOp, VariantPayload,
};
use crate::lexer::{Lexer, Token, TokenKind};
use crate::parser::parse_syntax as parse;

mod comments;

use comments::Comment;

/// A text that stands in for a newline inside a block string while printing,
/// so re-indenting a multi-line render does not shift the string's lines. The
/// first `k` whose mark the output does not otherwise contain is used.
fn block_str_newline(k: usize) -> String {
    format!("\u{FDD0}{k}\u{FDD1}")
}

/// The indent width used when no manifest `[fmt].indent_width` applies.
const DEFAULT_INDENT_WIDTH: u32 = 4;

/// A formatting failure. The only way to fail is to be handed source that
/// does not lex or parse: the formatter cannot canonicalize what it cannot
/// understand.
#[derive(Debug)]
pub enum FormatError {
    /// The source failed to lex or parse.
    Parse(Box<crate::error::RavenError>),
}

impl FormatError {
    /// The diagnostic rendered against `src` the way `raven check` shows it,
    /// with `path` as the file name.
    pub fn display(&self, path: &std::path::Path, src: &str) -> String {
        match self {
            FormatError::Parse(e) => {
                let mut e = (**e).clone();
                e.set_file(path);
                e.display(src)
            }
        }
    }
}

impl std::fmt::Display for FormatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FormatError::Parse(e) => write!(f, "{}", e),
        }
    }
}

impl std::error::Error for FormatError {}

/// The default line width the formatter wraps at when the manifest does not
/// set `[fmt].wrap_width`. Matches the manifest's own default so `rvpm fmt`
/// behaves the same with or without an explicit setting.
pub const DEFAULT_WRAP_WIDTH: u32 = 100;

/// Format Raven source text into its canonical form.
pub fn format_source(src: &str) -> Result<String, FormatError> {
    format_source_with(src, DEFAULT_INDENT_WIDTH)
}

/// Format `src` using `indent_width` spaces per level and the default wrap
/// width. `rvpm fmt` passes the width from the manifest's `[fmt].indent_width`.
pub fn format_source_with(src: &str, indent_width: u32) -> Result<String, FormatError> {
    format_source_with_opts(src, indent_width, DEFAULT_WRAP_WIDTH)
}

/// Format `src` using `indent_width` spaces per level and wrapping argument
/// lists, collection literals, and function signatures that would otherwise
/// exceed `wrap_width` columns. `rvpm fmt` passes both from the manifest's
/// `[fmt]` section.
pub fn format_source_with_opts(
    src: &str,
    indent_width: u32,
    wrap_width: u32,
) -> Result<String, FormatError> {
    // The lexer drops a leading byte order mark, so spans count from after it.
    let src = src.strip_prefix('\u{feff}').unwrap_or(src);
    let tokens = Lexer::new(src, "<fmt>")
        .tokenize()
        .map_err(|e| FormatError::Parse(Box::new(e)))?;
    // Macro definitions (`macro name { ... }`) and invocations (`name!(...)`)
    // are parsed into dedicated AST nodes here (the formatter parses
    // un-expanded source, unlike the compile pipeline, which expands macros
    // at the token level first) and rendered by `macro_decl` / the
    // `MacroCall` expression arm.
    let file = parse(&tokens).map_err(|e| FormatError::Parse(Box::new(e)))?;
    let comments = comments::scan(src);
    let indent_unit = " ".repeat(indent_width as usize);
    let run = |mark: Option<String>| {
        let mut p = Printer::new(
            src,
            comments.clone(),
            indent_unit.clone(),
            wrap_width as usize,
        );
        p.newline_mark = mark;
        p.file(&file);
        p.finish()
    };
    if !src.contains("\"\"\"") {
        return Ok(run(None));
    }
    // A mark must not occur anywhere else in the output (a comment, or a
    // literal that decodes to it).
    let plain = run(None);
    let mark = (0..)
        .map(block_str_newline)
        .find(|m| !plain.contains(m.as_str()))
        .unwrap_or_default();
    Ok(run(Some(mark)))
}

/// Accumulates the canonical output and tracks indentation, the current
/// source line, and the pending comment cursor.
struct Printer<'a> {
    out: String,
    indent: usize,
    /// The string emitted for one indent level (`indent_width` spaces).
    indent_unit: String,
    src: &'a str,
    /// Byte offset of the start of each source line.
    line_starts: Vec<usize>,
    comments: Vec<Comment>,
    /// Index of the next comment not yet emitted.
    next_comment: usize,
    /// The column an argument list, collection literal, or function signature
    /// is wrapped at when its single-line form would overflow.
    wrap_width: usize,
    /// What block string newlines print as until `finish`, if anything.
    newline_mark: Option<String>,
}

/// A type as `raven fmt` would print it.
pub fn type_text(t: &Type) -> String {
    render_type(t)
}

/// One expression on one line, as `raven fmt` would print it.
pub fn expr_text(e: &Expr) -> String {
    Printer::new("", Vec::new(), "    ".to_string(), usize::MAX).render_expr(e)
}

impl<'a> Printer<'a> {
    fn new(src: &'a str, comments: Vec<Comment>, indent_unit: String, wrap_width: usize) -> Self {
        let line_starts = std::iter::once(0)
            .chain(src.match_indices('\n').map(|(i, _)| i + 1))
            .collect();
        Printer {
            out: String::new(),
            indent: 0,
            indent_unit,
            src,
            line_starts,
            comments,
            next_comment: 0,
            wrap_width,
            newline_mark: None,
        }
    }

    /// The literal exactly as written, so escapes such as `\u{200b}` keep
    /// their spelling, when the source span is a one-line `"..."` literal
    /// that still decodes to `value`.
    fn source_string_lit(&self, e: &Expr, value: &str) -> Option<String> {
        let text = self.src.get(e.span.start..e.span.end)?;
        if text.len() < 2
            || !text.starts_with('"')
            || !text.ends_with('"')
            || text.starts_with("\"\"\"")
            || text.contains('\n')
        {
            return None;
        }
        let tokens = Lexer::new(text, "<fmt>").tokenize().ok()?;
        match tokens.first().map(|t| &t.kind) {
            Some(TokenKind::StringLit(v))
                if v.replace(crate::lexer::ESCAPED_DOLLAR_SENTINEL, "") == value =>
            {
                Some(text.to_string())
            }
            _ => None,
        }
    }

    /// The source text from byte `at` on, or "" past the end.
    fn src_at(&self, at: usize) -> &str {
        self.src.get(at..).unwrap_or("")
    }

    /// Whether the attributes above a class include `@dataclass`, which
    /// parses to nothing.
    fn written_dataclass(&self, s: &crate::ast::Struct) -> bool {
        let before = self.src.get(..s.name_span.start).unwrap_or("");
        before
            .lines()
            .rev()
            .skip(1)
            .map(str::trim)
            .take_while(|l| l.starts_with('@'))
            .any(|l| l == "@dataclass")
    }

    /// The source from `span` on. A `${...}` fragment is parsed on its own,
    /// so its spans count from the fragment's start, recorded in its file
    /// name as `<interp:start:index>`.
    fn src_from(&self, span: &crate::span::Span) -> &str {
        let file = span.file.to_string_lossy();
        let base: usize = file
            .split("<interp:")
            .skip(1)
            .filter_map(|rest| rest.split(':').next()?.parse::<usize>().ok())
            .sum();
        self.src_at(base + span.start)
    }

    /// Whether a tuple or list pattern at `span` was written without its
    /// brackets, as in `let a, b = ...` and `for i, x in ...`. In
    /// `for (a, b), c in` the bracket belongs to the first element. A
    /// fragment's start can be off by the escapes before it, so the source
    /// must also begin with the first element for the brackets to go.
    fn bare_pattern(&self, p: &Pattern) -> bool {
        let (first, count) = match &p.kind {
            PatternKind::Tuple {
                name: None,
                elements,
            } => (elements.first(), elements.len()),
            PatternKind::List {
                prefix,
                rest,
                suffix,
            } => (
                prefix.first().or(rest.as_deref()),
                prefix.len() + suffix.len() + usize::from(rest.is_some()),
            ),
            _ => return false,
        };
        let Some(first) = first.filter(|_| count > 1) else {
            return false;
        };
        if first.span.start == p.span.start {
            return true;
        }
        let src = self.src_from(&p.span);
        let head = render_pattern(first);
        !src.starts_with(['(', '['])
            && (src.starts_with('*') || head.chars().next().is_some_and(|c| src.starts_with(c)))
    }

    /// A pattern, without its outer brackets when the source left them out.
    fn render_pattern_as_written(&self, p: &Pattern) -> String {
        let text = render_pattern(p);
        if self.bare_pattern(p) {
            text[1..text.len() - 1].to_string()
        } else {
            text
        }
    }

    /// A tuple written without parentheses (`return a, b`, `a, b = b, a`).
    fn bare_tuple(&self, e: &Expr) -> bool {
        matches!(&e.kind, ExprKind::Tuple(items) if items.len() > 1)
            && !self.src_at(e.span.start).starts_with('(')
    }

    /// An expression in a statement position where a bare tuple keeps its
    /// spelling.
    fn render_stmt_value(&mut self, e: &Expr, col: usize) -> String {
        if self.bare_tuple(e) {
            if let ExprKind::Tuple(items) = &e.kind {
                let abs = self.indent * self.iw() + col;
                let saved = self.next_comment;
                let flat = self.expr_list_at(items, abs, 0).join(", ");
                if self.fits(abs, &flat) {
                    return flat;
                }
                self.next_comment = saved;
            }
        }
        self.render_expr_col(e, col)
    }

    /// A number literal as written (`0xff`, `1_000`, `1e300`), when the
    /// source span holds exactly one literal token that `same` accepts.
    fn source_number_lit(&self, e: &Expr, same: impl Fn(&TokenKind) -> bool) -> Option<String> {
        if e.span.copy_id() != 0 {
            return None;
        }
        let text = self.src.get(e.span.start..e.span.end)?;
        if !text.starts_with(|c: char| c.is_ascii_digit()) {
            return None;
        }
        let tokens = Lexer::new(text, "<fmt>").tokenize().ok()?;
        match tokens.as_slice() {
            [t, eof] if same(&t.kind) && matches!(eof.kind, TokenKind::Eof) => {
                Some(text.to_string())
            }
            _ => None,
        }
    }

    /// Whether the source of a multi-line list ends its items with a comma.
    fn magic_trailing_comma(&self, items: &[Expr], span: &crate::span::Span) -> bool {
        let Some(last) = items.last() else {
            return false;
        };
        if last.span.copy_id() != 0 || span.copy_id() != 0 || last.span.end > span.end {
            return false;
        }
        let whole = self.src.get(span.start..span.end).unwrap_or("");
        let tail = self.src.get(last.span.end..span.end).unwrap_or("");
        whole.contains('\n') && tail.trim_start().starts_with(',')
    }

    /// The number of spaces in one indent level.
    fn iw(&self) -> usize {
        self.indent_unit.len()
    }

    /// The absolute output column at which a continuation line indented to
    /// level `base` (relative to the statement) begins.
    fn cont_col(&self, base: usize) -> usize {
        (self.indent + base) * self.iw()
    }

    fn finish(mut self) -> String {
        self.emit_comments_before(usize::MAX);
        if let Some(mark) = &self.newline_mark {
            self.out = self.out.replace(mark.as_str(), "\n");
        }
        // Collapse trailing blank lines, ensure exactly one final newline.
        while self.out.ends_with('\n') {
            self.out.pop();
        }
        // Strip trailing whitespace on the last line too.
        while self.out.ends_with(' ') || self.out.ends_with('\t') {
            self.out.pop();
        }
        if !self.out.is_empty() {
            self.out.push('\n');
        }
        self.out
    }

    // ----- low level emit -----

    fn line(&mut self, text: &str) {
        if text.is_empty() {
            self.out.push('\n');
            return;
        }
        for _ in 0..self.indent {
            self.out.push_str(&self.indent_unit);
        }
        self.out.push_str(text);
        self.out.push('\n');
    }

    fn blank(&mut self) {
        // Collapse consecutive blanks: only emit if the last char is a
        // single newline (not already a blank line) and output is non-empty.
        if self.out.is_empty() {
            return;
        }
        if self.out.ends_with("\n\n") {
            return;
        }
        if self.out.ends_with('\n') {
            self.out.push('\n');
        }
    }

    fn line_of(&self, byte: usize) -> usize {
        self.line_starts.partition_point(|&s| s <= byte) - 1
    }

    // ----- comment weaving -----

    /// Emit every pending comment that starts before `byte` into the output
    /// at the current indent.
    fn emit_comments_before(&mut self, byte: usize) {
        let mut out = std::mem::take(&mut self.out);
        self.weave_comments(&mut out, byte, self.indent);
        self.out = out;
    }

    /// Append every pending comment that starts before `byte` to `s`. Own-line
    /// comments get their own line at `level`. A comment that followed code
    /// (after a `{`, say) goes back on the end of the last line, so it is never
    /// left behind to drift to the end of the file.
    fn weave_comments(&mut self, s: &mut String, byte: usize, level: usize) {
        while let Some(c) = self.comments.get(self.next_comment) {
            if c.start >= byte {
                break;
            }
            let text = c.text.clone();
            let own_line = c.own_line;
            self.next_comment += 1;
            if !own_line && append_to_last_line(s, &text) {
                continue;
            }
            self.push_indent(s, level);
            s.push_str(&text);
            s.push('\n');
        }
    }

    /// Take the comments that follow code on source `line` (the line the item
    /// just emitted ends on), joined, without emitting a newline first.
    fn take_trailing_comment(&mut self, line: usize) -> Option<String> {
        self.take_joined(|p, c| !c.code_after && p.line_of(c.start) == line)
    }

    /// Take the comments before `limit` that follow code, such as one after
    /// the `{` that opens a block.
    fn take_inline_before(&mut self, limit: usize) -> Option<String> {
        self.take_joined(|_, c| c.start < limit)
    }

    /// Take consecutive pending comments that follow code and satisfy `want`,
    /// joined on one line. Stops after a `//` comment, which runs to the end
    /// of its line.
    fn take_joined(&mut self, want: impl Fn(&Self, &Comment) -> bool) -> Option<String> {
        let mut taken: Option<String> = None;
        while let Some(c) = self.comments.get(self.next_comment) {
            if c.own_line || !want(self, c) {
                break;
            }
            let line_comment = c.text.starts_with("//");
            match &mut taken {
                Some(t) => {
                    t.push(' ');
                    t.push_str(&c.text);
                }
                None => taken = Some(c.text.clone()),
            }
            self.next_comment += 1;
            if line_comment {
                break;
            }
        }
        taken
    }

    // ----- top level -----

    fn file(&mut self, file: &File) {
        // Source line of the last thing emitted (item end or comment line),
        // used to decide blank-line separation. The canonical rule preserves
        // a single blank between top level entities when the source had a
        // gap, and collapses larger gaps to one.
        let mut prev_end_line: Option<usize> = None;
        for item in &file.items {
            // Emit any own-line comments that precede this item, each with a
            // gap-preserving blank, then the item itself.
            prev_end_line = self.emit_toplevel_comments(item.span.start, prev_end_line);
            // A struct/enum's `@derive`/`@repr` attributes are emitted by
            // `decl()` but are not covered by `item.span`, so the source lines
            // they occupy are discounted here. Otherwise a doc comment sitting
            // directly above `@derive` would be split from its item by a
            // spurious blank line.
            let dataclass = matches!(&item.kind, DeclKind::Struct(s) if self.written_dataclass(s));
            let attr_lines = leading_attr_lines(&item.kind) + usize::from(dataclass);
            self.maybe_blank(prev_end_line.map(|p| p + attr_lines), item.span.start);
            let trailing = self.decl(item);
            if let Some(t) = trailing {
                self.attach_trailing(&t);
            }
            prev_end_line = Some(self.line_of(item.span.end));
        }
        // Trailing own-line comments after the last item.
        self.emit_toplevel_comments(usize::MAX, prev_end_line);
    }

    /// Emit own-line comments before `byte` at the current indent, inserting
    /// a single blank line whenever the source had a gap before a comment.
    /// Returns the updated `prev_end_line`.
    fn emit_toplevel_comments(
        &mut self,
        byte: usize,
        mut prev_end_line: Option<usize>,
    ) -> Option<usize> {
        while let Some(c) = self.comments.get(self.next_comment) {
            if c.start >= byte {
                break;
            }
            let (c_start, c_end) = (c.start, c.end);
            let text = c.text.clone();
            let own_line = c.own_line;
            self.next_comment += 1;
            if !own_line && append_to_last_line(&mut self.out, &text) {
                continue;
            }
            self.maybe_blank(prev_end_line, c_start);
            self.line(&text);
            prev_end_line = Some(self.line_of(c_end));
        }
        prev_end_line
    }

    fn attach_trailing(&mut self, comment: &str) {
        // Replace the trailing newline with " // ...".
        if self.out.ends_with('\n') {
            self.out.pop();
        }
        self.out.push(' ');
        self.out.push_str(comment);
        self.out.push('\n');
    }
}

// ----- declarations -----

impl Printer<'_> {
    /// Emit a declaration. Returns a trailing comment to attach on the same
    /// line, if one was found.
    fn decl(&mut self, decl: &Decl) -> Option<String> {
        match &decl.kind {
            DeclKind::Macro(m) => self.macro_decl(m),
            DeclKind::Stmt(s) => {
                self.stmt(s);
                None
            }
            DeclKind::MacroCall(m) => {
                let (open, close) = macro_delim_chars(m.delim);
                let text = format!(
                    "{}!{}{}{}",
                    m.name,
                    open,
                    self.render_macro_tokens(&m.tokens),
                    close
                );
                self.line(&text);
                self.take_trailing_comment(self.line_of(decl.span.end))
            }
            DeclKind::Function(f) => self.function(f, ""),
            DeclKind::Struct(s) => self.struct_decl(s),
            DeclKind::Trait(t) => self.trait_decl(t),
            DeclKind::Impl(i) => self.impl_decl(i),
            DeclKind::Enum(e) => self.enum_decl(e),
            DeclKind::Extern(e) => self.extern_decl(e),
            DeclKind::Import(im) => self.import_decl(im),
            DeclKind::Const(c) => self.const_decl(c),
            DeclKind::Let(l) => self.let_decl(l),
        }
    }

    /// Emit a `macro name { (matcher) => { template } ... }` definition. One
    /// rule renders on a single line; several rules each get their own
    /// indented line. The matcher and template token runs are rendered with
    /// canonical spacing.
    fn macro_decl(&mut self, m: &MacroDef) -> Option<String> {
        let rules = split_macro_rules(&m.body);
        if rules.is_empty() {
            // The body did not match the expected rule shape; render its
            // tokens inline so the output still round-trips and re-parses.
            let body = self.render_macro_tokens(&m.body);
            self.line(&format!("macro {} {{ {} }}", m.name, body));
        } else if rules.len() == 1 {
            let mt = self.render_macro_tokens(&rules[0].0);
            let tp = self.render_macro_tokens(&rules[0].1);
            self.line(&format!("macro {} {{ ({}) => {{ {} }} }}", m.name, mt, tp));
        } else {
            self.line(&format!("macro {} {{", m.name));
            self.indent += 1;
            for (matcher, template) in &rules {
                let mt = self.render_macro_tokens(matcher);
                let tp = self.render_macro_tokens(template);
                self.line(&format!("({}) => {{ {} }}", mt, tp));
            }
            self.indent -= 1;
            self.line("}");
        }
        self.take_trailing_comment(self.line_of(m.span.end))
    }

    /// The exact source text of a token.
    fn tok_src(&self, t: &Token) -> String {
        if t.span.file.to_string_lossy() == "<fmt>" {
            return self
                .src
                .get(t.span.start..t.span.end)
                .unwrap_or("")
                .to_string();
        }
        match &t.kind {
            TokenKind::Identifier(n) => n.clone(),
            TokenKind::IntLit(n) => n.to_string(),
            TokenKind::FloatLit(v) => render_float(*v),
            TokenKind::StringLit(v) => render_string_lit(v),
            TokenKind::CharLit(c) => format!("'{}'", render_char(*c)),
            other => {
                let d = crate::parser::describe_token(other);
                d.trim_matches('`').to_string()
            }
        }
    }

    /// Render a macro matcher, template, or call-argument token run with
    /// canonical spacing. Metavariables (`$x`, `$x:expr`) and the repetition
    /// sigil `$(` are kept tight; other tokens use expression-like spacing.
    /// Layout tokens (newlines) are dropped. The result re-lexes to the same
    /// tokens, so formatting is idempotent.
    fn render_macro_tokens(&self, raw: &[Token]) -> String {
        let toks: Vec<&Token> = raw
            .iter()
            .filter(|t| !matches!(t.kind, TokenKind::Newline | TokenKind::Eof))
            .collect();
        let mut out = String::new();
        let mut prev: Option<TokenKind> = None;
        let mut i = 0;
        while i < toks.len() {
            let t = toks[i];
            if matches!(t.kind, TokenKind::Dollar) {
                if let Some(p) = &prev {
                    if macro_space_before(p, &TokenKind::Dollar) {
                        out.push(' ');
                    }
                }
                out.push('$');
                i += 1;
                // `$(` repetition group: keep the bracket tight.
                if i < toks.len() && matches!(toks[i].kind, TokenKind::LParen) {
                    out.push('(');
                    prev = Some(TokenKind::LParen);
                    i += 1;
                    continue;
                }
                // `$name`, optionally with a `:fragment` annotation.
                if i < toks.len() {
                    if let TokenKind::Identifier(_) = toks[i].kind {
                        out.push_str(&self.tok_src(toks[i]));
                        i += 1;
                        if i + 1 < toks.len()
                            && matches!(toks[i].kind, TokenKind::Colon)
                            && matches!(toks[i + 1].kind, TokenKind::Identifier(_))
                        {
                            out.push(':');
                            out.push_str(&self.tok_src(toks[i + 1]));
                            i += 2;
                        }
                        // A metavariable behaves like an atom for spacing.
                        prev = Some(TokenKind::Identifier(String::new()));
                        continue;
                    }
                }
                prev = Some(TokenKind::Dollar);
                continue;
            }
            if let Some(p) = &prev {
                if macro_space_before(p, &t.kind) {
                    out.push(' ');
                }
            }
            out.push_str(&self.tok_src(t));
            prev = Some(t.kind.clone());
            i += 1;
        }
        out
    }

    fn function(&mut self, f: &Function, prefix: &str) -> Option<String> {
        let ret_suffix = match &f.ret {
            Some(ret) => format!(" -> {}", render_type(ret)),
            None => String::new(),
        };
        // The single-line signature, and the marker that would follow it on the
        // same line (a body brace or `=`), to size the wrap decision.
        let (keyword, shown) = match (
            f.name.strip_prefix("__getter_"),
            f.name.strip_prefix("__setter_"),
        ) {
            (Some(n), _) => ("get", n),
            (_, Some(n)) => ("set", n),
            _ => ("fun", f.name.as_str()),
        };
        // `@property` and `@name.setter` stay decorators when written so.
        let keyword = if keyword != "fun" && self.src_at(f.span.start).starts_with('@') {
            if keyword == "get" {
                self.line(&format!("{prefix}@property"));
            } else {
                self.line(&format!("{prefix}@{shown}.setter"));
            }
            "fun"
        } else {
            if self.src_at(f.span.start).starts_with("@staticmethod") {
                self.line(&format!("{prefix}@staticmethod"));
            }
            keyword
        };
        let open = format!(
            "{}{keyword} {}{}(",
            prefix,
            shown,
            render_generics(&f.generics)
        );
        let mut params_text: Vec<String> = f.params.iter().map(|p| self.param_text(p)).collect();
        if let Some(i) = bare_star_at(&f.params) {
            params_text.insert(i, "*".into());
        }
        let single = format!("{}{}){}", open, params_text.join(", "), ret_suffix);
        let body_marker = match &f.body {
            FunctionBody::Block(b)
                if b.stmts.is_empty() && b.trailing.is_none() && !self.has_comment_in(&b.span) =>
            {
                " {}"
            }
            FunctionBody::Block(_) => " {",
            FunctionBody::Expr(_) => " =",
            FunctionBody::None | FunctionBody::Implicit(_) => "",
        };
        let col0 = self.indent * self.iw();
        let wrap = f.params.len() > 1
            && col0 + single.chars().count() + body_marker.len() > self.wrap_width;

        // `head` is the signature up to (and including) the closing `)` and the
        // return type. When wrapping, the open line and parameters are emitted
        // here and `head` carries only the closing line.
        let mut head = if wrap {
            self.line(&open);
            self.indent += 1;
            for p in &params_text {
                self.line(&format!("{},", p));
            }
            self.indent -= 1;
            format!("){}", ret_suffix)
        } else {
            single
        };

        match &f.body {
            FunctionBody::None | FunctionBody::Implicit(_) => {
                self.line(&head);
                let line = self.line_of(f.span.end);
                self.take_trailing_comment(line)
            }
            FunctionBody::Expr(e) => {
                let ecol = self.indent * self.iw() + head.chars().count() + " = ".len();
                let body = self.expr_at(e, 0, ecol);
                head.push_str(" = ");
                head.push_str(&body);
                self.emit_multiline(&head);
                let line = self.line_of(f.span.end);
                self.take_trailing_comment(line)
            }
            FunctionBody::Block(b) => {
                if b.stmts.is_empty() && b.trailing.is_none() && !self.has_comment_in(&b.span) {
                    head.push_str(" {}");
                    self.line(&head);
                    let line = self.line_of(f.span.end);
                    return self.take_trailing_comment(line);
                }
                head.push_str(" {");
                self.line(&head);
                self.block_body(b);
                self.line("}");
                None
            }
        }
    }

    fn param_text(&mut self, p: &Param) -> String {
        let base = render_param(p);
        match &p.default {
            Some(d) => {
                let v = self.render_expr_col(d, base.chars().count() + 3);
                format!("{base} = {v}")
            }
            None => base,
        }
    }

    fn struct_decl(&mut self, s: &Struct) -> Option<String> {
        if self.written_dataclass(s) {
            self.line("@dataclass");
        }
        if s.repr_c {
            self.line("@repr(C)");
        }
        if !s.derives.is_empty() {
            self.line(&format!("@derive({})", s.derives.join(", ")));
        }
        let mut head = String::from("class ");
        head.push_str(&s.name);
        head.push_str(&render_generics(&s.generics));
        if !s.implements.is_empty() {
            let traits: Vec<String> = s.implements.iter().map(render_named_path).collect();
            head.push_str(": ");
            head.push_str(&traits.join(", "));
        }
        if s.fields.is_empty()
            && s.methods.is_empty()
            && s.consts.is_empty()
            && s.nested.is_empty()
            && !self.has_comment_in(&s.span)
        {
            head.push_str(" {}");
            self.line(&head);
            return None;
        }
        head.push_str(" {");
        self.line(&head);
        self.indent += 1;
        if !s.nested.is_empty() {
            self.class_members_in_order(s);
            self.close_body(s.span.end);
            return None;
        }
        for c in &s.consts {
            self.class_const_line(c);
        }
        if !s.consts.is_empty() && !s.fields.is_empty() {
            self.blank();
        }
        for field in &s.fields {
            self.struct_field_line(field);
        }
        for (i, m) in s.methods.iter().enumerate() {
            if i > 0 || !s.fields.is_empty() || !s.consts.is_empty() {
                self.blank();
            }
            self.emit_comments_before(m.span.start);
            if let Some(tr) = self.function(m, "") {
                self.attach_trailing(&tr);
            }
        }
        self.close_body(s.span.end);
        None
    }

    fn class_const_line(&mut self, c: &crate::ast::ClassConst) {
        self.emit_comments_before(c.span.start);
        let mut text = match &c.ty {
            Some(t) => format!("let {}: {}", c.name, render_type(t)),
            None => c.name.clone(),
        };
        let v = self.render_expr_col(&c.value, text.chars().count() + 3);
        text.push_str(" = ");
        text.push_str(&v);
        self.line(&text);
        if let Some(t) = self.take_trailing_comment(self.line_of(c.span.end)) {
            self.attach_trailing(&t);
        }
    }

    /// A class body with nested types keeps its members in source order, so
    /// each comment stays with the member it is written in.
    fn class_members_in_order(&mut self, s: &Struct) {
        enum Member<'a> {
            Const(&'a crate::ast::ClassConst),
            Field(&'a StructField),
            Nested(&'a Decl),
            Method(&'a Function),
        }
        let mut members: Vec<(usize, Member<'_>)> = Vec::new();
        members.extend(s.consts.iter().map(|c| (c.span.start, Member::Const(c))));
        members.extend(s.fields.iter().map(|f| (f.span.start, Member::Field(f))));
        members.extend(s.nested.iter().map(|d| (d.span.start, Member::Nested(d))));
        members.extend(s.methods.iter().map(|m| (m.span.start, Member::Method(m))));
        members.sort_by_key(|(start, _)| *start);
        let mut prev: Option<u8> = None;
        for (_, m) in &members {
            let kind = match m {
                Member::Const(_) => 0,
                Member::Field(_) => 1,
                Member::Nested(_) | Member::Method(_) => 2,
            };
            if prev.is_some_and(|p| p != kind || kind == 2) {
                self.blank();
            }
            prev = Some(kind);
            match m {
                Member::Const(c) => self.class_const_line(c),
                Member::Field(f) => self.struct_field_line(f),
                Member::Nested(d) => {
                    self.emit_comments_before(d.span.start);
                    if let Some(tr) = self.decl(d) {
                        self.attach_trailing(&tr);
                    }
                }
                Member::Method(f) => {
                    self.emit_comments_before(f.span.start);
                    if let Some(tr) = self.function(f, "") {
                        self.attach_trailing(&tr);
                    }
                }
            }
        }
    }

    fn struct_field_line(&mut self, field: &StructField) {
        self.emit_comments_before(field.span.start);
        let mut text = format!("{}: {}", field.name, render_type(&field.ty));
        if let Some(d) = &field.default {
            let v = self.render_expr_col(d, text.chars().count() + 3);
            text.push_str(" = ");
            text.push_str(&v);
        }
        self.line(&text);
        if let Some(t) = self.take_trailing_comment(self.line_of(field.span.end)) {
            self.attach_trailing(&t);
        }
    }

    fn trait_decl(&mut self, t: &Trait) -> Option<String> {
        let mut head = String::from("trait ");
        head.push_str(&t.name);
        head.push_str(&render_generics(&t.generics));
        if !t.supertraits.is_empty() {
            let supers: Vec<String> = t.supertraits.iter().map(render_named_path).collect();
            head.push_str(": ");
            head.push_str(&supers.join(" + "));
        }
        if t.members.is_empty() && !self.has_comment_in(&t.span) {
            head.push_str(" {}");
            self.line(&head);
            return None;
        }
        head.push_str(" {");
        self.line(&head);
        self.indent += 1;
        for (i, m) in t.members.iter().enumerate() {
            if i > 0 {
                self.blank();
            }
            self.emit_comments_before(m.span.start);
            if let Some(tr) = self.function(m, "") {
                self.attach_trailing(&tr);
            }
        }
        self.close_body(t.span.end);
        None
    }

    fn impl_decl(&mut self, im: &Impl) -> Option<String> {
        let mut head = String::from("impl");
        head.push_str(&render_generics(&im.generics));
        head.push(' ');
        head.push_str(&if im.for_type.is_some() {
            render_named_path(&im.trait_or_type)
        } else {
            render_type_path(&im.trait_or_type)
        });
        if let Some(for_ty) = &im.for_type {
            head.push_str(" for ");
            head.push_str(&render_type_path(for_ty));
        }
        if im.items.is_empty() && !self.has_comment_in(&im.span) {
            head.push_str(" {}");
            self.line(&head);
            return None;
        }
        head.push_str(" {");
        self.line(&head);
        self.indent += 1;
        for (i, m) in im.items.iter().enumerate() {
            if i > 0 {
                self.blank();
            }
            self.emit_comments_before(m.span.start);
            if let Some(tr) = self.function(m, "") {
                self.attach_trailing(&tr);
            }
        }
        self.close_body(im.span.end);
        None
    }

    fn enum_decl(&mut self, e: &Enum) -> Option<String> {
        if !e.derives.is_empty() {
            self.line(&format!("@derive({})", e.derives.join(", ")));
        }
        let mut head = String::from("enum ");
        head.push_str(&e.name);
        head.push_str(&render_generics(&e.generics));
        if e.variants.is_empty() && e.methods.is_empty() && !self.has_comment_in(&e.span) {
            head.push_str(" {}");
            self.line(&head);
            return None;
        }
        head.push_str(" {");
        self.line(&head);
        self.indent += 1;
        for v in &e.variants {
            self.emit_comments_before(v.span.start);
            let mut text = v.name.clone();
            match &v.payload {
                VariantPayload::Unit => {}
                VariantPayload::Tuple(tys) => {
                    text.push('(');
                    let parts: Vec<String> = tys.iter().map(render_type).collect();
                    text.push_str(&parts.join(", "));
                    text.push(')');
                }
                VariantPayload::Struct(fields) => {
                    text.push('(');
                    let parts: Vec<String> = fields
                        .iter()
                        .map(|f| format!("{}: {}", f.name, render_type(&f.ty)))
                        .collect();
                    text.push_str(&parts.join(", "));
                    text.push(')');
                }
            }
            text.push(',');
            self.line(&text);
            if let Some(t) = self.take_trailing_comment(self.line_of(v.span.end)) {
                self.attach_trailing(&t);
            }
        }
        for m in &e.methods {
            self.blank();
            self.emit_comments_before(m.span.start);
            if let Some(tr) = self.function(m, "") {
                self.attach_trailing(&tr);
            }
        }
        self.close_body(e.span.end);
        None
    }

    fn extern_decl(&mut self, e: &Extern) -> Option<String> {
        let head = format!("extern \"{}\" {{", e.abi);
        self.line(&head);
        self.indent += 1;
        for it in &e.items {
            self.emit_comments_before(it.span.start);
            self.extern_fn_line(it);
        }
        self.close_body(e.span.end);
        None
    }

    /// Emit the comments left before `end` inside a braced body, then close it.
    fn close_body(&mut self, end: usize) {
        self.emit_comments_before(end);
        self.indent -= 1;
        self.line("}");
    }

    fn has_comment_in(&self, span: &crate::span::Span) -> bool {
        self.pending_comment_within(span.start, span.end)
    }

    fn extern_fn_line(&mut self, it: &ExternFn) {
        let mut text = String::from("fun ");
        text.push_str(&it.name);
        text.push('(');
        text.push_str(&render_params(&it.params));
        if it.variadic {
            text.push_str(if it.params.is_empty() { "..." } else { ", ..." });
        }
        text.push(')');
        if let Some(ret) = &it.ret {
            text.push_str(" -> ");
            text.push_str(&render_type(ret));
        }
        self.line(&text);
        if let Some(t) = self.take_trailing_comment(self.line_of(it.span.end)) {
            self.attach_trailing(&t);
        }
    }

    fn import_decl(&mut self, im: &Import) -> Option<String> {
        let source = match &im.source {
            ImportSource::Std(parts) => format!("std.{}", parts.join(".")),
            ImportSource::Quoted(s) => render_string_lit(s),
        };
        let text = if im.selectors.is_empty() {
            let mut t = format!("import {source}");
            if let Some(alias) = &im.alias {
                t.push_str(" as ");
                t.push_str(alias);
            }
            t
        } else {
            let sels: Vec<String> = im
                .selectors
                .iter()
                .map(|s| match &s.alias {
                    Some(a) => format!("{} as {}", s.name, a),
                    None => s.name.clone(),
                })
                .collect();
            let one = format!("from {source} import {}", sels.join(", "));
            let commented = self.pending_comment_within(im.span.start, im.span.end);
            if one.chars().count() <= self.wrap_width && !commented {
                one
            } else {
                // One name per line; a comment inside the parentheses stays
                // with the name it follows or precedes.
                let mut t = format!("from {source} import (\n");
                for (i, (sel, text)) in im.selectors.iter().zip(&sels).enumerate() {
                    self.weave_comments(&mut t, sel.start, 1);
                    t.push_str(&self.indent_unit);
                    t.push_str(text);
                    t.push(',');
                    let line = self.line_of(sel.end);
                    // A comment after several names on one line belongs to the last.
                    let next_start = im.selectors.get(i + 1).map_or(usize::MAX, |n| n.start);
                    if let Some(c) = self.comments.get(self.next_comment) {
                        if !c.own_line
                            && c.start < im.span.end
                            && c.start < next_start
                            && self.line_of(c.start) == line
                        {
                            t.push(' ');
                            t.push_str(&c.text.clone());
                            self.next_comment += 1;
                        }
                    }
                    t.push('\n');
                }
                self.weave_comments(&mut t, im.span.end, 1);
                t.push(')');
                t
            }
        };
        self.line(&text);
        self.take_trailing_comment(self.line_of(im.span.end))
    }

    fn const_decl(&mut self, c: &Const) -> Option<String> {
        let prefix = match &c.ty {
            Some(t) => format!("let {}: {} = ", c.name, render_type(t)),
            None => format!("let {} = ", c.name),
        };
        let value = self.render_expr_col(&c.value, prefix.chars().count());
        self.line(&format!("{}{}", prefix, value));
        self.take_trailing_comment(self.line_of(c.span.end))
    }

    fn let_decl(&mut self, l: &LetDecl) -> Option<String> {
        let text = self.render_let(&l.name, &l.ty, &l.init, l.mutable);
        self.line(&text);
        self.take_trailing_comment(self.line_of(l.span.end))
    }

    fn render_let(
        &mut self,
        name: &str,
        ty: &Option<Type>,
        init: &Option<Expr>,
        mutable: bool,
    ) -> String {
        let mut text = String::from(if mutable { "var " } else { "let " });
        text.push_str(name);
        if let Some(t) = ty {
            text.push_str(": ");
            text.push_str(&render_type(t));
        }
        if let Some(e) = init {
            let prefix_len = text.chars().count() + " = ".len();
            let e = self.render_expr_col(e, prefix_len);
            text.push_str(" = ");
            text.push_str(&e);
        }
        text
    }
}

// ----- statements and blocks -----

impl Printer<'_> {
    /// Emit the statements of a block at one deeper indent level. Used for
    /// function, loop, if, while, for bodies.
    fn block_body(&mut self, b: &Block) {
        self.indent += 1;
        self.stmts(b);
        self.indent -= 1;
    }

    fn stmts(&mut self, b: &Block) {
        let mut prev_end_line: Option<usize> = None;
        for (i, s) in b.stmts.iter().enumerate() {
            self.emit_inline_before(s.span.start);
            if i > 0 {
                self.maybe_blank(prev_end_line, s.span.start);
            }
            self.emit_comments_before(s.span.start);
            self.stmt(s);
            prev_end_line = Some(self.line_of(s.span.end));
        }
        if let Some(t) = &b.trailing {
            self.emit_inline_before(t.span.start);
            if !b.stmts.is_empty() {
                self.maybe_blank(prev_end_line, t.span.start);
            }
            self.emit_comments_before(t.span.start);
            let text = self.render_expr(t);
            self.emit_multiline(&text);
            if let Some(c) = self.take_trailing_comment(self.line_of(t.span.end)) {
                self.attach_trailing(&c);
            }
        }
        self.emit_comments_before(b.span.end);
    }

    /// Put comments that followed code before `byte` back on the last line
    /// emitted, ahead of any blank line.
    fn emit_inline_before(&mut self, byte: usize) {
        if let Some(c) = self.take_inline_before(byte) {
            if !append_to_last_line(&mut self.out, &c) {
                self.line(&c);
            }
        }
    }

    /// Emit one blank line when the source separated `prev_end_line` from the
    /// next item by at least one blank line, counting the first own-line
    /// leading comment (if any) as the start of the next item so a comment
    /// glued to its item does not drift across format passes.
    fn maybe_blank(&mut self, prev_end_line: Option<usize>, next_byte: usize) {
        let Some(pe) = prev_end_line else {
            return;
        };
        let anchor = self.leading_anchor_line(next_byte);
        if anchor > pe + 1 {
            self.blank();
        }
    }

    /// Source line of the first own-line comment preceding `byte` (without
    /// consuming it), or the line of `byte` when there is none.
    fn leading_anchor_line(&self, byte: usize) -> usize {
        if let Some(c) = self.comments.get(self.next_comment) {
            if c.start < byte && c.own_line {
                return self.line_of(c.start);
            }
        }
        self.line_of(byte)
    }

    fn stmt(&mut self, s: &Stmt) {
        let end_line = self.line_of(s.span.end);
        match &s.kind {
            StmtKind::Let {
                name,
                ty,
                init,
                mutable,
            } => {
                let text = self.render_let(name, ty, init, *mutable);
                self.emit_multiline(&text);
            }
            StmtKind::Return(e) => {
                let text = match e {
                    Some(e) => format!("return {}", self.render_stmt_value(e, "return ".len())),
                    None => "return".to_string(),
                };
                self.emit_multiline(&text);
            }
            StmtKind::Break(e) => {
                let text = match e {
                    Some(e) => format!("break {}", self.render_expr_col(e, "break ".len())),
                    None => "break".to_string(),
                };
                self.emit_multiline(&text);
            }
            StmtKind::Continue => self.line("continue"),
            StmtKind::Defer(e) => {
                let text = format!("defer {}", self.render_expr_col(e, "defer ".len()));
                self.emit_multiline(&text);
            }
            StmtKind::Raise(e) => {
                let text = format!("raise {}", self.render_expr_col(e, "raise ".len()));
                self.emit_multiline(&text);
            }
            StmtKind::With { items, body } => {
                let mut text = String::from("with ");
                for (i, it) in items.iter().enumerate() {
                    if i > 0 {
                        text.push_str(", ");
                    }
                    let v = self.render_expr_col(&it.value, text.chars().count());
                    text.push_str(&v);
                    if let Some(n) = &it.name {
                        text.push_str(" as ");
                        text.push_str(n);
                    }
                }
                text.push(' ');
                text.push_str(&self.render_block(body, 0));
                self.emit_multiline(&text);
            }
            StmtKind::Try {
                body,
                handlers,
                finally,
            } => {
                let mut text = format!("try {}", self.render_block(body, 0));
                for h in handlers {
                    text.push_str(" except ");
                    match (&h.kind, &h.pattern.kind) {
                        (Some(k), PatternKind::Ident(n)) if n.starts_with("__except$") => {
                            text.push_str(&format!("{k:?}"));
                        }
                        (Some(k), PatternKind::Ident(n)) => {
                            text.push_str(&format!("{k:?} as {n}"));
                        }
                        (None, PatternKind::Wildcard) if h.guard.is_none() => {
                            text.truncate(text.len() - 1)
                        }
                        _ => text.push_str(&render_pattern(&h.pattern)),
                    }
                    if h.kind.is_none() {
                        if let Some(g) = &h.guard {
                            text.push_str(" if ");
                            let g = self.render_expr_col(g, text.chars().count());
                            text.push_str(&g);
                        }
                    }
                    text.push(' ');
                    text.push_str(&self.render_block(&h.body, 0));
                }
                if let Some(f) = finally {
                    text.push_str(" finally ");
                    text.push_str(&self.render_block(f, 0));
                }
                self.emit_multiline(&text);
            }
            StmtKind::Yield(e) => {
                let (lead, e) = match &e.kind {
                    ExprKind::NamedArg { name, value } if name == "from" => {
                        ("yield from ", &**value)
                    }
                    _ => ("yield ", e),
                };
                let text = format!("{lead}{}", self.render_expr_col(e, lead.len()));
                self.emit_multiline(&text);
            }
            StmtKind::Spawn(e) => {
                let inner = match &e.kind {
                    ExprKind::Paren(inner) => inner.as_ref(),
                    _ => e,
                };
                let text = match &inner.kind {
                    ExprKind::Lambda {
                        params,
                        body: LambdaBody::Block(b),
                        ..
                    } if params.is_empty() => format!("spawn {}", self.render_block(b, 0)),
                    ExprKind::Call { .. } | ExprKind::MethodCall { .. }
                        if std::ptr::eq(inner, e) =>
                    {
                        format!("spawn {}", self.render_expr_col(e, "spawn ".len()))
                    }
                    _ => format!("spawn({})", self.render_expr_col(inner, "spawn(".len())),
                };
                self.emit_multiline(&text);
            }
            StmtKind::Assert { cond, message, .. } => {
                let cond = match &cond.kind {
                    ExprKind::Paren(inner) => inner,
                    _ => cond,
                };
                let c = self.render_expr_col(cond, "assert ".len());
                let text = match message {
                    Some(m) => {
                        let m = self.render_expr_col(m, "assert ".len() + c.len() + 2);
                        format!("assert {c}, {m}")
                    }
                    None => format!("assert {c}"),
                };
                self.emit_multiline(&text);
            }
            StmtKind::LetElse {
                pattern,
                init,
                else_block,
                ..
            } => {
                let head = format!("let {} = ", render_pattern(pattern));
                let init = self.render_expr_col(init, head.len());
                let b = self.render_block(else_block, 0);
                self.emit_multiline(&format!("{head}{init} else {b}"));
            }
            StmtKind::LetTuple {
                pattern,
                init,
                mutable,
            } => {
                let kw = if *mutable { "var" } else { "let" };
                let head = format!("{kw} {} = ", self.render_pattern_as_written(pattern));
                let init = self.render_stmt_value(init, head.len());
                self.emit_multiline(&format!("{head}{init}"));
            }
            StmtKind::Assign { target, op, value } => {
                let bare = self.bare_tuple(target);
                let target = self.render_stmt_value(target, 0);
                let op = assign_op(*op);
                let value_col = self.indent * self.iw() + target.chars().count() + op.len() + 2;
                let value = if bare {
                    self.render_stmt_value(value, value_col - self.indent * self.iw())
                } else {
                    self.expr_at(value, 0, value_col)
                };
                let text = format!("{} {} {}", target, op, value);
                self.emit_multiline(&text);
            }
            StmtKind::ChainAssign { targets, value } => {
                let mut text = String::new();
                for t in targets {
                    text.push_str(&self.render_expr_col(t, 0));
                    text.push_str(" = ");
                }
                let value_col = self.indent * self.iw() + text.chars().count();
                text.push_str(&self.expr_at(value, 0, value_col));
                self.emit_multiline(&text);
            }
            StmtKind::Pass => self.line("pass"),
            StmtKind::Fun(f) => {
                if let Some(c) = self.function(f, "") {
                    self.attach_trailing(&c);
                }
            }
            StmtKind::Expr(e) => {
                let text = match &e.kind {
                    ExprKind::If {
                        cond,
                        then_branch,
                        else_branch,
                    } => self.render_if(cond, then_branch, else_branch, 0, 0),
                    _ => self.render_expr(e),
                };
                self.emit_multiline(&text);
            }
        }
        if let Some(c) = self.take_trailing_comment(end_line) {
            self.attach_trailing(&c);
        }
    }

    /// Emit text that may already contain newlines (block-bearing
    /// expressions render with embedded newlines and indentation baked in
    /// by `render_expr`). The first line gets the current indent; following
    /// lines are emitted verbatim because they were produced with absolute
    /// indentation already applied.
    fn emit_multiline(&mut self, text: &str) {
        if !text.contains('\n') {
            self.line(text);
            return;
        }
        // Multi-line renders are produced with their own indentation relative
        // to indent 0; shift every line by the current indent.
        for (i, part) in text.split('\n').enumerate() {
            if i > 0 {
                self.out.push('\n');
            }
            if part.is_empty() {
                continue;
            }
            for _ in 0..self.indent {
                self.out.push_str(&self.indent_unit);
            }
            self.out.push_str(part);
        }
        self.out.push('\n');
    }
}

// ----- expressions -----
//
// Expressions render to a `String`. Block-bearing expressions (if, match,
// while, loop, for, block, lambda-with-block) render multi-line, indented
// relative to column zero; `emit_multiline` shifts them by the enclosing
// indent. Leaf and operator expressions render on one line.

impl Printer<'_> {
    /// Render `e` as a statement-level expression that the caller will place
    /// after `prefix_len` characters on the current line (for example the 7 of
    /// `return `). The starting column folds in the enclosing indent so wrap
    /// decisions measure the real output column.
    fn render_expr_col(&mut self, e: &Expr, prefix_len: usize) -> String {
        let col = self.indent * self.iw() + prefix_len;
        self.expr_at(e, 0, col)
    }

    fn render_expr(&mut self, e: &Expr) -> String {
        self.render_expr_col(e, 0)
    }

    /// Render an expression whose block continuations should be indented at
    /// `base` levels relative to column zero, starting at output column `col`.
    /// Comments inside nested blocks are woven in from the shared cursor as the
    /// block renders. `col` drives line wrapping: an argument list, collection
    /// literal, or signature whose single-line form would push past
    /// `wrap_width` is broken onto multiple lines.
    fn expr_at(&mut self, e: &Expr, base: usize, col: usize) -> String {
        crate::stack::guard(|| self.expr_at_inner(e, base, col))
    }

    fn expr_at_inner(&mut self, e: &Expr, base: usize, col: usize) -> String {
        match &e.kind {
            ExprKind::MethodChoice {
                receiver,
                name,
                generics,
                args,
                ..
            } => {
                let call = Expr {
                    kind: ExprKind::MethodCall {
                        receiver: receiver.clone(),
                        name: name.clone(),
                        generics: generics.clone(),
                        args: args.clone(),
                    },
                    span: e.span.clone(),
                };
                self.expr_at(&call, base, col)
            }
            ExprKind::NamedArg { name, value } if matches!(name.as_str(), ".." | "*" | "**") => {
                format!("{name}{}", self.expr_at(value, base, col + name.len()))
            }
            ExprKind::NamedArg { name, value } => {
                format!(
                    "{name}: {}",
                    self.expr_at(value, base, col + name.len() + 2)
                )
            }
            ExprKind::MacroCall(m) => {
                let (open, close) = macro_delim_chars(m.delim);
                format!(
                    "{}!{}{}{}",
                    m.name,
                    open,
                    self.render_macro_tokens(&m.tokens),
                    close
                )
            }
            ExprKind::Int(n) => self
                .source_number_lit(e, |k| matches!(k, TokenKind::IntLit(m) if m == n))
                .unwrap_or_else(|| n.to_string()),
            ExprKind::Float(v) => self
                .source_number_lit(e, |k| matches!(k, TokenKind::FloatLit(m) if m == v))
                .unwrap_or_else(|| render_float(*v)),
            ExprKind::Bool(b) => b.to_string(),
            ExprKind::Str(s) => self
                .source_string_lit(e, s)
                .unwrap_or_else(|| render_string_lit(s)),
            ExprKind::InterpolatedString(frags) => self.render_interpolated(frags, &e.span),
            ExprKind::BlockStr(s) if self.newline_mark.is_some() => {
                let mark = self.newline_mark.as_deref().unwrap_or("\n");
                format!("\"\"\"{}\"\"\"", s.replace('\n', mark))
            }
            ExprKind::BlockStr(s) => format!("\"\"\"{}\"\"\"", s),
            ExprKind::Char(c) => format!("'{}'", render_char(*c)),
            ExprKind::CStr(s) => format!("c{}", render_string_lit(s)),
            ExprKind::SelfLower => "self".to_string(),
            ExprKind::SelfUpper => "Self".to_string(),
            ExprKind::Ident { name, generics } => {
                let mut s = name.clone();
                if !generics.is_empty() {
                    s.push_str(&render_type_args(generics));
                }
                s
            }
            ExprKind::StructLit {
                name,
                generics,
                fields,
            } if !name.contains('.') => {
                let mut s = name.clone();
                if !generics.is_empty() {
                    s.push_str(&render_type_args(generics));
                }
                let args: Vec<Expr> = fields
                    .iter()
                    .map(|f| Expr {
                        span: f.span.clone(),
                        kind: ExprKind::NamedArg {
                            name: f.name.clone(),
                            value: Box::new(f.value.clone()),
                        },
                    })
                    .collect();
                let open_col = self.after(col, &s);
                let list =
                    self.delimited("(", ")", &args, (e.span.start, e.span.end), base, open_col);
                s.push_str(&list);
                s
            }
            ExprKind::StructLit {
                name,
                generics,
                fields,
            } => {
                let mut s = name.clone();
                if !generics.is_empty() {
                    s.push_str(&render_type_args(generics));
                }
                if fields.is_empty() {
                    s.push_str(" {}");
                    return s;
                }
                // Break when the source already spanned lines, an interior
                // comment must be kept, or the single-line form would overflow.
                let multiline = self.spans_multiple_lines(e.span.start, e.span.end)
                    || self.pending_comment_within(e.span.start, e.span.end)
                    || self.struct_lit_too_wide(fields, col + s.chars().count());
                if multiline {
                    s.push_str(" {\n");
                    for f in fields {
                        self.weave_comments(&mut s, f.span.start, base + 1);
                        for _ in 0..base + 1 {
                            s.push_str(&self.indent_unit);
                        }
                        if is_field_shorthand(&f.name, &f.value) {
                            let _ = write!(s, "{},", f.name);
                        } else {
                            let vcol = self.cont_col(base + 1) + f.name.chars().count() + 2;
                            let value = self.expr_at(&f.value, base + 1, vcol);
                            let _ = write!(s, "{}: {},", f.name, value);
                        }
                        if let Some(t) = self.take_trailing_comment(self.line_of(f.span.end)) {
                            s.push(' ');
                            s.push_str(&t);
                        }
                        s.push('\n');
                    }
                    self.weave_comments(&mut s, e.span.end, base + 1);
                    for _ in 0..base {
                        s.push_str(&self.indent_unit);
                    }
                    s.push('}');
                } else {
                    s.push_str(" { ");
                    let mut parts: Vec<String> = Vec::with_capacity(fields.len());
                    for f in fields {
                        if is_field_shorthand(&f.name, &f.value) {
                            parts.push(f.name.clone());
                        } else {
                            let v = self.field_value(f);
                            parts.push(format!("{}: {}", f.name, v));
                        }
                    }
                    s.push_str(&parts.join(", "));
                    s.push_str(" }");
                }
                s
            }
            // A list written one item per line with a trailing comma stays
            // that way, as Black keeps it.
            ExprKind::Array(items) if self.magic_trailing_comma(items, &e.span) => {
                self.bracketed_multiline("[", "]", items, e.span.end, base)
            }
            ExprKind::Array(items) => {
                self.delimited("[", "]", items, (e.span.start, e.span.end), base, col)
            }
            ExprKind::Tuple(items) => {
                self.delimited("(", ")", items, (e.span.start, e.span.end), base, col)
            }
            ExprKind::SetLit(items) => {
                if items.is_empty() {
                    return "set()".to_string();
                }
                if self.pending_comment_within(e.span.start, e.span.end) {
                    return self.bracketed_multiline("{", "}", items, e.span.end, base);
                }
                let saved = self.next_comment;
                let parts = self.expr_list_at(items, col + 1, base);
                let flat = if parts.len() == 1 {
                    format!("{{{},}}", parts[0])
                } else {
                    format!("{{{}}}", parts.join(", "))
                };
                if self.fits(col, &flat) {
                    return flat;
                }
                self.next_comment = saved;
                self.bracketed_multiline("{", "}", items, e.span.end, base)
            }
            ExprKind::MapLit(pairs) => {
                if pairs.is_empty() {
                    return "{}".to_string();
                }
                if self.pending_comment_within(e.span.start, e.span.end) {
                    return self.map_multiline(pairs, e.span.end, base);
                }
                let saved = self.next_comment;
                let mut c = col + 1;
                let mut parts = Vec::with_capacity(pairs.len());
                for (k, v) in pairs {
                    let kk = self.expr_at(k, base, c);
                    let vcol = self.after(c, &kk) + 2;
                    let vv = self.expr_at(v, base, vcol);
                    let part = format!("{}: {}", kk, vv);
                    c = self.after(c, &part) + 2;
                    parts.push(part);
                }
                let flat = format!("{{{}}}", parts.join(", "));
                if self.fits(col, &flat) {
                    return flat;
                }
                self.next_comment = saved;
                self.map_multiline(pairs, e.span.end, base)
            }
            ExprKind::Paren(inner) => {
                let inner = self.expr_at(inner, base, col + 1);
                format!("({})", inner)
            }
            ExprKind::Cast { value, ty } => {
                let v = self.expr_at(value, base, col);
                format!("{} as {}", v, render_type(ty))
            }
            ExprKind::Comprehension {
                kind,
                key,
                value,
                clauses,
            } => {
                let (open, close) = match kind {
                    crate::ast::CompKind::List => ("[", "]"),
                    crate::ast::CompKind::Gen => ("(", ")"),
                    _ => ("{", "}"),
                };
                let mut out = String::from(open);
                if let Some(k) = key {
                    out.push_str(&self.expr_at(k, base, col));
                    out.push_str(": ");
                }
                out.push_str(&self.expr_at(value, base, col));
                for clause in clauses {
                    match clause {
                        crate::ast::CompClause::For { pattern, iter } => {
                            out.push_str(" for ");
                            out.push_str(&self.render_pattern_as_written(pattern));
                            out.push_str(" in ");
                            out.push_str(&self.expr_at(iter, base, col));
                        }
                        crate::ast::CompClause::If(c) => {
                            out.push_str(" if ");
                            out.push_str(&self.expr_at(c, base, col));
                        }
                    }
                }
                out.push_str(close);
                out
            }
            ExprKind::Block(b) => self.render_block(b, base),
            ExprKind::Unary { op, operand } => {
                let op_s = unary_op(*op);
                let op_s = if op_s == "!" { "not " } else { op_s };
                let operand = self.expr_at(operand, base, col + op_s.len());
                // `- -3` must not print as `--3`, nor `& &x` as `&&x`.
                let sep = if operand.starts_with(op_s) { " " } else { "" };
                format!("{op_s}{sep}{operand}")
            }
            ExprKind::Binary { op, lhs, rhs } => {
                let wraps_not = |x: &Expr| {
                    !matches!(op, BinaryOp::And | BinaryOp::Or)
                        && matches!(
                            x.kind,
                            ExprKind::Unary {
                                op: UnaryOp::Not,
                                ..
                            }
                        )
                };
                let l = self.expr_at(lhs, base, col);
                let l = if wraps_not(lhs) { format!("({l})") } else { l };
                let op_s = match op {
                    BinaryOp::And => "and",
                    BinaryOp::Or => "or",
                    _ => binary_op(*op),
                };
                let rcol = self.after(col, &l) + op_s.len() + 2;
                let r = self.expr_at(rhs, base, rcol);
                let r = if wraps_not(rhs) { format!("({r})") } else { r };
                format!("{} {} {}", l, op_s, r)
            }
            ExprKind::Range {
                start,
                end,
                inclusive,
            } => {
                let sep = if *inclusive { "..=" } else { ".." };
                // The parser fills an omitted bound (`xs[..b]`, `xs[a..]`)
                // with a compiler-made literal; print it omitted again.
                let implied = |e: &Expr, v: i64| {
                    e.span.copy_id() != 0 && matches!(e.kind, ExprKind::Int(n) if n == v)
                };
                let s = if implied(start, 0) {
                    String::new()
                } else {
                    self.expr_at(start, base, col)
                };
                let e = if implied(end, i64::MAX) {
                    String::new()
                } else {
                    let ecol = self.after(col, &s) + sep.len();
                    self.expr_at(end, base, ecol)
                };
                format!("{}{}{}", s, sep, e)
            }
            ExprKind::Call { callee, args }
                if matches!(&callee.kind, ExprKind::Ident { name, .. } if name == "__spawn_task")
                    && matches!(
                        args.as_slice(),
                        [Expr {
                            kind: ExprKind::Lambda {
                                body: crate::ast::LambdaBody::Block(_),
                                ..
                            },
                            ..
                        }]
                    ) =>
            {
                let ExprKind::Lambda {
                    body: crate::ast::LambdaBody::Block(b),
                    ..
                } = &args[0].kind
                else {
                    unreachable!()
                };
                format!("spawn {}", self.render_block(b, base))
            }
            ExprKind::Call { callee, args }
                if matches!(&callee.kind, ExprKind::Ident { name, .. } if name == "__spawn_task")
                    && matches!(
                        args.as_slice(),
                        [Expr {
                            kind: ExprKind::Call { .. } | ExprKind::MethodCall { .. },
                            ..
                        }]
                    ) =>
            {
                format!("spawn {}", self.expr_at(&args[0], base, col + 6))
            }
            ExprKind::Call { callee, args } => {
                let callee = self.expr_at(callee, base, col);
                // The callee already consumed any comments inside it, so a
                // pending comment anywhere up to the closing `)` belongs to the
                // argument list (including one right after the opening `(`).
                let open_col = self.after(col, &callee);
                if let Some(gen) = sole_generator(args) {
                    return format!("{}{}", callee, self.expr_at(gen, base, open_col));
                }
                let list =
                    self.delimited("(", ")", args, (e.span.start, e.span.end), base, open_col);
                format!("{}{}", callee, list)
            }
            ExprKind::MethodCall {
                receiver,
                name,
                generics,
                args,
            } => {
                let mut s = self.expr_at(receiver, base, col);
                s.push('.');
                s.push_str(name);
                if !generics.is_empty() {
                    s.push_str(&render_type_args(generics));
                }
                let open_col = self.after(col, &s);
                if let Some(gen) = sole_generator(args) {
                    let g = self.expr_at(gen, base, open_col);
                    s.push_str(&g);
                    return s;
                }
                let list =
                    self.delimited("(", ")", args, (e.span.start, e.span.end), base, open_col);
                s.push_str(&list);
                s
            }
            ExprKind::Field { receiver, name } => {
                let r = self.expr_at(receiver, base, col);
                let name = match name.strip_prefix('_') {
                    Some(d) if !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()) => d,
                    _ => name.as_str(),
                };
                format!("{}.{}", r, name)
            }
            ExprKind::Index { receiver, index } => {
                let r = self.expr_at(receiver, base, col);
                let icol = self.after(col, &r) + 1;
                let i = self.expr_at(index, base, icol);
                format!("{}[{}]", r, i)
            }
            ExprKind::Try(inner) => {
                let inner = self.expr_at(inner, base, col);
                format!("{}?", inner)
            }
            ExprKind::If {
                cond,
                then_branch,
                else_branch,
            } => match (then_branch, else_branch.as_deref()) {
                (t, Some(ElseBranch::Block(f)))
                    if !self.written_as_if_block(e)
                        && t.stmts.is_empty()
                        && f.stmts.is_empty()
                        && t.trailing.is_some()
                        && f.trailing.is_some() =>
                {
                    let a = self.expr_at(t.trailing.as_ref().unwrap(), base, col);
                    let c = self.expr_at(cond, base, col);
                    let b = self.expr_at(f.trailing.as_ref().unwrap(), base, col);
                    format!("{a} if {c} else {b}")
                }
                _ => self.render_if(cond, then_branch, else_branch, base, col),
            },
            ExprKind::IfLet {
                pattern,
                scrutinee,
                then_branch,
                else_branch,
            } => {
                let head = format!("if let {} = ", render_pattern(pattern));
                let scrut = self.expr_at(scrutinee, base, col + head.len());
                let then_block = self.render_block(then_branch, base);
                let mut s = format!("{head}{scrut} {then_block}");
                if let Some(eb) = else_branch {
                    s.push_str(" else ");
                    match eb.as_ref() {
                        ElseBranch::If(x) => s.push_str(&self.expr_at(x, base, col)),
                        ElseBranch::Block(b) => s.push_str(&self.render_block(b, base)),
                    }
                }
                s
            }
            ExprKind::WhileLet {
                pattern,
                scrutinee,
                body,
            } => {
                let head = format!("while let {} = ", render_pattern(pattern));
                let scrut = self.expr_at(scrutinee, base, col + head.len());
                let body = self.render_block(body, base);
                format!("{head}{scrut} {body}")
            }
            ExprKind::Match { scrutinee, arms } => {
                self.render_match(scrutinee, arms, e.span.end, base, col)
            }
            ExprKind::Loop(b) => {
                let body = self.render_block(b, base);
                format!("loop {}", body)
            }
            ExprKind::While { cond, body } => {
                let cond = self.expr_at(cond, base, col + "while ".len());
                let body = self.render_block(body, base);
                format!("while {} {}", cond, body)
            }
            ExprKind::LoopElse { looped, else_block } => {
                let head = self.expr_at(looped, base, col);
                let tail = self.render_block(else_block, base);
                format!("{head} else {tail}")
            }
            ExprKind::Walrus { name, value } => {
                let v = self.expr_at(value, base, col + name.len() + 5);
                format!("({name} := {v})")
            }
            ExprKind::CompareChain { first, rest } => {
                let mut s = self.expr_at(first, base, col);
                for (op, x) in rest {
                    s.push(' ');
                    s.push_str(op.symbol());
                    s.push(' ');
                    let c = col + s.chars().count();
                    s.push_str(&self.expr_at(x, base, c));
                }
                s
            }
            ExprKind::StepSlice {
                receiver,
                start,
                end,
                step,
            } => {
                let mut s = self.expr_at(receiver, base, col);
                s.push('[');
                if let Some(a) = start {
                    s.push_str(&self.render_expr(a));
                }
                s.push(':');
                if let Some(b) = end {
                    s.push_str(&self.render_expr(b));
                }
                s.push(':');
                s.push_str(&self.render_expr(step));
                s.push(']');
                s
            }
            ExprKind::For {
                pattern,
                iter,
                body,
            } => {
                let pat = self.render_pattern_as_written(pattern);
                let icol = col + "for ".len() + pat.chars().count() + " in ".len();
                let iter = self.expr_at(iter, base, icol);
                let body = self.render_block(body, base);
                format!("for {} in {} {}", pat, iter, body)
            }
            ExprKind::Lambda {
                params,
                ret,
                body,
                params_inferred,
            } => self.render_lambda(params, ret, body, *params_inferred, base, col),
        }
    }

    /// The absolute output column reached after appending the already-rendered
    /// `s` starting at column `col`. When `s` spans lines, the column is the
    /// width of its last line; otherwise `col` plus its width.
    fn after(&self, col: usize, s: &str) -> usize {
        match s.rfind('\n') {
            Some(i) => s[i + 1..].chars().count(),
            None => col + s.chars().count(),
        }
    }

    /// Whether the single-line `flat` rendering, placed at column `col`, stays
    /// on one line and within `wrap_width`.
    fn fits(&self, col: usize, flat: &str) -> bool {
        !flat.contains('\n') && col + flat.chars().count() <= self.wrap_width
    }

    /// Render an `open`..`close` delimited, comma-separated list of expressions
    /// whose opening delimiter sits at column `col`. Lays it out on one line,
    /// or one element per line when an interior comment must be kept or the
    /// single-line form would overflow `wrap_width`.
    fn delimited(
        &mut self,
        open: &str,
        close: &str,
        items: &[Expr],
        span: (usize, usize),
        base: usize,
        col: usize,
    ) -> String {
        if self.breaking_comment_within(span.0, span.1) {
            return self.bracketed_multiline(open, close, items, span.1, base);
        }
        if items.is_empty() {
            return format!("{}{}", open, close);
        }
        let saved = self.next_comment;
        let parts = self.expr_list_at(items, col + open.chars().count(), base);
        let flat = format!("{}{}{}", open, parts.join(", "), close);
        if self.fits(col, &flat) {
            return flat;
        }
        self.next_comment = saved;
        self.bracketed_multiline(open, close, items, span.1, base)
    }

    /// Render each item of a flat list, threading the running column so a
    /// nested construct that itself overflows can break. A block comment
    /// written in front of an item stays in front of it.
    fn expr_list_at(&mut self, items: &[Expr], start_col: usize, base: usize) -> Vec<String> {
        let mut parts = Vec::with_capacity(items.len());
        let mut c = start_col;
        for it in items {
            let mut p = String::new();
            while let Some(cm) = self.comments.get(self.next_comment) {
                if cm.start >= it.span.start || !cm.code_after {
                    break;
                }
                p.push_str(&cm.text);
                p.push(' ');
                self.next_comment += 1;
            }
            let e = self.expr_at(it, base, c + p.chars().count());
            p.push_str(&e);
            c = self.after(c, &p) + 2;
            parts.push(p);
        }
        parts
    }

    /// Whether a pending comment inside `[start, end)` needs its own line or
    /// the end of one, so the enclosing list cannot stay on one line.
    fn breaking_comment_within(&self, start: usize, end: usize) -> bool {
        let pending = &self.comments[self.next_comment.min(self.comments.len())..];
        let i = pending.partition_point(|c| c.start < start);
        pending[i..]
            .iter()
            .take_while(|c| c.start < end)
            .any(|c| !c.code_after || c.text.contains('\n'))
    }

    /// Whether a struct literal's single-line form, with its `name {` opening at
    /// `header_col`, would overflow `wrap_width`. Measures without consuming
    /// comments.
    fn struct_lit_too_wide(&mut self, fields: &[crate::ast::FieldInit], header_col: usize) -> bool {
        let saved = self.next_comment;
        let mut parts: Vec<String> = Vec::with_capacity(fields.len());
        for f in fields {
            if is_field_shorthand(&f.name, &f.value) {
                parts.push(f.name.clone());
            } else {
                let v = self.field_value(f);
                parts.push(format!("{}: {}", f.name, v));
            }
        }
        self.next_comment = saved;
        let flat = format!(" {{ {} }}", parts.join(", "));
        !self.fits(header_col, &flat)
    }

    /// Whether the next pending comment begins within `[start, end)`. Used to
    /// decide whether a bracketed expression must be laid out multi-line to
    /// keep an interior comment with its element instead of dropping it.
    fn pending_comment_within(&self, start: usize, end: usize) -> bool {
        let pending = &self.comments[self.next_comment.min(self.comments.len())..];
        let i = pending.partition_point(|c| c.start < start);
        pending.get(i).is_some_and(|c| c.start < end)
    }

    /// Render `items` as a multi-line bracketed list (`open` .. `close`) with
    /// interior comments emitted at their source positions: own-line comments
    /// before an element sit on their own lines, and a same-line comment after
    /// an element trails it. `close_byte` is the source position of the closing
    /// bracket, so comments between the last element and it are kept too.
    fn bracketed_multiline(
        &mut self,
        open: &str,
        close: &str,
        items: &[Expr],
        close_byte: usize,
        base: usize,
    ) -> String {
        let mut s = String::from(open);
        s.push('\n');
        for it in items {
            // A block comment with code after it stays in front of its element.
            let mut prefix = String::new();
            while let Some(c) = self.comments.get(self.next_comment) {
                if c.start >= it.span.start {
                    break;
                }
                if prefix.is_empty() && !c.code_after {
                    let start = c.start;
                    self.weave_comments(&mut s, start + 1, base + 1);
                    continue;
                }
                prefix.push_str(&c.text);
                prefix.push(' ');
                self.next_comment += 1;
            }
            self.push_indent(&mut s, base + 1);
            s.push_str(&prefix);
            let part = self.expr_at(it, base + 1, self.cont_col(base + 1));
            s.push_str(&part);
            s.push(',');
            if let Some(t) = self.take_trailing_comment(self.line_of(it.span.end)) {
                s.push(' ');
                s.push_str(&t);
            }
            s.push('\n');
        }
        self.weave_comments(&mut s, close_byte, base + 1);
        self.push_indent(&mut s, base);
        s.push_str(close);
        s
    }

    /// Render a map literal multi-line, weaving interior comments at their
    /// source positions. `close_byte` is the position of the closing `]`.
    fn map_multiline(&mut self, pairs: &[(Expr, Expr)], close_byte: usize, base: usize) -> String {
        let mut s = String::from("{\n");
        for (k, v) in pairs {
            self.weave_comments(&mut s, k.span.start, base + 1);
            self.push_indent(&mut s, base + 1);
            let kcol = self.cont_col(base + 1);
            let kk = self.expr_at(k, base + 1, kcol);
            let vv = self.expr_at(v, base + 1, self.after(kcol, &kk) + 2);
            let _ = write!(s, "{}: {},", kk, vv);
            if let Some(t) = self.take_trailing_comment(self.line_of(v.span.end)) {
                s.push(' ');
                s.push_str(&t);
            }
            s.push('\n');
        }
        self.weave_comments(&mut s, close_byte, base + 1);
        self.push_indent(&mut s, base);
        s.push('}');
        s
    }

    fn push_indent(&self, s: &mut String, level: usize) {
        for _ in 0..level {
            s.push_str(&self.indent_unit);
        }
    }

    fn field_value(&mut self, f: &crate::ast::FieldInit) -> String {
        self.render_expr(&f.value)
    }

    fn spans_multiple_lines(&self, start: usize, end: usize) -> bool {
        self.line_of(start) != self.line_of(end)
    }

    /// The spec written in each `${...}` of the string literal at `span`, in
    /// order, so `.2f` is not shortened to `.2`.
    fn source_specs(&self, span: &crate::span::Span) -> Vec<Option<String>> {
        let Some(text) = self.src.get(span.start..span.end) else {
            return Vec::new();
        };
        if !text.starts_with('"') || text.starts_with("\"\"\"") {
            return Vec::new();
        }
        let b = text.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i + 1 < b.len() {
            if b[i] == b'\\' {
                i += 2;
                continue;
            }
            if b[i] == b'$' && b[i + 1] == b'{' {
                let start = i + 2;
                let mut depth = 1;
                let mut j = start;
                while j < b.len() && depth > 0 {
                    match b[j] {
                        b'{' => depth += 1,
                        b'}' => depth -= 1,
                        _ => {}
                    }
                    j += 1;
                }
                let snippet = text.get(start..j.saturating_sub(1)).unwrap_or("");
                out.push(crate::parser::snippet_spec(snippet).map(str::to_string));
                i = j;
                continue;
            }
            i += 1;
        }
        out
    }

    fn render_interpolated(&mut self, frags: &[StrFragment], span: &crate::span::Span) -> String {
        let written = self.source_specs(span);
        let exprs = frags
            .iter()
            .filter(|f| matches!(f, StrFragment::Expr(_)))
            .count();
        let mut k = 0;
        let mut s = String::from("\"");
        for frag in frags {
            match frag {
                StrFragment::Literal(text) => s.push_str(&escape_str_body(text)),
                StrFragment::Expr(e) => {
                    let (value, label, conv, spec) = split_decorated(e);
                    let spec = match (spec, written.get(k)) {
                        (Some(made), Some(Some(raw)))
                            if written.len() == exprs
                                && crate::parser::same_format_spec(raw, &made) =>
                        {
                            Some(raw.clone())
                        }
                        (spec, _) => spec,
                    };
                    k += 1;
                    s.push_str("${");
                    match label {
                        Some(text) => s.push_str(text),
                        None => s.push_str(&self.render_expr(value)),
                    }
                    s.push_str(conv);
                    if let Some(spec) = spec {
                        s.push(':');
                        s.push_str(&spec);
                    }
                    s.push('}');
                }
            }
        }
        s.push('"');
        s
    }

    /// Render the statements of a block into a captured string at `indent`,
    /// drawing comments from the shared cursor by source position.
    fn capture_stmts(&mut self, b: &Block, indent: usize) -> String {
        let saved_out = std::mem::take(&mut self.out);
        let saved_indent = self.indent;
        self.indent = indent;
        self.stmts(b);
        self.indent = saved_indent;
        let inner = std::mem::replace(&mut self.out, saved_out);
        inner.trim_end_matches('\n').to_string()
    }

    fn render_block(&mut self, b: &Block, base: usize) -> String {
        if b.stmts.is_empty() && b.trailing.is_none() && !self.has_comment_in(&b.span) {
            return "{}".to_string();
        }
        let mut s = String::from("{");
        if let Some(c) = self.take_inline_before(block_first_byte(b)) {
            s.push(' ');
            s.push_str(&c);
        }
        s.push('\n');
        let inner = self.capture_stmts(b, base + 1);
        if !inner.is_empty() {
            s.push_str(&inner);
            s.push('\n');
        }
        for _ in 0..base {
            s.push_str(&self.indent_unit);
        }
        s.push('}');
        s
    }

    /// True when the source spells this `if` with braces rather than as
    /// `a if c else b`; the two parse to the same node.
    fn written_as_if_block(&self, e: &Expr) -> bool {
        let rest = self.src.get(e.span.start..).unwrap_or("");
        rest.strip_prefix("if")
            .is_some_and(|r| !r.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
    }

    fn render_if(
        &mut self,
        cond: &Expr,
        then_branch: &Block,
        else_branch: &Option<Box<ElseBranch>>,
        base: usize,
        col: usize,
    ) -> String {
        let cond = self.expr_at(cond, base, col + "if ".len());
        let then_block = self.render_block(then_branch, base);
        let mut s = format!("if {} {}", cond, then_block);
        if let Some(eb) = else_branch {
            match eb.as_ref() {
                ElseBranch::If(e) => {
                    let elif = self.src_at(e.span.start).starts_with("elif");
                    let e = match &e.kind {
                        ExprKind::If {
                            cond,
                            then_branch,
                            else_branch,
                        } => self.render_if(cond, then_branch, else_branch, base, col),
                        _ => self.expr_at(e, base, col + "else ".len()),
                    };
                    match e.strip_prefix("if ") {
                        Some(rest) if elif => {
                            s.push_str(" elif ");
                            s.push_str(rest);
                        }
                        _ => {
                            s.push_str(" else ");
                            s.push_str(&e);
                        }
                    }
                }
                ElseBranch::Block(b) => {
                    let b = self.render_block(b, base);
                    s.push_str(" else ");
                    s.push_str(&b);
                }
            }
        }
        s
    }

    fn render_match(
        &mut self,
        scrutinee: &Expr,
        arms: &[MatchArm],
        end: usize,
        base: usize,
        col: usize,
    ) -> String {
        let scrut = self.expr_at(scrutinee, base, col + "match ".len());
        let mut s = format!("match {} {{\n", scrut);
        for arm in arms {
            // Own-line comments that precede this arm.
            self.weave_comments(&mut s, arm.span.start, base + 1);
            self.push_indent(&mut s, base + 1);
            let pat = format!("case {}", render_pattern(&arm.pattern));
            let mut c = self.cont_col(base + 1) + pat.chars().count();
            s.push_str(&pat);
            if let Some(g) = arm.guard.as_ref() {
                let g = self.expr_at(g, base + 1, c + " if ".len());
                s.push_str(" if ");
                s.push_str(&g);
                c = self.after(c + " if ".len(), &g);
            }
            s.push(' ');
            let inline_tail = match &arm.body.kind {
                ExprKind::Block(b)
                    if b.stmts.is_empty()
                        && !self.pending_comment_within(b.span.start, b.span.end) =>
                {
                    b.trailing.as_deref()
                }
                _ => None,
            };
            let body = match (&arm.body.kind, inline_tail) {
                (_, Some(t)) => {
                    let inner = self.expr_at(t, base + 2, c + 3);
                    if inner.contains('\n') {
                        let blk = Block {
                            stmts: Vec::new(),
                            trailing: Some(Box::new(t.clone())),
                            span: arm.body.span.clone(),
                        };
                        self.render_block(&blk, base + 1)
                    } else {
                        format!("{{ {inner} }}")
                    }
                }
                (ExprKind::Block(b), None) => self.render_block(b, base + 1),
                (_, None) => {
                    let inner = self.expr_at(&arm.body, base + 2, c + 3);
                    if inner.contains('\n') {
                        let blk = Block {
                            stmts: Vec::new(),
                            trailing: Some(Box::new(arm.body.clone())),
                            span: arm.body.span.clone(),
                        };
                        self.render_block(&blk, base + 1)
                    } else {
                        format!("{{ {inner} }}")
                    }
                }
            };
            s.push_str(&body);
            if let Some(t) = self.take_trailing_comment(self.line_of(arm.span.end)) {
                s.push(' ');
                s.push_str(&t);
            }
            s.push('\n');
        }
        // Own-line comments between the last arm and the closing brace.
        self.weave_comments(&mut s, end, base + 1);
        self.push_indent(&mut s, base);
        s.push('}');
        s
    }

    fn render_lambda(
        &mut self,
        params: &[LambdaParam],
        ret: &Option<Type>,
        body: &LambdaBody,
        params_inferred: bool,
        base: usize,
        col: usize,
    ) -> String {
        if params_inferred && params.iter().any(|p| p.ty.is_some()) {
            // Shorthand `{ x, y -> body }`. The parser always stores the body
            // as a block. When that block is a single trailing expression
            // with no statements, render it inline; otherwise render the
            // statements between the arrow and the closing brace.
            let names: Vec<String> = params.iter().map(|p| p.name.clone()).collect();
            let head = if names.is_empty() {
                "{ ->".to_string()
            } else {
                format!("{{ {} ->", names.join(", "))
            };
            let body_col = col + head.chars().count() + 1;
            let LambdaBody::Block(b) = body else {
                // Defensive: shorthand always carries a block.
                let body_str = match body {
                    LambdaBody::Expr(e) => self.expr_at(e, base, body_col),
                    LambdaBody::Block(b) => self.render_block(b, base),
                };
                return format!("{} {} }}", head, body_str);
            };
            if b.stmts.is_empty() && !self.has_comment_in(&b.span) {
                match &b.trailing {
                    Some(t) => {
                        let t = self.expr_at(t, base, body_col);
                        format!("{} {} }}", head, t)
                    }
                    None => format!("{} }}", head),
                }
            } else {
                let mut s = head;
                if let Some(c) = self.take_inline_before(block_first_byte(b)) {
                    s.push(' ');
                    s.push_str(&c);
                }
                s.push('\n');
                let inner = self.capture_stmts(b, base + 1);
                if !inner.is_empty() {
                    s.push_str(&inner);
                    s.push('\n');
                }
                for _ in 0..base {
                    s.push_str(&self.indent_unit);
                }
                s.push('}');
                s
            }
        } else {
            let parts: Vec<String> = params
                .iter()
                .map(|p| match &p.ty {
                    Some(t) => format!("{}: {}", p.name, render_type(t)),
                    None => p.name.clone(),
                })
                .collect();
            let bare = params.len() == 1 && params[0].ty.is_none() && ret.is_none();
            let mut s = if bare {
                parts[0].clone()
            } else {
                format!("({})", parts.join(", "))
            };
            if let Some(r) = ret {
                if !matches!(r.kind, TypeKind::Unit)
                    && !matches!(&r.kind, TypeKind::Path(p) if p.segments.len() == 1 && p.segments[0].name == "Unit")
                {
                    s.push_str(" -> ");
                    s.push_str(&render_type(r));
                }
            }
            s.push_str(" =>");
            match body {
                LambdaBody::Expr(e) => {
                    let ecol = self.after(col, &s) + 1;
                    let e = self.expr_at(e, base, ecol);
                    s.push(' ');
                    s.push_str(&e);
                }
                LambdaBody::Block(b)
                    if b.stmts.is_empty()
                        && b.trailing.is_some()
                        && !self.has_comment_in(&b.span) =>
                {
                    let ecol = self.after(col, &s) + 1;
                    let e = self.expr_at(b.trailing.as_ref().unwrap(), base, ecol);
                    s.push(' ');
                    s.push_str(&e);
                }
                LambdaBody::Block(b) => {
                    let b = self.render_block(b, base);
                    s.push(' ');
                    s.push_str(&b);
                }
            }
            s
        }
    }
}

/// Where the first statement of `b` starts, or its end when it has none.
fn block_first_byte(b: &Block) -> usize {
    b.stmts
        .first()
        .map(|s| s.span.start)
        .or(b.trailing.as_ref().map(|t| t.span.start))
        .unwrap_or(b.span.end)
}

/// Append `comment` to the last line of `s`. Refuses when there is no line to
/// extend or the line may already end in a `//` comment that would swallow it.
fn append_to_last_line(s: &mut String, comment: &str) -> bool {
    let Some(body) = s.strip_suffix('\n') else {
        return false;
    };
    let last = &body[body.rfind('\n').map_or(0, |i| i + 1)..];
    if last.trim().is_empty() || last.contains("//") {
        return false;
    }
    s.pop();
    s.push(' ');
    s.push_str(comment);
    s.push('\n');
    true
}

fn is_field_shorthand(name: &str, value: &Expr) -> bool {
    matches!(&value.kind, ExprKind::Ident { name: n, generics } if n == name && generics.is_empty())
}

// ----- shared free-function renderers (no comment state) -----

fn render_generics(gens: &[GenericParam]) -> String {
    if gens.is_empty() {
        return String::new();
    }
    let parts: Vec<String> = gens
        .iter()
        .map(|g| {
            if g.bounds.is_empty() {
                g.name.clone()
            } else {
                let bounds: Vec<String> = g.bounds.iter().map(render_named_path).collect();
                format!("{}: {}", g.name, bounds.join(" + "))
            }
        })
        .collect();
    format!("[{}]", parts.join(", "))
}

/// The argument of `f(x for x in xs)`, which prints with one pair of parens.
fn sole_generator(args: &[Expr]) -> Option<&Expr> {
    match args {
        [g @ Expr {
            kind:
                ExprKind::Comprehension {
                    kind: crate::ast::CompKind::Gen,
                    ..
                },
            ..
        }] => Some(g),
        _ => None,
    }
}

fn render_params(params: &[Param]) -> String {
    let mut out: Vec<String> = params.iter().map(render_param).collect();
    if let Some(i) = bare_star_at(params) {
        out.insert(i, "*".into());
    }
    out.join(", ")
}

/// Where a bare `*` marker goes: before the first keyword-only parameter
/// when no `*name` parameter precedes it.
fn bare_star_at(params: &[Param]) -> Option<usize> {
    let i = params
        .iter()
        .position(|p| matches!(p.kind, ParamKind::KeywordOnly | ParamKind::Rest))?;
    (params[i].kind == ParamKind::KeywordOnly).then_some(i)
}

fn render_param(p: &Param) -> String {
    // `self` parameter: rendered bare when its type is the implicit Self.
    if p.name == "self" {
        if let TypeKind::Path(path) = &p.ty.kind {
            if path.segments.len() == 1 && path.segments[0].name == "Self" {
                return "self".to_string();
            }
        }
    }
    let star = match p.kind {
        ParamKind::Rest => "*",
        ParamKind::Keywords => "**",
        _ => "",
    };
    format!("{star}{}: {}", p.name, render_type(&p.ty))
}

/// The opening and closing bracket characters for a macro call delimiter.
fn macro_delim_chars(d: MacroDelim) -> (char, char) {
    match d {
        MacroDelim::Paren => ('(', ')'),
        MacroDelim::Bracket => ('[', ']'),
        MacroDelim::Brace => ('{', '}'),
    }
}

/// Split a macro body (the tokens between the outer braces) into its rules,
/// each a `(matcher, template)` pair of inner token runs. Returns an empty
/// vector when the body does not match the `(...) => { ... } ...` shape, so
/// the caller can fall back to rendering the body inline.
fn split_macro_rules(body: &[Token]) -> Vec<(Vec<Token>, Vec<Token>)> {
    let toks: Vec<&Token> = body
        .iter()
        .filter(|t| !matches!(t.kind, TokenKind::Newline | TokenKind::Eof))
        .collect();
    let mut rules = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        let Some((matcher, after_m)) =
            capture_macro_group(&toks, i, &TokenKind::LParen, &TokenKind::RParen)
        else {
            return Vec::new();
        };
        i = after_m;
        if i >= toks.len() || !matches!(toks[i].kind, TokenKind::FatArrow) {
            return Vec::new();
        }
        i += 1;
        let Some((template, after_t)) =
            capture_macro_group(&toks, i, &TokenKind::LBrace, &TokenKind::RBrace)
        else {
            return Vec::new();
        };
        i = after_t;
        rules.push((matcher, template));
    }
    rules
}

/// Capture the tokens inside a bracket group that begins at `start` (which
/// must be `open`), tracking nesting of the same bracket pair. Returns the
/// inner tokens (cloned, brackets excluded) and the index just past the
/// closing bracket, or `None` when `start` is not `open` or the group never
/// closes.
fn capture_macro_group(
    toks: &[&Token],
    start: usize,
    open: &TokenKind,
    close: &TokenKind,
) -> Option<(Vec<Token>, usize)> {
    if start >= toks.len() || &toks[start].kind != open {
        return None;
    }
    let mut depth = 0usize;
    let mut inner = Vec::new();
    let mut i = start;
    while i < toks.len() {
        let k = &toks[i].kind;
        if k == open {
            depth += 1;
            if depth > 1 {
                inner.push(toks[i].clone());
            }
        } else if k == close {
            depth -= 1;
            if depth == 0 {
                return Some((inner, i + 1));
            }
            inner.push(toks[i].clone());
        } else {
            inner.push(toks[i].clone());
        }
        i += 1;
    }
    None
}

/// Whether a space goes between two macro tokens. Default is a space, with
/// the usual tight cases: no space inside call/index brackets, before
/// punctuation, or after `.`/`$`/`!`.
fn macro_space_before(prev: &TokenKind, cur: &TokenKind) -> bool {
    use TokenKind::*;
    if matches!(
        cur,
        Comma | Semi | RParen | RBracket | Dot | ColonColon | Question | Colon | Bang
    ) {
        return false;
    }
    if matches!(cur, RBrace) {
        return !matches!(prev, LBrace);
    }
    if matches!(prev, LParen | LBracket | Dot | ColonColon | Dollar | Bang) {
        return false;
    }
    // `name(` / `name[` / `)(` stay tight (call or index).
    if matches!(cur, LParen | LBracket)
        && matches!(
            prev,
            Identifier(_) | RParen | RBracket | SelfLower | SelfUpper
        )
    {
        return false;
    }
    true
}

/// The number of `@derive`/`@repr` attribute lines a declaration emits before
/// its keyword. These attributes are not covered by the declaration's span, so
/// the top-level blank-line logic discounts them when deciding whether a real
/// blank line preceded the item.
fn leading_attr_lines(kind: &DeclKind) -> usize {
    match kind {
        DeclKind::Struct(s) => (s.repr_c as usize) + (!s.derives.is_empty() as usize),
        DeclKind::Enum(e) => !e.derives.is_empty() as usize,
        _ => 0,
    }
}

fn render_type(ty: &Type) -> String {
    match &ty.kind {
        TypeKind::Path(p) => render_type_path(p),
        TypeKind::Optional(inner) => format!("{}?", render_type(inner)),
        TypeKind::Dyn(p) => format!("dyn {}", render_named_path(p)),
        TypeKind::Unit => "()".to_string(),
        TypeKind::Function { params, ret } => {
            let parts: Vec<String> = params.iter().map(render_type).collect();
            format!("fun({}) -> {}", parts.join(", "), render_type(ret))
        }
    }
}

fn render_type_path(p: &TypePath) -> String {
    if let [seg] = p.segments.as_slice() {
        if seg
            .name
            .strip_prefix("Tuple")
            .and_then(|n| n.parse::<usize>().ok())
            == Some(seg.generics.len())
        {
            let parts: Vec<String> = seg.generics.iter().map(render_type).collect();
            return format!("({})", parts.join(", "));
        }
    }
    render_named_path(p)
}

/// A path in trait position (a supertrait, bound, `dyn` or impl head), which
/// stays a name even when it is spelled like a tuple type.
fn render_named_path(p: &TypePath) -> String {
    let mut out = String::new();
    for (i, seg) in p.segments.iter().enumerate() {
        if i > 0 {
            out.push('.');
        }
        out.push_str(lowercase_type_name(&seg.name));
        if !seg.generics.is_empty() {
            out.push_str(&render_type_args(&seg.generics));
        }
    }
    out
}

fn render_type_args(args: &[Type]) -> String {
    let parts: Vec<String> = args.iter().map(render_type).collect();
    format!("[{}]", parts.join(", "))
}

fn lowercase_type_name(name: &str) -> &str {
    match name {
        "Int" => "int",
        "Float" => "float",
        "Bool" => "bool",
        "String" => "str",
        "Char" => "char",
        "List" => "list",
        "Map" => "dict",
        "Set" => "set",
        other => other,
    }
}

fn render_pattern(pat: &Pattern) -> String {
    match &pat.kind {
        PatternKind::Wildcard => "_".to_string(),
        PatternKind::Literal(LiteralPattern::Int(n)) => n.to_string(),
        PatternKind::Literal(LiteralPattern::Float(v)) => render_float(*v),
        PatternKind::Literal(LiteralPattern::Bool(b)) => b.to_string(),
        PatternKind::Literal(LiteralPattern::String(s)) => render_string_lit(s),
        PatternKind::Literal(LiteralPattern::Char(c)) => format!("'{}'", render_char(*c)),
        PatternKind::Ident(name) => name.clone(),
        PatternKind::Tuple { name, elements } => {
            let parts: Vec<String> = elements.iter().map(render_pattern).collect();
            match name {
                Some(n) => format!("{}({})", n, parts.join(", ")),
                None => format!("({})", parts.join(", ")),
            }
        }
        PatternKind::Struct { name, fields } => {
            let parts: Vec<String> = fields
                .iter()
                .map(|f| match &f.pattern {
                    Some(p) => format!("{}: {}", f.name, render_pattern(p)),
                    None => f.name.clone(),
                })
                .collect();
            if parts.is_empty() {
                format!("{} {{}}", name)
            } else {
                format!("{} {{ {} }}", name, parts.join(", "))
            }
        }
        PatternKind::Range { lo, hi, inclusive } => {
            let sep = if *inclusive { "..=" } else { ".." };
            format!("{}{}{}", lo, sep, hi)
        }
        PatternKind::As { pattern, name, .. } => match pattern.kind {
            PatternKind::As { .. } | PatternKind::Or(_) => {
                format!("({}) as {}", render_pattern(pattern), name)
            }
            _ => format!("{} as {}", render_pattern(pattern), name),
        },
        PatternKind::Or(alts) => alts
            .iter()
            .map(|a| match a.kind {
                PatternKind::As { .. } => format!("({})", render_pattern(a)),
                _ => render_pattern(a),
            })
            .collect::<Vec<_>>()
            .join(" | "),
        PatternKind::List {
            prefix,
            rest,
            suffix,
        } => {
            let mut parts: Vec<String> = prefix.iter().map(render_pattern).collect();
            if let Some(r) = rest {
                parts.push(format!("*{}", render_pattern(r)));
            }
            parts.extend(suffix.iter().map(render_pattern));
            format!("[{}]", parts.join(", "))
        }
    }
}

fn render_float(v: f64) -> String {
    if v.is_infinite() || v.is_nan() {
        // Not representable as a literal; emit a best-effort token. The
        // parser never produces these from literals, so this is unreachable
        // in practice.
        return format!("{}", v);
    }
    let s = format!("{}", v);
    if s.contains('.') || s.contains('e') || s.contains('E') {
        s
    } else {
        format!("{}.0", s)
    }
}

fn render_char(c: char) -> String {
    match c {
        '\n' => "\\n".to_string(),
        '\t' => "\\t".to_string(),
        '\r' => "\\r".to_string(),
        '\\' => "\\\\".to_string(),
        '\'' => "\\'".to_string(),
        '\0' => "\\0".to_string(),
        c if (c as u32) < 0x20 => format!("\\u{{{:x}}}", c as u32),
        c => c.to_string(),
    }
}

/// Render a plain string literal value back to a quoted, escaped literal.
fn render_string_lit(s: &str) -> String {
    format!("\"{}\"", escape_str_body(s))
}

/// Escape a string body for emission inside double quotes. A bare `$`
/// directly before `{` is escaped to `\$` so the result does not re-parse
/// as an interpolation.
fn escape_str_body(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    let chars: Vec<char> = s.chars().collect();
    for (i, &ch) in chars.iter().enumerate() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            '\0' => out.push_str("\\0"),
            '$' if chars.get(i + 1) == Some(&'{') => out.push_str("\\$"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{{{:x}}}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

fn unary_op(op: UnaryOp) -> &'static str {
    match op {
        UnaryOp::Neg => "-",
        UnaryOp::Not => "!",
        UnaryOp::Ref => "&",
        UnaryOp::BitNot => "~",
    }
}

fn binary_op(op: BinaryOp) -> &'static str {
    op.symbol()
}

fn assign_op(op: AssignOp) -> &'static str {
    match op {
        AssignOp::Assign => "=",
        AssignOp::Add => "+=",
        AssignOp::Sub => "-=",
        AssignOp::Mul => "*=",
        AssignOp::Div => "/=",
        AssignOp::Mod => "%=",
        AssignOp::BitAnd => "&=",
        AssignOp::BitOr => "|=",
        AssignOp::BitXor => "^=",
        AssignOp::Shl => "<<=",
        AssignOp::Shr => ">>=",
        AssignOp::Pow => "**=",
    }
}

#[cfg(test)]
mod tests;

/// A fragment the parser built from `${x=!r:spec}`: the value, the `x=` label
/// as written, the conversion, and the spec. Only compiler-made nodes count,
/// so `${x.repr()}` written by hand stays as it is.
fn split_decorated(e: &Expr) -> (&Expr, Option<&str>, &'static str, Option<String>) {
    let made = |x: &Expr| x.span.copy_id() != 0;
    let mut core = e;
    let mut label = None;
    if let ExprKind::Binary {
        op: BinaryOp::Add,
        lhs,
        rhs,
    } = &e.kind
    {
        if let ExprKind::Str(t) = &lhs.kind {
            if made(e) && t.trim_end().ends_with('=') {
                label = Some(t.as_str());
                core = rhs;
            }
        }
    }
    let (mut value, spec) = match &core.kind {
        ExprKind::MethodCall {
            receiver,
            name,
            args,
            ..
        } if made(core) && name == "__format" && args.len() == 1 => match &args[0].kind {
            ExprKind::Str(raw) => (&**receiver, Some(raw.clone())),
            _ => (core, None),
        },
        _ => split_formatted(core),
    };
    let mut conv = "";
    if let ExprKind::MethodCall {
        receiver,
        name,
        args,
        ..
    } = &value.kind
    {
        if made(value) && args.is_empty() && (name == "repr" || name == "to_string") {
            conv = if name == "to_string" {
                "!s"
            } else if label.is_some() && spec.is_none() {
                ""
            } else {
                "!r"
            };
            value = receiver;
        }
    }
    (value, label, conv, spec)
}

/// The value and format spec of a `${value:spec}` fragment, which the parser
/// expands into calls to the prelude formatting helpers.
fn split_formatted(e: &Expr) -> (&Expr, Option<String>) {
    fn float(e: &Expr) -> Option<(&Expr, i64)> {
        let ExprKind::Call { callee, args } = &e.kind else {
            return None;
        };
        let ExprKind::Ident { name, .. } = &callee.kind else {
            return None;
        };
        match (name.as_str(), args.as_slice()) {
            ("__fmt_float", [value, places]) => match places.kind {
                ExprKind::Int(p) => Some((value, p)),
                _ => None,
            },
            _ => None,
        }
    }
    fn helper<'a>(e: &'a Expr, name: &str) -> Option<&'a [Expr]> {
        match &e.kind {
            ExprKind::Call { callee, args } => match &callee.kind {
                ExprKind::Ident { name: n, .. } if n == name => Some(args),
                _ => None,
            },
            _ => None,
        }
    }
    let int = |e: &Expr| match e.kind {
        ExprKind::Int(n) => Some(n),
        _ => None,
    };
    let text = |e: &Expr| match &e.kind {
        ExprKind::Str(s) => s.chars().next(),
        _ => None,
    };

    if let ExprKind::MethodCall {
        receiver,
        name,
        args,
        ..
    } = &e.kind
    {
        let made = e.span.copy_id() != 0 && name == "__fmt_width";
        if let (true, [w, fill]) = (made, args.as_slice()) {
            if let (Some(w), Some(' ')) = (int(w), text(fill)) {
                return (receiver, Some(w.to_string()));
            }
        }
    }
    if let Some(args) = helper(e, "__fmt_pad").filter(|a| a.len() == 4) {
        let (Some(w), Some(align), Some(fill)) = (int(&args[1]), text(&args[2]), text(&args[3]))
        else {
            return (e, None);
        };
        let (value, precision) = match float(&args[0]) {
            Some((v, p)) => (v, Some(p)),
            None => match &args[0].kind {
                ExprKind::MethodCall {
                    receiver,
                    name,
                    args: a,
                    ..
                } if name == "to_string" && a.is_empty() => (&**receiver, None),
                _ => return (e, None),
            },
        };
        let mut spec = if fill == '0' && align == '>' {
            "0".to_string()
        } else if fill == ' ' && align == '>' && precision.is_some() {
            String::new()
        } else if fill == ' ' {
            align.to_string()
        } else {
            format!("{fill}{align}")
        };
        spec.push_str(&w.to_string());
        if let Some(p) = precision {
            spec.push_str(&format!(".{p}"));
        }
        return (value, Some(spec));
    }
    if let Some((value, p)) = float(e) {
        return (value, Some(format!(".{p}")));
    }
    (e, None)
}
