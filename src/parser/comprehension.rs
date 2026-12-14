//! Comprehensions and generator expressions as plain loops.
//!
//! `[v for x in xs if c for y in ys]` is a nest of loops that fills a new
//! list. A generator expression consumed by `sum`, `any`, `all` or a `for`
//! loop becomes one fused loop with no list in between; anywhere else it
//! builds a list, as a list comprehension does.

use std::collections::HashSet;

use crate::ast::{
    Block, CompClause, CompKind, Decl, ElseBranch, Expr, ExprKind, Stmt, StmtKind, UnaryOp,
};
use crate::span::Span;

use super::desugar::{destructure, ident, lower_expr, method};

/// Lower every comprehension left in `items`.
pub(super) fn lower_all(items: &mut [Decl]) {
    if !super::seen().comprehensions {
        return;
    }
    for d in items {
        crate::ast::visit::walk_decl(d, &mut lower_one, &mut |_| {});
    }
}

fn lower_one(e: &mut Expr) {
    if !matches!(e.kind, ExprKind::Comprehension { .. }) {
        return;
    }
    let span = e.span.clone();
    let ExprKind::Comprehension {
        kind,
        key,
        value,
        clauses,
    } = std::mem::replace(&mut e.kind, ExprKind::Bool(false))
    else {
        unreachable!()
    };
    e.kind = collect(kind, key.map(|k| *k), *value, clauses, &span);
}

/// Fuse `e` when it consumes a comprehension: `sum(...)`, `any(...)`,
/// `all(...)` over one, or a `for` loop over a generator. `values` are the
/// names that shadow the builtins. Returns whether `e` changed.
pub(super) fn fuse(e: &mut Expr, values: &HashSet<String>) -> bool {
    match &e.kind {
        ExprKind::Call { callee, args } => {
            let ExprKind::Ident { name, generics } = &callee.kind else {
                return false;
            };
            if !generics.is_empty() || values.contains(name) {
                return false;
            }
            let comp = |a: &Expr| {
                matches!(
                    a.kind,
                    ExprKind::Comprehension {
                        kind: CompKind::List | CompKind::Gen,
                        ..
                    }
                )
            };
            let fused = match (name.as_str(), args.as_slice()) {
                ("sum", [a]) | ("sum", [a, _]) if comp(a) => Fused::Sum,
                ("any", [a]) if comp(a) => Fused::Any,
                ("all", [a]) if comp(a) => Fused::All,
                _ => return false,
            };
            let span = e.span.clone();
            let ExprKind::Call { mut args, .. } =
                std::mem::replace(&mut e.kind, ExprKind::Bool(false))
            else {
                unreachable!()
            };
            let start = (args.len() == 2).then(|| args.pop().expect("two arguments"));
            let ExprKind::Comprehension { value, clauses, .. } = args.remove(0).into_kind() else {
                unreachable!()
            };
            e.kind = fused.build(*value, clauses, start, &span);
            true
        }
        ExprKind::For { iter, .. } => {
            let ExprKind::MethodCall { receiver, name, .. } = &iter.kind else {
                return false;
            };
            let single_for = match &receiver.kind {
                ExprKind::Comprehension {
                    kind: CompKind::Gen,
                    clauses,
                    ..
                } => {
                    clauses
                        .iter()
                        .filter(|c| matches!(c, CompClause::For { .. }))
                        .count()
                        == 1
                }
                _ => false,
            };
            if name != "__for_iter" || !single_for {
                return false;
            }
            let span = e.span.clone();
            let ExprKind::For {
                pattern,
                iter,
                body,
            } = std::mem::replace(&mut e.kind, ExprKind::Bool(false))
            else {
                unreachable!()
            };
            let ExprKind::MethodCall { receiver, .. } = iter.into_kind() else {
                unreachable!()
            };
            let ExprKind::Comprehension { value, clauses, .. } = receiver.into_kind() else {
                unreachable!()
            };
            let mut inner = Vec::new();
            match &pattern.kind {
                crate::ast::PatternKind::Ident(name) => inner.push(Stmt {
                    kind: StmtKind::Let {
                        name: name.clone(),
                        ty: None,
                        init: Some(*value),
                        mutable: false,
                    },
                    span: pattern.span.clone(),
                }),
                crate::ast::PatternKind::Tuple { .. } => {
                    destructure(&pattern, *value, false, &mut inner)
                }
                _ => inner.push(Stmt {
                    span: value.span.clone(),
                    kind: StmtKind::Expr(*value),
                }),
            }
            inner.extend(body.stmts);
            if let Some(t) = body.trailing {
                inner.push(Stmt {
                    span: t.span.clone(),
                    kind: StmtKind::Expr(*t),
                });
            }
            let lp = loops(clauses, inner, None, &span);
            e.kind = ExprKind::Block(Block {
                stmts: vec![lp],
                trailing: None,
                span: fresh(&span),
            });
            true
        }
        ExprKind::MethodCall { name, args, .. }
            if name == "join"
                && matches!(
                    args.as_slice(),
                    [Expr {
                        kind: ExprKind::Comprehension {
                            kind: CompKind::Gen,
                            ..
                        },
                        ..
                    }]
                ) =>
        {
            // `str.join` needs the strings in a list.
            let ExprKind::MethodCall { args, .. } = &mut e.kind else {
                unreachable!()
            };
            if let ExprKind::Comprehension { kind, .. } = &mut args[0].kind {
                *kind = CompKind::List;
            }
            false
        }
        _ => false,
    }
}

