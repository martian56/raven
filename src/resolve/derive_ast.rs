//! The implicitly derived `Eq`, `Hash`, and `ToString` impls, built as AST.
//!
//! These impls are generated for nearly every type, so building them
//! directly skips formatting source text and lexing and parsing it again.
//! The trees match what `derive.rs` produces through source text for the same
//! type (a unit test compares the two); each node gets its own span in the
//! label's pseudo-file, because resolution keys identifier uses by
//! `(file, offset)`.

use std::path::PathBuf;
use std::sync::Arc;

use crate::ast::{
    AssignOp, BinaryOp, Block, Decl, DeclKind, Enum, Expr, ExprKind, Function, FunctionBody,
    GenericParam, Impl, ImplicitBody, ImplicitRecipe, ImplicitType, MatchArm, Param, ParamKind,
    Pattern, PatternKind, Stmt, StmtKind, StrFragment, Struct, Type, TypeKind, TypePath,
    TypePathSegment, UnaryOp,
};
use crate::span::Span;

use super::derive::{type_mentions, variant_arity};

/// Hands out a fresh span per node.
pub(super) struct Builder {
    file: Arc<PathBuf>,
    next: usize,
}

impl Builder {
    pub(super) fn new(label: &str) -> Self {
        Builder {
            file: Arc::new(PathBuf::from(label)),
            next: 0,
        }
    }

    /// A builder whose spans continue from `next`.
    pub(super) fn resume(label: &str, next: usize) -> Self {
        Builder {
            file: Arc::new(PathBuf::from(label)),
            next,
        }
    }

    /// Offsets handed out so far.
    pub(super) fn used(&self) -> usize {
        self.next
    }

    /// The implicit impl of `trait_name` for `ty` with the method's body
    /// left as a recipe, built by [`Builder::implicit_method`] once needed.
    pub(super) fn stub_impl(&mut self, ty: &Arc<ImplicitType>, trait_name: &str) -> Decl {
        let (name, generics) = match &**ty {
            ImplicitType::Struct(s) => (&s.name, &s.generics),
            ImplicitType::Enum(e) => (&e.name, &e.generics),
        };
        let mut method = match trait_name {
            "Eq" => {
                let other = self.self_ty(name, generics);
                self.method_fn("equals", Some(other), "Bool", Vec::new())
            }
            "Hash" => self.method_fn("hash", None, "Int", Vec::new()),
            _ => self.method_fn("to_string", None, "String", Vec::new()),
        };
        method.body = FunctionBody::Implicit(ImplicitBody(Arc::new(ImplicitRecipe {
            ty: ty.clone(),
            trait_name: trait_name.to_string(),
            renames: Vec::new(),
        })));
        self.impl_decl(name, generics, trait_name, method)
    }

    /// The full method a stub's recipe stands for.
    pub(super) fn implicit_method(&mut self, r: &ImplicitRecipe) -> Function {
        match &*r.ty {
            ImplicitType::Struct(s) => match r.trait_name.as_str() {
                "Eq" => self.struct_eq(s),
                "Hash" => self.struct_hash(s),
                _ => self.struct_to_string(s),
            },
            ImplicitType::Enum(e) => match r.trait_name.as_str() {
                "Eq" => self.enum_eq(e),
                "Hash" => self.enum_hash(e),
                _ => self.enum_to_string(e),
            },
        }
    }

    fn sp(&mut self) -> Span {
        let start = self.next;
        self.next += 1;
        Span::new(self.file.clone(), start, start + 1, 1, 1)
    }

    fn e(&mut self, kind: ExprKind) -> Expr {
        Expr {
            kind,
            span: self.sp(),
        }
    }

    fn ident(&mut self, name: &str) -> Expr {
        self.e(ExprKind::Ident {
            name: name.to_string(),
            generics: Vec::new(),
        })
    }

    fn self_(&mut self) -> Expr {
        self.e(ExprKind::SelfLower)
    }

    fn field(&mut self, receiver: Expr, name: &str) -> Expr {
        self.e(ExprKind::Field {
            receiver: Box::new(receiver),
            name: name.to_string(),
        })
    }

    fn method(&mut self, receiver: Expr, name: &str, args: Vec<Expr>) -> Expr {
        self.e(ExprKind::MethodCall {
            receiver: Box::new(receiver),
            name: name.to_string(),
            generics: Vec::new(),
            args,
        })
    }

