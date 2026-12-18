//! Expression parsing.
//!
//! Operator precedence is encoded with one recursive function per
//! level. The level order from lowest to highest matches the spec.

use crate::ast::{
    BinaryOp, Block, ElseBranch, Expr, ExprKind, LambdaBody, LambdaParam, MacroCall, MacroDelim,
    MatchArm, StrFragment, Type, UnaryOp,
};
use crate::error::{ParseError, RavenError};
use crate::lexer::{Lexer, Token, TokenKind, ESCAPED_DOLLAR_SENTINEL};
use crate::span::Span;

use super::{merge_spans, ParseResult, Parser};

impl Parser {
    /// Parse a full expression at the lowest precedence.
    pub(crate) fn parse_expr(&mut self) -> ParseResult<Expr> {
        crate::stack::guard(|| self.parse_expr_inner())
    }

    fn parse_expr_inner(&mut self) -> ParseResult<Expr> {
        if let Some(lambda) = self.try_parse_arrow_lambda()? {
            return Ok(lambda);
        }
        let value = self.parse_logical_or()?;
        if self.group_depth > 0 {
            self.skip_newlines_at_continuation();
        }
        if !matches!(self.peek_kind(), TokenKind::If) {
            return Ok(value);
        }
        // `a if cond else b`
        self.advance();
        let cond = self.parse_logical_or()?;
        self.skip_newlines();
        self.expect(&TokenKind::Else, "`else` in `a if cond else b`")?;
        self.skip_newlines();
        let other = self.parse_expr()?;
        let span = merge_spans(&value.span, &other.span);
        let arm = |e: Expr| Block {
            span: e.span.clone(),
            stmts: Vec::new(),
            trailing: Some(Box::new(e)),
        };
        let else_block = arm(other);
        Ok(Expr {
            kind: ExprKind::If {
                cond: Box::new(cond),
                then_branch: arm(value),
                else_branch: Some(Box::new(ElseBranch::Block(else_block))),
            },
            span,
        })
    }

    /// A `{ ... }` block as an expression, or any other expression.
    pub(crate) fn parse_block_or_expr(&mut self) -> ParseResult<Expr> {
        if !matches!(self.peek_kind(), TokenKind::LBrace) {
            return self.parse_expr();
        }
        let block = self.parse_block()?;
        let span = block.span.clone();
        Ok(Expr {
            kind: ExprKind::Block(block),
            span,
        })
    }

    pub(crate) fn peek_word(&self, word: &str) -> bool {
        matches!(self.peek_kind(), TokenKind::Identifier(w) if w == word)
    }

    /// `x => e`, `(a, b: int) => e`, `() -> int => { ... }`.
    fn try_parse_arrow_lambda(&mut self) -> ParseResult<Option<Expr>> {
        let start = self.peek().span.clone();
        let mut params = Vec::new();
        match self.peek_kind() {
            TokenKind::Identifier(name) if matches!(self.peek_kind_at(1), TokenKind::FatArrow) => {
                let name = name.clone();
                let tok = self.advance();
                params.push(LambdaParam {
                    name,
                    ty: None,
                    span: tok.span,
                });
            }
            TokenKind::LParen => {
                let mut depth = 0usize;
                let mut i = 0usize;
                loop {
                    match self.peek_kind_at(i) {
                        TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
                        TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        TokenKind::Eof => return Ok(None),
                        _ => {}
                    }
                    i += 1;
                }
                let lambda = match self.peek_kind_at(i + 1) {
                    TokenKind::FatArrow => true,
                    TokenKind::Arrow => {
                        let mut j = i + 2;
                        loop {
                            match self.peek_kind_at(j) {
                                TokenKind::FatArrow => break true,
                                TokenKind::Newline
                                | TokenKind::Semi
                                | TokenKind::LBrace
                                | TokenKind::RBrace
                                | TokenKind::Eof => break false,
                                _ => j += 1,
                            }
                        }
                    }
                    _ => false,
                };
                if !lambda {
                    return Ok(None);
                }
                self.advance();
                self.skip_newlines();
                while !matches!(self.peek_kind(), TokenKind::RParen) {
                    let (name, name_span) = self.expect_ident("lambda parameter")?;
                    if self.eat(&TokenKind::Colon) {
                        let ty = self.parse_type()?;
                        let span = merge_spans(&name_span, &ty.span);
                        params.push(LambdaParam {
                            name,
                            ty: Some(ty),
                            span,
                        });
                    } else {
                        params.push(LambdaParam {
                            name,
                            ty: None,
                            span: name_span,
                        });
                    }
                    self.skip_newlines();
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                    self.skip_newlines();
                }
                self.expect(&TokenKind::RParen, "`)`")?;
            }
            _ => return Ok(None),
        }
        let ret = if self.eat(&TokenKind::Arrow) {
            Some(self.parse_type()?)
        } else {
            None
        };
        self.expect(&TokenKind::FatArrow, "`=>`")?;
        self.skip_newlines();
        let (body, end) = if matches!(self.peek_kind(), TokenKind::LBrace) {
            let b = self.parse_block()?;
            let sp = b.span.clone();
            (LambdaBody::Block(b), sp)
        } else {
            let e = self.parse_expr()?;
            let sp = e.span.clone();
            (LambdaBody::Expr(Box::new(e)), sp)
        };
        Ok(Some(Expr {
            kind: ExprKind::Lambda {
                params,
                ret,
                body,
                params_inferred: false,
            },
            span: merge_spans(&start, &end),
        }))
    }

    /// Parse an expression with struct literals temporarily disabled.
    /// Used for the condition / scrutinee of `if`, `while`, `for`, and
    /// `match` so a trailing `{` is the body, not a struct literal.
    pub(crate) fn parse_expr_no_struct(&mut self) -> ParseResult<Expr> {
        let saved = self.no_struct_literal;
        self.no_struct_literal = true;
        let r = self.parse_expr();
        self.no_struct_literal = saved;
        r
    }

    // ----- precedence ladder -----

    fn parse_logical_or(&mut self) -> ParseResult<Expr> {
        let mut lhs = self.parse_logical_and()?;
        loop {
            self.skip_newlines_at_continuation();
            if matches!(self.peek_kind(), TokenKind::OrOr) {
                return Err(self.legacy("`||`", "write `or`"));
            }
            if self.peek_word("or") {
                self.advance();
                self.skip_newlines();
                let rhs = self.parse_logical_and()?;
                let span = merge_spans(&lhs.span, &rhs.span);
                lhs = Expr {
                    kind: ExprKind::Binary {
                        op: BinaryOp::Or,
                        lhs: Box::new(lhs),
                        rhs: Box::new(rhs),
                    },
                    span,
                };
            } else {
                break;
            }
        }
        Ok(lhs)
    }

    /// `not x` binds looser than comparison: `not a == b` is `not (a == b)`.
    fn parse_not(&mut self) -> ParseResult<Expr> {
        let word_not = self.peek_word("not")
            && !matches!(
                self.peek_kind_at(1),
                TokenKind::RParen
                    | TokenKind::RBracket
                    | TokenKind::RBrace
                    | TokenKind::Comma
                    | TokenKind::Dot
                    | TokenKind::Eq
                    | TokenKind::EqEq
                    | TokenKind::NotEq
                    | TokenKind::Colon
                    | TokenKind::Newline
                    | TokenKind::Semi
                    | TokenKind::Eof
                    | TokenKind::LBracket
                    | TokenKind::Question
            );
        if !word_not {
            return self.parse_comparison();
        }
        let start = self.advance().span;
        let operand = self.parse_not()?;
        let span = merge_spans(&start, &operand.span);
        Ok(Expr {
            kind: ExprKind::Unary {
                op: UnaryOp::Not,
                operand: Box::new(operand),
            },
            span,
        })
    }

    fn parse_logical_and(&mut self) -> ParseResult<Expr> {
        let mut lhs = self.parse_not()?;
        loop {
            self.skip_newlines_at_continuation();
            if matches!(self.peek_kind(), TokenKind::AndAnd) {
                return Err(self.legacy("`&&`", "write `and`"));
            }
            if self.peek_word("and") {
                self.advance();
                self.skip_newlines();
                let rhs = self.parse_not()?;
                let span = merge_spans(&lhs.span, &rhs.span);
                lhs = Expr {
                    kind: ExprKind::Binary {
                        op: BinaryOp::And,
                        lhs: Box::new(lhs),
                        rhs: Box::new(rhs),
                    },
                    span,
                };
            } else {
                break;
            }
        }
        Ok(lhs)
    }

    fn parse_comparison(&mut self) -> ParseResult<Expr> {
        let lhs = self.parse_bit_or()?;
        self.skip_newlines_at_continuation();
        let member = if self.peek_word("is") {
            if matches!(self.peek_kind_at(1), TokenKind::Identifier(w) if w == "not") {
                self.advance();
                Some(BinaryOp::IsNot)
            } else {
                Some(BinaryOp::Is)
            }
        } else if matches!(self.peek_kind(), TokenKind::In) {
            Some(BinaryOp::In)
        } else if self.peek_word("not") && matches!(self.peek_kind_at(1), TokenKind::In) {
            self.advance();
            Some(BinaryOp::NotIn)
        } else {
            None
        };
        if let Some(op) = member {
            self.advance();
            self.skip_newlines();
            let rhs = self.parse_bit_or()?;
            let span = merge_spans(&lhs.span, &rhs.span);
            return Ok(Expr {
                kind: ExprKind::Binary {
                    op,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                },
                span,
            });
        }
        let op = match self.peek_kind() {
            TokenKind::EqEq => Some(BinaryOp::Eq),
            TokenKind::NotEq => Some(BinaryOp::Ne),
            TokenKind::Lt => Some(BinaryOp::Lt),
            TokenKind::Gt => Some(BinaryOp::Gt),
            TokenKind::LtEq => Some(BinaryOp::Le),
            TokenKind::GtEq => Some(BinaryOp::Ge),
            _ => None,
        };
        let Some(op) = op else { return Ok(lhs) };
        self.advance();
        self.skip_newlines();
        let rhs = self.parse_bit_or()?;
        // `a < b < c` chains as in Python.
        self.skip_newlines_at_continuation();
        let next = |k: &TokenKind| match k {
            TokenKind::EqEq => Some(BinaryOp::Eq),
            TokenKind::NotEq => Some(BinaryOp::Ne),
            TokenKind::Lt => Some(BinaryOp::Lt),
            TokenKind::Gt => Some(BinaryOp::Gt),
            TokenKind::LtEq => Some(BinaryOp::Le),
            TokenKind::GtEq => Some(BinaryOp::Ge),
            _ => None,
        };
        if next(self.peek_kind()).is_some() {
            let mut rest = vec![(op, rhs)];
            while let Some(op) = next(self.peek_kind()) {
                self.advance();
                self.skip_newlines();
                rest.push((op, self.parse_bit_or()?));
                self.skip_newlines_at_continuation();
            }
            let span = merge_spans(&lhs.span, &rest[rest.len() - 1].1.span);
            return Ok(Expr {
                kind: ExprKind::CompareChain {
                    first: Box::new(lhs),
                    rest,
                },
                span,
            });
        }
        let span = merge_spans(&lhs.span, &rhs.span);
        Ok(Expr {
            kind: ExprKind::Binary {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            },
            span,
        })
    }

