//! Declaration type collection pass.
//!
//! Walks every top level `Decl` and inserts its signature into the
//! [`TypeEnv`]. Function bodies are not inspected; only signatures and
//! shape (struct fields, enum variants, trait method signatures, impl
//! method signatures) are recorded.

use std::collections::HashMap;

use crate::ast::{
    DeclKind, Enum, Expr, ExprKind, Function, GenericParam, Impl, Struct, Trait, Type, TypeKind,
    TypePath, UnaryOp, VariantPayload,
};
use crate::error::{RavenError, TypeError};
use crate::resolve::{Binding, DeclId, ResolvedFile};
use crate::span::Span;

use super::env::{
    EnumSig, FieldSig, FnSig, GenericParamSig, ImplSig, StructSig, TraitSig, TypeEnv,
    VariantPayloadSig, VariantSig,
};
use super::expr::ty_custom;
use super::ty::{FfiTy, ParamId, Ty};

/// A small lexical scope of generic parameters introduced by an
/// enclosing declaration. Layered as a stack of frames so methods
/// inside an `impl` see both the impl's parameters and their own.
#[derive(Debug, Default, Clone)]
pub struct GenericScope {
    frames: Vec<HashMap<String, ParamId>>,
}

impl GenericScope {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self) {
        self.frames.push(HashMap::new());
    }

    pub fn pop(&mut self) {
        self.frames.pop();
    }

    pub fn insert(&mut self, name: &str, id: ParamId) {
        if let Some(top) = self.frames.last_mut() {
            top.insert(name.to_string(), id);
        }
    }

    pub fn lookup(&self, name: &str) -> Option<&ParamId> {
        for frame in self.frames.iter().rev() {
            if let Some(p) = frame.get(name) {
                return Some(p);
            }
        }
        None
    }
}

/// Walk `resolved` and populate `env` with every top level signature.
pub fn collect_declarations(
    resolved: &ResolvedFile<'_>,
    env: &mut TypeEnv,
) -> Result<(), RavenError> {
    let file = resolved.file;

    // First sub pass: gather struct, enum, and trait names so types
    // referenced by later signatures can be looked up regardless of
    // declaration order. The generic parameter lists are recorded here
    // so other signatures can refer to them via Ty::Param immediately.
    for (idx, decl) in file.items.iter().enumerate() {
        let id = DeclId(idx);
        match &decl.kind {
            DeclKind::Struct(s) => {
                let generics = collect_generic_params(&s.generics, &decl.span, resolved);
                env.structs.insert(
                    id,
                    StructSig {
                        name: s.name.clone(),
                        generics,
                        fields: Vec::new(),
                        repr_c: s.repr_c,
                        base: None,
                        abstract_methods: s.abstract_methods.clone(),
                        span: s.span.clone(),
                    },
                );
            }
            DeclKind::Enum(e) => {
                let generics = collect_generic_params(&e.generics, &decl.span, resolved);
                env.enums.insert(
                    id,
                    EnumSig {
                        name: e.name.clone(),
                        generics,
                        variants: Vec::new(),
                        span: e.span.clone(),
                    },
                );
            }
            DeclKind::Trait(t) => {
                let generics = collect_generic_params(&t.generics, &decl.span, resolved);
                env.traits.insert(
                    id,
                    TraitSig {
                        name: t.name.clone(),
                        generics,
                        methods: HashMap::new(),
                        method_order: Vec::new(),
                        supers: t
                            .supertraits
                            .iter()
                            .filter_map(|p| p.segments.last().map(|s| s.name.clone()))
                            .collect(),
                        super_args: Vec::new(),
                        span: t.span.clone(),
                    },
                );
            }
            _ => {}
        }
    }

    let by_name: HashMap<&str, DeclId> = file
        .items
        .iter()
        .enumerate()
        .filter_map(|(i, d)| match &d.kind {
            DeclKind::Struct(s) => Some((s.name.as_str(), DeclId(i))),
            _ => None,
        })
        .collect();
    for (idx, decl) in file.items.iter().enumerate() {
        if let DeclKind::Struct(s) = &decl.kind {
            let base = s.base.as_deref().and_then(|b| by_name.get(b).copied());
            if let Some(sig) = env.structs.get_mut(&DeclId(idx)) {
                sig.base = base;
            }
        }
    }

    // Traits first: a `dyn Trait` type copies the trait's method list when
    // it is resolved, so a signature resolved before its trait was filled
    // would build an empty vtable.
    for (idx, decl) in file.items.iter().enumerate() {
        if let DeclKind::Trait(t) = &decl.kind {
            fill_trait(DeclId(idx), t, resolved, env)?;
        }
    }

    // Second sub pass: now that every named type is known, fill in
    // signatures, field types, variant payloads, and trait methods.
    for (idx, decl) in file.items.iter().enumerate() {
        let id = DeclId(idx);
        match &decl.kind {
            DeclKind::Function(f) => {
                let mut scope = GenericScope::new();
                scope.push();
                let generics = collect_generic_params(&f.generics, &decl.span, resolved);
                push_generics_into_scope(&mut scope, &generics);
                let sig = collect_fn_sig(f, resolved, env, None, &scope, generics)?;
                scope.pop();
                env.functions.insert(id, sig);
            }
            DeclKind::Struct(s) => fill_struct(id, s, resolved, env)?,
            DeclKind::Enum(e) => fill_enum(id, e, resolved, env)?,
            DeclKind::Trait(t) => fill_trait(id, t, resolved, env)?,
            DeclKind::Impl(i) => fill_impl(i, resolved, env)?,
            DeclKind::Extern(ext) => {
                let scope = GenericScope::new();
                for (item_idx, item) in ext.items.iter().enumerate() {
                    let params = item
                        .params
                        .iter()
                        .map(|p| resolve_ty(&p.ty, resolved, env, None, &scope))
                        .collect::<Result<Vec<_>, _>>()?;
                    let ret = match &item.ret {
                        Some(t) => resolve_ty(t, resolved, env, None, &scope)?,
                        None => Ty::Unit,
                    };
                    env.externs.insert(
                        (id, item_idx),
                        FnSig {
                            name: item.name.clone(),
                            generics: Vec::new(),
                            params,
                            ret,
                            span: item.span.clone(),
                            has_self: false,
                            variadic: item.variadic,
                        },
                    );
                }
            }
            DeclKind::Const(c) => {
                let scope = GenericScope::new();
                let ty = match &c.ty {
                    Some(t) => resolve_ty(t, resolved, env, None, &scope)?,
                    // An unannotated `const` infers its type from a literal
                    // initializer, like a module-level `let`. A `const` requires
                    // a constant initializer, so a non-literal one is reported
                    // separately during lowering; ask for an annotation here.
                    None => match literal_ty_of(&c.value, env) {
                        Some(t) => t,
                        None => {
                            return Err(RavenError::ty(
                                TypeError::Custom(format!(
                                    "cannot infer the type of `const {0}` from this initializer; add a type annotation, for example `const {0}: SomeType = ...`",
                                    c.name.rsplit('.').next().unwrap_or(&c.name)
                                )),
                                c.span.clone(),
                            ));
                        }
                    },
                };
                env.consts.insert(id, ty);
            }
            DeclKind::Let(l) if l.ty.is_none() && l.init.is_none() && file.script.is_some() => {
                env.script_statics.push(id);
                if !l.mutable {
                    env.immutable_statics.insert(id);
                }
            }
            DeclKind::Let(l) => {
                let scope = GenericScope::new();
                let ty = match &l.ty {
                    Some(t) => resolve_ty(t, resolved, env, None, &scope)?,
                    // An unannotated module-level `let` is inferred from a
                    // literal initializer. A non-literal initializer (a call,
                    // for example) cannot be typed at signature-collection time
                    // without running the body checker, so require an
                    // annotation instead of leaving the binding typed `Error`,
                    // which previously surfaced only as an opaque codegen
                    // failure (`unresolved callee: Unit$<method>`) at each use.
                    None => match l.init.as_ref().and_then(|e| literal_ty_of(e, env)) {
                        Some(t) => t,
                        None => {
                            return Err(RavenError::ty(
                                TypeError::Custom(format!(
                                    "cannot infer the type of module-level `let {0}` from a non-literal initializer; add a type annotation, for example `let {0}: SomeType = ...`",
                                    l.name.rsplit('.').next().unwrap_or(&l.name)
                                )),
                                l.span.clone(),
                            ));
                        }
                    },
                };
                env.statics.insert(id, ty);
                if !l.mutable {
                    env.immutable_statics.insert(id);
                }
            }
            DeclKind::Import(_) => {}
            // Macros are expanded before the compiler parses; only the
            // formatter produces this node, so there is no type to collect.
            DeclKind::Macro(_) | DeclKind::MacroCall(_) | DeclKind::Stmt(_) => {}
        }
    }

    // Third sub pass: validate every `@repr(C)` struct now that all field
    // signatures are recorded, so a nested struct field can be checked and
    // sized recursively.
    for (idx, decl) in file.items.iter().enumerate() {
        if let DeclKind::Struct(s) = &decl.kind {
            if s.repr_c {
                validate_repr_c(DeclId(idx), &s.span, env)?;
            }
        }
    }
    check_trait_impls(env)?;
    Ok(())
}

