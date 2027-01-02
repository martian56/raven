//! `with`, `try`/`except`/`finally`, and `raise`, lowered to plain control
//! flow inside the function. Nothing unwinds.
//!
//! `with r { body }` is `r.enter(); body; r.exit(false)`, with `r.exit(...)`
//! also placed in front of every `return`, `break` and `continue` that
//! leaves the body, and `r.exit(true)` in front of a `?` or `raise` that
//! fails out of it.
//!
//! `try { body } except e { handler } finally { cleanup }` runs `body` inside
//! a one-pass `loop`. A failing `?` or a `raise` in the body stores the error
//! and leaves that loop; the handlers then `match` on the stored error. The
//! cleanup runs after them, and before any `return` or jump out of the
//! statement. Outside any `try`, `raise e` is `return Err(e)`.

use crate::ast::visit::{each_child, each_stmt_child, Child};
use crate::ast::{
    AssignOp, BinaryOp, Block, Decl, DeclKind, ExceptArm, Expr, ExprKind, Function, FunctionBody,
    LambdaBody, MatchArm, Pattern, PatternKind, Stmt, StmtKind, WithItem,
};
use crate::error::{ParseError, RavenError};
use crate::span::Span;

/// Lower every `with`, `try` and `raise` in `items`. Returns whether any
/// was found, since the lowering calls helpers from `std.builtins`.
pub(super) fn lower(items: &mut [Decl]) -> Result<bool, RavenError> {
    if !super::seen().scoped {
        return Ok(false);
    }
    let own_panic = declares_panic(items);
    let mut used = false;
    for decl in items.iter_mut() {
        let mut found = false;
        crate::ast::visit::walk_decl(decl, &mut |_| {}, &mut |b: &mut Block| {
            found |= b.stmts.iter().any(|s| {
                matches!(
                    s.kind,
                    StmtKind::With { .. } | StmtKind::Try { .. } | StmtKind::Raise(_)
                )
            });
        });
        if !found {
            continue;
        }
        used = true;
        BUILTIN_PANICS.with(|p| {
            let mut p = p.borrow_mut();
            p.clear();
            if !own_panic {
                each_fn(decl, &mut |f| builtin_panics(f, &mut p));
            }
        });
        let mut each = |f: &mut Function| lower_fn(f);
        match &mut decl.kind {
            DeclKind::Function(f) => each(f)?,
            DeclKind::Impl(i) => i.items.iter_mut().try_for_each(&mut each)?,
            DeclKind::Trait(t) => t.members.iter_mut().try_for_each(&mut each)?,
            DeclKind::Struct(s) => s.methods.iter_mut().try_for_each(&mut each)?,
            _ => {}
        }
    }
    Ok(used)
}

fn err(msg: &str, span: &Span) -> RavenError {
    RavenError::parse(ParseError::Custom(msg.to_string()), span.clone())
}

fn fresh(span: &Span) -> Span {
    span.in_copy(crate::span::next_copy_id())
}

fn name(what: &str) -> String {
    format!("__{what}${}", crate::span::next_copy_id())
}

fn lower_fn(f: &mut Function) -> Result<(), RavenError> {
    if let FunctionBody::Block(b) = &mut f.body {
        lower_body(b)?;
    }
    Ok(())
}

/// Lower a function or lambda body, then turn the `raise`s left over (the
/// ones outside any `try`) into `return Err(...)`.
fn lower_body(b: &mut Block) -> Result<(), RavenError> {
    lower_block(b)?;
    finish_raises(b);
    Ok(())
}

fn lower_block(b: &mut Block) -> Result<(), RavenError> {
    let mut out = Vec::with_capacity(b.stmts.len());
    for mut s in std::mem::take(&mut b.stmts) {
        lower_children(&mut s)?;
        match s.kind {
            StmtKind::With { items, body } => out.push(lower_with(items, body, &s.span)?),
            StmtKind::Try {
                body,
                handlers,
                finally,
            } => out.push(lower_try(body, handlers, finally, &s.span)?),
            kind => out.push(Stmt { kind, span: s.span }),
        }
    }
    b.stmts = out;
    if let Some(t) = &mut b.trailing {
        lower_expr(t)?;
    }
    Ok(())
}

