//! Statement parsing inside block bodies.

use crate::ast::{AssignOp, Block, Expr, ExprKind, MatchArm, Pattern, PatternKind, Stmt, StmtKind};
use crate::error::{ParseError, RavenError};
use crate::lexer::TokenKind;

use super::{merge_spans, ParseResult, Parser};

impl Parser {
    /// `del xs[i]` and `del d[k]` remove the item, as in Python; `del xs[a:b]`
    /// assigns an empty list to the slice.
    fn parse_del(&mut self) -> ParseResult<Stmt> {
        let start = self.advance().span;
        let target = self.parse_expr()?;
        let span = merge_spans(&start, &target.span);
        let target_span = target.span.clone();
        let ExprKind::Index { receiver, index } = target.into_kind() else {
            return Err(RavenError::parse(
                ParseError::Custom(
                    "`del` removes an item: write `del xs[i]` or `del d[key]`".into(),
                ),
                target_span,
            )
            .with_hint("a name cannot be deleted; let it go out of scope"));
        };
        let at = |s: &crate::span::Span| s.in_copy(crate::span::next_copy_id());
        let kind = if matches!(index.kind, ExprKind::Range { .. }) {
            let empty = Expr {
                kind: ExprKind::Array(Vec::new()),
                span: at(&span),
            };
            StmtKind::Assign {
                target: Expr {
                    kind: ExprKind::Index { receiver, index },
                    span: target_span,
                },
                op: AssignOp::Assign,
                value: empty,
            }
        } else {
            StmtKind::Expr(Expr {
                kind: ExprKind::MethodCall {
                    receiver,
                    name: "__delitem".into(),
                    generics: Vec::new(),
                    args: vec![*index],
                },
                span: at(&span),
            })
        };
        Ok(Stmt { kind, span })
    }