/// Check each trait impl's methods against the trait's signatures.
fn check_trait_impls(env: &TypeEnv) -> Result<(), RavenError> {
    for imp in &env.impls {
        let Some(trait_name) = &imp.trait_name else {
            continue;
        };
        let mut found = env.traits.values().filter(|t| &t.name == trait_name);
        let (Some(tr), None) = (found.next(), found.next()) else {
            continue;
        };
        let self_ty = imp.self_ty.strip_self().clone();
        let mut names: Vec<&String> = imp.methods.keys().collect();
        names.sort();
        for name in names {
            if !tr.methods.contains_key(name) {
                let m = &imp.methods[name];
                return Err(RavenError::ty(
                    TypeError::Custom(format!(
                        "method `{name}` is not a member of trait `{trait_name}`"
                    )),
                    m.span.clone(),
                ));
            }
        }
        for name in &tr.method_order {
            let want = &tr.methods[name];
            let Some(have) = imp.methods.get(name) else {
                return Err(RavenError::ty(
                    TypeError::Custom(format!(
                        "`impl {trait_name} for {self_ty}` is missing method `{name}`"
                    )),
                    imp.span.clone(),
                ));
            };
            let mut subst: HashMap<ParamId, Ty> = HashMap::new();
            for (g, a) in tr.generics.iter().zip(imp.trait_args.iter()) {
                subst.insert(g.id.clone(), a.clone());
            }
            if want.generics.len() != have.generics.len() {
                return Err(sig_mismatch(
                    trait_name,
                    name,
                    have,
                    format!(
                        "the trait declares {} type parameter(s), the impl {}",
                        want.generics.len(),
                        have.generics.len()
                    ),
                ));
            }
            for (g, h) in want.generics.iter().zip(have.generics.iter()) {
                subst.insert(g.id.clone(), Ty::Param(h.id.clone()));
            }
            if want.has_self != have.has_self {
                let detail = if want.has_self {
                    "the trait method takes `self`, the impl method does not"
                } else {
                    "the impl method takes `self`, the trait method does not"
                };
                return Err(sig_mismatch(trait_name, name, have, detail.into()));
            }
            if want.params.len() != have.params.len() {
                return Err(sig_mismatch(
                    trait_name,
                    name,
                    have,
                    format!(
                        "the trait method takes {} parameter(s), the impl method {}",
                        want.params.len(),
                        have.params.len()
                    ),
                ));
            }
            let norm = |t: &Ty| substitute_self(&super::infer::substitute(t, &subst), &self_ty);
            let skip = usize::from(want.has_self);
            for (i, (w, h)) in want
                .params
                .iter()
                .zip(have.params.iter())
                .enumerate()
                .skip(skip)
            {
                let (w, h) = (norm(w), norm(h));
                if !sig_ty_eq(&w, &h) {
                    return Err(sig_mismatch(
                        trait_name,
                        name,
                        have,
                        format!(
                            "parameter {} should be `{w}`, but it is `{h}`",
                            i + 1 - skip
                        ),
                    ));
                }
            }
            let (w, h) = (norm(&want.ret), norm(&have.ret));
            if !sig_ty_eq(&w, &h) {
                return Err(sig_mismatch(
                    trait_name,
                    name,
                    have,
                    format!("the return type should be `{w}`, but it is `{h}`"),
                ));
            }
        }
    }
    Ok(())
}

fn sig_mismatch(trait_name: &str, name: &str, have: &FnSig, detail: String) -> RavenError {
    RavenError::ty(
        TypeError::Custom(format!(
            "method `{name}` does not match its declaration in trait `{trait_name}`: {detail}"
        )),
        have.span.clone(),
    )
}

