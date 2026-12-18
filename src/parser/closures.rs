//! Nested `fun` declarations and closures that assign a captured variable.
//!
//! A nested function that captures nothing becomes a top-level function named
//! `outer.inner`. One that captures locals or `self` becomes a local lambda.
//! A `var` or parameter that a closure captures and that is assigned anywhere
//! moves into a shared `__Cell`, so the closure and the enclosing function see
//! one value. Every other capture stays a copy.

use std::collections::{HashMap, HashSet};

use crate::ast::{
    Block, Decl, DeclKind, ElseBranch, Expr, ExprKind, FieldInit, Function, FunctionBody,
    LambdaBody, LambdaParam, Pattern, Stmt, StmtKind, StrFragment, Type, TypeKind,
};
use crate::error::{ParseError, RavenError};
use crate::span::Span;

/// The class a shared variable lives in, declared in `std.builtins`.
pub(super) const CELL: &str = "__Cell";

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Var,
    Param,
    Fun,
    Other,
}

struct Binding {
    kind: Kind,
    depth: usize,
    captured: bool,
    assigned: bool,
    /// A nested function used before its body has been walked: from inside
    /// itself or from an earlier sibling.
    early: bool,
    defined: bool,
}

struct Nested {
    binding: usize,
    name: String,
    span: Span,
    generic: bool,
    /// Inside a generic nested function, whose type parameters it may name.
    in_generic: bool,
    /// Has no `-> T` and an expression body, so its result type is inferred.
    inferred_ret: bool,
    default_param: Option<String>,
    depth: usize,
    captures: HashSet<usize>,
    uses_self: bool,
}

#[derive(Default)]
struct Plan {
    boxed: HashSet<usize>,
    hoisted: HashMap<usize, String>,
}

struct Walk<'a> {
    scopes: Vec<Vec<(String, usize)>>,
    bindings: Vec<Binding>,
    depth: usize,
    nested: Vec<Nested>,
    /// Indexes into `nested` for the nested functions being walked.
    frames: Vec<usize>,
    /// For each `spawn` closure being walked, the depth inside it and the
    /// outer bindings it uses.
    spawns: Vec<(usize, Vec<(String, usize)>)>,
    plan: Option<&'a Plan>,
    next_nested: usize,
    hoisted: Vec<Function>,
}

/// Lower nested functions and shared captures in every function of `items`.
/// Returns whether any variable now lives in a `__Cell`.
pub(super) fn lower(items: &mut Vec<Decl>) -> Result<bool, RavenError> {
    let mut hoisted = Vec::new();
    let mut taken: HashSet<String> = items
        .iter()
        .filter_map(|d| match &d.kind {
            DeclKind::Function(f) => Some(f.name.clone()),
            _ => None,
        })
        .collect();
    let mut cells = false;
    for decl in items.iter_mut() {
        match &mut decl.kind {
            DeclKind::Function(f) => {
                let hoist = f.generics.is_empty();
                cells |= lower_fn(f, hoist, &mut taken, &mut hoisted)?;
            }
            DeclKind::Impl(i) => {
                for f in &mut i.items {
                    cells |= lower_fn(f, false, &mut taken, &mut hoisted)?;
                }
            }
            DeclKind::Trait(t) => {
                for f in &mut t.members {
                    cells |= lower_fn(f, false, &mut taken, &mut hoisted)?;
                }
            }
            DeclKind::Struct(s) => {
                for f in &mut s.methods {
                    cells |= lower_fn(f, false, &mut taken, &mut hoisted)?;
                }
                for field in &mut s.fields {
                    if let Some(d) = &mut field.default {
                        cells |= lower_expr_owner(&s.name, d, &mut taken, &mut hoisted)?;
                    }
                }
            }
            DeclKind::Let(l) => {
                if let Some(e) = &mut l.init {
                    cells |= lower_expr_owner(&l.name, e, &mut taken, &mut hoisted)?;
                }
            }
            DeclKind::Const(c) => {
                cells |= lower_expr_owner(&c.name, &mut c.value, &mut taken, &mut hoisted)?;
            }
            _ => {}
        }
    }
    items.extend(hoisted.into_iter().map(|f| Decl {
        span: f.span.clone(),
        kind: DeclKind::Function(f),
    }));
    Ok(cells)
}