    fn parse_bit_or(&mut self) -> ParseResult<Expr> {
        self.parse_left_assoc(Self::parse_bit_xor, &[(TokenKind::Pipe, BinaryOp::BitOr)])
    }

    fn parse_bit_xor(&mut self) -> ParseResult<Expr> {
        self.parse_left_assoc(Self::parse_bit_and, &[(TokenKind::Caret, BinaryOp::BitXor)])
    }

    fn parse_bit_and(&mut self) -> ParseResult<Expr> {
        self.parse_left_assoc(Self::parse_shift, &[(TokenKind::Amp, BinaryOp::BitAnd)])
    }

    fn parse_shift(&mut self) -> ParseResult<Expr> {
        self.parse_left_assoc(
            Self::parse_range,
            &[
                (TokenKind::Shl, BinaryOp::Shl),
                (TokenKind::Shr, BinaryOp::Shr),
            ],
        )
    }

    fn parse_range(&mut self) -> ParseResult<Expr> {
        // `..b` starts at 0, as in the slice `xs[..b]`.
        let lhs = if matches!(self.peek_kind(), TokenKind::DotDot | TokenKind::DotDotEq) {
            let at = self.peek().span.clone();
            Expr {
                kind: ExprKind::Int(0),
                span: at.in_copy(crate::span::next_copy_id()),
            }
        } else {
            self.parse_additive()?
        };
        self.skip_newlines_at_continuation();
        let inclusive = match self.peek_kind() {
            TokenKind::DotDot => false,
            TokenKind::DotDotEq => true,
            _ => return Ok(lhs),
        };
        let dots = self.advance().span;
        // `a..` runs to the end, as in the slice `xs[a..]`; slicing clamps.
        if !inclusive
            && matches!(
                self.peek_kind(),
                TokenKind::RBracket | TokenKind::RParen | TokenKind::Comma
            )
        {
            let end = Expr {
                kind: ExprKind::Int(i64::MAX),
                span: dots.in_copy(crate::span::next_copy_id()),
            };
            let span = merge_spans(&lhs.span, &dots);
            return Ok(Expr {
                kind: ExprKind::Range {
                    start: Box::new(lhs),
                    end: Box::new(end),
                    inclusive: false,
                },
                span,
            });
        }
        self.skip_newlines();
        let rhs = self.parse_additive()?;
        let span = merge_spans(&lhs.span, &rhs.span);
        Ok(Expr {
            kind: ExprKind::Range {
                start: Box::new(lhs),
                end: Box::new(rhs),
                inclusive,
            },
            span,
        })
    }

    fn parse_additive(&mut self) -> ParseResult<Expr> {
        self.parse_left_assoc(
            Self::parse_multiplicative,
            &[
                (TokenKind::Plus, BinaryOp::Add),
                (TokenKind::Minus, BinaryOp::Sub),
            ],
        )
    }

    /// `div` is floor division. It is a word rather than a symbol because
    /// `//` starts a comment; like `and` it only means the operator after an
    /// operand on the same line, so `div` stays usable as a name.
    fn parse_multiplicative(&mut self) -> ParseResult<Expr> {
        let mut lhs = self.parse_cast()?;
        loop {
            self.skip_newlines_at_continuation();
            let op = match self.peek_kind() {
                TokenKind::Star => BinaryOp::Mul,
                TokenKind::Slash => BinaryOp::Div,
                TokenKind::Percent => BinaryOp::Mod,
                _ if self.peek_word("div") => BinaryOp::FloorDiv,
                _ => break,
            };
            self.advance();
            self.skip_newlines();
            let rhs = self.parse_cast()?;
            let span = merge_spans(&lhs.span, &rhs.span);
            lhs = Expr {
                kind: ExprKind::Binary {
                    op,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                },
                span,
            };
        }
        Ok(lhs)
    }

    /// `value as T`, binding tighter than `*` and looser than unary `-`.
    fn parse_cast(&mut self) -> ParseResult<Expr> {
        let mut e = self.parse_unary()?;
        while !self.no_cast && matches!(self.peek_kind(), TokenKind::As) {
            self.advance();
            let ty = self.parse_type()?;
            let span = merge_spans(&e.span, &ty.span);
            e = Expr {
                kind: ExprKind::Cast {
                    value: Box::new(e),
                    ty,
                },
                span,
            };
        }
        Ok(e)
    }

    fn parse_left_assoc(
        &mut self,
        next: fn(&mut Parser) -> ParseResult<Expr>,
        ops: &[(TokenKind, BinaryOp)],
    ) -> ParseResult<Expr> {
        let mut lhs = next(self)?;
        loop {
            self.skip_newlines_at_continuation();
            let cur = self.peek_kind().clone();
            let matched = ops
                .iter()
                .find(|(tk, _)| std::mem::discriminant(tk) == std::mem::discriminant(&cur))
                .map(|(_, op)| *op);
            let Some(op) = matched else { break };
            self.advance();
            self.skip_newlines();
            let rhs = next(self)?;
            let span = merge_spans(&lhs.span, &rhs.span);
            lhs = Expr {
                kind: ExprKind::Binary {
                    op,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                },
                span,
            };
        }
        Ok(lhs)
    }

    fn parse_unary(&mut self) -> ParseResult<Expr> {
        crate::stack::guard(|| self.parse_unary_inner())
    }

    fn parse_unary_inner(&mut self) -> ParseResult<Expr> {
        let start = self.peek().span.clone();
        let op = match self.peek_kind() {
            TokenKind::Minus => Some(UnaryOp::Neg),
            TokenKind::Bang => return Err(self.legacy("`!`", "write `not`")),
            TokenKind::Amp => Some(UnaryOp::Ref),
            TokenKind::Tilde => Some(UnaryOp::BitNot),
            _ => None,
        };
        if let Some(op) = op {
            self.advance();
            // `-9223372036854775808` is i64::MIN: that magnitude only fits as
            // the operand of a unary minus, so fold it here into the literal
            // rather than negating a (nonexistent) positive value.
            if matches!(op, UnaryOp::Neg) && matches!(self.peek_kind(), TokenKind::IntMinMagnitude)
            {
                let tok = self.advance();
                let span = merge_spans(&start, &tok.span);
                return Ok(Expr {
                    kind: ExprKind::Int(i64::MIN),
                    span,
                });
            }
            let operand = self.parse_unary()?;
            let span = merge_spans(&start, &operand.span);
            return Ok(Expr {
                kind: ExprKind::Unary {
                    op,
                    operand: Box::new(operand),
                },
                span,
            });
        }
        self.parse_power()
    }

    /// `a ** b`, right associative and tighter than unary minus on its left,
    /// as in Python: `-x ** 2` is `-(x ** 2)` and `2 ** 3 ** 2` is `2 ** 9`.
    fn parse_power(&mut self) -> ParseResult<Expr> {
        let base = self.parse_postfix()?;
        self.skip_newlines_at_continuation();
        if !matches!(self.peek_kind(), TokenKind::StarStar) {
            return Ok(base);
        }
        self.advance();
        self.skip_newlines();
        let exp = self.parse_unary()?;
        let span = merge_spans(&base.span, &exp.span);
        Ok(Expr {
            kind: ExprKind::Binary {
                op: BinaryOp::Pow,
                lhs: Box::new(base),
                rhs: Box::new(exp),
            },
            span,
        })
    }

    fn parse_postfix(&mut self) -> ParseResult<Expr> {
        let mut expr = self.parse_primary()?;
        loop {
            // A method or try chain may continue on the next line: skip a
            // newline only when a `.` or `?` follows it, so `s\n    .trim()`
            // keeps chaining. Anything else after the newline ends this
            // expression and the newline stays as a statement separator.
            if matches!(self.peek_kind(), TokenKind::Newline) {
                let saved = self.checkpoint();
                self.skip_newlines();
                if !matches!(self.peek_kind(), TokenKind::Dot | TokenKind::Question) {
                    self.rewind(saved);
                    break;
                }
            }
            match self.peek_kind() {
                TokenKind::Dot => {
                    self.advance();
                    self.skip_newlines();
                    if let Some(fields) = self.tuple_field_names() {
                        let end = self.advance().span;
                        for name in fields {
                            let span = merge_spans(&expr.span, &end);
                            expr = Expr {
                                kind: ExprKind::Field {
                                    receiver: Box::new(expr),
                                    name,
                                },
                                span,
                            };
                        }
                        continue;
                    }
                    let (name, name_span) = self.expect_ident("field or method name")?;
                    // Optional explicit generics: `.name<T>`.
                    let mut generics = Vec::new();
                    if matches!(self.peek_kind(), TokenKind::Lt) || self.bracket_opens_type_args() {
                        let before = self.checkpoint();
                        if let Some(args) = self.try_parse_type_args_for_call() {
                            if matches!(self.peek_kind(), TokenKind::LParen) {
                                generics = args;
                            } else {
                                self.rewind(before);
                            }
                        }
                    }
                    // Call form: `.name(args)`.
                    if matches!(self.peek_kind(), TokenKind::LParen) {
                        self.advance();
                        let (args, end_span) = self.parse_arg_list()?;
                        let span = merge_spans(&expr.span, &end_span);
                        expr = Expr {
                            kind: ExprKind::MethodCall {
                                receiver: Box::new(expr),
                                name,
                                generics,
                                args,
                            },
                            span,
                        };
                    } else {
                        // A `{` right after a field access whose receiver is a
                        // bare name (`net.TcpStream { ... }`) is an attempted
                        // module-qualified struct literal, which is not
                        // supported. Diagnose it instead of failing later on the
                        // unexpected `{`. The `no_struct_literal` guard keeps
                        // loop/if/match heads (`for x in a.b { }`) from tripping.
                        if !self.no_struct_literal && matches!(self.peek_kind(), TokenKind::LBrace)
                        {
                            if let ExprKind::Ident { name: module, .. } = &expr.kind {
                                return Err(RavenError::parse(
                                    ParseError::Custom(format!(
                                        "module-qualified type names like `{module}.{name}` are \
                                         not supported; import the type with a selector, for \
                                         example `from std.{module} import {name}`"
                                    )),
                                    name_span,
                                ));
                            }
                        }
                        let span = merge_spans(&expr.span, &name_span);
                        expr = Expr {
                            kind: ExprKind::Field {
                                receiver: Box::new(expr),
                                name,
                            },
                            span,
                        };
                    }
                }
                TokenKind::LParen => {
                    self.advance();
                    let (args, end_span) = self.parse_arg_list()?;
                    let span = merge_spans(&expr.span, &end_span);
                    expr = Expr {
                        kind: ExprKind::Call {
                            callee: Box::new(expr),
                            args,
                        },
                        span,
                    };
                }
                TokenKind::LBracket => {
                    self.advance();
                    self.skip_newlines();
                    if matches!(self.peek_kind(), TokenKind::Colon | TokenKind::ColonColon) {
                        expr = self.parse_step_slice(expr, None)?;
                        continue;
                    }
                    let index = self.parse_expr()?;
                    self.skip_newlines();
                    if matches!(self.peek_kind(), TokenKind::Colon | TokenKind::ColonColon) {
                        expr = self.parse_step_slice(expr, Some(index))?;
                        continue;
                    }
                    let rb = self.expect(&TokenKind::RBracket, "`]`")?;
                    let span = merge_spans(&expr.span, &rb.span);
                    expr = Expr {
                        kind: ExprKind::Index {
                            receiver: Box::new(expr),
                            index: Box::new(index),
                        },
                        span,
                    };
                }
                TokenKind::Question => {
                    let q = self.advance();
                    let span = merge_spans(&expr.span, &q.span);
                    expr = Expr {
                        kind: ExprKind::Try(Box::new(expr)),
                        span,
                    };
                }
                _ => break,
            }
        }
        Ok(expr)
    }