fn sig_ty_eq(a: &Ty, b: &Ty) -> bool {
    match (a, b) {
        (Ty::Error, _) | (_, Ty::Error) => true,
        (Ty::SelfTy(x), y) | (y, Ty::SelfTy(x)) => sig_ty_eq(x, y),
        (Ty::Option(x), Ty::Option(y)) | (Ty::List(x), Ty::List(y)) => sig_ty_eq(x, y),
        (Ty::Result(a1, b1), Ty::Result(a2, b2)) => sig_ty_eq(a1, a2) && sig_ty_eq(b1, b2),
        (
            Ty::Struct {
                id: i1, args: a1, ..
            },
            Ty::Struct {
                id: i2, args: a2, ..
            },
        )
        | (
            Ty::Enum {
                id: i1, args: a1, ..
            },
            Ty::Enum {
                id: i2, args: a2, ..
            },
        ) => i1 == i2 && a1.len() == a2.len() && a1.iter().zip(a2).all(|(x, y)| sig_ty_eq(x, y)),
        (
            Ty::Function {
                params: p1,
                ret: r1,
            },
            Ty::Function {
                params: p2,
                ret: r2,
            },
        ) => {
            p1.len() == p2.len()
                && p1.iter().zip(p2).all(|(x, y)| sig_ty_eq(x, y))
                && sig_ty_eq(r1, r2)
        }
        (Ty::Ffi(FfiTy::CPtr(x)), Ty::Ffi(FfiTy::CPtr(y))) => sig_ty_eq(x, y),
        (Ty::Dyn { name: n1, .. }, Ty::Dyn { name: n2, .. }) => n1 == n2,
        _ => a == b,
    }
}

fn substitute_self(ty: &Ty, target: &Ty) -> Ty {
    match ty {
        Ty::SelfTy(_) => target.clone(),
        Ty::Option(t) => Ty::Option(Box::new(substitute_self(t, target))),
        Ty::List(t) => Ty::List(Box::new(substitute_self(t, target))),
        Ty::Result(a, b) => Ty::Result(
            Box::new(substitute_self(a, target)),
            Box::new(substitute_self(b, target)),
        ),
        Ty::Struct { id, name, args } => Ty::Struct {
            id: *id,
            name: name.clone(),
            args: args.iter().map(|a| substitute_self(a, target)).collect(),
        },
        Ty::Enum { id, name, args } => Ty::Enum {
            id: *id,
            name: name.clone(),
            args: args.iter().map(|a| substitute_self(a, target)).collect(),
        },
        Ty::Function { params, ret } => Ty::Function {
            params: params.iter().map(|a| substitute_self(a, target)).collect(),
            ret: Box::new(substitute_self(ret, target)),
        },
        Ty::Ffi(FfiTy::CPtr(t)) => Ty::Ffi(FfiTy::CPtr(Box::new(substitute_self(t, target)))),
        other => other.clone(),
    }
}

/// The type of a literal initializer expression, or `None` when it is not a
/// literal. Unwraps parentheses and a single arithmetic negation on a
/// numeric literal. Used to infer an unannotated module-level `let`.
fn literal_ty_of(e: &Expr, env: &TypeEnv) -> Option<Ty> {
    match &e.kind {
        ExprKind::Int(_) => Some(Ty::Int),
        ExprKind::Float(_) => Some(Ty::Float),
        ExprKind::Bool(_) => Some(Ty::Bool),
        ExprKind::Char(_) => Some(Ty::Char),
        ExprKind::Str(_) | ExprKind::BlockStr(_) => Some(Ty::Str),
        ExprKind::Paren(inner) => literal_ty_of(inner, env),
        ExprKind::Unary {
            op: UnaryOp::Neg,
            operand,
        } => match &operand.kind {
            ExprKind::Int(_) => Some(Ty::Int),
            ExprKind::Float(_) => Some(Ty::Float),
            _ => None,
        },
        // `["Food", "Rent"]`: every element a literal of one type.
        ExprKind::Array(items) if !items.is_empty() => {
            let first = literal_ty_of(&items[0], env)?;
            if items[1..]
                .iter()
                .all(|i| literal_ty_of(i, env).as_ref() == Some(&first))
            {
                Some(Ty::List(Box::new(first)))
            } else {
                None
            }
        }
        // A constructor: `Point(0, 0)` is a `Point`, and a tuple of literals
        // (rewritten to `Tuple2 { _0: .., _1: .. }`) takes its item types.
        ExprKind::StructLit { name, fields, .. } => {
            let short = name.rsplit('.').next().unwrap_or(name);
            let found = env
                .structs
                .iter()
                .find(|(_, s)| s.name == *name)
                .or_else(|| {
                    let mut hits = env
                        .structs
                        .iter()
                        .filter(|(_, s)| s.name.rsplit('.').next() == Some(short));
                    let first = hits.next();
                    if hits.next().is_some() {
                        None
                    } else {
                        first
                    }
                });
            let (id, sig) = found?;
            if sig.generics.is_empty() {
                return Some(Ty::Struct {
                    id: *id,
                    name: sig.name.clone(),
                    args: Vec::new(),
                });
            }
            if !short.starts_with("Tuple") || fields.len() != sig.generics.len() {
                return None;
            }
            let mut args = Vec::with_capacity(fields.len());
            for i in 0..fields.len() {
                let field = fields.iter().find(|f| f.name == format!("_{i}"))?;
                args.push(literal_ty_of(&field.value, env)?);
            }
            Some(Ty::Struct {
                id: *id,
                name: sig.name.clone(),
                args,
            })
        }
        // `{"(": ")", "[": "]"}`: every key and every value a literal of one
        // type each.
        ExprKind::MapLit(pairs) if !pairs.is_empty() => {
            let k = literal_ty_of(&pairs[0].0, env)?;
            let v = literal_ty_of(&pairs[0].1, env)?;
            let same = pairs.iter().all(|(a, b)| {
                literal_ty_of(a, env).as_ref() == Some(&k)
                    && literal_ty_of(b, env).as_ref() == Some(&v)
            });
            if !same {
                return None;
            }
            let (id, sig) = env.structs.iter().find(|(_, s)| s.name == "Map")?;
            Some(Ty::Struct {
                id: *id,
                name: sig.name.clone(),
                args: vec![k, v],
            })
        }
        _ => None,
    }
}

/// Build a list of [`GenericParamSig`] from a parsed generic parameter
/// list. The trait bounds are captured by name (the resolver already
/// validated that they point at trait declarations).
fn collect_generic_params(
    params: &[GenericParam],
    owner: &Span,
    resolved: &ResolvedFile<'_>,
) -> Vec<GenericParamSig> {
    let mut sigs: Vec<GenericParamSig> = params
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let bounds = p
                .bounds
                .iter()
                .map(|b| canonical_trait_name(b, resolved))
                .collect();
            GenericParamSig {
                id: ParamId::new(owner, i, p.name.clone()),
                bounds,
                // Filled below once every sibling parameter id is known.
                bound_args: Vec::new(),
                span: p.span.clone(),
            }
        })
        .collect();
    // Resolve the type arguments of each bound against a scope built from
    // the sibling parameters in this same list. A bound such as
    // `S: Iterator<T>` references the sibling `T`, so the scope must hold
    // every parameter before any bound is resolved. Arguments that are
    // bare parameter names or built-in primitives resolve without needing
    // the type environment; anything else (an unresolvable argument) is
    // recorded as `Ty::Error` and simply leaves the trait parameter
    // abstract, which is the prior behavior.
    let mut scope = GenericScope::new();
    scope.push();
    push_generics_into_scope(&mut scope, &sigs);
    for (i, p) in params.iter().enumerate() {
        let mut per_bound: Vec<Vec<Ty>> = Vec::with_capacity(p.bounds.len());
        for b in &p.bounds {
            let seg_args = b.segments.last().map(|s| &s.generics);
            let args = match seg_args {
                Some(gens) => gens
                    .iter()
                    .map(|g| resolve_bound_arg(g, &scope))
                    .collect::<Vec<_>>(),
                None => Vec::new(),
            };
            per_bound.push(args);
        }
        sigs[i].bound_args = per_bound;
    }
    sigs
}