/// Lower an expression that lives outside any function body (a global's
/// initializer or a field default), as the body of a function named after
/// its owner.
fn lower_expr_owner(
    owner: &str,
    e: &mut Expr,
    taken: &mut HashSet<String>,
    out: &mut Vec<Function>,
) -> Result<bool, RavenError> {
    let span = e.span.clone();
    let mut f = Function {
        name: owner.to_string(),
        generics: Vec::new(),
        params: Vec::new(),
        ret: None,
        body: FunctionBody::Expr(std::mem::replace(e, ident("", &span))),
        span,
    };
    let cells = lower_fn(&mut f, true, taken, out)?;
    match f.body {
        FunctionBody::Expr(x) => *e = x,
        _ => unreachable!("an expression body stays an expression"),
    }
    Ok(cells)
}

fn lower_fn(
    f: &mut Function,
    can_hoist: bool,
    taken: &mut HashSet<String>,
    out: &mut Vec<Function>,
) -> Result<bool, RavenError> {
    let mut defaults = false;
    for p in &mut f.params {
        if let Some(d) = &mut p.default {
            defaults |= lower_expr_owner(&f.name, d, taken, out)?;
        }
    }
    if !needs_work(f) {
        return Ok(defaults);
    }
    let mut w = Walk::new(None);
    w.function(f);
    let plan = w.plan(f, can_hoist, taken)?;
    if plan.boxed.is_empty() && plan.hoisted.is_empty() && w.nested.is_empty() {
        return Ok(defaults);
    }
    let cells = defaults || !plan.boxed.is_empty();
    let mut w = Walk::new(Some(&plan));
    w.function(f);
    out.extend(w.hoisted);
    Ok(cells)
}

/// Whether `f` has a nested function, or a lambda that uses a name the
/// function assigns somewhere. Anything else needs no rewrite.
fn needs_work(f: &mut Function) -> bool {
    use std::cell::RefCell;
    let mut lambdas = false;
    let mut funs = false;
    crate::ast::visit::walk_fn(
        f,
        &mut |e: &mut Expr| lambdas |= matches!(e.kind, ExprKind::Lambda { .. }),
        &mut |b: &mut Block| funs |= b.stmts.iter().any(|s| matches!(s.kind, StmtKind::Fun(_))),
    );
    if funs {
        return true;
    }
    if !lambdas {
        return false;
    }
    let nested = RefCell::new(false);
    let assigned: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    let in_lambdas: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    crate::ast::visit::walk_fn(
        f,
        &mut |e: &mut Expr| match &mut e.kind {
            ExprKind::Lambda { .. } => crate::ast::visit::expr(e, &mut |x: &mut Expr| {
                if let ExprKind::Ident { name, .. } = &x.kind {
                    in_lambdas.borrow_mut().insert(name.clone());
                }
            }),
            ExprKind::Walrus { name, .. } => {
                assigned.borrow_mut().insert(name.clone());
            }
            _ => {}
        },
        &mut |b: &mut Block| {
            for s in &b.stmts {
                match &s.kind {
                    StmtKind::Fun(_) => *nested.borrow_mut() = true,
                    StmtKind::Assign { target, .. } => {
                        if let ExprKind::Ident { name, .. } = &target.kind {
                            assigned.borrow_mut().insert(name.clone());
                        }
                    }
                    _ => {}
                }
            }
        },
    );
    let assigned = assigned.into_inner();
    nested.into_inner() || in_lambdas.into_inner().iter().any(|n| assigned.contains(n))
}

impl<'a> Walk<'a> {
    fn new(plan: Option<&'a Plan>) -> Self {
        Walk {
            scopes: vec![Vec::new()],
            bindings: Vec::new(),
            depth: 0,
            nested: Vec::new(),
            frames: Vec::new(),
            spawns: Vec::new(),
            plan,
            next_nested: 0,
            hoisted: Vec::new(),
        }
    }

    fn bind(&mut self, name: &str, kind: Kind) -> usize {
        let id = self.bindings.len();
        self.bindings.push(Binding {
            kind,
            depth: self.depth,
            captured: false,
            assigned: false,
            early: false,
            defined: kind != Kind::Fun,
        });
        self.scopes
            .last_mut()
            .expect("a scope is open")
            .push((name.to_string(), id));
        id
    }