    fn call(&mut self, name: &str, args: Vec<Expr>) -> Expr {
        let callee = self.ident(name);
        self.e(ExprKind::Call {
            callee: Box::new(callee),
            args,
        })
    }

    fn bin(&mut self, op: BinaryOp, lhs: Expr, rhs: Expr) -> Expr {
        self.e(ExprKind::Binary {
            op,
            lhs: Box::new(lhs),
            rhs: Box::new(rhs),
        })
    }

    fn paren(&mut self, inner: Expr) -> Expr {
        self.e(ExprKind::Paren(Box::new(inner)))
    }

    fn int(&mut self, n: i64) -> Expr {
        self.e(ExprKind::Int(n))
    }

    fn str_lit(&mut self, s: &str) -> Expr {
        self.e(ExprKind::Str(s.to_string()))
    }

    /// `self.<field>.<method>()`
    fn self_field_call(&mut self, field: &str, method: &str) -> Expr {
        let s = self.self_();
        let f = self.field(s, field);
        self.method(f, method, Vec::new())
    }

    /// `<name>.<method>()`
    fn var_call(&mut self, name: &str, method: &str) -> Expr {
        let v = self.ident(name);
        self.method(v, method, Vec::new())
    }

    fn stmt(&mut self, kind: StmtKind) -> Stmt {
        Stmt {
            kind,
            span: self.sp(),
        }
    }

    fn ret(&mut self, e: Expr) -> Stmt {
        self.stmt(StmtKind::Return(Some(e)))
    }

    fn block(&mut self, stmts: Vec<Stmt>, trailing: Option<Expr>) -> Block {
        Block {
            stmts,
            trailing: trailing.map(Box::new),
            span: self.sp(),
        }
    }

    /// `{ e }` as an expression, the body of a match arm.
    fn value_block(&mut self, e: Expr) -> Expr {
        let b = self.block(Vec::new(), Some(e));
        self.e(ExprKind::Block(b))
    }

    fn pat(&mut self, kind: PatternKind) -> Pattern {
        Pattern {
            kind,
            span: self.sp(),
        }
    }

    /// `Name` for a unit variant, `Name(p0, p1, ...)` otherwise.
    fn variant_pat(&mut self, name: &str, binds: &[String]) -> Pattern {
        if binds.is_empty() {
            return self.pat(PatternKind::Ident(name.to_string()));
        }
        let elements = binds
            .iter()
            .map(|b| self.pat(PatternKind::Ident(b.clone())))
            .collect();
        self.pat(PatternKind::Tuple {
            name: Some(name.to_string()),
            elements,
        })
    }

    fn arm(&mut self, pattern: Pattern, body: Expr) -> MatchArm {
        MatchArm {
            pattern,
            guard: None,
            body,
            span: self.sp(),
        }
    }

    fn matches(&mut self, scrutinee: Expr, arms: Vec<MatchArm>) -> Expr {
        self.e(ExprKind::Match {
            scrutinee: Box::new(scrutinee),
            arms,
        })
    }

    fn path(&mut self, dotted: &str, generics: Vec<Type>) -> TypePath {
        let parts: Vec<&str> = dotted.split('.').collect();
        let last = parts.len() - 1;
        let mut generics = Some(generics);
        let segments = parts
            .iter()
            .enumerate()
            .map(|(i, p)| TypePathSegment {
                name: crate::parser::canonical_type_name(p)
                    .unwrap_or(p)
                    .to_string(),
                generics: if i == last {
                    generics.take().unwrap_or_default()
                } else {
                    Vec::new()
                },
                span: self.sp(),
            })
            .collect();
        TypePath {
            segments,
            span: self.sp(),
        }
    }

    fn ty(&mut self, dotted: &str, generics: Vec<Type>) -> Type {
        let p = self.path(dotted, generics);
        Type {
            kind: TypeKind::Path(p),
            span: self.sp(),
        }
    }

    fn param(&mut self, name: &str, ty: Type) -> Param {
        Param {
            name: name.to_string(),
            ty,
            default: None,
            kind: ParamKind::Plain,
            span: self.sp(),
        }
    }

    /// The implementing type, `Name[T, U]`.
    fn self_ty(&mut self, name: &str, generics: &[GenericParam]) -> Type {
        let args = generics
            .iter()
            .map(|g| self.ty(&g.name, Vec::new()))
            .collect();
        self.ty(name, args)
    }