/// Return the declaration name for a trait path. Imported declarations are
/// merged under module-qualified names, while their use sites retain the
/// source spelling, so the resolver binding is the authoritative identity.
fn canonical_trait_name(path: &TypePath, resolved: &ResolvedFile<'_>) -> String {
    let fallback = || type_path_name(path);
    let Some(head) = path.segments.first() else {
        return fallback();
    };
    let Some(Binding::Trait(id)) = resolved.map.lookup(&head.span) else {
        return fallback();
    };
    match resolved.file.items.get(id.0).map(|decl| &decl.kind) {
        Some(DeclKind::Trait(t)) => t.name.clone(),
        _ => fallback(),
    }
}

/// Resolve one type argument of a trait bound to a [`Ty`] using only the
/// lexical scope of the surrounding generic parameter list. Parameter
/// names and built-in primitives resolve directly; anything requiring a
/// type-environment lookup is left as `Ty::Error` so the caller falls
/// back to leaving the trait parameter abstract.
fn resolve_bound_arg(ty: &Type, scope: &GenericScope) -> Ty {
    match &ty.kind {
        TypeKind::Path(p) => {
            let head = &p.segments[0];
            if let Some(id) = scope.lookup(&head.name) {
                return Ty::Param(id.clone());
            }
            match head.name.as_str() {
                "Int" => Ty::Int,
                "Float" => Ty::Float,
                "Bool" => Ty::Bool,
                "Char" => Ty::Char,
                "String" => Ty::Str,
                "Unit" => Ty::Unit,
                _ => Ty::Error,
            }
        }
        TypeKind::Unit => Ty::Unit,
        _ => Ty::Error,
    }
}

fn push_generics_into_scope(scope: &mut GenericScope, params: &[GenericParamSig]) {
    for p in params {
        scope.insert(&p.id.name, p.id.clone());
    }
}

fn fill_struct(
    id: DeclId,
    s: &Struct,
    resolved: &ResolvedFile<'_>,
    env: &mut TypeEnv,
) -> Result<(), RavenError> {
    let mut scope = GenericScope::new();
    scope.push();
    let entry_generics = env
        .structs
        .get(&id)
        .map(|sig| sig.generics.clone())
        .unwrap_or_default();
    push_generics_into_scope(&mut scope, &entry_generics);

    let mut fields = Vec::with_capacity(s.fields.len());
    for f in &s.fields {
        let ty = resolve_ty(&f.ty, resolved, env, None, &scope)?;
        fields.push(FieldSig {
            name: f.name.clone(),
            ty,
            span: f.span.clone(),
        });
    }
    let entry = env.structs.get_mut(&id).expect("struct sig pre populated");
    entry.fields = fields;
    Ok(())
}

/// Validate a `@repr(C)` struct used for by-value FFI: it must have at least
/// one field, and every field must be a C scalar (`CInt`, `CLong`, `CSize`,
/// `CFloat`, `CDouble`, `CStr`, `CPtr<T>`, `CFnPtr`) or a nested `@repr(C)`
/// struct. There is no size limit: up to 16 bytes the struct crosses in
/// registers, and a larger one in memory (the System V MEMORY class) or by
/// reference (Windows x64, AArch64). See `docs/specs/ffi.md`.
fn validate_repr_c(id: DeclId, span: &Span, env: &TypeEnv) -> Result<(), RavenError> {
    repr_c_struct_layout(id, span, env, &mut Vec::new())?;
    Ok(())
}

/// Recursively validate a `@repr(C)` struct and compute its total C size and
/// alignment. Each field must be a C scalar or a nested `@repr(C)` struct;
/// `in_progress` carries the recursion stack to reject a struct that contains
/// itself by value.
fn repr_c_struct_layout(
    id: DeclId,
    span: &Span,
    env: &TypeEnv,
    in_progress: &mut Vec<DeclId>,
) -> Result<(u32, u32), RavenError> {
    if in_progress.contains(&id) {
        return Err(ty_custom(
            "a `@repr(C)` class cannot contain itself by value",
            span,
        ));
    }
    let sig = env
        .structs
        .get(&id)
        .ok_or_else(|| ty_custom("struct signature missing", span))?;
    if sig.fields.is_empty() {
        return Err(ty_custom(
            &format!(
                "`@repr(C)` class `{}` must have at least one field",
                sig.name
            ),
            span,
        ));
    }
    in_progress.push(id);
    let name = sig.name.clone();
    let mut size: u32 = 0;
    let mut max_align: u32 = 1;
    for f in &sig.fields {
        let (fsize, falign) = match &f.ty {
            Ty::Ffi(ffi) => ffi.c_scalar_layout().ok_or_else(|| {
                ty_custom(
                    &format!(
                        "field `{}` of `@repr(C)` class `{}` has type `{}`, which cannot cross the FFI by value; use a C scalar (CInt, CLong, CSize, CFloat, CDouble, CStr, CPtr[T]) or a `@repr(C)` struct",
                        f.name, name, f.ty
                    ),
                    &f.span,
                )
            })?,
            Ty::Struct { id: nested_id, name: nested_name, .. } => {
                let is_repr_c = env.structs.get(nested_id).is_some_and(|s| s.repr_c);
                if !is_repr_c {
                    return Err(ty_custom(
                        &format!(
                            "field `{}` of `@repr(C)` class `{}` is `{}`, which is not `@repr(C)`; a field must itself be `@repr(C)` to cross the FFI by value",
                            f.name, name, nested_name
                        ),
                        &f.span,
                    ));
                }
                repr_c_struct_layout(*nested_id, &f.span, env, in_progress)?
            }
            other => {
                return Err(ty_custom(
                    &format!(
                        "field `{}` of `@repr(C)` class `{}` has type `{}`; a `@repr(C)` field must be a C scalar or a `@repr(C)` class",
                        f.name, name, other
                    ),
                    &f.span,
                ));
            }
        };
        size = align_up(size, falign) + fsize;
        max_align = max_align.max(falign);
    }
    in_progress.pop();
    Ok((align_up(size, max_align), max_align))
}

/// Round `offset` up to the next multiple of `align` (a power of two).
fn align_up(offset: u32, align: u32) -> u32 {
    (offset + align - 1) & !(align - 1)
}

