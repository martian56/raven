//! Generator functions: a function whose body has `yield` becomes a state
//! machine.
//!
//! The body is cut at each `yield` into numbered states. The locals it keeps
//! between states move up into the function, a `step` closure runs from the
//! current state to the next `yield`, and the function returns a `__Gen`
//! (from `std.builtins`) whose `next()` calls `step`. The closure lowering
//! that runs next puts the shared locals in cells. No goroutine or scheduler
//! is involved.
//!
//! A loop that stops early closes the generator it made: `close()` sets
//! `__closing` and resumes the body, where the check after each `yield`
//! returns. `add_close_checks` adds those checks before `with` and `finally`
//! are lowered, so their cleanup runs in front of that `return`.

use crate::ast::visit::{each_child, each_stmt_child, Child};
use crate::ast::{
    Block, Decl, DeclKind, ElseBranch, Expr, ExprKind, FieldInit, Function, FunctionBody,
    LambdaBody, LiteralPattern, MatchArm, Pattern, PatternKind, Stmt, StmtKind, Type, TypeKind,
    TypePath, TypePathSegment,
};
use crate::error::{ParseError, RavenError};

use super::desugar::copy_type;
use crate::span::Span;

/// Lower every generator function in `items`. Returns whether there was one.
pub(super) fn lower(items: &mut [Decl]) -> Result<bool, RavenError> {
    if !super::seen().yields {
        return Ok(false);
    }
    let mut any = false;
    for decl in items.iter_mut() {
        let mut yields = false;
        crate::ast::visit::walk_decl(decl, &mut |_| {}, &mut |b: &mut Block| {
            yields |= b.stmts.iter().any(|s| matches!(s.kind, StmtKind::Yield(_)));
        });
        if !yields {
            continue;
        }
        let mut each = |f: &mut Function| -> Result<(), RavenError> {
            any |= lower_fn(f)?;
            Ok(())
        };
        match &mut decl.kind {
            DeclKind::Function(f) => each(f)?,
            DeclKind::Impl(i) => i.items.iter_mut().try_for_each(&mut each)?,
            DeclKind::Trait(t) => t.members.iter_mut().try_for_each(&mut each)?,
            DeclKind::Struct(s) => s.methods.iter_mut().try_for_each(&mut each)?,
            _ => {}
        }
    }
    Ok(any)
}

/// Add `if __closing { return }` after each `yield` of the generators that
/// have something to clean up.
pub(super) fn add_close_checks(items: &mut [Decl]) {
    if !super::seen().yields {
        return;
    }
    for decl in items.iter_mut() {
        match &mut decl.kind {
            DeclKind::Function(f) => close_checks_fn(f),
            DeclKind::Impl(i) => i.items.iter_mut().for_each(close_checks_fn),
            DeclKind::Trait(t) => t.members.iter_mut().for_each(close_checks_fn),
            DeclKind::Struct(s) => s.methods.iter_mut().for_each(close_checks_fn),
            _ => {}
        }
    }
}

fn close_checks_fn(f: &mut Function) {
    let FunctionBody::Block(body) = &mut f.body else {
        return;
    };
    for_nested_fns(body, &mut close_checks_fn);
    if block_yields(body) && any_stmt(body, &mut needs_close) {
        close_checks_block(body);
    }
}

fn needs_close(s: &Stmt) -> bool {
    match &s.kind {
        StmtKind::With { .. } | StmtKind::Try { .. } => true,
        StmtKind::Yield(v) => {
            matches!(&v.kind, ExprKind::NamedArg { name, value } if name == "from" && may_make_generator(value))
        }
        StmtKind::Expr(e) => matches!(&e.kind, ExprKind::For { iter, .. }
            if may_make_generator(iter)
                && !matches!(&iter.kind, ExprKind::Call { callee, .. }
                    if matches!(&callee.kind, ExprKind::Ident { name, .. } if name == "range"))),
        _ => false,
    }
}

/// Whether `e` may call a generator function. The type checker knows; this
/// only picks the generators that get close checks.
fn may_make_generator(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Paren(x) => may_make_generator(x),
        ExprKind::Call { .. } | ExprKind::MethodCall { .. } => true,
        _ => false,
    }
}

/// Whether `test` holds for a statement of `b`, outside any lambda or nested
/// function.
fn any_stmt(b: &mut Block, test: &mut dyn FnMut(&Stmt) -> bool) -> bool {
    let mut found = false;
    for s in &mut b.stmts {
        found |= test(s);
        if !matches!(s.kind, StmtKind::Fun(_)) {
            each_stmt_child(s, &mut |c| found |= any_stmt_in(c, test));
        }
    }
    if let Some(t) = b.trailing.take() {
        let mut s = Stmt {
            span: t.span.clone(),
            kind: StmtKind::Expr(*t),
        };
        found |= test(&s);
        each_stmt_child(&mut s, &mut |c| found |= any_stmt_in(c, test));
        if let StmtKind::Expr(t) = s.kind {
            b.trailing = Some(Box::new(t));
        }
    }
    found
}

fn any_stmt_in(c: Child, test: &mut dyn FnMut(&Stmt) -> bool) -> bool {
    match c {
        Child::Block(b) => any_stmt(b, test),
        Child::Expr(e) if matches!(e.kind, ExprKind::Lambda { .. }) => false,
        Child::Expr(e) => crate::stack::guard(|| {
            let mut found = false;
            each_child(e, &mut |c| found |= any_stmt_in(c, test));
            found
        }),
    }
}