    /// Parse one statement.
    pub(crate) fn parse_stmt(&mut self) -> ParseResult<Stmt> {
        let start_span = self.peek().span.clone();
        match self.peek_kind() {
            TokenKind::Let => self.parse_let_stmt(false),
            TokenKind::Identifier(w)
                if w == "var"
                    && matches!(
                        self.peek_kind_at(1),
                        TokenKind::Identifier(_) | TokenKind::LParen
                    ) =>
            {
                self.parse_let_stmt(true)
            }
            TokenKind::Const => Err(self.legacy("`const`", "declare it with `let`")),
            TokenKind::Fun if matches!(self.peek_kind_at(1), TokenKind::Identifier(_)) => {
                let f = self.parse_function(false)?;
                Ok(Stmt {
                    span: f.span.clone(),
                    kind: StmtKind::Fun(Box::new(f)),
                })
            }
            TokenKind::Identifier(w)
                if w == "del" && matches!(self.peek_kind_at(1), TokenKind::Identifier(_)) =>
            {
                self.parse_del()
            }
            TokenKind::Identifier(w)
                if w == "pass"
                    && matches!(
                        self.peek_kind_at(1),
                        TokenKind::Newline | TokenKind::Semi | TokenKind::RBrace | TokenKind::Eof
                    ) =>
            {
                let tok = self.advance();
                Ok(Stmt {
                    kind: StmtKind::Pass,
                    span: tok.span,
                })
            }
            TokenKind::Identifier(w)
                if w == "try" && matches!(self.peek_kind_at(1), TokenKind::Colon) =>
            {
                Err(self.colon_block("try { ... }"))
            }
            TokenKind::Identifier(w)
                if w == "try" && matches!(self.peek_kind_at(1), TokenKind::LBrace) =>
            {
                self.parse_try()
            }
            TokenKind::Identifier(w)
                if w == "with"
                    && !matches!(
                        self.peek_kind_at(1),
                        TokenKind::Eq | TokenKind::Dot | TokenKind::Colon | TokenKind::LParen
                    ) =>
            {
                self.parse_with()
            }
            TokenKind::Identifier(w)
                if w == "raise"
                    && !matches!(
                        self.peek_kind_at(1),
                        TokenKind::Eq
                            | TokenKind::Dot
                            | TokenKind::Colon
                            | TokenKind::Newline
                            | TokenKind::Semi
                            | TokenKind::RBrace
                            | TokenKind::Eof
                    ) =>
            {
                self.advance();
                super::note(|s| s.scoped = true);
                let value = self.parse_expr()?;
                Ok(Stmt {
                    span: merge_spans(&start_span, &value.span),
                    kind: StmtKind::Raise(value),
                })
            }
            TokenKind::Identifier(w)
                if w == "yield"
                    && !matches!(
                        self.peek_kind_at(1),
                        TokenKind::Eq | TokenKind::Dot | TokenKind::Colon
                    ) =>
            {
                self.advance();
                super::note(|s| s.yields = true);
                if matches!(
                    self.peek_kind(),
                    TokenKind::Newline | TokenKind::Semi | TokenKind::RBrace | TokenKind::Eof
                ) {
                    return Err(RavenError::parse(
                        ParseError::Custom("`yield` needs a value: `yield x`".into()),
                        start_span,
                    ));
                }
                if matches!(self.peek_kind(), TokenKind::Identifier(w) if w == "from") {
                    // `yield from xs` rides as a `from:` marker until the
                    // generator lowering expands it to a loop.
                    self.advance();
                    let iter = self.parse_expr()?;
                    let span = merge_spans(&start_span, &iter.span);
                    return Ok(Stmt {
                        kind: StmtKind::Yield(Expr {
                            kind: ExprKind::NamedArg {
                                name: "from".into(),
                                value: Box::new(iter),
                            },
                            span: span.in_copy(crate::span::next_copy_id()),
                        }),
                        span,
                    });
                }
                let value = self.parse_expr()?;
                Ok(Stmt {
                    span: merge_spans(&start_span, &value.span),
                    kind: StmtKind::Yield(value),
                })
            }
            TokenKind::Identifier(w)
                if w == "assert"
                    && !matches!(
                        self.peek_kind_at(1),
                        TokenKind::Eq
                            | TokenKind::Dot
                            | TokenKind::Newline
                            | TokenKind::Semi
                            | TokenKind::RBrace
                            | TokenKind::Eof
                    ) =>
            {
                self.advance();
                let cond = self.parse_expr()?;
                let message = if matches!(self.peek_kind(), TokenKind::Comma) {
                    self.advance();
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                let end = message.as_ref().unwrap_or(&cond).span.clone();
                let text = match &cond.kind {
                    crate::ast::ExprKind::Paren(inner) => crate::format::expr_text(inner),
                    _ => crate::format::expr_text(&cond),
                };
                Ok(Stmt {
                    span: merge_spans(&start_span, &end),
                    kind: StmtKind::Assert {
                        cond,
                        message,
                        text,
                    },
                })
            }
            TokenKind::Return => {
                self.advance();
                if matches!(
                    self.peek_kind(),
                    TokenKind::Newline | TokenKind::Semi | TokenKind::RBrace | TokenKind::Eof
                ) {
                    return Ok(Stmt {
                        kind: StmtKind::Return(None),
                        span: start_span,
                    });
                }
                let value = self.parse_expr_list()?;
                let span = merge_spans(&start_span, &value.span);
                Ok(Stmt {
                    kind: StmtKind::Return(Some(value)),
                    span,
                })
            }
            TokenKind::Break => {
                self.advance();
                if matches!(
                    self.peek_kind(),
                    TokenKind::Newline | TokenKind::Semi | TokenKind::RBrace | TokenKind::Eof
                ) {
                    return Ok(Stmt {
                        kind: StmtKind::Break(None),
                        span: start_span,
                    });
                }
                let value = self.parse_expr()?;
                let span = merge_spans(&start_span, &value.span);
                Ok(Stmt {
                    kind: StmtKind::Break(Some(value)),
                    span,
                })
            }
            TokenKind::Continue => {
                let tok = self.advance();
                Ok(Stmt {
                    kind: StmtKind::Continue,
                    span: tok.span,
                })
            }
            TokenKind::LBrace => {
                let value = self.parse_block_or_expr()?;
                let span = value.span.clone();
                Ok(Stmt {
                    kind: StmtKind::Expr(value),
                    span,
                })
            }
            TokenKind::Defer => {
                self.advance();
                let value = self.parse_block_or_expr()?;
                let span = merge_spans(&start_span, &value.span);
                Ok(Stmt {
                    kind: StmtKind::Defer(value),
                    span,
                })
            }
            TokenKind::Spawn => {
                self.advance();
                let value = if matches!(self.peek_kind(), TokenKind::LBrace) {
                    let block = self.parse_block()?;
                    let span = block.span.clone();
                    Expr {
                        kind: ExprKind::Lambda {
                            params: Vec::new(),
                            ret: None,
                            body: crate::ast::LambdaBody::Block(block),
                            params_inferred: false,
                        },
                        span,
                    }
                } else {
                    self.parse_expr()?
                };
                let span = merge_spans(&start_span, &value.span);
                Ok(Stmt {
                    kind: StmtKind::Spawn(value),
                    span,
                })
            }
            _ => self.parse_expr_or_assign_stmt(),
        }
    }

    /// Parse a `let` (`mutable = true`) or `const` (`mutable = false`) local
    /// binding statement. Both require an initializer inside a function body.
    pub(super) fn parse_let_stmt(&mut self, mutable: bool) -> ParseResult<Stmt> {
        if matches!(self.peek_kind_at(1), TokenKind::Star)
            || (matches!(
                self.peek_kind_at(1),
                TokenKind::Identifier(_) | TokenKind::LParen
            ) && self.comma_before_eq())
        {
            return self.parse_let_unpack(mutable);
        }
        if !matches!(self.peek_kind_at(2), TokenKind::Colon | TokenKind::Eq) {
            return self.parse_let_else(mutable);
        }
        let start = self.advance().span;
        let (name, _name_span) = self.expect_ident("identifier")?;
        let ty = if self.eat(&TokenKind::Colon) {
            Some(self.parse_type()?)
        } else {
            None
        };
        // Inside a function, the initializer is required.
        if !matches!(self.peek_kind(), TokenKind::Eq) {
            return Err(RavenError::parse(
                ParseError::UnexpectedToken {
                    expected: "`=`".to_string(),
                    found: super::describe_token(self.peek_kind()),
                },
                self.peek().span.clone(),
            ));
        }
        self.advance(); // =
        self.skip_newlines();
        let init = self.parse_expr()?;
        let span = merge_spans(&start, &init.span);
        Ok(Stmt {
            kind: StmtKind::Let {
                name,
                ty,
                init: Some(init),
                mutable,
            },
            span,
        })
    }

    /// `let P = e else { .. }` as `let x = match e { P -> x, _ -> { .. } }`.
    fn parse_let_else(&mut self, mutable: bool) -> ParseResult<Stmt> {
        let start = self.advance().span;
        let pattern = self.parse_pattern()?;
        self.expect(&TokenKind::Eq, "`=`")?;
        self.skip_newlines();
        if matches!(
            pattern.kind,
            PatternKind::Tuple { name: None, .. } | PatternKind::List { .. }
        ) {
            let init = self.parse_expr_list()?;
            if !matches!(self.peek_kind(), TokenKind::Else) {
                let span = merge_spans(&start, &init.span);
                return Ok(Stmt {
                    kind: StmtKind::LetTuple {
                        pattern,
                        init,
                        mutable,
                    },
                    span,
                });
            }
            if matches!(pattern.kind, PatternKind::List { .. }) {
                return self.finish_let_else(start, pattern, init, mutable);
            }
            return Err(RavenError::parse(
                ParseError::Custom("a tuple pattern always matches; drop the `else`".into()),
                self.peek().span.clone(),
            ));
        }
        let init = self.parse_expr_no_struct()?;
        self.finish_let_else(start, pattern, init, mutable)
    }

    fn finish_let_else(
        &mut self,
        start: crate::span::Span,
        pattern: Pattern,
        init: Expr,
        mutable: bool,
    ) -> ParseResult<Stmt> {
        if !self.eat(&TokenKind::Else) {
            return Err(RavenError::parse(
                ParseError::UnexpectedToken {
                    expected: "`else` after a pattern `let`".to_string(),
                    found: super::describe_token(self.peek_kind()),
                },
                self.peek().span.clone(),
            ));
        }
        let else_block = self.parse_block()?;
        let span = merge_spans(&start, &else_block.span);
        let mut names = Vec::new();
        pattern_bindings(&pattern, &mut names);
        let else_span = else_block.span.clone();
        let else_arm = MatchArm {
            pattern: Pattern {
                kind: PatternKind::Wildcard,
                span: start.clone(),
            },
            guard: None,
            span: else_span.clone(),
            body: Expr {
                kind: ExprKind::Block(else_block),
                span: else_span,
            },
        };
        match names.len() {
            0 => {
                let unit = Expr {
                    kind: ExprKind::Block(Block {
                        stmts: Vec::new(),
                        trailing: None,
                        span: pattern.span.clone(),
                    }),
                    span: pattern.span.clone(),
                };
                let m = Expr {
                    kind: ExprKind::Match {
                        scrutinee: Box::new(init),
                        arms: vec![
                            MatchArm {
                                span: pattern.span.clone(),
                                pattern,
                                guard: None,
                                body: unit,
                            },
                            else_arm,
                        ],
                    },
                    span: span.clone(),
                };
                Ok(Stmt {
                    kind: StmtKind::Expr(m),
                    span,
                })
            }
            1 => {
                let name = names.remove(0);
                let value = Expr {
                    kind: ExprKind::Ident {
                        name: name.clone(),
                        generics: Vec::new(),
                    },
                    span: start.clone(),
                };
                let m = Expr {
                    kind: ExprKind::Match {
                        scrutinee: Box::new(init),
                        arms: vec![
                            MatchArm {
                                span: pattern.span.clone(),
                                pattern,
                                guard: None,
                                body: value,
                            },
                            else_arm,
                        ],
                    },
                    span: span.clone(),
                };
                Ok(Stmt {
                    kind: StmtKind::Let {
                        name,
                        ty: None,
                        init: Some(m),
                        mutable,
                    },
                    span,
                })
            }
            _ => Err(RavenError::parse(
                ParseError::Custom(
                    "a pattern `let ... else` can bind one name; match the value instead".into(),
                ),
                pattern.span.clone(),
            )),
        }
    }

    /// `try { } except { }`. Recovery skips the `try` block; an `except`
    /// clause after it parses as a name and a block, so it adds no error.
    /// `with a as x, b { ... }`
    fn parse_with(&mut self) -> ParseResult<Stmt> {
        let start = self.advance().span;
        super::note(|s| s.scoped = true);
        let mut items = Vec::new();
        loop {
            self.no_cast = true;
            let value = self.parse_expr_no_struct();
            self.no_cast = false;
            let value = value?;
            let name = if self.eat(&TokenKind::As) {
                Some(self.expect_ident("a name after `as`")?.0)
            } else {
                None
            };
            items.push(crate::ast::WithItem { value, name });
            if !self.eat(&TokenKind::Comma) {
                break;
            }
            self.skip_newlines();
        }
        if matches!(self.peek_kind(), TokenKind::Colon) {
            return Err(self.colon_block("with x as y { ... }"));
        }
        let body = self.parse_block()?;
        Ok(Stmt {
            span: merge_spans(&start, &body.span),
            kind: StmtKind::With { items, body },
        })
    }

    /// `try { ... } except e { ... } finally { ... }`
    fn parse_try(&mut self) -> ParseResult<Stmt> {
        let start = self.advance().span;
        super::note(|s| s.scoped = true);
        let body = self.parse_block()?;
        let mut end = body.span.clone();
        let mut handlers = Vec::new();
        let mut finally = None;
        loop {
            let save = self.pos;
            self.skip_newlines();
            if self.peek_word("except") {
                let at = self.advance().span;
                let mut kind = None;
                let (pattern, guard) = if let TokenKind::StringLit(k) = self.peek_kind().clone() {
                    let lit = self.advance().span;
                    kind = Some(k);
                    let name = if self.eat(&TokenKind::As) {
                        self.expect_ident("a name after `as`")?.0
                    } else {
                        format!("__except${}", crate::span::next_copy_id())
                    };
                    let pattern = Pattern {
                        kind: PatternKind::Ident(name),
                        span: lit,
                    };
                    (pattern, None)
                } else if matches!(self.peek_kind(), TokenKind::LBrace) {
                    let pattern = Pattern {
                        kind: PatternKind::Wildcard,
                        span: at.clone(),
                    };
                    (pattern, None)
                } else {
                    self.in_case_pattern = true;
                    let pattern = self.parse_pattern();
                    self.in_case_pattern = false;
                    let pattern = pattern?;
                    let guard = if self.eat(&TokenKind::If) {
                        Some(self.parse_expr_no_struct()?)
                    } else {
                        None
                    };
                    (pattern, guard)
                };
                let block = self.parse_block()?;
                end = block.span.clone();
                handlers.push(crate::ast::ExceptArm {
                    kind,
                    pattern,
                    guard,
                    span: merge_spans(&at, &block.span),
                    body: block,
                });
                continue;
            }
            if self.peek_word("finally") {
                self.advance();
                let block = self.parse_block()?;
                end = block.span.clone();
                finally = Some(block);
            } else {
                self.pos = save;
            }
            break;
        }
        if handlers.is_empty() && finally.is_none() {
            return Err(RavenError::parse(
                ParseError::Custom("`try` needs an `except` or `finally` block".into()),
                start,
            ));
        }
        Ok(Stmt {
            span: merge_spans(&start, &end),
            kind: StmtKind::Try {
                body,
                handlers,
                finally,
            },
        })
    }

    fn parse_expr_or_assign_stmt(&mut self) -> ParseResult<Stmt> {
        let expr = if self.comma_before_eq() {
            self.parse_expr_list()?
        } else {
            self.parse_expr()?
        };
        let op = match self.peek_kind() {
            TokenKind::Eq => Some(AssignOp::Assign),
            TokenKind::PlusEq => Some(AssignOp::Add),
            TokenKind::MinusEq => Some(AssignOp::Sub),
            TokenKind::StarEq => Some(AssignOp::Mul),
            TokenKind::SlashEq => Some(AssignOp::Div),
            TokenKind::PercentEq => Some(AssignOp::Mod),
            TokenKind::AmpEq => Some(AssignOp::BitAnd),
            TokenKind::PipeEq => Some(AssignOp::BitOr),
            TokenKind::CaretEq => Some(AssignOp::BitXor),
            TokenKind::ShlEq => Some(AssignOp::Shl),
            TokenKind::ShrEq => Some(AssignOp::Shr),
            TokenKind::StarStarEq => Some(AssignOp::Pow),
            _ => None,
        };
        let Some(op) = op else {
            let span = expr.span.clone();
            return Ok(Stmt {
                kind: StmtKind::Expr(expr),
                span,
            });
        };
        // Validate LValue shape.
        if !is_valid_lvalue(&expr) {
            return Err(RavenError::parse(
                ParseError::InvalidAssignmentTarget,
                expr.span.clone(),
            ));
        }
        self.advance();
        self.skip_newlines();
        if !matches!(op, AssignOp::Assign) {
            let value = self.parse_expr()?;
            let span = merge_spans(&expr.span, &value.span);
            return Ok(Stmt {
                kind: StmtKind::Assign {
                    target: expr,
                    op,
                    value,
                },
                span,
            });
        }
        let mut value = self.parse_expr_list()?;
        if matches!(self.peek_kind(), TokenKind::Eq) {
            // `a = b = value`
            let mut targets = vec![expr];
            while matches!(self.peek_kind(), TokenKind::Eq) {
                if !is_valid_lvalue(&value) {
                    return Err(RavenError::parse(
                        ParseError::InvalidAssignmentTarget,
                        value.span.clone(),
                    ));
                }
                self.advance();
                self.skip_newlines();
                let next = self.parse_expr_list()?;
                targets.push(std::mem::replace(&mut value, next));
            }
            let span = merge_spans(&targets[0].span, &value.span);
            return Ok(Stmt {
                kind: StmtKind::ChainAssign { targets, value },
                span,
            });
        }
        let span = merge_spans(&expr.span, &value.span);
        Ok(Stmt {
            kind: StmtKind::Assign {
                target: expr,
                op,
                value,
            },
            span,
        })
    }
}

impl Parser {
    /// `let a, b = ...`, `let first, *rest = ...`, or `let (a, b), c = ...`.
    fn parse_let_unpack(&mut self, mutable: bool) -> ParseResult<Stmt> {
        let start = self.advance().span;
        let mut prefix = Vec::new();
        let mut rest: Option<Box<Pattern>> = None;
        let mut suffix = Vec::new();
        loop {
            if matches!(self.peek_kind(), TokenKind::Star) {
                let star = self.advance();
                if rest.is_some() {
                    return Err(self.custom("only one `*name` may appear in an unpacking"));
                }
                let (name, span) = self.expect_ident("a name or `_` after `*`")?;
                let span = merge_spans(&star.span, &span);
                let kind = if name == "_" {
                    PatternKind::Wildcard
                } else {
                    PatternKind::Ident(name)
                };
                rest = Some(Box::new(Pattern { kind, span }));
            } else {
                let p = self.parse_pattern()?;
                if rest.is_some() {
                    suffix.push(p);
                } else {
                    prefix.push(p);
                }
            }
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        let first = prefix
            .first()
            .map(|p| p.span.clone())
            .or_else(|| rest.as_ref().map(|r| r.span.clone()))
            .unwrap_or_else(|| start.clone());
        let last = suffix
            .last()
            .map(|p| p.span.clone())
            .or_else(|| rest.as_ref().map(|r| r.span.clone()))
            .or_else(|| prefix.last().map(|p| p.span.clone()))
            .unwrap_or_else(|| start.clone());
        let span = merge_spans(&first, &last);
        let pattern = if rest.is_some() {
            Pattern {
                kind: PatternKind::List {
                    prefix,
                    rest,
                    suffix,
                },
                span,
            }
        } else {
            Pattern {
                kind: PatternKind::Tuple {
                    name: None,
                    elements: prefix,
                },
                span,
            }
        };
        self.expect(&TokenKind::Eq, "`=`")?;
        self.skip_newlines();
        let init = self.parse_expr_list()?;
        let span = merge_spans(&start, &init.span);
        Ok(Stmt {
            kind: StmtKind::LetTuple {
                pattern,
                init,
                mutable,
            },
            span,
        })
    }

    /// `a, b` as the tuple `(a, b)`, or a single expression.
    pub(crate) fn parse_expr_list(&mut self) -> ParseResult<Expr> {
        let first = self.parse_expr()?;
        if !matches!(self.peek_kind(), TokenKind::Comma) {
            return Ok(first);
        }
        let mut items = vec![first];
        while self.eat(&TokenKind::Comma) {
            if matches!(
                self.peek_kind(),
                TokenKind::Newline | TokenKind::Semi | TokenKind::RBrace | TokenKind::Eof
            ) {
                break;
            }
            items.push(self.parse_expr()?);
        }
        let span = merge_spans(&items[0].span, &items[items.len() - 1].span);
        Ok(Expr {
            kind: ExprKind::Tuple(items),
            span,
        })
    }

    /// A `,` at bracket depth zero before an `=` on this line.
    pub(super) fn comma_before_eq(&self) -> bool {
        let mut depth = 0i32;
        let mut comma = false;
        let mut i = 0;
        loop {
            match self.peek_kind_at(i) {
                TokenKind::Newline
                | TokenKind::Semi
                | TokenKind::Eof
                | TokenKind::LBrace
                | TokenKind::RBrace => return false,
                TokenKind::LParen | TokenKind::LBracket => depth += 1,
                TokenKind::RParen | TokenKind::RBracket => {
                    depth -= 1;
                    if depth < 0 {
                        return false;
                    }
                }
                TokenKind::Comma if depth == 0 => comma = true,
                TokenKind::Eq if depth == 0 => return comma,
                _ => {}
            }
            i += 1;
        }
    }
}

/// True when `expr` is a syntactically valid assignment target.
///
/// A target is a place rooted in a name: a plain identifier or `self`,
/// optionally followed by any chain of field accesses (`a.b.c`) and
/// indexes (`xs[i]`, `obj.items[k]`). Literals, calls, and other value
/// producing expressions are rejected. The receiver of a field or index
/// in a target position is itself a target, so nesting is checked
/// recursively.
fn is_valid_lvalue(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Ident { .. } | ExprKind::SelfLower => true,
        // `self.doc().lang = x` stores into the object the call returns.
        ExprKind::Field { receiver, .. } => {
            let mut inner = &**receiver;
            while let ExprKind::Paren(x) = &inner.kind {
                inner = x;
            }
            is_valid_lvalue(receiver)
                || matches!(
                    inner.kind,
                    ExprKind::Call { .. } | ExprKind::MethodCall { .. }
                )
        }
        ExprKind::Index { receiver, .. } => is_valid_lvalue(receiver),
        ExprKind::Paren(inner) => is_valid_lvalue(inner),
        ExprKind::Tuple(items) => !items.is_empty() && items.iter().all(is_valid_lvalue),
        _ => false,
    }
}

fn pattern_bindings(p: &Pattern, out: &mut Vec<String>) {
    match &p.kind {
        PatternKind::Ident(n) => {
            if !n.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
                out.push(n.clone());
            }
        }
        PatternKind::Tuple { elements, .. } => {
            for e in elements {
                pattern_bindings(e, out);
            }
        }
        PatternKind::Struct { fields, .. } => {
            for f in fields {
                match &f.pattern {
                    Some(sub) => pattern_bindings(sub, out),
                    None => out.push(f.name.clone()),
                }
            }
        }
        _ => {}
    }
}