fn fill_enum(
    id: DeclId,
    e: &Enum,
    resolved: &ResolvedFile<'_>,
    env: &mut TypeEnv,
) -> Result<(), RavenError> {
    let mut scope = GenericScope::new();
    scope.push();
    let entry_generics = env
        .enums
        .get(&id)
        .map(|sig| sig.generics.clone())
        .unwrap_or_default();
    push_generics_into_scope(&mut scope, &entry_generics);

    let mut variants = Vec::with_capacity(e.variants.len());
    for v in &e.variants {
        let payload = match &v.payload {
            VariantPayload::Unit => VariantPayloadSig::Unit,
            VariantPayload::Tuple(tys) => {
                let mut out = Vec::with_capacity(tys.len());
                for t in tys {
                    out.push(resolve_ty(t, resolved, env, None, &scope)?);
                }
                VariantPayloadSig::Tuple(out)
            }
            VariantPayload::Struct(fields) => {
                let mut out = Vec::with_capacity(fields.len());
                for f in fields {
                    out.push(FieldSig {
                        name: f.name.clone(),
                        ty: resolve_ty(&f.ty, resolved, env, None, &scope)?,
                        span: f.span.clone(),
                    });
                }
                VariantPayloadSig::Struct(out)
            }
        };
        if variants.iter().any(|x: &VariantSig| x.name == v.name) {
            return Err(RavenError::ty(
                TypeError::Custom(format!("duplicate enum variant `{}`", v.name)),
                v.span.clone(),
            ));
        }
        variants.push(VariantSig {
            name: v.name.clone(),
            payload,
            span: v.span.clone(),
        });
    }
    let entry = env.enums.get_mut(&id).expect("enum sig pre populated");
    entry.variants = variants;
    Ok(())
}

fn fill_trait(
    id: DeclId,
    t: &Trait,
    resolved: &ResolvedFile<'_>,
    env: &mut TypeEnv,
) -> Result<(), RavenError> {
    let mut scope = GenericScope::new();
    scope.push();
    let trait_generics = env
        .traits
        .get(&id)
        .map(|sig| sig.generics.clone())
        .unwrap_or_default();
    push_generics_into_scope(&mut scope, &trait_generics);

    // Inside a trait declaration `Self` denotes the (not yet known)
    // implementing type. It resolves to an abstract `Ty::SelfTy(Error)`,
    // the same placeholder the `self` receiver already carries here. The
    // bound-driven method dispatch substitutes every `SelfTy` in a trait
    // method signature with the concrete receiver type at the call site,
    // so `equals(self, other: Self)` on a `T: Eq` with `T = Int` checks
    // `other` against `Int`.
    let trait_self = Ty::Error;
    let mut methods = HashMap::new();
    let mut method_order = Vec::with_capacity(t.members.len());
    for member in &t.members {
        scope.push();
        let m_generics = collect_generic_params(&member.generics, &member.span, resolved);
        push_generics_into_scope(&mut scope, &m_generics);
        let sig = collect_fn_sig(member, resolved, env, Some(&trait_self), &scope, m_generics)?;
        scope.pop();
        if methods.contains_key(&member.name) {
            return Err(RavenError::ty(
                TypeError::Custom(format!("duplicate method `{}` in this trait", member.name)),
                member.span.clone(),
            ));
        }
        method_order.push(member.name.clone());
        methods.insert(member.name.clone(), sig);
    }
    let mut super_args: Vec<Vec<Ty>> = Vec::with_capacity(t.supertraits.len());
    for p in &t.supertraits {
        let mut args = Vec::new();
        for g in p.segments.last().map_or(&[][..], |s| &s.generics[..]) {
            args.push(resolve_ty(g, resolved, env, None, &scope)?);
        }
        super_args.push(args);
    }
    let entry = env.traits.get_mut(&id).expect("trait sig pre populated");
    entry.methods = methods;
    entry.method_order = method_order;
    entry.super_args = super_args;
    Ok(())
}

/// Report whether a trait is object-safe and, if not, why. A trait is
/// object-safe in this subset when none of its methods are generic and
/// none take `Self` by value in a non-receiver parameter position. The
/// returned `Err` string is a user-facing reason for the diagnostic.
pub fn object_safety_violation(sig: &TraitSig) -> Option<String> {
    for name in &sig.method_order {
        let Some(m) = sig.methods.get(name) else {
            continue;
        };
        if !m.generics.is_empty() {
            return Some(format!(
                "method `{}` is generic; methods with type parameters are not object-safe",
                name
            ));
        }
        // The receiver `self` is `Ty::SelfTy(..)` and is allowed. Any
        // other parameter that mentions `Self` by value is not object
        // safe in this subset.
        for (i, p) in m.params.iter().enumerate() {
            let is_receiver = i == 0 && matches!(p, Ty::SelfTy(_));
            if !is_receiver && ty_mentions_self(p) {
                return Some(format!(
                    "method `{}` takes `Self` by value in a non-receiver position, which is not object-safe",
                    name
                ));
            }
        }
        // A method that returns `Self` is not object-safe: the concrete type is
        // erased behind the trait object, so the result type would be unknown.
        // Without this the call lowered a `Self`-typed result to a Unit slot and
        // miscompiled downstream.
        if ty_mentions_self(&m.ret) {
            return Some(format!(
                "method `{}` returns `Self`, which is not object-safe",
                name
            ));
        }
    }
    None
}

/// Whether a resolved type mentions the `Self` type anywhere.
fn ty_mentions_self(ty: &Ty) -> bool {
    match ty {
        Ty::SelfTy(_) => true,
        Ty::Option(t) | Ty::List(t) => ty_mentions_self(t),
        Ty::Result(a, b) => ty_mentions_self(a) || ty_mentions_self(b),
        Ty::Struct { args, .. } | Ty::Enum { args, .. } => args.iter().any(ty_mentions_self),
        Ty::Function { params, ret } => {
            params.iter().any(ty_mentions_self) || ty_mentions_self(ret)
        }
        _ => false,
    }
}

fn fill_impl(i: &Impl, resolved: &ResolvedFile<'_>, env: &mut TypeEnv) -> Result<(), RavenError> {
    let mut scope = GenericScope::new();
    scope.push();
    let impl_generics = collect_generic_params(&i.generics, &i.span, resolved);
    push_generics_into_scope(&mut scope, &impl_generics);

    // The implementing type is `for_type` for trait impls; otherwise
    // `trait_or_type` itself.
    let (impl_path, trait_name) = match &i.for_type {
        Some(target) => {
            let trait_name = canonical_trait_name(&i.trait_or_type, resolved);
            (target, Some(trait_name))
        }
        None => (&i.trait_or_type, None),
    };
    let self_ty = resolve_type_path(impl_path, resolved, env, None, &scope)?;
    let trait_args = match (&trait_name, i.trait_or_type.segments.last()) {
        (Some(_), Some(seg)) => seg
            .generics
            .iter()
            .map(|g| resolve_ty(g, resolved, env, Some(&self_ty), &scope).unwrap_or(Ty::Error))
            .collect(),
        _ => Vec::new(),
    };

    let mut methods = HashMap::new();
    for f in &i.items {
        scope.push();
        let m_generics = collect_generic_params(&f.generics, &f.span, resolved);
        push_generics_into_scope(&mut scope, &m_generics);
        let sig = collect_fn_sig(f, resolved, env, Some(&self_ty), &scope, m_generics)?;
        scope.pop();
        // Two methods of the same name in one impl mangle to the same symbol
        // and collide at the linker; reject the duplicate here instead.
        if methods.contains_key(&f.name) {
            return Err(RavenError::ty(
                TypeError::Custom(format!("duplicate method `{}` in this impl block", f.name)),
                f.span.clone(),
            ));
        }
        methods.insert(f.name.clone(), sig);
    }
    env.impls.push(ImplSig {
        generics: impl_generics,
        self_ty,
        trait_name,
        trait_args,
        methods,
        span: i.span.clone(),
    });
    Ok(())
}