fn close_checks_block(b: &mut Block) {
    let mut out = Vec::with_capacity(b.stmts.len());
    for mut s in std::mem::take(&mut b.stmts) {
        let at = || s.span.in_copy(crate::span::next_copy_id());
        let block = |stmts: Vec<Stmt>| Block {
            stmts,
            trailing: None,
            span: at(),
        };
        let check = || Stmt {
            kind: StmtKind::Expr(Expr {
                kind: ExprKind::If {
                    cond: Box::new(ident(CLOSING, &at())),
                    then_branch: block(vec![Stmt {
                        kind: StmtKind::Return(None),
                        span: at(),
                    }]),
                    else_branch: None,
                },
                span: at(),
            }),
            span: at(),
        };
        if let StmtKind::Yield(v) = &mut s.kind {
            if let ExprKind::NamedArg { name, value } = &mut v.kind {
                if name == "from" {
                    let item = format!("__yield${}", crate::span::next_copy_id());
                    let source = std::mem::replace(&mut **value, ident("None", &s.span));
                    let each = vec![
                        Stmt {
                            kind: StmtKind::Yield(ident(&item, &at())),
                            span: at(),
                        },
                        check(),
                    ];
                    out.push(Stmt {
                        kind: StmtKind::Expr(Expr {
                            kind: ExprKind::For {
                                pattern: Pattern {
                                    kind: PatternKind::Ident(item),
                                    span: at(),
                                },
                                iter: Box::new(source),
                                body: block(each),
                            },
                            span: s.span.clone(),
                        }),
                        span: s.span.clone(),
                    });
                    continue;
                }
            }
            let check = check();
            out.push(s);
            out.push(check);
            continue;
        }
        if !matches!(s.kind, StmtKind::Fun(_)) {
            each_stmt_child(&mut s, &mut close_checks_in);
        }
        out.push(s);
    }
    b.stmts = out;
    if let Some(t) = &mut b.trailing {
        close_checks_in(Child::Expr(t));
    }
}

fn close_checks_in(c: Child) {
    match c {
        Child::Block(b) => close_checks_block(b),
        Child::Expr(e) if matches!(e.kind, ExprKind::Lambda { .. }) => {}
        Child::Expr(e) => crate::stack::guard(|| each_child(e, &mut close_checks_in)),
    }
}

fn is_close_check(s: &Stmt) -> bool {
    matches!(&s.kind, StmtKind::Expr(Expr { kind: ExprKind::If { cond, .. }, .. })
        if matches!(&cond.kind, ExprKind::Ident { name, .. } if name == CLOSING))
}

/// The method and scope of an `id.__gen_scope()` or `id.__gen_close_to()`.
fn scope_marker(s: &Stmt) -> Option<(&str, i64)> {
    let StmtKind::Expr(e) = &s.kind else {
        return None;
    };
    let ExprKind::MethodCall { receiver, name, .. } = &e.kind else {
        return None;
    };
    match receiver.kind {
        ExprKind::Int(id) => Some((name, id)),
        _ => None,
    }
}

fn err(msg: &str, span: &Span) -> RavenError {
    RavenError::parse(ParseError::Custom(msg.to_string()), span.clone())
}

/// Lower `f` if it is a generator, after any generator nested inside it.
fn lower_fn(f: &mut Function) -> Result<bool, RavenError> {
    let mut found = false;
    let FunctionBody::Block(body) = &mut f.body else {
        return Ok(false);
    };
    let mut inner: Result<(), RavenError> = Ok(());
    for_nested_fns(body, &mut |g| {
        if inner.is_ok() {
            match lower_fn(g) {
                Ok(b) => found |= b,
                Err(e) => inner = Err(e),
            }
        }
    });
    inner?;
    check_lambdas(body)?;
    if !block_yields(body) {
        return Ok(found);
    }
    let elem = match f.ret.as_ref().and_then(iterator_elem) {
        Some(t) => t,
        None => {
            return Err(err(
                "a function with `yield` must return `Iterator[T]`",
                &f.span,
            ))
        }
    };
    let span = f.span.clone();
    let mut block = std::mem::replace(
        body,
        Block {
            stmts: Vec::new(),
            trailing: None,
            span: span.clone(),
        },
    );
    Renamer::default().block(&mut block);
    let mut flat = Flat::new(&span);
    flat.closes = any_stmt(&mut block, &mut is_close_check);
    flat.block(block)?;
    flat.finish();
    *body = flat.assemble(&elem);
    f.ret = Some(named("__Gen", vec![elem], &span));
    Ok(true)
}

/// `T` in `Iterator[T]`.
fn iterator_elem(t: &Type) -> Option<Type> {
    let TypeKind::Path(p) = &t.kind else {
        return None;
    };
    let seg = p.segments.last()?;
    (seg.name == "Iterator" && seg.generics.len() == 1).then(|| seg.generics[0].clone())
}

fn named(name: &str, generics: Vec<Type>, span: &Span) -> Type {
    Type {
        kind: TypeKind::Path(TypePath {
            segments: vec![TypePathSegment {
                name: name.into(),
                generics,
                span: span.clone(),
            }],
            span: span.clone(),
        }),
        span: span.clone(),
    }
}

/// Call `f` on each nested `fun` directly inside `b` (not inside another
/// nested function).
fn for_nested_fns(b: &mut Block, f: &mut dyn FnMut(&mut Function)) {
    for s in &mut b.stmts {
        match &mut s.kind {
            StmtKind::Fun(g) => f(g),
            _ => each_stmt_child(s, &mut |c| match c {
                Child::Expr(e) => expr_nested_fns(e, f),
                Child::Block(b) => for_nested_fns(b, f),
            }),
        }
    }
    if let Some(t) = &mut b.trailing {
        expr_nested_fns(t, f);
    }
}

fn expr_nested_fns(e: &mut Expr, f: &mut dyn FnMut(&mut Function)) {
    crate::stack::guard(|| expr_nested_fns_inner(e, f))
}

fn expr_nested_fns_inner(e: &mut Expr, f: &mut dyn FnMut(&mut Function)) {
    each_child(e, &mut |c| match c {
        Child::Expr(x) => expr_nested_fns(x, f),
        Child::Block(b) => for_nested_fns(b, f),
    });
}

/// Whether `b` yields, outside any lambda or nested function.
fn block_yields(b: &Block) -> bool {
    let mut b = b.clone();
    let mut found = false;
    scan_block(&mut b, &mut found);
    found
}

