//! Lowering AST statements into one or more HIR statements.
//!
//! Most statements lower one to one. Compound assignment (`+=`, etc.)
//! expands to one or more statements, hence the `Vec<HirStmt>` return.

use crate::ast::{AssignOp, Stmt, StmtKind};
use crate::error::RavenError;
use crate::tycheck::Ty;

use crate::hir::expr::{HirBinaryOp, HirExpr, HirExprKind};
use crate::hir::stmt::{HirStmt, HirStmtKind};

use super::expr::{build_plain_assign, lower_assign_target, lower_compound_assign, lower_expr};
use super::LowerCtx;

/// Lower one statement into one or more HIR statements.
pub(crate) fn lower_stmt(stmt: &Stmt, cx: &LowerCtx<'_>) -> Result<Vec<HirStmt>, RavenError> {
    match &stmt.kind {
        StmtKind::LetElse { .. }
        | StmtKind::LetTuple { .. }
        | StmtKind::Assert { .. }
        | StmtKind::ChainAssign { .. }
        | StmtKind::Fun(_)
        | StmtKind::Yield(_)
        | StmtKind::With { .. }
        | StmtKind::Try { .. }
        | StmtKind::Raise(_)
        | StmtKind::Pass => {
            unreachable!("surface syntax is desugared after parsing")
        }
        StmtKind::Let {
            name,
            ty: _,
            init,
            mutable: _,
        } => {
            let lowered_init = match init {
                Some(init) => {
                    let init_ty = cx.ty_at(&init.span);
                    lower_expr(init, &init_ty, cx)?
                }
                None => zero_value(cx.ty_at(&stmt.span), &stmt.span)?,
            };
            let ty = lowered_init.ty.clone();
            Ok(vec![HirStmt {
                kind: HirStmtKind::Let {
                    name: name.clone(),
                    ty,
                    init: lowered_init,
                },
                span: stmt.span.clone(),
            }])
        }
        StmtKind::Return(value) => {
            let payload = match value {
                Some(v) => Some(Box::new(lower_expr(v, &Ty::Error, cx)?)),
                None => None,
            };
            let ret = |payload| HirStmt {
                kind: HirStmtKind::Expr(HirExpr {
                    kind: HirExprKind::Return(payload),
                    ty: Ty::Error,
                    span: stmt.span.clone(),
                }),
                span: stmt.span.clone(),
            };
            let closes = super::expr::close_gen_loops(0, &stmt.span, cx);
            if closes.is_empty() {
                return Ok(vec![ret(payload)]);
            }
            // The value is computed before the generators are closed.
            let mut out = Vec::new();
            let payload = payload.map(|p| {
                let name = cx.fresh("ret");
                let ty = p.ty.clone();
                out.push(super::sugar::let_stmt(
                    &name,
                    ty.clone(),
                    *p,
                    stmt.span.clone(),
                ));
                Box::new(super::sugar::ident_expr(&name, ty, stmt.span.clone()))
            });
            out.extend(closes);
            out.push(ret(payload));
            Ok(out)
        }
        StmtKind::Break(value) => {
            let payload = match value {
                Some(v) => Some(Box::new(lower_expr(v, &Ty::Error, cx)?)),
                None => None,
            };
            let br = HirExpr {
                kind: HirExprKind::Break(payload),
                ty: Ty::Error,
                span: stmt.span.clone(),
            };
            Ok(vec![HirStmt {
                kind: HirStmtKind::Expr(br),
                span: stmt.span.clone(),
            }])
        }
        StmtKind::Continue => {
            let c = HirExpr {
                kind: HirExprKind::Continue,
                ty: Ty::Error,
                span: stmt.span.clone(),
            };
            Ok(vec![HirStmt {
                kind: HirStmtKind::Expr(c),
                span: stmt.span.clone(),
            }])
        }
        StmtKind::Defer(e) => {
            let lowered = lower_expr(e, &Ty::Unit, cx)?;
            Ok(vec![HirStmt {
                kind: HirStmtKind::Defer(lowered),
                span: stmt.span.clone(),
            }])
        }
        StmtKind::Spawn(e) => {
            // The operand is a goroutine body: a `fun() -> Unit` closure.
            let expected = Ty::Function {
                params: Vec::new(),
                ret: Box::new(Ty::Unit),
            };
            let lowered = lower_expr(e, &expected, cx)?;
            Ok(vec![HirStmt {
                kind: HirStmtKind::Spawn(lowered),
                span: stmt.span.clone(),
            }])
        }
        StmtKind::Assign { target, op, value } if cx.typed.types.is_operator(&stmt.span) => {
            let call =
                crate::ast::set_index_call(target, *op, value, &stmt.span).expect("index target");
            let lowered = lower_expr(&call, &Ty::Error, cx)?;
            Ok(vec![HirStmt {
                kind: HirStmtKind::Expr(lowered),
                span: stmt.span.clone(),
            }])
        }
        StmtKind::Assign { target, value, .. }
            if matches!(
                cx.typed
                    .types
                    .members
                    .get(&crate::resolve::UseKey::from_span(&stmt.span)),
                Some(crate::tycheck::Member::Set(_))
            ) =>
        {
            let Some(crate::tycheck::Member::Set(setter)) = cx
                .typed
                .types
                .members
                .get(&crate::resolve::UseKey::from_span(&stmt.span))
            else {
                unreachable!("matched above");
            };
            let crate::ast::ExprKind::Field { receiver, .. } = &target.kind else {
                unreachable!("a property set targets a field");
            };
            let r = lower_expr(receiver, &Ty::Error, cx)?;
            let v = lower_expr(value, &Ty::Error, cx)?;
            let call = HirExpr {
                kind: HirExprKind::MethodCall {
                    receiver: Box::new(r),
                    name: setter.clone(),
                    args: vec![v],
                },
                ty: Ty::Unit,
                span: stmt.span.clone(),
            };
            Ok(vec![HirStmt {
                kind: HirStmtKind::Expr(call),
                span: stmt.span.clone(),
            }])
        }
        StmtKind::Assign { target, op, value } => match op {
            AssignOp::Assign => {
                let tgt = lower_assign_target(target, cx)?;
                let target_ty = cx.ty_at(&target.span);
                let val = lower_expr(value, &target_ty, cx)?;
                let mut out = vec![build_plain_assign(tgt, val, stmt.span.clone())];
                out.extend(super::expr::global_set_flag(&target.span, cx));
                Ok(out)
            }
            other => {
                let hop = compound_to_binop(*other);
                lower_compound_assign(target, hop, value, &stmt.span, cx)
            }
        },
        StmtKind::Expr(e) => {
            let lowered = lower_expr(e, &Ty::Error, cx)?;
            Ok(vec![HirStmt {
                kind: HirStmtKind::Expr(lowered),
                span: stmt.span.clone(),
            }])
        }
    }
}