    fn lookup(&self, name: &str) -> Option<usize> {
        self.scopes
            .iter()
            .rev()
            .find_map(|s| s.iter().rev().find(|(n, _)| n == name).map(|(_, id)| *id))
    }

    fn boxed(&self, id: usize) -> bool {
        self.plan.is_some_and(|p| p.boxed.contains(&id))
    }

    fn function(&mut self, f: &mut Function) {
        let params: Vec<usize> = f
            .params
            .iter()
            .map(|p| self.bind(&p.name, Kind::Param))
            .collect();
        match &mut f.body {
            FunctionBody::Block(b) => self.block(b),
            FunctionBody::Expr(e) => self.expr(e),
            FunctionBody::None | FunctionBody::Implicit(_) => {}
        }
        let lets: Vec<Stmt> = f
            .params
            .iter()
            .zip(&params)
            .filter(|(_, id)| self.boxed(**id))
            .map(|(p, _)| cell_let(&p.name, Some(&p.ty), &p.span))
            .collect();
        if !lets.is_empty() {
            prepend(&mut f.body, lets);
        }
    }

    /// Decide which nested functions hoist and which variables need a cell.
    fn plan(
        &self,
        f: &Function,
        can_hoist: bool,
        taken: &mut HashSet<String>,
    ) -> Result<Plan, RavenError> {
        let by_binding: HashMap<usize, usize> = self
            .nested
            .iter()
            .enumerate()
            .map(|(i, n)| (n.binding, i))
            .collect();
        let mut hoist: HashSet<usize> = self
            .nested
            .iter()
            .filter(|n| {
                can_hoist
                    && !n.in_generic
                    && !n.uses_self
                    && n.captures
                        .iter()
                        .all(|c| self.bindings[*c].kind == Kind::Fun)
            })
            .map(|n| n.binding)
            .collect();
        loop {
            let drop: Vec<usize> = hoist
                .iter()
                .copied()
                .filter(|b| {
                    self.nested[by_binding[b]]
                        .captures
                        .iter()
                        .any(|c| !hoist.contains(c))
                })
                .collect();
            if drop.is_empty() {
                break;
            }
            for b in drop {
                hoist.remove(&b);
            }
        }
        let mut plan = Plan::default();
        for n in &self.nested {
            if self.bindings[n.binding].assigned {
                return Err(nested_error(
                    n,
                    &format!(
                        "`{}` is a nested function, so it cannot be assigned",
                        n.name
                    ),
                ));
            }
            if hoist.contains(&n.binding) {
                let mut name = format!("{}.{}", f.name, n.name);
                let mut k = 2;
                while taken.contains(&name) {
                    name = format!("{}.{}.{}", f.name, n.name, k);
                    k += 1;
                }
                taken.insert(name.clone());
                plan.hoisted.insert(n.binding, name);
                continue;
            }
            if n.generic {
                return Err(nested_error(
                    n,
                    "a generic nested function cannot use the enclosing function's variables or `self`",
                ));
            }
            if let Some(p) = &n.default_param {
                return Err(nested_error(
                    n,
                    &format!(
                        "parameter `{p}` has a default or collects arguments, which a nested function that uses the enclosing function's variables or `self` cannot do"
                    ),
                ));
            }
            if self.bindings[n.binding].early {
                if n.inferred_ret {
                    return Err(nested_error(
                        n,
                        &format!(
                            "`{}` calls itself, so it needs a return type: `-> T`",
                            n.name
                        ),
                    ));
                }
                plan.boxed.insert(n.binding);
            }
        }
        for (id, b) in self.bindings.iter().enumerate() {
            if matches!(b.kind, Kind::Var | Kind::Param) && b.captured && b.assigned {
                plan.boxed.insert(id);
            }
        }
        Ok(plan)
    }

