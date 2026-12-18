//! Body walk: the second resolver pass.
//!
//! Walks every declaration body and inner expression in the file,
//! recording use site bindings in a [`ResolutionMap`]. The module
//! scope and import bindings must already be populated by
//! [`super::items::collect_items`] and
//! [`super::imports::resolve_imports`].
//!
//! The walker is structured as recursive `walk_*` functions, one per
//! AST node category. Each function owns its local scope frames and is
//! responsible for popping anything it pushes.

use crate::ast::{
    Block, Decl, DeclKind, Enum, ExprKind, File, FunctionBody, Impl, LambdaBody, Pattern,
    PatternKind, Stmt, StmtKind, Trait, TypeKind, TypePath, VariantPayload,
};
use crate::ast::{Expr, Struct, Type};
use crate::error::{RavenError, ResolveError};
use crate::span::Span;

use super::bindings::{Binding, DeclId, ResolutionMap};
use super::scope::{ScopeKind, ScopeStack};

/// Insert a parameter binding, rejecting a name that already appears in the
/// same parameter list (which would otherwise silently shadow the earlier one,
/// so reads selected the last). A repeated `_` is allowed: it never binds a
/// usable name.
fn insert_param(scope: &mut ScopeStack, name: &str, span: Span) -> Result<(), RavenError> {
    if name == "_" {
        scope.insert_shadowing(name, Binding::Param(span.clone()), span);
        Ok(())
    } else {
        scope.insert(name, Binding::Param(span.clone()), span)
    }
}

/// Walk every body in `file`, recording bindings in `map`.
pub fn walk_file(
    file: &File,
    scope: &mut ScopeStack,
    map: &mut ResolutionMap,
) -> Result<(), RavenError> {
    for decl in &file.items {
        if let DeclKind::Struct(s) = &decl.kind {
            let fields = s.fields.iter().map(|f| f.name.clone()).collect();
            scope.class_fields.insert(s.name.clone(), fields);
        }
    }
    for (idx, decl) in file.items.iter().enumerate() {
        walk_decl(decl, DeclId(idx), scope, map)?;
    }
    Ok(())
}

pub(crate) fn walk_decl(
    decl: &Decl,
    id: DeclId,
    scope: &mut ScopeStack,
    map: &mut ResolutionMap,
) -> Result<(), RavenError> {
    match &decl.kind {
        DeclKind::Function(f) => {
            scope.push(ScopeKind::Function);
            push_generics(scope, &f.generics, &decl.span, map)?;
            for p in &f.params {
                insert_param(scope, &p.name, p.span.clone())?;
                walk_type(&p.ty, scope, map)?;
            }
            if let Some(r) = &f.ret {
                walk_type(r, scope, map)?;
            }
            walk_function_body(&f.body, scope, map)?;
            scope.pop();
        }
        DeclKind::Struct(s) => walk_struct(s, scope, map)?,
        DeclKind::Trait(t) => walk_trait(t, scope, map)?,
        DeclKind::Enum(e) => walk_enum(e, scope, map)?,
        DeclKind::Impl(i) => walk_impl(i, id, scope, map)?,
        DeclKind::Extern(ext) => {
            for item in &ext.items {
                for p in &item.params {
                    walk_type(&p.ty, scope, map)?;
                }
                if let Some(r) = &item.ret {
                    walk_type(r, scope, map)?;
                }
            }
        }
        DeclKind::Const(c) => {
            if let Some(t) = &c.ty {
                walk_type(t, scope, map)?;
            }
            walk_expr(&c.value, scope, map)?;
        }
        DeclKind::Let(l) => {
            if let Some(t) = &l.ty {
                walk_type(t, scope, map)?;
            }
            if let Some(e) = &l.init {
                walk_expr(e, scope, map)?;
            }
        }
        DeclKind::Import(_) => {
            // Already resolved by the imports pass.
        }
        DeclKind::Macro(_) | DeclKind::MacroCall(_) | DeclKind::Stmt(_) => {
            // Macros are expanded before the compiler parses; only the
            // formatter produces this node, so resolution has nothing to do.
        }
    }
    Ok(())
}