/// Lower the `with` and `try` statements nested inside `s`.
fn lower_children(s: &mut Stmt) -> Result<(), RavenError> {
    let mut res = Ok(());
    match &mut s.kind {
        StmtKind::Fun(f) => return lower_fn(f),
        StmtKind::With { items, body } => {
            for it in items {
                lower_expr(&mut it.value)?;
            }
            return lower_block(body);
        }
        StmtKind::Try {
            body,
            handlers,
            finally,
        } => {
            lower_block(body)?;
            for h in handlers {
                lower_block(&mut h.body)?;
            }
            if let Some(f) = finally {
                lower_block(f)?;
            }
            return Ok(());
        }
        _ => {}
    }
    each_stmt_child(s, &mut |c| {
        if res.is_ok() {
            res = match c {
                Child::Expr(e) => lower_expr(e),
                Child::Block(b) => lower_block(b),
            };
        }
    });
    res
}

fn lower_expr(e: &mut Expr) -> Result<(), RavenError> {
    crate::stack::guard(|| lower_expr_inner(e))
}

fn lower_expr_inner(e: &mut Expr) -> Result<(), RavenError> {
    if let ExprKind::Lambda {
        body: LambdaBody::Block(b),
        ..
    } = &mut e.kind
    {
        return lower_body(b);
    }
    let mut res = Ok(());
    each_child(e, &mut |c| {
        if res.is_ok() {
            res = match c {
                Child::Expr(x) => lower_expr(x),
                Child::Block(b) => lower_block(b),
            };
        }
    });
    res
}

/// `raise e` outside any `try` returns the error.
fn finish_raises(b: &mut Block) {
    walk_jumps(b, 0, &mut |s, _| {
        if let StmtKind::Raise(e) = &s.kind {
            let span = s.span.clone();
            let value = call("Err", vec![e.clone()], &span);
            *s = Stmt {
                kind: StmtKind::Return(Some(value)),
                span,
            };
        }
        false
    });
}

/// Call `f` on every statement in `b`, outside lambdas and nested
/// functions, with its loop depth relative to `b`. When `f` returns true the
/// statement was replaced and is not walked further.
fn walk_jumps(b: &mut Block, depth: usize, f: &mut dyn FnMut(&mut Stmt, usize) -> bool) {
    for s in &mut b.stmts {
        if f(s, depth) || matches!(s.kind, StmtKind::Fun(_)) {
            continue;
        }
        each_stmt_child(s, &mut |c| match c {
            Child::Expr(e) => jumps_in_expr(e, depth, f),
            Child::Block(b) => walk_jumps(b, depth, f),
        });
    }
    if let Some(t) = &mut b.trailing {
        jumps_in_expr(t, depth, f);
    }
}

fn is_loop(e: &Expr) -> bool {
    matches!(
        e.kind,
        ExprKind::While { .. }
            | ExprKind::Loop(_)
            | ExprKind::For { .. }
            | ExprKind::WhileLet { .. }
    )
}

fn jumps_in_expr(e: &mut Expr, depth: usize, f: &mut dyn FnMut(&mut Stmt, usize) -> bool) {
    crate::stack::guard(|| {
        if matches!(e.kind, ExprKind::Lambda { .. }) {
            return;
        }
        let inner = if is_loop(e) { depth + 1 } else { depth };
        each_child(e, &mut |c| match c {
            Child::Expr(x) => jumps_in_expr(x, inner, f),
            Child::Block(b) => walk_jumps(b, inner, f),
        });
    })
}

/// Rewrite each `x?` in `b`, outside lambdas and nested functions, with
/// `f(x, loop depth)`.
fn rewrite_tries(
    b: &mut Block,
    depth: usize,
    f: &mut dyn FnMut(Expr, usize, &Span) -> Result<ExprKind, RavenError>,
) -> Result<(), RavenError> {
    for s in &mut b.stmts {
        if matches!(s.kind, StmtKind::Fun(_)) {
            continue;
        }
        let mut res = Ok(());
        each_stmt_child(s, &mut |c| {
            if res.is_ok() {
                res = match c {
                    Child::Expr(e) => tries_in_expr(e, depth, f),
                    Child::Block(b) => rewrite_tries(b, depth, f),
                };
            }
        });
        res?;
    }
    if let Some(t) = &mut b.trailing {
        tries_in_expr(t, depth, f)?;
    }
    Ok(())
}

fn tries_in_expr(
    e: &mut Expr,
    depth: usize,
    f: &mut dyn FnMut(Expr, usize, &Span) -> Result<ExprKind, RavenError>,
) -> Result<(), RavenError> {
    crate::stack::guard(|| {
        if matches!(e.kind, ExprKind::Lambda { .. }) {
            return Ok(());
        }
        if matches!(e.kind, ExprKind::Comprehension { .. }) && has_try(e) {
            return Err(err(
                "a `?` inside a comprehension cannot leave a `try` or `with` block; use a `for` loop",
                &e.span,
            ));
        }
        let inner = if is_loop(e) { depth + 1 } else { depth };
        let mut res = Ok(());
        each_child(e, &mut |c| {
            if res.is_ok() {
                res = match c {
                    Child::Expr(x) => tries_in_expr(x, inner, f),
                    Child::Block(b) => rewrite_tries(b, inner, f),
                };
            }
        });
        res?;
        if matches!(e.kind, ExprKind::Try(_)) {
            let span = e.span.clone();
            let ExprKind::Try(x) = e.take_kind() else {
                unreachable!()
            };
            e.kind = f(*x, depth, &span)?;
        }
        Ok(())
    })
}

