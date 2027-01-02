//! Recursive descent parser for the Raven grammar.
//!
//! The parser consumes a token slice produced by `crate::lexer` and
//! emits an AST (`crate::ast::File`). It is hand written and single pass.
//! `parse_file` stops at the first error; `parse_file_recover` recovers at
//! item boundaries to report several syntax errors per compile.
//!
//! Internally the implementation is split by grammar category:
//!
//! * `expr`: value expressions and operator precedence
//! * `stmt`: statements inside blocks
//! * `decl`: top level items
//! * `ty`: type expressions
//! * `pattern`: match and binding patterns
//!
//! The cursor and helper machinery live in this module on the `Parser`
//! struct; the category modules implement methods on it.
//!
//! The surface grammar is documented in `docs/guide/language-reference.md`.

use crate::ast::File;
use crate::error::{ParseError, RavenError};
use crate::lexer::{Token, TokenKind};
use crate::span::Span;

mod closures;
mod comprehension;
mod decl;
mod desugar;
mod expr;
mod flow;
pub use flow::{set_repl_script, ReplScript, REPL_SHOW_FN};
mod generators;
pub(crate) mod nested;
mod pattern;
mod scoped;
mod scopes;
mod stmt;
mod tailrec;
mod ty;
pub(crate) use expr::{same_format_spec, snippet_spec};
pub(crate) use generators::makes_value;
pub(crate) use ty::canonical_type_name;

#[cfg(test)]
mod tests;

/// Convenience alias for parser results.
pub type ParseResult<T> = Result<T, RavenError>;

/// The recursive descent parser state.
///
/// The parser owns its token buffer (cloned from the input slice) so
/// that nested generic angle brackets can be rewritten on the fly: a
/// trailing `>>` is split into two `>` tokens when the inner type
/// argument list closes. Without owning the buffer, that rewrite would
/// require unsafe.
pub struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    /// Suppresses parsing a `{` as a struct literal when set. Toggled by
    /// the `if` / `while` / `for` / `match` heads while parsing the
    /// condition or scrutinee expression. See the parser spec.
    pub(crate) no_struct_literal: bool,
    /// The file's macro definitions, used to expand a macro call that
    /// appears inside a `"${...}"` interpolation fragment (which is lexed
    /// here during parsing, after the main pre-pass). Empty when the file
    /// defines no macros.
    pub(crate) macros: crate::macros::MacroTable,
    /// Error-recovery mode. When set (by `parse_file_recover`), a failed
    /// statement inside a block is recorded and recovered to the next
    /// statement boundary instead of aborting the parse, so several syntax
    /// errors are reported per compile. `parse_file` leaves this off and
    /// stops at the first error.
    recovering: bool,
    /// Diagnostics accumulated during recovery (statement and item level).
    errors: Vec<RavenError>,
    /// Log of in-place token rewrites (currently only `consume_close_angle`
    /// splitting a `>>` into `>`), as `(index, original token)`. `rewind`
    /// replays it so a failed speculative parse does not leave a split `>>`
    /// behind.
    token_edits: Vec<(usize, Token)>,
    /// Definition-site identifiers a macro expansion in a `"${...}"`
    /// interpolation fragment introduced. Collected here and handed back by
    /// `parse_with_macros`/`parse_with_macros_all` so the resolver resolves them
    /// at the macro's module scope, not against a call-site local.
    def_sites: crate::macros::DefSites,
    /// Parsing a `case` pattern, where `{` opens the arm body.
    pub(crate) in_case_pattern: bool,
    /// Set while parsing the value of a `with` item, where `as` names it
    /// instead of starting a cast. Parentheses lift it.
    pub(crate) no_cast: bool,
    /// Open `(` and `[` groups around the cursor, reset inside a `{` block.
    /// Inside a group a newline never ends the expression, as in Python.
    pub(crate) group_depth: u32,
}