    /// The rest of `xs[a:b:k]` after `a` (or after `[` when `a` is left out).
    /// Without a step, `xs[a:b]` is the slice `xs[a..b]`.
    fn parse_step_slice(&mut self, receiver: Expr, start: Option<Expr>) -> ParseResult<Expr> {
        let end = if self.eat(&TokenKind::ColonColon) {
            None
        } else {
            self.advance();
            self.skip_newlines();
            let end = if matches!(self.peek_kind(), TokenKind::Colon | TokenKind::RBracket) {
                None
            } else {
                Some(self.parse_expr()?)
            };
            self.skip_newlines();
            if !self.eat(&TokenKind::Colon) {
                return self.plain_slice(receiver, start, end);
            }
            end
        };
        self.skip_newlines();
        if matches!(self.peek_kind(), TokenKind::RBracket) {
            return self.plain_slice(receiver, start, end);
        }
        let step = self.parse_expr()?;
        self.skip_newlines();
        let rb = self.expect(&TokenKind::RBracket, "`]`")?;
        let span = merge_spans(&receiver.span, &rb.span);
        Ok(Expr {
            kind: ExprKind::StepSlice {
                receiver: Box::new(receiver),
                start: start.map(Box::new),
                end: end.map(Box::new),
                step: Box::new(step),
            },
            span,
        })
    }

    /// `xs[a:b]` (the `]` still to come) as the range slice `xs[a..b]`.
    fn plain_slice(
        &mut self,
        receiver: Expr,
        start: Option<Expr>,
        end: Option<Expr>,
    ) -> ParseResult<Expr> {
        let rb = self.expect(&TokenKind::RBracket, "`]`")?;
        let at = |n: i64| Expr {
            kind: ExprKind::Int(n),
            span: rb.span.in_copy(crate::span::next_copy_id()),
        };
        let start = start.unwrap_or_else(|| at(0));
        let end = end.unwrap_or_else(|| at(i64::MAX));
        let range_span = merge_spans(&start.span, &end.span);
        let span = merge_spans(&receiver.span, &rb.span);
        Ok(Expr {
            kind: ExprKind::Index {
                receiver: Box::new(receiver),
                index: Box::new(Expr {
                    kind: ExprKind::Range {
                        start: Box::new(start),
                        end: Box::new(end),
                        inclusive: false,
                    },
                    span: range_span,
                }),
            },
            span,
        })
    }

    /// Parse the contents of an argument list (after `(`) and consume
    /// the closing `)`. Returns the args and the span of the closer.
    fn parse_arg_list(&mut self) -> ParseResult<(Vec<Expr>, Span)> {
        // Inside a call's parentheses a struct literal is unambiguous: the `)`
        // closes the argument list, so there is no `if cond {` ambiguity. Lift
        // the no-struct-literal restriction an enclosing if/while/for/match head
        // imposes for the duration of the arguments, then restore it.
        let saved = self.no_struct_literal;
        self.no_struct_literal = false;
        let result = self.in_group(Self::parse_arg_list_body);
        self.no_struct_literal = saved;
        result
    }

    fn parse_arg_list_body(&mut self) -> ParseResult<(Vec<Expr>, Span)> {
        let mut args = Vec::new();
        self.skip_newlines();
        if !matches!(self.peek_kind(), TokenKind::RParen) {
            loop {
                self.skip_newlines();
                let spread = match self.peek_kind() {
                    TokenKind::DotDot => Some(".."),
                    TokenKind::Star => Some("*"),
                    TokenKind::StarStar => Some("**"),
                    _ => None,
                };
                if let Some(marker) = spread {
                    let start = self.advance().span;
                    let value = self.parse_expr()?;
                    let span = merge_spans(&start, &value.span);
                    args.push(Expr {
                        kind: ExprKind::NamedArg {
                            name: marker.into(),
                            value: Box::new(value),
                        },
                        span,
                    });
                } else if matches!(self.peek_kind(), TokenKind::Identifier(_))
                    && matches!(self.peek_kind_at(1), TokenKind::Eq)
                {
                    return Err(self.keyword_arg_error());
                } else if matches!(self.peek_kind(), TokenKind::Identifier(_))
                    && matches!(self.peek_kind_at(1), TokenKind::Colon)
                {
                    let (name, start) = self.expect_ident("argument name")?;
                    self.advance();
                    self.skip_newlines();
                    let value = self.parse_expr()?;
                    let span = merge_spans(&start, &value.span);
                    args.push(Expr {
                        kind: ExprKind::NamedArg {
                            name,
                            value: Box::new(value),
                        },
                        span,
                    });
                } else {
                    let value = self.parse_expr()?;
                    self.skip_newlines();
                    if args.is_empty() && matches!(self.peek_kind(), TokenKind::For) {
                        // `f(x for x in xs)`: a generator as the only argument.
                        let start = value.span.clone();
                        let gen = self.parse_comprehension(
                            start,
                            crate::ast::CompKind::Gen,
                            None,
                            value,
                        )?;
                        let rparen = gen.span.clone();
                        args.push(gen);
                        return Ok((args, rparen));
                    }
                    args.push(value);
                }
                self.skip_newlines();
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
                self.skip_newlines();
                if matches!(self.peek_kind(), TokenKind::RParen) {
                    break;
                }
            }
        }
        let rparen = self.expect(&TokenKind::RParen, "`)`")?;
        Ok((args, rparen.span))
    }

    /// `name=value` in a call: Raven spells keyword arguments `name: value`.
    fn keyword_arg_error(&mut self) -> RavenError {
        let TokenKind::Identifier(name) = self.peek_kind().clone() else {
            unreachable!()
        };
        let value = match self.peek_kind_at(2) {
            TokenKind::StringLit(s) if !s.contains(['"', '\\', '$']) => format!("\"{s}\""),
            TokenKind::IntLit(n) => n.to_string(),
            TokenKind::True => "true".into(),
            TokenKind::False => "false".into(),
            TokenKind::Identifier(v) => v.clone(),
            _ => "...".into(),
        };
        let value = if matches!(self.peek_kind_at(3), TokenKind::Comma | TokenKind::RParen) {
            value
        } else {
            "...".into()
        };
        self.advance();
        self.custom(format!(
            "named arguments use `:` in Raven: write `{name}: {value}`"
        ))
    }

    fn parse_primary(&mut self) -> ParseResult<Expr> {
        let tok = self.peek().clone();
        match tok.kind.clone() {
            TokenKind::IntLit(n) => {
                self.advance();
                Ok(Expr {
                    kind: ExprKind::Int(n),
                    span: tok.span,
                })
            }
            // The bare `9223372036854775808` magnitude reaches here only when it
            // is not the operand of a unary `-` (which `parse_unary` folds into
            // i64::MIN); as a positive literal it is out of range.
            TokenKind::IntMinMagnitude => {
                self.advance();
                Err(RavenError::parse(
                    ParseError::Custom(
                        "integer literal 9223372036854775808 is out of range for int (the maximum is 9223372036854775807); only -9223372036854775808 is valid".into(),
                    ),
                    tok.span,
                ))
            }
            TokenKind::FloatLit(v) => {
                self.advance();
                Ok(Expr {
                    kind: ExprKind::Float(v),
                    span: tok.span,
                })
            }
            TokenKind::True => {
                self.advance();
                Ok(Expr {
                    kind: ExprKind::Bool(true),
                    span: tok.span,
                })
            }
            TokenKind::False => {
                self.advance();
                Ok(Expr {
                    kind: ExprKind::Bool(false),
                    span: tok.span,
                })
            }
            TokenKind::StringLit(s) => {
                self.advance();
                if matches!(self.peek_kind(), TokenKind::StringLit(_)) {
                    return Err(self.custom(
                        "adjacent strings do not join in Raven; combine them with `+` or write one literal",
                    ));
                }
                self.string_literal_expr(s, tok.span)
            }
            TokenKind::BlockStringLit(s) => {
                self.advance();
                Ok(Expr {
                    kind: ExprKind::BlockStr(s),
                    span: tok.span,
                })
            }
            TokenKind::CharLit(c) => {
                self.advance();
                Ok(Expr {
                    kind: ExprKind::Char(c),
                    span: tok.span,
                })
            }
            TokenKind::CStringLit(s) => {
                self.advance();
                // A c-string is not interpolated, so the splitter never runs on
                // it. Strip the escaped-dollar sentinel here, leaving the plain
                // `$`, instead of letting U+E000 leak into the C string.
                let s = s.replace(ESCAPED_DOLLAR_SENTINEL, "");
                Ok(Expr {
                    kind: ExprKind::CStr(s),
                    span: tok.span,
                })
            }
            TokenKind::SelfLower => {
                self.advance();
                Ok(Expr {
                    kind: ExprKind::SelfLower,
                    span: tok.span,
                })
            }
            TokenKind::SelfUpper => {
                self.advance();
                Ok(Expr {
                    kind: ExprKind::SelfUpper,
                    span: tok.span,
                })
            }
            TokenKind::LParen => self.parse_paren_or_tuple(),
            TokenKind::Spawn => self.parse_spawn_expr(),
            TokenKind::LBracket => self.parse_array_lit(),
            TokenKind::LBrace => self.parse_brace_primary(),
            TokenKind::If => self.parse_if(),
            TokenKind::Match => self.parse_match(),
            TokenKind::Loop => self.parse_loop(),
            TokenKind::While => self.parse_while(),
            TokenKind::For => self.parse_for(),
            TokenKind::Fun => self.parse_lambda_fun(),
            TokenKind::Identifier(w) if w == "True" || w == "False" => {
                Err(self.python_form(&format!("`{w}`"), &format!("write `{}`", w.to_lowercase())))
            }
            // `f"..."` written next to the quote.
            TokenKind::Identifier(w)
                if w == "f"
                    && matches!(self.peek_kind_at(1), TokenKind::StringLit(_))
                    && self.peek_at(1).span.start == tok.span.end =>
            {
                Err(self.python_form(
                    "an `f\"...\"` string",
                    "every string interpolates: write \"${x}\"",
                ))
            }
            TokenKind::Identifier(w)
                if matches!(w.as_str(), "r" | "b" | "rb" | "br")
                    && matches!(self.peek_kind_at(1), TokenKind::StringLit(_))
                    && self.peek_at(1).span.start == tok.span.end =>
            {
                Err(self.custom(format!(
                    "Raven has no `{w}\"...\"` strings; a block string `\"\"\"...\"\"\"` keeps backslashes as written"
                )))
            }
            TokenKind::Identifier(w)
                if w == "lambda"
                    && matches!(
                        self.peek_kind_at(1),
                        TokenKind::Identifier(_) | TokenKind::Colon
                    ) =>
            {
                let mut params = Vec::new();
                let mut i = 1;
                while let TokenKind::Identifier(p) = self.peek_kind_at(i) {
                    params.push(p.clone());
                    i += 1;
                    if !matches!(self.peek_kind_at(i), TokenKind::Comma) {
                        break;
                    }
                    i += 1;
                }
                let head = match params.len() {
                    1 => params[0].clone(),
                    _ => format!("({})", params.join(", ")),
                };
                Err(self.python_form("`lambda`", &format!("write `{head} => ...`")))
            }
            TokenKind::Identifier(_) => self.parse_ident_primary(),
            _ => Err(self.unexpected("expression")),
        }
    }

