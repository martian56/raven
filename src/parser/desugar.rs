//! Lowers surface-only syntax to core AST after parsing: `class` bodies,
//! `if let`, `while let`, and `let ... else`. The formatter works on the
//! undesugared tree.

use crate::ast::visit;
use crate::ast::{
    Arg, BinaryOp, Block, Decl, DeclKind, ElseBranch, Expr, ExprKind, File, GenericParam, Impl,
    MatchArm, Pattern, PatternKind, Stmt, StmtKind, Type, TypeKind, TypePath, TypePathSegment,
    VariantPayload,
};
use crate::error::{ParseError, RavenError};
use crate::span::Span;

use super::merge_spans;

pub fn desugar(file: &mut File) -> Result<(), RavenError> {
    super::flow::script_main(file)?;
    let mut items = Vec::with_capacity(file.items.len());
    let defines_iterator = !file.span.file.to_string_lossy().starts_with('<')
        && file.items.iter().any(defines_iterator);
    for mut decl in super::nested::hoist(std::mem::take(&mut file.items)) {
        if let DeclKind::MacroCall(m) = &decl.kind {
            return Err(RavenError::parse(
                ParseError::Custom(format!("cannot find macro `{}`", m.name)),
                decl.span.clone(),
            ));
        }
        rename_dunders(&mut decl)?;
        if let DeclKind::Enum(e) = &mut decl.kind {
            for v in &mut e.variants {
                if let VariantPayload::Struct(fields) = &mut v.payload {
                    v.field_names = fields.iter().map(|f| f.name.clone()).collect();
                    let tys = std::mem::take(fields).into_iter().map(|f| f.ty).collect();
                    v.payload = VariantPayload::Tuple(tys);
                }
            }
        }
        let mut extra = class_consts(&mut decl);
        extra.extend(enum_methods(&mut decl));
        extra.extend(split_class(&mut decl));
        items.push(decl);
        items.extend(extra);
    }
    qualify_class_consts(&mut items);
    for decl in &mut items {
        visit::walk_decl(decl, &mut lower_spawn_expr, &mut lower_spawn_calls);
    }
    super::generators::add_close_checks(&mut items);
    let scoped = super::scoped::lower(&mut items)?;
    super::flow::lower_loops_and_walrus(&mut items)?;
    let mut pow_error = None;
    for decl in &mut items {
        visit::walk_decl(decl, &mut |_| {}, &mut |b: &mut Block| {
            if let Err(e) = lower_pow_assign(b) {
                pow_error.get_or_insert(e);
            }
        });
    }
    if let Some(e) = pow_error {
        return Err(e);
    }
    for decl in &mut items {
        visit::walk_decl(decl, &mut |_| {}, &mut lower_slice_assign);
    }
    let mut error = None;
    let mut uses_builtins = scoped;
    // The stdlib's own and generated sources never use the Python method
    // forms, and the prelude must not pull `std.builtins` into every program.
    let bundled = file.span.file.to_string_lossy().starts_with('<');
    // `xs.sort(reverse: true)` is rewritten for lists only when no type in the
    // file declares its own `sort`, which would take the named argument.
    let own_sort = items.iter().any(|d| match &d.kind {
        DeclKind::Impl(i) => i.items.iter().any(|f| f.name == "sort"),
        DeclKind::Struct(s) => s.methods.iter().any(|f| f.name == "sort"),
        _ => false,
    });
    for decl in &mut items {
        visit::walk_decl(
            decl,
            &mut |e: &mut Expr| {
                lower_expr(e, own_sort);
                uses_builtins |= needs_builtins_module(e);
            },
            &mut |b: &mut Block| {
                super::flow::chain_assign_and_pass(b);
                if error.is_none() {
                    if let Err(e) = lower_let_tuple(b).and_then(|_| lower_let_else(b)) {
                        error = Some(e);
                    }
                }
                lower_assert(b);
            },
        );
    }
    let module_values: std::collections::HashSet<String> = items
        .iter()
        .filter_map(|d| match &d.kind {
            DeclKind::Let(l) => Some(l.name.clone()),
            DeclKind::Const(c) => Some(c.name.clone()),
            DeclKind::Function(f) if is_builtin_name(&f.name) => Some(f.name.clone()),
            _ => None,
        })
        .chain(items.iter().flat_map(|d| {
            match &d.kind {
                DeclKind::Extern(e) => e
                    .items
                    .iter()
                    .map(|f| f.name.clone())
                    .filter(|n| is_builtin_name(n))
                    .collect::<Vec<_>>(),
                DeclKind::Import(i) => i
                    .selectors
                    .iter()
                    .map(|s| s.local().to_string())
                    .filter(|n| is_builtin_name(n))
                    .collect::<Vec<_>>(),
                _ => Vec::new(),
            }
        }))
        .collect();
    let comprehensions = super::seen().comprehensions;
    let mut rewrite = |e: &mut Expr, values: &std::collections::HashSet<String>| {
        index_not_type_args(e, values);
        empty_collection_call(e, values);
        if comprehensions && super::comprehension::fuse(e, values) {
            return;
        }
        builtin_values(e, values);
        if let Some(err) = builtin_call(e, values) {
            error.get_or_insert(err);
        }
        uses_builtins |= needs_builtins_module(e) || (!bundled && python_method(e));
    };
    for decl in &mut items {
        if let DeclKind::Let(crate::ast::LetDecl {
            init: Some(init), ..
        }) = &mut decl.kind
        {
            visit::expr(init, &mut |e: &mut Expr| rewrite(e, &module_values));
            continue;
        }
        let mut each = |f: &mut crate::ast::Function| {
            let mut values = crate::resolve::sugar::local_names(f);
            values.extend(module_values.iter().cloned());
            visit::exprs_in_fn(f, &mut |e: &mut Expr| rewrite(e, &values));
        };
        match &mut decl.kind {
            DeclKind::Function(f) => each(f),
            DeclKind::Impl(i) => i.items.iter_mut().for_each(&mut each),
            DeclKind::Trait(t) => t.members.iter_mut().for_each(&mut each),
            DeclKind::Struct(s) => s.methods.iter_mut().for_each(&mut each),
            _ => {}
        }
    }
    if let Some(e) = error {
        return Err(e);
    }
    super::comprehension::lower_all(&mut items);
    uses_builtins |= super::generators::lower(&mut items)?;
    uses_builtins |= super::closures::lower(&mut items)?;
    for decl in &mut items {
        collector_types(decl);
    }
    crate::resolve::sugar::distribute_class_methods(&mut items);
    if uses_builtins {
        // The helpers live in `std.builtins`, merged only when a program
        // needs one, so programs that use none do not pay to check them.
        items.insert(
            0,
            Decl {
                kind: DeclKind::Import(crate::ast::Import {
                    source: crate::ast::ImportSource::Std(vec!["builtins".into()]),
                    alias: Some("__builtins".into()),
                    selectors: Vec::new(),
                    span: file.span.clone(),
                }),
                span: file.span.clone(),
            },
        );
    }
    if defines_iterator {
        // `it.map(f)`, `it.to_list()`, ... on these iterators reach the
        // method forms in `std.iter`.
        items.insert(
            0,
            Decl {
                kind: DeclKind::Import(crate::ast::Import {
                    source: crate::ast::ImportSource::Std(vec!["iter".into()]),
                    alias: Some("__iter".into()),
                    selectors: Vec::new(),
                    span: file.span.clone(),
                }),
                span: file.span.clone(),
            },
        );
    }
    crate::resolve::sugar::expand_calls(&mut items, false)?;
    if std::env::var_os("RAVEN_NO_TAILREC").is_none() {
        for decl in &mut items {
            super::tailrec::rewrite(decl);
        }
    }
    file.items = items;
    Ok(())
}

/// Whether `d` declares or takes an iterator: a class or impl of
/// `Iterator`, or a function, method, or trait member whose parameter or
/// return type is one (a generator returns one).
fn defines_iterator(d: &Decl) -> bool {
    let is_iter = |p: &TypePath| p.segments.last().is_some_and(|s| s.name == "Iterator");
    let iter_ty = |t: &Type| matches!(&t.kind, TypeKind::Path(p) | TypeKind::Dyn(p) if is_iter(p));
    let uses_iter = |f: &crate::ast::Function| {
        f.ret.as_ref().is_some_and(iter_ty) || f.params.iter().any(|p| iter_ty(&p.ty))
    };
    match &d.kind {
        DeclKind::Struct(s) => {
            s.implements.iter().any(is_iter)
                || s.methods.iter().any(uses_iter)
                || s.nested.iter().any(defines_iterator)
        }
        DeclKind::Enum(e) => e.methods.iter().any(uses_iter),
        DeclKind::Trait(t) => t.members.iter().any(uses_iter),
        DeclKind::Impl(i) => {
            (i.for_type.is_some() && is_iter(&i.trait_or_type)) || i.items.iter().any(uses_iter)
        }
        DeclKind::Function(f) => uses_iter(f),
        _ => false,
    }
}

/// A copy of `t` with fresh spans, for generated code that names a type the
/// source already names once.
pub(super) fn copy_type(t: &Type) -> Type {
    let mut t = t.clone();
    let subst = std::collections::HashMap::new();
    crate::ast::respan::Respan::new(crate::span::next_copy_id(), &subst).ty(&mut t);
    t
}

/// `*name: T` is a `list[T]` and `**name: T` a `dict[str, T]` inside the
/// function.
fn collector_types(decl: &mut Decl) {
    let fix = |f: &mut crate::ast::Function| {
        for p in &mut f.params {
            let (outer, mut generics) = match p.kind {
                crate::ast::ParamKind::Rest => ("List", Vec::new()),
                crate::ast::ParamKind::Keywords => {
                    ("Map", vec![named_type("String", Vec::new(), &p.ty.span)])
                }
                _ => continue,
            };
            generics.push(p.ty.clone());
            p.ty = named_type(outer, generics, &p.ty.span);
        }
    };
    match &mut decl.kind {
        DeclKind::Function(f) => fix(f),
        DeclKind::Impl(i) => i.items.iter_mut().for_each(fix),
        DeclKind::Trait(t) => t.members.iter_mut().for_each(fix),
        DeclKind::Struct(s) => s.methods.iter_mut().for_each(fix),
        _ => {}
    }
}