    fn block(&mut self, b: &mut Block) {
        self.scopes.push(Vec::new());
        let stmts = std::mem::take(&mut b.stmts);
        let mut out = Vec::with_capacity(stmts.len());
        let mut run: Vec<usize> = Vec::new();
        let mut run_at = 0;
        for (i, mut stmt) in stmts.iter().cloned().enumerate() {
            if let StmtKind::Fun(_) = &stmt.kind {
                if run.is_empty() {
                    let mut j = i;
                    while let Some(StmtKind::Fun(f)) = stmts.get(j).map(|s| &s.kind) {
                        run.push(self.bind(&f.name, Kind::Fun));
                        j += 1;
                    }
                    run_at = i;
                    for (k, id) in run.iter().enumerate() {
                        if self.boxed(*id) {
                            if let StmtKind::Fun(f) = &stmts[i + k].kind {
                                out.push(fun_cell(f));
                            }
                        }
                    }
                }
                let id = run[i - run_at];
                let StmtKind::Fun(f) = &mut stmt.kind else {
                    unreachable!()
                };
                self.nested_fun(f, id);
                self.bindings[id].defined = true;
                if self.plan.is_none() {
                    out.push(stmt);
                } else if let Some(s) = self.place_fun(f, id, &stmt.span) {
                    out.push(s);
                }
                continue;
            }
            run.clear();
            self.stmt(&mut stmt);
            out.push(stmt);
        }
        b.stmts = out;
        if let Some(t) = &mut b.trailing {
            self.expr(t);
        }
        self.scopes.pop();
    }

    /// What a nested function's statement becomes once its body is walked.
    fn place_fun(&mut self, f: &mut Function, id: usize, span: &Span) -> Option<Stmt> {
        let plan = self.plan?;
        if let Some(name) = plan.hoisted.get(&id) {
            let mut func = f.clone();
            func.name = name.clone();
            self.hoisted.push(func);
            return None;
        }
        let lambda = fun_lambda(f);
        if plan.boxed.contains(&id) {
            return Some(Stmt {
                kind: StmtKind::Assign {
                    target: cell_value(ident(&f.name, span), span),
                    op: crate::ast::AssignOp::Assign,
                    value: lambda,
                },
                span: span.clone(),
            });
        }
        Some(Stmt {
            kind: StmtKind::Let {
                name: f.name.clone(),
                ty: None,
                init: Some(lambda),
                mutable: false,
            },
            span: span.clone(),
        })
    }

    fn nested_fun(&mut self, f: &mut Function, id: usize) {
        let idx = if self.plan.is_some() {
            self.next_nested += 1;
            self.next_nested - 1
        } else {
            let in_generic = self.frames.iter().any(|&fr| self.nested[fr].generic);
            self.nested.push(Nested {
                binding: id,
                name: f.name.clone(),
                span: f.span.clone(),
                generic: !f.generics.is_empty(),
                in_generic,
                inferred_ret: f.ret.is_none() && matches!(f.body, FunctionBody::Expr(_)),
                default_param: f
                    .params
                    .iter()
                    .find(|p| p.default.is_some() || p.kind != crate::ast::ParamKind::Plain)
                    .map(|p| p.name.clone()),
                depth: self.depth + 1,
                captures: HashSet::new(),
                uses_self: false,
            });
            self.nested.len() - 1
        };
        self.frames.push(idx);
        self.depth += 1;
        self.scopes.push(Vec::new());
        self.function(f);
        self.scopes.pop();
        self.depth -= 1;
        self.frames.pop();
    }

    fn stmt(&mut self, stmt: &mut Stmt) {
        match &mut stmt.kind {
            StmtKind::Let {
                name,
                ty,
                init,
                mutable,
            } => {
                if let Some(e) = init {
                    self.expr(e);
                }
                let kind = if *mutable { Kind::Var } else { Kind::Other };
                let id = self.bind(name, kind);
                if self.boxed(id) {
                    // `{ let v: T = value; v }` keeps the annotation's check
                    // and its typing of `[]` and `{}`.
                    let value = match (init.take(), ty.as_ref()) {
                        (Some(v), Some(t)) => typed(copy_ty(t), v, &stmt.span),
                        (Some(v), None) => v,
                        (None, t) => unset(t.map(copy_ty), &stmt.span),
                    };
                    *init = Some(cell_new(ty.take(), value, &stmt.span));
                    *mutable = false;
                }
            }
            StmtKind::Assign { target, value, .. } => {
                if let ExprKind::Ident { name, .. } = &target.kind {
                    if let Some(id) = self.lookup(name) {
                        self.bindings[id].assigned = true;
                    }
                }
                self.expr(target);
                self.expr(value);
            }
            StmtKind::Spawn(e) if matches!(unparen(e).kind, ExprKind::Lambda { .. }) => {
                let mut stmts = self.spawned_closure(e);
                if !stmts.is_empty() {
                    let span = stmt.span.clone();
                    let spawn = std::mem::replace(&mut stmt.kind, StmtKind::Continue);
                    stmts.push(Stmt {
                        kind: spawn,
                        span: span.clone(),
                    });
                    stmt.kind = StmtKind::Expr(block_expr(stmts, None, &span));
                }
            }
            StmtKind::Return(Some(e))
            | StmtKind::Break(Some(e))
            | StmtKind::Defer(e)
            | StmtKind::Spawn(e)
            | StmtKind::Expr(e)
            | StmtKind::Yield(e) => self.expr(e),
            StmtKind::LetTuple { init, .. } => self.expr(init),
            StmtKind::ChainAssign { targets, value } => {
                for t in targets {
                    self.expr(t);
                }
                self.expr(value);
            }
            StmtKind::Assert { cond, message, .. } => {
                self.expr(cond);
                if let Some(m) = message {
                    self.expr(m);
                }
            }
            StmtKind::LetElse {
                init, else_block, ..
            } => {
                self.expr(init);
                self.block(else_block);
            }
            StmtKind::Fun(f) => {
                let id = self.bind(&f.name, Kind::Fun);
                self.nested_fun(f, id);
            }
            // Lowered before this pass runs.
            StmtKind::With { .. } | StmtKind::Try { .. } | StmtKind::Raise(_) => {}
            StmtKind::Return(None)
            | StmtKind::Break(None)
            | StmtKind::Continue
            | StmtKind::Pass => {}
        }
    }