    /// Build the expression for a `"..."` string literal token. The
    /// lexer has already decoded escapes and kept any real `${...}`
    /// interpolation verbatim, marking each escaped `\$` with the
    /// `ESCAPED_DOLLAR_SENTINEL`. This splits the decoded text into
    /// fragments. A literal with no real `${...}` becomes a plain
    /// `ExprKind::Str` (with any escaped dollars un-escaped). One or more
    /// real interpolations produce an `ExprKind::InterpolatedString`.
    fn string_literal_expr(&mut self, decoded: String, span: Span) -> ParseResult<Expr> {
        let (fragments, def_sites) = split_interpolation(&decoded, &span, &self.macros)?;
        // A macro that expanded inside a `"${...}"` fragment may have introduced
        // free identifiers; carry their def-sites up so the resolver binds them
        // at the macro's definition scope.
        self.def_sites.extend(def_sites);
        // Collapse to a plain string when no embedded expression survived.
        if fragments
            .iter()
            .all(|f| matches!(f, StrFragment::Literal(_)))
        {
            let mut buf = String::new();
            for f in &fragments {
                if let StrFragment::Literal(s) = f {
                    buf.push_str(s);
                }
            }
            return Ok(Expr {
                kind: ExprKind::Str(buf),
                span,
            });
        }
        Ok(Expr {
            kind: ExprKind::InterpolatedString(fragments),
            span,
        })
    }

    /// `t.0` names tuple field `_0`; `t.0.1` lexes as a float and names two.
    fn tuple_field_names(&self) -> Option<Vec<String>> {
        match self.peek_kind() {
            TokenKind::IntLit(n) => Some(vec![format!("_{n}")]),
            TokenKind::FloatLit(v) => {
                let text = format!("{v}");
                let (a, b) = text.split_once('.')?;
                Some(vec![format!("_{a}"), format!("_{b}")])
            }
            _ => None,
        }
    }

    /// `spawn { ... }` or `spawn f(x)` as a value: a `Task` handle for the
    /// running goroutine. A call's arguments are evaluated where the `spawn`
    /// runs, as in the statement form.
    fn parse_spawn_expr(&mut self) -> ParseResult<Expr> {
        if !matches!(self.peek_kind_at(1), TokenKind::LBrace) {
            let start = self.advance().span;
            let call = self.parse_expr()?;
            if !matches!(
                call.kind,
                ExprKind::Call { .. } | ExprKind::MethodCall { .. }
            ) {
                return Err(RavenError::parse(
                    crate::error::ParseError::Custom(
                        "`spawn` takes a block or a function call".into(),
                    ),
                    call.span.clone(),
                ));
            }
            let span = merge_spans(&start, &call.span);
            // Desugar hoists the arguments and wraps the call in a closure.
            return Ok(Expr {
                kind: ExprKind::Call {
                    callee: Box::new(Expr {
                        kind: ExprKind::Ident {
                            name: "__spawn_task".into(),
                            generics: Vec::new(),
                        },
                        span: start,
                    }),
                    args: vec![call],
                },
                span,
            });
        }
        let start = self.advance().span;
        let block = self.parse_block()?;
        let span = merge_spans(&start, &block.span);
        let body_span = block.span.clone();
        Ok(Expr {
            kind: ExprKind::Call {
                callee: Box::new(Expr {
                    kind: ExprKind::Ident {
                        name: "__spawn_task".into(),
                        generics: Vec::new(),
                    },
                    span: start,
                }),
                args: vec![Expr {
                    kind: ExprKind::Lambda {
                        params: Vec::new(),
                        ret: None,
                        body: crate::ast::LambdaBody::Block(block),
                        params_inferred: false,
                    },
                    span: body_span,
                }],
            },
            span,
        })
    }

    fn parse_paren_or_tuple(&mut self) -> ParseResult<Expr> {
        self.in_group(Self::parse_paren_or_tuple_inner)
    }