fn named_type(name: &str, generics: Vec<Type>, span: &Span) -> Type {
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

/// Class constants become module globals named `Class.NAME`. Inside the
/// class's methods a bare `NAME` and `Self.NAME` name them, and `Self(...)`
/// and `Self.f(...)` name the class.
fn class_consts(decl: &mut Decl) -> Vec<Decl> {
    let DeclKind::Struct(s) = &mut decl.kind else {
        return Vec::new();
    };
    let class = s.name.clone();
    let consts = std::mem::take(&mut s.consts);
    let names: Vec<String> = consts.iter().map(|c| c.name.clone()).collect();
    let rewrites_self = |f: &mut crate::ast::Function| {
        let mut found = false;
        visit::exprs_in_fn(f, &mut |e: &mut Expr| {
            found |= matches!(&e.kind, ExprKind::SelfUpper)
                || matches!(&e.kind, ExprKind::Ident { name, .. } if names.contains(name));
        });
        found
    };
    for f in &mut s.methods {
        if !rewrites_self(f) {
            continue;
        }
        super::scopes::exprs_in_fn(f, &mut |e: &mut Expr, locals| {
            let span = e.span.clone();
            match &mut e.kind {
                ExprKind::Ident { name, .. } if names.contains(name) && !locals.bound(name) => {
                    *name = format!("{class}.{name}");
                }
                ExprKind::Field { receiver, name }
                    if matches!(receiver.kind, ExprKind::SelfUpper) && names.contains(name) =>
                {
                    e.kind = ExprKind::Ident {
                        name: format!("{class}.{name}"),
                        generics: Vec::new(),
                    };
                    e.span = span;
                }
                ExprKind::Call { callee, .. } if matches!(callee.kind, ExprKind::SelfUpper) => {
                    callee.kind = ExprKind::Ident {
                        name: class.clone(),
                        generics: Vec::new(),
                    };
                }
                ExprKind::MethodCall { receiver, .. }
                    if matches!(receiver.kind, ExprKind::SelfUpper) =>
                {
                    receiver.kind = ExprKind::Ident {
                        name: class.clone(),
                        generics: Vec::new(),
                    };
                }
                _ => {}
            }
        });
    }
    consts
        .into_iter()
        .map(|c| {
            let name = format!("{class}.{}", c.name);
            let kind = if super::decl::is_constant_expr(&c.value) {
                DeclKind::Const(crate::ast::Const {
                    name,
                    ty: c.ty,
                    value: c.value,
                    span: c.span.clone(),
                })
            } else {
                DeclKind::Let(crate::ast::LetDecl {
                    name,
                    ty: c.ty,
                    init: Some(c.value),
                    mutable: false,
                    span: c.span.clone(),
                })
            };
            Decl { kind, span: c.span }
        })
        .collect()
}

/// `Class.NAME` where `Class` is declared in this file and has a constant
/// `NAME` names the module global.
fn qualify_class_consts(items: &mut [Decl]) {
    let globals: std::collections::HashSet<String> = items
        .iter()
        .filter_map(|d| match &d.kind {
            DeclKind::Const(c) if c.name.contains('.') => Some(c.name.clone()),
            DeclKind::Let(l) if l.name.contains('.') => Some(l.name.clone()),
            _ => None,
        })
        .collect();
    if globals.is_empty() {
        return;
    }
    for d in items.iter_mut() {
        visit::exprs_in_decl(d, &mut |e: &mut Expr| {
            if let ExprKind::Field { receiver, name } = &e.kind {
                if let ExprKind::Ident { name: owner, .. } = &receiver.kind {
                    let full = format!("{owner}.{name}");
                    if globals.contains(&full) {
                        e.kind = ExprKind::Ident {
                            name: full,
                            generics: Vec::new(),
                        };
                    }
                }
            }
        });
    }
}

/// Methods written in an `enum` body move to an inherent impl.
fn enum_methods(decl: &mut Decl) -> Vec<Decl> {
    let DeclKind::Enum(e) = &mut decl.kind else {
        return Vec::new();
    };
    if e.methods.is_empty() {
        return Vec::new();
    }
    // As in a class, writing `to_string`, `equals` or `hash` implements the
    // matching trait.
    let mut groups: Vec<(Option<&str>, Vec<crate::ast::Function>)> = Vec::new();
    for (method, arity, trait_name) in IMPLIED_TRAITS {
        let found = e
            .methods
            .iter()
            .position(|f| f.name == method && f.params.len() == arity);
        if let Some(i) = found {
            groups.push((Some(trait_name), vec![e.methods.remove(i)]));
        }
    }
    groups.push((None, std::mem::take(&mut e.methods)));
    groups
        .into_iter()
        .filter(|(_, items)| !items.is_empty())
        .map(|(of_trait, items)| enum_impl(e, &decl.span, of_trait, items))
        .collect()
}

/// The methods a class or enum can write itself to implement a trait, with
/// their parameter counts.
const IMPLIED_TRAITS: [(&str, usize, &str); 3] = [
    ("to_string", 1, "ToString"),
    ("equals", 2, "Eq"),
    ("hash", 1, "Hash"),
];

/// One impl of enum `e`: of `of_trait`, or inherent.
fn enum_impl(
    e: &crate::ast::Enum,
    span: &Span,
    of_trait: Option<&str>,
    items: Vec<crate::ast::Function>,
) -> Decl {
    let id = crate::span::next_copy_id();
    let sp = span.in_copy(id);
    let path = TypePath {
        segments: vec![TypePathSegment {
            name: e.name.clone(),
            generics: e
                .generics
                .iter()
                .map(|g| Type {
                    kind: TypeKind::Path(TypePath {
                        segments: vec![TypePathSegment {
                            name: g.name.clone(),
                            generics: Vec::new(),
                            span: g.span.in_copy(id),
                        }],
                        span: g.span.in_copy(id),
                    }),
                    span: g.span.in_copy(id),
                })
                .collect(),
            span: sp.clone(),
        }],
        span: sp.clone(),
    };
    let generics = e
        .generics
        .iter()
        .map(|g| {
            let mut g = g.clone();
            g.span = g.span.in_copy(id);
            for b in &mut g.bounds {
                shift_path(b, id);
            }
            g
        })
        .collect();
    let trait_path = of_trait.map(|name| {
        let at = span.in_copy(crate::span::next_copy_id());
        TypePath {
            segments: vec![TypePathSegment {
                name: name.to_string(),
                generics: Vec::new(),
                span: at.clone(),
            }],
            span: at,
        }
    });
    let (trait_or_type, for_type) = match trait_path {
        Some(t) => (t, Some(path)),
        None => (path, None),
    };
    Decl {
        kind: DeclKind::Impl(Impl {
            generics,
            trait_or_type,
            for_type,
            items,
            from_class: false,
            span: sp.clone(),
        }),
        span: sp,
    }
}

/// Give Python's dunder methods their Raven names, and reject the ones with
/// no Raven meaning, which nothing would ever call.
fn rename_dunders(decl: &mut Decl) -> Result<(), RavenError> {
    let class = matches!(decl.kind, DeclKind::Struct(_));
    let methods = match &mut decl.kind {
        DeclKind::Struct(s) => &mut s.methods,
        DeclKind::Enum(e) => &mut e.methods,
        DeclKind::Impl(i) => &mut i.items,
        DeclKind::Trait(t) => &mut t.members,
        _ => return Ok(()),
    };
    for m in methods {
        if m.name == "__eq__" && !class {
            m.name = "equals".into();
        } else if let Some(alias) = dunder_alias(&m.name) {
            m.name = alias.to_string();
        } else if m.name.len() > 4
            && m.name.starts_with("__")
            && m.name.ends_with("__")
            && m.name != "__bool__"
            && !m.span.file.to_string_lossy().starts_with('<')
        {
            let hint = if m.name == "__ne__" {
                "`!=` is the negation of `__eq__`; define that one"
            } else {
                "Raven understands `__str__`, `__repr__`, `__eq__`, `__lt__`, `__hash__`, `__len__`, `__iter__`, `__contains__`, `__getitem__`, `__setitem__`, `__call__`, `__enter__`, `__exit__`, `__bool__` and the arithmetic dunders"
            };
            return Err(RavenError::parse(
                ParseError::Custom(format!(
                    "`{}` has no meaning in Raven, so it would never be called",
                    m.name
                )),
                m.span.clone(),
            )
            .with_hint(hint));
        }
    }
    Ok(())
}

/// The method a use of the dunder `name` calls. Every type compares through
/// `equals`, also a class that wrote `eq`.
fn called_alias(name: &str) -> String {
    match name {
        "__eq__" => "equals",
        _ => dunder_alias(name).unwrap_or(name),
    }
    .to_string()
}

/// The Raven protocol method a Python dunder method stands for.
fn dunder_alias(name: &str) -> Option<&'static str> {
    Some(match name {
        "__str__" => "to_string",
        "__repr__" => "repr",
        "__eq__" => "eq",
        "__lt__" => "lt",
        "__le__" => "le",
        "__gt__" => "gt",
        "__ge__" => "ge",
        "__hash__" => "hash",
        "__len__" => "len",
        "__iter__" => "iter",
        "__next__" => "next",
        "__contains__" => "contains",
        "__getitem__" => "index",
        "__setitem__" => "set_index",
        "__add__" => "add",
        "__sub__" => "sub",
        "__mul__" => "mul",
        "__truediv__" => "div",
        "__floordiv__" => "floordiv",
        "__mod__" => "mod",
        "__neg__" => "neg",
        "__invert__" => "bitnot",
        "__and__" => "bitand",
        "__or__" => "bitor",
        "__xor__" => "bitxor",
        "__lshift__" => "shl",
        "__rshift__" => "shr",
        "__radd__" => "radd",
        "__rsub__" => "rsub",
        "__rmul__" => "rmul",
        "__rtruediv__" => "rdiv",
        "__rfloordiv__" => "rfloordiv",
        "__rmod__" => "rmod",
        "__call__" => "call",
        "__enter__" => "enter",
        "__exit__" => "exit",
        _ => return None,
    })
}

