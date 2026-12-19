//! Python statement forms lowered to core AST: a script's top-level
//! statements, `for`/`while` ... `else`, the walrus `:=`, chained
//! assignment, `pass`, and `let a, *rest = xs`.

use crate::ast::visit;
use crate::ast::{
    AssignOp, BinaryOp, Block, Decl, DeclKind, ElseBranch, Expr, ExprKind, File, Function,
    FunctionBody, Pattern, PatternKind, Stmt, StmtKind, UnaryOp,
};
use crate::error::{ParseError, RavenError};
use crate::span::Span;
use std::collections::{HashMap, HashSet};

fn at(s: &Span) -> Span {
    s.in_copy(crate::span::next_copy_id())
}

fn ident(name: &str, span: &Span) -> Expr {
    Expr {
        kind: ExprKind::Ident {
            name: name.to_string(),
            generics: Vec::new(),
        },
        span: at(span),
    }
}

fn int(n: i64, span: &Span) -> Expr {
    Expr {
        kind: ExprKind::Int(n),
        span: at(span),
    }
}

fn method(receiver: Expr, name: &str, args: Vec<Expr>, span: &Span) -> Expr {
    Expr {
        kind: ExprKind::MethodCall {
            receiver: Box::new(receiver),
            name: name.to_string(),
            generics: Vec::new(),
            args,
        },
        span: at(span),
    }
}

fn let_stmt(name: &str, init: Expr, mutable: bool, span: &Span) -> Stmt {
    Stmt {
        kind: StmtKind::Let {
            name: name.to_string(),
            ty: None,
            init: Some(init),
            mutable,
        },
        span: at(span),
    }
}

fn assign(target: Expr, value: Expr, span: &Span) -> Stmt {
    Stmt {
        kind: StmtKind::Assign {
            target,
            op: AssignOp::Assign,
            value,
        },
        span: at(span),
    }
}

/// How the REPL compiles an input: every top-level binding becomes a module
/// variable, so the next input can read it, and with `echo` each bare
/// expression statement prints its value.
#[derive(Clone, Copy, Debug)]
pub struct ReplScript {
    pub echo: bool,
}

thread_local! {
    static REPL_SCRIPT: std::cell::Cell<Option<ReplScript>> = const { std::cell::Cell::new(None) };
}

/// Parse the next entry file as a REPL input, or (with `None`) normally.
pub fn set_repl_script(mode: Option<ReplScript>) {
    REPL_SCRIPT.with(|c| c.set(mode));
}

/// The REPL's function that prints a bare expression's value.
pub const REPL_SHOW_FN: &str = "__repl_show";

fn err(msg: &str, span: &Span) -> RavenError {
    RavenError::parse(ParseError::Custom(msg.into()), span.clone())
}