fn has_try(e: &mut Expr) -> bool {
    let mut found = false;
    crate::ast::visit::expr(e, &mut |x: &mut Expr| {
        found |= matches!(x.kind, ExprKind::Try(_));
    });
    found
}

trait TakeKind {
    fn take_kind(&mut self) -> ExprKind;
}

impl TakeKind for Expr {
    fn take_kind(&mut self) -> ExprKind {
        std::mem::replace(&mut self.kind, ExprKind::Bool(false))
    }
}

fn ident(n: &str, span: &Span) -> Expr {
    super::desugar::ident(n, &fresh(span))
}

fn method(receiver: Expr, m: &str, args: Vec<Expr>, span: &Span) -> Expr {
    super::desugar::method(receiver, m, args, &fresh(span))
}

fn call(n: &str, args: Vec<Expr>, span: &Span) -> Expr {
    Expr {
        kind: ExprKind::Call {
            callee: Box::new(ident(n, span)),
            args,
        },
        span: fresh(span),
    }
}

fn expr_stmt(e: Expr) -> Stmt {
    Stmt {
        span: fresh(&e.span),
        kind: StmtKind::Expr(e),
    }
}

fn block(stmts: Vec<Stmt>, trailing: Option<Expr>, span: &Span) -> Block {
    Block {
        stmts,
        trailing: trailing.map(Box::new),
        span: fresh(span),
    }
}

fn block_expr(stmts: Vec<Stmt>, trailing: Option<Expr>, span: &Span) -> Expr {
    Expr {
        kind: ExprKind::Block(block(stmts, trailing, span)),
        span: fresh(span),
    }
}

fn let_stmt(n: &str, value: Option<Expr>, mutable: bool, span: &Span) -> Stmt {
    Stmt {
        kind: StmtKind::Let {
            name: n.to_string(),
            ty: None,
            init: value,
            mutable,
        },
        span: fresh(span),
    }
}

fn assign(n: &str, value: Expr, span: &Span) -> Stmt {
    Stmt {
        kind: StmtKind::Assign {
            target: ident(n, span),
            op: AssignOp::Assign,
            value,
        },
        span: fresh(span),
    }
}

fn int(v: i64, span: &Span) -> Expr {
    Expr {
        kind: ExprKind::Int(v),
        span: fresh(span),
    }
}

fn bool_lit(v: bool, span: &Span) -> Expr {
    Expr {
        kind: ExprKind::Bool(v),
        span: fresh(span),
    }
}

fn simple(kind: StmtKind, span: &Span) -> Stmt {
    Stmt {
        kind,
        span: fresh(span),
    }
}

fn if_then(cond: Expr, then: Vec<Stmt>, span: &Span) -> Stmt {
    expr_stmt(Expr {
        kind: ExprKind::If {
            cond: Box::new(cond),
            then_branch: block(then, None, span),
            else_branch: None,
        },
        span: fresh(span),
    })
}

fn equals(lhs: Expr, rhs: Expr, op: BinaryOp, span: &Span) -> Expr {
    Expr {
        kind: ExprKind::Binary {
            op,
            lhs: Box::new(lhs),
            rhs: Box::new(rhs),
        },
        span: fresh(span),
    }
}

/// A copy of `b`'s statements with fresh spans, to run on one more path.
fn copy_stmts(b: &Block) -> Vec<Stmt> {
    let mut e = Expr {
        span: b.span.clone(),
        kind: ExprKind::Block(b.clone()),
    };
    let subst = std::collections::HashMap::new();
    crate::ast::respan::Respan::new(crate::span::next_copy_id(), &subst).expr(&mut e);
    match e.take_kind() {
        ExprKind::Block(b) => {
            let mut stmts = b.stmts;
            if let Some(t) = b.trailing {
                stmts.push(expr_stmt(*t));
            }
            stmts
        }
        _ => unreachable!(),
    }
}

const SCOPE: &str = "__gen_scope";
const CLOSE_TO: &str = "__gen_close_to";