enum Fused {
    Sum,
    Any,
    All,
}

impl Fused {
    fn build(
        self,
        value: Expr,
        clauses: Vec<CompClause>,
        start: Option<Expr>,
        span: &Span,
    ) -> ExprKind {
        let id = crate::span::next_copy_id();
        let acc = format!("__acc${id}");
        let at = || fresh(span);
        let assign = |target: &str, value: Expr| Stmt {
            kind: StmtKind::Assign {
                target: ident(target, &at()),
                op: crate::ast::AssignOp::Assign,
                value,
            },
            span: at(),
        };
        let bool_lit = |b: bool| Expr {
            kind: ExprKind::Bool(b),
            span: at(),
        };
        let (init, inner, done) = match self {
            // `acc = v + acc` keeps the accumulator's type open until the
            // first value fixes it; with no start it begins at zero.
            Fused::Sum => {
                let sum = match &start {
                    Some(_) => binary(ident(&acc, &at()), value, &at()),
                    None => binary(value, ident(&acc, &at()), &at()),
                };
                (start, vec![assign(&acc, sum)], None)
            }
            Fused::Any | Fused::All => {
                let any = matches!(self, Fused::Any);
                let hit = vec![
                    assign(&acc, bool_lit(any)),
                    Stmt {
                        kind: StmtKind::Break(None),
                        span: at(),
                    },
                ];
                let empty = Block {
                    stmts: Vec::new(),
                    trailing: None,
                    span: at(),
                };
                let block = |stmts| Block {
                    stmts,
                    trailing: None,
                    span: at(),
                };
                let (then_b, else_b) = if any {
                    (block(hit), None)
                } else {
                    (empty, Some(Box::new(ElseBranch::Block(block(hit)))))
                };
                let test = Stmt {
                    kind: StmtKind::Expr(Expr {
                        kind: ExprKind::If {
                            cond: Box::new(value),
                            then_branch: then_b,
                            else_branch: else_b,
                        },
                        span: at(),
                    }),
                    span: at(),
                };
                (Some(bool_lit(!any)), vec![test], Some((acc.as_str(), any)))
            }
        };
        let decl = Stmt {
            kind: StmtKind::Let {
                name: acc.clone(),
                ty: None,
                init,
                mutable: true,
            },
            span: at(),
        };
        let lp = loops(clauses, inner, done, span);
        ExprKind::Block(Block {
            stmts: vec![decl, lp],
            trailing: Some(Box::new(ident(&acc, &at()))),
            span: at(),
        })
    }
}

