//! Lowering AST expressions and blocks to HIR.

use crate::ast::{BinaryOp, Block as AstBlock, ElseBranch, Expr, ExprKind, LambdaBody, UnaryOp};
use crate::error::RavenError;
use crate::span::Span;
use crate::tycheck::expr::is_generator_ty;
use crate::tycheck::Ty;

use crate::hir::expr::{
    HirArm, HirBinaryOp, HirBlock, HirExpr, HirExprKind, HirUnaryOp, InterpolPart, PtrBuiltinOp,
    ReflectBuiltinOp,
};
use crate::hir::pattern::{HirPattern, HirPatternKind};
use crate::hir::stmt::{HirAssignTarget, HirStmt, HirStmtKind};

use super::pattern::lower_pattern;
use super::stmt::lower_stmt;
use super::sugar::{assign_stmt, block_of_tail, ident_expr, let_stmt, make_expr};
use super::LowerCtx;

/// Lower a block. The `expected_ty` is used as a hint for tail-less
/// blocks; an empty block evaluates to `Unit`.
pub(crate) fn lower_block_to_block(
    block: &AstBlock,
    expected_ty: &Ty,
    cx: &LowerCtx<'_>,
) -> Result<HirBlock, RavenError> {
    let mut stmts = Vec::with_capacity(block.stmts.len());
    for s in &block.stmts {
        stmts.extend(lower_stmt(s, cx)?);
    }
    let (tail, ty) = match &block.trailing {
        // A block in unit context evaluates its trailing expression for side
        // effects and discards the produced value. Represent it as an ordinary
        // expression statement so MIR returns Unit from the block instead of
        // handing a scalar/heap operand to a unit function or branch.
        Some(e) if matches!(expected_ty.strip_self(), Ty::Unit) => {
            let lowered = lower_expr(e, &Ty::Error, cx)?;
            stmts.push(HirStmt {
                kind: HirStmtKind::Expr(lowered),
                span: e.span.clone(),
            });
            (None, Ty::Unit)
        }
        Some(e) => {
            let lowered = lower_expr(e, expected_ty, cx)?;
            let ty = lowered.ty.clone();
            (Some(Box::new(lowered)), ty)
        }
        None => (None, Ty::Unit),
    };
    Ok(HirBlock {
        stmts,
        tail,
        ty,
        span: block.span.clone(),
    })
}

/// Lower a single expression body into a block whose tail is that
/// expression. Used for `fun add(...) -> Int = a + b` bodies.
pub(crate) fn lower_expr_as_block(
    e: &Expr,
    expected_ty: &Ty,
    cx: &LowerCtx<'_>,
) -> Result<HirBlock, RavenError> {
    let lowered = lower_expr(e, expected_ty, cx)?;
    Ok(block_of_tail(lowered))
}

/// Lower one expression. `hint` is currently unused but reserved for
/// future hints (e.g. `if`-as-expression target type).
pub(crate) fn lower_expr(expr: &Expr, hint: &Ty, cx: &LowerCtx<'_>) -> Result<HirExpr, RavenError> {
    let e = crate::stack::guard(|| lower_expr_inner(expr, hint, cx))?;
    let e = coerce_to_dyn(e, cx)?;
    // An operator call lowers through here again under the same span, so
    // a value already tested is left alone.
    if cx.typed.types.is_truthy(&expr.span) && e.ty != Ty::Bool {
        return Ok(truthy(e));
    }
    Ok(e)
}

/// A value used as a condition, as the `bool` Python would test.
fn truthy(e: HirExpr) -> HirExpr {
    let span = e.span.clone();
    let call = |e: HirExpr, name: &str, ty: Ty| {
        make_expr(
            HirExprKind::MethodCall {
                receiver: Box::new(e),
                name: name.into(),
                args: Vec::new(),
            },
            ty,
            span.clone(),
        )
    };
    let bin = |op: HirBinaryOp, lhs: HirExpr, rhs: HirExpr| {
        make_expr(
            HirExprKind::Binary {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            },
            Ty::Bool,
            span.clone(),
        )
    };
    match e.ty.strip_self().clone() {
        Ty::Int => bin(
            HirBinaryOp::Ne,
            e,
            make_expr(HirExprKind::Int(0), Ty::Int, span.clone()),
        ),
        Ty::Float => bin(
            HirBinaryOp::Ne,
            e,
            make_expr(HirExprKind::Float(0.0), Ty::Float, span.clone()),
        ),
        Ty::Option(_) => call(e, "is_some", Ty::Bool),
        Ty::Str => make_expr(
            HirExprKind::Unary {
                op: HirUnaryOp::Not,
                operand: Box::new(call(e, "is_empty", Ty::Bool)),
            },
            Ty::Bool,
            span.clone(),
        ),
        Ty::Struct { ref name, .. } if name != "Map" && name != "Set" => {
            call(e, "__bool__", Ty::Bool)
        }
        _ => bin(
            HirBinaryOp::Gt,
            call(e, "len", Ty::Int),
            make_expr(HirExprKind::Int(0), Ty::Int, span.clone()),
        ),
    }
}

/// `opt or default`: the `Option`'s value when it is `Some`, otherwise the
/// default, which is evaluated only then.
fn lower_or_default(
    lhs: &Expr,
    rhs: &Expr,
    unwraps: bool,
    ty: Ty,
    span: &Span,
    cx: &LowerCtx<'_>,
) -> Result<HirExpr, RavenError> {
    let opt = lower_expr(lhs, &Ty::Error, cx)?;
    let opt_ty = opt.ty.clone();
    let name = cx.fresh("or");
    let bind = let_stmt(&name, opt_ty.clone(), opt, span.clone());
    let read = || ident_expr(&name, opt_ty.clone(), span.clone());
    let test = make_expr(
        HirExprKind::MethodCall {
            receiver: Box::new(read()),
            name: "is_some".into(),
            args: Vec::new(),
        },
        Ty::Bool,
        span.clone(),
    );
    let value = if unwraps {
        make_expr(
            HirExprKind::MethodCall {
                receiver: Box::new(read()),
                name: "unwrap".into(),
                args: Vec::new(),
            },
            ty.clone(),
            span.clone(),
        )
    } else {
        read()
    };
    let default = lower_expr(rhs, &ty, cx)?;
    let tail = |e: HirExpr| HirBlock {
        span: e.span.clone(),
        ty: e.ty.clone(),
        stmts: Vec::new(),
        tail: Some(Box::new(e)),
    };
    let choose = make_expr(
        HirExprKind::If {
            cond: Box::new(test),
            then_block: tail(value),
            else_block: Some(tail(default)),
        },
        ty.clone(),
        span.clone(),
    );
    Ok(make_expr(
        HirExprKind::Block(HirBlock {
            stmts: vec![bind],
            tail: Some(Box::new(choose)),
            ty: ty.clone(),
            span: span.clone(),
        }),
        ty,
        span.clone(),
    ))
}

