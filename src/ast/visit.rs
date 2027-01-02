//! Mutable post-order traversal over the expressions and blocks of a
//! declaration.

use super::decl::{Decl, DeclKind, Function, FunctionBody};
use super::expr::{Block, ElseBranch, Expr, ExprKind, LambdaBody, StrFragment};
use super::stmt::StmtKind;

/// Call `f` on every expression in `decl`, children before parents.
pub fn exprs_in_decl(decl: &mut Decl, f: &mut dyn FnMut(&mut Expr)) {
    walk_decl(decl, f, &mut |_| {});
}

/// Call `on_expr` on every expression and `on_block` on every block, children
/// before parents.
pub fn walk_decl(
    decl: &mut Decl,
    on_expr: &mut dyn FnMut(&mut Expr),
    on_block: &mut dyn FnMut(&mut Block),
) {
    let mut w = Walker { on_expr, on_block };
    match &mut decl.kind {
        DeclKind::Function(func) => w.function(func),
        DeclKind::Impl(i) => {
            for func in &mut i.items {
                w.function(func);
            }
        }
        DeclKind::Trait(t) => {
            for func in &mut t.members {
                w.function(func);
            }
        }
        DeclKind::Struct(s) => {
            for func in &mut s.methods {
                w.function(func);
            }
            for field in &mut s.fields {
                if let Some(d) = &mut field.default {
                    w.expr(d);
                }
            }
        }
        DeclKind::Const(c) => w.expr(&mut c.value),
        DeclKind::Let(l) => {
            if let Some(e) = &mut l.init {
                w.expr(e);
            }
        }
        _ => {}
    }
}

/// Like [`walk_decl`] for one function.
pub fn walk_fn(
    func: &mut Function,
    on_expr: &mut dyn FnMut(&mut Expr),
    on_block: &mut dyn FnMut(&mut Block),
) {
    Walker { on_expr, on_block }.function(func);
}

pub fn exprs_in_fn(func: &mut Function, f: &mut dyn FnMut(&mut Expr)) {
    let mut w = Walker {
        on_expr: f,
        on_block: &mut |_| {},
    };
    w.function(func);
}

pub fn expr(e: &mut Expr, f: &mut dyn FnMut(&mut Expr)) {
    let mut w = Walker {
        on_expr: f,
        on_block: &mut |_| {},
    };
    w.expr(e);
}

struct Walker<'a> {
    on_expr: &'a mut dyn FnMut(&mut Expr),
    on_block: &'a mut dyn FnMut(&mut Block),
}