fn walk_struct(
    s: &Struct,
    scope: &mut ScopeStack,
    map: &mut ResolutionMap,
) -> Result<(), RavenError> {
    scope.push(ScopeKind::Function);
    push_generics(scope, &s.generics, &s.span, map)?;
    for f in &s.fields {
        walk_type(&f.ty, scope, map)?;
    }
    scope.pop();
    Ok(())
}

fn walk_trait(
    t: &Trait,
    scope: &mut ScopeStack,
    map: &mut ResolutionMap,
) -> Result<(), RavenError> {
    // A trait body is an implicit `Self`-bearing context: methods may
    // take `self`, annotate parameters as `Self`, and reference `Self`
    // in their signatures, exactly like an `impl` block. Push an `Impl`
    // frame and bind `Self` so those uses resolve rather than reporting
    // `SelfOutsideImpl`.
    scope.push(ScopeKind::Impl);
    let _ = scope.insert("Self", Binding::SelfType, t.span.clone());
    push_generics(scope, &t.generics, &t.span, map)?;
    for sup in &t.supertraits {
        for seg in &sup.segments {
            for arg in &seg.generics {
                walk_type(arg, scope, map)?;
            }
        }
    }
    for member in &t.members {
        scope.push(ScopeKind::Impl);
        push_generics(scope, &member.generics, &member.span, map)?;
        for p in &member.params {
            if p.name == "self" {
                scope.insert_shadowing("self", Binding::SelfValue, p.span.clone());
            } else {
                insert_param(scope, &p.name, p.span.clone())?;
                walk_type(&p.ty, scope, map)?;
            }
        }
        if let Some(r) = &member.ret {
            walk_type(r, scope, map)?;
        }
        walk_function_body(&member.body, scope, map)?;
        scope.pop();
    }
    scope.pop();
    Ok(())
}

fn walk_enum(e: &Enum, scope: &mut ScopeStack, map: &mut ResolutionMap) -> Result<(), RavenError> {
    scope.push(ScopeKind::Function);
    push_generics(scope, &e.generics, &e.span, map)?;
    for v in &e.variants {
        match &v.payload {
            VariantPayload::Unit => {}
            VariantPayload::Tuple(tys) => {
                for t in tys {
                    walk_type(t, scope, map)?;
                }
            }
            VariantPayload::Struct(fields) => {
                for f in fields {
                    walk_type(&f.ty, scope, map)?;
                }
            }
        }
    }
    scope.pop();
    Ok(())
}

fn walk_impl(
    i: &Impl,
    _id: DeclId,
    scope: &mut ScopeStack,
    map: &mut ResolutionMap,
) -> Result<(), RavenError> {
    scope.push(ScopeKind::Impl);
    push_generics(scope, &i.generics, &i.span, map)?;
    // Bind Self to the implementing type. The "implementing type" is
    // `for_type` if present (trait impl), else `trait_or_type` (inherent
    // impl).
    let _ = scope.insert("Self", Binding::SelfType, i.span.clone());
    let target = i.for_type.as_ref().unwrap_or(&i.trait_or_type);
    let fields = target
        .segments
        .last()
        .and_then(|s| scope.class_fields.get(&s.name).cloned())
        .unwrap_or_default();
    let methods = i.items.iter().map(|f| f.name.clone()).collect();
    let outer_members = scope.self_members.replace((fields, methods));
    // Resolve the type path(s) in the head.
    walk_type_path(&i.trait_or_type, scope, map)?;
    if let Some(for_ty) = &i.for_type {
        walk_type_path(for_ty, scope, map)?;
    }
    for item in &i.items {
        scope.push(ScopeKind::Function);
        push_generics(scope, &item.generics, &item.span, map)?;
        for p in &item.params {
            if p.name == "self" {
                scope.insert_shadowing("self", Binding::SelfValue, p.span.clone());
            } else {
                insert_param(scope, &p.name, p.span.clone())?;
                walk_type(&p.ty, scope, map)?;
            }
        }
        if let Some(r) = &item.ret {
            walk_type(r, scope, map)?;
        }
        walk_function_body(&item.body, scope, map)?;
        scope.pop();
    }
    scope.self_members = outer_members;
    scope.pop();
    Ok(())
}