/// A `class` (or a `struct` with methods) becomes the struct, one inherent
/// impl with every method, and an empty impl per listed trait. Expansion
/// moves each trait's methods into its impl.
fn split_class(decl: &mut Decl) -> Vec<Decl> {
    let DeclKind::Struct(s) = &mut decl.kind else {
        return Vec::new();
    };
    if s.methods.is_empty() && s.implements.is_empty() {
        return Vec::new();
    }
    let mut methods = std::mem::take(&mut s.methods);
    let mut traits = std::mem::take(&mut s.implements);
    let span = decl.span.clone();
    // `fun eq(self, other)` is the Python spelling (`__eq__`, next to the `lt`
    // that already overloads `<`): it drives `==` through an `equals` that
    // calls it.
    if !methods.iter().any(|f| f.name == "equals") {
        if let Some(eq) = methods.iter().find(|f| {
            f.name == "eq"
                && f.generics.is_empty()
                && f.params.len() == 2
                && f.params[0].name == "self"
        }) {
            let mut equals = eq.clone();
            equals.name = "equals".to_string();
            // Each node gets its own span, so the resolver keys them apart.
            let other = Expr {
                kind: ExprKind::Ident {
                    name: equals.params[1].name.clone(),
                    generics: Vec::new(),
                },
                span: equals.params[1].span.clone(),
            };
            equals.body = crate::ast::FunctionBody::Expr(Expr {
                kind: ExprKind::MethodCall {
                    receiver: Box::new(Expr {
                        kind: ExprKind::SelfLower,
                        span: equals.params[0].span.clone(),
                    }),
                    name: "eq".to_string(),
                    generics: Vec::new(),
                    args: vec![other],
                },
                span: equals.span.clone(),
            });
            crate::ast::respan::Respan::new(crate::span::next_copy_id(), &Default::default())
                .function(&mut equals);
            methods.push(equals);
        }
    }
    // A class that writes `to_string`, `equals`, or `hash` itself implements
    // the matching trait with it, the way `__str__` works in Python.
    for (method, arity, trait_name) in IMPLIED_TRAITS {
        let listed = traits
            .iter()
            .any(|t| t.segments.last().is_some_and(|g| g.name == trait_name))
            || s.derives.iter().any(|d| d == trait_name);
        if !listed
            && methods
                .iter()
                .any(|f| f.name == method && f.params.len() == arity)
        {
            // Each implied trait needs its own span, or the resolver keys
            // two of them as one.
            let at = span.in_copy(crate::span::next_copy_id());
            traits.push(TypePath {
                segments: vec![TypePathSegment {
                    name: trait_name.to_string(),
                    generics: Vec::new(),
                    span: at.clone(),
                }],
                span: at,
            });
        }
    }
    let name_span = s.name_span.clone();
    let self_path = TypePath {
        segments: vec![TypePathSegment {
            name: s.name.clone(),
            generics: s
                .generics
                .iter()
                .map(|g| Type {
                    kind: TypeKind::Path(TypePath {
                        segments: vec![TypePathSegment {
                            name: g.name.clone(),
                            generics: Vec::new(),
                            span: g.span.clone(),
                        }],
                        span: g.span.clone(),
                    }),
                    span: g.span.clone(),
                })
                .collect(),
            span: name_span.clone(),
        }],
        span: name_span,
    };
    let generics = s.generics.clone();
    let fresh = || {
        let id = crate::span::next_copy_id();
        let mut p = self_path.clone();
        shift_path(&mut p, id);
        let gs: Vec<GenericParam> = generics
            .iter()
            .map(|g| {
                let mut g = g.clone();
                g.span = g.span.in_copy(id);
                for b in &mut g.bounds {
                    shift_path(b, id);
                }
                g
            })
            .collect();
        (p, gs, span.in_copy(id))
    };
    let mut out = Vec::new();
    {
        let (path, gs, sp) = fresh();
        out.push(Decl {
            kind: DeclKind::Impl(Impl {
                generics: gs,
                trait_or_type: path,
                for_type: None,
                items: methods,
                from_class: true,
                span: sp.clone(),
            }),
            span: sp,
        });
    }
    for t in traits {
        let (path, gs, sp) = fresh();
        out.push(Decl {
            kind: DeclKind::Impl(Impl {
                generics: gs,
                trait_or_type: t,
                for_type: Some(path),
                items: Vec::new(),
                from_class: true,
                span: sp.clone(),
            }),
            span: sp,
        });
    }
    out
}

fn shift_path(p: &mut TypePath, d: usize) {
    p.span = p.span.in_copy(d);
    for seg in &mut p.segments {
        seg.span = seg.span.in_copy(d);
        for g in &mut seg.generics {
            shift_type(g, d);
        }
    }
}

fn shift_type(t: &mut Type, d: usize) {
    t.span = t.span.in_copy(d);
    match &mut t.kind {
        TypeKind::Path(p) | TypeKind::Dyn(p) => shift_path(p, d),
        TypeKind::Optional(inner) => shift_type(inner, d),
        TypeKind::Function { params, ret } => {
            for x in params {
                shift_type(x, d);
            }
            shift_type(ret, d);
        }
        TypeKind::Unit => {}
    }
}

fn wildcard(span: &Span) -> Pattern {
    Pattern {
        kind: PatternKind::Wildcard,
        span: span.clone(),
    }
}

fn block_expr(b: Block) -> Expr {
    Expr {
        span: b.span.clone(),
        kind: ExprKind::Block(b),
    }
}

fn empty_block(span: &Span) -> Block {
    Block {
        stmts: Vec::new(),
        trailing: None,
        span: span.clone(),
    }
}

/// Turn a block's tail value into a statement, so the block has type `Unit`.
fn statement_block(mut b: Block) -> Block {
    if let Some(t) = b.trailing.take() {
        let span = t.span.clone();
        b.stmts.push(Stmt {
            kind: StmtKind::Expr(*t),
            span,
        });
    }
    b
}

pub(super) fn lower_expr(e: &mut Expr, own_sort: bool) {
    crate::stack::guard(|| lower_expr_inner(e, own_sort))
}

