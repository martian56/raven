//! Pattern parsing for `match` arms and `for` heads.

use crate::ast::{FieldPattern, LiteralPattern, Pattern, PatternKind};
use crate::error::ParseError;
use crate::lexer::{TokenKind, ESCAPED_DOLLAR_SENTINEL};

use super::{merge_spans, ParseResult, Parser};

impl Parser {
    /// Whether the `{ ... }` group at the cursor is followed by another `{`,
    /// as in `case Point { x, y } { body }`.
    fn brace_group_followed_by_brace(&self) -> bool {
        let mut depth = 0i32;
        let mut i = 0usize;
        loop {
            match self.peek_kind_at(i) {
                TokenKind::LBrace => depth += 1,
                TokenKind::RBrace => {
                    depth -= 1;
                    if depth == 0 {
                        return matches!(
                            self.peek_kind_at(i + 1),
                            TokenKind::LBrace | TokenKind::If
                        );
                    }
                }
                TokenKind::Eof => return false,
                _ => {}
            }
            i += 1;
        }
    }

    /// Parse one pattern, including `a | b` alternatives.
    pub(crate) fn parse_pattern(&mut self) -> ParseResult<Pattern> {
        let pat = self.parse_or_pattern()?;
        if !self.eat(&TokenKind::As) {
            return Ok(pat);
        }
        let (name, name_span) = self.expect_ident("a name after `as`")?;
        let span = merge_spans(&pat.span, &name_span);
        Ok(Pattern {
            kind: PatternKind::As {
                pattern: Box::new(pat),
                name,
                name_span,
            },
            span,
        })
    }

    fn parse_or_pattern(&mut self) -> ParseResult<Pattern> {
        let first = self.parse_single_pattern()?;
        if !matches!(self.peek_kind(), TokenKind::Pipe) {
            return Ok(first);
        }
        let mut alts = vec![first];
        while self.eat(&TokenKind::Pipe) {
            self.skip_newlines();
            alts.push(self.parse_single_pattern()?);
        }
        let span = merge_spans(&alts[0].span, &alts[alts.len() - 1].span);
        Ok(Pattern {
            kind: PatternKind::Or(alts),
            span,
        })
    }