/// Gather a script's top-level statements, in order, into `fun main()`.
pub(super) fn script_main(file: &mut File) -> Result<(), RavenError> {
    let repl = REPL_SCRIPT.with(|c| c.get());
    if !file.items.iter().any(|d| match &d.kind {
        DeclKind::Stmt(_) => true,
        DeclKind::Let(l) => repl.is_some() && l.init.is_some(),
        _ => false,
    }) {
        return Ok(());
    }
    // A top-level binding with no written type that a function or method
    // reads becomes a module variable, initialized in order with the
    // statements around it. One that a constant reads (evaluated before the
    // script runs) or that is bound twice keeps its old form, and the rest
    // stay locals of the script body.
    let mut used = HashSet::new();
    let mut early = HashSet::new();
    let mut bound: HashMap<String, usize> = HashMap::new();
    for d in &mut file.items {
        match &mut d.kind {
            DeclKind::Stmt(Stmt {
                kind: StmtKind::LetTuple { pattern, .. },
                ..
            }) => {
                let mut names = Vec::new();
                pattern_names(pattern, &mut names);
                for n in names {
                    *bound.entry(n).or_default() += 1;
                }
            }
            DeclKind::Stmt(_) => {}
            DeclKind::Let(l) => {
                *bound.entry(l.name.clone()).or_default() += 1;
                if !promotable(l) {
                    scan_item(d, &mut used, &mut early);
                }
            }
            _ => scan_item(d, &mut used, &mut early),
        }
    }
    if repl.is_some() {
        // What an initializer that stays before the script reads must stay
        // there too, initialized before it.
        loop {
            let mut reads = HashSet::new();
            for d in &mut file.items {
                if let DeclKind::Let(l) = &mut d.kind {
                    if early.contains(&l.name) {
                        if let Some(init) = &mut l.init {
                            visit::expr(init, &mut record(&mut reads));
                        }
                    }
                }
            }
            let before = early.len();
            early.extend(reads);
            if early.len() == before {
                break;
            }
        }
    }
    let promote: HashSet<String> = if repl.is_some() {
        bound
            .iter()
            .filter(|(n, c)| **c == 1 && !early.contains(*n))
            .map(|(n, _)| n.clone())
            .collect()
    } else {
        used.into_iter()
            .filter(|n| !early.contains(n) && bound.get(n) == Some(&1))
            .collect()
    };
    let mut stmts = Vec::new();
    let mut items = Vec::with_capacity(file.items.len());
    let mut inits = Vec::new();
    for d in std::mem::take(&mut file.items) {
        match d.kind {
            DeclKind::Stmt(mut s) => {
                let mut globals = Vec::new();
                if let StmtKind::LetTuple {
                    pattern, mutable, ..
                } = &mut s.kind
                {
                    rename_used(pattern, &promote, &mut globals);
                    for (name, _, span) in &globals {
                        items.push(global(name, None, *mutable, span));
                    }
                }
                if repl.is_some_and(|r| r.echo) {
                    if let StmtKind::Expr(e) = s.kind {
                        let span = e.span.clone();
                        let callee = ident(REPL_SHOW_FN, &span);
                        s.kind = StmtKind::Expr(Expr {
                            kind: ExprKind::Call {
                                callee: Box::new(callee),
                                args: vec![e],
                            },
                            span: at(&span),
                        });
                        s.span = at(&s.span);
                    }
                }
                stmts.push(s);
                for (name, temp, span) in globals {
                    let target = ident(&name, &span);
                    inits.push(target.span.clone());
                    stmts.push(assign(target, ident(&temp, &span), &span));
                }
            }
            DeclKind::Let(mut l)
                if (promotable(&l) || (repl.is_some() && l.init.is_some()))
                    && !early.contains(&l.name) =>
            {
                let init = l.init.take().expect("promotable has an initializer");
                if promote.contains(&l.name) {
                    let target = ident(&l.name, &l.span);
                    inits.push(target.span.clone());
                    stmts.push(assign(target, init, &d.span));
                    items.push(Decl {
                        kind: DeclKind::Let(l),
                        span: d.span,
                    });
                } else {
                    stmts.push(Stmt {
                        kind: StmtKind::Let {
                            name: l.name,
                            ty: l.ty,
                            init: Some(init),
                            mutable: l.mutable,
                        },
                        span: d.span,
                    });
                }
            }
            _ => items.push(d),
        }
    }
    let Some(first) = stmts.first().map(|s| s.span.clone()) else {
        // A REPL input whose bindings all stay before the script still
        // needs an entry, which runs their initializers.
        if repl.is_some() {
            items.push(Decl {
                kind: DeclKind::Function(Function {
                    name: "main".into(),
                    generics: Vec::new(),
                    params: Vec::new(),
                    ret: None,
                    body: FunctionBody::Block(Block {
                        stmts: Vec::new(),
                        trailing: None,
                        span: file.span.clone(),
                    }),
                    span: file.span.clone(),
                }),
                span: file.span.clone(),
            });
        }
        file.items = items;
        return Ok(());
    };
    if items
        .iter()
        .any(|d| matches!(&d.kind, DeclKind::Function(f) if f.name == "main"))
    {
        return Err(err(
            "a file with top-level statements cannot also define `fun main`; move the statements into `main`, or drop `main`",
            &first,
        ));
    }
    let span = merge(&first, &stmts[stmts.len() - 1].span);
    items.push(Decl {
        kind: DeclKind::Function(Function {
            name: "main".into(),
            generics: Vec::new(),
            params: Vec::new(),
            ret: None,
            body: FunctionBody::Block(Block {
                stmts,
                trailing: None,
                span: span.clone(),
            }),
            span: span.clone(),
        }),
        span,
    });
    file.items = items;
    file.script = Some(first);
    file.script_inits = inits;
    Ok(())
}