    /// Record a use of binding `id`. Returns whether the use is inside a
    /// goroutine started after the binding, which takes its own copy.
    fn use_name(&mut self, name: &str, id: usize) -> bool {
        let decl = self.bindings[id].depth;
        let spawned = match self.spawns.iter_mut().find(|(d, _)| *d > decl) {
            Some((_, seen)) => {
                if !seen.iter().any(|(_, i)| *i == id) {
                    seen.push((name.to_string(), id));
                }
                true
            }
            None => false,
        };
        let b = &mut self.bindings[id];
        if self.depth > b.depth && !spawned {
            b.captured = true;
        }
        if b.kind == Kind::Fun && !b.defined {
            b.early = true;
        }
        let decl_depth = b.depth;
        if self.plan.is_none() {
            for &fr in &self.frames {
                if self.nested[fr].depth > decl_depth {
                    self.nested[fr].captures.insert(id);
                }
            }
        }
        spawned
    }

    /// Walk the closure a `spawn` runs. Returns `let name = name.value` for
    /// each shared variable it uses, so the goroutine gets a copy.
    fn spawned_closure(&mut self, e: &mut Expr) -> Vec<Stmt> {
        self.spawns.push((self.depth + 1, Vec::new()));
        self.expr(e);
        let (_, seen) = self.spawns.pop().expect("pushed above");
        seen.into_iter()
            .filter(|(_, id)| self.boxed(*id))
            .map(|(name, _)| {
                let at = e.span.in_copy(crate::span::next_copy_id());
                Stmt {
                    kind: StmtKind::Let {
                        name: name.clone(),
                        ty: None,
                        init: Some(cell_value(ident(&name, &at), &at)),
                        mutable: false,
                    },
                    span: at,
                }
            })
            .collect()
    }

    fn mark_self(&mut self) {
        if self.plan.is_none() {
            for &fr in &self.frames {
                self.nested[fr].uses_self = true;
            }
        }
    }

    fn pattern_scope(&mut self, p: &Pattern) {
        let mut names = Vec::new();
        super::desugar::pattern_bindings(p, &mut names);
        for n in names {
            self.bind(&n, Kind::Other);
        }
    }

    fn expr(&mut self, e: &mut Expr) {
        crate::stack::guard(|| self.expr_inner(e))
    }

