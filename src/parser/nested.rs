//! Classes and enums declared inside a class body become top-level items
//! named `Outer.Inner`. `Outer.Inner` names one anywhere in the file, and a
//! bare `Inner` names it inside `Outer` (and inside its other nested types).

use std::collections::{HashMap, HashSet};

use crate::ast::respan::Respan;
use crate::ast::visit;
use crate::ast::{Decl, DeclKind, Expr, ExprKind, Function, VariantPayload};

pub type Scope = HashMap<String, String>;

pub fn hoist(items: Vec<Decl>) -> Vec<Decl> {
    let has_nested = items
        .iter()
        .any(|d| matches!(&d.kind, DeclKind::Struct(s) if !s.nested.is_empty()));
    if !has_nested {
        return items;
    }
    let mut out: Vec<(Decl, Scope)> = Vec::with_capacity(items.len());
    for d in items {
        flatten(d, "", &Scope::new(), &mut out);
    }
    let all: HashSet<String> = out
        .iter()
        .filter_map(|(d, _)| match &d.kind {
            DeclKind::Struct(s) => Some(s.name.clone()),
            DeclKind::Enum(e) => Some(e.name.clone()),
            _ => None,
        })
        .filter(|n| n.contains('.'))
        .collect();
    out.into_iter()
        .map(|(mut d, scope)| {
            rename_in(&mut d, &scope, &all);
            d
        })
        .collect()
}

/// Name nested types by their full name in generated items, which spell
/// them `Outer.Inner`.
pub fn qualify(items: &mut [Decl], all: &HashSet<String>) {
    let scope = Scope::new();
    for d in items {
        rename_in(d, &scope, all);
    }
}

/// Push `d` and the types nested in it, each with the bare names it sees.
fn flatten(mut d: Decl, prefix: &str, outer: &Scope, out: &mut Vec<(Decl, Scope)>) {
    let nested = match &mut d.kind {
        DeclKind::Struct(s) => {
            s.name = format!("{prefix}{}", s.name);
            std::mem::take(&mut s.nested)
        }
        DeclKind::Enum(e) => {
            e.name = format!("{prefix}{}", e.name);
            Vec::new()
        }
        _ => Vec::new(),
    };
    let own = match &d.kind {
        DeclKind::Struct(s) => s.name.clone(),
        _ => String::new(),
    };
    let mut scope = outer.clone();
    for n in &nested {
        let short = match &n.kind {
            DeclKind::Struct(s) => &s.name,
            DeclKind::Enum(e) => &e.name,
            _ => continue,
        };
        scope.insert(short.clone(), format!("{own}.{short}"));
    }
    out.push((d, scope.clone()));
    for n in nested {
        flatten(n, &format!("{own}."), &scope, out);
    }
}

/// The nested type a dotted name refers to: its first part may be a bare
/// name in scope.
fn lookup(name: &str, scope: &Scope, all: &HashSet<String>) -> Option<String> {
    let (first, rest) = match name.split_once('.') {
        Some((f, r)) => (f, Some(r)),
        None => (name, None),
    };
    let head = scope.get(first).cloned();
    let full = match (head, rest) {
        (Some(h), Some(r)) => format!("{h}.{r}"),
        (Some(h), None) => h,
        (None, _) => name.to_string(),
    };
    all.contains(&full).then_some(full)
}

/// The dotted name an expression of plain names spells (`a.b.c`).
fn dotted(e: &Expr) -> Option<String> {
    match &e.kind {
        ExprKind::Ident { name, .. } => Some(name.clone()),
        ExprKind::Field { receiver, name } => Some(format!("{}.{name}", dotted(receiver)?)),
        _ => None,
    }
}

fn rename_expr(e: &mut Expr, scope: &Scope, all: &HashSet<String>, locals: &HashSet<String>) {
    match &mut e.kind {
        ExprKind::Ident { name, .. } if !locals.contains(name) => {
            if let Some(full) = lookup(name, scope, all) {
                *name = full;
            }
        }
        ExprKind::Field { .. } => {
            let Some(name) = dotted(e) else {
                return;
            };
            if locals.contains(name.split('.').next().unwrap_or_default()) {
                return;
            }
            if let Some(full) = lookup(&name, scope, all) {
                e.kind = ExprKind::Ident {
                    name: full,
                    generics: Vec::new(),
                };
            }
        }
        ExprKind::MethodCall {
            receiver,
            name,
            generics,
            args,
        } => {
            let Some(owner) = dotted(receiver) else {
                return;
            };
            if locals.contains(owner.split('.').next().unwrap_or_default()) {
                return;
            }
            if let Some(full) = lookup(&format!("{owner}.{name}"), scope, all) {
                let span = receiver.span.clone();
                e.kind = ExprKind::Call {
                    callee: Box::new(Expr {
                        kind: ExprKind::Ident {
                            name: full,
                            generics: std::mem::take(generics),
                        },
                        span,
                    }),
                    args: std::mem::take(args),
                };
            }
        }
        ExprKind::StructLit { name, .. } => {
            if let Some(full) = lookup(name, scope, all) {
                *name = full;
            }
        }
        _ => {}
    }
}