fn lower_expr_inner(e: &mut Expr, own_sort: bool) {
    let span = e.span.clone();
    let kind = std::mem::replace(&mut e.kind, ExprKind::Bool(false));
    e.kind = match kind {
        ExprKind::Binary {
            op: BinaryOp::Pow,
            lhs,
            rhs,
        } => match (&lhs.kind, &rhs.kind) {
            // Literal powers fold, so `let N = 2 ** 10` stays a constant.
            (ExprKind::Int(b), ExprKind::Int(e))
                if (0..=u32::MAX as i64).contains(e) && b.checked_pow(*e as u32).is_some() =>
            {
                ExprKind::Int(b.pow(*e as u32))
            }
            (ExprKind::Float(b), ExprKind::Float(e)) => ExprKind::Float(b.powf(*e)),
            _ => method(
                *lhs,
                "pow",
                vec![*rhs],
                &span.in_copy(crate::span::next_copy_id()),
            )
            .into_kind(),
        },
        ExprKind::CompareChain { first, rest } => compare_chain(*first, rest),
        // `x == None` is `x.is_none()`, so `None` needs no type of its own.
        ExprKind::Binary {
            op: op @ (BinaryOp::Eq | BinaryOp::Ne),
            lhs,
            rhs,
        } if is_none_lit(&lhs) || is_none_lit(&rhs) => {
            let value = if is_none_lit(&rhs) { *lhs } else { *rhs };
            let m = if op == BinaryOp::Eq {
                "is_none"
            } else {
                "is_some"
            };
            method(
                value,
                m,
                Vec::new(),
                &span.in_copy(crate::span::next_copy_id()),
            )
            .into_kind()
        }
        // `x is None` tests an option; `a is b` compares addresses.
        ExprKind::Binary {
            op: op @ (BinaryOp::Is | BinaryOp::IsNot),
            lhs,
            rhs,
        } => {
            let sp = span.in_copy(crate::span::next_copy_id());
            if matches!(&rhs.kind, ExprKind::Ident { name, .. } if name == "None") {
                let m = if op == BinaryOp::Is {
                    "is_none"
                } else {
                    "is_some"
                };
                method(*lhs, m, Vec::new(), &sp).into_kind()
            } else {
                ExprKind::Binary {
                    op: if op == BinaryOp::Is {
                        BinaryOp::Eq
                    } else {
                        BinaryOp::Ne
                    },
                    lhs: Box::new(method(*lhs, "__id", Vec::new(), &sp)),
                    rhs: Box::new(method(
                        *rhs,
                        "__id",
                        Vec::new(),
                        &span.in_copy(crate::span::next_copy_id()),
                    )),
                }
            }
        }
        ExprKind::Binary {
            op: op @ (BinaryOp::In | BinaryOp::NotIn),
            lhs,
            rhs,
        } => {
            let call = method(
                *rhs,
                "contains",
                vec![*lhs],
                &span.in_copy(crate::span::next_copy_id()),
            );
            if op == BinaryOp::In {
                call.into_kind()
            } else {
                ExprKind::Unary {
                    op: crate::ast::UnaryOp::Not,
                    operand: Box::new(call),
                }
            }
        }
        ExprKind::MethodCall {
            receiver,
            name,
            generics,
            args,
        } if dunder_alias(&name).is_some() => ExprKind::MethodCall {
            receiver,
            name: called_alias(&name),
            generics,
            args,
        },
        ExprKind::Field { receiver, name } if dunder_alias(&name).is_some() => ExprKind::Field {
            receiver,
            name: called_alias(&name),
        },
        // `", ".join(s)` takes a set, a dict or a string like a list, written as a
        // literal or held in a variable.
        ExprKind::MethodCall {
            receiver,
            name,
            generics,
            mut args,
        } if name == "join"
            && matches!(&receiver.kind, ExprKind::Str(_))
            && matches!(args.as_slice(), [a] if matches!(unparen(a).kind,
                ExprKind::Ident { .. }
                    | ExprKind::Field { .. }
                    | ExprKind::SetLit(_)
                    | ExprKind::MapLit(_)
                    | ExprKind::Str(_)
                    | ExprKind::BlockStr(_)
                    | ExprKind::InterpolatedString(_))) =>
        {
            let arg = args.pop().expect("one argument");
            if matches!(&unparen(&arg).kind, ExprKind::MapLit(m) if m.is_empty()) {
                // Nothing to join, and nothing to infer the dict's types from.
                ExprKind::Str(String::new())
            } else {
                let at = arg.span.in_copy(crate::span::next_copy_id());
                ExprKind::MethodCall {
                    receiver,
                    name,
                    generics,
                    args: vec![method(arg, "__items", Vec::new(), &at)],
                }
            }
        }
        // `s.startswith(("a", "b"))` takes the tuple as a list.
        ExprKind::MethodCall {
            receiver,
            name,
            generics,
            mut args,
        } if (name == "startswith" || name == "endswith")
            && args.len() == 1
            && is_tuple_call(&args[0]) =>
        {
            let arg = args.pop().expect("one argument");
            let span = arg.span.clone();
            let ExprKind::Call { args: items, .. } = arg.into_kind() else {
                unreachable!()
            };
            args.push(Expr {
                kind: ExprKind::Array(items),
                span,
            });
            ExprKind::MethodCall {
                receiver,
                name,
                generics,
                args,
            }
        }
        // `xs.sort(reverse: true)` and `xs.sort(key: f)`, as in Python.
        ExprKind::MethodCall {
            receiver,
            name,
            generics,
            args,
        } if name == "sort" && !own_sort && sort_keywords(&args) => {
            let mut key = None;
            let mut desc = false;
            for a in args {
                if let Arg::Named(n, v, _) = a.into_arg() {
                    match (n.as_str(), &v.kind) {
                        ("reverse", ExprKind::Bool(b)) => desc = *b,
                        _ => key = Some(v),
                    }
                }
            }
            let name = match (&key, desc) {
                (Some(_), true) => "__sort_by_key_desc",
                (Some(_), false) => "sort_by_key",
                (None, true) => "sort_desc",
                (None, false) => "sort",
            };
            ExprKind::MethodCall {
                receiver,
                name: name.to_string(),
                generics,
                args: key.into_iter().collect(),
            }
        }
        ExprKind::StepSlice {
            receiver,
            start,
            end,
            step,
        } => {
            let at = || span.in_copy(crate::span::next_copy_id());
            let lit = |kind: ExprKind| Expr { kind, span: at() };
            let has = |x: &Option<Box<Expr>>| lit(ExprKind::Bool(x.is_some()));
            let (has_start, has_end) = (has(&start), has(&end));
            let bound =
                |x: Option<Box<Expr>>| x.map(|b| *b).unwrap_or_else(|| lit(ExprKind::Int(0)));
            method(
                *receiver,
                "__step_slice",
                vec![bound(start), bound(end), *step, has_start, has_end],
                &at(),
            )
            .into_kind()
        }
        ExprKind::Index { receiver, index } if matches!(index.kind, ExprKind::Range { .. }) => {
            let ExprKind::Range {
                start,
                end,
                inclusive,
            } = index.into_kind()
            else {
                unreachable!()
            };
            let end = if inclusive {
                let s = end.span.in_copy(crate::span::next_copy_id());
                Expr {
                    kind: ExprKind::Binary {
                        op: BinaryOp::Add,
                        lhs: end,
                        rhs: Box::new(Expr {
                            kind: ExprKind::Int(1),
                            span: s.in_copy(crate::span::next_copy_id()),
                        }),
                    },
                    span: s,
                }
            } else {
                *end
            };
            method(
                *receiver,
                "slice",
                vec![*start, end],
                &span.in_copy(crate::span::next_copy_id()),
            )
            .into_kind()
        }
        ExprKind::Cast { value, ty } => {
            let target = match &ty.kind {
                TypeKind::Path(p) if p.segments.len() == 1 => p.segments[0].name.to_lowercase(),
                _ => "unsupported".into(),
            };
            let name = match target.as_str() {
                "string" | "str" => "to_string".to_string(),
                other => format!("as_{other}"),
            };
            method(
                *value,
                &name,
                Vec::new(),
                &span.in_copy(crate::span::next_copy_id()),
            )
            .into_kind()
        }
        ExprKind::Tuple(items) if items.is_empty() => ExprKind::Block(empty_block(&span)),
        ExprKind::Tuple(items) => ExprKind::Call {
            callee: Box::new(Expr {
                kind: ExprKind::Ident {
                    name: format!("Tuple{}", items.len()),
                    generics: Vec::new(),
                },
                span: span.in_copy(crate::span::next_copy_id()),
            }),
            args: items,
        },
        ExprKind::Match {
            scrutinee,
            mut arms,
        } => {
            for arm in &mut arms {
                tuple_patterns(&mut arm.pattern);
            }
            ExprKind::Match { scrutinee, arms }
        }
        ExprKind::For {
            mut pattern,
            mut iter,
            mut body,
        } => {
            if !matches!(iter.kind, ExprKind::Range { .. }) {
                let s = iter.span.clone();
                let receiver = std::mem::replace(
                    &mut *iter,
                    Expr {
                        kind: ExprKind::Bool(false),
                        span: s.clone(),
                    },
                );
                *iter = method(
                    receiver,
                    "__for_iter",
                    Vec::new(),
                    &s.in_copy(crate::span::next_copy_id()),
                );
            }
            if matches!(pattern.kind, PatternKind::Tuple { name: None, .. }) {
                let name = format!("__item${}", crate::span::next_copy_id());
                let item_span = pattern.span.in_copy(crate::span::next_copy_id());
                let whole = std::mem::replace(
                    &mut pattern,
                    Pattern {
                        kind: PatternKind::Ident(name.clone()),
                        span: item_span,
                    },
                );
                let init = Expr {
                    kind: ExprKind::Ident {
                        name,
                        generics: Vec::new(),
                    },
                    span: whole.span.in_copy(crate::span::next_copy_id()),
                };
                let mut stmts = Vec::new();
                destructure(&whole, init, false, &mut stmts);
                stmts.append(&mut body.stmts);
                body.stmts = stmts;
            }
            ExprKind::For {
                pattern,
                iter,
                body,
            }
        }
        ExprKind::IfLet {
            mut pattern,
            scrutinee,
            then_branch,
            else_branch,
        } => {
            tuple_patterns(&mut pattern);
            let key = Span {
                end: span.start + 2,
                ..span.clone()
            };
            let (then_branch, else_body) = match else_branch {
                Some(eb) => match *eb {
                    ElseBranch::Block(b) => (then_branch, block_expr(b)),
                    ElseBranch::If(x) => (then_branch, x),
                },
                None => (statement_block(then_branch), block_expr(empty_block(&key))),
            };
            let then_expr = block_expr(then_branch);
            ExprKind::Match {
                scrutinee,
                arms: vec![
                    MatchArm {
                        span: merge_spans(&pattern.span, &then_expr.span),
                        pattern,
                        guard: None,
                        body: then_expr,
                    },
                    MatchArm {
                        pattern: wildcard(&key),
                        guard: None,
                        span: else_body.span.clone(),
                        body: else_body,
                    },
                ],
            }
        }
        ExprKind::WhileLet {
            mut pattern,
            scrutinee,
            body,
        } => {
            tuple_patterns(&mut pattern);
            let key = Span {
                end: span.start + 5,
                ..span.clone()
            };
            let body = statement_block(body);
            let body_span = body.span.clone();
            let brk = Block {
                stmts: vec![Stmt {
                    kind: StmtKind::Break(None),
                    span: key.clone(),
                }],
                trailing: None,
                span: key.clone(),
            };
            let m = Expr {
                kind: ExprKind::Match {
                    scrutinee,
                    arms: vec![
                        MatchArm {
                            span: merge_spans(&pattern.span, &body_span),
                            pattern,
                            guard: None,
                            body: block_expr(body),
                        },
                        MatchArm {
                            pattern: wildcard(&key),
                            guard: None,
                            span: key.clone(),
                            body: block_expr(brk),
                        },
                    ],
                },
                span: span.clone(),
            };
            ExprKind::Loop(Block {
                stmts: vec![Stmt {
                    kind: StmtKind::Expr(m),
                    span: span.clone(),
                }],
                trailing: None,
                span,
            })
        }
        other => other,
    };
}

/// A bare `(p, q)` pattern as the struct pattern `Tuple2 { _0: p, _1: q }`.
fn tuple_patterns(p: &mut Pattern) {
    match &mut p.kind {
        PatternKind::Tuple { name, elements } => {
            for e in elements.iter_mut() {
                tuple_patterns(e);
            }
            if name.is_none() {
                let fields = std::mem::take(elements)
                    .into_iter()
                    .enumerate()
                    .map(|(i, e)| crate::ast::FieldPattern {
                        name: format!("_{i}"),
                        span: e.span.clone(),
                        pattern: Some(e),
                    })
                    .collect::<Vec<_>>();
                p.kind = PatternKind::Struct {
                    name: format!("Tuple{}", fields.len()),
                    fields,
                };
            }
        }
        PatternKind::Struct { fields, .. } => {
            for f in fields {
                if let Some(sub) = &mut f.pattern {
                    tuple_patterns(sub);
                }
            }
        }
        PatternKind::Or(alts) => {
            for a in alts {
                tuple_patterns(a);
            }
        }
        PatternKind::As { pattern, .. } => tuple_patterns(pattern),
        PatternKind::List { prefix, suffix, .. } => {
            for e in prefix.iter_mut().chain(suffix.iter_mut()) {
                tuple_patterns(e);
            }
        }
        _ => {}
    }
}

/// Bind the parts of tuple pattern `p` from `init` as plain lets.
pub(super) fn destructure(p: &Pattern, init: Expr, mutable: bool, out: &mut Vec<Stmt>) {
    let PatternKind::Tuple { elements, .. } = &p.kind else {
        return;
    };
    // The element count rides in the name so the type checker can report
    // `let (a, b) = (1, 2, 3)` as an arity mismatch.
    let tmp = format!("__tuple${}${}", crate::span::next_copy_id(), elements.len());
    let tmp_span = p.span.in_copy(crate::span::next_copy_id());
    out.push(Stmt {
        kind: StmtKind::Let {
            name: tmp.clone(),
            ty: None,
            init: Some(init),
            mutable: false,
        },
        span: tmp_span.clone(),
    });
    for (i, el) in elements.iter().enumerate() {
        let field = Expr {
            kind: ExprKind::Field {
                receiver: Box::new(Expr {
                    kind: ExprKind::Ident {
                        name: tmp.clone(),
                        generics: Vec::new(),
                    },
                    span: el.span.in_copy(crate::span::next_copy_id()),
                }),
                name: format!("_{i}"),
            },
            span: el.span.in_copy(crate::span::next_copy_id()),
        };
        match &el.kind {
            PatternKind::Ident(name) => out.push(Stmt {
                kind: StmtKind::Let {
                    name: name.clone(),
                    ty: None,
                    init: Some(field),
                    mutable,
                },
                span: el.span.clone(),
            }),
            PatternKind::Tuple { name: None, .. } => destructure(el, field, mutable, out),
            // Reading the first item of a list checks its length, so `_`
            // there still reads it.
            _ if i == 0 => out.push(Stmt {
                kind: StmtKind::Expr(field),
                span: el.span.in_copy(crate::span::next_copy_id()),
            }),
            _ => {}
        }
    }
}