    /// Parse `[p1, *rest, p2]` after the cursor reached `[`.
    fn parse_list_pattern(&mut self) -> ParseResult<Pattern> {
        let open = self.advance();
        let mut prefix = Vec::new();
        let mut rest: Option<Box<Pattern>> = None;
        let mut suffix = Vec::new();
        self.skip_newlines();
        while !matches!(self.peek_kind(), TokenKind::RBracket) {
            if matches!(self.peek_kind(), TokenKind::Star) {
                let star = self.advance();
                if rest.is_some() {
                    return Err(crate::error::RavenError::parse(
                        ParseError::UnexpectedToken {
                            expected: "at most one `*rest` in a list pattern".into(),
                            found: "a second `*`".into(),
                        },
                        star.span,
                    ));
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
            self.skip_newlines();
            if !self.eat(&TokenKind::Comma) {
                break;
            }
            self.skip_newlines();
        }
        let close = self.expect(&TokenKind::RBracket, "`]`")?;
        Ok(Pattern {
            kind: PatternKind::List {
                prefix,
                rest,
                suffix,
            },
            span: merge_spans(&open.span, &close.span),
        })
    }

    fn parse_single_pattern(&mut self) -> ParseResult<Pattern> {
        let start = self.peek().span.clone();
        match self.peek_kind().clone() {
            TokenKind::LBracket => self.parse_list_pattern(),
            TokenKind::Identifier(ref name) if name == "_" => {
                let tok = self.advance();
                Ok(Pattern {
                    kind: PatternKind::Wildcard,
                    span: tok.span,
                })
            }
            TokenKind::IntLit(n) => {
                let lo_tok = self.advance();
                // Range pattern: `lo..hi` or `lo..=hi`.
                if matches!(self.peek_kind(), TokenKind::DotDot | TokenKind::DotDotEq) {
                    let inclusive = matches!(self.peek_kind(), TokenKind::DotDotEq);
                    self.advance();
                    let hi_tok = match self.peek_kind() {
                        TokenKind::IntLit(_) => self.advance(),
                        _ => return Err(self.unexpected("integer literal")),
                    };
                    let hi = match hi_tok.kind {
                        TokenKind::IntLit(v) => v,
                        _ => unreachable!(),
                    };
                    let span = merge_spans(&lo_tok.span, &hi_tok.span);
                    return Ok(Pattern {
                        kind: PatternKind::Range {
                            lo: n,
                            hi,
                            inclusive,
                        },
                        span,
                    });
                }
                Ok(Pattern {
                    kind: PatternKind::Literal(LiteralPattern::Int(n)),
                    span: lo_tok.span,
                })
            }
            TokenKind::FloatLit(v) => {
                let tok = self.advance();
                Ok(Pattern {
                    kind: PatternKind::Literal(LiteralPattern::Float(v)),
                    span: tok.span,
                })
            }
            TokenKind::True => {
                let tok = self.advance();
                Ok(Pattern {
                    kind: PatternKind::Literal(LiteralPattern::Bool(true)),
                    span: tok.span,
                })
            }
            TokenKind::False => {
                let tok = self.advance();
                Ok(Pattern {
                    kind: PatternKind::Literal(LiteralPattern::Bool(false)),
                    span: tok.span,
                })
            }
            TokenKind::StringLit(ref s) => {
                // A pattern's string is matched against a value's bytes, so the
                // escaped-dollar sentinel must be stripped to the plain `$`
                // here; the interpolation splitter that normally does this never
                // runs on a pattern.
                let s = s.replace(ESCAPED_DOLLAR_SENTINEL, "");
                let tok = self.advance();
                Ok(Pattern {
                    kind: PatternKind::Literal(LiteralPattern::String(s)),
                    span: tok.span,
                })
            }
            TokenKind::CharLit(c) => {
                let tok = self.advance();
                Ok(Pattern {
                    kind: PatternKind::Literal(LiteralPattern::Char(c)),
                    span: tok.span,
                })
            }
            TokenKind::Minus => {
                // `-N` literal pattern. Only valid for integer or float.
                let minus = self.advance();
                match self.peek_kind().clone() {
                    TokenKind::IntLit(n) => {
                        let tok = self.advance();
                        let span = merge_spans(&minus.span, &tok.span);
                        // `wrapping_neg` keeps `-0x8000000000000000` (a hex
                        // i64::MIN bit pattern negated) from overflowing.
                        Ok(Pattern {
                            kind: PatternKind::Literal(LiteralPattern::Int(n.wrapping_neg())),
                            span,
                        })
                    }
                    // `-9223372036854775808` is i64::MIN: the magnitude only fits
                    // negated, mirroring the expression parser.
                    TokenKind::IntMinMagnitude => {
                        let tok = self.advance();
                        let span = merge_spans(&minus.span, &tok.span);
                        Ok(Pattern {
                            kind: PatternKind::Literal(LiteralPattern::Int(i64::MIN)),
                            span,
                        })
                    }
                    TokenKind::FloatLit(v) => {
                        let tok = self.advance();
                        let span = merge_spans(&minus.span, &tok.span);
                        Ok(Pattern {
                            kind: PatternKind::Literal(LiteralPattern::Float(-v)),
                            span,
                        })
                    }
                    _ => Err(self.unexpected("numeric literal after `-`")),
                }
            }
            TokenKind::LParen => {
                self.advance(); // (
                let mut elements = Vec::new();
                self.skip_newlines();
                if !matches!(self.peek_kind(), TokenKind::RParen) {
                    loop {
                        self.skip_newlines();
                        elements.push(self.parse_pattern()?);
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
                let span = merge_spans(&start, &rparen.span);
                if elements.len() == 1 {
                    // A single parenthesized pattern is just a grouping.
                    return Ok(elements.into_iter().next().unwrap());
                }
                Ok(Pattern {
                    kind: PatternKind::Tuple {
                        name: None,
                        elements,
                    },
                    span,
                })
            }
            TokenKind::Identifier(_) => {
                let (mut name, mut name_span) = self.expect_ident("pattern name")?;
                // `Shape.Circle(r)`: the variant name is what matches.
                while matches!(self.peek_kind(), TokenKind::Dot)
                    && matches!(self.peek_kind_at(1), TokenKind::Identifier(_))
                {
                    self.advance();
                    let (n, sp) = self.expect_ident("variant name")?;
                    name = n;
                    name_span = sp;
                }
                // `Point(x: 0, y: y)`, Python's keyword class pattern, is the
                // field pattern `Point { x: 0, y: y }`.
                let first = (1..)
                    .find(|&i| !matches!(self.peek_kind_at(i), TokenKind::Newline))
                    .unwrap_or(1);
                if matches!(self.peek_kind(), TokenKind::LParen)
                    && matches!(self.peek_kind_at(first), TokenKind::Identifier(_))
                    && matches!(self.peek_kind_at(first + 1), TokenKind::Colon)
                {
                    self.advance(); // (
                    let mut fields = Vec::new();
                    loop {
                        self.skip_newlines();
                        if matches!(self.peek_kind(), TokenKind::RParen) {
                            break;
                        }
                        let (fname, fspan) = self.expect_ident("field name")?;
                        self.expect(&TokenKind::Colon, "`:`")?;
                        self.skip_newlines();
                        let p = self.parse_pattern()?;
                        let span = merge_spans(&fspan, &p.span);
                        fields.push(FieldPattern {
                            name: fname,
                            pattern: Some(p),
                            span,
                        });
                        self.skip_newlines();
                        if !self.eat(&TokenKind::Comma) {
                            break;
                        }
                    }
                    let rparen = self.expect(&TokenKind::RParen, "`)`")?;
                    let span = merge_spans(&name_span, &rparen.span);
                    return Ok(Pattern {
                        kind: PatternKind::Struct { name, fields },
                        span,
                    });
                }
                // `Name(...)` enum tuple variant.
                if matches!(self.peek_kind(), TokenKind::LParen) {
                    self.advance(); // (
                    let mut elements = Vec::new();
                    self.skip_newlines();
                    if !matches!(self.peek_kind(), TokenKind::RParen) {
                        loop {
                            self.skip_newlines();
                            elements.push(self.parse_pattern()?);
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
                    let span = merge_spans(&name_span, &rparen.span);
                    return Ok(Pattern {
                        kind: PatternKind::Tuple {
                            name: Some(name),
                            elements,
                        },
                        span,
                    });
                }
                // `Name { ... }` struct or struct enum variant.
                if matches!(self.peek_kind(), TokenKind::LBrace)
                    && (!self.in_case_pattern || self.brace_group_followed_by_brace())
                {
                    self.advance(); // {
                    let mut fields = Vec::new();
                    self.skip_separators();
                    while !matches!(self.peek_kind(), TokenKind::RBrace) {
                        let (fname, fspan) = self.expect_ident("field name")?;
                        let (pat, fend) = if self.eat(&TokenKind::Colon) {
                            self.skip_newlines();
                            let p = self.parse_pattern()?;
                            let span_end = p.span.clone();
                            (Some(p), span_end)
                        } else {
                            (None, fspan.clone())
                        };
                        let fspan_full = merge_spans(&fspan, &fend);
                        fields.push(FieldPattern {
                            name: fname,
                            pattern: pat,
                            span: fspan_full,
                        });
                        // Field separator: `,` or newline or both.
                        if !self.eat(&TokenKind::Comma) {
                            // Newline alone is also a separator.
                            if !matches!(self.peek_kind(), TokenKind::Newline) {
                                break;
                            }
                        }
                        self.skip_separators();
                    }
                    let rbrace = self.expect(&TokenKind::RBrace, "`}`")?;
                    let span = merge_spans(&name_span, &rbrace.span);
                    return Ok(Pattern {
                        kind: PatternKind::Struct { name, fields },
                        span,
                    });
                }
                Ok(Pattern {
                    kind: PatternKind::Ident(name),
                    span: name_span,
                })
            }
            other => Err(crate::error::RavenError::parse(
                ParseError::UnexpectedToken {
                    expected: "a pattern".into(),
                    found: super::describe_token(&other),
                },
                start,
            )),
        }
    }
}