/// A module `let` with no written type and a non-literal initializer, which
/// a module variable cannot type on its own. A literal or annotated one keeps
/// its old form: set before the script runs, and inlined where constant.
fn promotable(l: &crate::ast::LetDecl) -> bool {
    l.ty.is_none() && l.init.as_ref().is_some_and(|e| !is_literal(e))
}

/// Record the names `d` reads: from function and method bodies into `used`,
/// and from initializers evaluated before the script runs into `early`.
fn scan_item(d: &mut Decl, used: &mut HashSet<String>, early: &mut HashSet<String>) {
    match &mut d.kind {
        DeclKind::Const(c) => return visit::expr(&mut c.value, &mut record(early)),
        DeclKind::Let(l) => {
            if let Some(init) = &mut l.init {
                visit::expr(init, &mut record(early));
            }
            return;
        }
        DeclKind::Struct(s) => {
            for c in &mut s.consts {
                visit::expr(&mut c.value, &mut record(early));
            }
            for n in &mut s.nested {
                scan_item(n, used, early);
            }
        }
        DeclKind::Enum(e) => {
            for m in &mut e.methods {
                visit::exprs_in_fn(m, &mut record(used));
            }
            return;
        }
        _ => {}
    }
    visit::exprs_in_decl(d, &mut record(used));
}

fn record(set: &mut HashSet<String>) -> impl FnMut(&mut Expr) + '_ {
    |e: &mut Expr| {
        if let ExprKind::Ident { name, .. } = &e.kind {
            set.insert(name.clone());
        }
    }
}

fn pattern_names(p: &Pattern, out: &mut Vec<String>) {
    match &p.kind {
        PatternKind::Ident(n) => out.push(n.clone()),
        PatternKind::As { pattern, name, .. } => {
            out.push(name.clone());
            pattern_names(pattern, out);
        }
        PatternKind::Tuple { elements, .. } => elements.iter().for_each(|e| pattern_names(e, out)),
        PatternKind::List {
            prefix,
            rest,
            suffix,
        } => {
            prefix
                .iter()
                .chain(suffix.iter())
                .chain(rest.as_deref())
                .for_each(|e| pattern_names(e, out));
        }
        PatternKind::Struct { fields, .. } => {
            for f in fields {
                match &f.pattern {
                    Some(inner) => pattern_names(inner, out),
                    None => out.push(f.name.clone()),
                }
            }
        }
        PatternKind::Or(alts) => alts.iter().for_each(|a| pattern_names(a, out)),
        _ => {}
    }
}

fn is_literal(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Int(_)
        | ExprKind::Float(_)
        | ExprKind::Bool(_)
        | ExprKind::Char(_)
        | ExprKind::Str(_)
        | ExprKind::BlockStr(_) => true,
        ExprKind::Paren(inner) => is_literal(inner),
        ExprKind::Unary {
            op: UnaryOp::Neg,
            operand,
        } => matches!(operand.kind, ExprKind::Int(_) | ExprKind::Float(_)),
        _ => false,
    }
}

fn global(name: &str, ty: Option<crate::ast::Type>, mutable: bool, span: &Span) -> Decl {
    Decl {
        kind: DeclKind::Let(crate::ast::LetDecl {
            name: name.to_string(),
            ty,
            init: None,
            mutable,
            span: span.clone(),
        }),
        span: span.clone(),
    }
}