/// `spawn work(i, f(x))`, as in Go: the arguments (and the parts of a
/// receiver that run code) are evaluated in order where the `spawn` runs,
/// then the call itself runs in the new goroutine.
pub(super) fn spawn_call(call: Expr, span: crate::span::Span) -> Stmt {
    let fresh = |s: &crate::span::Span| s.in_copy(crate::span::next_copy_id());
    let (mut lets, closure) = spawn_parts(call, false);
    let spawn = Stmt {
        kind: StmtKind::Spawn(closure),
        span: span.clone(),
    };
    if lets.is_empty() {
        return spawn;
    }
    lets.push(spawn);
    let block_span = fresh(&span);
    Stmt {
        kind: StmtKind::Expr(Expr {
            kind: ExprKind::Block(Block {
                stmts: lets,
                trailing: None,
                span: block_span.clone(),
            }),
            span: block_span,
        }),
        span,
    }
}

/// The hoisted argument `let`s of `spawn call` and the closure that makes
/// the call in the new goroutine. With `value`, the closure returns what the
/// call returns.
pub(super) fn spawn_parts(mut call: Expr, value: bool) -> (Vec<Stmt>, Expr) {
    let fresh = |s: &crate::span::Span| s.in_copy(crate::span::next_copy_id());
    let mut h = Hoist {
        id: crate::span::next_copy_id(),
        lets: Vec::new(),
        names: false,
    };
    // Names are captured when the closure is created, after every hoisted
    // argument has run. Once anything is hoisted, names are hoisted too, so
    // a later argument cannot change an earlier one.
    let effects = match &call.kind {
        ExprKind::Call { callee, args } => has_effects(callee) || args.iter().any(has_effects),
        ExprKind::MethodCall { receiver, args, .. } => {
            has_effects(receiver) || args.iter().any(has_effects)
        }
        _ => false,
    };
    h.names = effects;
    match &mut call.kind {
        ExprKind::Call { callee, args } => {
            // `spawn make_task()(x)`: the function value is computed here too.
            if has_effects(callee) {
                h.temp(callee);
            }
            for a in args.iter_mut() {
                h.arg(a);
            }
        }
        ExprKind::MethodCall { receiver, args, .. } => {
            h.receiver(receiver);
            for a in args.iter_mut() {
                h.arg(a);
            }
        }
        _ => {}
    }
    let lets = std::mem::take(&mut h.lets);
    let body_span = fresh(&call.span);
    let closure = Expr {
        kind: ExprKind::Lambda {
            params: Vec::new(),
            ret: None,
            body: if value {
                crate::ast::LambdaBody::Expr(Box::new(call))
            } else {
                crate::ast::LambdaBody::Block(Block {
                    stmts: vec![Stmt {
                        span: body_span.clone(),
                        kind: StmtKind::Expr(call),
                    }],
                    trailing: None,
                    span: body_span.clone(),
                })
            },
            params_inferred: false,
        },
        span: fresh(&body_span),
    };
    (lets, closure)
}