/// `id.__gen_scope()` marks where a `with` or `try` starts, and
/// `id.__gen_close_to()` closes the generators of the `for` loops entered
/// since, so a generator's cleanup runs before the cleanup around it.
fn marker(what: &str, id: i64, span: &Span) -> Stmt {
    expr_stmt(method(int(id, span), what, Vec::new(), span))
}

fn scope_id() -> i64 {
    crate::span::next_copy_id() as i64
}

/// Put `before()` in front of every way out of `body`: `return` anywhere,
/// and `break`/`continue` that leave it. `failed()` goes in front of a `?`
/// or `raise`. `scope` is the scope the generators are closed down to.
fn guard_exits(
    body: &mut Block,
    scope: i64,
    before: &dyn Fn() -> Vec<Stmt>,
    failed: &dyn Fn() -> Vec<Stmt>,
) -> Result<(), RavenError> {
    let close = |depth: usize, span: &Span| (depth > 0).then(|| marker(CLOSE_TO, scope, span));
    walk_jumps(body, 0, &mut |s, depth| {
        let span = s.span.clone();
        let wrapped = match &mut s.kind {
            StmtKind::Return(value) => {
                let mut stmts = Vec::new();
                let ret = match value.take() {
                    Some(v) => {
                        let r = name("ret");
                        stmts.push(let_stmt(&r, Some(v), false, &span));
                        Some(ident(&r, &span))
                    }
                    None => None,
                };
                stmts.extend(close(depth, &span));
                stmts.extend(before());
                stmts.push(simple(StmtKind::Return(ret), &span));
                stmts
            }
            StmtKind::Break(None) | StmtKind::Continue if depth == 0 => {
                let mut stmts = before();
                let jump = std::mem::replace(&mut s.kind, StmtKind::Pass);
                stmts.push(simple(jump, &span));
                stmts
            }
            StmtKind::Raise(_) => {
                let mut stmts: Vec<Stmt> = close(depth, &span).into_iter().collect();
                stmts.extend(failed());
                let raise = std::mem::replace(&mut s.kind, StmtKind::Pass);
                stmts.push(simple(raise, &span));
                stmts
            }
            _ => return false,
        };
        *s = expr_stmt(block_expr(wrapped, None, &span));
        true
    });
    rewrite_tries(body, 0, &mut |x, depth, span| {
        // `{ let t = x; if t.__failed() { failed }; t? }`
        let t = name("try");
        let mut on_fail: Vec<Stmt> = close(depth, span).into_iter().collect();
        on_fail.extend(failed());
        let check = if_then(
            method(ident(&t, span), "__failed", Vec::new(), span),
            on_fail,
            span,
        );
        let again = Expr {
            kind: ExprKind::Try(Box::new(ident(&t, span))),
            span: fresh(span),
        };
        Ok(ExprKind::Block(block(
            vec![let_stmt(&t, Some(x), false, span), check],
            Some(again),
            span,
        )))
    })
}

fn lower_with(items: Vec<WithItem>, body: Block, span: &Span) -> Result<Stmt, RavenError> {
    let mut body = body;
    for item in items.into_iter().rev() {
        let n = item.name.unwrap_or_else(|| name("with"));
        let exit = |failed: bool| {
            let n = n.clone();
            move || {
                vec![expr_stmt(method(
                    ident(&n, span),
                    "exit",
                    vec![bool_lit(failed, span)],
                    span,
                ))]
            }
        };
        let scope = scope_id();
        guard_exits(&mut body, scope, &exit(false), &exit(true))?;
        let mut stmts = vec![
            marker(SCOPE, scope, span),
            let_stmt(&n, Some(item.value), false, span),
            expr_stmt(method(ident(&n, span), "enter", Vec::new(), span)),
        ];
        stmts.extend(body.stmts);
        if let Some(t) = body.trailing {
            stmts.push(expr_stmt(*t));
        }
        stmts.extend(exit(false)());
        body = block(stmts, None, span);
    }
    Ok(expr_stmt(Expr {
        span: fresh(span),
        kind: ExprKind::Block(body),
    }))
}

/// How the body of a `try` was left, kept in its flag variable.
const FAILED: i64 = 1;
const BROKE: i64 = 2;
const CONTINUED: i64 = 3;
/// A `break` or `continue` in the cleanup run in front of a `return` in the
/// body: it cancels the return, and the cleanup has already run.
const CLEANUP_BROKE: i64 = 4;
const CLEANUP_CONTINUED: i64 = 5;
/// A `break value` there, with the value kept aside.
const CLEANUP_BROKE_VALUE: i64 = 6;
/// A `break value` in the body, aimed outside; the cleanup runs first.
const BROKE_VALUE: i64 = 7;