    fn method_fn(
        &mut self,
        name: &str,
        other: Option<Type>,
        ret: &str,
        stmts: Vec<Stmt>,
    ) -> Function {
        let self_ty = self.ty("Self", Vec::new());
        let mut params = vec![self.param("self", self_ty)];
        if let Some(t) = other {
            params.push(self.param("other", t));
        }
        let ret = Some(self.ty(ret, Vec::new()));
        let body = FunctionBody::Block(self.block(stmts, None));
        Function {
            name: name.to_string(),
            generics: Vec::new(),
            params,
            ret,
            body,
            span: self.sp(),
        }
    }

    /// `impl[T: ... + Trait] Trait for Name[T] { method }`, with the bounds
    /// `impl_head` in `derive.rs` writes.
    fn impl_decl(
        &mut self,
        name: &str,
        generics: &[GenericParam],
        trait_name: &str,
        method: Function,
    ) -> Decl {
        let impl_generics = generics
            .iter()
            .map(|g| {
                let mut names: Vec<String> = g
                    .bounds
                    .iter()
                    .filter_map(|b| b.segments.last().map(|s| s.name.clone()))
                    .filter(|b| b != trait_name)
                    .collect();
                names.push(trait_name.to_string());
                let bounds = names.iter().map(|n| self.path(n, Vec::new())).collect();
                GenericParam {
                    name: g.name.clone(),
                    bounds,
                    span: self.sp(),
                }
            })
            .collect();
        let trait_or_type = self.path(trait_name, Vec::new());
        let args = generics
            .iter()
            .map(|g| self.ty(&g.name, Vec::new()))
            .collect();
        let for_type = Some(self.path(name, args));
        let span = self.sp();
        Decl {
            kind: DeclKind::Impl(Impl {
                generics: impl_generics,
                trait_or_type,
                for_type,
                items: vec![method],
                from_class: false,
                span: span.clone(),
            }),
            span,
        }
    }

    /// The implicit impl of `trait_name` for a struct.
    #[cfg(test)]
    pub(super) fn struct_impl(&mut self, s: &Struct, trait_name: &str) -> Decl {
        let method = match trait_name {
            "Eq" => self.struct_eq(s),
            "Hash" => self.struct_hash(s),
            _ => self.struct_to_string(s),
        };
        self.impl_decl(&s.name, &s.generics, trait_name, method)
    }

    fn struct_eq(&mut self, s: &Struct) -> Function {
        let other = self.self_ty(&s.name, &s.generics);
        let value = if s.fields.is_empty() {
            self.e(ExprKind::Bool(true))
        } else {
            let me = self.self_();
            let me = self.method(me, "__id", Vec::new());
            let them = self.ident("other");
            let them = self.method(them, "__id", Vec::new());
            let same = self.bin(BinaryOp::Eq, me, them);
            let mut all: Option<Expr> = None;
            for f in &s.fields {
                // `self.<f>.equals(other.<f>)`
                let me = self.self_();
                let mine = self.field(me, &f.name);
                let o = self.ident("other");
                let theirs = self.field(o, &f.name);
                let cmp = self.method(mine, "equals", vec![theirs]);
                all = Some(match all {
                    None => cmp,
                    Some(prev) => self.bin(BinaryOp::And, prev, cmp),
                });
            }
            let fields = self.paren(all.expect("fields"));
            self.bin(BinaryOp::Or, same, fields)
        };
        let ret = self.ret(value);
        self.method_fn("equals", Some(other), "Bool", vec![ret])
    }

    fn struct_hash(&mut self, s: &Struct) -> Function {
        let mut stmts = Vec::new();
        let init = self.int(17);
        stmts.push(self.stmt(StmtKind::Let {
            name: "h".into(),
            ty: None,
            init: Some(init),
            mutable: true,
        }));
        for f in s.fields.iter().filter(|f| !type_mentions(&f.ty, &s.name)) {
            let target = self.ident("h");
            let h = self.ident("h");
            let k = self.int(31);
            let scaled = self.bin(BinaryOp::Mul, h, k);
            let fh = self.self_field_call(&f.name, "hash");
            let value = self.bin(BinaryOp::Add, scaled, fh);
            stmts.push(self.stmt(StmtKind::Assign {
                target,
                op: AssignOp::Assign,
                value,
            }));
        }
        let h = self.ident("h");
        stmts.push(self.ret(h));
        self.method_fn("hash", None, "Int", stmts)
    }