/// Whether evaluating `e` runs code (a call, a block, an assignment), as
/// opposed to reading names, fields, indexes, and literals.
pub(super) fn has_effects(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Ident { .. }
        | ExprKind::SelfLower
        | ExprKind::Int(_)
        | ExprKind::Float(_)
        | ExprKind::Bool(_)
        | ExprKind::Char(_)
        | ExprKind::Str(_)
        | ExprKind::Lambda { .. } => false,
        ExprKind::Field { receiver, .. } => has_effects(receiver),
        // Indexing a class runs its `index` method.
        ExprKind::Paren(inner) => has_effects(inner),
        ExprKind::NamedArg { value, .. } => has_effects(value),
        ExprKind::Array(items) | ExprKind::Tuple(items) | ExprKind::SetLit(items) => {
            items.iter().any(has_effects)
        }
        ExprKind::MapLit(pairs) => pairs.iter().any(|(k, v)| has_effects(k) || has_effects(v)),
        _ => true,
    }
}

/// The `let` temporaries a spawned call's arguments are evaluated into.
struct Hoist {
    id: usize,
    lets: Vec<Stmt>,
    /// Also hoist plain names and field reads, to keep left-to-right values.
    names: bool,
}

impl Hoist {
    fn take(e: &mut Expr) -> Expr {
        let placeholder = Expr {
            kind: ExprKind::Bool(false),
            span: e.span.clone(),
        };
        std::mem::replace(e, placeholder)
    }