/// `let (a, b) = e` as `let t = e; let a = t._0; let b = t._1`.
fn lower_let_tuple(b: &mut Block) -> Result<(), RavenError> {
    if !b.stmts.iter().any(|s| {
        matches!(s.kind, StmtKind::LetTuple { .. })
            || matches!(&s.kind, StmtKind::Assign { target: Expr { kind: ExprKind::Call { callee, .. }, .. }, .. }
                if matches!(&callee.kind, ExprKind::Ident { name, .. } if name.starts_with("Tuple")))
    }) {
        return Ok(());
    }
    let mut out = Vec::with_capacity(b.stmts.len() + 4);
    for stmt in std::mem::take(&mut b.stmts) {
        match stmt.kind {
            StmtKind::Assign {
                target,
                op: crate::ast::AssignOp::Assign,
                value,
            } if matches!(&target.kind, ExprKind::Call { callee, .. }
                if matches!(&callee.kind, ExprKind::Ident { name, .. } if name.starts_with("Tuple"))) =>
            {
                let ExprKind::Call { args, .. } = target.into_kind() else {
                    unreachable!()
                };
                let at = |s: &Span| s.in_copy(crate::span::next_copy_id());
                // `a, b = b, a`: each value goes to a local first, so no tuple
                // is built.
                if matches!(&value.kind, ExprKind::Call { callee, args: vals }
                    if vals.len() == args.len()
                        && matches!(&callee.kind, ExprKind::Ident { name, .. }
                            if *name == format!("Tuple{}", args.len())))
                {
                    let ExprKind::Call { args: vals, .. } = value.into_kind() else {
                        unreachable!()
                    };
                    let id = crate::span::next_copy_id();
                    let mut assigns = Vec::new();
                    for (i, (target, v)) in args.into_iter().zip(vals).enumerate() {
                        let tmp = format!("__swap${id}_{i}");
                        out.push(Stmt {
                            kind: StmtKind::Let {
                                name: tmp.clone(),
                                ty: None,
                                init: Some(v),
                                mutable: false,
                            },
                            span: at(&target.span),
                        });
                        let read = Expr {
                            kind: ExprKind::Ident {
                                name: tmp,
                                generics: Vec::new(),
                            },
                            span: at(&target.span),
                        };
                        assigns.push(Stmt {
                            span: at(&target.span),
                            kind: StmtKind::Assign {
                                target,
                                op: crate::ast::AssignOp::Assign,
                                value: read,
                            },
                        });
                    }
                    out.append(&mut assigns);
                    continue;
                }
                // `(a, b) = (b, a)`: evaluate the right side once, then assign
                // each part.
                let tmp = format!("__tuple${}${}", crate::span::next_copy_id(), args.len());
                out.push(Stmt {
                    kind: StmtKind::Let {
                        name: tmp.clone(),
                        ty: None,
                        init: Some(value),
                        mutable: false,
                    },
                    span: at(&stmt.span),
                });
                // Every item is read before the first target is written, which
                // may be an item of the same list (`xs[1], xs[0] = xs`).
                let mut assigns = Vec::new();
                for (i, target) in args.into_iter().enumerate() {
                    let part = Expr {
                        kind: ExprKind::Field {
                            receiver: Box::new(Expr {
                                kind: ExprKind::Ident {
                                    name: tmp.clone(),
                                    generics: Vec::new(),
                                },
                                span: at(&target.span),
                            }),
                            name: format!("_{i}"),
                        },
                        span: at(&target.span),
                    };
                    let item = format!("__item_of${}", crate::span::next_copy_id());
                    out.push(Stmt {
                        kind: StmtKind::Let {
                            name: item.clone(),
                            ty: None,
                            init: Some(part),
                            mutable: false,
                        },
                        span: at(&target.span),
                    });
                    assigns.push(Stmt {
                        span: at(&target.span),
                        kind: StmtKind::Assign {
                            value: ident(&item, &at(&target.span)),
                            target,
                            op: crate::ast::AssignOp::Assign,
                        },
                    });
                }
                out.append(&mut assigns);
            }
            StmtKind::LetTuple {
                pattern,
                init,
                mutable,
            } => {
                if let Some(bad) = refutable_part(&pattern) {
                    return Err(RavenError::parse(
                        ParseError::Custom(
                            "a `let` tuple pattern takes names, `_`, or nested tuples; use `match` for anything else".into(),
                        ),
                        bad,
                    ));
                }
                if matches!(pattern.kind, PatternKind::List { .. }) {
                    super::flow::destructure_list(&pattern, init, mutable, &mut out, destructure);
                } else {
                    destructure(&pattern, init, mutable, &mut out);
                }
            }
            _ => out.push(stmt),
        }
    }
    b.stmts = out;
    Ok(())
}

fn refutable_part(p: &Pattern) -> Option<Span> {
    match &p.kind {
        PatternKind::Wildcard | PatternKind::Ident(_) => None,
        PatternKind::Tuple {
            name: None,
            elements,
        } => elements.iter().find_map(refutable_part),
        PatternKind::List {
            prefix,
            rest,
            suffix,
        } => prefix
            .iter()
            .chain(rest.iter().map(|r| &**r))
            .chain(suffix)
            .find_map(refutable_part),
        _ => Some(p.span.clone()),
    }
}

/// `let P = e else { .. }` as `let x = match e { P -> x, _ -> { .. } }` for
/// the one name `P` binds.
fn lower_let_else(b: &mut Block) -> Result<(), RavenError> {
    for stmt in &mut b.stmts {
        let StmtKind::LetElse { .. } = &stmt.kind else {
            continue;
        };
        let span = stmt.span.clone();
        let kind = std::mem::replace(&mut stmt.kind, StmtKind::Continue);
        let StmtKind::LetElse {
            pattern,
            init,
            else_block,
            mutable,
        } = kind
        else {
            unreachable!()
        };
        let key = Span {
            end: span.start + 3,
            ..span.clone()
        };
        let mut pattern = pattern;
        tuple_patterns(&mut pattern);
        let mut names = Vec::new();
        pattern_bindings(&pattern, &mut names);
        let else_arm = MatchArm {
            pattern: wildcard(&key),
            guard: None,
            span: else_block.span.clone(),
            body: block_expr(else_block),
        };
        stmt.kind = match names.len() {
            0 => {
                let unit = block_expr(empty_block(&pattern.span));
                StmtKind::Expr(Expr {
                    kind: ExprKind::Match {
                        scrutinee: Box::new(init),
                        arms: vec![
                            MatchArm {
                                span: pattern.span.clone(),
                                pattern,
                                guard: None,
                                body: unit,
                            },
                            else_arm,
                        ],
                    },
                    span,
                })
            }
            1 => {
                let name = names.remove(0);
                let value = Expr {
                    kind: ExprKind::Ident {
                        name: name.clone(),
                        generics: Vec::new(),
                    },
                    span: key.clone(),
                };
                StmtKind::Let {
                    name,
                    ty: None,
                    init: Some(Expr {
                        kind: ExprKind::Match {
                            scrutinee: Box::new(init),
                            arms: vec![
                                MatchArm {
                                    span: pattern.span.clone(),
                                    pattern,
                                    guard: None,
                                    body: value,
                                },
                                else_arm,
                            ],
                        },
                        span,
                    }),
                    mutable,
                }
            }
            _ => {
                return Err(RavenError::parse(
                    ParseError::Custom(
                        "a pattern `let ... else` can bind one name; match the value instead"
                            .into(),
                    ),
                    pattern.span.clone(),
                ))
            }
        };
    }
    Ok(())
}

/// `spawn f(args)` evaluates its arguments where the `spawn` runs.
fn lower_spawn_calls(b: &mut Block) {
    for stmt in &mut b.stmts {
        let StmtKind::Spawn(e) = &stmt.kind else {
            continue;
        };
        if !matches!(e.kind, ExprKind::Call { .. } | ExprKind::MethodCall { .. }) {
            continue;
        }
        let span = stmt.span.clone();
        let StmtKind::Spawn(call) = std::mem::replace(&mut stmt.kind, StmtKind::Continue) else {
            unreachable!()
        };
        *stmt = super::stmt::spawn_call(call, span);
    }
}

/// `spawn f(args)` as a value: the arguments are evaluated here, then
/// `__spawn_task` runs the call in a new goroutine.
fn lower_spawn_expr(e: &mut Expr) {
    let ExprKind::Call { callee, args } = &mut e.kind else {
        return;
    };
    if !matches!(&callee.kind, ExprKind::Ident { name, .. } if name == "__spawn_task")
        || args.len() != 1
        || !matches!(
            args[0].kind,
            ExprKind::Call { .. } | ExprKind::MethodCall { .. }
        )
    {
        return;
    }
    let call = std::mem::replace(&mut args[0].kind, ExprKind::Bool(false));
    let call_span = args[0].span.clone();
    let (lets, closure) = super::stmt::spawn_parts(
        Expr {
            kind: call,
            span: call_span,
        },
        true,
    );
    args[0] = closure;
    if lets.is_empty() {
        return;
    }
    let span = e.span.clone();
    let task = std::mem::replace(&mut e.kind, ExprKind::Bool(false));
    let block_span = span.in_copy(crate::span::next_copy_id());
    e.kind = ExprKind::Block(Block {
        stmts: lets,
        trailing: Some(Box::new(Expr { kind: task, span })),
        span: block_span,
    });
}