fn collect_fn_sig(
    f: &Function,
    resolved: &ResolvedFile<'_>,
    env: &TypeEnv,
    self_ty: Option<&Ty>,
    scope: &GenericScope,
    generics: Vec<GenericParamSig>,
) -> Result<FnSig, RavenError> {
    let mut params = Vec::with_capacity(f.params.len());
    let mut has_self = false;
    for p in &f.params {
        if p.name == "self" {
            has_self = true;
            let inner = self_ty.cloned().unwrap_or(Ty::Error);
            params.push(Ty::SelfTy(Box::new(inner)));
        } else {
            params.push(resolve_ty(&p.ty, resolved, env, self_ty, scope)?);
        }
    }
    let ret = match &f.ret {
        Some(t) => resolve_ty(t, resolved, env, self_ty, scope)?,
        None => Ty::Unit,
    };
    Ok(FnSig {
        name: f.name.clone(),
        generics,
        params,
        ret,
        span: f.span.clone(),
        has_self,
        variadic: false,
    })
}

/// Resolve an AST `Type` to a `Ty`. `self_ty` is the implementing
/// type when this resolution happens inside an impl block, used to
/// substitute `Self`. `scope` carries the enclosing generic parameters
/// so type paths like `T` resolve to `Ty::Param(...)`.
pub fn resolve_ty(
    ty: &Type,
    resolved: &ResolvedFile<'_>,
    env: &TypeEnv,
    self_ty: Option<&Ty>,
    scope: &GenericScope,
) -> Result<Ty, RavenError> {
    match &ty.kind {
        TypeKind::Unit => Ok(Ty::Unit),
        TypeKind::Optional(inner) => {
            let t = resolve_ty(inner, resolved, env, self_ty, scope)?;
            Ok(Ty::Option(Box::new(t)))
        }
        TypeKind::Path(p) => resolve_type_path(p, resolved, env, self_ty, scope),
        TypeKind::Dyn(p) => resolve_dyn(p, resolved, env, self_ty, scope),
        TypeKind::Function { params, ret } => {
            let mut ps = Vec::with_capacity(params.len());
            for p in params {
                ps.push(resolve_ty(p, resolved, env, self_ty, scope)?);
            }
            let r = resolve_ty(ret, resolved, env, self_ty, scope)?;
            Ok(Ty::Function {
                params: ps,
                ret: Box::new(r),
            })
        }
    }
}

/// Resolve a `dyn Trait` type expression. The head segment must bind to
/// a trait declaration; the trait must be object-safe. The produced
/// [`Ty::Dyn`] carries the trait's method order so later passes lay out
/// the vtable in a stable slot order.
fn resolve_dyn(
    path: &TypePath,
    resolved: &ResolvedFile<'_>,
    env: &TypeEnv,
    self_ty: Option<&Ty>,
    scope: &GenericScope,
) -> Result<Ty, RavenError> {
    let head = &path.segments[0];
    let name = &head.name;
    let binding = resolved
        .map
        .lookup(&head.span)
        .ok_or_else(|| RavenError::ty(TypeError::UnknownType(name.clone()), head.span.clone()))?;
    let trait_id = match binding {
        Binding::Trait(id) => *id,
        _ => {
            return Err(RavenError::ty(
                TypeError::Custom(format!(
                    "`dyn {}` requires a trait; `{}` is not a trait",
                    name, name
                )),
                head.span.clone(),
            ));
        }
    };
    let sig = env
        .traits
        .get(&trait_id)
        .ok_or_else(|| RavenError::ty(TypeError::UnknownType(name.clone()), head.span.clone()))?;
    if let Some(reason) = object_safety_violation(sig) {
        return Err(RavenError::ty(
            TypeError::Custom(format!(
                "`dyn {}` is not allowed: {}. Consider a generic bound `<T: {}>` instead",
                name, reason, name
            )),
            head.span.clone(),
        ));
    }
    if !head.generics.is_empty() && head.generics.len() != sig.generics.len() {
        return Err(RavenError::ty(
            TypeError::GenericArityMismatch {
                decl: name.clone(),
                expected: sig.generics.len(),
                actual: head.generics.len(),
            },
            head.span.clone(),
        ));
    }
    let args = head
        .generics
        .iter()
        .map(|g| resolve_ty(g, resolved, env, self_ty, scope))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Ty::Dyn {
        name: sig.name.clone(),
        methods: sig.method_order.clone(),
        args,
    })
}

