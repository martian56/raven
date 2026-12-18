//! A walk over a function that knows which local names are in scope at each
//! expression, for rewrites that must not touch a name a block rebinds.

use crate::ast::visit::{each_child, each_stmt_child, Child};
use crate::ast::{Block, ElseBranch, Expr, ExprKind, Function, FunctionBody, LambdaBody, Pattern};
use crate::ast::{CompClause, Stmt, StmtKind};

/// The local names visible at one point, innermost scope last.
pub struct Scopes(Vec<Vec<String>>);

impl Scopes {
    pub fn bound(&self, name: &str) -> bool {
        self.0.iter().any(|s| s.iter().any(|n| n == name))
    }
}

/// Call `f` on every expression of `func`, children before parents, with the
/// local names in scope there.
pub fn exprs_in_fn(func: &mut Function, f: &mut dyn FnMut(&mut Expr, &Scopes)) {
    let mut w = Walk {
        f,
        scopes: Scopes(Vec::new()),
    };
    w.function(func);
}

struct Walk<'a> {
    f: &'a mut dyn FnMut(&mut Expr, &Scopes),
    scopes: Scopes,
}

impl Walk<'_> {
    fn bind(&mut self, name: &str) {
        if let Some(s) = self.scopes.0.last_mut() {
            s.push(name.to_string());
        }
    }

    fn bind_pattern(&mut self, p: &Pattern) {
        let mut names = Vec::new();
        super::desugar::pattern_bindings(p, &mut names);
        if let Some(s) = self.scopes.0.last_mut() {
            s.extend(names);
        }
    }

    fn push(&mut self) {
        self.scopes.0.push(Vec::new());
    }

    fn pop(&mut self) {
        self.scopes.0.pop();
    }

    fn function(&mut self, func: &mut Function) {
        for p in &mut func.params {
            if let Some(d) = &mut p.default {
                self.expr(d);
            }
        }
        self.push();
        for p in &func.params {
            self.bind(&p.name);
        }
        match &mut func.body {
            FunctionBody::Block(b) => self.block(b),
            FunctionBody::Expr(e) => self.expr(e),
            FunctionBody::None | FunctionBody::Implicit(_) => {}
        }
        self.pop();
    }

    fn block(&mut self, b: &mut Block) {
        self.push();
        for i in 0..b.stmts.len() {
            // Neighboring local functions see each other, as closure
            // lowering binds a run of them before any body.
            let starts_run = matches!(b.stmts[i].kind, StmtKind::Fun(_))
                && (i == 0 || !matches!(b.stmts[i - 1].kind, StmtKind::Fun(_)));
            if starts_run {
                for s in b.stmts[i..].iter() {
                    let StmtKind::Fun(f) = &s.kind else {
                        break;
                    };
                    let name = f.name.clone();
                    self.bind(&name);
                }
            }
            self.stmt(&mut b.stmts[i]);
        }
        if let Some(t) = &mut b.trailing {
            self.expr(t);
        }
        self.pop();
    }

    fn scoped_block(&mut self, names: &[&Pattern], b: &mut Block) {
        self.push();
        for p in names {
            self.bind_pattern(p);
        }
        self.block(b);
        self.pop();
    }

    fn stmt(&mut self, s: &mut Stmt) {
        match &mut s.kind {
            StmtKind::Let { name, init, .. } => {
                if let Some(e) = init {
                    self.expr(e);
                }
                let name = name.clone();
                self.bind(&name);
            }
            StmtKind::LetTuple { pattern, init, .. } => {
                self.expr(init);
                self.bind_pattern(pattern);
            }
            StmtKind::LetElse {
                pattern,
                init,
                else_block,
                ..
            } => {
                self.expr(init);
                self.block(else_block);
                self.bind_pattern(pattern);
            }
            StmtKind::Fun(f) => self.function(f),
            StmtKind::With { items, body } => {
                self.push();
                for it in items.iter_mut() {
                    self.expr(&mut it.value);
                    if let Some(n) = &it.name {
                        let n = n.clone();
                        self.bind(&n);
                    }
                }
                self.block(body);
                self.pop();
            }
            StmtKind::Raise(e) => self.expr(e),
            StmtKind::Try {
                body,
                handlers,
                finally,
            } => {
                self.block(body);
                for h in handlers {
                    self.push();
                    self.bind_pattern(&h.pattern);
                    if let Some(g) = &mut h.guard {
                        self.expr(g);
                    }
                    self.block(&mut h.body);
                    self.pop();
                }
                if let Some(f) = finally {
                    self.block(f);
                }
            }
            _ => each_stmt_child(s, &mut |c| match c {
                Child::Expr(e) => self.expr(e),
                Child::Block(b) => self.block(b),
            }),
        }
    }

    fn else_branch(&mut self, eb: &mut ElseBranch) {
        match eb {
            // An `elif` is lowered into the `else` block, so a walrus in its
            // condition binds there.
            ElseBranch::If(x) => {
                self.push();
                self.expr(x);
                self.pop();
            }
            ElseBranch::Block(b) => self.block(b),
        }
    }

    fn expr(&mut self, e: &mut Expr) {
        crate::stack::guard(|| self.expr_inner(e))
    }

    fn expr_inner(&mut self, e: &mut Expr) {
        match &mut e.kind {
            ExprKind::IfLet {
                pattern,
                scrutinee,
                then_branch,
                else_branch,
            } => {
                self.expr(scrutinee);
                self.scoped_block(&[pattern], then_branch);
                if let Some(eb) = else_branch {
                    self.else_branch(eb);
                }
            }
            ExprKind::WhileLet {
                pattern,
                scrutinee,
                body,
            } => {
                self.expr(scrutinee);
                self.scoped_block(&[pattern], body);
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
            // A walrus in the condition binds inside the loop.
            ExprKind::While { cond, body } => {
                self.push();
                self.expr(cond);
                self.block(body);
                self.pop();
            }
            ExprKind::For {
                pattern,
                iter,
                body,
            } => {
                self.expr(iter);
                self.scoped_block(&[pattern], body);
            }
            ExprKind::Match { scrutinee, arms } => {
                self.expr(scrutinee);
                for a in arms {
                    self.push();
                    self.bind_pattern(&a.pattern);
                    if let Some(g) = &mut a.guard {
                        self.expr(g);
                    }
                    self.expr(&mut a.body);
                    self.pop();
                }
            }
            ExprKind::Lambda { params, body, .. } => {
                self.push();
                for p in params.iter() {
                    self.bind(&p.name);
                }
                match body {
                    LambdaBody::Block(b) => self.block(b),
                    LambdaBody::Expr(x) => self.expr(x),
                }
                self.pop();
            }
            ExprKind::Comprehension {
                key,
                value,
                clauses,
                ..
            } => {
                self.push();
                for c in clauses {
                    match c {
                        CompClause::For { pattern, iter } => {
                            self.expr(iter);
                            self.bind_pattern(pattern);
                        }
                        CompClause::If(x) => self.expr(x),
                    }
                }
                if let Some(k) = key {
                    self.expr(k);
                }
                self.expr(value);
                self.pop();
            }
            ExprKind::Walrus { name, value } => {
                self.expr(value);
                let name = name.clone();
                self.bind(&name);
            }
            _ => each_child(e, &mut |c| match c {
                Child::Expr(x) => self.expr(x),
                Child::Block(b) => self.block(b),
            }),
        }
        (self.f)(e, &self.scopes);
    }
}
