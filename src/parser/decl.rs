//! Top level declaration parsing.

use crate::ast::ExprKind;
use crate::ast::{
    ClassConst, Const, Decl, DeclKind, Enum, EnumVariant, Extern, ExternFn, Function, FunctionBody,
    GenericParam, Impl, Import, ImportSource, LetDecl, MacroDef, Param, ParamKind, Struct,
    StructField, Trait, VariantPayload,
};
use crate::error::{ParseError, RavenError};
use crate::lexer::TokenKind;

use super::{merge_spans, ParseResult, Parser};

const CLASSMETHOD_HINT: &str =
    "a method without `self` is static; build the class with `Self(...)`";

/// The error for a decorator Raven does not have.
fn unknown_decorator(name: &str, span: crate::span::Span) -> RavenError {
    let hint = match name {
        "classmethod" => CLASSMETHOD_HINT,
        "staticmethod" => "`@staticmethod` goes on a method in a class",
        "property" => "`@property` goes on a method in a class",
        "abstractmethod" => {
            "a method with no body is abstract: `fun area(self) -> float` with no `{ ... }`"
        }
        "dataclass" => {
            "every class already has a constructor, `==`, `repr` and hashing; write `@dataclass` without options, or drop it"
        }
        _ => "Raven has no decorators; call the wrapping function directly",
    };
    RavenError::parse(ParseError::Custom(format!("Raven has no `@{name}`")), span).with_hint(hint)
}

impl Parser {
    /// Parse one top level declaration.
    pub(crate) fn parse_decl(&mut self) -> ParseResult<Decl> {
        // Leading attributes: `@derive(...)` attaches a derived trait list,
        // `@repr(C)` marks a struct for C memory layout. Both attach to the
        // struct or enum that immediately follows.
        let mut derives = Vec::new();
        let mut repr_c = false;
        while matches!(self.peek_kind(), TokenKind::At) {
            self.parse_item_attr(&mut derives, &mut repr_c)?;
            self.skip_separators();
        }
        // `macro name { ... }`. `macro` is a contextual identifier (not a
        // keyword), so match it by spelling. Only the formatter reaches this:
        // the compile pipeline expands and strips macros before parsing.
        if matches!(self.peek_kind(), TokenKind::Identifier(n) if n == "macro")
            && matches!(self.peek_kind_at(1), TokenKind::Identifier(_))
        {
            return self.parse_macro_def();
        }
        if let TokenKind::Identifier(name) = self.peek_kind().clone() {
            if derives.is_empty()
                && !repr_c
                && matches!(self.peek_kind_at(1), TokenKind::Bang)
                && matches!(
                    self.peek_kind_at(2),
                    TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace
                )
            {
                let name_span = self.advance().span;
                let mut call = self.parse_macro_call(name, name_span)?;
                let span = call.span.clone();
                let ExprKind::MacroCall(m) =
                    std::mem::replace(&mut call.kind, ExprKind::Bool(false))
                else {
                    unreachable!()
                };
                return Ok(Decl {
                    kind: DeclKind::MacroCall(m),
                    span,
                });
            }
        }
        if self.peek_word("pub")
            && !matches!(self.peek_kind_at(1), TokenKind::LParen | TokenKind::Eq)
        {
            self.skip_pub();
        }
        if self.peek_word("def") && matches!(self.peek_kind_at(1), TokenKind::Identifier(_)) {
            return Err(self.python_form("`def`", "write `fun`"));
        }
        if self.peek_word("async") {
            return Err(self
                .custom("Raven has no `async`; run work concurrently with `spawn` and channels"));
        }
        if self.peek_word("class") && matches!(self.peek_kind_at(1), TokenKind::Identifier(_)) {
            return self.parse_class_decl(derives, repr_c);
        }
        if matches!(self.peek_kind(), TokenKind::Struct) {
            return Err(self.legacy("`struct`", "declare it with `class Name { ... }`"));
        }
        if matches!(self.peek_kind(), TokenKind::Const) {
            return Err(self.legacy("`const`", "declare it with `let`"));
        }
        if self.peek_word("from") {
            return self.parse_from_import();
        }
        if self.peek_word("var")
            && matches!(
                self.peek_kind_at(1),
                TokenKind::Identifier(_)
                    | TokenKind::LParen
                    | TokenKind::LBracket
                    | TokenKind::Star
            )
        {
            return self.parse_let_decl();
        }
        match self.peek_kind() {
            TokenKind::Enum if !repr_c => self.parse_enum_decl(derives),
            _ if repr_c => Err(self.unexpected("`class` after `@repr(C)`")),
            _ if !derives.is_empty() => {
                Err(self.unexpected("`class` or `enum` after `@derive(...)`"))
            }
            TokenKind::Fun => self.parse_function_decl(),
            TokenKind::Trait => self.parse_trait_decl(),
            TokenKind::Impl => self.parse_impl_decl(),
            TokenKind::Extern => self.parse_extern_decl(),
            TokenKind::Import => self.parse_import_decl(),
            TokenKind::Let => self.parse_let_decl(),
            TokenKind::RBrace | TokenKind::RParen | TokenKind::RBracket => {
                Err(self.unexpected("top level item"))
            }
            _ => {
                // A script: statements at the top level of the entry file.
                let stmt = self.parse_stmt()?;
                Ok(Decl {
                    span: stmt.span.clone(),
                    kind: DeclKind::Stmt(stmt),
                })
            }
        }
    }