fn resolve_type_path(
    path: &TypePath,
    resolved: &ResolvedFile<'_>,
    env: &TypeEnv,
    self_ty: Option<&Ty>,
    scope: &GenericScope,
) -> Result<Ty, RavenError> {
    let head = &path.segments[0];
    let name = &head.name;

    // Lexical generic parameter takes precedence over everything else.
    if let Some(param_id) = scope.lookup(name) {
        if !head.generics.is_empty() {
            return Err(RavenError::ty(
                TypeError::Custom(format!(
                    "`{}` is a type parameter; it cannot take type arguments",
                    name
                )),
                head.span.clone(),
            ));
        }
        return Ok(Ty::Param(param_id.clone()));
    }

    // Built in primitives and built in generics.
    match name.as_str() {
        "Int" => return ok_zero_generics(head, Ty::Int),
        "Float" => return ok_zero_generics(head, Ty::Float),
        "Bool" => return ok_zero_generics(head, Ty::Bool),
        "Char" => return ok_zero_generics(head, Ty::Char),
        "String" => return ok_zero_generics(head, Ty::Str),
        "Unit" => return ok_zero_generics(head, Ty::Unit),
        "Any" => return ok_zero_generics(head, Ty::Any),
        "Option" => {
            let inner = expect_one_generic(head, resolved, env, self_ty, scope)?;
            return Ok(Ty::Option(Box::new(inner)));
        }
        "Result" => {
            let (t, e) = expect_two_generics(head, resolved, env, self_ty, scope)?;
            return Ok(Ty::Result(Box::new(t), Box::new(e)));
        }
        "List" | "Array" | "Vec" => {
            let inner = expect_one_generic(head, resolved, env, self_ty, scope)?;
            return Ok(Ty::List(Box::new(inner)));
        }
        "CInt" => return ok_zero_generics(head, Ty::Ffi(FfiTy::CInt)),
        "CLong" => return ok_zero_generics(head, Ty::Ffi(FfiTy::CLong)),
        "CSize" => return ok_zero_generics(head, Ty::Ffi(FfiTy::CSize)),
        // `CStr` is the spec name; `CString` is accepted as an alias so
        // older `extern` signatures keep checking. Both denote a pointer
        // to a null-terminated byte buffer.
        "CStr" | "CString" => return ok_zero_generics(head, Ty::Ffi(FfiTy::CStr)),
        "CFloat" => return ok_zero_generics(head, Ty::Ffi(FfiTy::CFloat)),
        "CDouble" => return ok_zero_generics(head, Ty::Ffi(FfiTy::CDouble)),
        "CFnPtr" => return ok_zero_generics(head, Ty::Ffi(FfiTy::CFnPtr)),
        "CPtr" => {
            let inner = expect_one_generic(head, resolved, env, self_ty, scope)?;
            return Ok(Ty::Ffi(FfiTy::CPtr(Box::new(inner))));
        }
        "Self" => {
            return self_ty
                .cloned()
                .map(|t| Ty::SelfTy(Box::new(t)))
                .ok_or_else(|| {
                    RavenError::ty(
                        TypeError::Custom("`Self` used outside an `impl` block".into()),
                        head.span.clone(),
                    )
                });
        }
        _ => {}
    }

    // User declared types. The resolver records the head segment under
    // its span in the resolution map.
    let binding = resolved
        .map
        .lookup(&head.span)
        .ok_or_else(|| RavenError::ty(TypeError::UnknownType(name.clone()), head.span.clone()))?;
    match binding {
        Binding::Struct(id) => {
            let s = env.structs.get(id).ok_or_else(|| {
                RavenError::ty(TypeError::UnknownType(name.clone()), head.span.clone())
            })?;
            let expected = s.generics.len();
            let provided = head.generics.len();
            // Allow zero explicit args even when declaration has generics:
            // the type checker will instantiate fresh inference vars.
            if provided != 0 && provided != expected {
                return Err(RavenError::ty(
                    TypeError::GenericArityMismatch {
                        decl: s.name.clone(),
                        expected,
                        actual: provided,
                    },
                    head.span.clone(),
                ));
            }
            let mut args = Vec::with_capacity(provided);
            for g in &head.generics {
                args.push(resolve_ty(g, resolved, env, self_ty, scope)?);
            }
            Ok(Ty::Struct {
                id: *id,
                name: s.name.clone(),
                args,
            })
        }
        Binding::Enum(id) => {
            let e = env.enums.get(id).ok_or_else(|| {
                RavenError::ty(TypeError::UnknownType(name.clone()), head.span.clone())
            })?;
            let expected = e.generics.len();
            let provided = head.generics.len();
            if provided != 0 && provided != expected {
                return Err(RavenError::ty(
                    TypeError::GenericArityMismatch {
                        decl: e.name.clone(),
                        expected,
                        actual: provided,
                    },
                    head.span.clone(),
                ));
            }
            let mut args = Vec::with_capacity(provided);
            for g in &head.generics {
                args.push(resolve_ty(g, resolved, env, self_ty, scope)?);
            }
            Ok(Ty::Enum {
                id: *id,
                name: e.name.clone(),
                args,
            })
        }
        // A trait used as a type is a trait object, as `dyn Trait`: any
        // value whose type implements the trait fits.
        Binding::Trait(_) => resolve_dyn(path, resolved, env, self_ty, scope),
        Binding::SelfType => self_ty
            .cloned()
            .map(|t| Ty::SelfTy(Box::new(t)))
            .ok_or_else(|| {
                RavenError::ty(
                    TypeError::Custom("`Self` used outside an `impl` block".into()),
                    head.span.clone(),
                )
            }),
        Binding::GenericParam { owner, name } => {
            // The resolver bound this name; locate its declared index
            // by name within the owner. The body checker carries the
            // same map; here we just construct a ParamId from the
            // resolver's identifier pair. Index discovery requires the
            // declaration index in the owner; we approximate by scanning
            // every signature for a matching ParamId by name + owner.
            // In practice the lexical scope above already handled the
            // common case, so this branch is the fallback.
            // Locate the matching ParamId by walking signatures.
            for sig in env.functions.values() {
                for p in &sig.generics {
                    if p.id.name == *name
                        && p.id.owner_start == owner.start
                        && p.id.owner_end == owner.end
                        && *p.id.owner_file == *owner.file
                    {
                        return Ok(Ty::Param(p.id.clone()));
                    }
                }
            }
            for sig in env.structs.values() {
                for p in &sig.generics {
                    if p.id.name == *name
                        && p.id.owner_start == owner.start
                        && p.id.owner_end == owner.end
                        && *p.id.owner_file == *owner.file
                    {
                        return Ok(Ty::Param(p.id.clone()));
                    }
                }
            }
            for sig in env.enums.values() {
                for p in &sig.generics {
                    if p.id.name == *name
                        && p.id.owner_start == owner.start
                        && p.id.owner_end == owner.end
                        && *p.id.owner_file == *owner.file
                    {
                        return Ok(Ty::Param(p.id.clone()));
                    }
                }
            }
            for sig in env.traits.values() {
                for p in &sig.generics {
                    if p.id.name == *name
                        && p.id.owner_start == owner.start
                        && p.id.owner_end == owner.end
                        && *p.id.owner_file == *owner.file
                    {
                        return Ok(Ty::Param(p.id.clone()));
                    }
                }
            }
            for sig in env.impls.iter() {
                for p in &sig.generics {
                    if p.id.name == *name
                        && p.id.owner_start == owner.start
                        && p.id.owner_end == owner.end
                        && *p.id.owner_file == *owner.file
                    {
                        return Ok(Ty::Param(p.id.clone()));
                    }
                }
                for sig in sig.methods.values() {
                    for p in &sig.generics {
                        if p.id.name == *name
                            && p.id.owner_start == owner.start
                            && p.id.owner_end == owner.end
                            && *p.id.owner_file == *owner.file
                        {
                            return Ok(Ty::Param(p.id.clone()));
                        }
                    }
                }
            }
            // Fallback: build a fresh ParamId from the binding. The
            // owner span uniquely identifies the declaration; the index
            // is unknown, so we use 0. Two distinct parameters on the
            // same declaration could in theory collide here, but the
            // lexical scope path above already handles correctly bound
            // uses in well formed programs.
            Ok(Ty::Param(ParamId::new(owner, 0, name.clone())))
        }
        _ => Err(RavenError::ty(
            TypeError::UnknownType(name.clone()),
            head.span.clone(),
        )),
    }
}