fn push_generics(
    scope: &mut ScopeStack,
    generics: &[crate::ast::GenericParam],
    owner: &Span,
    map: &mut ResolutionMap,
) -> Result<(), RavenError> {
    for g in generics {
        scope.insert(
            &g.name,
            Binding::GenericParam {
                owner: owner.clone(),
                name: g.name.clone(),
            },
            g.span.clone(),
        )?;
        // Trait bounds are themselves type paths and need their leading
        // name resolved against the current scope.
        for bound in &g.bounds {
            walk_type_path(bound, scope, map)?;
        }
    }
    Ok(())
}

fn walk_function_body(
    body: &FunctionBody,
    scope: &mut ScopeStack,
    map: &mut ResolutionMap,
) -> Result<(), RavenError> {
    match body {
        FunctionBody::Block(b) => walk_block(b, scope, map),
        FunctionBody::Expr(e) => walk_expr(e, scope, map),
        FunctionBody::None | FunctionBody::Implicit(_) => Ok(()),
    }
}

fn walk_block(
    block: &Block,
    scope: &mut ScopeStack,
    map: &mut ResolutionMap,
) -> Result<(), RavenError> {
    scope.push(ScopeKind::Block);
    for stmt in &block.stmts {
        walk_stmt(stmt, scope, map)?;
    }
    if let Some(t) = &block.trailing {
        walk_expr(t, scope, map)?;
    }
    scope.pop();
    Ok(())
}

fn walk_stmt(
    stmt: &Stmt,
    scope: &mut ScopeStack,
    map: &mut ResolutionMap,
) -> Result<(), RavenError> {
    match &stmt.kind {
        StmtKind::LetElse { .. }
        | StmtKind::LetTuple { .. }
        | StmtKind::Assert { .. }
        | StmtKind::ChainAssign { .. }
        | StmtKind::With { .. }
        | StmtKind::Try { .. }
        | StmtKind::Raise(_)
        | StmtKind::Pass => {
            unreachable!("surface syntax is desugared after parsing")
        }
        StmtKind::Fun(f) => {
            return Err(RavenError::resolve(
                ResolveError::Other(format!("`fun {}` cannot be declared here", f.name)),
                stmt.span.clone(),
            )
            .with_hint("declare it inside a function body, or at the top level"))
        }
        StmtKind::Yield(_) => {
            return Err(RavenError::resolve(
                ResolveError::Other(
                    "`yield` only works in a `fun` that returns `Iterator[T]`".into(),
                ),
                stmt.span.clone(),
            ))
        }
        StmtKind::Let {
            name,
            ty,
            init,
            mutable: _,
        } => {
            if let Some(t) = ty {
                walk_type(t, scope, map)?;
            }
            if let Some(e) = init {
                walk_expr(e, scope, map)?;
            }
            scope.insert_shadowing(name, Binding::Local(stmt.span.clone()), stmt.span.clone());
        }
        StmtKind::Return(e) => {
            if let Some(e) = e {
                walk_expr(e, scope, map)?;
            }
        }
        StmtKind::Break(e) => {
            if let Some(e) = e {
                walk_expr(e, scope, map)?;
            }
        }
        StmtKind::Continue => {}
        StmtKind::Defer(e) | StmtKind::Spawn(e) => walk_expr(e, scope, map)?,
        StmtKind::Assign { target, value, .. } => {
            if let ExprKind::Ident { name, .. } = &target.kind {
                if scope.is_captured_local(name) {
                    return Err(RavenError::resolve(
                        ResolveError::AssignToCapture(name.clone()),
                        target.span.clone(),
                    )
                    .with_hint(format!(
                        "declare `{name}` with `var` so a lambda and this function share it; a `spawn` gets its own copy, so send results back over a channel"
                    )));
                }
            }
            walk_expr(target, scope, map)?;
            walk_expr(value, scope, map)?;
        }
        StmtKind::Expr(e) => walk_expr(e, scope, map)?,
    }
    Ok(())
}

fn walk_expr(
    expr: &Expr,
    scope: &mut ScopeStack,
    map: &mut ResolutionMap,
) -> Result<(), RavenError> {
    crate::stack::guard(|| walk_expr_inner(expr, scope, map))
}