impl Parser {
    /// Build a new parser over the given token slice. The slice must
    /// end with `TokenKind::Eof`, as produced by `Lexer::tokenize`. The
    /// parser clones the tokens internally so the caller's buffer can
    /// be freed.
    pub fn new(tokens: &[Token]) -> Self {
        Parser {
            tokens: tokens.to_vec(),
            pos: 0,
            no_struct_literal: false,
            macros: crate::macros::MacroTable::default(),
            recovering: false,
            errors: Vec::new(),
            token_edits: Vec::new(),
            def_sites: crate::macros::DefSites::new(),
            in_case_pattern: false,
            no_cast: false,
            group_depth: 0,
        }
    }

    /// Build a parser that knows the file's macro definitions, so a macro
    /// call inside a `"${...}"` interpolation fragment can be expanded while
    /// the fragment is parsed. Equivalent to [`Parser::new`] when the table
    /// is empty.
    pub fn new_with_macros(tokens: &[Token], macros: crate::macros::MacroTable) -> Self {
        Parser {
            tokens: tokens.to_vec(),
            pos: 0,
            no_struct_literal: false,
            macros,
            recovering: false,
            errors: Vec::new(),
            token_edits: Vec::new(),
            def_sites: crate::macros::DefSites::new(),
            in_case_pattern: false,
            no_cast: false,
            group_depth: 0,
        }
    }

    /// Parse the entire token stream into a [`File`].
    pub fn parse_file(&mut self) -> ParseResult<File> {
        let start_span = self.peek().span.clone();
        let mut items = Vec::new();
        self.skip_separators();
        while !self.is_at_end() {
            let item = self.parse_decl()?;
            items.push(item);
            // Items are separated by newlines, semicolons, or both.
            // Trailing separators are fine.
            self.skip_separators();
        }
        let end_span = self.peek().span.clone();
        Ok(File {
            items,
            span: merge_spans(&start_span, &end_span),
            script: None,
            script_inits: Vec::new(),
        })
    }

    /// Parse the entire token stream, recovering at item boundaries so a
    /// syntax error in one top-level item does not hide errors in the next.
    /// On a failed `parse_decl`, the error is recorded and the parser skips
    /// to the next item-starting keyword before continuing. Returns every
    /// collected parse error when any occurred (the partial item list is
    /// discarded, since a damaged AST would only produce cascade errors
    /// downstream).
    pub fn parse_file_recover(&mut self) -> Result<File, Vec<RavenError>> {
        let (file, errors) = self.parse_file_partial();
        if errors.is_empty() {
            Ok(file)
        } else {
            Err(errors)
        }
    }

    /// Like [`Parser::parse_file_recover`], but keeps the items that parsed
    /// alongside the errors, for tools that work on files being edited.
    pub fn parse_file_partial(&mut self) -> (File, Vec<RavenError>) {
        self.recovering = true;
        let start_span = self.peek().span.clone();
        let mut items = Vec::new();
        self.skip_separators();
        while !self.is_at_end() {
            match self.parse_decl() {
                Ok(item) => {
                    items.push(item);
                }
                Err(e) => {
                    self.errors.push(e);
                    self.recover_to_next_item();
                }
            }
            self.skip_separators();
        }
        // The sink holds both item-level errors (above) and any
        // statement-level errors recovered inside block bodies.
        let mut errors = std::mem::take(&mut self.errors);
        dedup_parse_errors(&mut errors);
        // Recovery can leave the parser short of a `}` it skipped over; an
        // end-of-file error after a real one is noise.
        if errors.len() > 1 {
            let mut first = true;
            errors.retain(|e| {
                let keep =
                    first || !matches!(e, RavenError::Parse(ParseError::UnexpectedEof { .. }, ..));
                first = false;
                keep
            });
        }
        let end_span = self.peek().span.clone();
        let file = File {
            items,
            span: merge_spans(&start_span, &end_span),
            script: None,
            script_inits: Vec::new(),
        };
        (file, errors)
    }