fn stmt_yields(s: &Stmt) -> bool {
    block_yields(&Block {
        stmts: vec![s.clone()],
        trailing: None,
        span: s.span.clone(),
    })
}

fn scan_block(b: &mut Block, found: &mut bool) {
    for s in &mut b.stmts {
        match &s.kind {
            StmtKind::Yield(_) => *found = true,
            StmtKind::Fun(_) => {}
            _ => each_stmt_child(s, &mut |c| match c {
                Child::Expr(e) => scan_expr(e, found),
                Child::Block(b) => scan_block(b, found),
            }),
        }
    }
    if let Some(t) = &mut b.trailing {
        scan_expr(t, found);
    }
}

fn scan_expr(e: &mut Expr, found: &mut bool) {
    crate::stack::guard(|| scan_expr_inner(e, found))
}

fn scan_expr_inner(e: &mut Expr, found: &mut bool) {
    if !matches!(e.kind, ExprKind::Lambda { .. }) {
        each_child(e, &mut |c| match c {
            Child::Expr(x) => scan_expr(x, found),
            Child::Block(b) => scan_block(b, found),
        });
    }
}

/// `yield` inside a lambda is an error: a lambda cannot be a generator.
fn check_lambdas(b: &mut Block) -> Result<(), RavenError> {
    let mut bad: Option<Span> = None;
    fn in_block(b: &mut Block, bad: &mut Option<Span>) {
        for s in &mut b.stmts {
            if !matches!(s.kind, StmtKind::Fun(_)) {
                each_stmt_child(s, &mut |c| match c {
                    Child::Expr(e) => in_expr(e, bad),
                    Child::Block(b) => in_block(b, bad),
                });
            }
        }
        if let Some(t) = &mut b.trailing {
            in_expr(t, bad);
        }
    }
    fn in_expr(e: &mut Expr, bad: &mut Option<Span>) {
        crate::stack::guard(|| in_expr_inner(e, bad))
    }
    fn in_expr_inner(e: &mut Expr, bad: &mut Option<Span>) {
        if let ExprKind::Lambda { body, .. } = &e.kind {
            let yields = match body {
                LambdaBody::Block(b) => block_yields(b),
                LambdaBody::Expr(_) => false,
            };
            if yields && bad.is_none() {
                *bad = Some(e.span.clone());
            }
        }
        each_child(e, &mut |c| match c {
            Child::Expr(x) => in_expr(x, bad),
            Child::Block(b) => in_block(b, bad),
        });
    }
    in_block(b, &mut bad);
    match bad {
        Some(span) => Err(err(
            "`yield` only works in a `fun` that returns `Iterator[T]`, not in a lambda",
            &span,
        )),
        None => Ok(()),
    }
}

/// Gives every local of a generator body its own name, so that all of them
/// can move up into the function without one shadowing another.
#[derive(Default)]
struct Renamer {
    scopes: Vec<Vec<(String, String)>>,
}

impl Renamer {
    fn bind(&mut self, old: &str, new: &str) {
        if let Some(s) = self.scopes.last_mut() {
            s.push((old.to_string(), new.to_string()));
        }
    }

    fn fresh(&mut self, old: &str) -> String {
        let new = format!("{old}${}", crate::span::next_copy_id());
        self.bind(old, &new);
        new
    }

    fn lookup(&self, name: &str) -> Option<&String> {
        self.scopes
            .iter()
            .rev()
            .find_map(|s| s.iter().rev().find(|(o, _)| o == name).map(|(_, n)| n))
    }

    fn block(&mut self, b: &mut Block) {
        self.scopes.push(Vec::new());
        for s in &mut b.stmts {
            match &mut s.kind {
                StmtKind::Let { name, init, .. } => {
                    if let Some(e) = init {
                        self.expr(e);
                    }
                    *name = self.fresh(name);
                }
                StmtKind::Fun(f) => {
                    self.bind(&f.name.clone(), &f.name.clone());
                    self.scopes.push(Vec::new());
                    for p in &f.params {
                        self.bind(&p.name, &p.name);
                    }
                    match &mut f.body {
                        FunctionBody::Block(b) => self.block(b),
                        FunctionBody::Expr(e) => self.expr(e),
                        FunctionBody::None | FunctionBody::Implicit(_) => {}
                    }
                    self.scopes.pop();
                }
                _ => each_stmt_child(s, &mut |c| match c {
                    Child::Expr(e) => self.expr(e),
                    Child::Block(b) => self.block(b),
                }),
            }
        }
        if let Some(t) = &mut b.trailing {
            self.expr(t);
        }
        self.scopes.pop();
    }