/// `assert c, m` as `if not c { panic("assertion failed: " + m) }`, where the
/// message defaults to the condition's source text.
fn lower_assert(b: &mut Block) {
    for stmt in &mut b.stmts {
        if !matches!(stmt.kind, StmtKind::Assert { .. }) {
            continue;
        }
        let span = stmt.span.clone();
        let StmtKind::Assert {
            cond,
            message,
            text,
        } = std::mem::replace(&mut stmt.kind, StmtKind::Continue)
        else {
            unreachable!()
        };
        let at = |kind: ExprKind| Expr {
            kind,
            span: span.in_copy(crate::span::next_copy_id()),
        };
        let prefix = at(ExprKind::Str("assertion failed: ".to_string()));
        let message = match message {
            Some(m) => method(
                prefix,
                "concat",
                vec![m],
                &span.in_copy(crate::span::next_copy_id()),
            ),
            None => at(ExprKind::Str(format!("assertion failed: {text}"))),
        };
        let panic = at(ExprKind::Call {
            callee: Box::new(at(ExprKind::Ident {
                name: "panic".to_string(),
                generics: Vec::new(),
            })),
            args: vec![message],
        });
        let body = Block {
            stmts: vec![Stmt {
                kind: StmtKind::Expr(panic),
                span: span.clone(),
            }],
            trailing: None,
            span: span.clone(),
        };
        stmt.kind = StmtKind::Expr(at(ExprKind::If {
            cond: Box::new(at(ExprKind::Unary {
                op: crate::ast::UnaryOp::Not,
                operand: Box::new(cond),
            })),
            then_branch: body,
            else_branch: None,
        }));
    }
}

/// Names a pattern binds, in order. A capitalized bare name is a variant.
pub(super) fn pattern_bindings(p: &Pattern, out: &mut Vec<String>) {
    match &p.kind {
        PatternKind::Ident(n) => {
            if !n.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
                out.push(n.clone());
            }
        }
        PatternKind::Tuple { elements, .. } => {
            for e in elements {
                pattern_bindings(e, out);
            }
        }
        PatternKind::Struct { fields, .. } => {
            for f in fields {
                match &f.pattern {
                    Some(sub) => pattern_bindings(sub, out),
                    None => out.push(f.name.clone()),
                }
            }
        }
        PatternKind::Or(alts) => {
            if let Some(a) = alts.first() {
                pattern_bindings(a, out);
            }
        }
        PatternKind::As { pattern, name, .. } => {
            pattern_bindings(pattern, out);
            out.push(name.clone());
        }
        PatternKind::List {
            prefix,
            rest,
            suffix,
        } => {
            for e in prefix.iter().chain(rest.as_deref()).chain(suffix.iter()) {
                pattern_bindings(e, out);
            }
        }
        _ => {}
    }
}

/// `xs[N]` on a value is an index, though it parses like type arguments.
fn index_not_type_args(e: &mut Expr, values: &std::collections::HashSet<String>) {
    let ExprKind::Ident { name, generics } = &e.kind else {
        return;
    };
    if generics.len() != 1 || !values.contains(name) {
        return;
    }
    let TypeKind::Path(p) = &generics[0].kind else {
        return;
    };
    if p.segments.len() != 1 || !p.segments[0].generics.is_empty() {
        return;
    }
    let index_name = p.segments[0].name.clone();
    let index_span = generics[0].span.clone();
    let receiver = Expr {
        kind: ExprKind::Ident {
            name: name.clone(),
            generics: Vec::new(),
        },
        span: e.span.clone(),
    };
    let index = Expr {
        kind: ExprKind::Ident {
            name: index_name,
            generics: Vec::new(),
        },
        span: index_span.clone(),
    };
    e.span = merge_spans(&e.span, &index_span);
    e.kind = ExprKind::Index {
        receiver: Box::new(receiver),
        index: Box::new(index),
    };
}

/// Whether a `sort` call's arguments are `key:` and a literal `reverse:`,
/// each at most once, with at least one of them.
fn sort_keywords(args: &[Expr]) -> bool {
    let (mut key, mut rev) = (0, 0);
    for a in args {
        match &a.kind {
            ExprKind::NamedArg { name, .. } if name == "key" => key += 1,
            ExprKind::NamedArg { name, value }
                if name == "reverse" && matches!(value.kind, ExprKind::Bool(_)) =>
            {
                rev += 1
            }
            _ => return false,
        }
    }
    key + rev > 0 && key <= 1 && rev <= 1
}

/// Whether `e` calls a Python method whose forms live in `std.builtins`.
fn python_method(e: &Expr) -> bool {
    let ExprKind::MethodCall { name, args, .. } = &e.kind else {
        return false;
    };
    let first = args.first().map(|a| &a.kind);
    match name.as_str() {
        "lstrip" | "rstrip" | "splitlines" | "rindex" | "isalpha" | "isdigit" | "isalnum"
        | "isspace" | "isupper" | "islower" | "swapcase" | "casefold" | "removeprefix"
        | "removesuffix" | "zfill" | "center" | "ljust" | "rjust" | "expandtabs" | "format"
        | "count_by" | "update" | "copy" | "issubset" | "issuperset" | "isdisjoint" | "discard" => {
            true
        }
        "strip" | "index" => args.len() == 1,
        "split" => args.len() != 1,
        "rsplit" => args.len() < 2,
        "get" => args.len() == 2,
        "pop" => !args.is_empty(),
        "count" => args.len() == 1 && !matches!(first, Some(ExprKind::Lambda { .. })),
        "startswith" | "endswith" => {
            args.len() == 1
                && !matches!(
                    first,
                    Some(ExprKind::Str(_) | ExprKind::InterpolatedString(_))
                )
        }
        _ => false,
    }
}

/// Whether `e` is a call into `std.builtins` that the builtin rewrites emit.
fn needs_builtins_module(e: &Expr) -> bool {
    let name = match &e.kind {
        ExprKind::Call { callee, .. } => match &callee.kind {
            ExprKind::Ident { name, .. } => name,
            _ => return false,
        },
        ExprKind::MethodCall { name, .. } => name,
        _ => return false,
    };
    matches!(
        name.as_str(),
        "__any"
            | "__all"
            | "__divmod"
            | "__pow_mod"
            | "__ord"
            | "__chr"
            | "__zip3"
            | "__input"
            | "__bool"
            | "__round_to"
            | "__to_set"
            | "__to_dict"
            | "__sorted_by_key_desc"
            | "__sort_by_key_desc"
    )
}

/// Each argument as a list: a list is itself, a set, dict or string lists
/// its items.
fn items_of(args: Vec<Expr>, span: &Span) -> Vec<Expr> {
    args.into_iter()
        .map(|a| {
            let at = span.in_copy(crate::span::next_copy_id());
            method(a, "__items", Vec::new(), &at)
        })
        .collect()
}

/// A tuple literal, which has already become a `TupleN(...)` call.
fn is_tuple_call(e: &Expr) -> bool {
    let ExprKind::Call { callee, .. } = &e.kind else {
        return false;
    };
    matches!(&callee.kind, ExprKind::Ident { name, generics }
        if generics.is_empty()
            && name.strip_prefix("Tuple").is_some_and(|n| n.parse::<u8>().is_ok()))
}

/// `set()` and `dict()` are empty collection literals unless the program
/// declares a value or function of that name.
const BUILTINS: &[&str] = &[
    "set",
    "dict",
    "list",
    "len",
    "sum",
    "min",
    "max",
    "sorted",
    "reversed",
    "enumerate",
    "zip",
    "str",
    "range",
    "int",
    "float",
    "abs",
    "round",
    "print",
    "any",
    "all",
    "map",
    "filter",
    "ord",
    "chr",
    "divmod",
    "pow",
    "bool",
    "hash",
    "repr",
    "input",
];

fn is_builtin_name(n: &str) -> bool {
    BUILTINS.contains(&n)
}

/// `x **= y` as `x = x ** y`.
fn lower_pow_assign(b: &mut Block) -> Result<(), RavenError> {
    // Indexing a class runs its `index` method, so an index may only be the
    // place itself, where the store calls `set_index` instead.
    fn name_path(e: &Expr) -> bool {
        match &e.kind {
            ExprKind::Ident { .. } | ExprKind::SelfLower => true,
            ExprKind::Field { receiver, .. } => name_path(receiver),
            ExprKind::Paren(x) => name_path(x),
            _ => false,
        }
    }
    fn pure_place(e: &Expr) -> bool {
        match &e.kind {
            ExprKind::Index { receiver, index } => {
                name_path(receiver) && !super::stmt::has_effects(index)
            }
            ExprKind::Paren(x) => pure_place(x),
            _ => name_path(e),
        }
    }
    for s in &mut b.stmts {
        let StmtKind::Assign {
            target,
            op: op @ crate::ast::AssignOp::Pow,
            value,
        } = &mut s.kind
        else {
            continue;
        };
        if !pure_place(target) {
            return Err(RavenError::parse(
                ParseError::Custom(
                    "`**=` needs a plain name, field, or index; write `x = x ** y`".into(),
                ),
                target.span.clone(),
            ));
        }
        let rhs = std::mem::replace(
            value,
            Expr {
                kind: ExprKind::Bool(false),
                span: s.span.clone(),
            },
        );
        let mut read = target.clone();
        visit::expr(&mut read, &mut |e: &mut Expr| {
            e.span = e.span.in_copy(crate::span::next_copy_id())
        });
        *value = Expr {
            kind: ExprKind::Binary {
                op: BinaryOp::Pow,
                lhs: Box::new(read),
                rhs: Box::new(rhs),
            },
            span: s.span.in_copy(crate::span::next_copy_id()),
        };
        *op = crate::ast::AssignOp::Assign;
    }
    Ok(())
}

fn is_none_lit(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Paren(x) => is_none_lit(x),
        ExprKind::Ident { name, .. } => name == "None",
        _ => false,
    }
}