    /// `"Name { a: ${self.a.repr()}, b: ... }"`
    fn struct_repr(&mut self, s: &Struct) -> Expr {
        let mut parts = Vec::new();
        let mut lit = format!("{} {{ ", s.name);
        for (i, f) in s.fields.iter().enumerate() {
            if i > 0 {
                lit.push_str(", ");
            }
            lit.push_str(&f.name);
            lit.push_str(": ");
            parts.push(StrFragment::Literal(std::mem::take(&mut lit)));
            let v = self.self_field_call(&f.name, "repr");
            parts.push(StrFragment::Expr(Box::new(v)));
        }
        parts.push(StrFragment::Literal(" }".into()));
        self.e(ExprKind::InterpolatedString(parts))
    }

    fn struct_to_string(&mut self, s: &Struct) -> Function {
        if s.fields.is_empty() {
            let name = self.str_lit(&s.name);
            let ret = self.ret(name);
            return self.method_fn("to_string", None, "String", vec![ret]);
        }
        if !s.fields.iter().any(|f| type_mentions(&f.ty, &s.name)) {
            let text = self.struct_repr(s);
            let ret = self.ret(text);
            return self.method_fn("to_string", None, "String", vec![ret]);
        }
        // A class that can hold itself prints `Name { ... }` when it meets
        // itself again.
        let me = self.self_();
        let id = self.method(me, "__id", Vec::new());
        let enter = self.call("__repr_enter", vec![id]);
        let cond = self.e(ExprKind::Unary {
            op: UnaryOp::Not,
            operand: Box::new(enter),
        });
        let seen = self.str_lit(&format!("{} {{ ... }}", s.name));
        let early = self.ret(seen);
        let then_branch = self.block(vec![early], None);
        let guard = self.e(ExprKind::If {
            cond: Box::new(cond),
            then_branch,
            else_branch: None,
        });
        let guard = self.stmt(StmtKind::Expr(guard));
        let text = self.struct_repr(s);
        let bind = self.stmt(StmtKind::Let {
            name: "s".into(),
            ty: None,
            init: Some(text),
            mutable: false,
        });
        let me = self.self_();
        let id = self.method(me, "__id", Vec::new());
        let leave = self.call("__repr_leave", vec![id]);
        let leave = self.stmt(StmtKind::Expr(leave));
        let s_var = self.ident("s");
        let ret = self.ret(s_var);
        self.method_fn("to_string", None, "String", vec![guard, bind, leave, ret])
    }

    /// The implicit impl of `trait_name` for an enum with no named-field
    /// variants.
    #[cfg(test)]
    pub(super) fn enum_impl(&mut self, e: &Enum, trait_name: &str) -> Decl {
        let method = match trait_name {
            "Eq" => self.enum_eq(e),
            "Hash" => self.enum_hash(e),
            _ => self.enum_to_string(e),
        };
        self.impl_decl(&e.name, &e.generics, trait_name, method)
    }

    fn enum_eq(&mut self, e: &Enum) -> Function {
        let other = self.self_ty(&e.name, &e.generics);
        let mut arms = Vec::new();
        for v in &e.variants {
            let n = variant_arity(v);
            let a: Vec<String> = (0..n).map(|i| format!("a{i}")).collect();
            let b: Vec<String> = (0..n).map(|i| format!("b{i}")).collect();
            let outer = self.variant_pat(&v.name, &a);
            let inner = self.variant_pat(&v.name, &b);
            let same = if n == 0 {
                self.e(ExprKind::Bool(true))
            } else {
                let mut all: Option<Expr> = None;
                for i in 0..n {
                    let x = self.ident(&a[i]);
                    let y = self.ident(&b[i]);
                    let cmp = self.method(x, "equals", vec![y]);
                    all = Some(match all {
                        None => cmp,
                        Some(prev) => self.bin(BinaryOp::And, prev, cmp),
                    });
                }
                all.expect("payload")
            };
            let same = self.value_block(same);
            let hit = self.arm(inner, same);
            let wild = self.pat(PatternKind::Wildcard);
            let no = self.e(ExprKind::Bool(false));
            let no = self.value_block(no);
            let miss = self.arm(wild, no);
            let them = self.ident("other");
            let m = self.matches(them, vec![hit, miss]);
            let body = self.value_block(m);
            arms.push(self.arm(outer, body));
        }
        let me = self.self_();
        let m = self.matches(me, arms);
        let ret = self.ret(m);
        self.method_fn("equals", Some(other), "Bool", vec![ret])
    }