/// Rename each name `used` holds that `p` binds to a fresh local, recording
/// `(name, local, span)` so the script can copy the local into the module
/// variable.
fn rename_used(p: &mut Pattern, used: &HashSet<String>, out: &mut Vec<(String, String, Span)>) {
    fn fresh(name: &str, span: &Span, out: &mut Vec<(String, String, Span)>) -> String {
        let temp = format!("__script${}", crate::span::next_copy_id());
        out.push((name.to_string(), temp.clone(), span.clone()));
        temp
    }
    match &mut p.kind {
        PatternKind::Ident(name) if used.contains(name.as_str()) => {
            *name = fresh(name, &p.span, out);
        }
        PatternKind::As {
            pattern,
            name,
            name_span,
        } => {
            if used.contains(name.as_str()) {
                *name = fresh(name, name_span, out);
            }
            rename_used(pattern, used, out);
        }
        PatternKind::Tuple { elements, .. } => {
            for e in elements {
                rename_used(e, used, out);
            }
        }
        PatternKind::List {
            prefix,
            rest,
            suffix,
        } => {
            for e in prefix.iter_mut().chain(suffix.iter_mut()) {
                rename_used(e, used, out);
            }
            if let Some(r) = rest {
                rename_used(r, used, out);
            }
        }
        PatternKind::Struct { fields, .. } => {
            for f in fields {
                match &mut f.pattern {
                    Some(inner) => rename_used(inner, used, out),
                    None if used.contains(f.name.as_str()) => {
                        let temp = fresh(&f.name, &f.span, out);
                        f.pattern = Some(Pattern {
                            kind: PatternKind::Ident(temp),
                            span: f.span.clone(),
                        });
                    }
                    None => {}
                }
            }
        }
        _ => {}
    }
}

fn merge(a: &Span, b: &Span) -> Span {
    if a.file == b.file {
        super::merge_spans(a, b)
    } else {
        a.clone()
    }
}

/// Lower `for`/`while` ... `else` and the walrus in every declaration.
pub(super) fn lower_loops_and_walrus(items: &mut [Decl]) -> Result<(), RavenError> {
    for decl in items.iter_mut() {
        visit::walk_decl(decl, &mut lower_loop_else, &mut |_| {});
    }
    let mut error = None;
    for decl in items.iter_mut() {
        visit::walk_decl(
            decl,
            &mut |e: &mut Expr| {
                if let Err(x) = walrus_in_expr(e) {
                    error.get_or_insert(x);
                }
            },
            &mut |_| {},
        );
    }
    for decl in items.iter_mut() {
        visit::walk_decl(decl, &mut |_| {}, &mut |b: &mut Block| {
            if let Err(x) = walrus_in_block(b) {
                error.get_or_insert(x);
            }
        });
    }
    if let Some(e) = error {
        return Err(e);
    }
    let mut left = None;
    for decl in items.iter_mut() {
        visit::walk_decl(
            decl,
            &mut |e: &mut Expr| {
                if matches!(e.kind, ExprKind::Walrus { .. }) {
                    left.get_or_insert(e.span.clone());
                }
            },
            &mut |_| {},
        );
    }
    match left {
        Some(span) => Err(err(
            "`(name := value)` works in the condition of `if`, `elif` and `while`, and in an expression a statement starts with; bind the value with `let` first",
            &span,
        )),
        None => Ok(()),
    }
}

/// `loop-with-else` as
/// `{ var broke = false; <loop, each break setting broke>; if not broke { else } }`.
fn lower_loop_else(e: &mut Expr) {
    if !matches!(e.kind, ExprKind::LoopElse { .. }) {
        return;
    }
    let span = e.span.clone();
    let ExprKind::LoopElse {
        mut looped,
        else_block,
    } = std::mem::replace(&mut e.kind, ExprKind::Bool(false))
    else {
        unreachable!()
    };
    let flag = format!("__broke${}", crate::span::next_copy_id());
    match &mut looped.kind {
        ExprKind::While { body, .. } | ExprKind::For { body, .. } => mark_breaks(body, &flag),
        _ => {}
    }
    let bool_lit = |b: bool| Expr {
        kind: ExprKind::Bool(b),
        span: at(&span),
    };
    let check = Expr {
        kind: ExprKind::If {
            cond: Box::new(Expr {
                kind: ExprKind::Unary {
                    op: UnaryOp::Not,
                    operand: Box::new(ident(&flag, &span)),
                },
                span: at(&span),
            }),
            then_branch: else_block,
            else_branch: None,
        },
        span: at(&span),
    };
    let looped_span = looped.span.clone();
    e.kind = ExprKind::Block(Block {
        stmts: vec![
            let_stmt(&flag, bool_lit(false), true, &span),
            Stmt {
                kind: StmtKind::Expr(*looped),
                span: looped_span,
            },
            Stmt {
                kind: StmtKind::Expr(check),
                span: at(&span),
            },
        ],
        trailing: None,
        span: at(&span),
    });
}