fn binary(lhs: Expr, rhs: Expr, span: &Span) -> Expr {
    Expr {
        kind: ExprKind::Binary {
            op: crate::ast::BinaryOp::Add,
            lhs: Box::new(lhs),
            rhs: Box::new(rhs),
        },
        span: span.clone(),
    }
}

fn fresh(span: &Span) -> Span {
    span.in_copy(crate::span::next_copy_id())
}

/// `{ let out = []; <loops> out.push(v); out }`, or the set or dict form. A
/// generator expression outside a fused consumer builds a list.
fn collect(
    kind: CompKind,
    key: Option<Expr>,
    value: Expr,
    clauses: Vec<CompClause>,
    span: &Span,
) -> ExprKind {
    let at = || fresh(span);
    let out = format!("__comp${}", crate::span::next_copy_id());
    let (empty, add, args) = match kind {
        CompKind::List | CompKind::Gen => (ExprKind::Array(Vec::new()), "push", vec![value]),
        CompKind::Set => (ExprKind::SetLit(Vec::new()), "add", vec![value]),
        CompKind::Dict => (
            ExprKind::MapLit(Vec::new()),
            "set",
            vec![key.expect("a dict comprehension has a key"), value],
        ),
    };
    let push = Stmt {
        kind: StmtKind::Expr(method(ident(&out, &at()), add, args, &at())),
        span: at(),
    };
    let lp = loops(clauses, vec![push], None, span);
    ExprKind::Block(Block {
        stmts: vec![
            Stmt {
                kind: StmtKind::Let {
                    name: out.clone(),
                    ty: None,
                    init: Some(Expr {
                        kind: empty,
                        span: at(),
                    }),
                    mutable: false,
                },
                span: at(),
            },
            lp,
        ],
        trailing: Some(Box::new(ident(&out, &at()))),
        span: at(),
    })
}

/// The loops and guards of `clauses` around `inner`, outermost first. With
/// `done`, every loop that holds another stops once that flag reaches the
/// given value, so a `break` in `inner` ends the whole nest.
fn loops(
    clauses: Vec<CompClause>,
    inner: Vec<Stmt>,
    done: Option<(&str, bool)>,
    span: &Span,
) -> Stmt {
    let at = || fresh(span);
    let mut body = inner;
    let mut inner_loop = false;
    for clause in clauses.into_iter().rev() {
        let block = Block {
            stmts: std::mem::take(&mut body),
            trailing: None,
            span: at(),
        };
        let kind = match clause {
            CompClause::If(cond) => ExprKind::If {
                cond: Box::new(cond),
                then_branch: block,
                else_branch: None,
            },
            CompClause::For { pattern, iter } => {
                let mut block = block;
                if let (Some((flag, when)), true) = (done, inner_loop) {
                    block.stmts.push(stop_if(flag, !when, span));
                }
                inner_loop = true;
                let mut f = Expr {
                    kind: ExprKind::For {
                        pattern,
                        iter: Box::new(iter),
                        body: block,
                    },
                    span: at(),
                };
                lower_expr(&mut f, false);
                f.into_kind()
            }
        };
        body = vec![Stmt {
            kind: StmtKind::Expr(Expr { kind, span: at() }),
            span: at(),
        }];
    }
    body.pop().expect("a comprehension has a clause")
}

/// `if flag { break }`, or `if not flag { break }`.
fn stop_if(flag: &str, negate: bool, span: &Span) -> Stmt {
    let at = || fresh(span);
    let mut cond = ident(flag, &at());
    if negate {
        cond = not(cond, &at());
    }
    Stmt {
        kind: StmtKind::Expr(Expr {
            kind: ExprKind::If {
                cond: Box::new(cond),
                then_branch: Block {
                    stmts: vec![Stmt {
                        kind: StmtKind::Break(None),
                        span: at(),
                    }],
                    trailing: None,
                    span: at(),
                },
                else_branch: None,
            },
            span: at(),
        }),
        span: at(),
    }
}

fn not(e: Expr, span: &Span) -> Expr {
    Expr {
        kind: ExprKind::Unary {
            op: UnaryOp::Not,
            operand: Box::new(e),
        },
        span: span.clone(),
    }
}
