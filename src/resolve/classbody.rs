//! Class body features that need the whole program: constants of an
//! imported class, the synthesized `copy()`, and the `init` hook.

use std::collections::HashSet;

use crate::ast::visit;
use crate::ast::{
    Block, Decl, DeclKind, Expr, ExprKind, Function, FunctionBody, Impl, Param, Stmt, StmtKind,
    Type, TypeKind, TypePath, TypePathSegment,
};
use crate::span::Span;

use super::inherit::Names;

fn path(name: &str, span: &Span) -> TypePath {
    TypePath {
        segments: name
            .split('.')
            .map(|n| TypePathSegment {
                name: n.to_string(),
                generics: Vec::new(),
                span: span.clone(),
            })
            .collect(),
        span: span.clone(),
    }
}

fn fresh(span: &Span) -> Span {
    span.in_copy(crate::span::next_copy_id())
}

fn bundled(d: &Decl) -> bool {
    d.span.file.to_string_lossy().starts_with('<')
}

/// Reject `from "./m" import _name`. Every module is checked, not only the
/// entry file; a module may still use its own `_` names.
pub fn check_private_imports(items: &[Decl]) -> Result<(), crate::error::RavenError> {
    for d in items {
        let DeclKind::Import(im) = &d.kind else {
            continue;
        };
        if !matches!(im.source, crate::ast::ImportSource::Quoted(_)) {
            continue;
        }
        if let Some(sel) = im
            .selectors
            .iter()
            .find(|s| s.name.starts_with('_') && !s.name.starts_with("__"))
        {
            return Err(crate::error::RavenError::resolve(
                crate::error::ResolveError::Other(format!(
                    "`{}` is private to its module; names that start with `_` cannot be imported",
                    sel.name
                )),
                d.span.clone(),
            ));
        }
    }
    Ok(())
}

/// Name `Circle.MAX` through an import of `Circle`, and give every class a
/// `copy()` when the program calls one.
pub fn expand(items: &mut Vec<Decl>) -> Result<(), crate::error::RavenError> {
    check_private_imports(items)?;
    let names = Names::build(items);
    // Class constants are globals named `Class.NAME`. A module's own globals
    // have dotted namespaced names too, but no class owns them.
    let is_constant = |n: &str| {
        n.rsplit_once('.')
            .is_some_and(|(owner, _)| names.structs.contains_key(owner))
    };
    let globals: HashSet<String> = items
        .iter()
        .filter_map(|d| match &d.kind {
            DeclKind::Const(c) if is_constant(&c.name) => Some(c.name.clone()),
            DeclKind::Let(l) if is_constant(&l.name) => Some(l.name.clone()),
            _ => None,
        })
        .collect();
    qualify_nested(items, &names);
    let mut wants_copy = false;
    for d in items.iter_mut() {
        let file = d.span.file.clone();
        let user = !bundled(d);
        visit::exprs_in_decl(d, &mut |e: &mut Expr| {
            if let ExprKind::MethodCall { name, args, .. } = &e.kind {
                wants_copy |= user && name == "copy" && args.is_empty();
            }
            if globals.is_empty() {
                return;
            }
            let ExprKind::Field { receiver, name } = &e.kind else {
                return;
            };
            let ExprKind::Ident { name: owner, .. } = &receiver.kind else {
                return;
            };
            let Some(class) = names.class(&path(owner, &receiver.span), &file) else {
                return;
            };
            let full = format!("{class}.{name}");
            if globals.contains(&full) {
                e.kind = ExprKind::Ident {
                    name: full,
                    generics: Vec::new(),
                };
            }
        });
    }
    if wants_copy {
        add_copy(items, &names);
    }
    Ok(())
}

/// `Outer.Inner` through an import of `Outer`, in another module than the
/// one declaring it.
fn qualify_nested(items: &mut [Decl], names: &Names) {
    let types: HashSet<&str> = items
        .iter()
        .filter_map(|d| match &d.kind {
            DeclKind::Struct(s) => Some(s.name.as_str()),
            DeclKind::Enum(e) => Some(e.name.as_str()),
            _ => None,
        })
        .collect();
    let nested: HashSet<String> = types
        .iter()
        .filter(|n| {
            n.rsplit_once('.')
                .is_some_and(|(owner, _)| names.structs.contains_key(owner))
        })
        .map(|n| n.to_string())
        .collect();
    if nested.is_empty() {
        return;
    }
    let outers: HashSet<&str> = nested
        .iter()
        .filter_map(|n| n.rsplit_once('.').map(|(o, _)| o))
        .collect();
    let mut scopes: std::collections::HashMap<
        std::sync::Arc<std::path::PathBuf>,
        crate::parser::nested::Scope,
    > = Default::default();
    for d in items.iter_mut() {
        let file = d.span.file.clone();
        let scope = scopes.entry(file.clone()).or_insert_with(|| {
            let mut scope: crate::parser::nested::Scope = outers
                .iter()
                .filter_map(|o| {
                    let short = o.rsplit('.').next()?;
                    let class = names.class(&path(short, &d.span), &file)?;
                    (class == *o).then(|| (short.to_string(), o.to_string()))
                })
                .collect();
            scope.extend(
                names
                    .local_imports(&file)
                    .into_iter()
                    .filter(|(_, full)| outers.contains(full.as_str())),
            );
            scope.extend(names.module_namespaces(&file));
            scope
        });
        crate::parser::nested::rename_in(d, scope, &nested);
    }
}