/// Make each `break` of this loop (not of a nested loop or closure) set `flag`.
fn mark_breaks(b: &mut Block, flag: &str) {
    for s in &mut b.stmts {
        match &mut s.kind {
            StmtKind::Break(None) => {
                let span = s.span.clone();
                s.kind = StmtKind::Expr(Expr {
                    kind: ExprKind::Block(Block {
                        stmts: vec![
                            assign(
                                ident(flag, &span),
                                Expr {
                                    kind: ExprKind::Bool(true),
                                    span: at(&span),
                                },
                                &span,
                            ),
                            Stmt {
                                kind: StmtKind::Break(None),
                                span: span.clone(),
                            },
                        ],
                        trailing: None,
                        span: at(&span),
                    }),
                    span: at(&span),
                });
            }
            StmtKind::Expr(x) => mark_breaks_expr(x, flag),
            StmtKind::Let { init: Some(x), .. } => mark_breaks_expr(x, flag),
            StmtKind::Assign { value, .. } => mark_breaks_expr(value, flag),
            _ => {}
        }
    }
    if let Some(t) = &mut b.trailing {
        mark_breaks_expr(t, flag);
    }
}

fn mark_breaks_expr(e: &mut Expr, flag: &str) {
    match &mut e.kind {
        ExprKind::Block(b) => mark_breaks(b, flag),
        ExprKind::Paren(x) => mark_breaks_expr(x, flag),
        ExprKind::If {
            then_branch,
            else_branch,
            ..
        }
        | ExprKind::IfLet {
            then_branch,
            else_branch,
            ..
        } => {
            mark_breaks(then_branch, flag);
            if let Some(eb) = else_branch {
                match &mut **eb {
                    ElseBranch::Block(b) => mark_breaks(b, flag),
                    ElseBranch::If(x) => mark_breaks_expr(x, flag),
                }
            }
        }
        ExprKind::Match { arms, .. } => {
            for arm in arms {
                mark_breaks_expr(&mut arm.body, flag);
            }
        }
        _ => {}
    }
}

fn has_walrus(e: &mut Expr) -> bool {
    let mut found = false;
    visit::expr(e, &mut |x: &mut Expr| {
        found |= matches!(x.kind, ExprKind::Walrus { .. });
    });
    found
}