fn lower_try(
    mut body: Block,
    handlers: Vec<ExceptArm>,
    finally: Option<Block>,
    span: &Span,
) -> Result<Stmt, RavenError> {
    // When the body and every handler end in `return` or `raise`, so does
    // the whole statement; the checker sees that through a final `panic`.
    // A `break` or `continue` in `finally` can leave from inside the copies of
    // it in front of each `return`.
    let diverges = ends_diverging(&body)
        && handlers.iter().all(|h| ends_diverging(&h.body))
        && !finally.as_ref().is_some_and(finally_jumps);
    let scope = scope_id();
    let flag = name("try_how");
    let error = name("try_error");
    let cleanup = || finally.as_ref().map(copy_stmts).unwrap_or_default();

    // In the body: a failure stores the error and leaves the one-pass loop,
    // and a `break`/`continue` aimed outside is replayed after the cleanup.
    let mut fails = false;
    let mut broke = false;
    let mut continued = false;
    let mut cleanup_broke = false;
    let mut cleanup_continued = false;
    let mut cleanup_valued = false;
    let mut broke_valued = false;
    let broke_with = name("try_break");
    let leave = |code: i64, span: &Span| -> Vec<Stmt> {
        vec![
            assign(&flag, int(code, span), span),
            simple(StmtKind::Break(None), span),
        ]
    };
    walk_jumps(&mut body, 0, &mut |s, depth| {
        let span = s.span.clone();
        let wrapped = match &mut s.kind {
            StmtKind::Return(value) => {
                let mut stmts = Vec::new();
                let ret = match value.take() {
                    Some(v) => {
                        let r = name("ret");
                        stmts.push(let_stmt(&r, Some(v), false, &span));
                        Some(ident(&r, &span))
                    }
                    None => None,
                };
                if depth > 0 {
                    stmts.push(marker(CLOSE_TO, scope, &span));
                }
                stmts.extend(route_jumps(
                    cleanup(),
                    (&flag, &broke_with),
                    [
                        &mut cleanup_broke,
                        &mut cleanup_continued,
                        &mut cleanup_valued,
                    ],
                    &span,
                ));
                stmts.push(simple(StmtKind::Return(ret), &span));
                stmts
            }
            StmtKind::Break(None) if depth == 0 => {
                broke = true;
                leave(BROKE, &span)
            }
            StmtKind::Break(Some(v)) if depth == 0 => {
                broke_valued = true;
                let v = std::mem::replace(v, bool_lit(false, &span));
                let mut stmts = vec![assign(&broke_with, v, &span)];
                stmts.extend(leave(BROKE_VALUE, &span));
                stmts
            }
            StmtKind::Continue if depth == 0 => {
                continued = true;
                leave(CONTINUED, &span)
            }
            StmtKind::Raise(e) => {
                fails = true;
                let e = std::mem::replace(e, bool_lit(false, &span));
                let mut stmts = vec![assign(&error, e, &span)];
                stmts.extend(leave(FAILED, &span));
                stmts
            }
            _ => return false,
        };
        *s = expr_stmt(block_expr(wrapped, None, &span));
        true
    });
    rewrite_tries(&mut body, 0, &mut |x, _, span| {
        fails = true;
        // `{ let t = x; if t.__failed() { error = t.__error(); leave }; t.unwrap() }`
        let t = name("try");
        let mut on_fail = vec![assign(
            &error,
            method(ident(&t, span), "__error", Vec::new(), span),
            span,
        )];
        on_fail.extend(leave(FAILED, span));
        let check = if_then(
            method(ident(&t, span), "__failed", Vec::new(), span),
            on_fail,
            span,
        );
        let value = method(ident(&t, span), "unwrap", Vec::new(), span);
        Ok(ExprKind::Block(block(
            vec![let_stmt(&t, Some(x), false, span), check],
            Some(value),
            span,
        )))
    })?;
    propagate(&mut body, &flag, 0);

    let mut stmts = vec![
        marker(SCOPE, scope, span),
        let_stmt(&flag, Some(int(0, span)), true, span),
    ];
    if fails {
        stmts.push(let_stmt(&error, None, true, span));
    }
    if cleanup_valued || broke_valued {
        stmts.push(let_stmt(&broke_with, None, true, span));
    }
    let mut once = body.stmts;
    if let Some(t) = body.trailing {
        once.push(expr_stmt(*t));
    }
    once.push(simple(StmtKind::Break(None), span));
    stmts.push(expr_stmt(Expr {
        kind: ExprKind::Loop(block(once, None, span)),
        span: fresh(span),
    }));

    if fails && !handlers.is_empty() {
        let mut arms = Vec::new();
        let mut catch_all = false;
        for h in handlers {
            arms.push(except_arm(h, scope, &cleanup, &mut catch_all)?);
        }
        if !catch_all {
            // An error no clause matches goes on out, after the cleanup.
            let e = name("uncaught");
            let mut rest = cleanup();
            rest.push(simple(StmtKind::Raise(ident(&e, span)), span));
            arms.push(MatchArm {
                pattern: Pattern {
                    kind: PatternKind::Ident(e),
                    span: fresh(span),
                },
                guard: None,
                body: block_expr(rest, None, span),
                span: fresh(span),
            });
        }
        let dispatch = Expr {
            kind: ExprKind::Match {
                scrutinee: Box::new(ident(&error, span)),
                arms,
            },
            span: fresh(span),
        };
        stmts.push(if_then(
            equals(ident(&flag, span), int(FAILED, span), BinaryOp::Eq, span),
            vec![expr_stmt(dispatch)],
            span,
        ));
    } else if fails {
        // No `except`: the error goes on out after the cleanup.
        let mut rest = cleanup();
        rest.push(simple(StmtKind::Raise(ident(&error, span)), span));
        stmts.push(if_then(
            equals(ident(&flag, span), int(FAILED, span), BinaryOp::Eq, span),
            rest,
            span,
        ));
    }
    if let Some(f) = finally {
        let mut tail = f.stmts;
        if let Some(t) = f.trailing {
            tail.push(expr_stmt(*t));
        }
        if cleanup_broke || cleanup_continued || cleanup_valued {
            let ran = |code| equals(ident(&flag, span), int(code, span), BinaryOp::Ne, span);
            let cond = equals(
                ran(CLEANUP_BROKE),
                equals(
                    ran(CLEANUP_CONTINUED),
                    ran(CLEANUP_BROKE_VALUE),
                    BinaryOp::And,
                    span,
                ),
                BinaryOp::And,
                span,
            );
            stmts.push(if_then(cond, tail, span));
        } else {
            stmts.extend(tail);
        }
    }
    for (used, code, jump) in [
        (broke, BROKE, StmtKind::Break(None)),
        (continued, CONTINUED, StmtKind::Continue),
        (cleanup_broke, CLEANUP_BROKE, StmtKind::Break(None)),
        (cleanup_continued, CLEANUP_CONTINUED, StmtKind::Continue),
        (
            cleanup_valued,
            CLEANUP_BROKE_VALUE,
            StmtKind::Break(Some(ident(&broke_with, span))),
        ),
        (
            broke_valued,
            BROKE_VALUE,
            StmtKind::Break(Some(ident(&broke_with, span))),
        ),
    ] {
        if used {
            stmts.push(if_then(
                equals(ident(&flag, span), int(code, span), BinaryOp::Eq, span),
                vec![simple(jump, span)],
                span,
            ));
        }
    }
    if diverges
        && !broke
        && !continued
        && !cleanup_broke
        && !cleanup_continued
        && !cleanup_valued
        && !broke_valued
    {
        // Never reached; a loop with no `break` has no name a program could
        // redefine.
        stmts.push(expr_stmt(Expr {
            kind: ExprKind::Loop(block(Vec::new(), None, span)),
            span: fresh(span),
        }));
    }
    Ok(expr_stmt(block_expr(stmts, None, span)))
}