    /// Parse one `@name(...)` item attribute. `@derive(Name, ...)` appends
    /// trait names to `derives`; `@repr(C)` sets `repr_c`. The `@` is at the
    /// cursor on entry. Any other attribute name is a parse error.
    fn parse_item_attr(&mut self, derives: &mut Vec<String>, repr_c: &mut bool) -> ParseResult<()> {
        self.expect(&TokenKind::At, "`@`")?;
        let (mut name, mut name_span) = self.expect_ident("attribute name")?;
        while matches!(self.peek_kind(), TokenKind::Dot)
            && matches!(self.peek_kind_at(1), TokenKind::Identifier(_))
        {
            self.advance();
            let (part, span) = self.expect_ident("attribute name")?;
            name = format!("{name}.{part}");
            name_span = merge_spans(&name_span, &span);
        }
        match name.as_str() {
            "derive" => {
                self.expect(&TokenKind::LParen, "`(`")?;
                self.skip_newlines();
                while !matches!(self.peek_kind(), TokenKind::RParen) {
                    let (t, _) = self.expect_ident("trait name")?;
                    derives.push(t);
                    self.skip_newlines();
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                    self.skip_newlines();
                }
                self.expect(&TokenKind::RParen, "`)`")?;
                Ok(())
            }
            "repr" => {
                self.expect(&TokenKind::LParen, "`(`")?;
                let (layout, layout_span) = self.expect_ident("representation name")?;
                if layout != "C" {
                    return Err(RavenError::parse(
                        ParseError::Custom(format!(
                            "unknown representation `@repr({layout})`, expected `@repr(C)`"
                        )),
                        layout_span,
                    ));
                }
                self.expect(&TokenKind::RParen, "`)`")?;
                *repr_c = true;
                Ok(())
            }
            // Every class already has the constructor, `==`, `repr` and
            // hashing that `@dataclass` adds.
            "dataclass" if !matches!(self.peek_kind(), TokenKind::LParen) => Ok(()),
            other => {
                let e = unknown_decorator(other, name_span);
                self.skip_decorator_args();
                self.report(e)
            }
        }
    }