    /// Skip tokens after a failed item parse until the next item-starting
    /// keyword at the top level. Always consumes at least one token so
    /// recovery makes progress, then tracks bracket depth and stops at the
    /// first unambiguous top-level item keyword (`fun`, `struct`, `enum`,
    /// `trait`, `impl`, `extern`, `import`, or a `@` attribute). `let` and
    /// `const` are not sync points because they double as statements inside a
    /// body.
    fn recover_to_next_item(&mut self) {
        if !self.is_at_end() {
            self.advance();
        }
        let mut depth: i32 = 0;
        while !self.is_at_end() {
            let k = self.peek_kind();
            if depth <= 0 && is_item_start(k) {
                break;
            }
            // `class` is a contextual keyword.
            if depth <= 0
                && self.peek_word("class")
                && matches!(self.peek_kind_at(1), TokenKind::Identifier(_))
            {
                break;
            }
            match k {
                TokenKind::LBrace | TokenKind::LParen | TokenKind::LBracket => depth += 1,
                TokenKind::RBrace | TokenKind::RParen | TokenKind::RBracket => depth -= 1,
                _ => {}
            }
            self.advance();
        }
    }

    /// Skip tokens after a failed statement parse until the next statement
    /// boundary inside the current block: a top-level newline or `;` (where
    /// the next statement begins), or the block's own closing `}` (where the
    /// block ends). Consumes at least one token for progress, and tracks
    /// bracket depth so a separator or `}` inside a nested group does not end
    /// recovery early. Leaves the boundary token in place for the block loop.
    fn recover_to_next_stmt(&mut self) {
        if !matches!(self.peek_kind(), TokenKind::RBrace | TokenKind::Eof) {
            self.advance();
        }
        let mut depth: i32 = 0;
        loop {
            match self.peek_kind() {
                TokenKind::Eof => break,
                TokenKind::RBrace if depth == 0 => break,
                TokenKind::Newline | TokenKind::Semi if depth == 0 => break,
                TokenKind::LBrace | TokenKind::LParen | TokenKind::LBracket => {
                    depth += 1;
                    self.advance();
                }
                // A `)` or `]` at depth 0 closes a group the failed statement
                // opened before the error; it does not leave the block.
                TokenKind::RBrace | TokenKind::RParen | TokenKind::RBracket => {
                    depth = (depth - 1).max(0);
                    self.advance();
                }
                _ => {
                    self.advance();
                }
            }
        }
    }

    // ----- token cursor primitives -----

    /// The current token without consuming.
    pub(crate) fn peek(&self) -> &Token {
        &self.tokens[self.pos]
    }

    /// The token `offset` positions ahead of the cursor (0 == current).
    pub(crate) fn peek_at(&self, offset: usize) -> &Token {
        let i = self.pos.saturating_add(offset).min(self.tokens.len() - 1);
        &self.tokens[i]
    }

    /// Kind of the current token, by reference.
    pub(crate) fn peek_kind(&self) -> &TokenKind {
        &self.peek().kind
    }

    /// Kind of the token `offset` ahead of the cursor.
    pub(crate) fn peek_kind_at(&self, offset: usize) -> &TokenKind {
        &self.peek_at(offset).kind
    }

    /// True at the EOF sentinel.
    pub(crate) fn is_at_end(&self) -> bool {
        matches!(self.peek().kind, TokenKind::Eof)
    }

    /// Consume and return the current token.
    pub(crate) fn advance(&mut self) -> Token {
        let t = self.tokens[self.pos].clone();
        if !matches!(t.kind, TokenKind::Eof) {
            self.pos += 1;
        }
        t
    }

    /// Save the cursor position so a trial parse can rewind.
    pub(crate) fn checkpoint(&self) -> usize {
        self.pos
    }

    /// Rewind to a previously saved cursor.
    pub(crate) fn rewind(&mut self, pos: usize) {
        // Undo any in-place token rewrite at or after the rewind point so a
        // failed speculative parse does not leave a `>>` split into a single
        // `>`. Edits before the rewind point were part of already-committed
        // parsing and stay.
        let mut i = 0;
        while i < self.token_edits.len() {
            if self.token_edits[i].0 >= pos {
                let (idx, original) = self.token_edits.remove(i);
                self.tokens[idx] = original;
            } else {
                i += 1;
            }
        }
        self.pos = pos;
    }