/// The cleanup copied in front of a `return` inside the one-pass loop. A
/// `break` or `continue` in it is aimed at the loop around the `try`, so it
/// records which in the flag (and a break's value in `names.1`) and leaves
/// the one-pass loop instead. `used` says which of a plain break, a
/// continue and a break with a value were seen.
fn route_jumps(
    stmts: Vec<Stmt>,
    names: (&str, &str),
    used: [&mut bool; 3],
    span: &Span,
) -> Vec<Stmt> {
    let (flag, value) = names;
    let [broke, continued, valued] = used;
    let mut b = block(stmts, None, span);
    walk_jumps(&mut b, 0, &mut |s, depth| {
        if depth != 0 {
            return false;
        }
        let at = s.span.clone();
        let mut out = Vec::new();
        let code = match &mut s.kind {
            StmtKind::Break(None) => {
                *broke = true;
                CLEANUP_BROKE
            }
            StmtKind::Continue => {
                *continued = true;
                CLEANUP_CONTINUED
            }
            StmtKind::Break(Some(v)) => {
                *valued = true;
                let v = std::mem::replace(v, bool_lit(false, &at));
                out.push(assign(value, v, &at));
                CLEANUP_BROKE_VALUE
            }
            _ => return false,
        };
        out.push(assign(flag, int(code, &at), &at));
        out.push(simple(StmtKind::Break(None), &at));
        *s = expr_stmt(block_expr(out, None, &at));
        true
    });
    b.stmts
}