    fn expr_inner(&mut self, e: &mut Expr) {
        match &mut e.kind {
            ExprKind::Ident { name, .. } => {
                let Some(id) = self.lookup(name) else {
                    return;
                };
                let name_text = name.clone();
                let spawned = self.use_name(&name_text, id);
                let Some(plan) = self.plan else {
                    return;
                };
                if let Some(new) = plan.hoisted.get(&id) {
                    *name = new.clone();
                } else if plan.boxed.contains(&id) && !spawned {
                    let span = e.span.clone();
                    let inner = std::mem::replace(&mut e.kind, ExprKind::Bool(false));
                    *e = cell_value(
                        Expr {
                            kind: inner,
                            span: span.clone(),
                        },
                        &span,
                    );
                }
            }
            ExprKind::Call { callee, args }
                if args.len() == 1
                    && matches!(args[0].kind, ExprKind::Lambda { .. })
                    && matches!(&callee.kind, ExprKind::Ident { name, .. } if name == "__spawn_task") =>
            {
                let snaps = self.spawned_closure(&mut args[0]);
                if !snaps.is_empty() {
                    let span = e.span.clone();
                    let call = std::mem::replace(&mut e.kind, ExprKind::Bool(false));
                    let value = Expr {
                        kind: call,
                        span: span.in_copy(crate::span::next_copy_id()),
                    };
                    *e = block_expr(snaps, Some(value), &span);
                }
            }
            ExprKind::SelfLower | ExprKind::SelfUpper => self.mark_self(),
            ExprKind::Lambda { params, body, .. } => {
                self.depth += 1;
                self.scopes.push(Vec::new());
                let ids: Vec<usize> = params
                    .iter()
                    .map(|p| self.bind(&p.name, Kind::Param))
                    .collect();
                match body {
                    LambdaBody::Block(b) => self.block(b),
                    LambdaBody::Expr(x) => self.expr(x),
                }
                let lets: Vec<Stmt> = params
                    .iter()
                    .zip(&ids)
                    .filter(|(_, id)| self.boxed(**id))
                    .map(|(p, _)| cell_let(&p.name, p.ty.as_ref(), &p.span))
                    .collect();
                if !lets.is_empty() {
                    let block = match std::mem::replace(
                        body,
                        LambdaBody::Expr(Box::new(ident("", &e.span))),
                    ) {
                        LambdaBody::Block(b) => b,
                        LambdaBody::Expr(x) => Block {
                            span: x.span.clone(),
                            stmts: vec![Stmt {
                                span: x.span.clone(),
                                kind: StmtKind::Return(Some(*x)),
                            }],
                            trailing: None,
                        },
                    };
                    let mut body_fn = FunctionBody::Block(block);
                    prepend(&mut body_fn, lets);
                    let FunctionBody::Block(b) = body_fn else {
                        unreachable!()
                    };
                    *body = LambdaBody::Block(b);
                }
                self.scopes.pop();
                self.depth -= 1;
            }
            ExprKind::For {
                pattern,
                iter,
                body,
            } => {
                self.expr(iter);
                self.scopes.push(Vec::new());
                self.pattern_scope(pattern);
                self.block(body);
                self.scopes.pop();
            }
            ExprKind::Match { scrutinee, arms } => {
                self.expr(scrutinee);
                for a in arms {
                    self.scopes.push(Vec::new());
                    self.pattern_scope(&a.pattern);
                    if let Some(g) = &mut a.guard {
                        self.expr(g);
                    }
                    self.expr(&mut a.body);
                    self.scopes.pop();
                }
            }
            ExprKind::IfLet {
                pattern,
                scrutinee,
                then_branch,
                else_branch,
            } => {
                self.expr(scrutinee);
                self.scopes.push(Vec::new());
                self.pattern_scope(pattern);
                self.block(then_branch);
                self.scopes.pop();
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
                self.scopes.push(Vec::new());
                self.pattern_scope(pattern);
                self.block(body);
                self.scopes.pop();
            }
            ExprKind::Comprehension {
                key,
                value,
                clauses,
                ..
            } => {
                self.scopes.push(Vec::new());
                for c in clauses {
                    match c {
                        crate::ast::CompClause::For { pattern, iter } => {
                            self.expr(iter);
                            self.pattern_scope(pattern);
                        }
                        crate::ast::CompClause::If(x) => self.expr(x),
                    }
                }
                if let Some(k) = key {
                    self.expr(k);
                }
                self.expr(value);
                self.scopes.pop();
            }
            ExprKind::Walrus { name, value } => {
                self.expr(value);
                if let Some(id) = self.lookup(name) {
                    self.bindings[id].assigned = true;
                    let name = name.clone();
                    self.use_name(&name, id);
                }
            }
            ExprKind::Block(b) | ExprKind::Loop(b) => self.block(b),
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
            ExprKind::While { cond, body } => {
                self.expr(cond);
                self.block(body);
            }
            ExprKind::LoopElse { looped, else_block } => {
                self.expr(looped);
                self.block(else_block);
            }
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
            ExprKind::Paren(x)
            | ExprKind::Try(x)
            | ExprKind::NamedArg { value: x, .. }
            | ExprKind::Cast { value: x, .. }
            | ExprKind::Unary { operand: x, .. }
            | ExprKind::Field { receiver: x, .. } => self.expr(x),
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
            ExprKind::MethodChoice { .. } => unreachable!("made after closure conversion"),
            ExprKind::Index { receiver, index } => {
                self.expr(receiver);
                self.expr(index);
            }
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
            ExprKind::Int(_)
            | ExprKind::Float(_)
            | ExprKind::Bool(_)
            | ExprKind::Str(_)
            | ExprKind::BlockStr(_)
            | ExprKind::Char(_)
            | ExprKind::CStr(_)
            | ExprKind::MacroCall(_) => {}
        }
    }