    /// Run `f` inside a `(` or `[` group, where newlines do not end an
    /// expression.
    pub(crate) fn in_group<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        self.group_depth += 1;
        let no_cast = std::mem::replace(&mut self.no_cast, false);
        let r = f(self);
        self.no_cast = no_cast;
        self.group_depth -= 1;
        r
    }

    fn parse_paren_or_tuple_inner(&mut self) -> ParseResult<Expr> {
        let lparen = self.advance();
        self.skip_newlines();
        if matches!(self.peek_kind(), TokenKind::RParen) {
            let rp = self.advance();
            return Ok(Expr {
                kind: ExprKind::Tuple(Vec::new()),
                span: merge_spans(&lparen.span, &rp.span),
            });
        }
        if let TokenKind::Identifier(name) = self.peek_kind().clone() {
            if matches!(self.peek_kind_at(1), TokenKind::Colon)
                && matches!(self.peek_kind_at(2), TokenKind::Eq)
            {
                self.advance();
                self.advance();
                self.advance();
                self.skip_newlines();
                let value = self.parse_expr()?;
                self.skip_newlines();
                let rp = self.expect(&TokenKind::RParen, "`)`")?;
                return Ok(Expr {
                    kind: ExprKind::Walrus {
                        name,
                        value: Box::new(value),
                    },
                    span: merge_spans(&lparen.span, &rp.span),
                });
            }
        }
        let first = self.parse_expr()?;
        self.skip_newlines();
        if matches!(self.peek_kind(), TokenKind::For) {
            return self.parse_comprehension(lparen.span, crate::ast::CompKind::Gen, None, first);
        }
        if matches!(self.peek_kind(), TokenKind::RParen) {
            let rp = self.advance();
            let span = merge_spans(&lparen.span, &rp.span);
            return Ok(Expr {
                kind: ExprKind::Paren(Box::new(first)),
                span,
            });
        }
        let mut items = vec![first];
        while self.eat(&TokenKind::Comma) {
            self.skip_newlines();
            if matches!(self.peek_kind(), TokenKind::RParen) {
                break;
            }
            items.push(self.parse_expr()?);
            self.skip_newlines();
        }
        let rp = self.expect(&TokenKind::RParen, "`)`")?;
        let span = merge_spans(&lparen.span, &rp.span);
        if items.len() > 6 {
            return Err(RavenError::parse(
                ParseError::Custom("a tuple holds at most 6 items; use a class".into()),
                span,
            ));
        }
        Ok(Expr {
            kind: ExprKind::Tuple(items),
            span,
        })
    }

    /// Parse a `[...]` bracket primary: a list literal `[a, b]`, an empty
    /// list `[]`, an empty map `[:]`, or a map literal `[k: v, ...]`. A
    /// map is distinguished from a list by a `:` at the top level of the
    /// first element; the empty map uses the explicit `[:]` form so the
    /// bare `[]` stays an empty list.
    fn parse_array_lit(&mut self) -> ParseResult<Expr> {
        self.in_group(Self::parse_array_lit_inner)
    }

    fn parse_array_lit_inner(&mut self) -> ParseResult<Expr> {
        let lb = self.advance();
        self.skip_newlines();
        if matches!(self.peek_kind(), TokenKind::Colon)
            && matches!(self.peek_kind_at(1), TokenKind::RBracket)
        {
            return Err(self.legacy("`[:]`", "write `{}` for an empty dict"));
        }
        // Empty list: `[]`.
        if matches!(self.peek_kind(), TokenKind::RBracket) {
            let rb = self.advance();
            let span = merge_spans(&lb.span, &rb.span);
            return Ok(Expr {
                kind: ExprKind::Array(Vec::new()),
                span,
            });
        }
        // Parse the first element expression, then decide list vs map by
        // whether a `:` follows it at the top level.
        let first = self.parse_expr()?;
        self.skip_newlines();
        if matches!(self.peek_kind(), TokenKind::For) {
            return self.parse_comprehension(lb.span, crate::ast::CompKind::List, None, first);
        }
        if matches!(self.peek_kind(), TokenKind::Colon) {
            return self.parse_map_lit(lb.span, first);
        }
        let mut items = vec![first];
        self.skip_newlines();
        if self.eat(&TokenKind::Comma) {
            loop {
                self.skip_newlines();
                if matches!(self.peek_kind(), TokenKind::RBracket) {
                    break;
                }
                items.push(self.parse_expr()?);
                self.skip_newlines();
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }
        let rb = self.expect(&TokenKind::RBracket, "`]`")?;
        let span = merge_spans(&lb.span, &rb.span);
        Ok(Expr {
            kind: ExprKind::Array(items),
            span,
        })
    }

    /// The `for p in xs [if c]` tail of a comprehension and its closing
    /// bracket. The iterable and condition stop short of `a if c else b`, so
    /// the comprehension's own `if` is not read as a conditional value.
    fn parse_comprehension(
        &mut self,
        open: Span,
        kind: crate::ast::CompKind,
        key: Option<Expr>,
        value: Expr,
    ) -> ParseResult<Expr> {
        super::note(|s| s.comprehensions = true);
        let mut clauses = Vec::new();
        loop {
            if self.eat(&TokenKind::For) {
                let pattern = self.parse_for_pattern()?;
                self.expect(&TokenKind::In, "`in`")?;
                let iter = self.parse_logical_or()?;
                clauses.push(crate::ast::CompClause::For { pattern, iter });
            } else if !clauses.is_empty() && self.eat(&TokenKind::If) {
                clauses.push(crate::ast::CompClause::If(self.parse_logical_or()?));
            } else if clauses.is_empty() {
                return Err(self.unexpected("`for`"));
            } else {
                break;
            }
            self.skip_newlines();
        }
        let close = match kind {
            crate::ast::CompKind::List => self.expect(&TokenKind::RBracket, "`]`")?,
            crate::ast::CompKind::Gen => self.expect(&TokenKind::RParen, "`)`")?,
            _ => self.expect(&TokenKind::RBrace, "`}`")?,
        };
        Ok(Expr {
            kind: ExprKind::Comprehension {
                kind,
                key: key.map(Box::new),
                value: Box::new(value),
                clauses,
            },
            span: merge_spans(&open, &close.span),
        })
    }

    /// Parse the remainder of a map literal after the first key has been
    /// read and the following `:` is the next token. `first_key` is that
    /// key. Produces an `ExprKind::MapLit` of `(key, value)` pairs; the
    /// HIR lowers it to `Map.new()` plus one `set(k, v)` per pair.
    fn parse_map_lit(&mut self, lbracket: Span, first_key: Expr) -> ParseResult<Expr> {
        let _ = (lbracket, first_key);
        Err(self.legacy("`[key: value]`", "write a dict as `{key: value}`"))
    }

    /// Parse a `{...}` primary: either a shorthand lambda or a block
    /// expression. The distinguisher is an `Arrow` token at depth 0
    /// before any statement separator outside parens or brackets.
    fn parse_brace_primary(&mut self) -> ParseResult<Expr> {
        let saved = std::mem::replace(&mut self.group_depth, 0);
        let r = self.parse_brace_primary_inner();
        self.group_depth = saved;
        r
    }

    fn parse_brace_primary_inner(&mut self) -> ParseResult<Expr> {
        if self.is_shorthand_lambda() {
            return self.parse_lambda_shorthand();
        }
        if let Some(lit) = self.try_parse_dict_or_single_set()? {
            return Ok(lit);
        }
        if self.is_set_literal() {
            return self.parse_set_lit();
        }
        let block = self.parse_block()?;
        let span = block.span.clone();
        Ok(Expr {
            kind: ExprKind::Block(block),
            span,
        })
    }

    /// `{}` (empty dict), `{k: v, ...}` (dict), or `{x}` (one-element set).
    /// Returns `None` for anything that reads as a block.
    fn try_parse_dict_or_single_set(&mut self) -> ParseResult<Option<Expr>> {
        let saved = self.checkpoint();
        let lb = self.advance();
        self.skip_newlines();
        if matches!(self.peek_kind(), TokenKind::RBrace) {
            let rb = self.advance();
            return Ok(Some(Expr {
                kind: ExprKind::MapLit(Vec::new()),
                span: merge_spans(&lb.span, &rb.span),
            }));
        }
        let starts_statement = matches!(
            self.peek_kind(),
            TokenKind::Let
                | TokenKind::Const
                | TokenKind::Return
                | TokenKind::Break
                | TokenKind::Continue
                | TokenKind::If
                | TokenKind::While
                | TokenKind::For
                | TokenKind::Match
                | TokenKind::Loop
                | TokenKind::Defer
                | TokenKind::Spawn
                | TokenKind::LBrace
        ) || self.peek_word("var");
        if starts_statement {
            self.rewind(saved);
            return Ok(None);
        }
        let Ok(first) = self.parse_expr() else {
            self.rewind(saved);
            return Ok(None);
        };
        self.skip_newlines();
        if matches!(self.peek_kind(), TokenKind::For) {
            return self
                .parse_comprehension(lb.span, crate::ast::CompKind::Set, None, first)
                .map(Some);
        }
        // `{x}` is a one-element set, as in Python; blocks are statements.
        if matches!(self.peek_kind(), TokenKind::RBrace) {
            let rb = self.advance();
            return Ok(Some(Expr {
                kind: ExprKind::SetLit(vec![first]),
                span: merge_spans(&lb.span, &rb.span),
            }));
        }
        if self.eat(&TokenKind::Colon) {
            self.skip_newlines();
            let value = self.parse_expr()?;
            self.skip_newlines();
            if matches!(self.peek_kind(), TokenKind::For) {
                return self
                    .parse_comprehension(lb.span, crate::ast::CompKind::Dict, Some(first), value)
                    .map(Some);
            }
            let mut pairs = vec![(first, value)];
            self.skip_newlines();
            while self.eat(&TokenKind::Comma) {
                self.skip_newlines();
                if matches!(self.peek_kind(), TokenKind::RBrace) {
                    break;
                }
                let k = self.parse_expr()?;
                self.skip_newlines();
                self.expect(&TokenKind::Colon, "`:` in a dict literal")?;
                self.skip_newlines();
                let v = self.parse_expr()?;
                pairs.push((k, v));
                self.skip_newlines();
            }
            let rb = self.expect(&TokenKind::RBrace, "`}`")?;
            return Ok(Some(Expr {
                kind: ExprKind::MapLit(pairs),
                span: merge_spans(&lb.span, &rb.span),
            }));
        }
        self.rewind(saved);
        Ok(None)
    }

    /// Heuristic for a set literal `{ e1, e2, ... }`. The cursor is at the
    /// opening `{`. A set is a brace whose first element is an expression
    /// followed, at brace depth 1, by a `,` before any statement separator
    /// (`;` or newline) or the closing `}`. A single-element `{ x }` is a
    /// block (it preserves the existing one-tail-expression behavior), so a
    /// set always carries at least one comma. An empty `{}` is a block, and
    /// an empty set is written `Set.new()`.
    fn is_set_literal(&self) -> bool {
        let mut depth_paren = 0i32;
        let mut depth_bracket = 0i32;
        let mut depth_brace = 0i32;
        let mut i = self.pos;
        let mut seen_token = false;
        while i < self.tokens.len() {
            let k = &self.tokens[i].kind;
            match k {
                TokenKind::LBrace => depth_brace += 1,
                TokenKind::RBrace => {
                    depth_brace -= 1;
                    if depth_brace == 0 {
                        return false;
                    }
                }
                TokenKind::LParen => depth_paren += 1,
                TokenKind::RParen => depth_paren -= 1,
                TokenKind::LBracket => depth_bracket += 1,
                TokenKind::RBracket => depth_bracket -= 1,
                TokenKind::Comma if depth_brace == 1 && depth_paren == 0 && depth_bracket == 0 => {
                    return seen_token;
                }
                // A statement keyword right after `{` is always a block.
                TokenKind::Let | TokenKind::Return | TokenKind::Break | TokenKind::Continue
                    if depth_brace == 1 && !seen_token =>
                {
                    return false;
                }
                TokenKind::Semi | TokenKind::Newline
                    if depth_brace == 1 && depth_paren == 0 && depth_bracket == 0 =>
                {
                    return false;
                }
                TokenKind::Eof => return false,
                _ => {
                    if depth_brace == 1 {
                        seen_token = true;
                    }
                }
            }
            i += 1;
        }
        false
    }

    /// Parse a set literal `{ e1, e2, ... }`. Produces an
    /// `ExprKind::SetLit`; the HIR lowers it to `Set.new()` plus one
    /// `add(e)` per element. The cursor is at the opening `{`.
    fn parse_set_lit(&mut self) -> ParseResult<Expr> {
        let lb = self.advance(); // {
        let mut items = Vec::new();
        self.skip_newlines();
        loop {
            self.skip_newlines();
            if matches!(self.peek_kind(), TokenKind::RBrace) {
                break;
            }
            items.push(self.parse_expr()?);
            self.skip_newlines();
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        let rb = self.expect(&TokenKind::RBrace, "`}`")?;
        let span = merge_spans(&lb.span, &rb.span);
        Ok(Expr {
            kind: ExprKind::SetLit(items),
            span,
        })
    }

    /// Heuristic: look forward from the `{` to find an `Arrow` at brace
    /// depth 0 before we leave the brace. If found, the brace is a
    /// shorthand lambda.
    fn is_shorthand_lambda(&self) -> bool {
        // Cursor is at `{`. Scan forward.
        let mut depth_paren = 0i32;
        let mut depth_bracket = 0i32;
        let mut depth_brace = 0i32;
        let mut i = self.pos;
        while i < self.tokens.len() {
            let k = &self.tokens[i].kind;
            match k {
                TokenKind::LBrace => depth_brace += 1,
                TokenKind::RBrace => {
                    depth_brace -= 1;
                    if depth_brace == 0 {
                        return false;
                    }
                }
                TokenKind::LParen => depth_paren += 1,
                TokenKind::RParen => depth_paren -= 1,
                TokenKind::LBracket => depth_bracket += 1,
                TokenKind::RBracket => depth_bracket -= 1,
                TokenKind::Arrow if depth_brace == 1 && depth_paren == 0 && depth_bracket == 0 => {
                    return true;
                }
                TokenKind::Newline | TokenKind::Semi
                    if depth_brace == 1 && depth_paren == 0 && depth_bracket == 0 =>
                {
                    return false;
                }
                TokenKind::Eof => return false,
                _ => {}
            }
            i += 1;
        }
        false
    }

    fn parse_lambda_shorthand(&mut self) -> ParseResult<Expr> {
        Err(self.legacy("`{ x -> ... }`", "write a lambda as `x => ...`"))
    }

    fn parse_lambda_fun(&mut self) -> ParseResult<Expr> {
        Err(self.legacy(
            "`fun(params) { ... }` as a value",
            "write a lambda as `(a, b) => ...`",
        ))
    }

    /// Parse a macro invocation `name!(...)` / `name![...]` / `name!{...}`
    /// after the name has been consumed. The `!` is at the cursor. The
    /// argument tokens are captured raw for the formatter to render.
    pub(crate) fn parse_macro_call(&mut self, name: String, name_span: Span) -> ParseResult<Expr> {
        self.expect(&TokenKind::Bang, "`!`")?;
        let (delim, open, close) = match self.peek_kind() {
            TokenKind::LParen => (MacroDelim::Paren, TokenKind::LParen, TokenKind::RParen),
            TokenKind::LBracket => (
                MacroDelim::Bracket,
                TokenKind::LBracket,
                TokenKind::RBracket,
            ),
            TokenKind::LBrace => (MacroDelim::Brace, TokenKind::LBrace, TokenKind::RBrace),
            _ => return Err(self.unexpected("`(`, `[`, or `{` after a macro name")),
        };
        self.advance(); // opening delimiter
        let (tokens, close_span) = self.capture_balanced(&open, &close)?;
        let span = merge_spans(&name_span, &close_span);
        Ok(Expr {
            kind: ExprKind::MacroCall(MacroCall {
                name,
                delim,
                tokens,
            }),
            span,
        })
    }

    /// Collect tokens up to the delimiter that closes an already-consumed
    /// `open`, tracking nesting of the same delimiter pair. Consumes the
    /// closing delimiter and returns the inner tokens plus the close span.
    pub(crate) fn capture_balanced(
        &mut self,
        open: &TokenKind,
        close: &TokenKind,
    ) -> ParseResult<(Vec<Token>, Span)> {
        let mut depth = 1usize;
        let mut toks: Vec<Token> = Vec::new();
        loop {
            if matches!(self.peek_kind(), TokenKind::Eof) {
                return Err(self.unexpected("a matching closing delimiter"));
            }
            if self.peek_kind() == open {
                depth += 1;
            } else if self.peek_kind() == close {
                depth -= 1;
                if depth == 0 {
                    let closing = self.advance();
                    return Ok((toks, closing.span));
                }
            }
            toks.push(self.advance());
        }
    }

    fn parse_ident_primary(&mut self) -> ParseResult<Expr> {
        let (name, name_span) = self.expect_ident("identifier")?;
        // Macro invocation `name!(...)`. The compile pipeline expands macros
        // before parsing, so this is reached only by the formatter parsing
        // un-expanded source.
        if matches!(self.peek_kind(), TokenKind::Bang) {
            return self.parse_macro_call(name, name_span);
        }
        // Optional generics, only when the trial succeeds.
        let mut generics = Vec::new();
        if matches!(self.peek_kind(), TokenKind::Lt) || self.bracket_opens_type_args() {
            if let Some(args) = self.try_parse_type_args_for_call() {
                generics = args;
            }
        }
        // Struct literal: `Name { ... }` when struct literals are not
        // suppressed in the current context.
        if !self.no_struct_literal && matches!(self.peek_kind(), TokenKind::LBrace) {
            // Look further: it could still be a block following another
            // expression in some weird context. In the spec, a `{` right
            // after an ident in expression position is a struct literal,
            // and the `no_struct_literal` flag covers the if/while/for
            // exception.
            let saved = self.checkpoint();
            self.advance(); // {
                            // Probe: a struct literal field list is either empty,
                            // shorthand idents, or `name: expr` pairs. If the first
                            // non separator token is not an identifier followed by
                            // `:`, `,`, newline, or `}`, treat as not a struct lit.
            self.skip_separators();
            let probe_ok = match self.peek_kind() {
                TokenKind::RBrace => true,
                TokenKind::Identifier(_) => matches!(
                    self.peek_kind_at(1),
                    TokenKind::Colon | TokenKind::Comma | TokenKind::Newline | TokenKind::RBrace
                ),
                _ => false,
            };
            if probe_ok {
                return Err(self.legacy(
                    &format!("`{name} {{ field: value }}`"),
                    &format!("construct it as `{name}(field: value)`"),
                ));
            }
            // Rewind: this `{` is not a struct literal after all.
            self.rewind(saved);
        }
        Ok(Expr {
            kind: ExprKind::Ident { name, generics },
            span: name_span,
        })
    }

    /// Try to parse a `< ... >` type argument list for a call or path
    /// in expression context. On failure (it was a comparison after
    /// all), rewinds and returns `None`.
    pub(crate) fn try_parse_type_args_for_call(&mut self) -> Option<Vec<Type>> {
        let saved = self.checkpoint();
        if self.bracket_opens_type_args() {
            if let Ok((args, _)) = self.parse_bracket_type_args() {
                if matches!(
                    self.peek_kind(),
                    TokenKind::LParen | TokenKind::Dot | TokenKind::LBrace
                ) {
                    return Some(args);
                }
            }
            self.rewind(saved);
            return None;
        }
        None
    }

    // ----- control flow -----

    fn parse_if(&mut self) -> ParseResult<Expr> {
        if matches!(self.peek_kind_at(1), TokenKind::Let) {
            return self.parse_if_let();
        }
        let if_tok = self.advance();
        let cond = self.parse_expr_no_struct()?;
        let then_branch = self.parse_block()?;
        let mut span = merge_spans(&if_tok.span, &then_branch.span);
        let else_branch = if self.eat_else() {
            self.skip_newlines();
            if matches!(self.peek_kind(), TokenKind::If) {
                let nested = self.parse_if()?;
                span = merge_spans(&span, &nested.span);
                Some(Box::new(ElseBranch::If(nested)))
            } else {
                let block = self.parse_block()?;
                span = merge_spans(&span, &block.span);
                Some(Box::new(ElseBranch::Block(block)))
            }
        } else {
            None
        };
        Ok(Expr {
            kind: ExprKind::If {
                cond: Box::new(cond),
                then_branch,
                else_branch,
            },
            span,
        })
    }

    /// `if let P = e { a } else { b }`
    fn parse_if_let(&mut self) -> ParseResult<Expr> {
        let if_tok = self.advance();
        self.advance();
        let pattern = self.parse_pattern()?;
        self.expect(&TokenKind::Eq, "`=`")?;
        let scrutinee = self.parse_expr_no_struct()?;
        let then_branch = self.parse_block()?;
        let mut span = merge_spans(&if_tok.span, &then_branch.span);
        let else_branch = if self.eat_else() {
            self.skip_newlines();
            if matches!(self.peek_kind(), TokenKind::If) {
                let nested = self.parse_if()?;
                span = merge_spans(&span, &nested.span);
                Some(Box::new(ElseBranch::If(nested)))
            } else {
                let block = self.parse_block()?;
                span = merge_spans(&span, &block.span);
                Some(Box::new(ElseBranch::Block(block)))
            }
        } else {
            None
        };
        Ok(Expr {
            kind: ExprKind::IfLet {
                pattern,
                scrutinee: Box::new(scrutinee),
                then_branch,
                else_branch,
            },
            span,
        })
    }

    /// Consume an `else` even if separated from the previous block by
    /// newlines.
    fn eat_else(&mut self) -> bool {
        let saved = self.checkpoint();
        self.skip_newlines();
        // Python's `elif` reads as `else if`.
        if self.peek_word("elif") {
            // Recorded so a speculative parse that rewinds sees `elif` again.
            self.token_edits
                .push((self.pos, self.tokens[self.pos].clone()));
            self.tokens[self.pos].kind = TokenKind::If;
            return true;
        }
        if self.eat(&TokenKind::Else) {
            true
        } else {
            self.rewind(saved);
            false
        }
    }

    fn parse_match(&mut self) -> ParseResult<Expr> {
        let m = self.advance();
        let scrutinee = self.parse_expr_no_struct()?;
        self.expect(&TokenKind::LBrace, "`{`")?;
        self.skip_separators();
        let mut arms = Vec::new();
        while self.peek_word("case")
            && !matches!(self.peek_kind_at(1), TokenKind::Arrow | TokenKind::Comma)
        {
            self.advance();
            self.in_case_pattern = true;
            let pattern = self.parse_pattern();
            self.in_case_pattern = false;
            let pattern = pattern?;
            let guard = if self.eat(&TokenKind::If) {
                Some(self.parse_expr_no_struct()?)
            } else {
                None
            };
            let block = self.parse_block()?;
            let body = Expr {
                span: block.span.clone(),
                kind: ExprKind::Block(block),
            };
            let span = merge_spans(&pattern.span, &body.span);
            arms.push(MatchArm {
                pattern,
                guard,
                body,
                span,
            });
            self.skip_separators();
        }
        if !matches!(self.peek_kind(), TokenKind::RBrace) {
            return Err(self.legacy(
                "a `pattern -> value` match arm",
                "write `case pattern { ... }`",
            ));
        }
        let rb = self.expect(&TokenKind::RBrace, "`}`")?;
        let span = merge_spans(&m.span, &rb.span);
        Ok(Expr {
            kind: ExprKind::Match {
                scrutinee: Box::new(scrutinee),
                arms,
            },
            span,
        })
    }

    fn parse_loop(&mut self) -> ParseResult<Expr> {
        let lp = self.advance();
        let body = self.parse_block()?;
        let span = merge_spans(&lp.span, &body.span);
        Ok(Expr {
            kind: ExprKind::Loop(body),
            span,
        })
    }

    fn parse_while(&mut self) -> ParseResult<Expr> {
        if matches!(self.peek_kind_at(1), TokenKind::Let) {
            return self.parse_while_let();
        }
        let w = self.advance();
        let cond = self.parse_expr_no_struct()?;
        let body = self.parse_block()?;
        let span = merge_spans(&w.span, &body.span);
        self.loop_else(Expr {
            kind: ExprKind::While {
                cond: Box::new(cond),
                body,
            },
            span,
        })
    }

    /// An optional `else { }` after a `for` or `while` loop.
    fn loop_else(&mut self, looped: Expr) -> ParseResult<Expr> {
        let saved = self.checkpoint();
        self.skip_newlines();
        if !(matches!(self.peek_kind(), TokenKind::Else)
            && matches!(self.peek_kind_at(1), TokenKind::LBrace))
        {
            self.rewind(saved);
            return Ok(looped);
        }
        self.advance();
        let else_block = self.parse_block()?;
        let span = merge_spans(&looped.span, &else_block.span);
        Ok(Expr {
            kind: ExprKind::LoopElse {
                looped: Box::new(looped),
                else_block,
            },
            span,
        })
    }

    /// `while let P = e { body }`
    fn parse_while_let(&mut self) -> ParseResult<Expr> {
        let w = self.advance();
        self.advance();
        let pattern = self.parse_pattern()?;
        self.expect(&TokenKind::Eq, "`=`")?;
        let scrutinee = self.parse_expr_no_struct()?;
        let body = self.parse_block()?;
        let span = merge_spans(&w.span, &body.span);
        Ok(Expr {
            kind: ExprKind::WhileLet {
                pattern,
                scrutinee: Box::new(scrutinee),
                body,
            },
            span,
        })
    }

    fn parse_for(&mut self) -> ParseResult<Expr> {
        if self.is_c_style_for() {
            return Err(
                self.custom("Raven has no C-style `for`; write `for i in range(0, n) { ... }`")
            );
        }
        let f = self.advance();
        let pattern = self.parse_for_pattern()?;
        self.expect(&TokenKind::In, "`in`")?;
        let iter = self.parse_expr_no_struct()?;
        let body = self.parse_block()?;
        let span = merge_spans(&f.span, &body.span);
        self.loop_else(Expr {
            kind: ExprKind::For {
                pattern,
                iter: Box::new(iter),
                body,
            },
            span,
        })
    }

    /// A `for` pattern, where `i, x` means `(i, x)` as in Python.
    fn parse_for_pattern(&mut self) -> ParseResult<crate::ast::Pattern> {
        let pattern = self.parse_pattern()?;
        if !matches!(self.peek_kind(), TokenKind::Comma) {
            return Ok(pattern);
        }
        let mut elements = vec![pattern];
        while self.eat(&TokenKind::Comma) {
            elements.push(self.parse_pattern()?);
        }
        let span = merge_spans(&elements[0].span, &elements[elements.len() - 1].span);
        Ok(crate::ast::Pattern {
            kind: crate::ast::PatternKind::Tuple {
                name: None,
                elements,
            },
            span,
        })
    }

    // ----- blocks -----

    /// `for (init; cond; step)`: a `;` inside the parentheses after `for`.
    fn is_c_style_for(&self) -> bool {
        if !matches!(self.peek_kind_at(1), TokenKind::LParen) {
            return false;
        }
        let mut depth = 0usize;
        let mut i = 1;
        loop {
            match self.peek_kind_at(i) {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => {
                    depth -= 1;
                    if depth == 0 {
                        return false;
                    }
                }
                TokenKind::Semi if depth == 1 => return true,
                TokenKind::Eof | TokenKind::LBrace => return false,
                _ => {}
            }
            i += 1;
        }
    }

    /// Parse a `{...}` block expression.
    pub(crate) fn parse_block(&mut self) -> ParseResult<Block> {
        let saved = std::mem::replace(&mut self.group_depth, 0);
        let r = self.parse_block_inner();
        self.group_depth = saved;
        r
    }

    fn parse_block_inner(&mut self) -> ParseResult<Block> {
        if matches!(self.peek_kind(), TokenKind::Colon) {
            return Err(self.colon_block("{ ... }"));
        }
        if matches!(self.peek_kind(), TokenKind::Eq) {
            return Err(self
                .custom("expected `{`, found `=`")
                .with_hint("use `==` to compare; `=` assigns"));
        }
        let lb = self.expect(&TokenKind::LBrace, "`{`")?;
        self.skip_separators();
        let (stmts, trailing) = self.parse_block_body_until_rbrace()?;
        let rb = self.expect(&TokenKind::RBrace, "`}`")?;
        let span = merge_spans(&lb.span, &rb.span);
        Ok(Block {
            stmts,
            trailing,
            span,
        })
    }

    /// Parse the body of a block (everything between `{` and `}`) and
    /// return the statement vector plus optional trailing expression.
    /// The caller is responsible for consuming the surrounding braces.
    fn parse_block_body_until_rbrace(
        &mut self,
    ) -> ParseResult<(Vec<crate::ast::Stmt>, Option<Box<Expr>>)> {
        use crate::ast::{Stmt, StmtKind};
        let mut stmts: Vec<Stmt> = Vec::new();
        loop {
            self.skip_separators();
            if matches!(self.peek_kind(), TokenKind::RBrace | TokenKind::Eof) {
                break;
            }
            // In recovery mode a failed statement is recorded and skipped to
            // the next statement boundary, so later statements in the same
            // body still parse. Outside recovery the error aborts the parse.
            let stmt = if self.recovering {
                match self.parse_stmt() {
                    Ok(s) => s,
                    Err(e) => {
                        self.errors.push(e);
                        self.recover_to_next_stmt();
                        continue;
                    }
                }
            } else {
                self.parse_stmt()?
            };
            // Detect trailing expression: a bare expression statement
            // followed by only newlines (not semicolons) before the
            // closing `}` becomes the block's value. A `;` terminates
            // the expression as a statement explicitly.
            let is_expr_stmt = matches!(stmt.kind, StmtKind::Expr(_));
            let mut at_trailing = is_expr_stmt;
            if at_trailing {
                let saved = self.checkpoint();
                while matches!(self.peek_kind(), TokenKind::Newline) {
                    self.advance();
                }
                let reached_brace = matches!(self.peek_kind(), TokenKind::RBrace);
                if !reached_brace {
                    self.rewind(saved);
                    at_trailing = false;
                }
            }
            if at_trailing {
                let trailing = match stmt.kind {
                    StmtKind::Expr(e) => e,
                    _ => unreachable!(),
                };
                return Ok((stmts, Some(Box::new(trailing))));
            }
            stmts.push(stmt);
        }
        Ok((stmts, None))
    }

    // ----- newline helpers -----

    /// Consume newlines only when they sit between two expression
    /// tokens. Used at every continuation point in the precedence
    /// ladder, called after the LHS has been parsed.
    pub(crate) fn skip_newlines_at_continuation(&mut self) {
        // Look ahead past newlines: if what follows is a binary
        // operator or postfix opener, consume them. Otherwise leave
        // the newline in place (it may terminate the statement).
        let saved = self.checkpoint();
        self.skip_newlines();
        if self.is_continuation_token() {
            // Newlines have been consumed.
        } else {
            self.rewind(saved);
        }
    }

    fn is_continuation_token(&self) -> bool {
        if self.group_depth > 0 && self.is_group_continuation_token() {
            return true;
        }
        // `+` and `-` are deliberately absent: a line that begins with one is a
        // new statement over a signed value (`-1`), not a continuation of the
        // line above. Treating them as continuations silently merged two
        // statements. The remaining operators cannot begin a statement, so a
        // line starting with one is unambiguously a continuation.
        matches!(
            self.peek_kind(),
            TokenKind::Star
                | TokenKind::StarStar
                | TokenKind::Slash
                | TokenKind::Percent
                | TokenKind::EqEq
                | TokenKind::NotEq
                | TokenKind::Lt
                | TokenKind::Gt
                | TokenKind::LtEq
                | TokenKind::GtEq
                | TokenKind::AndAnd
                | TokenKind::OrOr
                | TokenKind::Amp
                | TokenKind::Pipe
                | TokenKind::Caret
                | TokenKind::Shl
                | TokenKind::Shr
                | TokenKind::DotDot
                | TokenKind::DotDotEq
                | TokenKind::Dot
                | TokenKind::Question
                | TokenKind::LParen
                | TokenKind::LBracket
        )
    }

    /// Operators that may begin a continuation line only inside `(...)` or
    /// `[...]`, where a newline cannot end a statement.
    fn is_group_continuation_token(&self) -> bool {
        match self.peek_kind() {
            TokenKind::Plus | TokenKind::Minus | TokenKind::In | TokenKind::If => true,
            TokenKind::Identifier(w) => match w.as_str() {
                "and" | "or" | "div" => true,
                "not" => matches!(self.peek_kind_at(1), TokenKind::In),
                _ => false,
            },
            _ => false,
        }
    }
}

/// Split the decoded text of a `"..."` literal into interpolation
/// fragments. The lexer has already decoded escapes; a real `${...}`
/// appears verbatim as the bytes `$ { ... }`, while an escaped `\$`
/// appears as [`ESCAPED_DOLLAR_SENTINEL`] immediately followed by `$`.
///
/// Each real `${...}` snippet is re-lexed and re-parsed as a standalone
/// Raven expression. The embedded expression's spans are anchored to a
/// synthetic per-fragment source path so that the resolver, type
/// checker, and lowering passes (all of which key on file plus byte
/// range) never collide a fragment's spans with the surrounding source
/// or with another fragment.
///
/// A literal with no real `${...}` yields a single
/// [`StrFragment::Literal`] (with the sentinel stripped). The caller
/// collapses an all-literal result back to a plain `ExprKind::Str`.
fn split_interpolation(
    decoded: &str,
    span: &Span,
    macros: &crate::macros::MacroTable,
) -> ParseResult<(Vec<StrFragment>, crate::macros::DefSites)> {
    let mut fragments: Vec<StrFragment> = Vec::new();
    let mut def_sites = crate::macros::DefSites::new();
    let mut text = String::new();
    let mut frag_index = 0usize;
    let bytes = decoded.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // An escaped dollar is the sentinel followed by `$`; emit a
        // literal `$` and skip the sentinel so `\${x}` is literal text.
        if decoded[i..].starts_with(ESCAPED_DOLLAR_SENTINEL) {
            let sentinel_len = ESCAPED_DOLLAR_SENTINEL.len_utf8();
            text.push('$');
            // Skip the sentinel and the `$` byte that follows it.
            i += sentinel_len;
            if i < bytes.len() && bytes[i] == b'$' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
            // Find the matching `}` with brace-depth tracking so a
            // nested `{ }` inside the expression does not close early.
            let start = i + 2;
            let mut depth = 1usize;
            let mut j = start;
            while j < bytes.len() {
                match bytes[j] {
                    b'"' => {
                        // Skip a nested string literal so braces or quotes
                        // inside it do not affect the interpolation's brace
                        // depth or close it early.
                        j += 1;
                        while j < bytes.len() {
                            match bytes[j] {
                                b'\\' => j += 2,
                                b'"' => {
                                    j += 1;
                                    break;
                                }
                                _ => j += 1,
                            }
                        }
                        continue;
                    }
                    b'\'' => {
                        // Skip a char literal for the same reason: a `{`, `}`,
                        // or `"` inside `'...'` must not affect the brace depth.
                        j += 1;
                        while j < bytes.len() {
                            match bytes[j] {
                                b'\\' => j += 2,
                                b'\'' => {
                                    j += 1;
                                    break;
                                }
                                _ => j += 1,
                            }
                        }
                        continue;
                    }
                    b'{' => depth += 1,
                    b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            if depth != 0 {
                return Err(RavenError::parse(
                    ParseError::Custom("unterminated `${` interpolation in string literal".into()),
                    span.clone(),
                ));
            }
            // Flush the pending literal text.
            if !text.is_empty() {
                fragments.push(StrFragment::Literal(std::mem::take(&mut text)));
            }
            let snippet = &decoded[start..j];
            if snippet.trim().is_empty() {
                return Err(RavenError::parse(
                    ParseError::Custom("empty `${}` interpolation in string literal".into()),
                    span.clone(),
                ));
            }
            // Where the fragment starts in the file: past the opening quote
            // and the `${`. Escapes earlier in the literal can shift this a
            // little, which only moves a diagnostic's column.
            let low = (1usize << 40) - 1;
            let origin = (span.start & low) + 1 + start;
            let (expr, frag_def_sites) =
                parse_interpolation_snippet(snippet, span, frag_index, origin, macros)?;
            def_sites.extend(frag_def_sites);
            fragments.push(StrFragment::Expr(Box::new(expr)));
            frag_index += 1;
            i = j + 1;
            continue;
        }
        let c = decoded[i..].chars().next().unwrap_or(' ');
        text.push(c);
        i += c.len_utf8();
    }
    if !text.is_empty() {
        fragments.push(StrFragment::Literal(text));
    }
    Ok((fragments, def_sites))
}

/// Re-lex and re-parse a single `${...}` snippet into an [`Expr`].
///
/// The snippet is parsed against a synthetic source file whose path is
/// derived from the enclosing literal's span and the fragment index, so
/// every fragment's spans occupy a private `(file, byte-range)` keyspace
/// that cannot collide with real source spans. Parse errors are
/// re-anchored to the literal's span so the diagnostic points the reader
/// at the offending string.
/// A `${value:spec}` format spec, Python's
/// `[[fill]align][sign][#][0][width][grouping][.precision][type]`. A spec
/// that only sets fill, alignment, width and precision is `simple` and lowers
/// to the prelude padding calls; any other goes to the value's `__format`.
struct FormatSpec {
    fill: char,
    /// None when the spec gives no alignment: numbers then go right, as in
    /// Python, and everything else left.
    align: Option<char>,
    width: Option<i64>,
    precision: Option<i64>,
    simple: bool,
    raw: std::string::String,
}

/// The parts a format spec may have, for the error on one that does not parse.
const SPEC_HELP: &str = "a spec is `[[fill]align][sign][#][0][width][,|_][.precision][type]`, \
     with align one of `< > ^ =` and type one of `b c d e E f F g G n o s x X %`";

/// Split a trailing format spec off an interpolation snippet. Only a suffix
/// after the last `:` that is a whole valid spec counts, so a dict literal or
/// named argument inside `${...}` is left alone.
fn split_format_spec(snippet: &str) -> Option<(&str, FormatSpec)> {
    let colon = snippet.rfind(':')?;
    let (value, spec) = (&snippet[..colon], &snippet[colon + 1..]);
    if value.trim().is_empty() || spec.is_empty() {
        return None;
    }
    parse_format_spec(spec).map(|s| (value, s))
}

/// The spec of a `${value:spec}` snippet as written, for the formatter.
pub(crate) fn snippet_spec(snippet: &str) -> Option<&str> {
    let colon = snippet.rfind(':')?;
    split_format_spec(snippet).map(|_| &snippet[colon + 1..])
}

/// Whether two specs lower to the same formatting calls.
pub(crate) fn same_format_spec(a: &str, b: &str) -> bool {
    match (parse_format_spec(a), parse_format_spec(b)) {
        (Some(x), Some(y)) => {
            if !x.simple || !y.simple {
                return x.raw == y.raw;
            }
            (x.fill, x.align, x.width, x.precision) == (y.fill, y.align, y.width, y.precision)
        }
        _ => false,
    }
}

fn parse_format_spec(spec: &str) -> Option<FormatSpec> {
    let chars: Vec<char> = spec.chars().collect();
    let mut i = 0;
    let mut fill = ' ';
    let mut align = None;
    let is_align = |c: char| matches!(c, '<' | '>' | '^' | '=');
    if chars.len() >= 2 && is_align(chars[1]) {
        fill = chars[0];
        align = Some(chars[1]);
        i = 2;
    } else if !chars.is_empty() && is_align(chars[0]) {
        align = Some(chars[0]);
        i = 1;
    }
    let mut simple = align != Some('=');
    if chars.get(i).is_some_and(|c| matches!(c, '+' | '-' | ' ')) {
        simple = false;
        i += 1;
    }
    if chars.get(i) == Some(&'#') {
        simple = false;
        i += 1;
    }
    if chars.get(i) == Some(&'0') {
        if align.is_none() {
            fill = '0';
            align = Some('>');
        }
        i += 1;
    }
    let digits = |i: &mut usize| {
        let start = *i;
        while chars.get(*i).is_some_and(|c| c.is_ascii_digit()) {
            *i += 1;
        }
        (*i > start).then(|| {
            chars[start..*i]
                .iter()
                .collect::<std::string::String>()
                .parse::<i64>()
                .ok()
        })?
    };
    let width = digits(&mut i);
    if chars.get(i).is_some_and(|c| matches!(c, ',' | '_')) {
        simple = false;
        i += 1;
    }
    let mut precision = None;
    if chars.get(i) == Some(&'.') {
        i += 1;
        precision = Some(digits(&mut i)?);
    }
    if let Some(&t) = chars.get(i) {
        if !"bcdeEfFgGnosxX%".contains(t) {
            return None;
        }
        if !matches!(t, 'f' | 'd' | 's') {
            simple = false;
        }
        i += 1;
    }
    if i != chars.len() {
        return None;
    }
    if simple && width.is_none() && precision.is_none() {
        return None;
    }
    let align = align.or(precision.is_some().then_some('>'));
    Some(FormatSpec {
        fill,
        align,
        width,
        precision,
        simple,
        raw: spec.to_string(),
    })
}

/// Wrap `value` in the prelude formatting calls `spec` asks for.
fn apply_format_spec(value: Expr, spec: &FormatSpec) -> Expr {
    let at = |e: &Expr| e.span.in_copy(crate::span::next_copy_id());
    let call = |name: &str, args: Vec<Expr>, span: Span| Expr {
        kind: ExprKind::Call {
            callee: Box::new(Expr {
                kind: ExprKind::Ident {
                    name: name.to_string(),
                    generics: Vec::new(),
                },
                span: span.in_copy(crate::span::next_copy_id()),
            }),
            args,
        },
        span,
    };
    let lit = |kind: ExprKind, e: &Expr| Expr { kind, span: at(e) };
    let mut out = value;
    if !spec.simple {
        let raw = lit(ExprKind::Str(spec.raw.clone()), &out);
        let span = at(&out);
        return Expr {
            kind: ExprKind::MethodCall {
                receiver: Box::new(out),
                name: "__format".into(),
                generics: Vec::new(),
                args: vec![raw],
            },
            span,
        };
    }
    if let (Some(w), None) = (spec.width, spec.align) {
        let width = lit(ExprKind::Int(w), &out);
        let fill = lit(ExprKind::Str(spec.fill.to_string()), &out);
        let span = at(&out);
        return Expr {
            kind: ExprKind::MethodCall {
                receiver: Box::new(out),
                name: "__fmt_width".into(),
                generics: Vec::new(),
                args: vec![width, fill],
            },
            span,
        };
    }
    if let Some(p) = spec.precision {
        let places = lit(ExprKind::Int(p), &out);
        let span = at(&out);
        out = call("__fmt_float", vec![out, places], span);
    } else {
        let span = at(&out);
        out = Expr {
            kind: ExprKind::MethodCall {
                receiver: Box::new(out),
                name: "to_string".into(),
                generics: Vec::new(),
                args: Vec::new(),
            },
            span,
        };
    }
    if let Some(w) = spec.width {
        let width = lit(ExprKind::Int(w), &out);
        let align = lit(ExprKind::Str(spec.align.unwrap_or('<').to_string()), &out);
        let fill = lit(ExprKind::Str(spec.fill.to_string()), &out);
        let span = at(&out);
        out = call("__fmt_pad", vec![out, width, align, fill], span);
    }
    out
}

/// `${x:spec}`, `${x!r}`, and `${x=}` (which writes `x=` before the value),
/// in Python's order `${x=!r:spec}`. None when the snippet has none of them
/// or its value does not parse that way.
fn decorated_snippet(
    snippet: &str,
    span: &Span,
    frag_index: usize,
    origin: usize,
    macros: &crate::macros::MacroTable,
) -> Option<(Expr, crate::macros::DefSites)> {
    let (mut body, spec) = match split_format_spec(snippet) {
        Some((v, s)) => (v, Some(s)),
        None => (snippet, None),
    };
    let mut conv = None;
    let t = body.trim_end();
    for c in ["!r", "!s"] {
        if let Some(rest) = t.strip_suffix(c) {
            if !rest.trim().is_empty() {
                conv = Some(c);
                body = rest;
            }
        }
    }
    let mut echo = None;
    let t = body.trim_end();
    if let Some(rest) = t.strip_suffix('=') {
        if !rest.ends_with(['=', '!', '<', '>']) && !rest.trim().is_empty() {
            echo = Some(body.to_string());
            body = rest;
        }
    }
    if spec.is_none() && conv.is_none() && echo.is_none() {
        return None;
    }
    let (mut value, sites) =
        parse_interpolation_snippet(body, span, frag_index, origin, macros).ok()?;
    let at = |e: &Expr| e.span.in_copy(crate::span::next_copy_id());
    let method = |recv: Expr, name: &str| {
        let span = at(&recv);
        Expr {
            kind: ExprKind::MethodCall {
                receiver: Box::new(recv),
                name: name.into(),
                generics: Vec::new(),
                args: Vec::new(),
            },
            span,
        }
    };
    match conv {
        Some("!r") => value = method(value, "repr"),
        Some(_) => value = method(value, "to_string"),
        None if echo.is_some() && spec.is_none() => value = method(value, "repr"),
        None => {}
    }
    if let Some(spec) = &spec {
        value = apply_format_spec(value, spec);
    }
    if let Some(text) = echo {
        let label = Expr {
            kind: ExprKind::Str(text),
            span: at(&value),
        };
        let span = at(&value);
        value = Expr {
            kind: ExprKind::Binary {
                op: BinaryOp::Add,
                lhs: Box::new(label),
                rhs: Box::new(value),
            },
            span,
        };
    }
    Some((value, sites))
}

fn parse_interpolation_snippet(
    snippet: &str,
    span: &Span,
    frag_index: usize,
    origin: usize,
    macros: &crate::macros::MacroTable,
) -> ParseResult<(Expr, crate::macros::DefSites)> {
    if let Some(r) = decorated_snippet(snippet, span, frag_index, origin, macros) {
        return Ok(r);
    }
    let synthetic = std::path::PathBuf::from(format!(
        "{}<interp:{}:{}>",
        span.file.display(),
        origin,
        frag_index
    ));
    let tokens = Lexer::new(snippet.to_string(), synthetic)
        .tokenize()
        .map_err(|e| reanchor(e, span))?;
    // A macro call may appear inside the fragment (`"${twice!(n)}"`). The
    // file's main pre-pass never saw it (the call lived inside a string
    // token), so expand it here against the file's macro table before
    // parsing. A no-op when the file defines no macros.
    let (tokens, mut def_sites) =
        crate::macros::expand_with_table(&tokens, macros).map_err(|e| reanchor(e, span))?;
    let mut parser = Parser::new_with_macros(&tokens, macros.clone());
    parser.skip_newlines();
    let expr = parser.parse_expr().map_err(|e| reanchor(e, span))?;
    parser.skip_newlines();
    if !parser.is_at_end() {
        let snippet = snippet.trim();
        let msg = match parser.peek_kind() {
            TokenKind::Colon => {
                let spec = snippet.rsplit(':').next().unwrap_or("");
                format!("`{spec}` in `${{{snippet}}}` is not a format spec; {SPEC_HELP}")
            }
            _ => format!("`${{{snippet}}}` interpolation must contain a single expression"),
        };
        return Err(RavenError::parse(ParseError::Custom(msg), span.clone()));
    }
    // A fragment can itself hold a nested interpolation, so fold in the def-sites
    // the inner parser collected as well.
    def_sites.extend(parser.def_sites);
    Ok((expr, def_sites))
}

/// Re-anchor an error raised while parsing an interpolation snippet onto
/// the enclosing string literal's span, preserving the error kind and
/// hint. The snippet's synthetic span is not useful to a reader.
fn reanchor(err: RavenError, span: &Span) -> RavenError {
    match err {
        RavenError::Lex(k, _, h) => {
            let mut e = RavenError::Lex(k, span.clone(), None);
            if let Some(h) = h {
                e = e.with_hint(h);
            }
            e
        }
        RavenError::Parse(k, _, h) => {
            let mut e = RavenError::Parse(k, span.clone(), None);
            if let Some(h) = h {
                e = e.with_hint(h);
            }
            e
        }
        RavenError::Resolve(k, _, h) => {
            let mut e = RavenError::Resolve(k, span.clone(), None);
            if let Some(h) = h {
                e = e.with_hint(h);
            }
            e
        }
        RavenError::Type(k, _, h) => {
            let mut e = RavenError::Type(k, span.clone(), None);
            if let Some(h) = h {
                e = e.with_hint(h);
            }
            e
        }
    }
}