    /// If the current token matches `kind`, consume it and return true.
    pub(crate) fn eat(&mut self, kind: &TokenKind) -> bool {
        if std::mem::discriminant(self.peek_kind()) == std::mem::discriminant(kind) {
            self.advance();
            true
        } else {
            false
        }
    }

    /// Consume the current token if it matches `kind`, or raise an
    /// "expected X" error.
    pub(crate) fn expect(&mut self, kind: &TokenKind, expected_name: &str) -> ParseResult<Token> {
        if std::mem::discriminant(self.peek_kind()) == std::mem::discriminant(kind) {
            Ok(self.advance())
        } else {
            Err(self.unexpected(expected_name))
        }
    }

    /// Consume the current token, requiring it to be an identifier, and
    /// return the identifier name plus its span.
    pub(crate) fn expect_ident(&mut self, ctx: &str) -> ParseResult<(String, Span)> {
        let tok = self.peek().clone();
        if let TokenKind::Identifier(name) = tok.kind.clone() {
            self.advance();
            Ok((name, tok.span))
        } else {
            Err(self.unexpected(ctx))
        }
    }

    /// Build an "unexpected token" error referencing the current token.
    pub(crate) fn unexpected(&self, expected: &str) -> RavenError {
        let tok = self.peek();
        if matches!(tok.kind, TokenKind::Eof) {
            if expected == "`}`" {
                if let Some(e) = self.unclosed_brace() {
                    return e;
                }
            }
            RavenError::parse(
                ParseError::UnexpectedEof {
                    expected: expected.to_string(),
                },
                tok.span.clone(),
            )
        } else {
            RavenError::parse(
                ParseError::UnexpectedToken {
                    expected: expected.to_string(),
                    found: describe_token(&tok.kind),
                },
                tok.span.clone(),
            )
        }
    }

    /// At end of file with a `{` left open: point at the `{` that is most
    /// likely missing its `}`. Braces pair up by count, so the culprit is
    /// usually an inner block whose `}` sits at a shallower indent than the
    /// line that opened it; failing that, the innermost unclosed `{`.
    fn unclosed_brace(&self) -> Option<RavenError> {
        let mut indent: std::collections::HashMap<u32, u32> = Default::default();
        let mut open: Vec<usize> = Vec::new();
        let mut mismatched: Vec<usize> = Vec::new();
        for (i, t) in self.tokens.iter().enumerate() {
            if t.span.copy_id() != 0 || matches!(t.kind, TokenKind::Newline | TokenKind::Eof) {
                continue;
            }
            indent.entry(t.span.line).or_insert(t.span.col);
            match t.kind {
                TokenKind::LBrace => open.push(i),
                TokenKind::RBrace => {
                    if let Some(o) = open.pop() {
                        let o_line = self.tokens[o].span.line;
                        if indent[&t.span.line] < indent[&o_line] {
                            mismatched.push(o);
                        }
                    }
                }
                _ => {}
            }
        }
        // A misplaced `}` before the first unclosed block is not the cause.
        let opener = mismatched
            .into_iter()
            .find(|m| open.first().is_none_or(|o| m > o))
            .or_else(|| open.last().copied())?;
        let o = &self.tokens[opener];
        let base = indent.get(&o.span.line).copied().unwrap_or(1);
        let back_out = self.tokens[opener + 1..]
            .iter()
            .filter(|t| t.span.copy_id() == 0 && t.span.line > o.span.line)
            .find(|t| {
                indent.get(&t.span.line) == Some(&t.span.col)
                    && t.span.col <= base
                    && !matches!(t.kind, TokenKind::RBrace | TokenKind::Eof)
            })
            .map(|t| t.span.line);
        let err = RavenError::parse(
            ParseError::Custom("this `{` is never closed".into()),
            o.span.clone(),
        );
        Some(match back_out {
            Some(line) => err.with_hint(format!(
                "the indentation leaves this block at line {line}; add the `}}` before it"
            )),
            None => err.with_hint("add a `}` to close this block"),
        })
    }