/// `while C[n := v] { B }` as `loop { let n = v; if not C[n] { break }; B }`,
/// and `elif C[n := v]` as `else { let n = v; if C[n] ... }`.
fn walrus_in_expr(e: &mut Expr) -> Result<(), RavenError> {
    match &mut e.kind {
        ExprKind::While { cond, .. } => {
            if !has_walrus(cond) {
                return Ok(());
            }
            let mut lets = Vec::new();
            hoist(cond, &mut lets, &mut false)?;
            let span = e.span.clone();
            let ExprKind::While { cond, body } =
                std::mem::replace(&mut e.kind, ExprKind::Bool(false))
            else {
                unreachable!()
            };
            let exit = Expr {
                kind: ExprKind::If {
                    cond: Box::new(Expr {
                        kind: ExprKind::Unary {
                            op: UnaryOp::Not,
                            operand: Box::new(Expr {
                                span: at(&cond.span),
                                kind: ExprKind::Paren(cond),
                            }),
                        },
                        span: at(&span),
                    }),
                    then_branch: Block {
                        stmts: vec![Stmt {
                            kind: StmtKind::Break(None),
                            span: at(&span),
                        }],
                        trailing: None,
                        span: at(&span),
                    },
                    else_branch: None,
                },
                span: at(&span),
            };
            lets.push(Stmt {
                kind: StmtKind::Expr(exit),
                span: at(&span),
            });
            let mut stmts = lets;
            let mut body = body;
            stmts.append(&mut body.stmts);
            e.kind = ExprKind::Loop(Block {
                stmts,
                trailing: body.trailing,
                span: body.span,
            });
        }
        ExprKind::If {
            else_branch: Some(eb),
            ..
        } => {
            if let ElseBranch::If(x) = &mut **eb {
                if let ExprKind::If { cond, .. } = &mut x.kind {
                    if has_walrus(cond) {
                        let mut lets = Vec::new();
                        hoist(cond, &mut lets, &mut false)?;
                        let inner = std::mem::replace(
                            x,
                            Expr {
                                kind: ExprKind::Bool(false),
                                span: x.span.clone(),
                            },
                        );
                        let span = inner.span.clone();
                        **eb = ElseBranch::Block(Block {
                            stmts: lets,
                            trailing: Some(Box::new(inner)),
                            span: at(&span),
                        });
                    }
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// Hoist the walrus in the expression a statement starts with to `let`s
/// placed just before the statement.
fn walrus_in_block(b: &mut Block) -> Result<(), RavenError> {
    let mut out = Vec::with_capacity(b.stmts.len());
    for mut s in std::mem::take(&mut b.stmts) {
        let mut lets = Vec::new();
        let head = match &mut s.kind {
            StmtKind::Expr(e) | StmtKind::Return(Some(e)) => Some(e),
            StmtKind::Let { init: Some(e), .. } => Some(e),
            StmtKind::LetTuple { init, .. } => Some(init),
            StmtKind::Assign { value, .. } => Some(value),
            StmtKind::ChainAssign { value, .. } => Some(value),
            _ => None,
        };
        if let Some(e) = head {
            if has_walrus(e) {
                hoist(e, &mut lets, &mut false)?;
            }
        }
        out.append(&mut lets);
        out.push(s);
    }
    b.stmts = out;
    if let Some(t) = &mut b.trailing {
        if has_walrus(t) {
            let mut lets = Vec::new();
            hoist(t, &mut lets, &mut false)?;
            b.stmts.append(&mut lets);
        }
    }
    Ok(())
}

/// Walk `e` in evaluation order and move each `(n := v)` out to `let n = v`.
/// `effect` is set once code with side effects has run, after which a walrus
/// would run out of order.
fn hoist(e: &mut Expr, lets: &mut Vec<Stmt>, effect: &mut bool) -> Result<(), RavenError> {
    match &mut e.kind {
        ExprKind::Walrus { .. } => {
            if *effect {
                return Err(err(
                    "this `:=` would run before code to its left; bind the value with `let` on the line before",
                    &e.span,
                ));
            }
            let span = e.span.clone();
            let ExprKind::Walrus { name, mut value } =
                std::mem::replace(&mut e.kind, ExprKind::Bool(false))
            else {
                unreachable!()
            };
            hoist(&mut value, lets, effect)?;
            lets.push(let_stmt(&name, *value, true, &span));
            *e = ident(&name, &span);
        }
        ExprKind::Binary {
            op: BinaryOp::And | BinaryOp::Or,
            lhs,
            rhs,
        } => {
            hoist(lhs, lets, effect)?;
            if has_walrus(rhs) {
                return Err(err(
                    "a `:=` on the right of `and`/`or` runs only sometimes; bind the value with `let` first",
                    &rhs.span,
                ));
            }
            *effect |= super::stmt::has_effects(rhs);
        }
        ExprKind::Binary { lhs, rhs, .. } => {
            hoist(lhs, lets, effect)?;
            hoist(rhs, lets, effect)?;
        }
        ExprKind::Unary { operand, .. } => hoist(operand, lets, effect)?,
        ExprKind::Paren(x) => hoist(x, lets, effect)?,
        ExprKind::Field { receiver, .. } => hoist(receiver, lets, effect)?,
        ExprKind::NamedArg { value, .. } => hoist(value, lets, effect)?,
        ExprKind::Call { callee, args } => {
            hoist(callee, lets, effect)?;
            for a in args {
                hoist(a, lets, effect)?;
            }
            *effect = true;
        }
        ExprKind::MethodCall { receiver, args, .. } => {
            hoist(receiver, lets, effect)?;
            for a in args {
                hoist(a, lets, effect)?;
            }
            *effect = true;
        }
        ExprKind::Index { receiver, index } => {
            hoist(receiver, lets, effect)?;
            hoist(index, lets, effect)?;
            *effect = true;
        }
        ExprKind::Tuple(items) | ExprKind::Array(items) => {
            for x in items {
                hoist(x, lets, effect)?;
            }
        }
        ExprKind::If { cond, .. } => {
            hoist(cond, lets, effect)?;
            *effect = true;
        }
        _ => *effect |= super::stmt::has_effects(e),
    }
    Ok(())
}

/// Expand `a = b = v` and drop `pass`.
pub(super) fn chain_assign_and_pass(b: &mut Block) {
    if !b
        .stmts
        .iter()
        .any(|s| matches!(s.kind, StmtKind::ChainAssign { .. } | StmtKind::Pass))
    {
        return;
    }
    let mut out = Vec::with_capacity(b.stmts.len() + 2);
    for s in std::mem::take(&mut b.stmts) {
        match s.kind {
            StmtKind::Pass => {}
            StmtKind::ChainAssign { targets, value } => {
                let tmp = format!("__chain${}", crate::span::next_copy_id());
                out.push(let_stmt(&tmp, value, false, &s.span));
                for t in targets {
                    let span = t.span.clone();
                    out.push(assign(t, ident(&tmp, &span), &span));
                }
            }
            _ => out.push(s),
        }
    }
    b.stmts = out;
}

/// Binds a nested tuple pattern.
pub(super) type BindTuple = fn(&Pattern, Expr, bool, &mut Vec<Stmt>);

/// `let a, *rest, z = xs` as a length check, then index and slice lets.
pub(super) fn destructure_list(
    p: &Pattern,
    init: Expr,
    mutable: bool,
    out: &mut Vec<Stmt>,
    bind_tuple: BindTuple,
) {
    let PatternKind::List {
        prefix,
        rest,
        suffix,
    } = &p.kind
    else {
        return;
    };
    let span = p.span.clone();
    let tmp = format!("__unpack${}", crate::span::next_copy_id());
    out.push(let_stmt(&tmp, init, false, &span));
    let n = (prefix.len() + suffix.len()) as i64;
    out.push(Stmt {
        kind: StmtKind::Expr(method(
            ident(&tmp, &span),
            "__unpack",
            vec![
                int(n, &span),
                Expr {
                    kind: ExprKind::Bool(rest.is_some()),
                    span: at(&span),
                },
            ],
            &span,
        )),
        span: at(&span),
    });
    let len = || method(ident(&tmp, &span), "len", Vec::new(), &span);
    let from_end = |k: usize| Expr {
        kind: ExprKind::Binary {
            op: BinaryOp::Sub,
            lhs: Box::new(len()),
            rhs: Box::new(int(k as i64, &span)),
        },
        span: at(&span),
    };
    let index = |i: Expr| Expr {
        kind: ExprKind::Index {
            receiver: Box::new(ident(&tmp, &span)),
            index: Box::new(i),
        },
        span: at(&span),
    };
    let bind = |el: &Pattern, value: Expr, out: &mut Vec<Stmt>| match &el.kind {
        PatternKind::Ident(name) => out.push(Stmt {
            kind: StmtKind::Let {
                name: name.clone(),
                ty: None,
                init: Some(value),
                mutable,
            },
            span: el.span.clone(),
        }),
        PatternKind::Tuple { name: None, .. } => bind_tuple(el, value, mutable, out),
        PatternKind::List { .. } => destructure_list(el, value, mutable, out, bind_tuple),
        _ => {}
    };
    for (i, el) in prefix.iter().enumerate() {
        bind(el, index(int(i as i64, &span)), out);
    }
    if let Some(r) = rest {
        let end = if suffix.is_empty() {
            len()
        } else {
            from_end(suffix.len())
        };
        let value = method(
            ident(&tmp, &span),
            "slice",
            vec![int(prefix.len() as i64, &span), end],
            &span,
        );
        bind(r, value, out);
    }
    for (j, el) in suffix.iter().enumerate() {
        bind(el, index(from_end(suffix.len() - j)), out);
    }
}