    fn else_branch(&mut self, eb: &mut ElseBranch) {
        match eb {
            ElseBranch::If(x) => self.expr(x),
            ElseBranch::Block(b) => self.block(b),
        }
    }
}

fn nested_error(n: &Nested, msg: &str) -> RavenError {
    RavenError::parse(ParseError::Custom(msg.to_string()), n.span.clone()).with_hint(format!(
        "move `{}` to the top level, or pass what it needs as parameters",
        n.name
    ))
}

fn unparen(e: &Expr) -> &Expr {
    match &e.kind {
        ExprKind::Paren(x) => unparen(x),
        _ => e,
    }
}

/// `{ stmts; tail }` as an expression.
fn block_expr(stmts: Vec<Stmt>, tail: Option<Expr>, span: &Span) -> Expr {
    let at = span.in_copy(crate::span::next_copy_id());
    Expr {
        kind: ExprKind::Block(Block {
            stmts,
            trailing: tail.map(Box::new),
            span: at.clone(),
        }),
        span: at,
    }
}

fn ident(name: &str, span: &Span) -> Expr {
    Expr {
        kind: ExprKind::Ident {
            name: name.to_string(),
            generics: Vec::new(),
        },
        span: span.clone(),
    }
}

/// `x.value`, the shared slot of a cell.
fn cell_value(cell: Expr, span: &Span) -> Expr {
    Expr {
        kind: ExprKind::Field {
            receiver: Box::new(cell),
            name: "value".into(),
        },
        span: span.in_copy(crate::span::next_copy_id()),
    }
}

/// `__Cell[T]{ value: init }`.
fn cell_new(ty: Option<Type>, value: Expr, span: &Span) -> Expr {
    let at = span.in_copy(crate::span::next_copy_id());
    Expr {
        kind: ExprKind::StructLit {
            name: CELL.into(),
            generics: ty.into_iter().collect(),
            fields: vec![FieldInit {
                name: "value".into(),
                span: at.clone(),
                value,
            }],
        },
        span: at,
    }
}

/// `{ var v; v }`: the starting value of a `var` declared without one.
fn unset(ty: Option<Type>, span: &Span) -> Expr {
    let at = span.in_copy(crate::span::next_copy_id());
    let name = format!("__unset${}", crate::span::next_copy_id());
    Expr {
        kind: ExprKind::Block(Block {
            stmts: vec![Stmt {
                kind: StmtKind::Let {
                    name: name.clone(),
                    ty,
                    init: None,
                    mutable: true,
                },
                span: at.clone(),
            }],
            trailing: Some(Box::new(ident(&name, &at))),
            span: at.clone(),
        }),
        span: at,
    }
}

/// `{ let v: T = value; v }`.
fn typed(ty: Type, value: Expr, span: &Span) -> Expr {
    let at = span.in_copy(crate::span::next_copy_id());
    let name = format!("__typed${}", crate::span::next_copy_id());
    Expr {
        kind: ExprKind::Block(Block {
            stmts: vec![Stmt {
                kind: StmtKind::Let {
                    name: name.clone(),
                    ty: Some(ty),
                    init: Some(value),
                    mutable: false,
                },
                span: at.clone(),
            }],
            trailing: Some(Box::new(ident(&name, &at))),
            span: at.clone(),
        }),
        span: at,
    }
}