    // ----- separator handling -----

    /// Skip any run of `Newline` and `Semi` tokens. Used between items,
    /// between statements, after `,` in flexible separator contexts.
    pub(crate) fn skip_separators(&mut self) {
        while matches!(self.peek_kind(), TokenKind::Newline | TokenKind::Semi) {
            self.advance();
        }
    }

    /// Skip any run of `Newline` tokens only. Used inside expressions
    /// at continuation points.
    pub(crate) fn skip_newlines(&mut self) {
        while matches!(self.peek_kind(), TokenKind::Newline) {
            self.advance();
        }
    }
}

/// Syntax the file being parsed uses, so desugaring can skip the passes for
/// what it does not.
#[derive(Clone, Copy, Default)]
pub(crate) struct Seen {
    pub yields: bool,
    pub comprehensions: bool,
    /// `with`, `try`, or `raise`.
    pub scoped: bool,
}

thread_local! {
    static SEEN: std::cell::Cell<Seen> = const {
        std::cell::Cell::new(Seen {
            yields: false,
            comprehensions: false,
            scoped: false,
        })
    };
}

pub(crate) fn note(f: impl FnOnce(&mut Seen)) {
    SEEN.with(|c| {
        let mut s = c.get();
        f(&mut s);
        c.set(s);
    });
}

pub(crate) fn seen() -> Seen {
    SEEN.with(|c| c.get())
}

fn reset_seen() {
    SEEN.with(|c| c.set(Seen::default()));
}

/// Parse a complete source file from its token slice.
pub fn parse(tokens: &[Token]) -> ParseResult<File> {
    reset_seen();
    let mut file = parse_syntax(tokens)?;
    desugar::desugar(&mut file)?;
    Ok(file)
}

/// Parse without lowering surface syntax, for tools that print source back.
pub fn parse_syntax(tokens: &[Token]) -> ParseResult<File> {
    let mut p = Parser::new(tokens);
    p.parse_file()
}

/// Parse a complete source file, carrying the file's macro definitions so a
/// macro call inside a `"${...}"` interpolation fragment expands.
pub fn parse_with_macros(
    tokens: &[Token],
    macros: crate::macros::MacroTable,
) -> ParseResult<(File, crate::macros::DefSites)> {
    reset_seen();
    let mut p = Parser::new_with_macros(tokens, macros);
    let mut file = p.parse_file()?;
    desugar::desugar(&mut file)?;
    Ok((file, p.def_sites))
}

/// Parse a complete source file with item-level error recovery, carrying the
/// file's macro definitions. Returns every collected parse error when any
/// occurred, so one compile reports several syntax errors.
pub fn parse_with_macros_all(
    tokens: &[Token],
    macros: crate::macros::MacroTable,
) -> Result<(File, crate::macros::DefSites), Vec<RavenError>> {
    reset_seen();
    let mut p = Parser::new_with_macros(tokens, macros);
    let mut file = p.parse_file_recover()?;
    desugar::desugar(&mut file).map_err(|e| vec![e])?;
    Ok((file, p.def_sites))
}

/// Parse with item-level recovery and keep what parsed: the desugared items
/// that parsed cleanly, the macro def-sites, and every error. The file is
/// `None` when desugaring the partial items fails. Used by the language
/// server, which analyzes files while they are being edited.
pub fn parse_with_macros_partial(
    tokens: &[Token],
    macros: crate::macros::MacroTable,
) -> (Option<(File, crate::macros::DefSites)>, Vec<RavenError>) {
    reset_seen();
    let mut p = Parser::new_with_macros(tokens, macros);
    let (mut file, mut errors) = p.parse_file_partial();
    match desugar::desugar(&mut file) {
        Ok(()) => (Some((file, p.def_sites)), errors),
        Err(e) => {
            errors.push(e);
            (None, errors)
        }
    }
}