/// Whether a block always leaves through `return`, `raise` or the builtin
/// `panic`.
fn ends_diverging(b: &Block) -> bool {
    let panics = |e: &Expr| match &unparen(e).kind {
        ExprKind::Call { callee, .. } => {
            matches!(&callee.kind, ExprKind::Ident { name, .. } if name == "panic")
                && BUILTIN_PANICS.with(|p| p.borrow().contains(&panic_key(&callee.span)))
        }
        _ => false,
    };
    let leaves = |e: &Expr| {
        panics(e)
            || match &unparen(e).kind {
                ExprKind::Block(b) => ends_diverging(b),
                // What a nested `try` that always leaves ends with.
                ExprKind::Loop(b) => b.stmts.is_empty() && b.trailing.is_none(),
                ExprKind::If {
                    then_branch,
                    else_branch: Some(other),
                    ..
                } => ends_diverging(then_branch) && else_diverges(other),
                ExprKind::Match { arms, .. } => {
                    !arms.is_empty()
                        && arms.iter().all(|a| match &a.body.kind {
                            ExprKind::Block(b) => ends_diverging(b),
                            _ => panics(&a.body),
                        })
                }
                _ => false,
            }
    };
    if let Some(t) = &b.trailing {
        return leaves(t);
    }
    match b.stmts.last().map(|s| &s.kind) {
        Some(StmtKind::Return(_) | StmtKind::Raise(_)) => true,
        Some(StmtKind::Expr(e)) => leaves(e),
        _ => false,
    }
}

fn unparen(e: &Expr) -> &Expr {
    match &e.kind {
        ExprKind::Paren(inner) => unparen(inner),
        _ => e,
    }
}

/// Whether `b` can leave an enclosing loop with `break` or `continue`.
fn finally_jumps(b: &Block) -> bool {
    let mut b = b.clone();
    let mut found = false;
    walk_jumps(&mut b, 0, &mut |s, depth| {
        if depth == 0 && matches!(s.kind, StmtKind::Break(_) | StmtKind::Continue) {
            found = true;
        }
        false
    });
    found
}

fn else_diverges(e: &crate::ast::ElseBranch) -> bool {
    match e {
        crate::ast::ElseBranch::Block(b) => ends_diverging(b),
        crate::ast::ElseBranch::If(x) => match &x.kind {
            ExprKind::If {
                then_branch,
                else_branch: Some(other),
                ..
            } => ends_diverging(then_branch) && else_diverges(other),
            _ => false,
        },
    }
}

thread_local! {
    /// The spans of the `panic` calls in the declaration being lowered that
    /// call the builtin, which never returns. A program may bind its own.
    static BUILTIN_PANICS: std::cell::RefCell<std::collections::HashSet<PanicKey>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
}

type PanicKey = (std::sync::Arc<std::path::PathBuf>, usize, usize);

fn panic_key(span: &Span) -> PanicKey {
    (span.file.clone(), span.start, span.end)
}

fn declares_panic(items: &[Decl]) -> bool {
    items.iter().any(|d| match &d.kind {
        DeclKind::Function(f) => f.name == "panic",
        DeclKind::Let(l) => l.name == "panic",
        DeclKind::Import(i) => i.selectors.iter().any(|s| s.local() == "panic"),
        DeclKind::Extern(x) => x.items.iter().any(|f| f.name == "panic"),
        _ => false,
    })
}

fn each_fn(decl: &mut Decl, f: &mut dyn FnMut(&mut Function)) {
    match &mut decl.kind {
        DeclKind::Function(x) => f(x),
        DeclKind::Impl(i) => i.items.iter_mut().for_each(f),
        DeclKind::Trait(t) => t.members.iter_mut().for_each(f),
        DeclKind::Struct(s) => s.methods.iter_mut().for_each(f),
        _ => {}
    }
}

fn builtin_panics(f: &mut Function, out: &mut std::collections::HashSet<PanicKey>) {
    super::scopes::exprs_in_fn(f, &mut |e, locals| {
        if let ExprKind::Call { callee, .. } = &e.kind {
            if matches!(&callee.kind, ExprKind::Ident { name, .. } if name == "panic")
                && !locals.bound("panic")
            {
                out.insert(panic_key(&callee.span));
            }
        }
    });
}