    fn enum_hash(&mut self, e: &Enum) -> Function {
        let mut arms = Vec::new();
        for (idx, v) in e.variants.iter().enumerate() {
            let n = variant_arity(v);
            let binds: Vec<String> = (0..n).map(|i| format!("a{i}")).collect();
            let pat = self.variant_pat(&v.name, &binds);
            let mut acc = self.int((idx * 17 + 1) as i64);
            for b in &binds {
                let p = self.paren(acc);
                let k = self.int(31);
                let scaled = self.bin(BinaryOp::Mul, p, k);
                let h = self.var_call(b, "hash");
                acc = self.bin(BinaryOp::Add, scaled, h);
            }
            let body = self.value_block(acc);
            arms.push(self.arm(pat, body));
        }
        let me = self.self_();
        let m = self.matches(me, arms);
        let ret = self.ret(m);
        self.method_fn("hash", None, "Int", vec![ret])
    }

    fn enum_to_string(&mut self, e: &Enum) -> Function {
        let mut arms = Vec::new();
        for v in &e.variants {
            let n = variant_arity(v);
            let binds: Vec<String> = (0..n).map(|i| format!("a{i}")).collect();
            let pat = self.variant_pat(&v.name, &binds);
            let text = if n == 0 {
                self.str_lit(&v.name)
            } else {
                let mut parts = Vec::new();
                let mut lit = format!("{}(", v.name);
                for (i, b) in binds.iter().enumerate() {
                    if i > 0 {
                        lit.push_str(", ");
                    }
                    parts.push(StrFragment::Literal(std::mem::take(&mut lit)));
                    let r = self.var_call(b, "repr");
                    parts.push(StrFragment::Expr(Box::new(r)));
                }
                parts.push(StrFragment::Literal(")".into()));
                self.e(ExprKind::InterpolatedString(parts))
            };
            let body = self.value_block(text);
            arms.push(self.arm(pat, body));
        }
        let me = self.self_();
        let m = self.matches(me, arms);
        let ret = self.ret(m);
        self.method_fn("to_string", None, "String", vec![ret])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::Lexer;
    use crate::parser::parse;

    // Spans aside, the built impls must equal the parsed source impls.
    fn strip_spans(dump: &str) -> String {
        const HEAD: &str = "Span { file: \"";
        let mut out = String::with_capacity(dump.len());
        let mut rest = dump;
        while let Some(at) = rest.find(HEAD) {
            out.push_str(&rest[..at]);
            let mut tail = &rest[at + HEAD.len()..];
            tail = &tail[tail.find('"').expect("file end") + 1..];
            for field in [", start: ", ", end: ", ", line: ", ", col: "] {
                tail = tail.strip_prefix(field).expect("span field");
                tail = tail.trim_start_matches(|c: char| c.is_ascii_digit());
            }
            rest = tail.strip_prefix(" }").expect("span end");
        }
        out.push_str(rest);
        out
    }

    fn parse_items(src: &str) -> Vec<Decl> {
        let tokens = Lexer::new(src.to_string(), PathBuf::from("<t>"))
            .tokenize()
            .expect("lex");
        parse(&tokens).expect("parse").items
    }

    #[test]
    fn built_impls_match_the_source_impls() {
        let src = "class P[T: Hash] { a: int\n b: T }\n\
                   class Empty {}\n\
                   class One { x: str }\n\
                   class Node { v: int\n next: Option[Node]\n kids: list[Node] }\n\
                   enum E { A, B(int, str), C(float) }\n\
                   enum U { X, Y }\n\
                   enum W[T] { Leaf(T), Pair(T, T), Nil }\n";
        for d in parse_items(src) {
            for t in ["Eq", "Hash", "ToString"] {
                let mut b = Builder::new("<b>");
                let (built, text) = match &d.kind {
                    DeclKind::Struct(s) => {
                        (b.struct_impl(s, t), super::super::derive::struct_impl(s, t))
                    }
                    DeclKind::Enum(e) => (
                        b.enum_impl(e, t),
                        super::super::derive::enum_impl(e, t, &d.span).expect("enum"),
                    ),
                    _ => continue,
                };
                let parsed = parse_items(&text);
                assert_eq!(parsed.len(), 1, "{text}");
                assert_eq!(
                    strip_spans(&format!("{:?}", built)),
                    strip_spans(&format!("{:?}", parsed[0])),
                    "{t} differs from:\n{text}"
                );
            }
        }
    }
}