/// Parse without lowering surface syntax, keeping the items that parsed and
/// the errors.
pub fn parse_syntax_partial(tokens: &[Token]) -> (File, Vec<RavenError>) {
    Parser::new(tokens).parse_file_partial()
}

/// Whether `k` begins an unambiguous top-level item, used as a parser
/// synchronization point during error recovery. `let` and `const` are
/// excluded because they also appear as statements inside a body.
fn is_item_start(k: &TokenKind) -> bool {
    matches!(
        k,
        TokenKind::Fun
            | TokenKind::Struct
            | TokenKind::Enum
            | TokenKind::Trait
            | TokenKind::Impl
            | TokenKind::Extern
            | TokenKind::Import
            | TokenKind::At
    )
}

/// Drop duplicate parse diagnostics, keeping the first occurrence. Two errors
/// at the same span with the same message are duplicates.
fn dedup_parse_errors(errors: &mut Vec<RavenError>) {
    let mut seen: std::collections::HashSet<(std::path::PathBuf, usize, usize, String)> =
        std::collections::HashSet::new();
    errors.retain(|e| {
        let s = e.span();
        seen.insert((s.file.to_path_buf(), s.start, s.end, format!("{}", e)))
    });
}

/// Merge two spans into one covering both. Both must come from the same
/// source file.
pub(crate) fn merge_spans(a: &Span, b: &Span) -> Span {
    Span::new(
        a.file.clone(),
        a.start.min(b.start),
        a.end.max(b.end),
        a.line,
        a.col,
    )
}