fn walk_expr_inner(
    expr: &Expr,
    scope: &mut ScopeStack,
    map: &mut ResolutionMap,
) -> Result<(), RavenError> {
    match &expr.kind {
        ExprKind::IfLet { .. } | ExprKind::WhileLet { .. } => unreachable!("surface syntax is desugared after parsing"),
        ExprKind::Int(_)
        | ExprKind::Float(_)
        | ExprKind::Bool(_)
        | ExprKind::Str(_)
        | ExprKind::BlockStr(_)
        | ExprKind::Char(_)
        // A macro call only appears in formatter-parsed source (the compile
        // pipeline expands macros first), so there are no names to resolve.
        | ExprKind::MacroCall(_)
        | ExprKind::CStr(_) => {}
        ExprKind::SelfLower => {
            if !scope.in_impl() {
                return Err(RavenError::resolve(
                    ResolveError::SelfOutsideImpl,
                    expr.span.clone(),
                ));
            }
            // `self` is bound (as `SelfValue`) only when the enclosing method
            // declares it as a parameter. Without that, the back end has no
            // `self` value to produce, so reject the use here with a clear
            // message rather than letting it surface as a confusing codegen
            // error (a field access on a Unit `self`).
            if !matches!(
                scope.lookup("self").map(|e| &e.binding),
                Some(Binding::SelfValue)
            ) {
                return Err(RavenError::resolve(
                    ResolveError::SelfNotMethodParam,
                    expr.span.clone(),
                )
                .with_hint("add `self` as the method's first parameter: `fun name(self, ...)`"));
            }
            map.bind_use(&expr.span, Binding::SelfValue);
        }
        ExprKind::SelfUpper => {
            if !scope.in_impl() {
                return Err(RavenError::resolve(
                    ResolveError::SelfOutsideImpl,
                    expr.span.clone(),
                ));
            }
            map.bind_use(&expr.span, Binding::SelfType);
        }
        ExprKind::Ident { name, generics } => {
            // An explicit binding in scope always wins. This lets a user
            // shadow a builtin name by importing it: `import std/io { print }`
            // binds `print` to the stdlib function, which then takes
            // precedence over the built in `print` free function.
            //
            // A free identifier a macro template introduced resolves at the
            // macro's definition site (the module scope), not the call site,
            // so a caller's local of the same name cannot capture it.
            // The `__` prelude helpers are what desugared code calls
            // (`print(.., sep: ..)`, `spawn { }`); a user local of the same
            // name must not capture them, so they skip scope lookup.
            let prelude = || {
                PRELUDE_FUNCTIONS
                    .iter()
                    .find(|(n, _)| *n == name)
                    .and_then(|(n, module)| {
                        scope.lookup_module(&super::stdlib::mangle_stdlib_fn(module, n))
                    })
            };
            let internal = name.starts_with("__") && PRELUDE_FUNCTIONS.iter().any(|(n, _)| n == name);
            let resolved = if internal {
                prelude()
            } else if scope.is_def_site(&expr.span) {
                scope.lookup_module(name)
            } else {
                scope.lookup(name)
            };
            let resolved = resolved.or_else(prelude);
            if let Some(entry) = resolved {
                let binding = entry.binding.clone();
                map.bind_use(&expr.span, binding);
                for g in generics {
                    walk_type(g, scope, map)?;
                }
            } else if is_builtin_ctor_name(name) {
                // Built in constructor identifiers (`None`, `Some`, `Ok`,
                // `Err`), the `print` free function, and the
                // internal `__io_*` intrinsics bypass scope lookup. The
                // type checker recognizes them and assigns the correct
                // type at the call site.
                for g in generics {
                    walk_type(g, scope, map)?;
                }
            } else {
                let err = unresolved(name, &expr.span, false, scope);
                scope.errors.push(err);
            }
        }
        ExprKind::StructLit {
            name,
            generics,
            fields,
        } => {
            // The struct name itself is a use site; if it isn't in
            // scope as a struct or import, raise UnresolvedName.
            let entry = scope.lookup(name).ok_or_else(|| {
                RavenError::resolve(
                    ResolveError::UnresolvedName(name.clone()),
                    expr.span.clone(),
                )
            })?;
            // The span attached to the StructLit covers the whole
            // literal, including the brace block. We record the
            // binding against that span; the type checker can subset
            // it later if needed.
            let binding = entry.binding.clone();
            map.bind_use(&expr.span, binding);
            for g in generics {
                walk_type(g, scope, map)?;
            }
            for f in fields {
                walk_expr(&f.value, scope, map)?;
            }
        }
        ExprKind::InterpolatedString(fragments) => {
            // Each embedded `${expr}` is a normal expression that may
            // reference names in scope at the literal's location. The
            // parser parsed each fragment against a synthetic source
            // path, so their use sites are bound under disjoint keys.
            for frag in fragments {
                if let crate::ast::StrFragment::Expr(e) = frag {
                    walk_expr(e, scope, map)?;
                }
            }
        }
        ExprKind::Array(items) | ExprKind::Tuple(items) | ExprKind::SetLit(items) => {
            for e in items {
                walk_expr(e, scope, map)?;
            }
        }
        ExprKind::MapLit(pairs) => {
            for (k, v) in pairs {
                walk_expr(k, scope, map)?;
                walk_expr(v, scope, map)?;
            }
        }
        ExprKind::Cast { .. } | ExprKind::Comprehension { .. } => {
                unreachable!("surface syntax is desugared after parsing")
            }
        ExprKind::Paren(e) => walk_expr(e, scope, map)?,
        ExprKind::NamedArg { .. } => {
            return Err(RavenError::resolve(
                crate::error::ResolveError::Other(
                    "named arguments only work on functions and class constructors".into(),
                ),
                expr.span.clone(),
            ))
        }
        ExprKind::Block(b) => walk_block(b, scope, map)?,
        ExprKind::Unary { operand, .. } => walk_expr(operand, scope, map)?,
        ExprKind::Binary { lhs, rhs, .. } => {
            walk_expr(lhs, scope, map)?;
            walk_expr(rhs, scope, map)?;
        }
        ExprKind::Range { start, end, .. } => {
            walk_expr(start, scope, map)?;
            walk_expr(end, scope, map)?;
        }
        ExprKind::Call { callee, args } => {
            walk_expr(callee, scope, map)?;
            for a in args {
                walk_expr(a, scope, map)?;
            }
        }
        ExprKind::MethodCall {
            receiver,
            generics,
            args,
            ..
        } => {
            walk_expr(receiver, scope, map)?;
            for g in generics {
                walk_type(g, scope, map)?;
            }
            for a in args {
                walk_expr(a, scope, map)?;
            }
        }
        ExprKind::MethodChoice {
            receiver,
            generics,
            args,
            choices,
            ..
        } => {
            walk_expr(receiver, scope, map)?;
            for g in generics {
                walk_type(g, scope, map)?;
            }
            for a in args {
                match &a.kind {
                    ExprKind::NamedArg { value, .. } => walk_expr(value, scope, map)?,
                    _ => walk_expr(a, scope, map)?,
                }
            }
            // A layout holds stand-ins for the arguments, alone or as the
            // items of a `*` list or `**` dict, and the defaults it fills.
            for e in choices.iter().flat_map(|(_, a)| a) {
                match &e.kind {
                    _ if e.as_choice_arg().is_some() => {}
                    ExprKind::Array(xs) => {
                        for x in xs.iter().filter(|x| x.as_choice_arg().is_none()) {
                            walk_expr(x, scope, map)?;
                        }
                    }
                    ExprKind::MapLit(pairs) => {
                        for (k, v) in pairs {
                            walk_expr(k, scope, map)?;
                            if v.as_choice_arg().is_none() {
                                walk_expr(v, scope, map)?;
                            }
                        }
                    }
                    _ => walk_expr(e, scope, map)?,
                }
            }
            // The method name itself is resolved by the type checker
            // once the receiver type is known. We deliberately do not
            // bind it here.
        }
        ExprKind::Field { receiver, .. } => walk_expr(receiver, scope, map)?,
        ExprKind::Index { receiver, index } => {
            walk_expr(receiver, scope, map)?;
            walk_expr(index, scope, map)?;
        }
        ExprKind::Try(e) => walk_expr(e, scope, map)?,
        ExprKind::If {
            cond,
            then_branch,
            else_branch,
        } => {
            walk_expr(cond, scope, map)?;
            walk_block(then_branch, scope, map)?;
            if let Some(eb) = else_branch {
                match eb.as_ref() {
                    crate::ast::ElseBranch::If(e) => walk_expr(e, scope, map)?,
                    crate::ast::ElseBranch::Block(b) => walk_block(b, scope, map)?,
                }
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            walk_expr(scrutinee, scope, map)?;
            for arm in arms {
                scope.push(ScopeKind::Pattern);
                bind_pattern(&arm.pattern, scope)?;
                if let Some(g) = &arm.guard {
                    walk_expr(g, scope, map)?;
                }
                walk_expr(&arm.body, scope, map)?;
                scope.pop();
            }
        }
        ExprKind::Loop(b) => walk_block(b, scope, map)?,
        ExprKind::While { cond, body } => {
            walk_expr(cond, scope, map)?;
            walk_block(body, scope, map)?;
        }
        ExprKind::LoopElse { .. } | ExprKind::Walrus { .. } => {}
        ExprKind::CompareChain { .. } => {}
        ExprKind::StepSlice { .. } => {}
        ExprKind::For {
            pattern,
            iter,
            body,
        } => {
            walk_expr(iter, scope, map)?;
            scope.push(ScopeKind::Pattern);
            bind_pattern(pattern, scope)?;
            walk_block(body, scope, map)?;
            scope.pop();
        }
        ExprKind::Lambda {
            params, ret, body, ..
        } => {
            scope.push_lambda();
            for p in params {
                insert_param(scope, &p.name, p.span.clone())?;
                if let Some(t) = &p.ty {
                    walk_type(t, scope, map)?;
                }
            }
            if let Some(r) = ret {
                walk_type(r, scope, map)?;
            }
            match body {
                LambdaBody::Block(b) => walk_block(b, scope, map)?,
                LambdaBody::Expr(e) => walk_expr(e, scope, map)?,
            }
            scope.pop();
        }
    }
    Ok(())
}

/// Bind every identifier introduced by `pattern` in the current scope
/// (which the caller is expected to push as `ScopeKind::Pattern`).
fn bind_pattern(pattern: &Pattern, scope: &mut ScopeStack) -> Result<(), RavenError> {
    match &pattern.kind {
        PatternKind::Wildcard | PatternKind::Literal(_) | PatternKind::Range { .. } => {}
        PatternKind::Ident(name) => {
            // An identifier in a pattern always binds a fresh name in
            // this scope. The resolver cannot tell at this point
            // whether the user intended to match an enum constructor
            // (`None`, `Some(x)`); the type checker reconciles that
            // later using the scrutinee's type.
            scope.insert_shadowing(
                name,
                Binding::PatternBinding(pattern.span.clone()),
                pattern.span.clone(),
            );
        }
        PatternKind::Tuple { elements, .. } | PatternKind::Or(elements) => {
            for e in elements {
                bind_pattern(e, scope)?;
            }
        }
        PatternKind::As {
            pattern,
            name,
            name_span,
        } => {
            bind_pattern(pattern, scope)?;
            scope.insert_shadowing(
                name,
                Binding::PatternBinding(name_span.clone()),
                name_span.clone(),
            );
        }
        PatternKind::List {
            prefix,
            rest,
            suffix,
        } => {
            for e in prefix.iter().chain(rest.as_deref()).chain(suffix.iter()) {
                bind_pattern(e, scope)?;
            }
        }
        PatternKind::Struct { fields, .. } => {
            for f in fields {
                if let Some(inner) = &f.pattern {
                    bind_pattern(inner, scope)?;
                } else {
                    // Shorthand `{ name }` introduces `name` directly.
                    scope.insert_shadowing(
                        &f.name,
                        Binding::PatternBinding(f.span.clone()),
                        f.span.clone(),
                    );
                }
            }
        }
    }
    Ok(())
}

fn walk_type(ty: &Type, scope: &mut ScopeStack, map: &mut ResolutionMap) -> Result<(), RavenError> {
    match &ty.kind {
        TypeKind::Unit => Ok(()),
        TypeKind::Path(p) => walk_type_path(p, scope, map),
        TypeKind::Optional(inner) => walk_type(inner, scope, map),
        TypeKind::Dyn(p) => walk_type_path(p, scope, map),
        TypeKind::Function { params, ret } => {
            for p in params {
                walk_type(p, scope, map)?;
            }
            walk_type(ret, scope, map)
        }
    }
}

fn walk_type_path(
    path: &TypePath,
    scope: &mut ScopeStack,
    map: &mut ResolutionMap,
) -> Result<(), RavenError> {
    // The leading segment is a name we must resolve. Subsequent
    // segments are member lookups against the leading binding and are
    // the type checker's responsibility.
    let head = &path.segments[0];
    // `Self` is bound by an `impl` frame on the scope stack. If
    // present there it resolves to `SelfType`; otherwise the lookup
    // below raises `UnresolvedName`, which the dedicated check inside
    // `walk_expr` for `ExprKind::SelfUpper` already covers in
    // expression position.
    if head.name == "Self" {
        if let Some(entry) = scope.lookup("Self") {
            let binding = entry.binding.clone();
            map.bind_use(&head.span, binding);
            for g in &head.generics {
                walk_type(g, scope, map)?;
            }
            for seg in &path.segments[1..] {
                for g in &seg.generics {
                    walk_type(g, scope, map)?;
                }
            }
            return Ok(());
        }
        return Err(RavenError::resolve(
            ResolveError::SelfOutsideImpl,
            head.span.clone(),
        ));
    }

    // Built in primitive type names are unconditionally accepted; the
    // type checker is responsible for assigning them concrete kinds.
    if is_builtin_type_name(&head.name) {
        // Walk generic args anyway.
        for g in &head.generics {
            walk_type(g, scope, map)?;
        }
        for seg in &path.segments[1..] {
            for g in &seg.generics {
                walk_type(g, scope, map)?;
            }
        }
        return Ok(());
    }

    let Some(entry) = scope.lookup(&head.name) else {
        let err = unresolved(&head.name, &head.span, true, scope);
        scope.errors.push(err);
        return Ok(());
    };
    let binding = entry.binding.clone();
    // A module-qualified type name (`net.TcpStream`) is not supported: a module
    // alias names no type. Report it here with a pointer to the selector import,
    // instead of accepting the alias and failing later as an opaque type error.
    if path.segments.len() > 1 && matches!(&binding, Binding::ImportAlias(_)) {
        let member = &path.segments[1].name;
        return Err(RavenError::resolve(
            ResolveError::Other(format!(
                "module-qualified type names like `{0}.{member}` are not supported; \
                 import the type with a selector, for example `from std.{0} import {member}`",
                head.name
            )),
            head.span.clone(),
        ));
    }
    map.bind_use(&head.span, binding);
    for g in &head.generics {
        walk_type(g, scope, map)?;
    }
    for seg in &path.segments[1..] {
        for g in &seg.generics {
            walk_type(g, scope, map)?;
        }
    }
    Ok(())
}

/// Builtin type names known to the resolver. These bypass scope
/// lookup; the type checker assigns them their concrete meaning.
/// `cannot find name`, with a hint: the Raven spelling of a Python name,
/// a `self.` member, or the closest name in scope.
fn unresolved(
    name: &str,
    span: &crate::span::Span,
    in_type: bool,
    scope: &ScopeStack,
) -> RavenError {
    let err = RavenError::resolve(ResolveError::UnresolvedName(name.to_string()), span.clone());
    if let Some(h) = foreign_hint(name, in_type) {
        return err.with_hint(h);
    }
    let has_self = matches!(
        scope.lookup("self").map(|e| &e.binding),
        Some(Binding::SelfValue)
    );
    if let (false, true, Some((fields, methods))) = (in_type, has_self, &scope.self_members) {
        if fields.iter().any(|f| f == name) {
            return err.with_hint(format!("`{name}` is a field; write `self.{name}`"));
        }
        if methods.iter().any(|m| m == name) {
            return err.with_hint(format!("`{name}` is a method; write `self.{name}()`"));
        }
    }
    if in_type {
        let alias = match name {
            "integer" | "Integer" | "i64" | "i32" | "long" => Some("int"),
            "string" | "String" | "Str" => Some("str"),
            "boolean" | "Boolean" | "Bool" => Some("bool"),
            "double" | "f64" | "Float" => Some("float"),
            "List" => Some("list"),
            "Dict" => Some("dict"),
            "Set" => Some("set"),
            _ => None,
        };
        if let Some(a) = alias {
            return err.with_hint(format!("did you mean `{a}`?"));
        }
    }
    let builtins: &[&str] = if in_type {
        &[
            "int", "float", "bool", "str", "char", "list", "dict", "set", "Option", "Result",
        ]
    } else {
        &["print", "len", "range", "None", "Some", "Ok", "Err"]
    };
    let candidates = scope
        .visible_names()
        .filter(|n| !n.starts_with("__") && !n.contains('.'))
        .filter(|n| {
            // Types are capitalized or builtin; values are not.
            let upper = n.starts_with(|c: char| c.is_ascii_uppercase());
            !in_type || upper
        })
        .chain(builtins.iter().copied());
    match crate::error::closest_match(name, candidates) {
        Some(c) => err.with_hint(format!("did you mean `{c}`?")),
        None => err,
    }
}

/// Canned hints for names Python programmers reach for.
fn foreign_hint(name: &str, in_type: bool) -> Option<&'static str> {
    Some(match name {
        "None" if in_type => "leave out `-> None`: a function without `->` returns nothing",
        "nil" | "null" | "NULL" => "Raven writes the empty option as `None`",
        "pass" => "an empty block is just `{}`; `pass` is not needed",
        "global" | "nonlocal" => {
            "not needed in Raven: a function can assign a module-level `var` directly, and a lambda can assign the `var`s it uses"
        }
        "del" => "Raven has no `del`; remove an item with the collection's `remove` method",
        "except" | "finally" => "`except` and `finally` follow a `try { ... }` block",
        "raise" => "`raise` needs an error value: `raise error(\"bad input\")`",
        "await" => "Raven has no `async`; run work concurrently with `spawn` and channels",
        _ => return None,
    })
}