fn ok_zero_generics(seg: &crate::ast::TypePathSegment, ty: Ty) -> Result<Ty, RavenError> {
    if !seg.generics.is_empty() {
        return Err(RavenError::ty(
            TypeError::Custom(format!("`{}` does not take generic arguments", seg.name)),
            seg.span.clone(),
        ));
    }
    Ok(ty)
}

fn expect_one_generic(
    seg: &crate::ast::TypePathSegment,
    resolved: &ResolvedFile<'_>,
    env: &TypeEnv,
    self_ty: Option<&Ty>,
    scope: &GenericScope,
) -> Result<Ty, RavenError> {
    if seg.generics.len() != 1 {
        return Err(RavenError::ty(
            TypeError::Custom(format!(
                "`{}` takes exactly one type argument, got {}",
                seg.name,
                seg.generics.len()
            )),
            seg.span.clone(),
        ));
    }
    resolve_ty(&seg.generics[0], resolved, env, self_ty, scope)
}

fn expect_two_generics(
    seg: &crate::ast::TypePathSegment,
    resolved: &ResolvedFile<'_>,
    env: &TypeEnv,
    self_ty: Option<&Ty>,
    scope: &GenericScope,
) -> Result<(Ty, Ty), RavenError> {
    if seg.generics.len() != 2 {
        return Err(RavenError::ty(
            TypeError::Custom(format!(
                "`{}` takes exactly two type arguments, got {}",
                seg.name,
                seg.generics.len()
            )),
            seg.span.clone(),
        ));
    }
    let a = resolve_ty(&seg.generics[0], resolved, env, self_ty, scope)?;
    let b = resolve_ty(&seg.generics[1], resolved, env, self_ty, scope)?;
    Ok((a, b))
}

fn type_path_name(path: &TypePath) -> String {
    path.segments
        .iter()
        .map(|s| s.name.as_str())
        .collect::<Vec<_>>()
        .join(".")
}

/// Build a fresh `GenericScope` containing the parameters of the
/// declaration named by `decl_span` and `kind`. Helper used by callers
/// outside `collect.rs` that need to resolve a type expression in the
/// context of a particular declaration.
pub fn scope_from_params(params: &[GenericParamSig]) -> GenericScope {
    let mut s = GenericScope::new();
    s.push();
    push_generics_into_scope(&mut s, params);
    s
}

/// Public helper: layer additional parameters onto an existing scope.
pub fn push_into_scope(scope: &mut GenericScope, params: &[GenericParamSig]) {
    scope.push();
    push_generics_into_scope(scope, params);
}

/// Public helper: build a [`GenericParamSig`] list from an AST generic
/// list against a specific owner span.
pub fn collect_generic_params_for_owner(
    params: &[GenericParam],
    owner: &Span,
    resolved: &ResolvedFile<'_>,
) -> Vec<GenericParamSig> {
    collect_generic_params(params, owner, resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::Lexer;
    use crate::parser::parse;
    use crate::resolve::{resolve_file, LoadedSource, SourceLoader};
    use std::path::{Path, PathBuf};

    struct NoLoader;
    impl SourceLoader for NoLoader {
        fn load(&mut self, _i: &Path, _t: &str) -> Option<LoadedSource> {
            None
        }
    }

    fn check_source(src: &str) -> Result<TypeEnv, RavenError> {
        let tokens = Lexer::new(src.to_string(), PathBuf::from("t.rv"))
            .tokenize()
            .expect("lex");
        let file = parse(&tokens).expect("parse");
        let mut loader = NoLoader;
        let resolved = resolve_file(&file, &mut loader)?;
        let mut env = TypeEnv::new();
        collect_declarations(&resolved, &mut env)?;
        Ok(env)
    }

    #[test]
    fn collects_function_signature() {
        let env = check_source("fun add(a: int, b: int) -> int = a + b\n").unwrap();
        let sig = env.functions.values().next().expect("one function");
        assert_eq!(sig.params, vec![Ty::Int, Ty::Int]);
        assert_eq!(sig.ret, Ty::Int);
    }

    #[test]
    fn collects_struct_fields() {
        let env = check_source("class Point { x: int, y: int }\n").unwrap();
        let s = env.structs.values().next().expect("one struct");
        assert_eq!(s.fields.len(), 2);
        assert_eq!(s.fields[0].name, "x");
        assert_eq!(s.fields[0].ty, Ty::Int);
    }

    #[test]
    fn collects_generic_function_signature() {
        let env = check_source("fun id[T](x: T) -> T = x\n").unwrap();
        let sig = env.functions.values().next().expect("one function");
        assert_eq!(sig.generics.len(), 1);
        assert_eq!(sig.generics[0].id.name, "T");
        match &sig.params[0] {
            Ty::Param(p) => assert_eq!(p.name, "T"),
            other => panic!("expected Ty::Param, got {:?}", other),
        }
    }

    #[test]
    fn collects_generic_struct_field_types() {
        let env = check_source("class Box[T] { value: T }\n").unwrap();
        let s = env.structs.values().next().expect("one struct");
        assert_eq!(s.generics.len(), 1);
        match &s.fields[0].ty {
            Ty::Param(p) => assert_eq!(p.name, "T"),
            other => panic!("expected Ty::Param, got {:?}", other),
        }
    }

    #[test]
    fn option_type_path_resolves() {
        let env = check_source("fun takes(x: Option[int]) -> int = 0\n").unwrap();
        let sig = env.functions.values().next().unwrap();
        assert_eq!(sig.params, vec![Ty::Option(Box::new(Ty::Int))]);
    }

    #[test]
    fn result_type_path_resolves() {
        let env = check_source("fun work(x: Result[int, str]) -> int = 0\n").unwrap();
        let sig = env.functions.values().next().unwrap();
        assert_eq!(
            sig.params,
            vec![Ty::Result(Box::new(Ty::Int), Box::new(Ty::Str))]
        );
    }

    #[test]
    fn struct_and_impl_collected() {
        let env = check_source(
            "class Point { x: int }\nimpl Point { fun get_x(self) -> int = self.x }\n",
        )
        .unwrap();
        assert_eq!(env.structs.len(), 1);
        assert_eq!(env.impls.len(), 1);
        let i = &env.impls[0];
        assert!(i.trait_name.is_none());
        assert!(i.methods.contains_key("get_x"));
    }

    #[test]
    fn enum_variants_collected() {
        let env = check_source("enum Color { Red, Green, Rgb(int, int, int) }\n").unwrap();
        let e = env.enums.values().next().expect("one enum");
        assert_eq!(e.variants.len(), 3);
        assert_eq!(e.variants[0].name, "Red");
        assert!(matches!(e.variants[2].payload, VariantPayloadSig::Tuple(_)));
    }
}