/// One `except` clause as a `match` arm on the error. The cleanup runs in
/// front of every way out of the handler.
fn except_arm(
    h: ExceptArm,
    scope: i64,
    cleanup: &dyn Fn() -> Vec<Stmt>,
    catch_all: &mut bool,
) -> Result<MatchArm, RavenError> {
    let span = h.span.clone();
    let guard = match (&h.kind, &h.pattern.kind) {
        (Some(kind), PatternKind::Ident(n)) => Some(equals(
            Expr {
                kind: ExprKind::Field {
                    receiver: Box::new(ident(n, &span)),
                    name: "kind".into(),
                },
                span: fresh(&span),
            },
            Expr {
                kind: ExprKind::Str(kind.clone()),
                span: fresh(&span),
            },
            BinaryOp::Eq,
            &span,
        )),
        _ => h.guard,
    };
    if guard.is_none()
        && matches!(
            &h.pattern.kind,
            PatternKind::Wildcard | PatternKind::Ident(_)
        )
        && !matches!(&h.pattern.kind, PatternKind::Ident(n) if n.starts_with(char::is_uppercase))
    {
        *catch_all = true;
    }
    let mut body = h.body;
    if !cleanup().is_empty() {
        guard_exits(&mut body, scope, cleanup, cleanup)?;
    }
    let mut stmts = body.stmts;
    if let Some(t) = body.trailing {
        stmts.push(expr_stmt(*t));
    }
    Ok(MatchArm {
        pattern: h.pattern,
        guard,
        body: block_expr(stmts, None, &span),
        span,
    })
}

/// After each loop in `b` that can leave the `try` from inside, leave the
/// enclosing loop too once the flag is set, so the exit reaches the one-pass
/// loop around the body.
fn propagate(b: &mut Block, flag: &str, depth: usize) -> bool {
    let mut any = false;
    let mut out = Vec::with_capacity(b.stmts.len());
    for mut s in std::mem::take(&mut b.stmts) {
        let mut inner = false;
        let looping = has_loop(&mut s);
        if !matches!(s.kind, StmtKind::Fun(_)) {
            each_stmt_child(&mut s, &mut |c| match c {
                Child::Expr(e) => inner |= propagate_expr(e, flag, depth),
                Child::Block(b) => inner |= propagate(b, flag, depth),
            });
        }
        let leaves = jumps_out(&s, flag);
        let span = s.span.clone();
        out.push(s);
        if looping && (inner || leaves) {
            out.push(if_then(
                equals(ident(flag, &span), int(0, &span), BinaryOp::Ne, &span),
                vec![simple(StmtKind::Break(None), &span)],
                &span,
            ));
        }
        any |= inner || leaves;
    }
    b.stmts = out;
    any
}

fn propagate_expr(e: &mut Expr, flag: &str, depth: usize) -> bool {
    crate::stack::guard(|| {
        if matches!(e.kind, ExprKind::Lambda { .. }) {
            return false;
        }
        let inner = if is_loop(e) { depth + 1 } else { depth };
        let mut any = false;
        each_child(e, &mut |c| match c {
            Child::Expr(x) => any |= propagate_expr(x, flag, inner),
            Child::Block(b) => any |= propagate(b, flag, inner),
        });
        any
    })
}

/// Whether `s` holds a loop outside its nested blocks, as a statement or in
/// an initializer like `let x = loop { ... }`. An exit that sets the flag
/// inside it only leaves that loop.
fn has_loop(s: &mut Stmt) -> bool {
    fn in_expr(e: &mut Expr) -> bool {
        if is_loop(e) || matches!(e.kind, ExprKind::LoopElse { .. }) {
            return true;
        }
        if matches!(e.kind, ExprKind::Lambda { .. }) {
            return false;
        }
        let mut found = false;
        each_child(e, &mut |c| {
            if let Child::Expr(x) = c {
                found |= in_expr(x);
            }
        });
        found
    }
    if matches!(s.kind, StmtKind::Fun(_)) {
        return false;
    }
    let mut found = false;
    each_stmt_child(s, &mut |c| {
        if let Child::Expr(e) = c {
            found |= in_expr(e);
        }
    });
    found
}

/// Whether `s` sets the flag somewhere inside: it leaves the `try` body.
fn jumps_out(s: &Stmt, flag: &str) -> bool {
    let mut b = Block {
        stmts: vec![s.clone()],
        trailing: None,
        span: s.span.clone(),
    };
    let mut found = false;
    walk_jumps(&mut b, 0, &mut |st, _| {
        if let StmtKind::Assign { target, .. } = &st.kind {
            found |= matches!(&target.kind, ExprKind::Ident { name, .. } if name == flag);
        }
        false
    });
    found
}