fn lower_expr_inner(expr: &Expr, _hint: &Ty, cx: &LowerCtx<'_>) -> Result<HirExpr, RavenError> {
    if let ExprKind::MethodChoice {
        receiver,
        name,
        generics,
        args,
        choices,
        ..
    } = &expr.kind
    {
        let args = match cx.typed.types.method_choice(&expr.span) {
            Some(i) if i < choices.len() => Expr::fill_choice(&choices[i].1, args),
            _ => args.clone(),
        };
        let call = Expr {
            kind: ExprKind::MethodCall {
                receiver: receiver.clone(),
                name: name.clone(),
                generics: generics.clone(),
                args,
            },
            span: expr.span.clone(),
        };
        return lower_expr_inner(&call, _hint, cx);
    }
    let ty = cx.ty_at(&expr.span);
    let span = expr.span.clone();
    // A closure passed where a `CFnPtr` is expected lowers to a trampoline
    // address. The closure expression is not evaluated here; the closure
    // object is passed separately to the C function's userdata parameter.
    if cx.is_closure_callback(&span) {
        return Ok(make_expr(HirExprKind::FnTrampoline, ty, span));
    }
    if let ExprKind::MethodCall {
        receiver,
        name,
        args,
        ..
    } = &expr.kind
    {
        if let Some(e) = lower_gen_marker(receiver, name, args, &span, cx)? {
            return Ok(e);
        }
        if name == "__failure_text" {
            let part = if cx.typed.types.is_textless(&span) {
                InterpolPart::Text("an error whose type has no `to_string`".into())
            } else {
                let value = lower_expr(receiver, &Ty::Str, cx)?;
                InterpolPart::Expr(Box::new(to_string_if_needed(value)))
            };
            return Ok(make_expr(HirExprKind::Interpolate(vec![part]), ty, span));
        }
        if name == "__gen_iter" && cx.typed.types.is_for_iter(&span) {
            return lower_expr(receiver, &ty, cx);
        }
    }
    if let ExprKind::Binary {
        op: BinaryOp::Or,
        lhs,
        rhs,
    } = &expr.kind
    {
        if let Some(unwraps) = cx.typed.types.or_default(&span) {
            return lower_or_default(lhs, rhs, unwraps, ty, &span, cx);
        }
    }
    let kind = match &expr.kind {
        ExprKind::IfLet { .. }
        | ExprKind::WhileLet { .. }
        | ExprKind::LoopElse { .. }
        | ExprKind::Walrus { .. }
        | ExprKind::CompareChain { .. }
        | ExprKind::StepSlice { .. }
        | ExprKind::MethodChoice { .. } => {
            unreachable!("surface syntax is desugared after parsing")
        }
        // A macro call should have been expanded before HIR lowering; reaching
        // here means the token pre-pass was skipped (only the formatter parses
        // un-expanded source, and it never lowers to HIR).
        ExprKind::MacroCall(_) => {
            return Err(super::ty_error(
                "internal error: macro call reached HIR lowering without expansion",
                &span,
            ))
        }
        ExprKind::Int(i) => HirExprKind::Int(*i),
        ExprKind::Float(f) => HirExprKind::Float(*f),
        ExprKind::Bool(b) => HirExprKind::Bool(*b),
        ExprKind::Str(s) | ExprKind::BlockStr(s) => HirExprKind::Str(s.clone()),
        ExprKind::InterpolatedString(fragments) => {
            let mut parts = Vec::with_capacity(fragments.len());
            for frag in fragments {
                match frag {
                    crate::ast::StrFragment::Literal(text) => {
                        parts.push(InterpolPart::Text(text.clone()))
                    }
                    crate::ast::StrFragment::Expr(e) => {
                        // Each fragment was parsed as a real expression and
                        // type-checked under its own span, so it lowers like
                        // any other value. The built-in scalars (and a
                        // `String`) lower to MIR per-type to-string
                        // conversions and a concat. Any other type is
                        // routed through its `ToString` impl here, so the
                        // MIR part is already a `String`.
                        let lowered = lower_expr(e, &Ty::Str, cx)?;
                        parts.push(InterpolPart::Expr(Box::new(to_string_if_needed(lowered))));
                    }
                }
            }
            HirExprKind::Interpolate(parts)
        }
        ExprKind::CStr(s) => HirExprKind::CStr(s.clone()),
        ExprKind::Char(c) => HirExprKind::Char(*c),
        ExprKind::SelfLower => HirExprKind::SelfValue,
        ExprKind::SelfUpper => HirExprKind::Ident("Self".into()),
        ExprKind::Ident { name, .. } if name == "None" => HirExprKind::NoneCtor,
        ExprKind::Ident { name, .. }
            if matches!(name.as_str(), "Some" | "Ok" | "Err")
                && cx.is_unbound_builtin(&expr.span) =>
        {
            let Ty::Function { params, ret } = &ty else {
                return Err(super::ty_error(
                    "internal error: built-in constructor value without a function type",
                    &span,
                ));
            };
            let arg = cx.fresh("ctor_arg");
            let arg_ty = params.first().cloned().unwrap_or(Ty::Error);
            let inner = Box::new(make_expr(
                HirExprKind::Ident(arg.clone()),
                arg_ty.clone(),
                span.clone(),
            ));
            let create = make_expr(
                match name.as_str() {
                    "Some" => HirExprKind::SomeCtor(inner),
                    "Ok" => HirExprKind::OkCtor(inner),
                    _ => HirExprKind::ErrCtor(inner),
                },
                (**ret).clone(),
                span.clone(),
            );
            HirExprKind::Lambda {
                params: vec![(arg, arg_ty, span.clone())],
                ret: (**ret).clone(),
                body: block_of_tail(create),
            }
        }
        ExprKind::Ident { name, .. } => {
            // A reference to a mutable module-level `let` reads its global
            // data slot.
            if let Some(global) = module_global_name(&expr.span, cx) {
                return Ok(global_read(global, &expr.span, ty, cx));
            }
            // A reference to a module-level `const` inlines its folded
            // constant value (`60 * 60` becomes the literal `3600`).
            if let Some(kind) = module_const_literal(&expr.span, cx) {
                return Ok(make_expr(kind, ty, span));
            }
            // A use that binds to a top level function carries that
            // function's declared name, which may differ from the source
            // spelling when the function was namespaced (a bundled stdlib
            // function such as `std.io.println`). Any other identifier
            // keeps its source spelling.
            let fn_name = cx.fn_name_at(&expr.span);
            // A top-level function used as a value (its type is a function
            // type; a callee is handled by the call lowering, not here)
            // becomes a closure object, so a named function has the same
            // representation as a lambda and can be passed to a higher-order
            // function. The exception is a C-FFI callback the type checker
            // recorded, which keeps the raw function-address form.
            match fn_name {
                Some(n) if matches!(ty, Ty::Function { .. }) && !cx.is_callback_fn(&expr.span) => {
                    HirExprKind::FnClosure { name: n }
                }
                Some(n) => HirExprKind::Ident(n),
                None => HirExprKind::Ident(
                    cx.extern_name_at(&expr.span)
                        .unwrap_or_else(|| name.clone()),
                ),
            }
        }
        ExprKind::Array(items) => {
            let elem_hint = match &ty {
                Ty::List(t) => (**t).clone(),
                _ => Ty::Error,
            };
            let mut out = Vec::with_capacity(items.len());
            for it in items {
                out.push(lower_expr(it, &elem_hint, cx)?);
            }
            HirExprKind::Array(out)
        }
        ExprKind::SetLit(items) => return lower_set_lit(items, &ty, &span, cx),
        ExprKind::MapLit(pairs) => return lower_map_lit(pairs, &ty, &span, cx),
        ExprKind::Tuple(_) => {
            // The parser produces tuples but the resolver/tycheck
            // reject them; this branch should not run in practice.
            return Err(super::ty_error(
                "tuple expressions are not supported",
                &span,
            ));
        }
        ExprKind::NamedArg { value, .. } => return lower_expr(value, _hint, cx),
        ExprKind::Cast { .. } | ExprKind::Comprehension { .. } => {
            unreachable!("surface syntax is desugared after parsing")
        }
        ExprKind::Paren(inner) => {
            let lowered = lower_expr(inner, &ty, cx)?;
            HirExprKind::Paren(Box::new(lowered))
        }
        ExprKind::Block(b) => HirExprKind::Block(lower_block_to_block(b, &ty, cx)?),
        ExprKind::Unary { op, operand } if cx.typed.types.is_operator(&span) => {
            let name = if *op == UnaryOp::BitNot {
                "bitnot"
            } else {
                "neg"
            };
            let call = Expr {
                kind: ExprKind::MethodCall {
                    receiver: operand.clone(),
                    name: name.into(),
                    generics: Vec::new(),
                    args: Vec::new(),
                },
                span: span.clone(),
            };
            return lower_expr(&call, _hint, cx);
        }
        ExprKind::Binary { lhs, rhs, .. }
            if matches!(
                cx.typed
                    .types
                    .members
                    .get(&crate::resolve::UseKey::from_span(&span)),
                Some(crate::tycheck::Member::Reflected(_))
            ) =>
        {
            let Some(crate::tycheck::Member::Reflected(m)) = cx
                .typed
                .types
                .members
                .get(&crate::resolve::UseKey::from_span(&span))
            else {
                unreachable!("matched above");
            };
            let call = Expr {
                kind: ExprKind::MethodCall {
                    receiver: rhs.clone(),
                    name: m.clone(),
                    generics: Vec::new(),
                    args: vec![(**lhs).clone()],
                },
                span: span.clone(),
            };
            return lower_expr(&call, _hint, cx);
        }
        ExprKind::Call { callee, args }
            if matches!(
                cx.typed
                    .types
                    .members
                    .get(&crate::resolve::UseKey::from_span(&span)),
                Some(crate::tycheck::Member::CallOp)
            ) =>
        {
            let call = Expr {
                kind: ExprKind::MethodCall {
                    receiver: callee.clone(),
                    name: "call".into(),
                    generics: Vec::new(),
                    args: args.clone(),
                },
                span: span.clone(),
            };
            return lower_expr(&call, _hint, cx);
        }
        ExprKind::Binary { op, lhs, rhs }
            if cx.typed.types.is_operator(&span)
                && matches!(cx.ty_at(&lhs.span).strip_self(), Ty::Param(_)) =>
        {
            HirExprKind::Binary {
                op: lower_binop(*op),
                lhs: Box::new(lower_expr(lhs, &Ty::Error, cx)?),
                rhs: Box::new(lower_expr(rhs, &Ty::Error, cx)?),
            }
        }
        ExprKind::Binary { op, lhs, rhs } if cx.typed.types.is_operator(&span) => {
            let call = Expr {
                kind: ExprKind::MethodCall {
                    receiver: lhs.clone(),
                    name: op.method_name().unwrap_or("add").into(),
                    generics: Vec::new(),
                    args: vec![(**rhs).clone()],
                },
                span: span.clone(),
            };
            return lower_expr(&call, _hint, cx);
        }
        ExprKind::Index { receiver, index } if cx.typed.types.is_operator(&span) => {
            let call = Expr {
                kind: ExprKind::MethodCall {
                    receiver: receiver.clone(),
                    name: "index".into(),
                    generics: Vec::new(),
                    args: vec![(**index).clone()],
                },
                span: span.clone(),
            };
            return lower_expr(&call, _hint, cx);
        }
        ExprKind::Unary {
            op: UnaryOp::BitNot,
            operand,
        } => {
            let lowered = lower_expr(operand, &Ty::Error, cx)?;
            let ones = make_expr(HirExprKind::Int(-1), Ty::Int, span.clone());
            HirExprKind::Binary {
                op: HirBinaryOp::BitXor,
                lhs: Box::new(lowered),
                rhs: Box::new(ones),
            }
        }
        ExprKind::Unary { op, operand } => {
            let lowered = lower_expr(operand, &Ty::Error, cx)?;
            HirExprKind::Unary {
                op: lower_unop(*op),
                operand: Box::new(lowered),
            }
        }
        ExprKind::Binary { op, lhs, rhs } => {
            let l = lower_expr(lhs, &Ty::Error, cx)?;
            let r = lower_expr(rhs, &Ty::Error, cx)?;
            let missing_eq = if matches!(op, BinaryOp::Eq | BinaryOp::Ne) {
                first_type_without_eq(cx.env, l.ty.strip_self())
            } else {
                None
            };
            if let Some(missing) = missing_eq {
                let whole = l.ty.strip_self();
                let msg = if &missing == whole {
                    format!(
                        "`{}` cannot be compared with `{}`: it does not implement `Eq`",
                        whole,
                        op.symbol()
                    )
                } else {
                    format!(
                        "`{}` cannot be compared with `{}`: it holds `{}`, which does not implement `Eq`",
                        whole,
                        op.symbol(),
                        missing
                    )
                };
                return Err(RavenError::ty(
                    crate::error::TypeError::Custom(msg),
                    span.clone(),
                )
                .with_hint(
                    "plain data types get `==` automatically; a type holding a function, trait object, or pointer needs a hand-written `impl Eq`",
                ));
            }
            // `==`/`!=` on a struct or enum that implements `Eq` (a derived or
            // hand-written `equals` method) dispatch to that method, so
            // equality is by value rather than object identity. The
            // conversion is a `MethodCall`, which MIR resolves to the type's
            // `equals` symbol (the same way `print` routes through
            // `to_string`). `!=` negates the result. A primitive keeps the
            // native compare below, and `String` keeps its own contents path
            // in MIR; a type without an `Eq` impl is unchanged.
            if matches!(op, BinaryOp::Eq | BinaryOp::Ne)
                && type_has_equals(cx.env, l.ty.strip_self())
            {
                let call = HirExprKind::MethodCall {
                    receiver: Box::new(l),
                    name: "equals".into(),
                    args: vec![r],
                };
                if matches!(op, BinaryOp::Ne) {
                    let eq = make_expr(call, Ty::Bool, span.clone());
                    HirExprKind::Unary {
                        op: HirUnaryOp::Not,
                        operand: Box::new(eq),
                    }
                } else {
                    call
                }
            } else {
                HirExprKind::Binary {
                    op: lower_binop(*op),
                    lhs: Box::new(l),
                    rhs: Box::new(r),
                }
            }
        }
        ExprKind::Range {
            start,
            end,
            inclusive,
        } => {
            let s = lower_expr(start, &Ty::Int, cx)?;
            let e = lower_expr(end, &Ty::Int, cx)?;
            HirExprKind::RangeNew {
                start: Box::new(s),
                end: Box::new(e),
                inclusive: *inclusive,
            }
        }
        ExprKind::Call { callee, args } => {
            // `EnumName.Variant(args)` lowers to an `EnumCreate`. The
            // callee is a `Field` whose receiver is the enum name.
            if let ExprKind::Field { receiver, name } = &callee.kind {
                if let Some(variant) = enum_variant_index(receiver, name, cx) {
                    let mut lowered = Vec::with_capacity(args.len());
                    for a in args {
                        lowered.push(lower_expr(a, &Ty::Error, cx)?);
                    }
                    return Ok(make_expr(
                        HirExprKind::EnumCreate {
                            variant,
                            args: lowered,
                        },
                        ty,
                        span,
                    ));
                }
            }
            // Compile-time reflection builtins. The callee is an unbound
            // identifier with a single type argument; the type checker
            // recorded the resolved type argument at the callee span. Carry
            // it into a dedicated node so MIR grounds it per monomorphization.
            if let ExprKind::Ident { name, .. } = &callee.kind {
                if cx.is_unbound_builtin(&callee.span) {
                    if name == "type_name" {
                        let arg_ty = cx.ty_at(&callee.span);
                        return Ok(make_expr(HirExprKind::TypeName(arg_ty), ty, span));
                    }
                    if name == "field_names" {
                        let arg_ty = cx.ty_at(&callee.span);
                        return Ok(make_expr(HirExprKind::FieldNames(arg_ty), ty, span));
                    }
                    if name == "field_types" {
                        let arg_ty = cx.ty_at(&callee.span);
                        return Ok(make_expr(HirExprKind::FieldTypes(arg_ty), ty, span));
                    }
                    if name == "variant_names" {
                        let arg_ty = cx.ty_at(&callee.span);
                        return Ok(make_expr(HirExprKind::VariantNames(arg_ty), ty, span));
                    }
                    if name == "variant_field_types" {
                        let arg_ty = cx.ty_at(&callee.span);
                        return Ok(make_expr(HirExprKind::VariantFieldTypes(arg_ty), ty, span));
                    }
                    if let Some(op) = ptr_builtin_op(name) {
                        let pointee = cx.ty_at(&callee.span);
                        let mut lowered = Vec::with_capacity(args.len());
                        for a in args {
                            lowered.push(lower_expr(a, &Ty::Error, cx)?);
                        }
                        return Ok(make_expr(
                            HirExprKind::PtrBuiltin {
                                op,
                                pointee,
                                args: lowered,
                            },
                            ty,
                            span,
                        ));
                    }
                    if let Some((op, has_type_arg)) = reflect_builtin_op(name) {
                        let type_arg = has_type_arg.then(|| cx.ty_at(&callee.span));
                        let mut lowered = Vec::with_capacity(args.len());
                        // `isinstance(x, Circle)` names the class in its second
                        // argument, which is not a value.
                        let args = if op == ReflectBuiltinOp::IsInstance {
                            &args[..1]
                        } else {
                            &args[..]
                        };
                        for a in args {
                            lowered.push(lower_expr(a, &Ty::Error, cx)?);
                        }
                        let targets = match (op, type_arg.as_ref().map(|t| t.strip_self())) {
                            (
                                ReflectBuiltinOp::IsInstance | ReflectBuiltinOp::Cast,
                                Some(Ty::Struct { id, args, .. }),
                            ) if args.is_empty() => cx
                                .env
                                .class_and_subclasses(*id)
                                .into_iter()
                                .map(|c| Ty::Struct {
                                    id: c,
                                    name: cx.env.structs[&c].name.clone(),
                                    args: Vec::new(),
                                })
                                .collect(),
                            _ => Vec::new(),
                        };
                        return Ok(make_expr(
                            HirExprKind::ReflectBuiltin {
                                op,
                                type_arg,
                                args: lowered,
                                targets,
                            },
                            ty,
                            span,
                        ));
                    }
                }
            }
            // Recognize the built in enum constructors `Some(x)`, `Ok(x)`,
            // and `Err(x)` so they lower to typed constructor nodes (and
            // then to `EnumCreate` in MIR) rather than ordinary calls.
            if let ExprKind::Ident { name, .. } = &callee.kind {
                if args.len() == 1 {
                    match name.as_str() {
                        "Some" => {
                            let inner = lower_expr(&args[0], &Ty::Error, cx)?;
                            return Ok(make_expr(HirExprKind::SomeCtor(Box::new(inner)), ty, span));
                        }
                        "Ok" => {
                            let inner = lower_expr(&args[0], &Ty::Error, cx)?;
                            return Ok(make_expr(HirExprKind::OkCtor(Box::new(inner)), ty, span));
                        }
                        "Err" => {
                            let inner = lower_expr(&args[0], &Ty::Error, cx)?;
                            return Ok(make_expr(HirExprKind::ErrCtor(Box::new(inner)), ty, span));
                        }
                        _ => {}
                    }
                }
            }
            // A callee that names a top-level function lowers to a
            // direct-call `Ident`. Lowering it through `lower_expr` would
            // turn it into a closure value (the value-position behavior),
            // which is wrong in callee position: the call site dispatches by
            // symbol, not through a closure object. A local, global, or
            // const callee keeps its normal value lowering (a closure value
            // dispatched indirectly).
            let c = match (&callee.kind, cx.fn_name_at(&callee.span)) {
                (ExprKind::Ident { .. }, Some(fn_name)) => make_expr(
                    HirExprKind::FnRef(fn_name),
                    cx.ty_at(&callee.span),
                    callee.span.clone(),
                ),
                (ExprKind::Ident { name, .. }, None)
                    if cx.extern_name_at(&callee.span).is_some_and(|c| c != *name) =>
                {
                    make_expr(
                        HirExprKind::Ident(cx.extern_name_at(&callee.span).expect("checked")),
                        cx.ty_at(&callee.span),
                        callee.span.clone(),
                    )
                }
                (ExprKind::Ident { name, .. }, None)
                    if name == "panic" && cx.is_unbound_builtin(&callee.span) =>
                {
                    make_expr(
                        HirExprKind::Ident("__panic".into()),
                        cx.ty_at(&callee.span),
                        callee.span.clone(),
                    )
                }
                _ => lower_expr(callee, &Ty::Error, cx)?,
            };
            let mut lowered = Vec::with_capacity(args.len());
            for a in args {
                lowered.push(lower_expr(a, &Ty::Error, cx)?);
            }
            // The built-in `print`/`println` accept any `ToString` value:
            // a non-`String` argument is routed through its `to_string`
            // method first, so `print(42)` and `print(point)` render
            // through the trait. The conversion is a `MethodCall`, which
            // MIR lowers to the value's per-type `to_string` symbol (and
            // monomorphization resolves a generic-parameter receiver to
            // the concrete impl). A `String` argument is left untouched so
            // the allocation-free literal fast path in codegen still runs.
            // Only the built-in (resolver-unbound) `print`/`println`
            // qualifies; an imported `std/io` function keeps its own
            // String-typed signature.
            if is_builtin_print(callee, cx) && lowered.len() == 1 {
                let arg = lowered.pop().expect("one argument checked above");
                let needs_conversion = !matches!(arg.ty.strip_self(), Ty::Str | Ty::Error);
                let arg = if needs_conversion {
                    let arg_span = arg.span.clone();
                    HirExpr {
                        kind: HirExprKind::MethodCall {
                            receiver: Box::new(arg),
                            name: "to_string".into(),
                            args: Vec::new(),
                        },
                        ty: Ty::Str,
                        span: arg_span,
                    }
                } else {
                    arg
                };
                lowered.push(arg);
            }
            HirExprKind::Call {
                callee: Box::new(c),
                args: lowered,
                type_args: cx.type_args_at(&callee.span),
            }
        }
        ExprKind::MethodCall {
            receiver,
            name,
            args,
            ..
        } => {
            // `EnumName.Variant(args)` constructs a payload variant. The
            // parser shapes it as a method call, so it is recognized here
            // before associated-call routing.
            if let Some(variant) = enum_variant_index(receiver, name, cx) {
                let mut lowered = Vec::with_capacity(args.len());
                for a in args {
                    lowered.push(lower_expr(a, &Ty::Error, cx)?);
                }
                return Ok(make_expr(
                    HirExprKind::EnumCreate {
                        variant,
                        args: lowered,
                    },
                    ty,
                    span,
                ));
            }
            // `module.func(args)` through a stdlib import alias lowers to an
            // ordinary call of the module's namespaced function, the same
            // symbol a selective import binds.
            if let Some(mangled) = module_qualified_fn(receiver, name, cx) {
                let mut lowered = Vec::with_capacity(args.len());
                for a in args {
                    lowered.push(lower_expr(a, &Ty::Error, cx)?);
                }
                let callee = make_expr(
                    HirExprKind::Ident(mangled),
                    Ty::Error,
                    receiver.span.clone(),
                );
                return Ok(make_expr(
                    HirExprKind::Call {
                        callee: Box::new(callee),
                        args: lowered,
                        type_args: Vec::new(),
                    },
                    ty,
                    span,
                ));
            }
            // `Type.func(args)` lowers to a receiverless associated call.
            // The type checker recorded the implementing type at the
            // receiver span; its presence as a type reference (not a value)
            // is what the type checker used to route this as an associated
            // function call.
            if is_type_ref_receiver(receiver, cx) {
                let self_ty = cx.ty_at(&receiver.span);
                let mut lowered = Vec::with_capacity(args.len());
                for a in args {
                    lowered.push(lower_expr(a, &Ty::Error, cx)?);
                }
                HirExprKind::AssocCall {
                    self_ty,
                    name: name.clone(),
                    args: lowered,
                }
            } else {
                let mut r = lower_expr(receiver, &Ty::Error, cx)?;
                let mut lowered = Vec::with_capacity(args.len());
                for a in args {
                    lowered.push(lower_expr(a, &Ty::Error, cx)?);
                }
                // `2 ** 0.5` and `2.0 ** 3`: promote the int side to float.
                if name == "pow" && lowered.len() == 1 {
                    let to_float = |e: HirExpr| {
                        let span = e.span.clone();
                        make_expr(
                            HirExprKind::MethodCall {
                                receiver: Box::new(e),
                                name: crate::mir::PROMOTE_TO_FLOAT.into(),
                                args: Vec::new(),
                            },
                            Ty::Float,
                            span,
                        )
                    };
                    match (r.ty.strip_self(), lowered[0].ty.strip_self()) {
                        (Ty::Int, Ty::Float) => r = to_float(r),
                        (Ty::Float, Ty::Int) => {
                            let a = lowered.pop().expect("one argument");
                            lowered.push(to_float(a));
                        }
                        _ => {}
                    }
                }
                let name = match cx.typed.types.method_rename(&span) {
                    Some(alt) => alt.to_string(),
                    None => name.clone(),
                };
                let mut staged = Vec::new();
                match cx
                    .typed
                    .types
                    .members
                    .get(&crate::resolve::UseKey::from_span(&span))
                {
                    Some(crate::tycheck::Member::ViaList { convert, elem }) => {
                        // The arguments run before the items are listed: one may
                        // change the collection.
                        let simple = |a: &HirExpr| {
                            matches!(
                                a.kind,
                                HirExprKind::Lambda { .. }
                                    | HirExprKind::Ident(_)
                                    | HirExprKind::Int(_)
                                    | HirExprKind::Float(_)
                                    | HirExprKind::Bool(_)
                                    | HirExprKind::Str(_)
                            )
                        };
                        if !lowered.iter().all(simple) {
                            let name_of = |e: HirExpr| {
                                let tmp = cx.fresh("arg");
                                let read = ident_expr(&tmp, e.ty.clone(), e.span.clone());
                                let at = e.span.clone();
                                staged.push(let_stmt(&tmp, e.ty.clone(), e, at));
                                read
                            };
                            lowered.insert(0, r);
                            lowered = lowered.into_iter().map(name_of).collect();
                            r = lowered.remove(0);
                        }
                        let items = list_of_items(r, convert, elem, cx);
                        if matches!(name.as_str(), "to_list" | "__items" | "iter") {
                            return Ok(items);
                        }
                        r = items;
                    }
                    Some(crate::tycheck::Member::TupleLen(n)) => {
                        // The tuple is still evaluated, for its side effects.
                        let count = make_expr(HirExprKind::Int(*n), Ty::Int, span.clone());
                        let tmp = cx.fresh("tuple");
                        let rty = r.ty.clone();
                        return Ok(make_expr(
                            HirExprKind::Block(HirBlock {
                                stmts: vec![let_stmt(&tmp, rty, r, span.clone())],
                                tail: Some(Box::new(count)),
                                ty: Ty::Int,
                                span: span.clone(),
                            }),
                            Ty::Int,
                            span,
                        ));
                    }
                    _ => {}
                }
                if let Some(crate::tycheck::Member::IterAdapter(func)) = cx
                    .typed
                    .types
                    .members
                    .get(&crate::resolve::UseKey::from_span(&span))
                {
                    let callee = make_expr(
                        HirExprKind::Ident(func.clone()),
                        Ty::Error,
                        receiver.span.clone(),
                    );
                    lowered.insert(0, r);
                    return Ok(make_expr(
                        HirExprKind::Call {
                            callee: Box::new(callee),
                            args: lowered,
                            type_args: Vec::new(),
                        },
                        ty,
                        span,
                    ));
                }
                if let Some(crate::tycheck::Member::FieldCall(fty)) = cx
                    .typed
                    .types
                    .members
                    .get(&crate::resolve::UseKey::from_span(&span))
                {
                    let field = make_expr(
                        HirExprKind::Field {
                            receiver: Box::new(r),
                            name,
                        },
                        fty.clone(),
                        receiver.span.clone(),
                    );
                    return Ok(make_expr(
                        HirExprKind::Call {
                            callee: Box::new(field),
                            args: lowered,
                            type_args: Vec::new(),
                        },
                        ty,
                        span,
                    ));
                }
                let call = HirExprKind::MethodCall {
                    receiver: Box::new(r),
                    name,
                    args: lowered,
                };
                if staged.is_empty() {
                    call
                } else {
                    HirExprKind::Block(HirBlock {
                        stmts: staged,
                        tail: Some(Box::new(make_expr(call, ty.clone(), span.clone()))),
                        ty: ty.clone(),
                        span: span.clone(),
                    })
                }
            }
        }
        ExprKind::Field { receiver, name } => {
            // `EnumName.Variant` with no payload is a unit-variant
            // construction, not a field access.
            if let Some(variant) = enum_variant_index(receiver, name, cx) {
                match &ty {
                    // A payload variant used as a value (`let make = K.Image`)
                    // is a function; wrap the construction in a lambda.
                    Ty::Function { params, ret } => {
                        let names: Vec<String> =
                            params.iter().map(|_| cx.fresh("variant_arg")).collect();
                        let args = names
                            .iter()
                            .zip(params)
                            .map(|(n, t)| {
                                make_expr(HirExprKind::Ident(n.clone()), t.clone(), span.clone())
                            })
                            .collect();
                        let create = make_expr(
                            HirExprKind::EnumCreate { variant, args },
                            (**ret).clone(),
                            span.clone(),
                        );
                        HirExprKind::Lambda {
                            params: names
                                .into_iter()
                                .zip(params.iter().cloned())
                                .map(|(n, t)| (n, t, span.clone()))
                                .collect(),
                            ret: (**ret).clone(),
                            body: block_of_tail(create),
                        }
                    }
                    _ => HirExprKind::EnumCreate {
                        variant,
                        args: Vec::new(),
                    },
                }
            } else {
                let member = cx
                    .typed
                    .types
                    .members
                    .get(&crate::resolve::UseKey::from_span(&span))
                    .cloned();
                match member {
                    Some(crate::tycheck::Member::Get(getter)) => {
                        let r = lower_expr(receiver, &Ty::Error, cx)?;
                        HirExprKind::MethodCall {
                            receiver: Box::new(r),
                            name: getter,
                            args: Vec::new(),
                        }
                    }
                    Some(crate::tycheck::Member::ListItem { index, check }) => {
                        let r = lower_expr(receiver, &Ty::Error, cx)?;
                        let int = |n: i64| make_expr(HirExprKind::Int(n), Ty::Int, span.clone());
                        let item = HirExprKind::Index {
                            receiver: Box::new(r.clone()),
                            index: Box::new(int(index)),
                        };
                        let n = check.unwrap_or_default();
                        let unpack = make_expr(
                            HirExprKind::MethodCall {
                                receiver: Box::new(r),
                                name: "__unpack".to_string(),
                                args: vec![
                                    int(n),
                                    make_expr(HirExprKind::Bool(false), Ty::Bool, span.clone()),
                                ],
                            },
                            Ty::Unit,
                            span.clone(),
                        );
                        if check.is_none() {
                            item
                        } else {
                            HirExprKind::Block(HirBlock {
                                stmts: vec![HirStmt {
                                    kind: HirStmtKind::Expr(unpack),
                                    span: span.clone(),
                                }],
                                tail: Some(Box::new(make_expr(item, ty.clone(), span.clone()))),
                                ty: ty.clone(),
                                span: span.clone(),
                            })
                        }
                    }
                    Some(crate::tycheck::Member::Bound(method)) => {
                        let r = lower_expr(receiver, &Ty::Error, cx)?;
                        let rty = r.ty.clone();
                        let tmp = cx.fresh("bound");
                        let lambda = method_lambda(
                            cx,
                            &ty,
                            &span,
                            Some(ident_expr(&tmp, rty.clone(), span.clone())),
                            None,
                            &method,
                        );
                        HirExprKind::Block(HirBlock {
                            stmts: vec![let_stmt(&tmp, rty, r, span.clone())],
                            tail: Some(Box::new(lambda)),
                            ty: ty.clone(),
                            span: span.clone(),
                        })
                    }
                    Some(crate::tycheck::Member::MethodRef {
                        method,
                        self_ty,
                        has_self,
                    }) => {
                        let lambda =
                            method_lambda(cx, &ty, &span, None, Some((self_ty, has_self)), &method);
                        return Ok(lambda);
                    }
                    _ => {
                        let r = lower_expr(receiver, &Ty::Error, cx)?;
                        HirExprKind::Field {
                            receiver: Box::new(r),
                            name: name.clone(),
                        }
                    }
                }
            }
        }
        ExprKind::Index { receiver, .. }
            if matches!(
                cx.typed
                    .types
                    .members
                    .get(&crate::resolve::UseKey::from_span(&span)),
                Some(crate::tycheck::Member::TupleItem(_))
            ) =>
        {
            let Some(crate::tycheck::Member::TupleItem(name)) = cx
                .typed
                .types
                .members
                .get(&crate::resolve::UseKey::from_span(&span))
                .cloned()
            else {
                unreachable!()
            };
            let r = lower_expr(receiver, &Ty::Error, cx)?;
            HirExprKind::Field {
                receiver: Box::new(r),
                name,
            }
        }
        ExprKind::Index { receiver, index } => {
            let mut r = lower_expr(receiver, &Ty::Error, cx)?;
            if let Some(crate::tycheck::Member::ViaList { convert, elem }) = cx
                .typed
                .types
                .members
                .get(&crate::resolve::UseKey::from_span(&span))
            {
                r = list_of_items(r, convert, elem, cx);
            }
            let i = lower_expr(index, &Ty::Int, cx)?;
            HirExprKind::Index {
                receiver: Box::new(r),
                index: Box::new(i),
            }
        }
        ExprKind::Try(inner) => return lower_try(inner, &ty, &span, cx),
        ExprKind::If {
            cond,
            then_branch,
            else_branch,
        } => {
            let c = lower_expr(cond, &Ty::Bool, cx)?;
            let then_block = lower_block_to_block(then_branch, &ty, cx)?;
            let else_block = match else_branch.as_deref() {
                Some(ElseBranch::Block(b)) => Some(lower_block_to_block(b, &ty, cx)?),
                Some(ElseBranch::If(e)) => {
                    let lowered = lower_expr(e, &ty, cx)?;
                    Some(block_of_tail(lowered))
                }
                None => None,
            };
            HirExprKind::If {
                cond: Box::new(c),
                then_block,
                else_block,
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            let s = lower_expr(scrutinee, &Ty::Error, cx)?;
            let scrut_ty = s.ty.clone();
            let mut lowered = Vec::with_capacity(arms.len());
            for arm in arms {
                let mut pattern = lower_pattern(&arm.pattern, cx)?;
                reclassify_unit_variant(&mut pattern, &scrut_ty, cx);
                let guard = match &arm.guard {
                    Some(g) => Some(lower_expr(g, &Ty::Bool, cx)?),
                    None => None,
                };
                let body = lower_expr(&arm.body, &ty, cx)?;
                lowered.push(HirArm {
                    pattern,
                    guard,
                    body,
                    span: arm.span.clone(),
                });
            }
            HirExprKind::Match {
                scrutinee: Box::new(s),
                arms: lowered,
            }
        }
        ExprKind::Loop(b) => HirExprKind::Loop(lower_block_to_block(b, &Ty::Unit, cx)?),
        ExprKind::While { cond, body } => {
            let c = lower_expr(cond, &Ty::Bool, cx)?;
            let b = lower_block_to_block(body, &Ty::Unit, cx)?;
            HirExprKind::While {
                cond: Box::new(c),
                body: b,
            }
        }
        ExprKind::For {
            pattern: pat,
            iter,
            body,
        } => return lower_for(pat, iter, body, &ty, &span, cx),
        ExprKind::Lambda {
            params,
            ret: _,
            body,
            ..
        } => {
            let fn_ty = ty.clone();
            let (param_tys, ret_ty) = match &fn_ty {
                Ty::Function { params, ret } => (params.clone(), (**ret).clone()),
                _ => (Vec::new(), Ty::Error),
            };
            let mut lowered_params = Vec::with_capacity(params.len());
            for (i, p) in params.iter().enumerate() {
                let pty = param_tys.get(i).cloned().unwrap_or(Ty::Error);
                lowered_params.push((p.name.clone(), pty, p.span.clone()));
            }
            let outer_loops = cx.gen_loops.take();
            let body_block = match body {
                LambdaBody::Block(b) => lower_block_to_block(b, &ret_ty, cx)?,
                LambdaBody::Expr(e) => {
                    let lowered = lower_expr(e, &ret_ty, cx)?;
                    block_of_tail(lowered)
                }
            };
            cx.gen_loops.replace(outer_loops);
            HirExprKind::Lambda {
                params: lowered_params,
                ret: ret_ty,
                body: body_block,
            }
        }
        ExprKind::StructLit { name, fields, .. } => {
            let mut out = Vec::with_capacity(fields.len());
            for f in fields {
                let v = lower_expr(&f.value, &Ty::Error, cx)?;
                out.push((f.name.clone(), v));
            }
            HirExprKind::StructLit {
                name: name.clone(),
                fields: out,
            }
        }
    };
    Ok(HirExpr { kind, ty, span })
}

/// If the type checker recorded a `dyn Trait` coercion at this site, wrap
/// the concrete value in a `DynCoerce` node so MIR materializes the fat
/// pointer. The wrapper's type is the trait object type.
fn coerce_to_dyn(inner: HirExpr, cx: &LowerCtx<'_>) -> Result<HirExpr, RavenError> {
    if matches!(inner.kind, HirExprKind::DynCoerce { .. }) {
        return Ok(inner);
    }
    if let Some(c) = cx.typed.types.lookup_coercion(&inner.span) {
        let dyn_ty = Ty::Dyn {
            name: c.trait_name.clone(),
            methods: c.methods.clone(),
            args: c.args.clone(),
        };
        let coerce_span = inner.span.clone();
        let flags = |ty: &Ty| {
            let has = |t: &str| crate::tycheck::expr::implements_trait_in(cx.env, ty, t, 0);
            [has("ToString"), has("Eq"), has("Hash")]
        };
        let mut subclasses = Vec::new();
        if let Ty::Struct { id, args, .. } = c.concrete_ty.strip_self() {
            if args.is_empty() {
                for d in cx.env.class_and_subclasses(*id) {
                    if d == *id {
                        continue;
                    }
                    let dt = Ty::Struct {
                        id: d,
                        name: cx.env.structs[&d].name.clone(),
                        args: Vec::new(),
                    };
                    if crate::tycheck::expr::implements_trait_in(cx.env, &dt, &c.trait_name, 0) {
                        let f = flags(&dt);
                        subclasses.push((dt, f));
                    }
                }
            }
        }
        let methods = c
            .methods
            .iter()
            .map(|m| {
                if cx.env.trait_method_shadowed(&c.trait_name, m) {
                    crate::tycheck::env::trait_method_name(m, &c.trait_name)
                } else {
                    m.clone()
                }
            })
            .collect();
        return Ok(HirExpr {
            kind: HirExprKind::DynCoerce {
                trait_name: c.trait_name.clone(),
                methods,
                concrete_ty: c.concrete_ty.clone(),
                header: flags(&c.concrete_ty),
                subclasses,
                value: Box::new(inner),
            },
            ty: dyn_ty,
            span: coerce_span,
        });
    }
    Ok(inner)
}

/// A closure of function type `fn_ty` that calls `method`: on `bound`
/// (`x.method` as a value), or on its first argument or as a static
/// function of `owner` (`Type.method`).
/// The items of `r` as a list: `r.to_list()`, `r.keys()`, or for a tuple
/// a list of its fields.
fn list_of_items(r: HirExpr, convert: &str, elem: &Ty, cx: &LowerCtx<'_>) -> HirExpr {
    let list = Ty::List(Box::new(elem.clone()));
    let span = r.span.clone();
    if convert != "__fields" {
        return make_expr(
            HirExprKind::MethodCall {
                receiver: Box::new(r),
                name: convert.to_string(),
                args: Vec::new(),
            },
            list,
            span,
        );
    }
    let n = match r.ty.strip_self() {
        Ty::Struct { args, .. } => args.len(),
        _ => 0,
    };
    let tmp = cx.fresh("tuple");
    let rty = r.ty.clone();
    let items = (0..n)
        .map(|i| {
            make_expr(
                HirExprKind::Field {
                    receiver: Box::new(ident_expr(&tmp, rty.clone(), span.clone())),
                    name: format!("_{i}"),
                },
                elem.clone(),
                span.clone(),
            )
        })
        .collect();
    make_expr(
        HirExprKind::Block(HirBlock {
            stmts: vec![let_stmt(&tmp, rty, r, span.clone())],
            tail: Some(Box::new(make_expr(
                HirExprKind::Array(items),
                list.clone(),
                span.clone(),
            ))),
            ty: list.clone(),
            span: span.clone(),
        }),
        list,
        span,
    )
}

fn method_lambda(
    cx: &LowerCtx<'_>,
    fn_ty: &Ty,
    span: &Span,
    bound: Option<HirExpr>,
    owner: Option<(Ty, bool)>,
    method: &str,
) -> HirExpr {
    let Ty::Function { params, ret } = fn_ty else {
        unreachable!("a method value has a function type");
    };
    let names: Vec<String> = params.iter().map(|_| cx.fresh("arg")).collect();
    let mut args: Vec<HirExpr> = names
        .iter()
        .zip(params)
        .map(|(n, t)| ident_expr(n, t.clone(), span.clone()))
        .collect();
    let kind = match (bound, owner) {
        (Some(recv), _) => HirExprKind::MethodCall {
            receiver: Box::new(recv),
            name: method.to_string(),
            args,
        },
        (None, Some((_, true))) => {
            let recv = args.remove(0);
            HirExprKind::MethodCall {
                receiver: Box::new(recv),
                name: method.to_string(),
                args,
            }
        }
        (None, Some((self_ty, false))) => HirExprKind::AssocCall {
            self_ty,
            name: method.to_string(),
            args,
        },
        (None, None) => unreachable!("a method value has a receiver or an owner"),
    };
    let call = make_expr(kind, (**ret).clone(), span.clone());
    make_expr(
        HirExprKind::Lambda {
            params: names
                .into_iter()
                .zip(params.iter().cloned())
                .map(|(n, t)| (n, t, span.clone()))
                .collect(),
            ret: (**ret).clone(),
            body: block_of_tail(call),
        },
        fn_ty.clone(),
        span.clone(),
    )
}

/// Lower a set literal `{e1, e2, ...}` to a block that builds the set
/// with the `Set.new()` associated constructor and one `add` call per
/// element:
///
/// ```text
/// { let __set = Set.new(); __set.add(e1); __set.add(e2); ...; __set }
/// ```
///
/// The set type comes from the type checker (recorded at the literal's
/// span), so `Set.new()` is an `AssocCall` on that concrete `Set<T>` and
/// each `add` is an ordinary method call. Monomorphization resolves both
/// to the element type's impl symbols, exactly as for hand-written code.
fn lower_set_lit(
    items: &[Expr],
    set_ty: &Ty,
    span: &Span,
    cx: &LowerCtx<'_>,
) -> Result<HirExpr, RavenError> {
    let elem_ty = match set_ty.strip_self() {
        Ty::Struct { args, .. } => args.first().cloned().unwrap_or(Ty::Error),
        _ => Ty::Error,
    };
    let name = cx.fresh("set");
    let ctor = make_expr(
        HirExprKind::AssocCall {
            self_ty: set_ty.clone(),
            name: "new".into(),
            args: Vec::new(),
        },
        set_ty.clone(),
        span.clone(),
    );
    let mut stmts = vec![let_stmt(&name, set_ty.clone(), ctor, span.clone())];
    for it in items {
        let value = lower_expr(it, &elem_ty, cx)?;
        let recv = ident_expr(&name, set_ty.clone(), it.span.clone());
        let add = make_expr(
            HirExprKind::MethodCall {
                receiver: Box::new(recv),
                name: "add".into(),
                args: vec![value],
            },
            Ty::Unit,
            it.span.clone(),
        );
        stmts.push(HirStmt {
            kind: HirStmtKind::Expr(add),
            span: it.span.clone(),
        });
    }
    let tail = ident_expr(&name, set_ty.clone(), span.clone());
    let block = HirBlock {
        stmts,
        tail: Some(Box::new(tail)),
        ty: set_ty.clone(),
        span: span.clone(),
    };
    Ok(make_expr(
        HirExprKind::Block(block),
        set_ty.clone(),
        span.clone(),
    ))
}

/// Lower a dict literal `{k1: v1, ...}` (and the empty `{}`) to a block
/// that builds the dict with the `Map.new()` associated constructor and
/// one `set` call per pair:
///
/// ```text
/// { let __map = Map.new(); __map.set(k1, v1); ...; __map }
/// ```
fn lower_map_lit(
    pairs: &[(Expr, Expr)],
    map_ty: &Ty,
    span: &Span,
    cx: &LowerCtx<'_>,
) -> Result<HirExpr, RavenError> {
    let (key_ty, val_ty) = match map_ty.strip_self() {
        Ty::Struct { args, .. } => (
            args.first().cloned().unwrap_or(Ty::Error),
            args.get(1).cloned().unwrap_or(Ty::Error),
        ),
        _ => (Ty::Error, Ty::Error),
    };
    let name = cx.fresh("map");
    let ctor = make_expr(
        HirExprKind::AssocCall {
            self_ty: map_ty.clone(),
            name: "new".into(),
            args: Vec::new(),
        },
        map_ty.clone(),
        span.clone(),
    );
    let mut stmts = vec![let_stmt(&name, map_ty.clone(), ctor, span.clone())];
    for (k, v) in pairs {
        let pair_span = Span::new(
            k.span.file.clone(),
            k.span.start.min(v.span.start),
            k.span.end.max(v.span.end),
            k.span.line,
            k.span.col,
        );
        let key = lower_expr(k, &key_ty, cx)?;
        let value = lower_expr(v, &val_ty, cx)?;
        let recv = ident_expr(&name, map_ty.clone(), pair_span.clone());
        let set = make_expr(
            HirExprKind::MethodCall {
                receiver: Box::new(recv),
                name: "set".into(),
                args: vec![key, value],
            },
            Ty::Unit,
            pair_span.clone(),
        );
        stmts.push(HirStmt {
            kind: HirStmtKind::Expr(set),
            span: pair_span,
        });
    }
    let tail = ident_expr(&name, map_ty.clone(), span.clone());
    let block = HirBlock {
        stmts,
        tail: Some(Box::new(tail)),
        ty: map_ty.clone(),
        span: span.clone(),
    };
    Ok(make_expr(
        HirExprKind::Block(block),
        map_ty.clone(),
        span.clone(),
    ))
}

/// Map a raw-pointer FFI builtin name to its op, or `None` for any other
/// identifier.
fn ptr_builtin_op(name: &str) -> Option<PtrBuiltinOp> {
    Some(match name {
        "__ptr_alloc" => PtrBuiltinOp::Alloc,
        "__ptr_free" => PtrBuiltinOp::Free,
        "__ptr_load" => PtrBuiltinOp::Load,
        "__ptr_store" => PtrBuiltinOp::Store,
        "__ptr_offset" => PtrBuiltinOp::Offset,
        "__ptr_is_null" => PtrBuiltinOp::IsNull,
        "__ptr_null" => PtrBuiltinOp::Null,
        "__ptr_keep" => PtrBuiltinOp::Keep,
        "__ptr_release" => PtrBuiltinOp::Release,
        _ => return None,
    })
}

/// Map a runtime reflection builtin name to its op, or `None` for any
/// other identifier. The second element is true when the builtin carries a
/// type argument recorded at the callee span (`to_any<T>`, `cast<T>`).
fn reflect_builtin_op(name: &str) -> Option<(ReflectBuiltinOp, bool)> {
    Some(match name {
        "to_any" => (ReflectBuiltinOp::ToAny, true),
        "cast" => (ReflectBuiltinOp::Cast, true),
        "type_name_of" => (ReflectBuiltinOp::TypeNameOf, false),
        "field_names_of" => (ReflectBuiltinOp::FieldNamesOf, false),
        "get_field" => (ReflectBuiltinOp::GetField, false),
        "set_field" => (ReflectBuiltinOp::SetField, false),
        "isinstance" => (ReflectBuiltinOp::IsInstance, true),
        "__downcast" => (ReflectBuiltinOp::Downcast, true),
        _ => return None,
    })
}

fn lower_unop(op: UnaryOp) -> HirUnaryOp {
    match op {
        UnaryOp::Neg => HirUnaryOp::Neg,
        UnaryOp::Not => HirUnaryOp::Not,
        UnaryOp::Ref => HirUnaryOp::Ref,
        UnaryOp::BitNot => unreachable!("`~` lowers to `^ -1`"),
    }
}

/// Whether `ty` is a type that implements `Eq` (an impl on it provides an
/// `equals` method), so `==`/`!=` on it should dispatch to that method rather
/// than compare the heap pointers. Matched by the type's head, which covers
/// the concrete and generic (`impl<T: Eq> Eq for Pair<T>` / `Option<T>`)
/// cases the derive pass and hand-written impls produce.
fn type_has_equals(env: &crate::tycheck::TypeEnv, ty: &Ty) -> bool {
    if matches!(ty, Ty::Dyn { .. }) {
        return true;
    }
    crate::tycheck::env::eq_head(ty).is_some_and(|h| env.has_equals_on(h))
}

/// The first type inside `ty` that `==` cannot compare, or `None` when every
/// part of it has equality. A struct, enum, `Option`, `Result` or list needs an
/// `Eq` impl and every type argument comparable too, since a generic
/// `impl[T: Eq]` calls `equals` on its elements.
fn first_type_without_eq(env: &crate::tycheck::TypeEnv, ty: &Ty) -> Option<Ty> {
    let ty = ty.strip_self();
    let args: Vec<&Ty> = match ty {
        Ty::Struct { args, .. } | Ty::Enum { args, .. } => args.iter().collect(),
        Ty::Option(t) | Ty::List(t) => vec![&**t],
        Ty::Result(t, e) => vec![&**t, &**e],
        Ty::Function { .. } => return Some(ty.clone()),
        Ty::Dyn { .. } => return None,
        _ => return None,
    };
    if !type_has_equals(env, ty) {
        return Some(ty.clone());
    }
    args.into_iter().find_map(|a| first_type_without_eq(env, a))
}

fn lower_binop(op: BinaryOp) -> HirBinaryOp {
    match op {
        BinaryOp::Add => HirBinaryOp::Add,
        BinaryOp::Sub => HirBinaryOp::Sub,
        BinaryOp::Mul => HirBinaryOp::Mul,
        BinaryOp::Div => HirBinaryOp::Div,
        BinaryOp::FloorDiv => HirBinaryOp::FloorDiv,
        BinaryOp::Mod => HirBinaryOp::Mod,
        BinaryOp::Eq => HirBinaryOp::Eq,
        BinaryOp::Ne => HirBinaryOp::Ne,
        BinaryOp::Lt => HirBinaryOp::Lt,
        BinaryOp::Le => HirBinaryOp::Le,
        BinaryOp::Gt => HirBinaryOp::Gt,
        BinaryOp::Ge => HirBinaryOp::Ge,
        BinaryOp::And => HirBinaryOp::And,
        BinaryOp::Or => HirBinaryOp::Or,
        BinaryOp::BitAnd => HirBinaryOp::BitAnd,
        BinaryOp::BitOr => HirBinaryOp::BitOr,
        BinaryOp::BitXor => HirBinaryOp::BitXor,
        BinaryOp::Shl => HirBinaryOp::Shl,
        BinaryOp::Shr => HirBinaryOp::Shr,
        BinaryOp::In | BinaryOp::NotIn | BinaryOp::Is | BinaryOp::IsNot | BinaryOp::Pow => {
            unreachable!("membership and `**` are desugared after parsing")
        }
    }
}

/// Lower a `?` expression. The result type comes from the type checker
/// and tells us whether we are propagating a `Result` or an `Option`.
fn lower_try(
    inner: &Expr,
    result_ty: &Ty,
    span: &Span,
    cx: &LowerCtx<'_>,
) -> Result<HirExpr, RavenError> {
    let inner_lowered = lower_expr(inner, &Ty::Error, cx)?;
    let inner_ty = inner_lowered.ty.clone();
    let temp_v = cx.fresh("try_v");
    let temp_e = cx.fresh("try_e");
    // In `main` with nothing to propagate to, a failure stops the program.
    let in_main = cx.typed.types.is_try_panic(span);
    let panic_with = |message: HirExpr| {
        let callee = make_expr(
            HirExprKind::FnRef("__panic".into()),
            Ty::Function {
                params: vec![Ty::Str],
                ret: Box::new(Ty::Unit),
            },
            span.clone(),
        );
        make_expr(
            HirExprKind::Call {
                callee: Box::new(callee),
                args: vec![message],
                type_args: Vec::new(),
            },
            Ty::Error,
            span.clone(),
        )
    };

    let (ok_arm, err_arm) = match &inner_ty {
        Ty::Result(t, e) => {
            let ok_body = ident_expr(&temp_v, (**t).clone(), span.clone());
            let err_payload = ident_expr(&temp_e, (**e).clone(), span.clone());
            let err_ctor = make_expr(
                HirExprKind::ErrCtor(Box::new(err_payload)),
                inner_ty.clone(),
                span.clone(),
            );
            let return_expr = if in_main {
                let e_ty = (**e).clone();
                let payload = ident_expr(&temp_e, e_ty.clone(), span.clone());
                let text = if matches!(e_ty.strip_self(), Ty::Str) {
                    payload
                } else {
                    make_expr(
                        HirExprKind::MethodCall {
                            receiver: Box::new(payload),
                            name: "to_string".into(),
                            args: Vec::new(),
                        },
                        Ty::Str,
                        span.clone(),
                    )
                };
                panic_with(text)
            } else {
                make_expr(
                    HirExprKind::Return(Some(Box::new(err_ctor))),
                    Ty::Error,
                    span.clone(),
                )
            };
            let ok_arm = HirArm {
                pattern: ctor_pat("Ok", vec![bind_pat(&temp_v, span.clone())], span.clone()),
                guard: None,
                body: ok_body,
                span: span.clone(),
            };
            let err_arm = HirArm {
                pattern: ctor_pat("Err", vec![bind_pat(&temp_e, span.clone())], span.clone()),
                guard: None,
                body: after_closing(return_expr, span, cx),
                span: span.clone(),
            };
            (ok_arm, err_arm)
        }
        Ty::Option(t) => {
            let some_body = ident_expr(&temp_v, (**t).clone(), span.clone());
            let none_ctor = make_expr(HirExprKind::NoneCtor, inner_ty.clone(), span.clone());
            let return_expr = if in_main {
                panic_with(make_expr(
                    HirExprKind::Str("`?` found None".into()),
                    Ty::Str,
                    span.clone(),
                ))
            } else {
                make_expr(
                    HirExprKind::Return(Some(Box::new(none_ctor))),
                    Ty::Error,
                    span.clone(),
                )
            };
            let ok_arm = HirArm {
                pattern: ctor_pat("Some", vec![bind_pat(&temp_v, span.clone())], span.clone()),
                guard: None,
                body: some_body,
                span: span.clone(),
            };
            let err_arm = HirArm {
                pattern: ctor_pat("None", Vec::new(), span.clone()),
                guard: None,
                body: after_closing(return_expr, span, cx),
                span: span.clone(),
            };
            (ok_arm, err_arm)
        }
        _ => {
            return Err(super::ty_error(
                "`?` operator requires Result or Option receiver",
                span,
            ));
        }
    };

    let match_expr = make_expr(
        HirExprKind::Match {
            scrutinee: Box::new(inner_lowered),
            arms: vec![ok_arm, err_arm],
        },
        result_ty.clone(),
        span.clone(),
    );
    Ok(match_expr)
}

fn bind_pat(name: &str, span: Span) -> HirPattern {
    HirPattern {
        kind: HirPatternKind::Binding(name.to_string()),
        span,
    }
}

fn ctor_pat(name: &str, elements: Vec<HirPattern>, span: Span) -> HirPattern {
    HirPattern {
        kind: HirPatternKind::Constructor {
            name: Some(name.to_string()),
            elements,
        },
        span,
    }
}

/// Lower a `for pat in iter { body }` into a concrete counter loop.
///
/// Two iterable forms are supported here without any iterator object:
///
/// * A range `start..end` (exclusive) or `start..=end` (inclusive) is
///   lowered to a counter loop over the half-open or closed integer
///   interval. The endpoints are each evaluated once into a local.
/// * A `List<T>` value is lowered to an index loop driven by the list's
///   `len()` and element indexing (issue #138). The list expression is
///   evaluated once into a local.
///
/// Both forms produce the same shape:
///
/// ```text
/// {
///     let __start = <start>;          // range: start; list: 0
///     let __end = <end>;              // range: end;   list: __list.len()
///     let __i = __start;
///     let __first = true;
///     loop {
///         // The increment sits at the top of the loop body so that a
///         // user `continue` (which jumps to the loop header) still
///         // advances the counter before the next iteration. The
///         // `__first` flag skips the increment on the very first pass so
///         // the counter starts at `__start`.
///         if __first { __first = false } else { __i = __i + 1 }
///         if __i >= __end { break }   // `>` for an inclusive range
///         let pat = __i;              // range: __i; list: __list[__i]
///         <body>
///     }
/// }
/// ```
///
/// `break` exits to the loop continuation as usual, and `continue`
/// re-enters the loop header, which is the increment-and-test step, so
/// it never skips the counter advance. Iteration over any type other
/// than a range or a `List<T>` is rejected by the type checker before
/// lowering, so the arbitrary-iterator path (the `Iterator` trait, issue
/// #119) does not reach here.
fn lower_for(
    pat: &crate::ast::Pattern,
    iter: &Expr,
    body: &AstBlock,
    _result_ty: &Ty,
    span: &Span,
    cx: &LowerCtx<'_>,
) -> Result<HirExpr, RavenError> {
    // A `start..end` / `start..=end` source range lowers to a counter
    // loop directly from its endpoints; any other iterable is treated as
    // a list value driven by `len()` and indexing.
    if let ExprKind::Range {
        start,
        end,
        inclusive,
    } = &iter.kind
    {
        let start_lowered = lower_expr(start, &Ty::Int, cx)?;
        let end_lowered = lower_expr(end, &Ty::Int, cx)?;
        return Ok(lower_counter_for(
            pat,
            start_lowered,
            end_lowered,
            *inclusive,
            None,
            LoopElem::Counter,
            Ty::Int,
            body,
            span,
            cx,
        ));
    }

    // `for ch in s` over a `str` walks byte offsets instead of building the
    // list of characters first.
    if let ExprKind::MethodCall { receiver, name, .. } = &iter.kind {
        let on_str = cx
            .typed
            .types
            .lookup(&receiver.span)
            .is_some_and(|t| matches!(t.strip_self(), Ty::Str));
        if name == "__for_iter" && on_str && cx.str_iter_bundled() {
            let source = lower_expr(receiver, &Ty::Error, cx)?;
            if matches!(source.ty.strip_self(), Ty::Str) {
                let s_name = cx.fresh("str");
                let s_let = let_stmt(&s_name, Ty::Str, source, span.clone());
                let len = make_expr(
                    HirExprKind::Call {
                        callee: Box::new(make_expr(
                            HirExprKind::Ident("__str_len".into()),
                            Ty::Error,
                            span.clone(),
                        )),
                        args: vec![ident_expr(&s_name, Ty::Str, span.clone())],
                        type_args: Vec::new(),
                    },
                    Ty::Int,
                    span.clone(),
                );
                let counter_loop = lower_counter_for(
                    pat,
                    make_expr(HirExprKind::Int(0), Ty::Int, span.clone()),
                    len,
                    false,
                    None,
                    LoopElem::Str(&s_name),
                    Ty::Str,
                    body,
                    span,
                    cx,
                );
                let block = HirBlock {
                    stmts: vec![s_let],
                    tail: Some(Box::new(counter_loop)),
                    ty: Ty::Unit,
                    span: span.clone(),
                };
                return Ok(make_expr(HirExprKind::Block(block), Ty::Unit, span.clone()));
            }
        }
    }

    let via_iter;
    let iter = match &iter.kind {
        ExprKind::MethodCall { receiver, name, .. } if name == "__for_iter" => {
            if cx.typed.types.is_for_iter(&iter.span) {
                via_iter = Expr {
                    kind: ExprKind::MethodCall {
                        receiver: receiver.clone(),
                        name: "iter".into(),
                        generics: Vec::new(),
                        args: Vec::new(),
                    },
                    span: iter.span.clone(),
                };
                &via_iter
            } else {
                &**receiver
            }
        }
        _ => iter,
    };
    if let ExprKind::Range {
        start,
        end,
        inclusive,
    } = &iter.kind
    {
        let start_lowered = lower_expr(start, &Ty::Int, cx)?;
        let end_lowered = lower_expr(end, &Ty::Int, cx)?;
        return Ok(lower_counter_for(
            pat,
            start_lowered,
            end_lowered,
            *inclusive,
            None,
            LoopElem::Counter,
            Ty::Int,
            body,
            span,
            cx,
        ));
    }
    // `range(a, b, step)` counts without building the list.
    if let ExprKind::Call { callee, args } = &iter.kind {
        if let (ExprKind::Ident { name, .. }, [a, b, k]) = (&callee.kind, args.as_slice()) {
            if name == "__range_step" {
                let start_lowered = lower_expr(a, &Ty::Int, cx)?;
                let end_lowered = lower_expr(b, &Ty::Int, cx)?;
                let step = lower_expr(k, &Ty::Int, cx)?;
                return Ok(lower_counter_for(
                    pat,
                    start_lowered,
                    end_lowered,
                    false,
                    Some(step),
                    LoopElem::Counter,
                    Ty::Int,
                    body,
                    span,
                    cx,
                ));
            }
        }
    }
    if let ExprKind::MethodCall {
        receiver,
        name,
        args,
        ..
    } = &iter.kind
    {
        let mut range = &**receiver;
        while let ExprKind::Paren(inner) = &range.kind {
            range = inner;
        }
        if let (
            "step",
            [k],
            ExprKind::Range {
                start,
                end,
                inclusive,
            },
        ) = (name.as_str(), args.as_slice(), &range.kind)
        {
            let start_lowered = lower_expr(start, &Ty::Int, cx)?;
            let end_lowered = lower_expr(end, &Ty::Int, cx)?;
            let step = lower_expr(k, &Ty::Int, cx)?;
            return Ok(lower_counter_for(
                pat,
                start_lowered,
                end_lowered,
                *inclusive,
                Some(step),
                LoopElem::Counter,
                Ty::Int,
                body,
                span,
                cx,
            ));
        }
    }
    let source_expr = lower_expr(iter, &Ty::Error, cx)?;
    // A non-range, non-list iterable is any value whose type implements
    // `Iterator<T>`. Drive it through repeated `next()` calls.
    if !matches!(source_expr.ty.strip_self(), Ty::List(_)) {
        let close = is_generator_ty(&source_expr.ty) && makes_generator(iter, cx);
        return Ok(lower_iterator_for(pat, source_expr, close, body, span, cx));
    }
    let list_expr = source_expr;
    let element_ty = match list_expr.ty.strip_self() {
        Ty::List(t) => (**t).clone(),
        _ => Ty::Error,
    };
    let list_ty = list_expr.ty.clone();
    let list_name = cx.fresh("list");
    let list_let = let_stmt(&list_name, list_ty.clone(), list_expr, span.clone());

    // start = 0, end = __list.len(), element = __list[__i].
    let start_lowered = make_expr(HirExprKind::Int(0), Ty::Int, span.clone());
    let len_recv = ident_expr(&list_name, list_ty, span.clone());
    let end_lowered = make_expr(
        HirExprKind::MethodCall {
            receiver: Box::new(len_recv),
            name: "len".into(),
            args: Vec::new(),
        },
        Ty::Int,
        span.clone(),
    );
    let counter_loop = lower_counter_for(
        pat,
        start_lowered,
        end_lowered,
        false,
        None,
        LoopElem::List(&list_name),
        element_ty,
        body,
        span,
        cx,
    );
    let block = HirBlock {
        stmts: vec![list_let],
        tail: Some(Box::new(counter_loop)),
        ty: Ty::Unit,
        span: span.clone(),
    };
    Ok(make_expr(HirExprKind::Block(block), Ty::Unit, span.clone()))
}

/// Whether `e` calls a function with `yield`, so nothing else holds the
/// generator.
fn makes_generator(e: &Expr, cx: &LowerCtx<'_>) -> bool {
    match &e.kind {
        ExprKind::Paren(x) => makes_generator(x, cx),
        _ => cx.typed.types.is_generator_call(&e.span),
    }
}

/// Lower the calls that `with`, `try` and generators leave around `for`
/// loops, or `None` for any other method.
fn lower_gen_marker(
    receiver: &Expr,
    name: &str,
    args: &[Expr],
    span: &Span,
    cx: &LowerCtx<'_>,
) -> Result<Option<HirExpr>, RavenError> {
    let unit = || make_expr(HirExprKind::Unit, Ty::Unit, span.clone());
    let lowered = match (name, &receiver.kind, args) {
        ("__gen_scope", ExprKind::Int(id), []) => {
            let open = cx.gen_loops.borrow().len();
            cx.gen_scopes.borrow_mut().insert(*id, open);
            unit()
        }
        // A scope cut into states is not recorded: every loop still open
        // here is inside it.
        ("__gen_close_to", ExprKind::Int(id), []) => {
            let open = cx.gen_scopes.borrow().get(id).copied().unwrap_or(0);
            let stmts = close_gen_loops(open, span, cx);
            if stmts.is_empty() {
                return Ok(Some(unit()));
            }
            let block = HirBlock {
                stmts,
                tail: None,
                ty: Ty::Unit,
                span: span.clone(),
            };
            make_expr(HirExprKind::Block(block), Ty::Unit, span.clone())
        }
        (
            "__gen_src",
            _,
            [Expr {
                kind: ExprKind::Int(id),
                ..
            }],
        ) => {
            if makes_generator(receiver, cx) {
                cx.gen_made.borrow_mut().insert(*id);
            }
            lower_expr(receiver, &Ty::Error, cx)?
        }
        (
            "__gen_close",
            _,
            [Expr {
                kind: ExprKind::Int(id),
                ..
            }],
        ) => {
            if !cx.gen_made.borrow().contains(id) {
                return Ok(Some(unit()));
            }
            close_call(lower_expr(receiver, &Ty::Error, cx)?, span)
        }
        _ => return Ok(None),
    };
    Ok(Some(lowered))
}

fn close_call(it: HirExpr, span: &Span) -> HirExpr {
    make_expr(
        HirExprKind::MethodCall {
            receiver: Box::new(it),
            name: "close".into(),
            args: Vec::new(),
        },
        Ty::Unit,
        span.clone(),
    )
}

/// The calls that close the generators of the loops entered after the first
/// `open`, innermost first.
pub(super) fn close_gen_loops(open: usize, span: &Span, cx: &LowerCtx<'_>) -> Vec<HirStmt> {
    cx.gen_loops
        .borrow()
        .iter()
        .skip(open)
        .rev()
        .map(|(name, ty)| HirStmt {
            kind: HirStmtKind::Expr(close_call(ident_expr(name, ty.clone(), span.clone()), span)),
            span: span.clone(),
        })
        .collect()
}

/// The `return` or panic of a failing `?`, after closing the loops it leaves.
fn after_closing(ret: HirExpr, span: &Span, cx: &LowerCtx<'_>) -> HirExpr {
    let stmts = close_gen_loops(0, span, cx);
    if stmts.is_empty() {
        return ret;
    }
    let ty = ret.ty.clone();
    let block = HirBlock {
        stmts,
        tail: Some(Box::new(ret)),
        ty: ty.clone(),
        span: span.clone(),
    };
    make_expr(HirExprKind::Block(block), ty, span.clone())
}

/// Lower a `for` loop whose source is an arbitrary iterator (any value
/// whose type implements `Iterator<T>`). The loop drives the iterator by
/// calling `next()` until it yields `None`:
///
/// ```text
/// {
///     let __it = <source>;
///     loop {
///         match __it.next() {
///             Some(<binding>) => { <body> },
///             None => break,
///         }
///     }
/// }
/// ```
///
/// The `next` call is an ordinary method call, so monomorphization
/// resolves it to the concrete adapter's `next` symbol and the closures
/// captured by `map`/`filter`/... are dispatched statically. There is no
/// boxing and no per-stage allocation: a chained pipeline runs in a
/// single pass driven by this loop.
fn lower_iterator_for(
    pat: &crate::ast::Pattern,
    source: HirExpr,
    close: bool,
    body: &AstBlock,
    span: &Span,
    cx: &LowerCtx<'_>,
) -> HirExpr {
    // The element type recorded by the type checker at the pattern span.
    let element_ty = cx
        .typed
        .types
        .lookup(&pat.span)
        .cloned()
        .unwrap_or(Ty::Error);

    let it_name = cx.fresh("it");
    let it_ty = source.ty.clone();
    let it_let = let_stmt(&it_name, it_ty.clone(), source, span.clone());

    // __it.next() : Option<element_ty>
    let next_call = make_expr(
        HirExprKind::MethodCall {
            receiver: Box::new(ident_expr(&it_name, it_ty.clone(), span.clone())),
            name: "next".into(),
            args: Vec::new(),
        },
        Ty::Option(Box::new(element_ty.clone())),
        span.clone(),
    );

    // Some(<binding>) => { <body> }
    let bind_name = pattern_binding_name(pat).unwrap_or_else(|| cx.fresh("loopvar"));
    let some_pat = HirPattern {
        kind: HirPatternKind::Constructor {
            name: Some("Some".into()),
            elements: vec![HirPattern {
                kind: HirPatternKind::Binding(bind_name),
                span: span.clone(),
            }],
        },
        span: span.clone(),
    };
    if close {
        let made = (it_name.clone(), it_ty.clone());
        cx.gen_loops.borrow_mut().push(made);
    }
    let body_block = lower_block_to_block(body, &Ty::Unit, cx).unwrap_or_else(|_| HirBlock {
        stmts: Vec::new(),
        tail: None,
        ty: Ty::Unit,
        span: span.clone(),
    });
    if close {
        cx.gen_loops.borrow_mut().pop();
    }
    let some_arm = HirArm {
        pattern: some_pat,
        guard: None,
        body: make_expr(HirExprKind::Block(body_block), Ty::Unit, span.clone()),
        span: span.clone(),
    };

    // None => break
    let none_pat = HirPattern {
        kind: HirPatternKind::Constructor {
            name: Some("None".into()),
            elements: Vec::new(),
        },
        span: span.clone(),
    };
    let none_arm = HirArm {
        pattern: none_pat,
        guard: None,
        body: make_expr(HirExprKind::Break(None), Ty::Error, span.clone()),
        span: span.clone(),
    };

    let match_expr = make_expr(
        HirExprKind::Match {
            scrutinee: Box::new(next_call),
            arms: vec![some_arm, none_arm],
        },
        Ty::Unit,
        span.clone(),
    );
    let loop_block = HirBlock {
        stmts: vec![HirStmt {
            kind: HirStmtKind::Expr(match_expr),
            span: span.clone(),
        }],
        tail: None,
        ty: Ty::Unit,
        span: span.clone(),
    };
    let loop_expr = make_expr(HirExprKind::Loop(loop_block), Ty::Unit, span.clone());

    let (stmts, tail) = if close {
        let run = HirStmt {
            kind: HirStmtKind::Expr(loop_expr),
            span: span.clone(),
        };
        let it = ident_expr(&it_name, it_ty, span.clone());
        (vec![it_let, run], close_call(it, span))
    } else {
        (vec![it_let], loop_expr)
    };
    let block = HirBlock {
        stmts,
        tail: Some(Box::new(tail)),
        ty: Ty::Unit,
        span: span.clone(),
    };
    make_expr(HirExprKind::Block(block), Ty::Unit, span.clone())
}

/// What a counter loop binds each iteration: the counter itself, the list
/// element at the counter, or the character starting at the counter's byte
/// offset in a string (the counter then advances by that character's width).
#[derive(Clone, Copy)]
enum LoopElem<'a> {
    Counter,
    List(&'a str),
    Str(&'a str),
}

/// Build the counter-loop body shared by the range and list for-loop
/// forms. `start`/`end` are the already-lowered bounds, `inclusive`
/// selects `>` over `>=` for the break test, and `list_name` (when
/// `Some`) makes the per-iteration binding `__list[__i]` instead of the
/// raw counter `__i`. `element_ty` is the loop variable's type.
#[allow(clippy::too_many_arguments)]
fn lower_counter_for(
    pat: &crate::ast::Pattern,
    start: HirExpr,
    end: HirExpr,
    inclusive: bool,
    step: Option<HirExpr>,
    elem: LoopElem<'_>,
    element_ty: Ty,
    body: &AstBlock,
    span: &Span,
    cx: &LowerCtx<'_>,
) -> HirExpr {
    let i_name = cx.fresh("i");
    let end_name = cx.fresh("end");
    let stop_name = cx.fresh("stop");
    let int = |n: i64| make_expr(HirExprKind::Int(n), Ty::Int, span.clone());
    let var = |name: &str, ty: Ty| ident_expr(name, ty, span.clone());
    let bin = |op: HirBinaryOp, l: HirExpr, r: HirExpr, ty: Ty| {
        make_expr(
            HirExprKind::Binary {
                op,
                lhs: Box::new(l),
                rhs: Box::new(r),
            },
            ty,
            span.clone(),
        )
    };
    let stmt = |e: HirExpr| HirStmt {
        kind: HirStmtKind::Expr(e),
        span: span.clone(),
    };
    let if_then = |cond: HirExpr, then: Vec<HirStmt>, otherwise: Option<HirBlock>| {
        make_expr(
            HirExprKind::If {
                cond: Box::new(cond),
                then_block: HirBlock {
                    stmts: then,
                    tail: None,
                    ty: Ty::Unit,
                    span: span.clone(),
                },
                else_block: otherwise,
            },
            Ty::Unit,
            span.clone(),
        )
    };
    let brk = || stmt(make_expr(HirExprKind::Break(None), Ty::Error, span.clone()));

    // A literal negative step counts down.
    let down = matches!(&step, Some(HirExpr { kind: HirExprKind::Int(n), .. }) if *n < 0)
        || matches!(&step, Some(HirExpr {
            kind: HirExprKind::Unary { operand, .. },
            ..
        }) if matches!(operand.kind, HirExprKind::Int(n) if n > 0));
    let mut setup = vec![
        let_stmt(&i_name, Ty::Int, start, span.clone()),
        let_stmt(&end_name, Ty::Int, end, span.clone()),
    ];
    let mut runtime_step: Option<String> = None;
    let step_expr = match step {
        None => int(1),
        Some(
            e @ HirExpr {
                kind: HirExprKind::Int(n),
                ..
            },
        ) if n != 0 => e,
        Some(e) if down => e,
        Some(e) => {
            // A step known only at run time picks its direction then, and a
            // zero step is an error rather than a loop that never ends.
            let step_name = cx.fresh("step");
            setup.push(let_stmt(&step_name, Ty::Int, e, span.clone()));
            let panic = make_expr(
                HirExprKind::Call {
                    callee: Box::new(make_expr(
                        HirExprKind::FnRef("__panic".into()),
                        Ty::Function {
                            params: vec![Ty::Str],
                            ret: Box::new(Ty::Unit),
                        },
                        span.clone(),
                    )),
                    args: vec![make_expr(
                        HirExprKind::Str("range step must not be zero".into()),
                        Ty::Str,
                        span.clone(),
                    )],
                    type_args: Vec::new(),
                },
                Ty::Unit,
                span.clone(),
            );
            setup.push(stmt(if_then(
                bin(HirBinaryOp::Eq, var(&step_name, Ty::Int), int(0), Ty::Bool),
                vec![stmt(panic)],
                None,
            )));
            runtime_step = Some(step_name.clone());
            var(&step_name, Ty::Int)
        }
    };
    // A step other than ±1 can carry the counter past the integer limit;
    // check before stepping rather than wrapping into an endless loop.
    let unit_step = matches!(&step_expr.kind, HirExprKind::Int(1) | HirExprKind::Int(-1))
        || (down
            && matches!(&step_expr.kind, HirExprKind::Unary { operand, .. }
                if matches!(operand.kind, HirExprKind::Int(1))));
    let wrap_check = !unit_step;
    if inclusive || wrap_check {
        setup.push(let_stmt(
            &stop_name,
            Ty::Bool,
            make_expr(HirExprKind::Bool(false), Ty::Bool, span.clone()),
            span.clone(),
        ));
    }

    // Stop once the counter passes `end` (or reaches it, for `..`).
    let past = match (inclusive, down) {
        (false, false) => HirBinaryOp::Ge,
        (false, true) => HirBinaryOp::Le,
        (true, false) => HirBinaryOp::Gt,
        (true, true) => HirBinaryOp::Lt,
    };
    let mut cond = bin(
        past,
        var(&i_name, Ty::Int),
        var(&end_name, Ty::Int),
        Ty::Bool,
    );
    if let Some(step_name) = &runtime_step {
        let back = if inclusive {
            HirBinaryOp::Lt
        } else {
            HirBinaryOp::Le
        };
        let up = bin(
            HirBinaryOp::And,
            bin(HirBinaryOp::Gt, var(step_name, Ty::Int), int(0), Ty::Bool),
            cond,
            Ty::Bool,
        );
        let down_past = bin(
            HirBinaryOp::And,
            bin(HirBinaryOp::Lt, var(step_name, Ty::Int), int(0), Ty::Bool),
            bin(
                back,
                var(&i_name, Ty::Int),
                var(&end_name, Ty::Int),
                Ty::Bool,
            ),
            Ty::Bool,
        );
        cond = bin(HirBinaryOp::Or, up, down_past, Ty::Bool);
    }
    if inclusive || wrap_check {
        cond = bin(HirBinaryOp::Or, var(&stop_name, Ty::Bool), cond, Ty::Bool);
    }
    let break_guard = if_then(cond, vec![brk()], None);

    // Advance before the body so `continue` still steps. An inclusive range
    // stops at `end` instead of stepping past it, which could overflow.
    let overflow = wrap_check.then(|| {
        let s = || step_expr.clone();
        let up = bin(
            HirBinaryOp::And,
            bin(HirBinaryOp::Gt, s(), int(0), Ty::Bool),
            bin(
                HirBinaryOp::Gt,
                var(&i_name, Ty::Int),
                bin(HirBinaryOp::Sub, int(i64::MAX), s(), Ty::Int),
                Ty::Bool,
            ),
            Ty::Bool,
        );
        let down_wrap = bin(
            HirBinaryOp::And,
            bin(HirBinaryOp::Lt, s(), int(0), Ty::Bool),
            bin(
                HirBinaryOp::Lt,
                var(&i_name, Ty::Int),
                bin(HirBinaryOp::Sub, int(i64::MIN), s(), Ty::Int),
                Ty::Bool,
            ),
            Ty::Bool,
        );
        bin(HirBinaryOp::Or, up, down_wrap, Ty::Bool)
    });
    // A string loop reads the character once into `__ch` and steps by its
    // byte length.
    let str_char = match elem {
        LoopElem::Str(s_name) => {
            let ch_name = cx.fresh("ch");
            let char_at = make_expr(
                HirExprKind::Call {
                    callee: Box::new(make_expr(
                        HirExprKind::FnRef("raven_str_char_at".into()),
                        Ty::Function {
                            params: vec![Ty::Str, Ty::Int],
                            ret: Box::new(Ty::Str),
                        },
                        span.clone(),
                    )),
                    args: vec![var(s_name, Ty::Str), var(&i_name, Ty::Int)],
                    type_args: Vec::new(),
                },
                Ty::Str,
                span.clone(),
            );
            Some((
                ch_name.clone(),
                let_stmt(&ch_name, Ty::Str, char_at, span.clone()),
            ))
        }
        _ => None,
    };
    let step_expr = match &str_char {
        Some((ch_name, _)) => make_expr(
            HirExprKind::Call {
                callee: Box::new(make_expr(
                    HirExprKind::Ident("__str_len".into()),
                    Ty::Error,
                    span.clone(),
                )),
                args: vec![var(ch_name, Ty::Str)],
                type_args: Vec::new(),
            },
            Ty::Int,
            span.clone(),
        ),
        None => step_expr,
    };
    let inc = assign_stmt(
        HirAssignTarget::Ident {
            name: i_name.clone(),
            span: span.clone(),
        },
        bin(HirBinaryOp::Add, var(&i_name, Ty::Int), step_expr, Ty::Int),
        span.clone(),
    );
    let set_stop_now = || {
        assign_stmt(
            HirAssignTarget::Ident {
                name: stop_name.clone(),
                span: span.clone(),
            },
            make_expr(HirExprKind::Bool(true), Ty::Bool, span.clone()),
            span.clone(),
        )
    };
    let inc = match overflow {
        Some(cond) => stmt(if_then(
            cond,
            vec![set_stop_now()],
            Some(block_of_stmt(inc, span)),
        )),
        None => inc,
    };
    let advance = if inclusive {
        let at_end = bin(
            HirBinaryOp::Eq,
            var(&i_name, Ty::Int),
            var(&end_name, Ty::Int),
            Ty::Bool,
        );
        let set_stop = assign_stmt(
            HirAssignTarget::Ident {
                name: stop_name.clone(),
                span: span.clone(),
            },
            make_expr(HirExprKind::Bool(true), Ty::Bool, span.clone()),
            span.clone(),
        );
        stmt(if_then(
            at_end,
            vec![set_stop],
            Some(block_of_stmt(inc, span)),
        ))
    } else {
        inc
    };

    // The per-iteration element: `__list[__i]` for a list, else `__i`.
    let element_init = match elem {
        LoopElem::List(name) => make_expr(
            HirExprKind::Index {
                receiver: Box::new(ident_expr(
                    name,
                    Ty::List(Box::new(element_ty.clone())),
                    span.clone(),
                )),
                index: Box::new(ident_expr(&i_name, Ty::Int, span.clone())),
            },
            element_ty.clone(),
            span.clone(),
        ),
        LoopElem::Str(_) => {
            let ch = &str_char
                .as_ref()
                .expect("a string loop reads its character")
                .0;
            ident_expr(ch, Ty::Str, span.clone())
        }
        LoopElem::Counter => ident_expr(&i_name, element_ty.clone(), span.clone()),
    };

    // The user body becomes the trailing statements of the loop body.
    let body_block = lower_block_to_block(body, &Ty::Unit, cx).unwrap_or_else(|_| HirBlock {
        stmts: Vec::new(),
        tail: None,
        ty: Ty::Unit,
        span: span.clone(),
    });
    let body_expr = make_expr(HirExprKind::Block(body_block), Ty::Unit, span.clone());

    // Bind the loop element to the pattern. `for x in ...` binds a single name
    // directly. A destructuring pattern (`for Point { x, y } in ...`) cannot
    // lower to a plain `let`, since Raven has no pattern `let`: bind a
    // temporary and `match` it so the pattern's variables come into scope for
    // the body. A refutable pattern gets a wildcard arm that skips an element
    // that does not match.
    // Dispatch on the lowered pattern, not the surface syntax: an identifier
    // like `None` is a nullary constructor, not a binding, and must take the
    // match path so `for None in xs` filters instead of rebinding.
    let simple_let = |name: &str, ty: Ty, init: HirExpr, body: HirExpr| {
        vec![
            let_stmt(name, ty, init, span.clone()),
            HirStmt {
                kind: HirStmtKind::Expr(body),
                span: span.clone(),
            },
        ]
    };
    let lowered_pat = lower_pattern(pat, cx).map(|mut p| {
        reclassify_unit_variant(&mut p, &element_ty, cx);
        p
    });
    let bind_and_body: Vec<HirStmt> = match lowered_pat {
        Ok(hir_pat) => {
            if let HirPatternKind::Binding(name) = &hir_pat.kind {
                let name = name.clone();
                simple_let(&name, element_ty, element_init, body_expr)
            } else if matches!(hir_pat.kind, HirPatternKind::Wildcard) {
                simple_let(&cx.fresh("loopvar"), element_ty, element_init, body_expr)
            } else {
                let refutable = hir_pattern_is_refutable(&hir_pat);
                let loopvar = cx.fresh("loopvar");
                let bind_let = let_stmt(&loopvar, element_ty.clone(), element_init, span.clone());
                let scrutinee = ident_expr(&loopvar, element_ty, span.clone());
                let mut arms = vec![HirArm {
                    pattern: hir_pat,
                    guard: None,
                    body: body_expr,
                    span: span.clone(),
                }];
                if refutable {
                    arms.push(HirArm {
                        pattern: HirPattern {
                            kind: HirPatternKind::Wildcard,
                            span: span.clone(),
                        },
                        guard: None,
                        body: make_expr(
                            HirExprKind::Block(HirBlock {
                                stmts: Vec::new(),
                                tail: None,
                                ty: Ty::Unit,
                                span: span.clone(),
                            }),
                            Ty::Unit,
                            span.clone(),
                        ),
                        span: span.clone(),
                    });
                }
                let match_expr = make_expr(
                    HirExprKind::Match {
                        scrutinee: Box::new(scrutinee),
                        arms,
                    },
                    Ty::Unit,
                    span.clone(),
                );
                vec![
                    bind_let,
                    HirStmt {
                        kind: HirStmtKind::Expr(match_expr),
                        span: span.clone(),
                    },
                ]
            }
        }
        // A pattern that did not lower: evaluate the element into a throwaway
        // and run the body, so the loop still iterates.
        Err(_) => simple_let(&cx.fresh("loopvar"), element_ty, element_init, body_expr),
    };

    let mut loop_stmts = vec![stmt(break_guard)];
    loop_stmts.extend(str_char.map(|(_, read)| read));
    let mut bind_and_body = bind_and_body.into_iter();
    loop_stmts.extend(bind_and_body.next());
    loop_stmts.push(advance);
    loop_stmts.extend(bind_and_body);
    let loop_block = HirBlock {
        stmts: loop_stmts,
        tail: None,
        ty: Ty::Unit,
        span: span.clone(),
    };
    let loop_expr = make_expr(HirExprKind::Loop(loop_block), Ty::Unit, span.clone());

    let block = HirBlock {
        // `i_let` (the start bound) before `end_let` so a `start..end` range
        // evaluates its bounds left to right, matching source order.
        stmts: setup,
        tail: Some(Box::new(loop_expr)),
        ty: Ty::Unit,
        span: span.clone(),
    };
    make_expr(HirExprKind::Block(block), Ty::Unit, span.clone())
}

/// Wrap a single statement in a block whose value is `Unit`. Used for the
/// `if`/`else` arms of the for-loop counter advance.
fn block_of_stmt(stmt: HirStmt, span: &Span) -> HirBlock {
    HirBlock {
        stmts: vec![stmt],
        tail: None,
        ty: Ty::Unit,
        span: span.clone(),
    }
}

/// Extract the single binding name from a `for` loop pattern, when the
/// pattern is a plain binding (`for x in ...`). Returns `None` for
/// wildcard or richer patterns so the caller can synthesize a fresh
/// loop-variable name instead.
fn pattern_binding_name(pat: &crate::ast::Pattern) -> Option<String> {
    use crate::ast::PatternKind;
    match &pat.kind {
        PatternKind::Ident(name) => Some(name.clone()),
        _ => None,
    }
}

/// Whether a pattern can fail to match a value of its scrutinee type, so a
/// `for` loop desugared to a `match` needs a wildcard arm to skip an element
/// that does not match. A binding or wildcard always matches; an enum
/// constructor, a literal, or a range can fail; a struct is refutable only when
/// one of its field patterns is. The check recurses so a nested refutable
/// pattern is not missed.
fn hir_pattern_is_refutable(pat: &HirPattern) -> bool {
    match &pat.kind {
        HirPatternKind::Wildcard | HirPatternKind::Binding(_) => false,
        HirPatternKind::Literal(_) | HirPatternKind::Range { .. } => true,
        HirPatternKind::Constructor { .. }
        | HirPatternKind::List { .. }
        | HirPatternKind::Class { .. } => true,
        HirPatternKind::As { pattern, .. } => hir_pattern_is_refutable(pattern),
        HirPatternKind::Or(alts) => alts.iter().all(hir_pattern_is_refutable),
        HirPatternKind::Struct { fields, .. } => fields
            .iter()
            .any(|f| f.pattern.as_ref().is_some_and(hir_pattern_is_refutable)),
    }
}

/// Lower a compound assignment `target op= value` into a flat
/// assignment of `target = target op value`. For non-identifier targets
/// we first evaluate the LHS components into fresh locals so they are
/// not evaluated twice.
pub(crate) fn lower_compound_assign(
    target: &Expr,
    op: HirBinaryOp,
    value: &Expr,
    span: &Span,
    cx: &LowerCtx<'_>,
) -> Result<Vec<HirStmt>, RavenError> {
    let method = cx.typed.types.compound_method(span);
    let target_ty = cx.ty_at(&target.span);
    let value_lowered = lower_expr(value, &target_ty, cx)?;
    match &target.kind {
        // A plain identifier, or `self` as a bare target. Both bind by a
        // name string (`self` uses the fixed `self` key). `x op= v`
        // becomes `x = x op v` with the load reading the same name.
        ExprKind::Ident { .. } | ExprKind::SelfLower => {
            let name = match &target.kind {
                ExprKind::Ident { name, .. } => name.clone(),
                _ => "self".to_string(),
            };
            // A module-level `let` reads and writes through its global symbol,
            // not a local slot. `g += v` must load with `GlobalGet` and store
            // to a `Global` target the same way a plain read and write do;
            // otherwise the load resolved to a missing local and came back as
            // a Unit value.
            let (load, store) = match module_global_name(&target.span, cx) {
                Some(global) => (
                    global_read(global.clone(), &target.span, target_ty.clone(), cx),
                    HirAssignTarget::Global { name: global },
                ),
                None => (
                    make_expr(
                        target_kind_for_name(&target.kind, &name),
                        target_ty.clone(),
                        target.span.clone(),
                    ),
                    HirAssignTarget::Ident {
                        name,
                        span: target.span.clone(),
                    },
                ),
            };
            let combined = make_expr(
                combine_compound(op, method, load, value_lowered),
                target_ty,
                span.clone(),
            );
            let mut out = vec![assign_stmt(store, combined, span.clone())];
            out.extend(global_set_flag(&target.span, cx));
            Ok(out)
        }
        ExprKind::Field { receiver, name } => {
            // obj.field op= v  ->  let __recv = obj; __recv.field = __recv.field op v
            let recv_ty = cx.ty_at(&receiver.span);
            let recv_lowered = lower_expr(receiver, &Ty::Error, cx)?;
            let recv_name = cx.fresh("recv");
            let let_recv = let_stmt(
                &recv_name,
                recv_ty.clone(),
                recv_lowered,
                receiver.span.clone(),
            );
            let recv_ref = ident_expr(&recv_name, recv_ty.clone(), receiver.span.clone());
            let recv_ref_for_load = ident_expr(&recv_name, recv_ty, receiver.span.clone());
            let load = make_expr(
                HirExprKind::Field {
                    receiver: Box::new(recv_ref_for_load),
                    name: name.clone(),
                },
                target_ty.clone(),
                target.span.clone(),
            );
            let combined = make_expr(
                combine_compound(op, method, load, value_lowered),
                target_ty,
                span.clone(),
            );
            let assign = assign_stmt(
                HirAssignTarget::Field {
                    recv: recv_ref,
                    name: name.clone(),
                },
                combined,
                span.clone(),
            );
            Ok(vec![let_recv, assign])
        }
        ExprKind::Index { receiver, index } => {
            // arr[i] op= v  ->  let __arr = arr; let __idx = i; __arr[__idx] = __arr[__idx] op v
            let recv_ty = cx.ty_at(&receiver.span);
            let idx_ty = cx.ty_at(&index.span);
            let recv_lowered = lower_expr(receiver, &Ty::Error, cx)?;
            let idx_lowered = lower_expr(index, &Ty::Int, cx)?;
            let recv_name = cx.fresh("recv");
            let idx_name = cx.fresh("idx");
            let let_recv = let_stmt(
                &recv_name,
                recv_ty.clone(),
                recv_lowered,
                receiver.span.clone(),
            );
            let let_idx = let_stmt(&idx_name, idx_ty.clone(), idx_lowered, index.span.clone());
            let recv_ref = ident_expr(&recv_name, recv_ty.clone(), receiver.span.clone());
            let idx_ref = ident_expr(&idx_name, idx_ty.clone(), index.span.clone());
            let recv_ref_load = ident_expr(&recv_name, recv_ty.clone(), receiver.span.clone());
            let idx_ref_load = ident_expr(&idx_name, idx_ty, index.span.clone());
            let load = make_expr(
                HirExprKind::Index {
                    receiver: Box::new(recv_ref_load),
                    index: Box::new(idx_ref_load),
                },
                target_ty.clone(),
                target.span.clone(),
            );
            let combined = make_expr(
                combine_compound(op, method, load, value_lowered),
                target_ty,
                span.clone(),
            );
            let assign = assign_stmt(
                HirAssignTarget::Index {
                    recv: recv_ref,
                    index: idx_ref,
                },
                combined,
                span.clone(),
            );
            Ok(vec![let_recv, let_idx, assign])
        }
        _ => Err(super::ty_error(
            "invalid left-hand side in compound assignment",
            &target.span,
        )),
    }
}

/// `load op value`, or `load.method(value)` when the operator calls the
/// target type's operator method.
fn combine_compound(
    op: HirBinaryOp,
    method: Option<&str>,
    load: HirExpr,
    value: HirExpr,
) -> HirExprKind {
    match method {
        Some(name) => HirExprKind::MethodCall {
            receiver: Box::new(load),
            name: name.to_string(),
            args: vec![value],
        },
        None => HirExprKind::Binary {
            op,
            lhs: Box::new(load),
            rhs: Box::new(value),
        },
    }
}

/// Build the HIR load kind for a name-rooted compound-assignment target.
/// A `self` receiver loads through `SelfValue` so MIR resolves the fixed
/// `self` local; any other name loads as a plain identifier reference.
fn target_kind_for_name(kind: &ExprKind, name: &str) -> HirExprKind {
    match kind {
        ExprKind::SelfLower => HirExprKind::SelfValue,
        _ => HirExprKind::Ident(name.to_string()),
    }
}

/// Convenience used by `lower_stmt::lower_assign_plain` to build a HIR
/// statement.
pub(crate) fn build_plain_assign(target: HirAssignTarget, value: HirExpr, span: Span) -> HirStmt {
    assign_stmt(target, value, span)
}

/// Lower a target expression for a plain `=` assignment to a
/// `HirAssignTarget`.
pub(crate) fn lower_assign_target(
    expr: &Expr,
    cx: &LowerCtx<'_>,
) -> Result<HirAssignTarget, RavenError> {
    match &expr.kind {
        ExprKind::Ident { name, .. } => {
            // Assigning to a mutable module-level `let` writes its global
            // data slot rather than a local.
            if let Some(global) = module_global_name(&expr.span, cx) {
                return Ok(HirAssignTarget::Global { name: global });
            }
            Ok(HirAssignTarget::Ident {
                name: name.clone(),
                span: expr.span.clone(),
            })
        }
        // `self` as a bare target is the method receiver local; it binds
        // by the fixed name `self`, the same key MIR lowering uses to
        // look it up. Reassigning the receiver itself is rare but valid.
        ExprKind::SelfLower => Ok(HirAssignTarget::Ident {
            name: "self".to_string(),
            span: expr.span.clone(),
        }),
        ExprKind::Field { receiver, name } => {
            let r = lower_expr(receiver, &Ty::Error, cx)?;
            Ok(HirAssignTarget::Field {
                recv: r,
                name: name.clone(),
            })
        }
        ExprKind::Index { receiver, index } => {
            let r = lower_expr(receiver, &Ty::Error, cx)?;
            let i = lower_expr(index, &Ty::Int, cx)?;
            Ok(HirAssignTarget::Index { recv: r, index: i })
        }
        _ => Err(super::ty_error("invalid assignment target", &expr.span)),
    }
}

/// True when a call's callee is the built-in `print`: a bare identifier
/// of that name that the resolver left unbound (so it reaches the
/// compiler's print intrinsic rather than an imported `std/io`
/// function). The built-in form accepts any `ToString` value; an
/// imported `print` keeps its own String-typed signature.
fn is_builtin_print(callee: &Expr, cx: &LowerCtx<'_>) -> bool {
    let ExprKind::Ident { name, .. } = &callee.kind else {
        return false;
    };
    name == "print" && cx.fn_name_at(&callee.span).is_none()
}

/// Whether a method call's receiver is a bare type reference, marking the
/// call as an associated function call (`Type.func(args)`). Mirrors the
/// type checker's `type_ref_receiver`: an `Ident` bound to a struct or
/// enum declaration, or an unbound built-in type name.
fn is_type_ref_receiver(receiver: &Expr, cx: &LowerCtx<'_>) -> bool {
    use crate::resolve::Binding;
    let ExprKind::Ident { name, .. } = &receiver.kind else {
        return false;
    };
    match cx.resolved.binding(&receiver.span) {
        // A generic parameter or `Self` names a type too: `T.from_json(j)` in
        // a generic function is an associated call on whatever `T` becomes,
        // not a method call on a value named `T`.
        Some(Binding::Struct(_))
        | Some(Binding::Enum(_))
        | Some(Binding::GenericParam { .. })
        | Some(Binding::SelfType) => true,
        Some(_) => false,
        None => matches!(
            name.as_str(),
            "int"
                | "float"
                | "bool"
                | "str"
                | "char"
                | "list"
                | "dict"
                | "set"
                | "Int"
                | "Float"
                | "Bool"
                | "String"
                | "Char"
                | "Unit"
                | "Array"
                | "List"
                | "Vec"
        ),
    }
}

/// Rewrite a bare-identifier match pattern into a unit-variant
/// constructor when the scrutinee is a user enum that declares a unit
/// variant by that name. The resolver binds every bare pattern ident as
/// a fresh binding; only the scrutinee type (known here) disambiguates a
/// nullary variant from a binding. The type checker performs the same
/// reconciliation, so this keeps HIR and tycheck in step.
///
/// Nested patterns are walked with their own sub-scrutinee types, so
/// `Some(None)`, `Wrap(Color.Red)` and `(Color.Red, n)` match the variant
/// instead of binding a fresh name.
fn reclassify_unit_variant(pat: &mut HirPattern, scrut_ty: &Ty, cx: &LowerCtx<'_>) {
    use crate::tycheck::env::VariantPayloadSig;
    use crate::tycheck::infer::substitute;
    use std::collections::HashMap;

    let scrut_ty = scrut_ty.strip_self();
    let pat_name = match &pat.kind {
        HirPatternKind::Constructor { name: Some(n), .. }
        | HirPatternKind::Struct { name: n, .. } => Some(n.clone()),
        _ => None,
    };
    let sub = pat_name
        .as_deref()
        .and_then(|n| crate::tycheck::pattern::subclass_named(n, scrut_ty, cx.env));
    if matches!(scrut_ty, Ty::Dyn { .. }) || sub.is_some() {
        let class = sub.or_else(|| {
            let n = pat_name.as_deref()?;
            cx.env
                .structs
                .iter()
                .find(|(_, s)| s.name == *n && s.generics.is_empty())
                .map(|(id, s)| Ty::Struct {
                    id: *id,
                    name: s.name.clone(),
                    args: Vec::new(),
                })
        });
        if let Some(ty) = class {
            let targets = match &ty {
                Ty::Struct { id, .. } => cx
                    .env
                    .class_and_subclasses(*id)
                    .into_iter()
                    .map(|c| Ty::Struct {
                        id: c,
                        name: cx.env.structs[&c].name.clone(),
                        args: Vec::new(),
                    })
                    .collect(),
                _ => vec![ty.clone()],
            };
            let mut inner = HirPattern {
                kind: std::mem::replace(&mut pat.kind, HirPatternKind::Wildcard),
                span: pat.span.clone(),
            };
            reclassify_unit_variant(&mut inner, &ty, cx);
            pat.kind = HirPatternKind::Class {
                ty,
                pattern: Box::new(inner),
                targets,
            };
            return;
        }
    }
    match &mut pat.kind {
        HirPatternKind::As { pattern, .. } => reclassify_unit_variant(pattern, scrut_ty, cx),
        HirPatternKind::Binding(name) => {
            let is_ctor = match scrut_ty {
                Ty::Option(_) => name == "None",
                Ty::Enum { id, .. } => cx.env.enums.get(id).is_some_and(|decl| {
                    decl.variants
                        .iter()
                        .any(|v| v.name == *name && matches!(v.payload, VariantPayloadSig::Unit))
                }),
                _ => false,
            };
            if is_ctor {
                pat.kind = HirPatternKind::Constructor {
                    name: Some(name.clone()),
                    elements: Vec::new(),
                };
            }
        }
        HirPatternKind::Constructor { name, elements } => {
            let sub_tys: Vec<Ty> = match (name.as_deref(), scrut_ty) {
                (Some("Some"), Ty::Option(t)) | (Some("Ok"), Ty::Result(t, _)) => {
                    vec![(**t).clone()]
                }
                (Some("Err"), Ty::Result(_, e)) => vec![(**e).clone()],
                (Some(variant), Ty::Enum { id, args, .. }) => {
                    let Some(decl) = cx.env.enums.get(id) else {
                        return;
                    };
                    let subst: HashMap<_, _> = decl
                        .generics
                        .iter()
                        .zip(args.iter())
                        .map(|(p, a)| (p.id.clone(), a.clone()))
                        .collect();
                    match decl.variant(variant).map(|(_, v)| &v.payload) {
                        Some(VariantPayloadSig::Tuple(tys)) => {
                            tys.iter().map(|t| substitute(t, &subst)).collect()
                        }
                        _ => return,
                    }
                }
                (None, Ty::Struct { args, .. }) => args.clone(),
                (Some(_), Ty::Struct { id, args, .. }) => {
                    let Some(decl) = cx.env.structs.get(id) else {
                        return;
                    };
                    let subst: HashMap<_, _> = decl
                        .generics
                        .iter()
                        .zip(args.iter())
                        .map(|(p, a)| (p.id.clone(), a.clone()))
                        .collect();
                    decl.fields
                        .iter()
                        .map(|f| substitute(&f.ty, &subst))
                        .collect()
                }
                _ => return,
            };
            for (elem, ty) in elements.iter_mut().zip(sub_tys.iter()) {
                reclassify_unit_variant(elem, ty, cx);
            }
        }
        HirPatternKind::Struct { name, fields } => {
            let field_tys: Vec<(String, Ty)> = match scrut_ty {
                Ty::Struct { id, args, .. } => {
                    let Some(decl) = cx.env.structs.get(id) else {
                        return;
                    };
                    let subst: HashMap<_, _> = decl
                        .generics
                        .iter()
                        .zip(args.iter())
                        .map(|(p, a)| (p.id.clone(), a.clone()))
                        .collect();
                    decl.fields
                        .iter()
                        .map(|f| (f.name.clone(), substitute(&f.ty, &subst)))
                        .collect()
                }
                Ty::Enum { id, args, .. } => {
                    let Some(decl) = cx.env.enums.get(id) else {
                        return;
                    };
                    let subst: HashMap<_, _> = decl
                        .generics
                        .iter()
                        .zip(args.iter())
                        .map(|(p, a)| (p.id.clone(), a.clone()))
                        .collect();
                    match decl.variant(name).map(|(_, v)| &v.payload) {
                        Some(VariantPayloadSig::Struct(fs)) => fs
                            .iter()
                            .map(|f| (f.name.clone(), substitute(&f.ty, &subst)))
                            .collect(),
                        _ => return,
                    }
                }
                _ => return,
            };
            for field in fields.iter_mut() {
                let Some(sub) = field.pattern.as_mut() else {
                    continue;
                };
                if let Some((_, ty)) = field_tys.iter().find(|(n, _)| *n == field.name) {
                    reclassify_unit_variant(sub, ty, cx);
                }
            }
        }
        HirPatternKind::Or(alts) => {
            for a in alts {
                reclassify_unit_variant(a, scrut_ty, cx);
            }
        }
        HirPatternKind::List { prefix, suffix, .. } => {
            if let Ty::List(elem) = scrut_ty {
                for p in prefix.iter_mut().chain(suffix.iter_mut()) {
                    reclassify_unit_variant(p, elem, cx);
                }
            }
        }
        _ => {}
    }
}

/// If `receiver` is a bare enum name and `name` is one of its variants,
/// return that variant's index in declaration order. Returns `None` for
/// any other receiver (an ordinary struct field access, for example), so
/// the caller leaves that path untouched.
fn enum_variant_index(receiver: &Expr, name: &str, cx: &LowerCtx<'_>) -> Option<usize> {
    use crate::resolve::Binding;
    let ExprKind::Ident { .. } = &receiver.kind else {
        return None;
    };
    let Some(Binding::Enum(id)) = cx.resolved.binding(&receiver.span) else {
        return None;
    };
    let sig = cx.env.enums.get(&id)?;
    sig.variant(name).map(|(idx, _)| idx)
}

/// When the identifier at `span` resolves to a module-level `const` whose
/// initializer folds to a constant, return that value as an `HirExprKind` to
/// inline at the use site. Returns `None` for any other binding. A `const` is
/// always inlined; a module-level `let` is a mutable global with storage,
/// handled by [`module_global_name`].
fn module_const_literal(span: &Span, cx: &LowerCtx<'_>) -> Option<HirExprKind> {
    use crate::ast::DeclKind;
    use crate::resolve::Binding;
    let decl_id = match cx.resolved.binding(span)? {
        Binding::Const(id) => id,
        _ => return None,
    };
    let decl = cx.resolved.file.items.get(decl_id.0)?;
    let DeclKind::Const(c) = &decl.kind else {
        return None;
    };
    literal_hir_kind(&c.value)
}

/// When the identifier at `span` resolves to a mutable module-level `let`
/// (a `Binding::Static`), return the global's mangled symbol name so the
/// reference can read its data slot. Returns `None` for any other binding.
fn module_global_name(span: &Span, cx: &LowerCtx<'_>) -> Option<String> {
    use crate::ast::DeclKind;
    use crate::resolve::Binding;
    let decl_id = match cx.resolved.binding(span)? {
        Binding::Static(id) => id,
        _ => return None,
    };
    let decl = cx.resolved.file.items.get(decl_id.0)?;
    let DeclKind::Let(l) = &decl.kind else {
        return None;
    };
    Some(global_symbol(&l.name))
}

/// A module `let` with no initializer, set by a later assignment: a script
/// variable or `let x: T`. Reading one before it is set is a runtime error.
/// Returns the global's name and the name of its "has been set" flag.
fn unset_global(span: &Span, cx: &LowerCtx<'_>) -> Option<(String, String)> {
    use crate::ast::DeclKind;
    use crate::resolve::Binding;
    let Binding::Static(id) = cx.resolved.binding(span)? else {
        return None;
    };
    match &cx.resolved.file.items.get(id.0)?.kind {
        DeclKind::Let(l) if l.init.is_none() => {
            Some((l.name.clone(), global_set_flag_name(&l.name)))
        }
        _ => None,
    }
}

/// The flag global that records whether the global `name` has been set.
pub(crate) fn global_set_flag_name(name: &str) -> String {
    format!("{name}.set")
}

/// Read a module global, checking first that an unset one has been set.
fn global_read(global: String, span: &Span, ty: Ty, cx: &LowerCtx<'_>) -> HirExpr {
    let load = make_expr(HirExprKind::GlobalGet(global), ty.clone(), span.clone());
    let Some((name, flag)) = unset_global(span, cx) else {
        return load;
    };
    let shown = name.rsplit('.').next().unwrap_or(&name);
    let unset = make_expr(
        HirExprKind::Unary {
            op: HirUnaryOp::Not,
            operand: Box::new(make_expr(
                HirExprKind::GlobalGet(global_symbol(&flag)),
                Ty::Bool,
                span.clone(),
            )),
        },
        Ty::Bool,
        span.clone(),
    );
    let panic = make_expr(
        HirExprKind::Call {
            callee: Box::new(make_expr(
                HirExprKind::FnRef("__panic".into()),
                Ty::Function {
                    params: vec![Ty::Str],
                    ret: Box::new(Ty::Unit),
                },
                span.clone(),
            )),
            args: vec![make_expr(
                HirExprKind::Str(format!("`{shown}` was read before it was set")),
                Ty::Str,
                span.clone(),
            )],
            type_args: Vec::new(),
        },
        Ty::Unit,
        span.clone(),
    );
    let check = make_expr(
        HirExprKind::If {
            cond: Box::new(unset),
            then_block: HirBlock {
                stmts: vec![HirStmt {
                    kind: HirStmtKind::Expr(panic),
                    span: span.clone(),
                }],
                tail: None,
                ty: Ty::Unit,
                span: span.clone(),
            },
            else_block: None,
        },
        Ty::Unit,
        span.clone(),
    );
    make_expr(
        HirExprKind::Block(HirBlock {
            stmts: vec![HirStmt {
                kind: HirStmtKind::Expr(check),
                span: span.clone(),
            }],
            tail: Some(Box::new(load)),
            ty: ty.clone(),
            span: span.clone(),
        }),
        ty,
        span.clone(),
    )
}

/// After an assignment to an unset-able global, mark it set.
pub(crate) fn global_set_flag(span: &Span, cx: &LowerCtx<'_>) -> Option<HirStmt> {
    let (_, flag) = unset_global(span, cx)?;
    Some(assign_stmt(
        HirAssignTarget::Global {
            name: global_symbol(&flag),
        },
        make_expr(HirExprKind::Bool(true), Ty::Bool, span.clone()),
        span.clone(),
    ))
}

/// The link-time symbol name of a module-level global named `name`. Prefixed
/// so it cannot collide with a function symbol.
pub(crate) fn global_symbol(name: &str) -> String {
    format!("__raven_global_{name}")
}

/// Whether `e` folds to a compile-time constant. Used to validate a
/// module-level `const`/`let` initializer (which is inlined at each use site)
/// before lowering, so a non-constant initializer is a clear error rather
/// than a code-generation failure.
pub(crate) fn const_fold_kind(e: &Expr) -> Option<HirExprKind> {
    literal_hir_kind(e)
}

/// Fold a constant expression to its literal `HirExprKind`, or `None` when
/// `e` is not a compile-time constant. Handles literals, parentheses, unary
/// `-`/`!`, and binary arithmetic, comparison, bitwise, and boolean operators
/// over folded operands, so a `const` initializer such as `2 + 3` or
/// `60 * 60` inlines to its value at each use site. An operation that would
/// overflow or divide by zero does not fold (returns `None`), leaving the
/// error to surface elsewhere rather than panicking the compiler.
fn literal_hir_kind(e: &Expr) -> Option<HirExprKind> {
    match &e.kind {
        ExprKind::Int(i) => Some(HirExprKind::Int(*i)),
        ExprKind::Float(f) => Some(HirExprKind::Float(*f)),
        ExprKind::Bool(b) => Some(HirExprKind::Bool(*b)),
        ExprKind::Char(c) => Some(HirExprKind::Char(*c)),
        ExprKind::Str(s) | ExprKind::BlockStr(s) => Some(HirExprKind::Str(s.clone())),
        ExprKind::Paren(inner) => literal_hir_kind(inner),
        ExprKind::Unary { op, operand } => {
            let v = literal_hir_kind(operand)?;
            match (op, v) {
                // `ineg` wraps at runtime, so `-i64::MIN` is `i64::MIN`, not an
                // overflow to reject.
                (UnaryOp::Neg, HirExprKind::Int(i)) => Some(HirExprKind::Int(i.wrapping_neg())),
                (UnaryOp::Neg, HirExprKind::Float(f)) => Some(HirExprKind::Float(-f)),
                (UnaryOp::Not, HirExprKind::Bool(b)) => Some(HirExprKind::Bool(!b)),
                (UnaryOp::BitNot, HirExprKind::Int(i)) => Some(HirExprKind::Int(!i)),
                _ => None,
            }
        }
        ExprKind::Binary { op, lhs, rhs } => {
            let l = literal_hir_kind(lhs)?;
            let r = literal_hir_kind(rhs)?;
            fold_binary(*op, l, r)
        }
        _ => None,
    }
}

/// Fold a binary operation over two already-folded literal operands. Integer
/// arithmetic matches the runtime: add/sub/mul wrap, shifts saturate, and only
/// a divide or modulo by zero (which traps at runtime) yields `None`.
/// An int against a float, compared exactly like codegen does. `None` when
/// the float is NaN.
fn cmp_int_float(i: i64, f: f64) -> Option<std::cmp::Ordering> {
    use std::cmp::Ordering;
    const LIMIT: f64 = 9223372036854775808.0;
    if f.is_nan() {
        return None;
    }
    if f >= LIMIT {
        return Some(Ordering::Less);
    }
    if f < -LIMIT {
        return Some(Ordering::Greater);
    }
    let whole = f.floor();
    Some(match i.cmp(&(whole as i64)) {
        Ordering::Equal if f > whole => Ordering::Less,
        o => o,
    })
}

/// Apply a comparison operator to an ordering; NaN (`None`) is unequal to
/// everything.
fn compare_ord(op: BinaryOp, o: Option<std::cmp::Ordering>) -> bool {
    use std::cmp::Ordering::*;
    match (op, o) {
        (BinaryOp::Ne, None) => true,
        (_, None) => false,
        (BinaryOp::Eq, Some(o)) => o == Equal,
        (BinaryOp::Ne, Some(o)) => o != Equal,
        (BinaryOp::Lt, Some(o)) => o == Less,
        (BinaryOp::Le, Some(o)) => o != Greater,
        (BinaryOp::Gt, Some(o)) => o == Greater,
        (_, Some(o)) => o != Less,
    }
}

fn fold_binary(op: BinaryOp, l: HirExprKind, r: HirExprKind) -> Option<HirExprKind> {
    use BinaryOp::*;
    use HirExprKind::{Bool, Float, Int};
    match (l, r) {
        (Int(a), Float(b)) if matches!(op, Eq | Ne | Lt | Le | Gt | Ge) => {
            Some(Bool(compare_ord(op, cmp_int_float(a, b))))
        }
        (Float(a), Int(b)) if matches!(op, Eq | Ne | Lt | Le | Gt | Ge) => Some(Bool(compare_ord(
            op,
            cmp_int_float(b, a).map(std::cmp::Ordering::reverse),
        ))),
        (Int(a), Float(b)) if !matches!(op, Pow) => fold_binary(op, Float(a as f64), Float(b)),
        (Float(a), Int(b)) if !matches!(op, Pow) => fold_binary(op, Float(a), Float(b as f64)),
        (Int(a), Int(b)) => match op {
            // Integer arithmetic wraps two's-complement at runtime (`iadd`,
            // `isub`, `imul`), so fold it the same way rather than rejecting an
            // overflow that a runtime expression evaluates fine.
            Add => Some(Int(a.wrapping_add(b))),
            Sub => Some(Int(a.wrapping_sub(b))),
            Mul => Some(Int(a.wrapping_mul(b))),
            // A zero divisor (and `i64::MIN div -1`) panics at runtime, so
            // leave those unfolded rather than inventing a value. `%` follows
            // the divisor's sign and `div` rounds toward negative infinity.
            Div if b != 0 => Some(Float(a as f64 / b as f64)),
            Div => None,
            FloorDiv => {
                let q = a.checked_div(b)?;
                Some(Int(if a % b != 0 && (a < 0) != (b < 0) {
                    q - 1
                } else {
                    q
                }))
            }
            Mod if b != 0 => {
                let r = a.wrapping_rem(b);
                Some(Int(if r != 0 && (r < 0) != (b < 0) {
                    r + b
                } else {
                    r
                }))
            }
            Mod => None,
            BitAnd => Some(Int(a & b)),
            BitOr => Some(Int(a | b)),
            BitXor => Some(Int(a ^ b)),
            // Shifts saturate at runtime, matching `emit_binop`: a left shift by
            // 64 or more clears every bit (0), and a right shift by 64 or more
            // collapses to the sign (a shift by 63). A negative count is a huge
            // unsigned amount, so it saturates the same way.
            Shl => {
                if (0..64).contains(&b) {
                    Some(Int(a.wrapping_shl(b as u32)))
                } else {
                    Some(Int(0))
                }
            }
            Shr => {
                let amount = if (0..63).contains(&b) { b as u32 } else { 63 };
                Some(Int(a >> amount))
            }
            Eq => Some(Bool(a == b)),
            Ne => Some(Bool(a != b)),
            Lt => Some(Bool(a < b)),
            Le => Some(Bool(a <= b)),
            Gt => Some(Bool(a > b)),
            Ge => Some(Bool(a >= b)),
            And | Or | In | NotIn | Is | IsNot | Pow => None,
        },
        (Float(a), Float(b)) => match op {
            Add => Some(Float(a + b)),
            Sub => Some(Float(a - b)),
            Mul => Some(Float(a * b)),
            Div => Some(Float(a / b)),
            Eq => Some(Bool(a == b)),
            Ne => Some(Bool(a != b)),
            Lt => Some(Bool(a < b)),
            Le => Some(Bool(a <= b)),
            Gt => Some(Bool(a > b)),
            Ge => Some(Bool(a >= b)),
            _ => None,
        },
        (Bool(a), Bool(b)) => match op {
            And => Some(Bool(a && b)),
            Or => Some(Bool(a || b)),
            Eq => Some(Bool(a == b)),
            Ne => Some(Bool(a != b)),
            _ => None,
        },
        _ => None,
    }
}

/// When `receiver.name` is a `module.func` call through a stdlib import
/// alias (`import std/fs` then `fs.write(...)`), return the namespaced
/// function symbol (`std.<module>.<func>`) the call should target. The type
/// checker has already verified the call against this function's signature.
fn module_qualified_fn(receiver: &Expr, name: &str, cx: &LowerCtx<'_>) -> Option<String> {
    use crate::resolve::Binding;
    let ExprKind::Ident { generics, .. } = &receiver.kind else {
        return None;
    };
    if !generics.is_empty() {
        return None;
    }
    let Some(Binding::ImportAlias(import_id)) = cx.resolved.binding(&receiver.span) else {
        return None;
    };
    let import = cx.resolved.map.imports.get(import_id.0)?;
    // The expander merged this module's functions under `mangled_prefix`, so an
    // alias call `alias.fn()` targets `<prefix>.fn`, for std, local, and
    // external sources alike.
    let prefix = import.mangled_prefix.as_ref()?;
    let mangled = format!(
        "{}{}{}",
        prefix,
        crate::resolve::stdlib::NAMESPACE_SEP,
        name
    );
    if cx.env.function_named(&mangled).is_some() {
        return Some(mangled);
    }
    // A C function declared in the module's `extern "C"` block keeps its own
    // name, so `math.sqrt(x)` calls `sqrt`.
    if import.externs.iter().any(|e| e == name) {
        return Some(name.to_string());
    }
    Some(mangled)
}

/// Wrap an interpolation part in a `to_string()` method call when its
/// type is neither a `String` nor one of the built-in scalars that have
/// a dedicated runtime rendering. The type checker has already verified
/// such a part implements `ToString`. A scalar or `String` part is left
/// as is so MIR keeps the allocation-light per-type conversion path.
fn to_string_if_needed(part: HirExpr) -> HirExpr {
    let scalar = matches!(
        part.ty.strip_self(),
        Ty::Str | Ty::Int | Ty::Bool | Ty::Float | Ty::Char | Ty::Error
    );
    if scalar {
        return part;
    }
    let span = part.span.clone();
    HirExpr {
        kind: HirExprKind::MethodCall {
            receiver: Box::new(part),
            name: "to_string".into(),
            args: Vec::new(),
        },
        ty: Ty::Str,
        span,
    }
}