impl Walker<'_> {
    fn function(&mut self, func: &mut Function) {
        for p in &mut func.params {
            if let Some(d) = &mut p.default {
                self.expr(d);
            }
        }
        match &mut func.body {
            FunctionBody::Block(b) => self.block(b),
            FunctionBody::Expr(e) => self.expr(e),
            FunctionBody::None | FunctionBody::Implicit(_) => {}
        }
    }

    fn block(&mut self, b: &mut Block) {
        for s in &mut b.stmts {
            match &mut s.kind {
                StmtKind::Let { init, .. } => {
                    if let Some(e) = init {
                        self.expr(e);
                    }
                }
                StmtKind::LetElse {
                    init, else_block, ..
                } => {
                    self.expr(init);
                    self.block(else_block);
                }
                StmtKind::LetTuple { init, .. } => self.expr(init),
                StmtKind::Assert { cond, message, .. } => {
                    self.expr(cond);
                    if let Some(m) = message {
                        self.expr(m);
                    }
                }
                StmtKind::Return(e) | StmtKind::Break(e) => {
                    if let Some(e) = e {
                        self.expr(e);
                    }
                }
                StmtKind::Continue | StmtKind::Pass => {}
                StmtKind::Fun(f) => self.function(f),
                StmtKind::With { items, body } => {
                    for it in items {
                        self.expr(&mut it.value);
                    }
                    self.block(body);
                }
                StmtKind::Try {
                    body,
                    handlers,
                    finally,
                } => {
                    self.block(body);
                    for h in handlers {
                        if let Some(g) = &mut h.guard {
                            self.expr(g);
                        }
                        self.block(&mut h.body);
                    }
                    if let Some(f) = finally {
                        self.block(f);
                    }
                }
                StmtKind::Raise(e) => self.expr(e),
                StmtKind::ChainAssign { targets, value } => {
                    for t in targets {
                        self.expr(t);
                    }
                    self.expr(value);
                }
                StmtKind::Defer(e)
                | StmtKind::Spawn(e)
                | StmtKind::Expr(e)
                | StmtKind::Yield(e) => self.expr(e),
                StmtKind::Assign { target, value, .. } => {
                    self.expr(target);
                    self.expr(value);
                }
            }
        }
        if let Some(t) = &mut b.trailing {
            self.expr(t);
        }
        (self.on_block)(b);
    }

    fn else_branch(&mut self, eb: &mut ElseBranch) {
        match eb {
            ElseBranch::If(x) => self.expr(x),
            ElseBranch::Block(b) => self.block(b),
        }
    }

    fn expr(&mut self, e: &mut Expr) {
        crate::stack::guard(|| self.expr_inner(e))
    }

    fn expr_inner(&mut self, e: &mut Expr) {
        match &mut e.kind {
            ExprKind::InterpolatedString(frags) => {
                for frag in frags {
                    if let StrFragment::Expr(x) = frag {
                        self.expr(x);
                    }
                }
            }
            ExprKind::StructLit { fields, .. } => {
                for fi in fields {
                    self.expr(&mut fi.value);
                }
            }
            ExprKind::Array(xs) | ExprKind::SetLit(xs) | ExprKind::Tuple(xs) => {
                for x in xs {
                    self.expr(x);
                }
            }
            ExprKind::MapLit(pairs) => {
                for (k, v) in pairs {
                    self.expr(k);
                    self.expr(v);
                }
            }
            ExprKind::Comprehension {
                key,
                value,
                clauses,
                ..
            } => {
                if let Some(k) = key {
                    self.expr(k);
                }
                self.expr(value);
                for c in clauses {
                    match c {
                        super::expr::CompClause::For { iter: x, .. }
                        | super::expr::CompClause::If(x) => self.expr(x),
                    }
                }
            }
            ExprKind::Paren(x)
            | ExprKind::Try(x)
            | ExprKind::NamedArg { value: x, .. }
            | ExprKind::Cast { value: x, .. } => self.expr(x),
            ExprKind::Block(b) | ExprKind::Loop(b) => self.block(b),
            ExprKind::Unary { operand, .. } => self.expr(operand),
            ExprKind::Binary { lhs, rhs, .. } => {
                self.expr(lhs);
                self.expr(rhs);
            }
            ExprKind::Range { start, end, .. } => {
                self.expr(start);
                self.expr(end);
            }
            ExprKind::Call { callee, args } => {
                self.expr(callee);
                for a in args {
                    self.expr(a);
                }
            }
            ExprKind::MethodCall { receiver, args, .. } => {
                self.expr(receiver);
                for a in args {
                    self.expr(a);
                }
            }
            ExprKind::MethodChoice {
                receiver,
                args,
                choices,
                ..
            } => {
                self.expr(receiver);
                for a in args
                    .iter_mut()
                    .chain(choices.iter_mut().flat_map(|(_, a)| a))
                {
                    self.expr(a);
                }
            }
            ExprKind::Field { receiver, .. } => self.expr(receiver),
            ExprKind::Index { receiver, index } => {
                self.expr(receiver);
                self.expr(index);
            }
            ExprKind::If {
                cond,
                then_branch,
                else_branch,
            } => {
                self.expr(cond);
                self.block(then_branch);
                if let Some(eb) = else_branch {
                    self.else_branch(eb);
                }
            }
            ExprKind::IfLet {
                scrutinee,
                then_branch,
                else_branch,
                ..
            } => {
                self.expr(scrutinee);
                self.block(then_branch);
                if let Some(eb) = else_branch {
                    self.else_branch(eb);
                }
            }
            ExprKind::WhileLet {
                scrutinee, body, ..
            } => {
                self.expr(scrutinee);
                self.block(body);
            }
            ExprKind::Match { scrutinee, arms } => {
                self.expr(scrutinee);
                for a in arms {
                    if let Some(g) = &mut a.guard {
                        self.expr(g);
                    }
                    self.expr(&mut a.body);
                }
            }
            ExprKind::While { cond, body } => {
                self.expr(cond);
                self.block(body);
            }
            ExprKind::LoopElse { looped, else_block } => {
                self.expr(looped);
                self.block(else_block);
            }
            ExprKind::Walrus { value, .. } => self.expr(value),
            ExprKind::CompareChain { first, rest } => {
                self.expr(first);
                for (_, x) in rest {
                    self.expr(x);
                }
            }
            ExprKind::StepSlice {
                receiver,
                start,
                end,
                step,
            } => {
                self.expr(receiver);
                for x in [start, end].into_iter().flatten() {
                    self.expr(x);
                }
                self.expr(step);
            }
            ExprKind::For { iter, body, .. } => {
                self.expr(iter);
                self.block(body);
            }
            ExprKind::Lambda { body, .. } => match body {
                LambdaBody::Block(b) => self.block(b),
                LambdaBody::Expr(x) => self.expr(x),
            },
            _ => {}
        }
        (self.on_expr)(e);
    }
}