/// `a < b < c` as `a < b and b < c`, evaluating each operand once and in
/// order, and stopping at the first false comparison. Every operand but the
/// last that is not a literal is read once into a local first.
fn compare_chain(first: Expr, rest: Vec<(BinaryOp, Expr)>) -> ExprKind {
    fn fresh(s: &Span) -> Span {
        s.in_copy(crate::span::next_copy_id())
    }
    fn literal(e: &Expr) -> bool {
        matches!(
            e.kind,
            ExprKind::Int(_) | ExprKind::Float(_) | ExprKind::Bool(_) | ExprKind::Str(_)
        )
    }
    fn bin(op: BinaryOp, lhs: Expr, rhs: Expr) -> Expr {
        let span = fresh(&lhs.span);
        if matches!(op, BinaryOp::Eq | BinaryOp::Ne) && (is_none_lit(&lhs) || is_none_lit(&rhs)) {
            let value = if is_none_lit(&rhs) { lhs } else { rhs };
            let m = if op == BinaryOp::Eq {
                "is_none"
            } else {
                "is_some"
            };
            return method(value, m, Vec::new(), &span);
        }
        Expr {
            kind: ExprKind::Binary {
                op,
                lhs: Box::new(lhs),
                rhs: Box::new(rhs),
            },
            span,
        }
    }
    /// `{ let t = value; then(t, t') }`, or `then(value, copy)` for a literal.
    fn snapshot(value: Expr, then: impl FnOnce(Expr, Expr) -> Expr) -> Expr {
        if literal(&value) || is_none_lit(&value) {
            let mut again = value.clone();
            again.span = fresh(&again.span);
            return then(value, again);
        }
        let name = format!("__cmp${}", crate::span::next_copy_id());
        let at = fresh(&value.span);
        let body = then(ident(&name, &fresh(&at)), ident(&name, &fresh(&at)));
        Expr {
            kind: ExprKind::Block(Block {
                stmts: vec![Stmt {
                    kind: StmtKind::Let {
                        name,
                        ty: None,
                        init: Some(value),
                        mutable: false,
                    },
                    span: at.clone(),
                }],
                trailing: Some(Box::new(body)),
                span: fresh(&at),
            }),
            span: at,
        }
    }
    fn build(prev: Expr, mut rest: Vec<(BinaryOp, Expr)>) -> Expr {
        crate::stack::guard(move || {
            let (op, x) = rest.remove(0);
            if rest.is_empty() {
                return bin(op, prev, x);
            }
            snapshot(x, |x, again| {
                bin(BinaryOp::And, bin(op, prev, x), build(again, rest))
            })
        })
    }
    snapshot(first, |first, _| build(first, rest)).into_kind()
}

/// `xs[a..b] = ys` as `xs.__set_slice(a, b, ys)`.
fn lower_slice_assign(b: &mut Block) {
    for s in &mut b.stmts {
        let StmtKind::Assign {
            target,
            op: crate::ast::AssignOp::Assign,
            ..
        } = &s.kind
        else {
            continue;
        };
        let ExprKind::Index { index, .. } = &target.kind else {
            continue;
        };
        if !matches!(index.kind, ExprKind::Range { .. }) {
            continue;
        }
        let StmtKind::Assign { target, value, .. } =
            std::mem::replace(&mut s.kind, StmtKind::Continue)
        else {
            unreachable!()
        };
        let ExprKind::Index { receiver, index } = target.into_kind() else {
            unreachable!()
        };
        let ExprKind::Range {
            start,
            end,
            inclusive,
        } = index.into_kind()
        else {
            unreachable!()
        };
        let at = |e: &Expr| e.span.in_copy(crate::span::next_copy_id());
        let end = if inclusive {
            let one = Expr {
                kind: ExprKind::Int(1),
                span: at(&end),
            };
            let span = at(&end);
            Expr {
                kind: ExprKind::Binary {
                    op: BinaryOp::Add,
                    lhs: end,
                    rhs: Box::new(one),
                },
                span,
            }
        } else {
            *end
        };
        let call = method(
            *receiver,
            "__set_slice",
            vec![*start, end, value],
            &s.span.in_copy(crate::span::next_copy_id()),
        );
        s.kind = StmtKind::Expr(call);
    }
}

pub(super) fn method(receiver: Expr, name: &str, args: Vec<Expr>, span: &Span) -> Expr {
    Expr {
        kind: ExprKind::MethodCall {
            receiver: Box::new(receiver),
            name: name.to_string(),
            generics: Vec::new(),
            args,
        },
        span: span.clone(),
    }
}

/// Python-style builtins: `len(x)` is `x.len()`, `min(xs)` is
/// `xs.min().unwrap()`, `range(a, b)` is `a..b`, and so on, unless the file
/// defines or imports a function by that name.
/// Whether a `print` call's keyword arguments are only `sep` and `end`, each
/// at most once, with at least one of them. Anything else falls through to
/// the ordinary named-argument check, which reports it.
fn print_keywords(args: &[Expr]) -> bool {
    let (mut sep, mut end) = (0, 0);
    for a in args {
        if let ExprKind::NamedArg { name, .. } = &a.kind {
            match name.as_str() {
                "sep" => sep += 1,
                "end" => end += 1,
                _ => return false,
            }
        }
    }
    sep + end > 0 && sep <= 1 && end <= 1
}

pub(super) fn ident(name: &str, span: &Span) -> Expr {
    Expr {
        kind: ExprKind::Ident {
            name: name.into(),
            generics: Vec::new(),
        },
        span: span.clone(),
    }
}

fn call(name: &str, args: Vec<Expr>, span: &Span) -> Expr {
    let callee = ident(name, &span.in_copy(crate::span::next_copy_id()));
    Expr {
        kind: ExprKind::Call {
            callee: Box::new(callee),
            args,
        },
        span: span.clone(),
    }
}

/// The forms each builtin accepts, for the error on any other call shape.
fn builtin_forms(name: &str) -> &'static str {
    match name {
        "len" => "len(x)",
        "sum" => "sum(xs), sum(xs, start)",
        "min" | "max" => "min(xs), min(xs, key: f), min(xs, default: d), min(a, b, ...)",
        "sorted" => "sorted(xs), sorted(xs, key: f), sorted(xs, reverse: true)",
        "reversed" => "reversed(xs)",
        "enumerate" => "enumerate(xs), enumerate(xs, start), enumerate(xs, start: n)",
        "zip" => "zip(a, b), zip(a, b, c)",
        "range" => "range(stop), range(start, stop), range(start, stop, step)",
        "round" => "round(x), round(x, n)",
        "pow" => "pow(base, exp), pow(base, exp, mod)",
        "divmod" => "divmod(a, b)",
        "map" => "map(f, xs)",
        "filter" => "filter(f, xs)",
        "any" | "all" => "any(xs) over a list of bool",
        "dict" => "dict(), dict(pairs), dict(name: value, ...)",
        "set" => "set(), set(xs)",
        "input" => "input(), input(prompt)",
        "str" | "int" | "float" | "bool" | "list" => "a conversion of one value",
        _ => "a call with one argument",
    }
}

/// A builtin passed as an argument, `map(int, parts)` or `key: len`, as the
/// lambda `x => int(x)`; `str.lower` as `x => x.lower()`.
fn builtin_values(e: &mut Expr, values: &std::collections::HashSet<String>) {
    let args = match &mut e.kind {
        ExprKind::Call { args, .. } | ExprKind::MethodCall { args, .. } => args,
        _ => return,
    };
    for a in args.iter_mut() {
        let slot = match &mut a.kind {
            ExprKind::NamedArg { value, .. } => &mut **value,
            _ => a,
        };
        let span = slot.span.clone();
        let at = || span.in_copy(crate::span::next_copy_id());
        let param = format!("__arg${}", crate::span::next_copy_id());
        let body = match &slot.kind {
            ExprKind::Ident { name, generics }
                if generics.is_empty()
                    && !values.contains(name)
                    && matches!(
                        name.as_str(),
                        "len"
                            | "str"
                            | "int"
                            | "float"
                            | "bool"
                            | "abs"
                            | "repr"
                            | "hash"
                            | "ord"
                            | "chr"
                            | "round"
                            | "sorted"
                            | "list"
                            | "set"
                            | "sum"
                            | "min"
                            | "max"
                            | "reversed"
                    ) =>
            {
                let mut c = call(name, vec![ident(&param, &at())], &at());
                if builtin_call(&mut c, values).is_some() {
                    continue;
                }
                c
            }
            ExprKind::Field { receiver, name }
                if matches!(&receiver.kind, ExprKind::Ident { name: t, generics }
                    if generics.is_empty()
                        && !values.contains(t)
                        && matches!(t.as_str(), "str" | "int" | "float" | "list" | "dict" | "set")) =>
            {
                method(ident(&param, &at()), name, Vec::new(), &at())
            }
            _ => continue,
        };
        *slot = Expr {
            kind: ExprKind::Lambda {
                params: vec![crate::ast::LambdaParam {
                    name: param,
                    ty: None,
                    span: at(),
                }],
                ret: None,
                body: crate::ast::LambdaBody::Expr(Box::new(body)),
                params_inferred: false,
            },
            span,
        };
    }
}