/// `fun copy(self) -> Self = Class(..self)` for each program class that
/// has no `copy` of its own.
fn add_copy(items: &mut Vec<Decl>, names: &Names) {
    let mut has: HashSet<String> = HashSet::new();
    let mut inherent: std::collections::HashMap<String, usize> = Default::default();
    for (i, d) in items.iter().enumerate() {
        let DeclKind::Impl(im) = &d.kind else {
            continue;
        };
        let target = im.for_type.as_ref().unwrap_or(&im.trait_or_type);
        let Some(c) = names.class(target, &d.span.file) else {
            continue;
        };
        if im.items.iter().any(|f| f.name == "copy") {
            has.insert(c.clone());
        }
        if im.for_type.is_none() {
            inherent.entry(c).or_insert(i);
        }
    }
    let mut classes: Vec<(String, usize)> = names
        .structs
        .iter()
        .filter(|(n, &i)| {
            !has.contains(*n)
                && !bundled(&items[i])
                && matches!(&items[i].kind, DeclKind::Struct(s) if s.is_class && !s.repr_c && s.abstract_methods.is_empty())
        })
        .map(|(n, &i)| (n.clone(), i))
        .collect();
    classes.sort();
    for (class, si) in classes {
        let sp = fresh(&items[si].span);
        let self_ty = |sp: &Span| Type {
            kind: TypeKind::Path(path("Self", sp)),
            span: sp.clone(),
        };
        let body = Expr {
            kind: ExprKind::Call {
                callee: Box::new(Expr {
                    kind: ExprKind::Ident {
                        name: class.clone(),
                        generics: Vec::new(),
                    },
                    span: fresh(&sp),
                }),
                args: vec![Expr {
                    kind: ExprKind::NamedArg {
                        name: "..".into(),
                        value: Box::new(Expr {
                            kind: ExprKind::SelfLower,
                            span: fresh(&sp),
                        }),
                    },
                    span: fresh(&sp),
                }],
            },
            span: fresh(&sp),
        };
        let f = Function {
            name: "copy".into(),
            generics: Vec::new(),
            params: vec![Param {
                name: "self".into(),
                ty: self_ty(&fresh(&sp)),
                default: None,
                kind: Default::default(),
                span: fresh(&sp),
            }],
            ret: Some(self_ty(&fresh(&sp))),
            body: FunctionBody::Expr(body),
            span: fresh(&sp),
        };
        match inherent.get(&class) {
            Some(&i) => {
                if let DeclKind::Impl(im) = &mut items[i].kind {
                    im.items.push(f);
                }
            }
            None => {
                let generics = match &items[si].kind {
                    DeclKind::Struct(s) => s.generics.clone(),
                    _ => Vec::new(),
                };
                if !generics.is_empty() {
                    continue;
                }
                items.push(Decl {
                    kind: DeclKind::Impl(Impl {
                        generics: Vec::new(),
                        // A class from a local module has a namespaced
                        // name with dots; it is still one path segment.
                        trait_or_type: TypePath {
                            segments: vec![TypePathSegment {
                                name: class.clone(),
                                generics: Vec::new(),
                                span: sp.clone(),
                            }],
                            span: sp.clone(),
                        },
                        for_type: None,
                        items: vec![f],
                        from_class: true,
                        span: sp.clone(),
                    }),
                    span: sp,
                });
            }
        }
    }
}

/// Run a class's `fun init(self)` right after each construction:
/// `Circle(2.0)` becomes `{ let o = Circle(2.0); o.init(); o }`.
pub fn wrap_init(items: &mut [Decl]) {
    let names = Names::build(items);
    let mut with_init: HashSet<String> = HashSet::new();
    for d in items.iter() {
        let DeclKind::Impl(im) = &d.kind else {
            continue;
        };
        if im.for_type.is_some() {
            continue;
        }
        let hook = im
            .items
            .iter()
            .any(|f| f.name == "init" && f.params.len() == 1 && f.params[0].name == "self");
        if hook {
            if let Some(c) = names.class(&im.trait_or_type, &d.span.file) {
                with_init.insert(c);
            }
        }
    }
    if with_init.is_empty() {
        return;
    }
    for d in items.iter_mut() {
        let file = d.span.file.clone();
        visit::exprs_in_decl(d, &mut |e: &mut Expr| {
            let ExprKind::StructLit { name, .. } = &e.kind else {
                return;
            };
            let Some(class) = names.class(&path(name, &e.span), &file) else {
                return;
            };
            if !with_init.contains(&class) {
                return;
            }
            let sp = e.span.clone();
            let var = format!("__init${}", crate::span::next_copy_id());
            let ident = |s: Span| Expr {
                kind: ExprKind::Ident {
                    name: var.clone(),
                    generics: Vec::new(),
                },
                span: s,
            };
            let lit = std::mem::replace(
                e,
                Expr {
                    kind: ExprKind::Bool(false),
                    span: sp.clone(),
                },
            );
            let call = Expr {
                kind: ExprKind::MethodCall {
                    receiver: Box::new(ident(fresh(&sp))),
                    name: "init".into(),
                    generics: Vec::new(),
                    args: Vec::new(),
                },
                span: fresh(&sp),
            };
            *e = Expr {
                kind: ExprKind::Block(Block {
                    stmts: vec![
                        Stmt {
                            kind: StmtKind::Let {
                                name: var.clone(),
                                ty: None,
                                init: Some(lit),
                                mutable: false,
                            },
                            span: fresh(&sp),
                        },
                        Stmt {
                            kind: StmtKind::Expr(call),
                            span: fresh(&sp),
                        },
                    ],
                    trailing: Some(Box::new(ident(fresh(&sp)))),
                    span: fresh(&sp),
                }),
                span: fresh(&sp),
            };
        });
    }
}