/// A direct child of an expression or statement.
pub enum Child<'a> {
    Expr(&'a mut Expr),
    Block(&'a mut Block),
}

/// Call `f` on each direct child expression and block of `e`, in evaluation
/// order. Statements inside a child block are the caller's to walk.
pub fn each_child(e: &mut Expr, f: &mut dyn FnMut(Child<'_>)) {
    let else_branch = |eb: &mut ElseBranch, f: &mut dyn FnMut(Child<'_>)| match eb {
        ElseBranch::If(x) => f(Child::Expr(x)),
        ElseBranch::Block(b) => f(Child::Block(b)),
    };
    match &mut e.kind {
        ExprKind::InterpolatedString(frags) => {
            for frag in frags {
                if let StrFragment::Expr(x) = frag {
                    f(Child::Expr(x));
                }
            }
        }
        ExprKind::StructLit { fields, .. } => {
            for fi in fields {
                f(Child::Expr(&mut fi.value));
            }
        }
        ExprKind::Array(xs) | ExprKind::SetLit(xs) | ExprKind::Tuple(xs) => {
            for x in xs {
                f(Child::Expr(x));
            }
        }
        ExprKind::MapLit(pairs) => {
            for (k, v) in pairs {
                f(Child::Expr(k));
                f(Child::Expr(v));
            }
        }
        ExprKind::Comprehension {
            key,
            value,
            clauses,
            ..
        } => {
            for c in clauses {
                match c {
                    super::expr::CompClause::For { iter: x, .. }
                    | super::expr::CompClause::If(x) => f(Child::Expr(x)),
                }
            }
            if let Some(k) = key {
                f(Child::Expr(k));
            }
            f(Child::Expr(value));
        }
        ExprKind::Paren(x)
        | ExprKind::Try(x)
        | ExprKind::NamedArg { value: x, .. }
        | ExprKind::Cast { value: x, .. }
        | ExprKind::Unary { operand: x, .. }
        | ExprKind::Field { receiver: x, .. }
        | ExprKind::Walrus { value: x, .. } => f(Child::Expr(x)),
        ExprKind::Block(b) | ExprKind::Loop(b) => f(Child::Block(b)),
        ExprKind::Binary { lhs, rhs, .. } => {
            f(Child::Expr(lhs));
            f(Child::Expr(rhs));
        }
        ExprKind::Range { start, end, .. } => {
            f(Child::Expr(start));
            f(Child::Expr(end));
        }
        ExprKind::Call { callee, args } => {
            f(Child::Expr(callee));
            for a in args {
                f(Child::Expr(a));
            }
        }
        ExprKind::MethodCall { receiver, args, .. } => {
            f(Child::Expr(receiver));
            for a in args {
                f(Child::Expr(a));
            }
        }
        ExprKind::MethodChoice {
            receiver,
            args,
            choices,
            ..
        } => {
            f(Child::Expr(receiver));
            for a in args
                .iter_mut()
                .chain(choices.iter_mut().flat_map(|(_, a)| a))
            {
                f(Child::Expr(a));
            }
        }
        ExprKind::Index { receiver, index } => {
            f(Child::Expr(receiver));
            f(Child::Expr(index));
        }
        ExprKind::If {
            cond,
            then_branch,
            else_branch: eb,
        } => {
            f(Child::Expr(cond));
            f(Child::Block(then_branch));
            if let Some(eb) = eb {
                else_branch(eb, f);
            }
        }
        ExprKind::IfLet {
            scrutinee,
            then_branch,
            else_branch: eb,
            ..
        } => {
            f(Child::Expr(scrutinee));
            f(Child::Block(then_branch));
            if let Some(eb) = eb {
                else_branch(eb, f);
            }
        }
        ExprKind::WhileLet {
            scrutinee, body, ..
        } => {
            f(Child::Expr(scrutinee));
            f(Child::Block(body));
        }
        ExprKind::Match { scrutinee, arms } => {
            f(Child::Expr(scrutinee));
            for a in arms {
                if let Some(g) = &mut a.guard {
                    f(Child::Expr(g));
                }
                f(Child::Expr(&mut a.body));
            }
        }
        ExprKind::While { cond, body } => {
            f(Child::Expr(cond));
            f(Child::Block(body));
        }
        ExprKind::LoopElse { looped, else_block } => {
            f(Child::Expr(looped));
            f(Child::Block(else_block));
        }
        ExprKind::CompareChain { first, rest } => {
            f(Child::Expr(first));
            for (_, x) in rest {
                f(Child::Expr(x));
            }
        }
        ExprKind::StepSlice {
            receiver,
            start,
            end,
            step,
        } => {
            f(Child::Expr(receiver));
            for x in [start, end].into_iter().flatten() {
                f(Child::Expr(x));
            }
            f(Child::Expr(step));
        }
        ExprKind::For { iter, body, .. } => {
            f(Child::Expr(iter));
            f(Child::Block(body));
        }
        ExprKind::Lambda { body, .. } => match body {
            LambdaBody::Block(b) => f(Child::Block(b)),
            LambdaBody::Expr(x) => f(Child::Expr(x)),
        },
        _ => {}
    }
}

/// Call `f` on each direct child expression and block of statement `s`.
pub fn each_stmt_child(s: &mut super::stmt::Stmt, f: &mut dyn FnMut(Child<'_>)) {
    match &mut s.kind {
        StmtKind::Let { init: Some(e), .. }
        | StmtKind::Return(Some(e))
        | StmtKind::Break(Some(e))
        | StmtKind::Defer(e)
        | StmtKind::Spawn(e)
        | StmtKind::Expr(e)
        | StmtKind::Yield(e)
        | StmtKind::LetTuple { init: e, .. } => f(Child::Expr(e)),
        StmtKind::Assign { target, value, .. } => {
            f(Child::Expr(target));
            f(Child::Expr(value));
        }
        StmtKind::ChainAssign { targets, value } => {
            for t in targets {
                f(Child::Expr(t));
            }
            f(Child::Expr(value));
        }
        StmtKind::Assert { cond, message, .. } => {
            f(Child::Expr(cond));
            if let Some(m) = message {
                f(Child::Expr(m));
            }
        }
        StmtKind::LetElse {
            init, else_block, ..
        } => {
            f(Child::Expr(init));
            f(Child::Block(else_block));
        }
        StmtKind::With { items, body } => {
            for item in items {
                f(Child::Expr(&mut item.value));
            }
            f(Child::Block(body));
        }
        StmtKind::Try {
            body,
            handlers,
            finally,
        } => {
            f(Child::Block(body));
            for h in handlers {
                if let Some(g) = &mut h.guard {
                    f(Child::Expr(g));
                }
                f(Child::Block(&mut h.body));
            }
            if let Some(b) = finally {
                f(Child::Block(b));
            }
        }
        _ => {}
    }
}