    /// The `(...)` of a decorator Raven does not have.
    fn skip_decorator_args(&mut self) {
        if !matches!(self.peek_kind(), TokenKind::LParen) {
            return;
        }
        let mut depth = 0;
        while !self.is_at_end() {
            match self.advance().kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => depth -= 1,
                _ => {}
            }
            if depth == 0 {
                break;
            }
        }
    }

    /// Record `e` and go on when recovering; otherwise fail with it.
    fn report(&mut self, e: RavenError) -> ParseResult<()> {
        if !self.recovering {
            return Err(e);
        }
        self.errors.push(e);
        Ok(())
    }

    /// Parse `macro name { (matcher) => { template } ... }`, capturing the
    /// body tokens raw. The leading `macro` identifier is at the cursor.
    fn parse_macro_def(&mut self) -> ParseResult<Decl> {
        let start = self.advance().span; // `macro`
        let (name, _) = self.expect_ident("macro name")?;
        self.expect(&TokenKind::LBrace, "`{`")?;
        let (body, close_span) = self.capture_balanced(&TokenKind::LBrace, &TokenKind::RBrace)?;
        let span = merge_spans(&start, &close_span);
        Ok(Decl {
            kind: DeclKind::Macro(MacroDef {
                name,
                body,
                span: span.clone(),
            }),
            span,
        })
    }

    fn parse_function_decl(&mut self) -> ParseResult<Decl> {
        let fun = self.parse_function(false)?;
        let span = fun.span.clone();
        Ok(Decl {
            kind: DeclKind::Function(fun),
            span,
        })
    }

    /// Parse `fun ...` producing a [`Function`]. When `allow_signature_only`
    /// is true, the function body may be absent (trait member without
    /// default).
    pub(crate) fn parse_function(&mut self, allow_signature_only: bool) -> ParseResult<Function> {
        let start = self.peek().span.clone();
        self.expect(&TokenKind::Fun, "`fun`")?;
        self.parse_function_rest(start, allow_signature_only)
    }

    /// `pub` is accepted but has no effect: names are public unless they
    /// start with `_`.
    fn skip_pub(&mut self) {
        let span = self.advance().span;
        if !span.file.to_string_lossy().starts_with('<') {
            crate::error::warn_parse(crate::error::Warning::new(
                "`pub` has no effect; names are public unless they start with `_`",
                span,
                "remove `pub`",
            ));
        }
    }

    /// A function after its `fun` keyword (or `get`/`set`): name, generics,
    /// parameters, return type, and body.
    fn parse_function_rest(
        &mut self,
        start: crate::span::Span,
        allow_signature_only: bool,
    ) -> ParseResult<Function> {
        let (name, _) = self.expect_ident("function name")?;
        let generics = self.parse_generic_params_opt()?;
        self.expect(&TokenKind::LParen, "`(`")?;
        let params = self.parse_param_list()?;
        self.expect(&TokenKind::RParen, "`)`")?;
        let ret = if self.eat(&TokenKind::Arrow) {
            Some(self.parse_type()?)
        } else {
            None
        };

        let (body, end_span) = match self.peek_kind() {
            TokenKind::LBrace => {
                let block = self.parse_block()?;
                let s = block.span.clone();
                (FunctionBody::Block(block), s)
            }
            TokenKind::Eq => {
                self.advance();
                self.skip_newlines();
                let expr = self.parse_expr()?;
                let s = expr.span.clone();
                (FunctionBody::Expr(expr), s)
            }
            TokenKind::Colon => return Err(self.colon_block(&format!("fun {name}() {{ ... }}"))),
            _ if allow_signature_only => {
                let s = self.peek().span.clone();
                (FunctionBody::None, s)
            }
            _ => return Err(self.unexpected("function body")),
        };

        let span = merge_spans(&start, &end_span);
        Ok(Function {
            name,
            generics,
            params,
            ret,
            body,
            span,
        })
    }

    /// `[T, U: Eq + Hash]`
    fn parse_bracket_generic_params(&mut self) -> ParseResult<Vec<GenericParam>> {
        self.advance();
        let mut params = Vec::new();
        self.skip_newlines();
        while !matches!(self.peek_kind(), TokenKind::RBracket) {
            let (name, name_span) = self.expect_ident("generic parameter name")?;
            let mut bounds = Vec::new();
            let mut span = name_span;
            if self.eat(&TokenKind::Colon) {
                loop {
                    let path = self.parse_type_path()?;
                    span = merge_spans(&span, &path.span);
                    bounds.push(path);
                    if !self.eat(&TokenKind::Plus) {
                        break;
                    }
                }
            }
            params.push(GenericParam { name, bounds, span });
            self.skip_newlines();
            if !self.eat(&TokenKind::Comma) {
                break;
            }
            self.skip_newlines();
        }
        self.expect(&TokenKind::RBracket, "`]`")?;
        Ok(params)
    }

    fn parse_generic_params_opt(&mut self) -> ParseResult<Vec<GenericParam>> {
        if matches!(self.peek_kind(), TokenKind::LBracket) {
            return self.parse_bracket_generic_params();
        }
        if matches!(self.peek_kind(), TokenKind::Lt) {
            return Err(self.legacy("`<T>` generics", "write `[T]`"));
        }
        Ok(Vec::new())
    }

    fn parse_param_list(&mut self) -> ParseResult<Vec<Param>> {
        let mut params = Vec::new();
        if matches!(self.peek_kind(), TokenKind::RParen) {
            return Ok(params);
        }
        // Leading `self` receiver gets a synthetic `Self` type.
        self.skip_newlines();
        if matches!(self.peek_kind(), TokenKind::SelfLower) {
            let tok = self.advance();
            let span = tok.span.clone();
            let self_ty = crate::ast::Type {
                kind: crate::ast::TypeKind::Path(crate::ast::TypePath {
                    segments: vec![crate::ast::TypePathSegment {
                        name: "Self".to_string(),
                        generics: Vec::new(),
                        span: span.clone(),
                    }],
                    span: span.clone(),
                }),
                span: span.clone(),
            };
            params.push(Param {
                name: "self".to_string(),
                ty: self_ty,
                default: None,
                kind: Default::default(),
                span,
            });
            self.skip_newlines();
            if !self.eat(&TokenKind::Comma) {
                return Ok(params);
            }
        }
        let mut keyword_only = false;
        loop {
            self.skip_newlines();
            let star = self.peek().span.clone();
            let mut kind = if keyword_only {
                ParamKind::KeywordOnly
            } else {
                ParamKind::Plain
            };
            if params.iter().any(|p: &Param| p.kind == ParamKind::Keywords) {
                return Err(RavenError::parse(
                    ParseError::Custom("`**` collects the rest of the named arguments, so it must be the last parameter".into()),
                    star,
                ));
            }
            if self.eat(&TokenKind::Star) {
                if keyword_only {
                    return Err(RavenError::parse(
                        ParseError::Custom(
                            "only one `*` or `*name` is allowed in a parameter list".into(),
                        ),
                        star,
                    ));
                }
                keyword_only = true;
                if matches!(self.peek_kind(), TokenKind::Comma | TokenKind::RParen) {
                    self.eat(&TokenKind::Comma);
                    self.skip_newlines();
                    if matches!(self.peek_kind(), TokenKind::RParen) {
                        return Err(RavenError::parse(
                            ParseError::Custom(
                                "a bare `*` must be followed by keyword-only parameters".into(),
                            ),
                            star,
                        ));
                    }
                    continue;
                }
                kind = ParamKind::Rest;
            } else if self.eat(&TokenKind::StarStar) {
                kind = ParamKind::Keywords;
            }
            let (name, name_span) = self.expect_ident("parameter name")?;
            if matches!(
                self.peek_kind(),
                TokenKind::RParen | TokenKind::Comma | TokenKind::Eq
            ) {
                if name == "cls" {
                    self.report(
                        RavenError::parse(
                            ParseError::Custom("Raven has no `cls` parameter".into()),
                            name_span,
                        )
                        .with_hint(CLASSMETHOD_HINT),
                    )?;
                    self.eat(&TokenKind::Comma);
                    self.skip_newlines();
                    if matches!(self.peek_kind(), TokenKind::RParen) {
                        return Ok(params);
                    }
                    continue;
                }
                return Err(RavenError::parse(
                    ParseError::Custom(format!("parameter `{name}` needs a type: `{name}: int`")),
                    name_span,
                ));
            }
            self.expect(&TokenKind::Colon, "`:`")?;
            let ty = self.parse_type()?;
            let span = merge_spans(&name_span, &ty.span);
            let default = if self.eat(&TokenKind::Eq) {
                Some(self.parse_expr()?)
            } else {
                None
            };
            if default.is_some() && matches!(kind, ParamKind::Rest | ParamKind::Keywords) {
                return Err(RavenError::parse(
                    ParseError::Custom(format!(
                        "`{name}` collects arguments, so it cannot have a default"
                    )),
                    span,
                ));
            }
            params.push(Param {
                name,
                ty,
                default,
                kind,
                span: merge_spans(&star, &span),
            });
            self.skip_newlines();
            if !self.eat(&TokenKind::Comma) {
                break;
            }
            self.skip_newlines();
            if matches!(self.peek_kind(), TokenKind::RParen) {
                break;
            }
        }
        Ok(params)
    }

    fn parse_trait_decl(&mut self) -> ParseResult<Decl> {
        let start = self.advance().span; // trait
        let (name, _) = self.expect_ident("trait name")?;
        let generics = self.parse_generic_params_opt()?;
        let mut supertraits = Vec::new();
        if self.eat(&TokenKind::Colon) {
            loop {
                supertraits.push(self.parse_type_path()?);
                if !self.eat(&TokenKind::Plus) && !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }
        self.expect(&TokenKind::LBrace, "`{`")?;
        self.skip_separators();
        let mut members = Vec::new();
        while !matches!(self.peek_kind(), TokenKind::RBrace) {
            // Only `fun` members are allowed.
            if !matches!(self.peek_kind(), TokenKind::Fun) {
                return Err(self.unexpected("`fun` or `}`"));
            }
            let f = self.parse_function(true)?;
            members.push(f);
            self.skip_separators();
        }
        let rb = self.expect(&TokenKind::RBrace, "`}`")?;
        let span = merge_spans(&start, &rb.span);
        Ok(Decl {
            kind: DeclKind::Trait(Trait {
                name,
                generics,
                supertraits,
                members,
                span: span.clone(),
            }),
            span,
        })
    }

    fn parse_impl_decl(&mut self) -> ParseResult<Decl> {
        let start = self.advance().span; // impl
        let generics = self.parse_generic_params_opt()?;
        let first_path = self.parse_type_path()?;
        let (trait_or_type, for_type) = if self.eat(&TokenKind::For) {
            let target = self.parse_type_path()?;
            (first_path, Some(target))
        } else {
            (first_path, None)
        };
        self.expect(&TokenKind::LBrace, "`{`")?;
        self.skip_separators();
        let mut items = Vec::new();
        while !matches!(self.peek_kind(), TokenKind::RBrace) {
            if !matches!(self.peek_kind(), TokenKind::Fun) {
                return Err(self.unexpected("`fun` or `}`"));
            }
            items.push(self.parse_function(false)?);
            self.skip_separators();
        }
        let rb = self.expect(&TokenKind::RBrace, "`}`")?;
        let span = merge_spans(&start, &rb.span);
        Ok(Decl {
            kind: DeclKind::Impl(Impl {
                generics,
                trait_or_type,
                for_type,
                items,
                from_class: false,
                span: span.clone(),
            }),
            span,
        })
    }

    fn parse_enum_decl(&mut self, derives: Vec<String>) -> ParseResult<Decl> {
        let start = self.advance().span; // enum
        let (name, _) = self.expect_ident("enum name")?;
        let generics = self.parse_generic_params_opt()?;
        self.expect(&TokenKind::LBrace, "`{`")?;
        self.skip_separators();
        let mut variants = Vec::new();
        let mut methods = Vec::new();
        while !matches!(self.peek_kind(), TokenKind::RBrace) {
            if self.peek_word("pub") && matches!(self.peek_kind_at(1), TokenKind::Fun) {
                self.skip_pub();
            }
            if matches!(self.peek_kind(), TokenKind::Fun) {
                methods.push(self.parse_function(false)?);
                self.skip_separators();
                continue;
            }
            let (vname, vspan) = self.expect_ident("variant name")?;
            let mut span = vspan;
            let payload = if self.eat(&TokenKind::LParen) {
                self.skip_newlines();
                // Disambiguate: if next is `Identifier Colon`, it is
                // a named field payload.
                let is_named = matches!(self.peek_kind(), TokenKind::Identifier(_))
                    && matches!(self.peek_kind_at(1), TokenKind::Colon);
                if is_named {
                    let mut fields: Vec<StructField> = Vec::new();
                    loop {
                        self.skip_newlines();
                        let (fname, fspan) = self.expect_ident("field name")?;
                        self.expect(&TokenKind::Colon, "`:`")?;
                        let ty = self.parse_type()?;
                        let s = merge_spans(&fspan, &ty.span);
                        if fields.iter().any(|f| f.name == fname) {
                            return Err(RavenError::parse(
                                ParseError::DuplicateField(fname),
                                fspan,
                            ));
                        }
                        fields.push(StructField {
                            default: None,
                            name: fname,
                            ty,
                            span: s,
                        });
                        self.skip_newlines();
                        if !self.eat(&TokenKind::Comma) {
                            break;
                        }
                        self.skip_newlines();
                        if matches!(self.peek_kind(), TokenKind::RParen) {
                            break;
                        }
                    }
                    let rp = self.expect(&TokenKind::RParen, "`)`")?;
                    span = merge_spans(&span, &rp.span);
                    VariantPayload::Struct(fields)
                } else {
                    let mut tys = Vec::new();
                    if !matches!(self.peek_kind(), TokenKind::RParen) {
                        loop {
                            self.skip_newlines();
                            tys.push(self.parse_type()?);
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
                    let rp = self.expect(&TokenKind::RParen, "`)`")?;
                    span = merge_spans(&span, &rp.span);
                    VariantPayload::Tuple(tys)
                }
            } else {
                VariantPayload::Unit
            };
            variants.push(EnumVariant {
                name: vname,
                payload,
                field_names: Vec::new(),
                span,
            });
            if !self.eat(&TokenKind::Comma) && !matches!(self.peek_kind(), TokenKind::Newline) {
                break;
            }
            self.skip_separators();
        }
        let rb = self.expect(&TokenKind::RBrace, "`}`")?;
        let span = merge_spans(&start, &rb.span);
        Ok(Decl {
            kind: DeclKind::Enum(Enum {
                name,
                generics,
                variants,
                derives,
                methods,
                span: span.clone(),
            }),
            span,
        })
    }

    fn parse_extern_decl(&mut self) -> ParseResult<Decl> {
        let start = self.advance().span; // extern
        let abi = match self.peek_kind().clone() {
            TokenKind::StringLit(s) => {
                self.advance();
                s
            }
            _ => return Err(self.unexpected("string literal for ABI")),
        };
        self.expect(&TokenKind::LBrace, "`{`")?;
        self.skip_separators();
        let mut items = Vec::new();
        while !matches!(self.peek_kind(), TokenKind::RBrace) {
            let item_start = self.peek().span.clone();
            self.expect(&TokenKind::Fun, "`fun`")?;
            let (name, _) = self.expect_ident("function name")?;
            self.expect(&TokenKind::LParen, "`(`")?;
            // Extern parameters, with an optional trailing `...` variadic
            // marker. Parsed inline (rather than via `parse_param_list`) so the
            // `...` is only accepted here, in an extern signature.
            self.skip_newlines();
            let mut params = Vec::new();
            let mut variadic = false;
            if !matches!(self.peek_kind(), TokenKind::RParen) {
                loop {
                    self.skip_newlines();
                    if matches!(self.peek_kind(), TokenKind::DotDotDot) {
                        self.advance();
                        variadic = true;
                        self.skip_newlines();
                        break;
                    }
                    let (pname, name_span) = self.expect_ident("parameter name")?;
                    self.expect(&TokenKind::Colon, "`:`")?;
                    let ty = self.parse_type()?;
                    let span = merge_spans(&name_span, &ty.span);
                    params.push(Param {
                        default: None,
                        kind: Default::default(),
                        name: pname,
                        ty,
                        span,
                    });
                    self.skip_newlines();
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
            }
            let rp = self.expect(&TokenKind::RParen, "`)`")?;
            let ret = if self.eat(&TokenKind::Arrow) {
                Some(self.parse_type()?)
            } else {
                None
            };
            let end_span = ret.as_ref().map(|t| t.span.clone()).unwrap_or(rp.span);
            let item_span = merge_spans(&item_start, &end_span);
            items.push(ExternFn {
                name,
                params,
                ret,
                variadic,
                span: item_span,
            });
            self.skip_separators();
        }
        let rb = self.expect(&TokenKind::RBrace, "`}`")?;
        let span = merge_spans(&start, &rb.span);
        Ok(Decl {
            kind: DeclKind::Extern(Extern {
                abi,
                items,
                span: span.clone(),
            }),
            span,
        })
    }

    fn parse_import_decl(&mut self) -> ParseResult<Decl> {
        let start = self.advance().span; // import
        let (source, mut span) = self.parse_import_source(&start)?;
        let alias = if self.eat(&TokenKind::As) {
            let (n, sp) = self.expect_ident("alias name")?;
            span = merge_spans(&span, &sp);
            Some(n)
        } else {
            None
        };
        let mut selectors = Vec::new();
        if matches!(self.peek_kind(), TokenKind::LBrace) {
            return Err(self.legacy(
                "`import path { names }`",
                "write `from path import name, other`",
            ));
        }
        if self.eat(&TokenKind::LBrace) {
            self.skip_separators();
            while !matches!(self.peek_kind(), TokenKind::RBrace) {
                let (n, sp) = self.expect_ident("identifier")?;
                let mut end = sp.end;
                let alias = if self.eat(&TokenKind::As) {
                    let (a, asp) = self.expect_ident("alias name")?;
                    end = asp.end;
                    Some(a)
                } else {
                    None
                };
                selectors.push(crate::ast::ImportSelector {
                    name: n,
                    alias,
                    start: sp.start,
                    end,
                });
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
                self.skip_separators();
            }
            let rb = self.expect(&TokenKind::RBrace, "`}`")?;
            span = merge_spans(&span, &rb.span);
        }
        Ok(Decl {
            kind: DeclKind::Import(Import {
                source,
                alias,
                selectors,
                span: span.clone(),
            }),
            span,
        })
    }

    fn parse_import_source(
        &mut self,
        start: &crate::span::Span,
    ) -> ParseResult<(ImportSource, crate::span::Span)> {
        // Three forms:
        //   import std/io/fs ...
        //   import "github.com/..."
        //   import "./local"
        match self.peek_kind().clone() {
            TokenKind::StringLit(s) => {
                let tok = self.advance();
                let span = merge_spans(start, &tok.span);
                Ok((ImportSource::Quoted(s), span))
            }
            TokenKind::Identifier(ref n) if n == "std" => {
                let mut span = self.peek().span.clone();
                self.advance(); // std
                let mut parts: Vec<String> = Vec::new();
                while matches!(self.peek_kind(), TokenKind::Slash | TokenKind::Dot) {
                    if matches!(self.peek_kind(), TokenKind::Slash) {
                        return Err(self.legacy("`import std/...`", "write `import std.name`"));
                    }
                    self.advance(); // .
                    let (name, sp) = self.expect_ident("identifier")?;
                    parts.push(name);
                    span = merge_spans(&span, &sp);
                }
                if parts.is_empty() {
                    return Err(RavenError::parse(ParseError::InvalidImportPath, span));
                }
                Ok((ImportSource::Std(parts), span))
            }
            TokenKind::Identifier(ref n)
                if crate::resolve::STDLIB_MODULES.contains(&n.as_str()) =>
            {
                Err(self.custom(format!(
                    "standard library modules live under `std`: write `std.{n}`"
                )))
            }
            _ => Err(self.unexpected("import path").with_hint(
                "import a standard module as `std.name`, or a local file as \"./name\"",
            )),
        }
    }

    /// `class Name[T]: Trait, Other { field: T = default  fun method(self) {..} }`.
    /// Emits the struct, one inherent impl holding every method, and an empty
    /// impl per listed trait; expansion moves each trait's methods over.
    fn parse_class_decl(&mut self, derives: Vec<String>, repr_c: bool) -> ParseResult<Decl> {
        let is_class = self.peek_word("class");
        let start = self.advance().span;
        let (name, name_span) = self.expect_ident("class name")?;
        let generics = self.parse_generic_params_opt()?;
        if matches!(self.peek_kind(), TokenKind::LParen) {
            let base = match self.peek_kind_at(1) {
                TokenKind::Identifier(b) => b.clone(),
                _ => "Base".into(),
            };
            return Err(self.python_form(
                &format!("`class {name}({base})`"),
                &format!(
                    "a class lists what it extends after a colon: `class {name}: {base} {{ ... }}`"
                ),
            ));
        }
        let mut traits = Vec::new();
        if self.eat(&TokenKind::Colon) {
            loop {
                traits.push(self.parse_type_path()?);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }
        self.expect(&TokenKind::LBrace, "`{`")?;
        self.skip_separators();
        let mut fields: Vec<StructField> = Vec::new();
        let mut methods = Vec::new();
        let mut consts = Vec::new();
        let mut nested = Vec::new();
        while !matches!(self.peek_kind(), TokenKind::RBrace) {
            if self.peek_word("pub") {
                self.skip_pub();
            }
            let item_attr = matches!(self.peek_kind(), TokenKind::At)
                && matches!(self.peek_kind_at(1), TokenKind::Identifier(n) if n == "derive" || n == "repr")
                && matches!(self.peek_kind_at(2), TokenKind::LParen);
            if item_attr
                || (self.peek_word("class")
                    && matches!(self.peek_kind_at(1), TokenKind::Identifier(_)))
                || matches!(self.peek_kind(), TokenKind::Enum)
            {
                let mut derives = Vec::new();
                let mut repr_c = false;
                while matches!(self.peek_kind(), TokenKind::At) {
                    self.parse_item_attr(&mut derives, &mut repr_c)?;
                    self.skip_separators();
                }
                if matches!(self.peek_kind(), TokenKind::Enum) && !repr_c {
                    nested.push(self.parse_enum_decl(derives)?);
                } else if self.peek_word("class") {
                    nested.push(self.parse_class_decl(derives, repr_c)?);
                } else {
                    return Err(self.unexpected("`class` or `enum` after the attribute"));
                }
                self.skip_separators();
                continue;
            }
            // `get name(self) -> T { ... }`, `set name(self, v: T) { ... }`,
            // and Python's `@property` / `@name.setter` before a `fun`.
            let accessor = if (self.peek_word("get") || self.peek_word("set"))
                && matches!(self.peek_kind_at(1), TokenKind::Identifier(_))
                && matches!(self.peek_kind_at(2), TokenKind::LParen)
            {
                let kind = if self.peek_word("get") { "get" } else { "set" };
                let start = self.advance().span;
                Some((kind, start))
            } else if matches!(self.peek_kind(), TokenKind::At) {
                let start = self.advance().span;
                let (word, wspan) = self.expect_ident("`property` or `name.setter`")?;
                if word == "staticmethod" {
                    self.skip_separators();
                    if !matches!(self.peek_kind(), TokenKind::Fun) {
                        return Err(self.unexpected("`fun` after the attribute"));
                    }
                    self.advance();
                    let f = self.parse_function_rest(start, false)?;
                    if let Some(p) = f.params.first().filter(|p| p.name == "self") {
                        self.report(
                            RavenError::parse(
                                ParseError::Custom(format!(
                                    "`@staticmethod` `{}` cannot take `self`",
                                    f.name
                                )),
                                p.span.clone(),
                            )
                            .with_hint("drop `@staticmethod`, or drop `self`: a method without `self` is static"),
                        )?;
                    }
                    methods.push(f);
                    self.skip_separators();
                    continue;
                }
                let setter = matches!(self.peek_kind(), TokenKind::Dot)
                    && matches!(self.peek_kind_at(1), TokenKind::Identifier(n) if n == "setter");
                if word != "property" && !setter {
                    self.skip_decorator_args();
                    self.report(unknown_decorator(&word, wspan))?;
                    self.skip_separators();
                    // The error covers a `cls` parameter too.
                    let cls = self.pos + 3;
                    let is = |p: &Self, i: usize, k: &str| matches!(p.tokens.get(i).map(|t| &t.kind), Some(TokenKind::Identifier(n)) if n == k);
                    if word == "classmethod" && is(self, cls, "cls") {
                        self.tokens.remove(cls);
                        if matches!(self.tokens[cls].kind, TokenKind::Comma) {
                            self.tokens.remove(cls);
                        }
                    }
                    continue;
                }
                let kind = if word == "property" {
                    "get"
                } else {
                    self.advance();
                    self.advance();
                    "set"
                };
                self.skip_separators();
                if !matches!(self.peek_kind(), TokenKind::Fun) {
                    return Err(self.unexpected("`fun` after the attribute"));
                }
                self.advance();
                Some((kind, start))
            } else {
                None
            };
            if let Some((kind, start)) = accessor {
                let mut f = self.parse_function_rest(start, false)?;
                f.name = format!("__{kind}ter_{}", f.name);
                methods.push(f);
                self.skip_separators();
                continue;
            }
            if self.peek_word("def") && matches!(self.peek_kind_at(1), TokenKind::Identifier(_)) {
                return Err(self.python_form("`def`", "write `fun`"));
            }
            let bare_const = matches!(self.peek_kind(), TokenKind::Identifier(_))
                && matches!(self.peek_kind_at(1), TokenKind::Eq);
            if bare_const || matches!(self.peek_kind(), TokenKind::Let) {
                let start = self.peek().span.clone();
                let has_let = self.eat(&TokenKind::Let);
                let (cname, _) = self.expect_ident("constant name")?;
                let ty = if has_let && self.eat(&TokenKind::Colon) {
                    Some(self.parse_type()?)
                } else {
                    None
                };
                self.expect(&TokenKind::Eq, "`=`")?;
                self.skip_newlines();
                let value = self.parse_expr()?;
                let span = merge_spans(&start, &value.span);
                if consts.iter().any(|c: &ClassConst| c.name == cname) {
                    return Err(RavenError::parse(ParseError::DuplicateField(cname), span));
                }
                consts.push(ClassConst {
                    name: cname,
                    ty,
                    value,
                    span,
                });
            } else if matches!(self.peek_kind(), TokenKind::Fun) {
                let method = self.parse_function(true)?;
                if method.name == "__init__" {
                    return Err(RavenError::parse(
                        ParseError::Custom(format!(
                            "`__init__` is not a constructor in Raven: `{name}(...)` sets the fields directly"
                        )),
                        method.span,
                    )
                    .with_hint("give the fields defaults, and put setup code in `fun init(self)`, which runs after the fields are set"));
                }
                methods.push(method);
            } else {
                let (fname, fspan) = self.expect_ident("field name or `fun`")?;
                self.expect(&TokenKind::Colon, "`:`")?;
                let ty = self.parse_type()?;
                let default = if self.eat(&TokenKind::Eq) {
                    self.skip_newlines();
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                if fields.iter().any(|f| f.name == fname) {
                    return Err(RavenError::parse(ParseError::DuplicateField(fname), fspan));
                }
                let span = merge_spans(&fspan, &ty.span);
                fields.push(StructField {
                    name: fname,
                    ty,
                    default,
                    span,
                });
                self.eat(&TokenKind::Comma);
            }
            self.skip_separators();
        }
        let rb = self.expect(&TokenKind::RBrace, "`}`")?;
        let span = merge_spans(&start, &rb.span);
        Ok(Decl {
            kind: DeclKind::Struct(Struct {
                name,
                generics,
                fields,
                derives,
                repr_c,
                is_class,
                methods,
                consts,
                implements: traits,
                base: None,
                abstract_methods: Vec::new(),
                nested,
                name_span,
                span: span.clone(),
            }),
            span,
        })
    }

    /// `from std.json import parse, stringify as s` and
    /// `from "./models" import User`.
    fn parse_from_import(&mut self) -> ParseResult<Decl> {
        let start = self.advance().span;
        let (source, mut span) = self.parse_import_source(&start)?;
        if !self.peek_word("import") && !matches!(self.peek_kind(), TokenKind::Import) {
            return Err(self.unexpected("`import`"));
        }
        self.advance();
        let mut selectors = Vec::new();
        let paren = self.eat(&TokenKind::LParen);
        loop {
            self.skip_newlines();
            // `from m import (a, b,)`: a trailing comma before `)`.
            if paren && matches!(self.peek_kind(), TokenKind::RParen) && !selectors.is_empty() {
                break;
            }
            let (n, sp) = self.expect_ident("name to import")?;
            span = merge_spans(&span, &sp);
            let start = sp.start;
            let mut end = sp.end;
            let alias = if self.eat(&TokenKind::As) {
                let (a, sp) = self.expect_ident("alias name")?;
                span = merge_spans(&span, &sp);
                end = sp.end;
                Some(a)
            } else {
                None
            };
            selectors.push(crate::ast::ImportSelector {
                name: n,
                alias,
                start,
                end,
            });
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        if paren {
            self.skip_newlines();
            let close = self.expect(&TokenKind::RParen, "`)`")?;
            span = merge_spans(&span, &close.span);
        }
        Ok(Decl {
            kind: DeclKind::Import(Import {
                source,
                alias: None,
                selectors,
                span: span.clone(),
            }),
            span,
        })
    }

    fn parse_let_decl(&mut self) -> ParseResult<Decl> {
        let immutable = matches!(self.peek_kind(), TokenKind::Let);
        // `let q, r = ...` and `let (a, b) = ...` at the top of a script are
        // statements of the script, like the code around them.
        if matches!(
            self.peek_kind_at(1),
            TokenKind::Star | TokenKind::LParen | TokenKind::LBracket
        ) || (matches!(self.peek_kind_at(1), TokenKind::Identifier(_)) && self.comma_before_eq())
        {
            let stmt = self.parse_let_stmt(!immutable)?;
            return Ok(Decl {
                span: stmt.span.clone(),
                kind: DeclKind::Stmt(stmt),
            });
        }
        let start = self.advance().span; // let
        let (name, _) = self.expect_ident("identifier")?;
        let ty = if self.eat(&TokenKind::Colon) {
            Some(self.parse_type()?)
        } else {
            None
        };
        let init = if self.eat(&TokenKind::Eq) {
            self.skip_newlines();
            Some(self.parse_expr()?)
        } else {
            None
        };
        let end_span = init
            .as_ref()
            .map(|e| e.span.clone())
            .or_else(|| ty.as_ref().map(|t| t.span.clone()))
            .unwrap_or_else(|| start.clone());
        let span = merge_spans(&start, &end_span);
        // A module `let` bound to a constant expression is a compile-time
        // constant, folded and inlined at each use.
        if let Some(value) = init.as_ref().filter(|e| immutable && is_constant_expr(e)) {
            return Ok(Decl {
                kind: DeclKind::Const(Const {
                    name,
                    ty,
                    value: value.clone(),
                    span: span.clone(),
                }),
                span,
            });
        }
        Ok(Decl {
            kind: DeclKind::Let(LetDecl {
                name,
                ty,
                init,
                mutable: !immutable,
                span: span.clone(),
            }),
            span,
        })
    }
}

/// Literals combined with operators: a value known at compile time.
pub(crate) fn is_constant_expr(e: &crate::ast::Expr) -> bool {
    crate::stack::guard(|| is_constant_expr_inner(e))
}

fn is_constant_expr_inner(e: &crate::ast::Expr) -> bool {
    use crate::ast::ExprKind;
    match &e.kind {
        ExprKind::Int(_)
        | ExprKind::Float(_)
        | ExprKind::Bool(_)
        | ExprKind::Str(_)
        | ExprKind::Char(_) => true,
        ExprKind::Unary { operand, .. } => is_constant_expr(operand),
        ExprKind::Binary { lhs, rhs, .. } => is_constant_expr(lhs) && is_constant_expr(rhs),
        ExprKind::Paren(inner) => is_constant_expr(inner),
        _ => false,
    }
}