fn compound_to_binop(op: AssignOp) -> HirBinaryOp {
    match op {
        AssignOp::Add => HirBinaryOp::Add,
        AssignOp::Sub => HirBinaryOp::Sub,
        AssignOp::Mul => HirBinaryOp::Mul,
        AssignOp::Div => HirBinaryOp::Div,
        AssignOp::Mod => HirBinaryOp::Mod,
        AssignOp::BitAnd => HirBinaryOp::BitAnd,
        AssignOp::BitOr => HirBinaryOp::BitOr,
        AssignOp::BitXor => HirBinaryOp::BitXor,
        AssignOp::Shl => HirBinaryOp::Shl,
        AssignOp::Shr => HirBinaryOp::Shr,
        AssignOp::Pow => unreachable!("`**=` is desugared after parsing"),
        AssignOp::Assign => HirBinaryOp::Add, // unreachable: handled by caller
    }
}

/// The starting value of a `var` declared without one.
fn zero_value(ty: Ty, span: &crate::span::Span) -> Result<HirExpr, RavenError> {
    let kind = match &ty {
        Ty::Int => HirExprKind::Int(0),
        Ty::Float => HirExprKind::Float(0.0),
        Ty::Bool => HirExprKind::Bool(false),
        Ty::Str => HirExprKind::Str(String::new()),
        // A reference starts out null. The variables this covers are the
        // ones generated code declares, and each is assigned before it is
        // read.
        Ty::Struct { .. }
        | Ty::Enum { .. }
        | Ty::Option(_)
        | Ty::Result(..)
        | Ty::List(_)
        | Ty::Function { .. } => HirExprKind::PtrBuiltin {
            op: crate::hir::expr::PtrBuiltinOp::Null,
            pointee: Ty::Unit,
            args: Vec::new(),
        },
        _ => {
            return Err(super::ty_error(
                format!("a variable of type `{ty}` needs a starting value"),
                span,
            ))
        }
    };
    Ok(HirExpr {
        kind,
        ty,
        span: span.clone(),
    })
}