fn builtin_call(e: &mut Expr, values: &std::collections::HashSet<String>) -> Option<RavenError> {
    let ExprKind::Call { callee, args } = &mut e.kind else {
        return None;
    };
    let ExprKind::Ident { name, generics } = &callee.kind else {
        return None;
    };
    if !generics.is_empty() || values.contains(name) || !is_builtin_name(name) {
        return None;
    }
    if name == "print" && print_keywords(args) {
        // `print(a, b, sep: ", ", end: "")`, as in Python.
        let span = e.span.clone();
        let inner = |s: &Span| s.in_copy(crate::span::next_copy_id());
        let mut sep = None;
        let mut end = None;
        let mut values = Vec::new();
        for a in std::mem::take(args) {
            match a.into_arg() {
                Arg::Named(name, value, _) if name == "sep" => sep = Some(value),
                Arg::Named(name, value, _) if name == "end" => end = Some(value),
                Arg::Named(name, value, span) => values.push(Expr {
                    kind: ExprKind::NamedArg {
                        name,
                        value: Box::new(value),
                    },
                    span,
                }),
                Arg::Positional(a) => values.push(a),
            }
        }
        let lit = |t: &str| Expr {
            kind: ExprKind::Str(t.into()),
            span: inner(&span),
        };
        let sep = sep.unwrap_or_else(|| lit(" "));
        let end = end.unwrap_or_else(|| lit("\n"));
        let mut items = Vec::new();
        for v in values {
            // Through interpolation, which also converts C numeric types.
            items.push(Expr {
                span: inner(&span),
                kind: ExprKind::InterpolatedString(vec![crate::ast::StrFragment::Expr(Box::new(
                    v,
                ))]),
            });
        }
        if items.is_empty() {
            items.push(lit(""));
        }
        let list = Expr {
            kind: ExprKind::Array(items),
            span: inner(&span),
        };
        *e = call("__print_with", vec![list, sep, end], &span);
        return None;
    }
    let name = name.clone();
    let span = e.span.clone();
    let inner = |s: &Span| s.in_copy(crate::span::next_copy_id());
    let mut pos: Vec<Expr> = Vec::new();
    let mut named: Vec<(String, Expr)> = Vec::new();
    for a in std::mem::take(args) {
        match a.into_arg() {
            Arg::Named(n, v, _) => named.push((n, v)),
            Arg::Positional(a) => pos.push(a),
        }
    }
    let mut take = |key: &str| {
        named
            .iter()
            .position(|(n, _)| n == key)
            .map(|i| named.remove(i).1)
    };
    let key = matches!(name.as_str(), "sorted" | "min" | "max")
        .then(|| take("key"))
        .flatten();
    let reverse = (name == "sorted").then(|| take("reverse")).flatten();
    let default = matches!(name.as_str(), "min" | "max")
        .then(|| take("default"))
        .flatten();
    let start = (name == "enumerate").then(|| take("start")).flatten();
    let dict_kw = name == "dict" && pos.is_empty() && !named.is_empty();
    let bad = |name: &str, span: &Span| {
        Some(RavenError::parse(
            ParseError::Custom(format!(
                "this call does not match a form of the builtin `{name}`; it takes {}",
                builtin_forms(name)
            )),
            span.clone(),
        ))
    };
    if !named.is_empty() && !dict_kw {
        return bad(&name, &span);
    }
    let reverse = match reverse.map(Expr::into_kind) {
        None => None,
        Some(ExprKind::Bool(b)) => Some(b),
        Some(_) => {
            return Some(RavenError::parse(
                ParseError::Custom("`reverse:` takes `true` or `false` written out".into()),
                span,
            ))
        }
    };
    let one = |m: &str, pos: &mut Vec<Expr>| method(pos.remove(0), m, Vec::new(), &span);
    let n = pos.len();
    let new = match name.as_str() {
        "dict" if dict_kw => Expr {
            kind: ExprKind::MapLit(
                named
                    .drain(..)
                    .map(|(k, v)| {
                        let key = Expr {
                            kind: ExprKind::Str(k),
                            span: inner(&v.span),
                        };
                        (key, v)
                    })
                    .collect(),
            ),
            span: span.clone(),
        },
        "len" if n == 1 => one("len", &mut pos),
        "sum" if n == 1 => one("sum", &mut pos),
        // `sum(xs, start)` folds with `+`, so it works for any type with `+`.
        "sum" if n == 2 => {
            let start = pos.pop().expect("start");
            let xs = pos.pop().expect("xs");
            let id = crate::span::next_copy_id();
            let (a, b) = (format!("__sum_a${id}"), format!("__sum_b${id}"));
            let param = |n: &str| crate::ast::LambdaParam {
                name: n.to_string(),
                ty: None,
                span: inner(&span),
            };
            let body = Expr {
                kind: ExprKind::Binary {
                    op: BinaryOp::Add,
                    lhs: Box::new(ident(&a, &inner(&span))),
                    rhs: Box::new(ident(&b, &inner(&span))),
                },
                span: inner(&span),
            };
            let f = Expr {
                kind: ExprKind::Lambda {
                    params: vec![param(&a), param(&b)],
                    ret: None,
                    body: crate::ast::LambdaBody::Expr(Box::new(body)),
                    params_inferred: false,
                },
                span: inner(&span),
            };
            method(xs, "fold", vec![start, f], &span)
        }
        "sorted" if n == 1 => {
            let xs = pos.remove(0);
            match (key, reverse) {
                (Some(f), Some(true)) => method(xs, "__sorted_by_key_desc", vec![f], &span),
                (Some(f), _) => method(xs, "sorted_by_key", vec![f], &span),
                (None, Some(true)) => {
                    let sorted = method(xs, "sorted", Vec::new(), &inner(&span));
                    method(sorted, "reversed", Vec::new(), &span)
                }
                (None, _) => method(xs, "sorted", Vec::new(), &span),
            }
        }
        "reversed" if n == 1 => one("reversed", &mut pos),
        "list" if n == 1 => one("to_list", &mut pos),
        "set" if n == 1 => one("__to_set", &mut pos),
        "dict" if n == 1 => one("__to_dict", &mut pos),
        // Through `__enumerate_from`, so an iterator also yields tuples.
        "enumerate" if n + usize::from(start.is_some()) <= 2 && n >= 1 => {
            let from = start
                .or_else(|| (n == 2).then(|| pos.pop().expect("start")))
                .unwrap_or_else(|| Expr {
                    kind: ExprKind::Int(0),
                    span: inner(&span),
                });
            method(pos.remove(0), "__enumerate_from", vec![from], &span)
        }
        "str" if n == 1 => one("to_string", &mut pos),
        "int" if n == 1 => one("as_int", &mut pos),
        "float" if n == 1 => one("as_float", &mut pos),
        "bool" if n == 1 => one("__bool", &mut pos),
        "hash" if n == 1 => one("hash", &mut pos),
        "repr" if n == 1 => one("repr", &mut pos),
        "abs" if n == 1 => one("abs", &mut pos),
        "round" if n == 1 => one("round", &mut pos),
        "round" if n == 2 => {
            let digits = pos.pop().expect("digits");
            method(pos.remove(0), "__round_to", vec![digits], &span)
        }
        "str" | "int" | "float" | "bool" if n == 0 => Expr {
            kind: match name.as_str() {
                "str" => ExprKind::Str(String::new()),
                "int" => ExprKind::Int(0),
                "float" => ExprKind::Float(0.0),
                _ => ExprKind::Bool(false),
            },
            span: span.clone(),
        },
        "any" if n == 1 => call("__any", items_of(pos, &span), &span),
        "all" if n == 1 => call("__all", items_of(pos, &span), &span),
        "map" | "filter" if n == 2 => {
            let xs = pos.pop().expect("xs");
            method(xs, &name, pos, &span)
        }
        "divmod" if n == 2 => call("__divmod", pos, &span),
        "pow" if n == 2 => {
            let exp = pos.pop().expect("exp");
            method(pos.remove(0), "pow", vec![exp], &span)
        }
        "pow" if n == 3 => call("__pow_mod", pos, &span),
        "ord" if n == 1 => call("__ord", pos, &span),
        "chr" if n == 1 => call("__chr", pos, &span),
        "input" if n <= 1 => {
            if pos.is_empty() {
                pos.push(Expr {
                    kind: ExprKind::Str(String::new()),
                    span: inner(&span),
                });
            }
            call("__input", pos, &span)
        }
        "print" if n != 1 => {
            // `print(a, b)` prints its arguments separated by spaces.
            let mut frags = Vec::new();
            for (i, a) in pos.into_iter().enumerate() {
                if i > 0 {
                    frags.push(crate::ast::StrFragment::Literal(" ".into()));
                }
                frags.push(crate::ast::StrFragment::Expr(Box::new(a)));
            }
            let text = Expr {
                kind: ExprKind::InterpolatedString(frags),
                span: inner(&span),
            };
            call("print", vec![text], &span)
        }
        "zip" if n == 2 => {
            let a = pos.remove(0);
            method(a, "zip", items_of(pos, &span), &span)
        }
        "zip" if n == 3 => {
            // All three are evaluated before any is listed: a later one may
            // change an earlier one.
            let mut stmts = Vec::new();
            let mut names = Vec::new();
            for a in pos {
                let tmp = format!("__zip${}", crate::span::next_copy_id());
                names.push(ident(&tmp, &inner(&a.span)));
                stmts.push(Stmt {
                    span: inner(&a.span),
                    kind: StmtKind::Let {
                        name: tmp,
                        ty: None,
                        init: Some(a),
                        mutable: false,
                    },
                });
            }
            let at = inner(&span);
            block_expr(Block {
                stmts,
                trailing: Some(Box::new(call("__zip3", items_of(names, &at), &at))),
                span: span.clone(),
            })
        }
        "min" | "max" if n == 1 || key.is_some() => {
            let xs = if n == 1 {
                pos.remove(0)
            } else {
                Expr {
                    kind: ExprKind::Array(pos),
                    span: inner(&span),
                }
            };
            let found = match key {
                Some(f) => method(xs, &format!("{name}_by_key"), vec![f], &inner(&span)),
                None => method(xs, &name, Vec::new(), &inner(&span)),
            };
            match default {
                Some(d) => method(found, "unwrap_or", vec![d], &span),
                None => method(found, "unwrap", Vec::new(), &span),
            }
        }
        // `min(a, b, c)` is `__min2(__min2(a, b), c)`.
        "min" | "max" if n >= 2 && default.is_none() => {
            let f = format!("__{name}2");
            let mut it = pos.into_iter();
            let mut acc = it.next().expect("first");
            for x in it {
                acc = call(&f, vec![acc, x], &inner(&span));
            }
            acc.span = span.clone();
            acc
        }
        "range" if n == 3 => call("__range_step", pos, &span),
        "range" if n == 1 || n == 2 => {
            let end = pos.pop().expect("range end");
            let start = pos.pop().unwrap_or(Expr {
                kind: ExprKind::Int(0),
                span: inner(&span),
            });
            Expr {
                kind: ExprKind::Range {
                    start: Box::new(start),
                    end: Box::new(end),
                    inclusive: false,
                },
                span: span.clone(),
            }
        }
        "print" => {
            if let ExprKind::Call { args, .. } = &mut e.kind {
                *args = pos;
            }
            return None;
        }
        _ => return bad(&name, &span),
    };
    *e = new;
    None
}

fn empty_collection_call(e: &mut Expr, values: &std::collections::HashSet<String>) {
    let ExprKind::Call { callee, args } = &e.kind else {
        return;
    };
    let ExprKind::Ident { name, generics } = &callee.kind else {
        return;
    };
    if !args.is_empty() || !generics.is_empty() || values.contains(name) {
        return;
    }
    e.kind = match name.as_str() {
        "set" => ExprKind::SetLit(Vec::new()),
        "dict" => ExprKind::MapLit(Vec::new()),
        _ => return,
    };
}

fn unparen(e: &Expr) -> &Expr {
    match &e.kind {
        ExprKind::Paren(inner) => unparen(inner),
        _ => e,
    }
}