/// Human readable label for a token kind, used in error messages.
pub fn describe_token(kind: &TokenKind) -> String {
    match kind {
        TokenKind::Identifier(s) => format!("identifier `{}`", s),
        TokenKind::IntLit(n) => format!("integer `{}`", n),
        TokenKind::IntMinMagnitude => "integer `9223372036854775808`".to_string(),
        TokenKind::FloatLit(n) => format!("float `{}`", n),
        TokenKind::StringLit(_) => "string literal".to_string(),
        TokenKind::BlockStringLit(_) => "block string literal".to_string(),
        TokenKind::CharLit(_) => "char literal".to_string(),
        TokenKind::CStringLit(_) => "c-string literal".to_string(),
        TokenKind::Let => "`let`".to_string(),
        TokenKind::Const => "`const`".to_string(),
        TokenKind::Fun => "`fun`".to_string(),
        TokenKind::Return => "`return`".to_string(),
        TokenKind::If => "`if`".to_string(),
        TokenKind::Else => "`else`".to_string(),
        TokenKind::While => "`while`".to_string(),
        TokenKind::For => "`for`".to_string(),
        TokenKind::Loop => "`loop`".to_string(),
        TokenKind::In => "`in`".to_string(),
        TokenKind::Break => "`break`".to_string(),
        TokenKind::Continue => "`continue`".to_string(),
        TokenKind::Match => "`match`".to_string(),
        TokenKind::Struct => "`struct`".to_string(),
        TokenKind::Trait => "`trait`".to_string(),
        TokenKind::Impl => "`impl`".to_string(),
        TokenKind::Enum => "`enum`".to_string(),
        TokenKind::Import => "`import`".to_string(),
        TokenKind::As => "`as`".to_string(),
        TokenKind::Extern => "`extern`".to_string(),
        TokenKind::Defer => "`defer`".to_string(),
        TokenKind::Spawn => "`spawn`".to_string(),
        TokenKind::True => "`true`".to_string(),
        TokenKind::False => "`false`".to_string(),
        TokenKind::SelfLower => "`self`".to_string(),
        TokenKind::SelfUpper => "`Self`".to_string(),
        TokenKind::Plus => "`+`".to_string(),
        TokenKind::Minus => "`-`".to_string(),
        TokenKind::Star => "`*`".to_string(),
        TokenKind::StarStar => "`**`".to_string(),
        TokenKind::StarStarEq => "`**=`".to_string(),
        TokenKind::Slash => "`/`".to_string(),
        TokenKind::Percent => "`%`".to_string(),
        TokenKind::PlusEq => "`+=`".to_string(),
        TokenKind::MinusEq => "`-=`".to_string(),
        TokenKind::StarEq => "`*=`".to_string(),
        TokenKind::SlashEq => "`/=`".to_string(),
        TokenKind::PercentEq => "`%=`".to_string(),
        TokenKind::EqEq => "`==`".to_string(),
        TokenKind::NotEq => "`!=`".to_string(),
        TokenKind::Lt => "`<`".to_string(),
        TokenKind::Gt => "`>`".to_string(),
        TokenKind::LtEq => "`<=`".to_string(),
        TokenKind::GtEq => "`>=`".to_string(),
        TokenKind::AndAnd => "`and`".to_string(),
        TokenKind::OrOr => "`or`".to_string(),
        TokenKind::Bang => "`!`".to_string(),
        TokenKind::Amp => "`&`".to_string(),
        TokenKind::Pipe => "`|`".to_string(),
        TokenKind::Caret => "`^`".to_string(),
        TokenKind::Tilde => "`~`".to_string(),
        TokenKind::Shl => "`<<`".to_string(),
        TokenKind::Shr => "`>>`".to_string(),
        TokenKind::AmpEq => "`&=`".to_string(),
        TokenKind::PipeEq => "`|=`".to_string(),
        TokenKind::CaretEq => "`^=`".to_string(),
        TokenKind::ShlEq => "`<<=`".to_string(),
        TokenKind::ShrEq => "`>>=`".to_string(),
        TokenKind::Eq => "`=`".to_string(),
        TokenKind::DotDot => "`..`".to_string(),
        TokenKind::DotDotEq => "`..=`".to_string(),
        TokenKind::DotDotDot => "`...`".to_string(),
        TokenKind::Question => "`?`".to_string(),
        TokenKind::Arrow => "`->`".to_string(),
        TokenKind::FatArrow => "`=>`".to_string(),
        TokenKind::ColonColon => "`::`".to_string(),
        TokenKind::Dot => "`.`".to_string(),
        TokenKind::LParen => "`(`".to_string(),
        TokenKind::RParen => "`)`".to_string(),
        TokenKind::LBrace => "`{`".to_string(),
        TokenKind::RBrace => "`}`".to_string(),
        TokenKind::LBracket => "`[`".to_string(),
        TokenKind::RBracket => "`]`".to_string(),
        TokenKind::Comma => "`,`".to_string(),
        TokenKind::Semi => "`;`".to_string(),
        TokenKind::Colon => "`:`".to_string(),
        TokenKind::At => "`@`".to_string(),
        TokenKind::Dollar => "`$`".to_string(),
        TokenKind::Newline => "newline".to_string(),
        TokenKind::Eof => "end of file".to_string(),
    }
}

impl Parser {
    /// An error for syntax Raven no longer accepts, naming what replaced it.
    pub(crate) fn legacy(&self, old: &str, new: &str) -> RavenError {
        RavenError::parse(
            ParseError::Custom(format!("{old} is not Raven syntax; {new}")),
            self.peek().span.clone(),
        )
    }

    /// A `:` where a Python block would start.
    pub(crate) fn colon_block(&self, example: &str) -> RavenError {
        RavenError::parse(
            ParseError::Custom(format!(
                "Raven blocks use braces, not `:` and indentation: write `{example}`"
            )),
            self.peek().span.clone(),
        )
    }

    /// An error at the current token with a plain message.
    pub(crate) fn custom(&self, msg: impl Into<String>) -> RavenError {
        RavenError::parse(ParseError::Custom(msg.into()), self.peek().span.clone())
    }

    /// A Python spelling Raven writes differently: name both.
    pub(crate) fn python_form(&self, python: &str, raven: &str) -> RavenError {
        RavenError::parse(
            ParseError::Custom(format!("{python} is Python; in Raven {raven}")),
            self.peek().span.clone(),
        )
    }
}