    /// Evaluate `e` now into a fresh local and leave a read of it in place.
    fn temp(&mut self, e: &mut Expr) {
        let value = Self::take(e);
        let name = format!("__spawn${}_{}", self.id, self.lets.len());
        let at = value.span.in_copy(crate::span::next_copy_id());
        self.lets.push(Stmt {
            span: at.clone(),
            kind: StmtKind::Let {
                name: name.clone(),
                ty: None,
                init: Some(value),
                mutable: true,
            },
        });
        *e = Expr {
            kind: ExprKind::Ident {
                name,
                generics: Vec::new(),
            },
            span: at,
        };
    }

    /// An argument. Literal collections stay in place so the call still sees
    /// a literal (a `[item]` passed as `list[Trait]` converts its elements);
    /// only their elements are hoisted.
    fn arg(&mut self, e: &mut Expr) {
        let pure_read = !self.names && !has_effects(e);
        match &mut e.kind {
            ExprKind::Int(_)
            | ExprKind::Float(_)
            | ExprKind::Bool(_)
            | ExprKind::Char(_)
            | ExprKind::Str(_) => {}
            // A lambda captures when it is built; once a later argument runs
            // early, build it early too. One whose parameters are inferred
            // from the call stays at the call, so inference still applies.
            ExprKind::Lambda { params, .. } => {
                if self.names && params.iter().all(|p| p.ty.is_some()) {
                    self.temp(e);
                }
            }
            ExprKind::NamedArg { value, .. } => self.arg(value),
            ExprKind::Paren(inner) => self.arg(inner),
            ExprKind::Array(items) | ExprKind::Tuple(items) | ExprKind::SetLit(items) => {
                for i in items.iter_mut() {
                    self.arg(i);
                }
            }
            ExprKind::MapLit(pairs) => {
                for (k, v) in pairs.iter_mut() {
                    self.arg(k);
                    self.arg(v);
                }
            }
            ExprKind::Ident { .. }
            | ExprKind::SelfLower
            | ExprKind::Field { .. }
            | ExprKind::Index { .. }
                if pure_read => {}
            _ => self.temp(e),
        }
    }

    /// A method receiver. A bare name may be a module or a type, so it stays;
    /// field and index paths keep their shape while the code inside runs now.
    fn receiver(&mut self, e: &mut Expr) {
        match &mut e.kind {
            ExprKind::Ident { .. } | ExprKind::SelfLower => {}
            ExprKind::Field { receiver, .. } => self.receiver(receiver),
            ExprKind::Paren(inner) => self.receiver(inner),
            _ => self.temp(e),
        }
    }
}