fn rename_fn(f: &mut Function, scope: &Scope, all: &HashSet<String>, types: &Respan<'_>) {
    // A generic parameter named like a nested type hides it in this function.
    if f.generics.iter().any(|g| scope.contains_key(&g.name)) {
        let mut inner = scope.clone();
        for g in &f.generics {
            inner.remove(&g.name);
        }
        let subst = HashMap::new();
        let hook = |n: &str| lookup(n, &inner, all);
        let types = Respan::rename_types(&subst, &hook);
        return rename_fn_in(f, &inner, all, &types);
    }
    rename_fn_in(f, scope, all, types)
}

fn rename_fn_in(f: &mut Function, scope: &Scope, all: &HashSet<String>, types: &Respan<'_>) {
    types.function(f);
    for d in f.params.iter_mut().filter_map(|p| p.default.as_mut()) {
        types.expr(d);
    }
    let locals = crate::resolve::sugar::local_names(f);
    visit::exprs_in_fn(f, &mut |e| rename_expr(e, scope, all, &locals));
}

fn rename_value(e: &mut Expr, scope: &Scope, all: &HashSet<String>, types: &Respan<'_>) {
    types.expr(e);
    let none = HashSet::new();
    visit::expr(e, &mut |x| rename_expr(x, scope, all, &none));
}

pub fn rename_in(d: &mut Decl, scope: &Scope, all: &HashSet<String>) {
    // A generic parameter named like a nested type hides it in the item.
    let generics: Vec<&str> = match &d.kind {
        DeclKind::Struct(s) => s.generics.iter().map(|g| g.name.as_str()).collect(),
        DeclKind::Enum(e) => e.generics.iter().map(|g| g.name.as_str()).collect(),
        DeclKind::Impl(i) => i.generics.iter().map(|g| g.name.as_str()).collect(),
        DeclKind::Trait(t) => t.generics.iter().map(|g| g.name.as_str()).collect(),
        _ => Vec::new(),
    };
    if generics.iter().any(|g| scope.contains_key(*g)) {
        let mut inner = scope.clone();
        for g in generics {
            inner.remove(g);
        }
        return rename_in(d, &inner, all);
    }
    let subst = HashMap::new();
    let hook = |n: &str| lookup(n, scope, all);
    let types = Respan::rename_types(&subst, &hook);
    match &mut d.kind {
        DeclKind::Struct(s) => {
            for g in &mut s.generics {
                g.bounds.iter_mut().for_each(|b| types.path(b));
            }
            for p in &mut s.implements {
                types.path(p);
            }
            for f in &mut s.fields {
                types.ty(&mut f.ty);
                if let Some(v) = &mut f.default {
                    rename_value(v, scope, all, &types);
                }
            }
            for c in &mut s.consts {
                if let Some(t) = &mut c.ty {
                    types.ty(t);
                }
                rename_value(&mut c.value, scope, all, &types);
            }
            for m in &mut s.methods {
                rename_fn(m, scope, all, &types);
            }
        }
        DeclKind::Enum(e) => {
            for g in &mut e.generics {
                g.bounds.iter_mut().for_each(|b| types.path(b));
            }
            for v in &mut e.variants {
                match &mut v.payload {
                    VariantPayload::Unit => {}
                    VariantPayload::Tuple(ts) => ts.iter_mut().for_each(|t| types.ty(t)),
                    VariantPayload::Struct(fs) => fs.iter_mut().for_each(|f| types.ty(&mut f.ty)),
                }
            }
            for m in &mut e.methods {
                rename_fn(m, scope, all, &types);
            }
        }
        DeclKind::Impl(i) => {
            types.path(&mut i.trait_or_type);
            if let Some(t) = &mut i.for_type {
                types.path(t);
            }
            for m in &mut i.items {
                rename_fn(m, scope, all, &types);
            }
        }
        DeclKind::Trait(t) => {
            for m in &mut t.members {
                rename_fn(m, scope, all, &types);
            }
        }
        DeclKind::Function(f) => rename_fn(f, scope, all, &types),
        DeclKind::Extern(x) => {
            for f in &mut x.items {
                for p in &mut f.params {
                    types.ty(&mut p.ty);
                }
                if let Some(t) = &mut f.ret {
                    types.ty(t);
                }
            }
        }
        DeclKind::Const(c) => {
            if let Some(t) = &mut c.ty {
                types.ty(t);
            }
            rename_value(&mut c.value, scope, all, &types);
        }
        DeclKind::Let(l) => {
            if let Some(t) = &mut l.ty {
                types.ty(t);
            }
            if let Some(v) = &mut l.init {
                rename_value(v, scope, all, &types);
            }
        }
        _ => {}
    }
}