fn is_builtin_type_name(name: &str) -> bool {
    matches!(
        name,
        "Int"
            | "Float"
            | "Bool"
            | "String"
            | "Char"
            | "Unit"
            | "Array"
            | "Option"
            | "Result"
            | "Vec"
            | "List"
            | "CString"
            | "CStr"
            | "CInt"
            | "CLong"
            | "CSize"
            | "CFloat"
            | "CDouble"
            | "CPtr"
            | "CFnPtr"
            | "Any"
    )
}

/// Builtin constructor identifiers. These appear in expressions
/// (`None`, `Some(x)`, `Ok(v)`, `Err(e)`) and are recognized by the
/// type checker. The resolver bypasses scope lookup for them so they
/// can be used without an explicit import. `print` is treated the same
/// way: it is a built in free function intrinsic whose call sites are
/// wired to the runtime by the codegen back end.
///
/// The `__io_*` and `__str_*` names are internal stdlib intrinsics: the
/// bundled `std/io` and `std/string` sources call them to reach the
/// runtime's byte-level symbols. The leading `__` marks them internal;
/// users do not write them directly (they use the modules' exported
/// functions). They bypass scope lookup the same way the print builtins
/// do.
/// Free functions of prelude modules usable without an import, as
/// `(name, module)`.
const PRELUDE_FUNCTIONS: &[(&str, &str)] = &[
    ("error", "error"),
    ("error_kind", "error"),
    ("__min2", "core"),
    ("__range_step", "core"),
    ("__print_with", "core"),
    ("__repr_enter", "core"),
    ("__repr_leave", "core"),
    ("__max2", "core"),
    ("__fmt_float", "string"),
    ("__fmt_pad", "string"),
    ("__spawn_task", "core"),
    ("__any", "builtins"),
    ("__all", "builtins"),
    ("__divmod", "builtins"),
    ("__pow_mod", "builtins"),
    ("__ord", "builtins"),
    ("__chr", "builtins"),
    ("__zip3", "builtins"),
    ("__input", "builtins"),
];

fn is_builtin_ctor_name(name: &str) -> bool {
    matches!(
        name,
        "None"
            | "Some"
            | "Ok"
            | "Err"
            | "print"
            | "type_name"
            | "field_names"
            | "field_types"
            | "variant_names"
            | "variant_field_types"
            | "to_any"
            | "cast"
            | "type_name_of"
            | "field_names_of"
            | "get_field"
            | "set_field"
            | "isinstance"
            | "__downcast"
            | "__ptr_alloc"
            | "__ptr_free"
            | "__ptr_load"
            | "__ptr_store"
            | "__ptr_offset"
            | "__ptr_is_null"
            | "__ptr_null"
            | "__ptr_keep"
            | "__ptr_release"
            | "__io_print_str"
            | "__io_println_str"
            | "__io_read_line"
            | "__panic"
            | "panic"
            | "__str_len"
            | "__str_byte_at"
            | "__str_substring"
            | "__str_from_byte"
            | "__str_concat"
    )
}