    fn pattern(&mut self, p: &mut Pattern) {
        match &mut p.kind {
            PatternKind::Ident(n) if !n.starts_with(|c: char| c.is_ascii_uppercase()) => {
                *n = self.fresh(n);
            }
            PatternKind::Tuple { elements, .. } => {
                for el in elements {
                    self.pattern(el);
                }
            }
            PatternKind::Or(alts) => {
                // Every alternative binds the same names, once.
                let before = self.scopes.last().map_or(0, |s| s.len());
                if let Some(first) = alts.first_mut() {
                    self.pattern(first);
                }
                let added: Vec<(String, String)> = self
                    .scopes
                    .last()
                    .map(|s| s[before..].to_vec())
                    .unwrap_or_default();
                for alt in alts.iter_mut().skip(1) {
                    rename_with(alt, &added);
                }
            }
            PatternKind::As { pattern, name, .. } => {
                self.pattern(pattern);
                *name = self.fresh(name);
            }
            PatternKind::List {
                prefix,
                rest,
                suffix,
            } => {
                for el in prefix
                    .iter_mut()
                    .chain(rest.as_deref_mut())
                    .chain(suffix.iter_mut())
                {
                    self.pattern(el);
                }
            }
            PatternKind::Struct { fields, .. } => {
                for f in fields {
                    match &mut f.pattern {
                        Some(sub) => self.pattern(sub),
                        None => {
                            let new = self.fresh(&f.name);
                            f.pattern = Some(Pattern {
                                kind: PatternKind::Ident(new),
                                span: f.span.clone(),
                            });
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn expr(&mut self, e: &mut Expr) {
        crate::stack::guard(|| self.expr_inner(e))
    }

    fn expr_inner(&mut self, e: &mut Expr) {
        match &mut e.kind {
            ExprKind::Ident { name, .. } => {
                if let Some(new) = self.lookup(name) {
                    *name = new.clone();
                }
            }
            ExprKind::Lambda { params, body, .. } => {
                self.scopes.push(Vec::new());
                for p in params.iter() {
                    self.bind(&p.name, &p.name);
                }
                match body {
                    LambdaBody::Block(b) => self.block(b),
                    LambdaBody::Expr(x) => self.expr(x),
                }
                self.scopes.pop();
            }
            ExprKind::For {
                pattern,
                iter,
                body,
            } => {
                self.expr(iter);
                self.scopes.push(Vec::new());
                self.pattern(pattern);
                self.block(body);
                self.scopes.pop();
            }
            ExprKind::Match { scrutinee, arms } => {
                self.expr(scrutinee);
                for a in arms {
                    self.scopes.push(Vec::new());
                    self.pattern(&mut a.pattern);
                    if let Some(g) = &mut a.guard {
                        self.expr(g);
                    }
                    self.expr(&mut a.body);
                    self.scopes.pop();
                }
            }
            _ => each_child(e, &mut |c| match c {
                Child::Expr(x) => self.expr(x),
                Child::Block(b) => self.block(b),
            }),
        }
    }
}

/// Rename the bindings of an `|` alternative to match the first one.
fn rename_with(p: &mut Pattern, map: &[(String, String)]) {
    match &mut p.kind {
        PatternKind::Ident(n) => {
            if let Some((_, new)) = map.iter().find(|(o, _)| o == n) {
                *n = new.clone();
            }
        }
        PatternKind::Tuple { elements, .. } | PatternKind::Or(elements) => {
            elements.iter_mut().for_each(|e| rename_with(e, map))
        }
        PatternKind::As { pattern, name, .. } => {
            rename_with(pattern, map);
            if let Some((_, new)) = map.iter().find(|(o, _)| o == name) {
                *name = new.clone();
            }
        }
        PatternKind::List {
            prefix,
            rest,
            suffix,
        } => {
            for el in prefix
                .iter_mut()
                .chain(rest.as_deref_mut())
                .chain(suffix.iter_mut())
            {
                rename_with(el, map);
            }
        }
        PatternKind::Struct { fields, .. } => {
            for f in fields {
                match &mut f.pattern {
                    Some(sub) => rename_with(sub, map),
                    None => {
                        if let Some((_, new)) = map.iter().find(|(o, _)| *o == f.name) {
                            f.pattern = Some(Pattern {
                                kind: PatternKind::Ident(new.clone()),
                                span: f.span.clone(),
                            });
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

const STATE: &str = "__state";
const CLOSING: &str = "__closing";

/// The iterator of a cut `for` loop, and the number its source was marked
/// with. The loop closes it when the source called a generator function.
#[derive(Clone)]
struct Made {
    iter: String,
    id: i64,
}

/// The body of a generator cut into states.
struct Flat {
    states: Vec<Vec<Stmt>>,
    cur: Option<usize>,
    /// Exit and continue states of the loops being cut, innermost last, and
    /// the iterator to close on the way out of a `for` loop that made it.
    loops: Vec<(usize, usize, Option<Made>)>,
    /// How many loops were open at each `__gen_scope` marker.
    scopes: Vec<(i64, usize)>,
    /// Whether the body checks `__closing`.
    closes: bool,
    /// The locals that move up into the function.
    hoisted: Vec<Stmt>,
    span: Span,
}

impl Flat {
    fn new(span: &Span) -> Self {
        Flat {
            states: vec![Vec::new()],
            cur: Some(0),
            loops: Vec::new(),
            scopes: Vec::new(),
            closes: false,
            hoisted: Vec::new(),
            span: span.clone(),
        }
    }

    fn at(&self) -> Span {
        self.span.in_copy(crate::span::next_copy_id())
    }

    fn new_state(&mut self) -> usize {
        self.states.push(Vec::new());
        self.states.len() - 1
    }

    fn emit(&mut self, s: Stmt) {
        if let Some(c) = self.cur {
            self.states[c].push(s);
        }
    }

    fn expr_stmt(&self, kind: ExprKind) -> Stmt {
        Stmt {
            kind: StmtKind::Expr(Expr {
                kind,
                span: self.at(),
            }),
            span: self.at(),
        }
    }

    fn set_state(&self, k: i64) -> Stmt {
        self.assign(
            STATE,
            Expr {
                kind: ExprKind::Int(k),
                span: self.at(),
            },
        )
    }

    fn assign(&self, name: &str, value: Expr) -> Stmt {
        Stmt {
            kind: StmtKind::Assign {
                target: ident(name, &self.at()),
                op: crate::ast::AssignOp::Assign,
                value,
            },
            span: self.at(),
        }
    }

    fn cont(&self) -> Stmt {
        Stmt {
            kind: StmtKind::Continue,
            span: self.at(),
        }
    }

    /// End the current state with a jump to state `k`.
    fn goto(&mut self, k: usize) {
        let s = self.set_state(k as i64);
        self.emit(s);
        let c = self.cont();
        self.emit(c);
        self.cur = None;
    }

    /// End the current state by finishing the generator.
    fn finish(&mut self) {
        let s = self.set_state(-1);
        self.emit(s);
        let r = self.ret(None);
        self.emit(r);
        self.cur = None;
    }

    fn ret(&self, value: Option<Expr>) -> Stmt {
        let value = match value {
            Some(v) => call("Some", vec![v], &self.at()),
            None => ident("None", &self.at()),
        };
        Stmt {
            kind: StmtKind::Return(Some(value)),
            span: self.at(),
        }
    }

    fn hoist(&mut self, name: &str, ty: Option<Type>) {
        let at = self.at();
        self.hoisted.push(Stmt {
            kind: StmtKind::Let {
                name: name.to_string(),
                ty,
                init: None,
                mutable: true,
            },
            span: at,
        });
    }

    fn temp(&mut self, what: &str) -> String {
        let name = format!("__gen_{what}${}", crate::span::next_copy_id());
        self.hoist(&name, None);
        name
    }

    /// `if cond { __state = a } else { __state = b }; continue`
    fn branch(&mut self, cond: Expr, a: usize, b: usize) {
        let then_b = self.block_of(vec![self.set_state(a as i64)]);
        let else_b = self.block_of(vec![self.set_state(b as i64)]);
        let s = self.expr_stmt(ExprKind::If {
            cond: Box::new(cond),
            then_branch: then_b,
            else_branch: Some(Box::new(ElseBranch::Block(else_b))),
        });
        self.emit(s);
        let c = self.cont();
        self.emit(c);
        self.cur = None;
    }

    fn block_of(&self, stmts: Vec<Stmt>) -> Block {
        Block {
            stmts,
            trailing: None,
            span: self.at(),
        }
    }

    fn block(&mut self, b: Block) -> Result<(), RavenError> {
        for s in b.stmts {
            self.stmt(s)?;
        }
        if let Some(t) = b.trailing {
            let span = t.span.clone();
            self.stmt(Stmt {
                kind: StmtKind::Expr(*t),
                span,
            })?;
        }
        Ok(())
    }

    fn stmt(&mut self, s: Stmt) -> Result<(), RavenError> {
        let span = s.span.clone();
        match s.kind {
            StmtKind::Let { name, ty, init, .. } => {
                self.hoist(&name, ty);
                if let Some(mut init) = init {
                    self.retarget_expr(&mut init, 0)?;
                    let a = self.assign(&name, init);
                    self.emit(a);
                }
                Ok(())
            }
            StmtKind::Yield(v) => match (v.span.clone(), v.into_kind()) {
                (span, ExprKind::NamedArg { name, value }) if name == "from" => {
                    let item = format!("__yield${}", crate::span::next_copy_id());
                    let lp = ExprKind::For {
                        pattern: Pattern {
                            kind: PatternKind::Ident(item.clone()),
                            span: self.at(),
                        },
                        iter: Box::new(*value),
                        body: self.block_of(vec![Stmt {
                            kind: StmtKind::Yield(ident(&item, &self.at())),
                            span: span.clone(),
                        }]),
                    };
                    self.expr(Expr { kind: lp, span })
                }
                (vspan, kind) => {
                    let mut v = Expr { kind, span: vspan };
                    self.retarget_expr(&mut v, 0)?;
                    let k = self.new_state();
                    let s = self.set_state(k as i64);
                    self.emit(s);
                    let r = self.ret(Some(v));
                    self.emit(r);
                    self.cur = Some(k);
                    Ok(())
                }
            },
            kind => {
                let s = Stmt { kind, span };
                if !stmt_yields(&s) {
                    let s = self.retarget(s)?;
                    self.emit(s);
                    return Ok(());
                }
                match s.kind {
                    StmtKind::Expr(e) => self.expr(e),
                    _ => Err(err("`yield` cannot appear here", &s.span)),
                }
            }
        }
    }

    /// A statement that yields somewhere inside.
    fn expr(&mut self, e: Expr) -> Result<(), RavenError> {
        let span = e.span.clone();
        match e.into_kind() {
            ExprKind::Block(b) => self.block(b),
            ExprKind::Paren(x) => self.expr(*x),
            ExprKind::If {
                mut cond,
                then_branch,
                else_branch,
            } => {
                self.retarget_expr(&mut cond, 0)?;
                let (t, f, join) = (self.new_state(), self.new_state(), self.new_state());
                self.branch(*cond, t, f);
                self.cur = Some(t);
                self.block(then_branch)?;
                self.goto(join);
                self.cur = Some(f);
                match else_branch.map(|b| *b) {
                    Some(ElseBranch::Block(b)) => self.block(b)?,
                    Some(ElseBranch::If(x)) => {
                        let s = x.span.clone();
                        self.stmt(Stmt {
                            kind: StmtKind::Expr(x),
                            span: s,
                        })?
                    }
                    None => {}
                }
                self.goto(join);
                self.cur = Some(join);
                Ok(())
            }
            ExprKind::While { mut cond, body } => {
                self.retarget_expr(&mut cond, 0)?;
                let (head, b, exit) = (self.new_state(), self.new_state(), self.new_state());
                self.goto(head);
                self.cur = Some(head);
                self.branch(*cond, b, exit);
                self.cur = Some(b);
                self.in_loop(exit, head, None, body)?;
                self.cur = Some(exit);
                Ok(())
            }
            ExprKind::Loop(body) => {
                let (head, exit) = (self.new_state(), self.new_state());
                self.goto(head);
                self.cur = Some(head);
                self.in_loop(exit, head, None, body)?;
                self.cur = Some(exit);
                Ok(())
            }
            ExprKind::For {
                pattern,
                iter,
                body,
            } => self.for_loop(pattern, *iter, body),
            ExprKind::Match { scrutinee, arms } => self.match_arms(*scrutinee, arms),
            _ => Err(err("`yield` cannot appear inside this expression", &span)),
        }
    }

    fn in_loop(
        &mut self,
        exit: usize,
        head: usize,
        made: Option<Made>,
        body: Block,
    ) -> Result<(), RavenError> {
        self.loops.push((exit, head, made));
        self.block(body)?;
        self.goto(head);
        self.loops.pop();
        Ok(())
    }

    fn bind_pattern(&mut self, pattern: &Pattern, value: Expr) -> Result<(), RavenError> {
        match &pattern.kind {
            PatternKind::Ident(n) => {
                self.hoist(n, None);
                let a = self.assign(n, value);
                self.emit(a);
                Ok(())
            }
            PatternKind::Wildcard => Ok(()),
            _ => Err(err(
                "this loop pattern is not supported in a generator; bind one name and unpack it inside the loop",
                &pattern.span,
            )),
        }
    }

    fn for_loop(&mut self, pattern: Pattern, iter: Expr, body: Block) -> Result<(), RavenError> {
        let (head, b, exit) = (self.new_state(), self.new_state(), self.new_state());
        let iter_span = iter.span.clone();
        let iter = match iter.into_kind() {
            ExprKind::MethodCall { receiver, name, .. } if name == "__for_iter" => *receiver,
            kind => Expr {
                kind,
                span: iter_span,
            },
        };
        let iter_span = iter.span.clone();
        let mut made = None;
        match iter.into_kind() {
            ExprKind::Range {
                start,
                end,
                inclusive,
            } => {
                let (mut start, mut end) = (*start, *end);
                self.retarget_expr(&mut start, 0)?;
                self.retarget_expr(&mut end, 0)?;
                let i = self.temp("i");
                let stop = self.temp("stop");
                let a = self.assign(&i, start);
                self.emit(a);
                let a = self.assign(&stop, end);
                self.emit(a);
                self.goto(head);
                self.cur = Some(head);
                let op = if inclusive {
                    crate::ast::BinaryOp::Le
                } else {
                    crate::ast::BinaryOp::Lt
                };
                let cond = binary(
                    op,
                    ident(&i, &self.at()),
                    ident(&stop, &self.at()),
                    &self.at(),
                );
                self.branch(cond, b, exit);
                self.cur = Some(b);
                self.bind_pattern(&pattern, ident(&i, &self.at()))?;
                let next = binary(
                    crate::ast::BinaryOp::Add,
                    ident(&i, &self.at()),
                    Expr {
                        kind: ExprKind::Int(1),
                        span: self.at(),
                    },
                    &self.at(),
                );
                let a = self.assign(&i, next);
                self.emit(a);
            }
            other => {
                let mut source = Expr {
                    kind: other,
                    span: iter_span,
                };
                self.retarget_expr(&mut source, 0)?;
                let src = self.temp("src");
                let it = self.temp("iter");
                let id = crate::span::next_copy_id() as i64;
                let source = method(source, "__gen_src", vec![self.int(id)], &self.at());
                let a = self.assign(&src, source);
                self.emit(a);
                let cursor = method(
                    ident(&src, &self.at()),
                    "__gen_iter",
                    Vec::new(),
                    &self.at(),
                );
                let a = self.assign(&it, cursor);
                self.emit(a);
                self.goto(head);
                self.cur = Some(head);
                // match it.next() { case Some(v) { x = v; __state = b } case None { __state = exit } }
                let v = format!("__gen_item${}", crate::span::next_copy_id());
                let mut some_body = Vec::new();
                match &pattern.kind {
                PatternKind::Ident(n) => {
                    self.hoist(n, None);
                    some_body.push(self.assign(n, ident(&v, &self.at())));
                }
                PatternKind::Wildcard => {}
                _ => {
                    return Err(err(
                        "this loop pattern is not supported in a generator; bind one name and unpack it inside the loop",
                        &pattern.span,
                    ))
                }
            }
                some_body.push(self.set_state(b as i64));
                let arms = vec![
                    arm(
                        Pattern {
                            kind: PatternKind::Tuple {
                                name: Some("Some".into()),
                                elements: vec![Pattern {
                                    kind: PatternKind::Ident(v),
                                    span: self.at(),
                                }],
                            },
                            span: self.at(),
                        },
                        self.block_of(some_body),
                        &self.at(),
                    ),
                    arm(
                        Pattern {
                            kind: PatternKind::Ident("None".into()),
                            span: self.at(),
                        },
                        self.block_of(vec![self.set_state(exit as i64)]),
                        &self.at(),
                    ),
                ];
                let next = method(ident(&it, &self.at()), "next", Vec::new(), &self.at());
                let m = self.expr_stmt(ExprKind::Match {
                    scrutinee: Box::new(next),
                    arms,
                });
                self.emit(m);
                let c = self.cont();
                self.emit(c);
                self.cur = Some(b);
                made = Some(Made { iter: it, id });
            }
        }
        self.in_loop(exit, head, made.clone(), body)?;
        self.cur = Some(exit);
        if let Some(it) = made {
            let s = self.close_iter(&it);
            self.emit(s);
        }
        Ok(())
    }

    fn close_iter(&self, made: &Made) -> Stmt {
        let it = ident(&made.iter, &self.at());
        let call = method(it, "__gen_close", vec![self.int(made.id)], &self.at());
        self.expr_stmt(call.into_kind())
    }

    /// Close the iterators of the loops entered after the first `base`.
    fn close_loops(&self, base: usize) -> Vec<Stmt> {
        let inner = self.loops.iter().skip(base).rev();
        inner
            .filter_map(|l| l.2.as_ref())
            .map(|it| self.close_iter(it))
            .collect()
    }

    fn int(&self, v: i64) -> Expr {
        Expr {
            kind: ExprKind::Int(v),
            span: self.at(),
        }
    }

    fn match_arms(&mut self, mut scrutinee: Expr, arms: Vec<MatchArm>) -> Result<(), RavenError> {
        self.retarget_expr(&mut scrutinee, 0)?;
        let subject = self.temp("subject");
        let a = self.assign(&subject, scrutinee);
        self.emit(a);
        let join = self.new_state();
        let mut new_arms = Vec::new();
        let mut bodies = Vec::new();
        for mut a in arms {
            let k = self.new_state();
            let mut names = Vec::new();
            super::desugar::pattern_bindings(&a.pattern, &mut names);
            let map: Vec<(String, String)> = names
                .iter()
                .map(|n| (n.clone(), format!("{n}$arm")))
                .collect();
            rename_with(&mut a.pattern, &map);
            if let Some(g) = &mut a.guard {
                rename_idents(g, &map);
            }
            let mut copy = Vec::new();
            for (old, new) in &map {
                self.hoist(old, None);
                copy.push(self.assign(old, ident(new, &self.at())));
            }
            copy.push(self.set_state(k as i64));
            new_arms.push(MatchArm {
                pattern: a.pattern,
                guard: a.guard,
                body: Expr {
                    kind: ExprKind::Block(self.block_of(copy)),
                    span: self.at(),
                },
                span: a.span,
            });
            bodies.push((k, a.body));
        }
        let m = self.expr_stmt(ExprKind::Match {
            scrutinee: Box::new(ident(&subject, &self.at())),
            arms: new_arms,
        });
        self.emit(m);
        let c = self.cont();
        self.emit(c);
        for (k, body) in bodies {
            self.cur = Some(k);
            let span = body.span.clone();
            self.stmt(Stmt {
                kind: StmtKind::Expr(body),
                span,
            })?;
            self.goto(join);
        }
        self.cur = Some(join);
        Ok(())
    }

    /// A statement with no `yield`: its `break`, `continue` and `return`
    /// that leave a cut loop or the generator become jumps between states.
    fn retarget(&mut self, mut s: Stmt) -> Result<Stmt, RavenError> {
        let mut block = self.block_of(vec![s.clone()]);
        self.retarget_block(&mut block, 0)?;
        if block.stmts.len() == 1 {
            s = block.stmts.pop().expect("one statement");
            return Ok(s);
        }
        let span = s.span.clone();
        Ok(Stmt {
            kind: StmtKind::Expr(Expr {
                kind: ExprKind::Block(block),
                span: span.clone(),
            }),
            span,
        })
    }

    fn retarget_block(&mut self, b: &mut Block, depth: usize) -> Result<(), RavenError> {
        for s in &mut b.stmts {
            let jump = match &s.kind {
                StmtKind::Break(None) if depth == 0 => self.loops.last().map(|l| l.0),
                StmtKind::Continue if depth == 0 => self.loops.last().map(|l| l.1),
                StmtKind::Break(Some(_)) if depth == 0 && !self.loops.is_empty() => {
                    return Err(err(
                        "`break` with a value is not supported in a generator",
                        &s.span,
                    ))
                }
                StmtKind::Return(Some(_)) => {
                    return Err(err(
                        "a generator ends with a bare `return`, not `return value`",
                        &s.span,
                    ))
                }
                StmtKind::Defer(_) => {
                    return Err(err("`defer` is not supported in a generator", &s.span))
                }
                _ => None,
            };
            if let Some(k) = jump {
                let stmts = vec![self.set_state(k as i64), self.cont()];
                *s = self.expr_stmt(ExprKind::Block(self.block_of(stmts)));
                continue;
            }
            match scope_marker(s) {
                Some(("__gen_scope", id)) => {
                    self.scopes.push((id, self.loops.len()));
                    continue;
                }
                Some(("__gen_close_to", id)) => {
                    let open = self.scopes.iter().rev().find(|(i, _)| *i == id);
                    let closes = self.close_loops(open.map_or(0, |o| o.1));
                    let mut stmts = vec![s.clone()];
                    stmts.extend(closes);
                    *s = self.expr_stmt(ExprKind::Block(self.block_of(stmts)));
                    continue;
                }
                _ => {}
            }
            if matches!(s.kind, StmtKind::Return(None)) {
                let mut stmts = self.close_loops(0);
                stmts.extend([self.set_state(-1), self.ret(None)]);
                *s = self.expr_stmt(ExprKind::Block(self.block_of(stmts)));
                continue;
            }
            if matches!(s.kind, StmtKind::Fun(_)) {
                continue;
            }
            let mut res = Ok(());
            each_stmt_child(s, &mut |c| {
                if res.is_ok() {
                    res = match c {
                        Child::Expr(e) => self.retarget_expr(e, depth),
                        Child::Block(b) => self.retarget_block(b, depth),
                    };
                }
            });
            res?;
        }
        if let Some(t) = &mut b.trailing {
            self.retarget_expr(t, depth)?;
        }
        Ok(())
    }

    fn retarget_expr(&mut self, e: &mut Expr, depth: usize) -> Result<(), RavenError> {
        crate::stack::guard(|| self.retarget_expr_inner(e, depth))
    }

    fn retarget_expr_inner(&mut self, e: &mut Expr, depth: usize) -> Result<(), RavenError> {
        if matches!(e.kind, ExprKind::Lambda { .. }) {
            return Ok(());
        }
        let inner = if matches!(
            e.kind,
            ExprKind::While { .. } | ExprKind::Loop(_) | ExprKind::For { .. }
        ) {
            depth + 1
        } else {
            depth
        };
        let mut res = Ok(());
        each_child(e, &mut |c| {
            if res.is_ok() {
                res = match c {
                    Child::Expr(x) => self.retarget_expr(x, inner),
                    Child::Block(b) => self.retarget_block(b, inner),
                };
            }
        });
        res
    }

    /// `() => { let live = __state > 0; __closing = true; ...; live }`:
    /// whether the body has to be resumed to clean up. A body that has not
    /// started yet is marked as finished instead.
    fn stop_closure(&self) -> Expr {
        let live = binary(
            crate::ast::BinaryOp::Gt,
            ident(STATE, &self.at()),
            Expr {
                kind: ExprKind::Int(0),
                span: self.at(),
            },
            &self.at(),
        );
        let yes = Expr {
            kind: ExprKind::Bool(true),
            span: self.at(),
        };
        let no = Expr {
            kind: ExprKind::Bool(false),
            span: self.at(),
        };
        let ret = |v: Expr| Stmt {
            kind: StmtKind::Return(Some(v)),
            span: self.at(),
        };
        let resume = self.expr_stmt(ExprKind::If {
            cond: Box::new(live),
            then_branch: self.block_of(vec![self.assign(CLOSING, yes.clone()), ret(yes)]),
            else_branch: None,
        });
        Expr {
            kind: ExprKind::Lambda {
                params: Vec::new(),
                ret: Some(named("Bool", Vec::new(), &self.at())),
                body: LambdaBody::Block(self.block_of(vec![resume, self.set_state(-1), ret(no)])),
                params_inferred: false,
            },
            span: self.at(),
        }
    }

    /// The function body: the moved-up locals, the state, the `step`
    /// closure, and the `__Gen` around it.
    fn assemble(mut self, elem: &Type) -> Block {
        let at = self.at();
        // A state that runs off its end finishes the generator.
        for st in &mut self.states {
            let ends = matches!(
                st.last().map(|s| &s.kind),
                Some(StmtKind::Continue) | Some(StmtKind::Return(_))
            );
            if !ends {
                st.push(Stmt {
                    kind: StmtKind::Assign {
                        target: ident(STATE, &at),
                        op: crate::ast::AssignOp::Assign,
                        value: Expr {
                            kind: ExprKind::Int(-1),
                            span: at.clone(),
                        },
                    },
                    span: at.clone(),
                });
                st.push(Stmt {
                    kind: StmtKind::Return(Some(ident("None", &at))),
                    span: at.clone(),
                });
            }
        }
        let states = std::mem::take(&mut self.states);
        let mut arms: Vec<MatchArm> = states
            .into_iter()
            .enumerate()
            .map(|(k, stmts)| {
                arm(
                    Pattern {
                        kind: PatternKind::Literal(LiteralPattern::Int(k as i64)),
                        span: self.at(),
                    },
                    self.block_of(stmts),
                    &self.at(),
                )
            })
            .collect();
        arms.push(arm(
            Pattern {
                kind: PatternKind::Wildcard,
                span: self.at(),
            },
            self.block_of(vec![self.ret(None)]),
            &self.at(),
        ));
        let dispatch = self.expr_stmt(ExprKind::Match {
            scrutinee: Box::new(ident(STATE, &self.at())),
            arms,
        });
        let body = self.block_of(vec![
            self.expr_stmt(ExprKind::Loop(self.block_of(vec![dispatch]))),
            self.ret(None),
        ]);
        let step = Expr {
            kind: ExprKind::Lambda {
                params: Vec::new(),
                ret: Some(named("Option", vec![copy_type(elem)], &at)),
                body: LambdaBody::Block(body),
                params_inferred: false,
            },
            span: self.at(),
        };
        let mut stmts = std::mem::take(&mut self.hoisted);
        stmts.push(Stmt {
            kind: StmtKind::Let {
                name: STATE.into(),
                ty: None,
                init: Some(Expr {
                    kind: ExprKind::Int(0),
                    span: self.at(),
                }),
                mutable: true,
            },
            span: self.at(),
        });
        let stop = if self.closes {
            stmts.push(Stmt {
                kind: StmtKind::Let {
                    name: CLOSING.into(),
                    ty: None,
                    init: Some(Expr {
                        kind: ExprKind::Bool(false),
                        span: self.at(),
                    }),
                    mutable: true,
                },
                span: self.at(),
            });
            call("Some", vec![self.stop_closure()], &self.at())
        } else {
            ident("None", &self.at())
        };
        let gen = Expr {
            kind: ExprKind::StructLit {
                name: "__Gen".into(),
                generics: vec![copy_type(elem)],
                fields: vec![
                    FieldInit {
                        name: "step".into(),
                        value: step,
                        span: self.at(),
                    },
                    FieldInit {
                        name: "stop".into(),
                        value: stop,
                        span: self.at(),
                    },
                ],
            },
            span: self.at(),
        };
        stmts.push(Stmt {
            kind: StmtKind::Return(Some(gen)),
            span: self.at(),
        });
        self.block_of(stmts)
    }
}

fn arm(pattern: Pattern, body: Block, span: &Span) -> MatchArm {
    MatchArm {
        pattern,
        guard: None,
        body: Expr {
            kind: ExprKind::Block(body),
            span: span.clone(),
        },
        span: span.clone(),
    }
}

fn rename_idents(e: &mut Expr, map: &[(String, String)]) {
    crate::stack::guard(|| rename_idents_inner(e, map))
}

fn rename_idents_inner(e: &mut Expr, map: &[(String, String)]) {
    if let ExprKind::Ident { name, .. } = &mut e.kind {
        if let Some((_, new)) = map.iter().find(|(o, _)| o == name) {
            *name = new.clone();
        }
        return;
    }
    each_child(e, &mut |c| match c {
        Child::Expr(x) => rename_idents(x, map),
        Child::Block(b) => {
            for s in &mut b.stmts {
                each_stmt_child(s, &mut |c| {
                    if let Child::Expr(x) = c {
                        rename_idents(x, map);
                    }
                });
            }
            if let Some(t) = &mut b.trailing {
                rename_idents(t, map);
            }
        }
    });
}

fn binary(op: crate::ast::BinaryOp, lhs: Expr, rhs: Expr, span: &Span) -> Expr {
    Expr {
        kind: ExprKind::Binary {
            op,
            lhs: Box::new(lhs),
            rhs: Box::new(rhs),
        },
        span: span.clone(),
    }
}

fn ident(name: &str, span: &Span) -> Expr {
    super::desugar::ident(name, span)
}

fn method(receiver: Expr, name: &str, args: Vec<Expr>, span: &Span) -> Expr {
    super::desugar::method(receiver, name, args, span)
}

fn call(name: &str, args: Vec<Expr>, span: &Span) -> Expr {
    Expr {
        kind: ExprKind::Call {
            callee: Box::new(ident(name, &span.in_copy(crate::span::next_copy_id()))),
            args,
        },
        span: span.clone(),
    }
}