/// A copy of `t` with fresh spans.
fn copy_ty(t: &Type) -> Type {
    let mut t = t.clone();
    let subst = HashMap::new();
    crate::ast::respan::Respan::new(crate::span::next_copy_id(), &subst).ty(&mut t);
    t
}

/// `let name = __Cell{ value: name }`, which moves a parameter into a cell.
fn cell_let(name: &str, ty: Option<&Type>, span: &Span) -> Stmt {
    let at = span.in_copy(crate::span::next_copy_id());
    Stmt {
        kind: StmtKind::Let {
            name: name.to_string(),
            ty: None,
            init: Some(cell_new(ty.map(copy_ty), ident(name, &at), span)),
            mutable: false,
        },
        span: at,
    }
}

fn prepend(body: &mut FunctionBody, mut lets: Vec<Stmt>) {
    match body {
        FunctionBody::Block(b) => {
            lets.append(&mut b.stmts);
            b.stmts = lets;
        }
        FunctionBody::Expr(e) => {
            let span = e.span.clone();
            let value = std::mem::replace(e, ident("", &span));
            lets.push(Stmt {
                span: span.clone(),
                kind: StmtKind::Return(Some(value)),
            });
            *body = FunctionBody::Block(Block {
                stmts: lets,
                trailing: None,
                span,
            });
        }
        FunctionBody::None | FunctionBody::Implicit(_) => {}
    }
}

fn unit(span: &Span) -> Type {
    Type {
        kind: TypeKind::Unit,
        span: span.clone(),
    }
}

/// The lambda a capturing nested function becomes.
fn fun_lambda(f: &Function) -> Expr {
    let params = f
        .params
        .iter()
        .map(|p| LambdaParam {
            name: p.name.clone(),
            ty: Some(copy_ty(&p.ty)),
            span: p.span.clone(),
        })
        .collect();
    let body = match &f.body {
        FunctionBody::Block(b) => LambdaBody::Block(b.clone()),
        FunctionBody::Expr(e) => LambdaBody::Expr(Box::new(e.clone())),
        FunctionBody::None | FunctionBody::Implicit(_) => LambdaBody::Block(Block {
            stmts: Vec::new(),
            trailing: None,
            span: f.span.clone(),
        }),
    };
    let ret = match (&f.ret, &f.body) {
        (Some(t), _) => Some(copy_ty(t)),
        (None, FunctionBody::Expr(_)) => None,
        (None, _) => Some(unit(&f.span)),
    };
    Expr {
        kind: ExprKind::Lambda {
            params,
            ret,
            body,
            params_inferred: false,
        },
        span: f.span.in_copy(crate::span::next_copy_id()),
    }
}

/// `let name = __Cell[fun(...) -> R]{ value: (...) => panic(...) }`, declared
/// ahead of a nested function that is called before its definition runs.
fn fun_cell(f: &Function) -> Stmt {
    let span = f.span.in_copy(crate::span::next_copy_id());
    let ret = f.ret.as_ref().map(copy_ty).unwrap_or_else(|| unit(&span));
    let fn_ty = Type {
        kind: TypeKind::Function {
            params: f.params.iter().map(|p| copy_ty(&p.ty)).collect(),
            ret: Box::new(copy_ty(&ret)),
        },
        span: span.clone(),
    };
    let msg = Expr {
        kind: ExprKind::Str(format!("`{}` was called before it was defined", f.name)),
        span: span.in_copy(crate::span::next_copy_id()),
    };
    let panic = Expr {
        kind: ExprKind::Call {
            callee: Box::new(ident("panic", &span.in_copy(crate::span::next_copy_id()))),
            args: vec![msg],
        },
        span: span.in_copy(crate::span::next_copy_id()),
    };
    let dummy = Expr {
        kind: ExprKind::Lambda {
            params: f
                .params
                .iter()
                .map(|p| LambdaParam {
                    name: p.name.clone(),
                    ty: Some(copy_ty(&p.ty)),
                    span: span.in_copy(crate::span::next_copy_id()),
                })
                .collect(),
            ret: Some(ret),
            body: LambdaBody::Expr(Box::new(panic)),
            params_inferred: false,
        },
        span: span.in_copy(crate::span::next_copy_id()),
    };
    Stmt {
        kind: StmtKind::Let {
            name: f.name.clone(),
            ty: None,
            init: Some(cell_new(Some(fn_ty), dummy, &span)),
            mutable: false,
        },
        span,
    }
}
