//! Body check pass.
//!
//! For each declaration with a body (function, method inside an impl,
//! const initializer, top level let initializer), this pass walks the
//! body and assigns a [`Ty`] to every expression site. Inferred types
//! are recorded in the [`TypeMap`].
//!
//! The walker keeps a small stack of local variable bindings, the
//! current function's return type (used by `return`), and the current
//! `Self` type (used by methods). Errors short circuit the walk.

use std::collections::HashMap;

use crate::ast::{
    AssignOp, BinaryOp, Block, Decl, DeclKind, ElseBranch, Expr, ExprKind, FieldInit, Function,
    FunctionBody, LambdaBody, Stmt, StmtKind, StrFragment, UnaryOp,
};
use crate::error::{RavenError, TypeError};
use crate::resolve::{Binding, DeclId, ResolvedFile, UseKey};
use crate::span::Span;

use super::builtin;
use super::collect::{resolve_ty, scope_from_params, GenericScope};
use super::env::{span_key, FnSig, GenericParamSig, SpanKey, TypeEnv, VariantPayloadSig};
use super::infer::{substitute, InferCtx};
use super::pattern;
use super::ty::InferVarId;
use super::ty::{FfiTy, ParamId, Ty};
use super::unify::assignable;
use super::TypeMap;

/// Walk every function body and module level expression in `resolved`,
/// recording each expression's inferred type in `types`.
pub fn check_bodies(
    resolved: &ResolvedFile<'_>,
    env: &mut TypeEnv,
    types: &mut TypeMap,
    lazy_implicit: bool,
) -> Result<(), Vec<RavenError>> {
    // Each top-level item recovers at its own boundary, so an error in one
    // function or impl method does not hide errors in the next.
    let mut errors: Vec<RavenError> = Vec::new();
    // In lazy mode the bodies of implicitly derived impls wait until checked
    // code needs them; a demanded body can demand more, so repeat until none
    // is added. The ones never demanded are left out of HIR.
    let mut waiting: Vec<(usize, usize)> = Vec::new();
    let impl_at: HashMap<SpanKey, usize> = if lazy_implicit {
        env.impls
            .iter()
            .enumerate()
            .filter(|(_, s)| crate::resolve::derive::is_implicit_span(&s.span))
            .map(|(i, s)| (span_key(&s.span), i))
            .collect()
    } else {
        HashMap::new()
    };
    let mut script_main = None;
    if !env.script_statics.is_empty() {
        let main = resolved
            .file
            .items
            .iter()
            .position(|d| matches!(&d.kind, DeclKind::Function(f) if f.name == "main"));
        if let Some(idx) = main {
            if let DeclKind::Function(f) = &resolved.file.items[idx].kind {
                let ids = env.script_statics.clone();
                let (errs, tys) = check_script_main(f, &ids, resolved, env, types);
                errors.extend(errs);
                for (id, ty) in ids.into_iter().zip(tys) {
                    env.statics.insert(id, ty);
                }
                script_main = Some(idx);
            }
        }
    }
    for (idx, decl) in resolved.file.items.iter().enumerate() {
        if Some(idx) == script_main {
            continue;
        }
        if let DeclKind::Impl(i) = &decl.kind {
            if crate::resolve::derive::is_implicit_span(&i.span) {
                if let Some(&at) = impl_at.get(&span_key(&i.span)) {
                    waiting.push((idx, at));
                    continue;
                }
            }
        }
        errors.extend(check_item_body(idx, resolved, env, types));
    }
    loop {
        let demanded = env.implicit_demand.borrow().clone();
        let (now, later): (Vec<_>, Vec<_>) = waiting
            .into_iter()
            .partition(|(_, at)| demanded.contains(at));
        waiting = later;
        if now.is_empty() {
            break;
        }
        for (idx, _) in now {
            errors.extend(check_item_body(idx, resolved, env, types));
        }
    }
    if lazy_implicit && std::env::var_os("RAVEN_TIMINGS").is_some() {
        eprintln!(
            "  (implicit impls checked {} of {})",
            impl_at.len() - waiting.len(),
            impl_at.len()
        );
    }
    env.skipped_implicit = waiting
        .iter()
        .map(|(idx, _)| span_key(&resolved.file.items[*idx].span))
        .collect();
    dedup_errors(&mut errors);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Drop duplicate diagnostics, keeping the first occurrence. Two errors at
/// the same span with the same message are treated as duplicates, so a root
/// cause recorded once (and recovered to `Ty::Error`) does not spray the
/// same follow-on message from several sibling sites.
fn dedup_errors(errors: &mut Vec<RavenError>) {
    let mut seen: std::collections::HashSet<(std::path::PathBuf, usize, usize, String)> =
        std::collections::HashSet::new();
    errors.retain(|e| {
        let s = e.span();
        seen.insert((s.file.to_path_buf(), s.start, s.end, format!("{}", e)))
    });
}

/// Check item `idx`, with the bodies of its implicit methods built first.
fn check_item_body(
    idx: usize,
    resolved: &ResolvedFile<'_>,
    env: &TypeEnv,
    types: &mut TypeMap,
) -> Vec<RavenError> {
    match resolved.with_bodies(idx) {
        Ok(Some(full)) => check_decl_body(&full, resolved, env, types),
        Ok(None) => check_decl_body(&resolved.file.items[idx], resolved, env, types),
        Err(e) => vec![e],
    }
}

fn check_decl_body(
    decl: &Decl,
    resolved: &ResolvedFile<'_>,
    env: &TypeEnv,
    types: &mut TypeMap,
) -> Vec<RavenError> {
    match &decl.kind {
        DeclKind::Function(f) => check_function(f, None, None, &[], resolved, env, types),
        DeclKind::Impl(i) => {
            let mut errors: Vec<RavenError> = Vec::new();
            let impl_idx_at = env.impl_at(&i.span);
            let impl_sig = impl_idx_at.map(|idx| env.impls[idx].clone());
            let impl_generics = impl_sig
                .as_ref()
                .map(|s| s.generics.clone())
                .unwrap_or_default();
            let (impl_path, _) = match &i.for_type {
                Some(t) => (t, Some(())),
                None => (&i.trait_or_type, None),
            };
            let scope = scope_from_params(&impl_generics);
            let self_ty = match resolve_ty(
                &crate::ast::Type {
                    kind: crate::ast::TypeKind::Path(impl_path.clone()),
                    span: impl_path.span.clone(),
                },
                resolved,
                env,
                None,
                &scope,
            ) {
                Ok(t) => t,
                Err(e) => {
                    errors.push(e);
                    Ty::Error
                }
            };
            let trait_name = impl_sig.as_ref().and_then(|s| s.trait_name.as_deref());
            let impl_idx = trait_name
                .filter(|_| env.has_shadowed())
                .and(impl_idx_at);
            for f in &i.items {
                if let Some(why) = impl_idx.and_then(|idx| env.shadow_conflict(idx, &f.name)) {
                    let this = trait_name.unwrap_or_default();
                    let other = impl_idx.and_then(|idx| env.clashing_trait(idx, &f.name));
                    let (msg, hint) = match other {
                        Some(other) => (
                            format!(
                                "`{self_ty}` gets `{}` from both `{other}` and `{this}`; {why}",
                                f.name
                            ),
                            "rename the method in one of the traits",
                        ),
                        None => (
                            format!(
                                "`{self_ty}` has its own `{}` and one from `{this}`; {why}",
                                f.name
                            ),
                            "rename the type's own method",
                        ),
                    };
                    errors.push(
                        RavenError::ty(TypeError::Custom(msg), f.span.clone()).with_hint(hint),
                    );
                    continue;
                }
                let default_of = trait_name.filter(|_| crate::span::in_default_copy(&f.span));
                errors.extend(check_function(
                    f,
                    Some(&self_ty),
                    default_of,
                    &impl_generics,
                    resolved,
                    env,
                    types,
                ));
            }
            errors
        }
        DeclKind::Trait(t) => {
            // A default body is checked in each impl that receives a copy,
            // where `Self` is the implementing type. One that mentions `Self`
            // cannot be checked on its own.
            let mut errors: Vec<RavenError> = Vec::new();
            for m in &t.members {
                if matches!(m.body, FunctionBody::None) || mentions_self(m) {
                    continue;
                }
                errors.extend(check_function(m, None, None, &[], resolved, env, types));
            }
            errors
        }
        DeclKind::Const(c) => {
            let expected = env
                .consts
                .get(&const_id_of(decl, resolved))
                .cloned()
                .unwrap_or(Ty::Error);
            let mut cx = Checker::new(resolved, env, types, None, expected.clone());
            let actual = cx.check_expr_recover(&c.value);
            if !matches!(expected, Ty::Error) {
                cx.unify_recover(&expected, &actual, &c.value.span);
            }
            cx.finalize_into_errors();
            cx.take_errors()
        }
        DeclKind::Let(l) => {
            let scope = GenericScope::new();
            let mut errors: Vec<RavenError> = Vec::new();
            let expected = match &l.ty {
                Some(t) => match resolve_ty(t, resolved, env, None, &scope) {
                    Ok(t) => t,
                    Err(e) => {
                        errors.push(e);
                        Ty::Error
                    }
                },
                None => Ty::Error,
            };
            if let Some(init) = &l.init {
                let mut cx = Checker::new(resolved, env, types, None, expected.clone());
                cx.errors = std::mem::take(&mut errors);
                // Expose a declared `List<T>` element type so an empty `[]`
                // initializer can adopt it, the same as a local `let` does.
                if let Ty::List(elem) = &expected {
                    cx.array_hint = Some((**elem).clone());
                }
                cx.expect_dyn(&expected);
                let actual = cx.check_expr_recover(init);
                if !matches!(expected, Ty::Error) {
                    cx.unify_recover(&expected, &actual, &init.span);
                }
                cx.finalize_into_errors();
                return cx.take_errors();
            }
            errors
        }
        DeclKind::Struct(_)
        | DeclKind::Enum(_)
        | DeclKind::Extern(_)
        | DeclKind::Import(_)
        // Macros are expanded before the compiler parses; only the formatter
        // produces this node, so there is no body to check.
        | DeclKind::Macro(_) | DeclKind::MacroCall(_) | DeclKind::Stmt(_) => Vec::new(),
    }
}

fn const_id_of(decl: &Decl, resolved: &ResolvedFile<'_>) -> crate::resolve::DeclId {
    use crate::resolve::DeclId;
    for (idx, d) in resolved.file.items.iter().enumerate() {
        if std::ptr::eq(d, decl) {
            return DeclId(idx);
        }
    }
    DeclId(usize::MAX)
}

fn check_function(
    f: &Function,
    self_ty: Option<&Ty>,
    default_of: Option<&str>,
    extra_generics: &[GenericParamSig],
    resolved: &ResolvedFile<'_>,
    env: &TypeEnv,
    types: &mut TypeMap,
) -> Vec<RavenError> {
    check_function_with(
        f,
        self_ty,
        default_of,
        extra_generics,
        resolved,
        env,
        types,
        &[],
    )
    .0
}

/// Check a script's `main` first: each module variable in `script` takes the
/// type of the value the script assigns it, returned in the same order.
fn check_script_main(
    f: &Function,
    script: &[DeclId],
    resolved: &ResolvedFile<'_>,
    env: &TypeEnv,
    types: &mut TypeMap,
) -> (Vec<RavenError>, Vec<Ty>) {
    check_function_with(f, None, None, &[], resolved, env, types, script)
}

#[allow(clippy::too_many_arguments)]
fn check_function_with(
    f: &Function,
    self_ty: Option<&Ty>,
    default_of: Option<&str>,
    extra_generics: &[GenericParamSig],
    resolved: &ResolvedFile<'_>,
    env: &TypeEnv,
    types: &mut TypeMap,
    script: &[DeclId],
) -> (Vec<RavenError>, Vec<Ty>) {
    // Build a generic scope: enclosing impl generics, then this
    // function's own generics.
    let fn_generics = super::collect::scope_from_params(extra_generics);
    // Layer the function's own generics on top.
    let f_params = super::collect::collect_generic_params_for_owner(&f.generics, &f.span, resolved);
    let mut full_scope = fn_generics;
    super::collect::push_into_scope(&mut full_scope, &f_params);

    // The return type is resolved before the body's checker exists; a
    // failure recovers to `Ty::Error` and is seeded into the sink below.
    let mut setup_errors: Vec<RavenError> = Vec::new();
    let ret_ty = match &f.ret {
        Some(t) => match resolve_ty(t, resolved, env, self_ty, &full_scope) {
            Ok(t) => t,
            Err(e) => {
                setup_errors.push(e);
                Ty::Error
            }
        },
        None => Ty::Unit,
    };

    let mut cx =
        Checker::new(resolved, env, types, self_ty.cloned(), ret_ty.clone()).with_scope(full_scope);
    cx.errors = setup_errors;
    cx.default_of = default_of.map(str::to_string);
    cx.in_main = self_ty.is_none() && f.name == "main" && ret_ty == Ty::Unit;
    // Record the trait bounds of every in-scope generic parameter (the
    // enclosing impl's plus this function's own) so a method call on a
    // `Ty::Param` value can resolve through its bound.
    cx.record_param_bounds(extra_generics);
    cx.record_param_bounds(&f_params);
    for id in script {
        let span = resolved.file.items[id.0].span.clone();
        let v = cx.infer.fresh(span);
        cx.script_vars.insert(*id, Ty::Var(v));
    }

    // Bind parameters into the local scope. The resolver records
    // `Binding::Param(span)` for parameter sites; we mirror that key.
    for p in &f.params {
        let ty = if p.name == "self" {
            self_ty
                .cloned()
                .map(|t| Ty::SelfTy(Box::new(t)))
                .unwrap_or(Ty::Error)
        } else {
            match cx.resolve_ast_ty(&p.ty) {
                Ok(t) => t,
                Err(e) => {
                    cx.push_error(e);
                    Ty::Error
                }
            }
        };
        cx.locals.insert(BindingKey::param(&p.span), ty);
    }

    match &f.body {
        FunctionBody::Block(b) => {
            let body_ty = cx.check_block(b).unwrap_or(Ty::Error);
            let tail_is_unit = matches!(cx.infer.resolve(&body_ty), Ty::Unit);
            if b.trailing.is_some()
                && tail_is_unit
                && !cx.diverges
                && !matches!(ret_ty.strip_self(), Ty::Unit | Ty::Error)
            {
                cx.push_error(missing_return(&ret_ty, &f.span));
            } else if b.trailing.is_some() && !matches!(ret_ty.strip_self(), Ty::Unit | Ty::Error) {
                cx.unify_recover(&ret_ty, &body_ty, &b.span);
            } else if !matches!(ret_ty.strip_self(), Ty::Unit | Ty::Error)
                && !cx.diverges
                && cx.errors.is_empty()
            {
                cx.push_error(missing_return(&ret_ty, &f.span));
            }
        }
        FunctionBody::Expr(e) => {
            let body_ty = cx.check_expr_recover(e);
            cx.unify_recover(&ret_ty, &body_ty, &e.span);
        }
        FunctionBody::None | FunctionBody::Implicit(_) => {}
    }
    cx.finalize_into_errors();
    let mut script_tys = Vec::with_capacity(script.len());
    for id in script {
        let ty = cx.infer.resolve(&cx.script_vars[id]);
        if ty.has_var() && !cx.errors.is_empty() {
            script_tys.push(Ty::Error);
        } else if ty.has_var() {
            let decl = &resolved.file.items[id.0];
            let name = match &decl.kind {
                DeclKind::Let(l) => l.name.rsplit('.').next().unwrap_or(&l.name),
                _ => "",
            };
            cx.push_error(RavenError::ty(
                TypeError::Custom(format!(
                    "cannot infer the type of `{name}`; add a type annotation, for example `let {name}: SomeType = ...`"
                )),
                decl.span.clone(),
            ));
            script_tys.push(Ty::Error);
        } else {
            script_tys.push(ty);
        }
    }
    (cx.take_errors(), script_tys)
}

/// A local typing scope.
struct Checker<'a, 'b> {
    resolved: &'a ResolvedFile<'a>,
    env: &'a TypeEnv,
    types: &'b mut TypeMap,
    /// The `Self` type of the enclosing impl, if any.
    self_ty: Option<Ty>,
    /// The current function's declared return type.
    return_ty: Ty,
    /// Local variable types keyed by the binding's declaration span.
    locals: rustc_hash::FxHashMap<BindingKey, Ty>,
    /// Lexical scope of generic parameters from the enclosing
    /// declaration (impl + method).
    generic_scope: GenericScope,
    /// Trait bounds declared on each in-scope generic parameter, keyed by
    /// its [`ParamId`]. A method call on a value of type `Ty::Param(p)`
    /// looks up `p`'s bounds here to find the trait that declares the
    /// called method (bound-driven trait method dispatch).
    param_bounds: HashMap<ParamId, Vec<(String, Vec<Ty>)>>,
    /// Inference context for this body. Holds variables, their
    /// solutions, and any pending trait bounds.
    infer: InferCtx,
    /// Element type hint for an empty array literal, set from a `let`
    /// binding's declared `List<T>` type while its initializer is checked.
    /// An empty `[]` has no element to infer from, so it adopts this hint.
    array_hint: Option<Ty>,
    /// The expected type of the next checked expression when it holds a
    /// `dyn Trait`, so `Some(x)`, a tuple or a dict literal can convert
    /// their parts. `check_expr` moves it into `cur_hint` for that one
    /// expression.
    expect: Option<Ty>,
    cur_hint: Option<Ty>,
    /// Accumulated diagnostics for this body. Statement and item checking
    /// recover at their boundaries (binding a failed value to `Ty::Error`)
    /// and push the error here instead of returning it, so one compile can
    /// report many independent errors.
    errors: Vec<RavenError>,
    /// Binding keys of `const` locals in this body, used to reject a
    /// reassignment of an immutable local.
    const_locals: std::collections::HashSet<BindingKey>,
    /// Nested functions with `yield`.
    generator_locals: std::collections::HashSet<BindingKey>,
    /// Type-map keys this body recorded. Finalization resolves only these, not
    /// the whole shared map, so a later body never tries to resolve an earlier
    /// body's variable against its own (foreign) inference context.
    recorded: Vec<UseKey>,
    /// Stack of enclosing loops, one entry per `loop`/`while`/`for` currently
    /// being checked; `true` for a value-producing `loop`, `false` for
    /// `while`/`for`. Empty means `break`/`continue` here is outside any loop.
    /// Reset to empty when checking a lambda body, since a loop does not extend
    /// across a nested function.
    loop_kinds: Vec<bool>,
    /// Control cannot reach the current point.
    diverges: bool,
    /// The `if` or `match` about to be checked is a statement, so its value is
    /// discarded and its branches need not agree on a type.
    discard_value: bool,
    /// The expression about to be checked is a condition, so a non-`bool`
    /// value is tested for truthiness.
    in_cond: bool,
    /// The next expression checked may be a type name: it is a receiver or
    /// a callee, not a value.
    type_name_ok: bool,
    /// Per enclosing loop: whether it is broken out of, and the break value type.
    loop_breaks: Vec<(bool, Option<Ty>)>,
    /// Types of diverging expressions; unsolved ones default to `Unit`.
    never_vars: Vec<super::ty::InferVarId>,
    /// Operators whose operands were both unsolved when checked, as in the
    /// lambda `(a, b) => a + b`; judged once the body's calls pin the types.
    deferred_ops: Vec<(Ty, Ty, BinaryOp, Span)>,
    /// Printed values whose type still had unsolved parts, rechecked once
    /// deferred iterator element types are known.
    deferred_to_string: Vec<(Ty, Span)>,
    /// Checking the program's `main`, where `?` may stop the program.
    in_main: bool,
    /// Expected parameter types for the lambda argument being checked.
    lambda_hint: Option<Vec<Ty>>,
    /// Checking `s[i]`, which calls `index` itself and takes no overload.
    in_subscript: bool,
    /// The trait whose default method this is, copied into an impl. A call
    /// on `self` there means the trait's method even when the type has an
    /// inherent one of the same name.
    default_of: Option<String>,
    /// While checking a script's body, the inference variable standing for
    /// each module variable whose type comes from its initializer.
    script_vars: HashMap<DeclId, Ty>,
}

/// Keys used by the locals map. Mirrors the resolver's `Binding`
/// variants for `Param`, `Local`, and `PatternBinding`. We key by the
/// resolver's `UseKey` (file plus byte range) because `Span` is not
/// `Hash`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum BindingKey {
    Param(UseKey),
    Local(UseKey),
    Pattern(UseKey),
}

impl BindingKey {
    /// Construct a param key from a span.
    pub fn param(span: &Span) -> Self {
        BindingKey::Param(UseKey::from_span(span))
    }
    /// Construct a local key from a span.
    pub fn local(span: &Span) -> Self {
        BindingKey::Local(UseKey::from_span(span))
    }
    /// Construct a pattern key from a span.
    pub fn pattern(span: &Span) -> Self {
        BindingKey::Pattern(UseKey::from_span(span))
    }
}

impl<'a, 'b> Checker<'a, 'b> {
    fn new(
        resolved: &'a ResolvedFile<'a>,
        env: &'a TypeEnv,
        types: &'b mut TypeMap,
        self_ty: Option<Ty>,
        return_ty: Ty,
    ) -> Self {
        // Hand the inference context the trait impls in scope so a pending
        // bound is verified the moment its variable resolves to a concrete
        // type (catches, for example, an inferred `Map` key with no `Hash`).
        let mut infer = InferCtx::new();
        infer.set_trait_impls(env.trait_impl_pairs());
        Self {
            resolved,
            env,
            types,
            self_ty,
            return_ty,
            locals: Default::default(),
            generic_scope: GenericScope::new(),
            param_bounds: HashMap::new(),
            infer,
            array_hint: None,
            expect: None,
            cur_hint: None,
            errors: Vec::new(),
            const_locals: std::collections::HashSet::new(),
            generator_locals: std::collections::HashSet::new(),
            recorded: Vec::new(),
            loop_kinds: Vec::new(),
            diverges: false,
            discard_value: false,
            in_cond: false,
            type_name_ok: false,
            loop_breaks: Vec::new(),
            never_vars: Vec::new(),
            deferred_ops: Vec::new(),
            deferred_to_string: Vec::new(),
            in_main: false,
            lambda_hint: None,
            in_subscript: false,
            default_of: None,
            script_vars: HashMap::new(),
        }
    }

    fn check_arg(&mut self, arg: &Expr, expected: &Ty) -> Result<Ty, RavenError> {
        if let ExprKind::Lambda { .. } = &arg.kind {
            if let Ty::Function { params, .. } = self.infer.resolve(expected) {
                self.lambda_hint = Some(params);
            }
        }
        // A list literal passed for `list[Trait]` converts each element.
        let prev_hint = self.array_hint.take();
        if let ExprKind::Array(_) = &arg.kind {
            if let Ty::List(elem) = self.infer.resolve(expected) {
                let base_class = matches!(&*elem, Ty::Struct { id, .. }
                    if self.env.is_subclassed(*id));
                if matches!(*elem, Ty::Dyn { .. }) || base_class {
                    self.array_hint = Some(*elem);
                }
            }
        }
        self.expect_dyn(expected);
        let r = self.check_expr(arg);
        self.array_hint = prev_hint;
        self.lambda_hint = None;
        r
    }

    fn expect_dyn(&mut self, expected: &Ty) {
        let t = self.infer.resolve(expected);
        if t.has_dyn() {
            self.expect = Some(t);
        }
    }

    /// An unsolved operand takes the other operand's type.
    fn binary(&mut self, l: &Ty, r: &Ty, op: BinaryOp, span: &Span) -> Result<Ty, RavenError> {
        let l = self.infer.resolve(l);
        let r = self.infer.resolve(r);
        let want = match op {
            BinaryOp::And | BinaryOp::Or => Some(Ty::Bool),
            _ => None,
        };
        for side in [&l, &r] {
            if let Ty::Var(_) = side {
                let other = if std::ptr::eq(side, &l) { &r } else { &l };
                let target = match (&want, other) {
                    (Some(t), _) => Some(t.clone()),
                    (None, Ty::Var(_)) => None,
                    (None, o) => Some(o.strip_self().clone()),
                };
                if let Some(t) = target {
                    self.unify(side, &t, span)?;
                }
            }
        }
        let l = self.infer.resolve(&l);
        let r = self.infer.resolve(&r);
        if let (Ty::Var(_), Ty::Var(_)) = (&l, &r) {
            use BinaryOp::*;
            match op {
                Add | Sub | Mul | Div | FloorDiv | Mod | Lt | Le | Gt | Ge | Eq | Ne => {
                    self.unify(&l, &r, span)?;
                    self.deferred_ops
                        .push((l.clone(), r.clone(), op, span.clone()));
                    return Ok(match op {
                        Div => Ty::Float,
                        Add | Sub | Mul | FloorDiv | Mod => l,
                        _ => Ty::Bool,
                    });
                }
                BitAnd | BitOr | BitXor | Shl | Shr => {
                    self.unify(&l, &Ty::Int, span)?;
                    self.unify(&r, &Ty::Int, span)?;
                    return Ok(Ty::Int);
                }
                _ => {}
            }
        }
        if matches!(op, BinaryOp::Eq | BinaryOp::Ne) {
            self.env.demand_trait("Eq", &l);
        }
        check_binary(&l, &r, op, span)
    }

    fn never_ty(&mut self, span: &Span) -> Ty {
        let v = self.infer.fresh(span.clone());
        self.never_vars.push(v);
        Ty::Var(v)
    }

    fn with_scope(mut self, scope: GenericScope) -> Self {
        self.generic_scope = scope;
        self
    }

    /// Record a diagnostic in the sink and keep going. Used at recovery
    /// points so an error in one statement or item does not hide errors in
    /// the next.
    fn push_error(&mut self, e: RavenError) {
        self.errors.push(e);
    }

    /// Take the accumulated diagnostics, leaving the sink empty.
    fn take_errors(&mut self) -> Vec<RavenError> {
        std::mem::take(&mut self.errors)
    }

    /// Check an expression, recovering to `Ty::Error` (and recording the
    /// error) when it fails, so sibling statements still type-check.
    fn check_expr_recover(&mut self, expr: &Expr) -> Ty {
        match self.check_expr(expr) {
            Ok(t) => t,
            Err(e) => {
                self.push_error(e);
                Ty::Error
            }
        }
    }

    /// Unify, recording a mismatch in the sink instead of returning it.
    fn unify_recover(&mut self, expected: &Ty, actual: &Ty, span: &Span) {
        if let Err(e) = self.unify(expected, actual, span) {
            self.push_error(e);
        }
    }

    /// Record the trait bounds declared on a set of generic parameters so
    /// a method call on a `Ty::Param` value can find the trait that
    /// declares the called method.
    fn record_param_bounds(&mut self, params: &[GenericParamSig]) {
        for p in params {
            if !p.bounds.is_empty() {
                let entries: Vec<(String, Vec<Ty>)> = p
                    .bounds
                    .iter()
                    .enumerate()
                    .map(|(i, name)| {
                        let args = p.bound_args.get(i).cloned().unwrap_or_default();
                        (name.clone(), args)
                    })
                    .collect();
                self.param_bounds.insert(p.id.clone(), entries);
            }
        }
    }

    /// Convenience: resolve an AST type using the current generic scope.
    /// A generic class named without its type arguments in a local's
    /// annotation (`list[Task]`) gets fresh variables, solved from use.
    fn fill_bare_generics(&mut self, t: Ty, span: &Span) -> Ty {
        match t {
            Ty::Struct { id, name, args } => {
                let n = self.env.structs.get(&id).map_or(0, |s| s.generics.len());
                let args = self.fill_args(args, n, span);
                Ty::Struct { id, name, args }
            }
            Ty::Enum { id, name, args } => {
                let n = self.env.enums.get(&id).map_or(0, |e| e.generics.len());
                let args = self.fill_args(args, n, span);
                Ty::Enum { id, name, args }
            }
            Ty::Option(t) => Ty::Option(Box::new(self.fill_bare_generics(*t, span))),
            Ty::List(t) => Ty::List(Box::new(self.fill_bare_generics(*t, span))),
            Ty::Result(a, b) => Ty::Result(
                Box::new(self.fill_bare_generics(*a, span)),
                Box::new(self.fill_bare_generics(*b, span)),
            ),
            other => other,
        }
    }

    fn fill_args(&mut self, args: Vec<Ty>, n: usize, span: &Span) -> Vec<Ty> {
        if args.is_empty() && n > 0 {
            return (0..n)
                .map(|_| Ty::Var(self.infer.fresh(span.clone())))
                .collect();
        }
        args.into_iter()
            .map(|a| self.fill_bare_generics(a, span))
            .collect()
    }

    fn resolve_ast_ty(&self, t: &crate::ast::Type) -> Result<Ty, RavenError> {
        resolve_ty(
            t,
            self.resolved,
            self.env,
            self.self_ty.as_ref(),
            &self.generic_scope,
        )
    }

    /// Unify two types under the inference context. On failure, raise a
    /// TypeMismatch at `span` with a suggestion hint when possible.
    ///
    /// Before reporting a mismatch this checks for a `dyn Trait` unsizing
    /// coercion: a concrete struct or enum used where `dyn Trait` is
    /// expected, where that type implements the trait. When it applies,
    /// the coercion is recorded at `span` (the coerced expression's span)
    /// and unification succeeds.
    fn unify(&mut self, expected: &Ty, actual: &Ty, span: &Span) -> Result<(), RavenError> {
        let exp_resolved = self.infer.resolve(expected);
        if let Ty::Dyn {
            name,
            methods,
            args,
        } = exp_resolved.strip_self()
        {
            let act_resolved = self.infer.resolve(actual);
            let concrete = act_resolved.strip_self().clone();
            // A trait object is already boxed; one of another trait upcasts
            // below.
            if !matches!(concrete, Ty::Dyn { .. })
                && self.implements_trait(&concrete, name)
                && self.impl_trait_args_match(&concrete, name, args)
            {
                self.types.record_coercion(
                    span,
                    crate::tycheck::DynCoercion {
                        trait_name: name.clone(),
                        methods: methods.clone(),
                        args: args.clone(),
                        concrete_ty: concrete,
                    },
                );
                return Ok(());
            }
            // A `dyn Greeter` passes as a `dyn Named` when `Named` is on
            // its chain of first supertraits, whose methods open the vtable,
            // applied to the same type arguments.
            if let Ty::Dyn {
                name: sub,
                args: sub_args,
                ..
            } = &concrete
            {
                if self.dyn_upcasts(sub, sub_args, name, args, span) {
                    return Ok(());
                }
            }
            // A `dyn Trait` target with a concrete actual that does not
            // implement the trait: fall through to the mismatch report.
        }
        // A subclass value where its base class is expected: the layouts
        // share a prefix, so the value passes as is.
        if let Ty::Struct { id: base, .. } = exp_resolved.strip_self() {
            if let Ty::Struct { id: sub, .. } = self.infer.resolve(actual).strip_self() {
                if sub != base && self.env.is_subclass(*sub, *base) {
                    return Ok(());
                }
            }
        }
        match self.infer.unify(expected, actual, span) {
            Ok(()) => Ok(()),
            Err(e) => {
                // Resolve both sides so the diagnostic uses the most
                // specific representation.
                let exp_resolved = self.infer.resolve(expected);
                let act_resolved = self.infer.resolve(actual);
                // Re-raise with the resolved display.
                let mut err = RavenError::ty(
                    TypeError::TypeMismatch {
                        expected: format!("{}", exp_resolved),
                        actual: format!("{}", act_resolved),
                    },
                    span.clone(),
                );
                if matches!(exp_resolved.strip_self(), Ty::Int)
                    && matches!(act_resolved.strip_self(), Ty::Float)
                {
                    err = err.with_hint("did you mean to call `.to_int()`?");
                } else if matches!(exp_resolved.strip_self(), Ty::Float)
                    && matches!(act_resolved.strip_self(), Ty::Int)
                {
                    err = err.with_hint("did you mean to call `.to_float()`?");
                } else if matches!(act_resolved.strip_self(), Ty::Function { .. })
                    && !matches!(exp_resolved.strip_self(), Ty::Function { .. } | Ty::Var(_))
                {
                    err = err.with_hint("this is a function or method; call it with `(...)`");
                }
                // For OccursCheck, propagate the original
                if matches!(e, RavenError::Type(ref b, _, _) if matches!(**b, TypeError::OccursCheck { .. }))
                {
                    return Err(e);
                }
                // For GenericArityMismatch and BoundNotSatisfied, also propagate.
                if let RavenError::Type(ref b, _, _) = e {
                    if matches!(
                        **b,
                        TypeError::GenericArityMismatch { .. }
                            | TypeError::BoundNotSatisfied { .. }
                            | TypeError::CannotInferType
                    ) {
                        return Err(e);
                    }
                }
                Err(err)
            }
        }
    }

    /// Report `let (a, b) = value` when `value` is not a tuple of that many
    /// elements. The temporary becomes `Error` so the per-element reads do
    /// not add follow-on errors.
    fn check_destructure_arity(&mut self, n: usize, ty: Ty, span: &Span) -> Ty {
        let resolved = self.infer.resolve(&ty);
        let actual = match resolved.strip_self() {
            Ty::Struct { name, args, .. }
                if name
                    .strip_prefix("Tuple")
                    .and_then(|k| k.parse::<usize>().ok())
                    == Some(args.len()) =>
            {
                Some(args.len())
            }
            Ty::Var(_) | Ty::Error | Ty::Param(_) | Ty::List(_) => return ty,
            _ => None,
        };
        if actual == Some(n) {
            return ty;
        }
        let msg = match actual {
            Some(k) => format!(
                "this pattern has {n} elements, but the value is a tuple of {k}: `{resolved}`"
            ),
            None => {
                format!("this pattern has {n} elements, but the value is `{resolved}`, not a tuple")
            }
        };
        self.push_error(RavenError::ty(TypeError::Custom(msg), span.clone()));
        Ty::Error
    }

    /// The non-generic class named `name`.
    fn class_named(&self, name: &str, span: &Span) -> Result<Ty, RavenError> {
        self.env
            .structs
            .iter()
            .find(|(_, s)| s.name == name && s.generics.is_empty())
            .map(|(id, s)| Ty::Struct {
                id: *id,
                name: s.name.clone(),
                args: Vec::new(),
            })
            .ok_or_else(|| {
                RavenError::ty(
                    TypeError::Custom(format!("`{name}` is not a class without type parameters")),
                    span.clone(),
                )
            })
    }

    /// A trait object can only hold a class that implements its trait.
    fn check_class_of(&self, class: &Ty, object: &Ty, span: &Span) -> Result<(), RavenError> {
        let Ty::Dyn {
            name: trait_name, ..
        } = object
        else {
            return Ok(());
        };
        if !matches!(class, Ty::Struct { .. }) {
            return Err(RavenError::ty(
                TypeError::Custom(format!(
                    "a `{object}` value holds a class; `{class}` is not one"
                )),
                span.clone(),
            ));
        }
        if !self.implements_trait(class, trait_name) {
            return Err(RavenError::ty(
                TypeError::Custom(format!(
                    "`{class}` does not implement `{trait_name}`, so a `{object}` value is never a `{class}`"
                )),
                span.clone(),
            ));
        }
        Ok(())
    }

    /// Whether a `dyn sub[sub_args]` converts to `dyn want[want_args]`:
    /// `want` must be on `sub`'s chain of first supertraits, applied to the
    /// same type arguments.
    fn dyn_upcasts(
        &mut self,
        sub: &str,
        sub_args: &[Ty],
        want: &str,
        want_args: &[Ty],
        span: &Span,
    ) -> bool {
        let env = self.env;
        let find = |n: &str| env.traits.values().find(|t| t.name == n);
        let Some(target) = find(want) else {
            return false;
        };
        let mut cur = sub.to_string();
        let mut cur_args = sub_args.to_vec();
        for _ in 0..env.traits.len() {
            let Some(have) = find(&cur) else {
                return false;
            };
            let Some(first) = have.supers.first() else {
                return false;
            };
            let subst: HashMap<ParamId, Ty> = have
                .generics
                .iter()
                .map(|g| g.id.clone())
                .zip(cur_args.iter().cloned())
                .collect();
            let next: Vec<Ty> = have
                .super_args
                .first()
                .map(|a| a.iter().map(|t| substitute(t, &subst)).collect())
                .unwrap_or_default();
            if first == want {
                // Unify, so a target argument still being inferred binds.
                return have.method_order.starts_with(&target.method_order)
                    && next.len() == want_args.len()
                    && next
                        .iter()
                        .zip(want_args)
                        .all(|(a, b)| self.infer.unify(b, a, span).is_ok());
            }
            cur = first.clone();
            cur_args = next;
        }
        false
    }

    /// Whether the impl of `trait_name` for `concrete` names the type
    /// arguments `args` (`class S: Source[int]` fits `Source[int]`, not
    /// `Source[str]`). A trait without arguments always matches.
    fn impl_trait_args_match(&self, concrete: &Ty, trait_name: &str, args: &[Ty]) -> bool {
        if args.is_empty() {
            return true;
        }
        let args: Vec<Ty> = args.iter().map(|a| self.infer.resolve(a)).collect();
        self.env.impls_of_trait(trait_name).iter().any(|&idx| {
            let imp = &self.env.impls[idx];
            let params: Vec<&ParamId> = imp.generics.iter().map(|g| &g.id).collect();
            let mut subst: HashMap<ParamId, Ty> = HashMap::new();
            if !match_impl_ty(imp.self_ty.strip_self(), concrete, &params, &mut subst) {
                return false;
            }
            imp.trait_args.len() == args.len()
                && imp.trait_args.iter().zip(args.iter()).all(|(t, a)| {
                    let t = substitute(t, &subst);
                    assignable(&t, a) && assignable(a, &t)
                })
        })
    }

    /// Whether `concrete` has a trait impl for the trait named `trait_name`.
    /// Used to validate a `dyn Trait` unsizing coercion. The match is by
    /// the implementing type's identity (ignoring `Self` wrappers) and the
    /// impl's recorded trait name.
    fn implements_trait(&self, concrete: &Ty, trait_name: &str) -> bool {
        implements_trait_in(self.env, concrete, trait_name, 0)
    }

    /// Require that a value of type `ty` can be rendered to a `String`
    /// through the `ToString` trait, for the built-in `print`. A
    /// `String` passes directly. A generic-parameter type passes when one
    /// of its bounds is `ToString`. Any other concrete type passes when
    /// it has a `ToString` impl (the auto-imported built-in impls cover
    /// the scalars; a user type provides its own). An inference variable
    /// records a pending `ToString` bound so the constraint is checked
    /// once the variable resolves. `Error` is accepted to avoid cascades.
    fn require_to_string(&mut self, ty: &Ty, span: &Span) -> Result<(), RavenError> {
        let resolved = self.infer.resolve(ty);
        let stripped = resolved.strip_self().clone();
        match &stripped {
            Ty::Str | Ty::Error => Ok(()),
            // The integer C FFI types have no `ToString` impl of their own;
            // they widen to `Int` at the use site (HIR lowering inserts the
            // cast) and render through the `Int` to-string path, so a C call
            // result such as `strlen(c"hi")` can be printed or interpolated.
            // The float C FFI types render through the `Float` path the same
            // way (`CFloat` widens f32 to f64 first).
            t if is_int_ffi(t) || is_float_ffi(t) => Ok(()),
            Ty::Var(v) => {
                self.infer
                    .add_bound(*v, "ToString".to_string(), span.clone());
                Ok(())
            }
            Ty::Param(p) => {
                let ok = self
                    .param_bounds
                    .get(p)
                    .map(|bs| bs.iter().any(|(name, _)| name == "ToString"))
                    .unwrap_or(false);
                if ok {
                    Ok(())
                } else {
                    Err(RavenError::ty(
                        TypeError::BoundNotSatisfied {
                            ty: p.name.clone(),
                            trait_name: "ToString".to_string(),
                        },
                        span.clone(),
                    )
                    .with_hint(format!(
                        "add a `ToString` bound to print a `{}` value: `{}: ToString`",
                        p.name, p.name
                    )))
                }
            }
            other if self.implements_trait(other, "ToString") => Ok(()),
            other if other.has_var() => {
                self.deferred_to_string.push((other.clone(), span.clone()));
                Ok(())
            }
            other => Err(RavenError::ty(
                TypeError::BoundNotSatisfied {
                    ty: format!("{}", other),
                    trait_name: "ToString".to_string(),
                },
                span.clone(),
            )
            .with_hint(format!(
                "values of type `{}` cannot be printed; implement `ToString` for it",
                other
            ))),
        }
    }

    /// After body checking, walk every recorded type and resolve any
    /// inference variables. Unsolved variables surface as
    /// `CannotInferType` errors. Also resolves locals so subsequent
    /// stages see concrete types.
    fn finalize_types(&mut self) -> Result<(), RavenError> {
        for (trait_name, ty) in self.infer.bound_types() {
            self.env.demand_trait(&trait_name, &ty);
        }
        for v in std::mem::take(&mut self.never_vars) {
            if self.infer.resolve(&Ty::Var(v)).has_var() {
                let span = Span::new(std::sync::Arc::new(Default::default()), 0, 0, 1, 1);
                let _ = self.infer.unify(&Ty::Var(v), &Ty::Unit, &span);
            }
        }
        for (l, r, op, span) in std::mem::take(&mut self.deferred_ops) {
            let l = self.infer.resolve(&l);
            let r = self.infer.resolve(&r);
            if l.has_var() || r.has_var() {
                continue;
            }
            if matches!(op, BinaryOp::Eq | BinaryOp::Ne) {
                self.env.demand_trait("Eq", &l);
            }
            // A class operator dispatches to its method, which needs the type
            // while checking; an untyped operand cannot use one.
            if matches!(l.strip_self(), Ty::Struct { .. } | Ty::Enum { .. }) {
                self.push_error(
                    RavenError::ty(
                        TypeError::Custom(format!(
                            "`{}` on `{}` needs the operand types written out",
                            op.symbol(),
                            l
                        )),
                        span.clone(),
                    )
                    .with_hint("annotate the lambda parameters, as in `(a: T, b: T) => ...`"),
                );
                continue;
            }
            if let Err(e) = check_binary(&l, &r, op, &span) {
                self.push_error(e);
            }
        }
        // First settle any deferred `Iterator<T>` element links: a call
        // such as `collect(pipeline)` leaves the element type `T` to be
        // inferred from the concrete argument bound to `S: Iterator<T>`.
        // Map each concrete source type to its iterator element by
        // structurally matching the `next` method's `Option<T>` return.
        let env = self.env;
        let elem_of = move |ty: &Ty| -> Option<Ty> { iterator_elem_concrete(&env.impls, ty) };
        self.infer.solve_iterator_links(&elem_of)?;
        for (ty, span) in std::mem::take(&mut self.deferred_to_string) {
            if !self.infer.resolve(&ty).has_var() {
                if let Err(e) = self.require_to_string(&ty, &span) {
                    self.push_error(e);
                }
            }
        }

        // Resolve only the entries this body recorded, replacing each value
        // with its resolved form and raising CannotInferType if a variable
        // remains. Resolving the whole shared map would try this body's
        // inference context against another body's variables.
        let keys: Vec<crate::resolve::UseKey> = self.recorded.clone();
        let infer = &self.infer;
        let mut first_err: Option<RavenError> = None;
        for k in keys {
            let cur = self.types.types.get(&k).cloned().unwrap_or(Ty::Error);
            let resolved = infer.resolve(&cur);
            if resolved.has_var() && first_err.is_none() {
                // Use the span recovered from the key for the diagnostic.
                let span = Span::new(k.file.clone(), k.start, k.end, 1, 1);
                match infer.finalize(&cur, &span) {
                    Ok(_) => {}
                    Err(e) => {
                        first_err = Some(e);
                    }
                }
            }
            self.types.types.insert(k, resolved);
        }
        for member in self.types.members.values_mut() {
            if let super::Member::ViaList { elem, .. } = member {
                *elem = infer.resolve(elem);
            }
        }
        // Judge deferred bounds on non-simple, fully concrete resolved types.
        // The eager check only judged simple types; a concrete instantiation
        // like `List<Int>` or `Pair<Int>` whose constructor has no impl of the
        // required trait at all would otherwise reach codegen as an unresolved
        // callee. A constructor that does have a (possibly bounded) impl is left
        // for the call site, so this never rejects otherwise valid code.
        for (v, bounds) in self.infer.all_bounds() {
            let resolved = self.infer.resolve(&Ty::Var(v));
            if !is_nonsimple_concrete(&resolved) {
                continue;
            }
            for b in &bounds {
                // `Iterator` is satisfied structurally (by having a `next`
                // method), not by an explicit impl, so the constructor-impl
                // check does not apply to it.
                if b.trait_name == "Iterator" {
                    continue;
                }
                // The head check alone lets `list[(str, int)]` through a
                // `ToJson` bound because `list[T]` has an impl; the full check
                // also requires the impl's own bounds on the element type.
                if first_err.is_none()
                    && (!super::wf::type_constructor_has_impl(self.env, &resolved, &b.trait_name)
                        || !implements_trait_in(self.env, &resolved, &b.trait_name, 0))
                {
                    first_err = Some(
                        RavenError::ty(
                            TypeError::BoundNotSatisfied {
                                ty: format!("{}", resolved),
                                trait_name: b.trait_name.clone(),
                            },
                            b.span.clone(),
                        )
                        .with_hint(super::wf::missing_impl_hint(&resolved, &b.trait_name)),
                    );
                }
            }
        }
        if let Some(e) = first_err {
            return Err(e);
        }
        Ok(())
    }

    /// Resolve inference variables and push any failure into the sink
    /// instead of returning it, so a body's type errors and its
    /// inference failures are reported together.
    fn finalize_into_errors(&mut self) {
        if let Err(e) = self.finalize_types() {
            self.push_error(e);
        }
    }

    /// Instantiate a function signature: substitute fresh inference
    /// variables for each declared generic parameter and record any
    /// bounds those variables carry.
    #[allow(dead_code)]
    fn instantiate_fn(
        &mut self,
        sig: &FnSig,
        span: &Span,
        explicit_args: &[Ty],
    ) -> Result<(Vec<Ty>, Ty), RavenError> {
        let subst = self.fresh_subst(&sig.generics, span, explicit_args, &sig.name)?;
        let params = sig
            .params
            .iter()
            .map(|t| substitute(t, &subst))
            .collect::<Vec<_>>();
        let ret = substitute(&sig.ret, &subst);
        Ok((params, ret))
    }

    /// Build a substitution that maps each declared generic param to a
    /// fresh inference variable, attaching bounds along the way. If
    /// `explicit_args` is non empty it must match the declared arity;
    /// each declared variable is unified with the corresponding
    /// explicit argument.
    fn fresh_subst(
        &mut self,
        generics: &[GenericParamSig],
        span: &Span,
        explicit_args: &[Ty],
        decl_name: &str,
    ) -> Result<HashMap<ParamId, Ty>, RavenError> {
        if !explicit_args.is_empty() && explicit_args.len() != generics.len() {
            return Err(RavenError::ty(
                TypeError::GenericArityMismatch {
                    decl: decl_name.to_string(),
                    expected: generics.len(),
                    actual: explicit_args.len(),
                },
                span.clone(),
            ));
        }
        // First create a fresh variable for every parameter so a bound
        // that mentions a sibling parameter (for example `S: Iterator<T>`)
        // can link to that sibling's variable regardless of order.
        let mut vars: Vec<InferVarId> = Vec::with_capacity(generics.len());
        let mut out: HashMap<ParamId, Ty> = HashMap::new();
        for p in generics.iter() {
            let v = self.infer.fresh(span.clone());
            vars.push(v);
            out.insert(p.id.clone(), Ty::Var(v));
        }
        for (i, p) in generics.iter().enumerate() {
            let v = vars[i];
            for (bi, b) in p.bounds.iter().enumerate() {
                self.infer.add_bound(v, b.clone(), span.clone());
                // For an `Iterator<T>` bound whose argument is a sibling
                // parameter, link this variable's element to that
                // sibling's variable so the element type can be inferred
                // from a concrete argument at the call site.
                if b == "Iterator" {
                    if let Some(Ty::Param(elem_id)) = p.bound_args.get(bi).and_then(|a| a.first()) {
                        if let Some(Ty::Var(elem_var)) = out.get(elem_id) {
                            self.infer.add_iterator_link(v, *elem_var, span.clone());
                        }
                    }
                }
            }
            if let Some(explicit) = explicit_args.get(i) {
                self.infer.unify(&Ty::Var(v), explicit, span)?;
            }
        }
        Ok(out)
    }

    fn check_block(&mut self, block: &Block) -> Result<Ty, RavenError> {
        // Each statement recovers at its own boundary: a failed statement
        // records its error and the block continues, so unrelated errors in
        // later statements are still reported in one compile.
        let outer = std::mem::take(&mut self.diverges);
        for stmt in &block.stmts {
            self.check_stmt(stmt);
        }
        let ty = match &block.trailing {
            Some(e) => self.check_expr_recover(e),
            None => Ty::Unit,
        };
        let ty = if self.diverges && block.trailing.is_none() {
            self.never_ty(&block.span)
        } else {
            ty
        };
        self.diverges |= outer;
        self.record(&block.span, ty.clone());
        Ok(ty)
    }

    /// Check one statement, recovering at the statement boundary. A failed
    /// sub-check records its error and the statement still introduces any
    /// binding it declares (bound to its annotated type, or `Ty::Error`), so
    /// later references do not cascade into spurious "undefined" errors.
    fn check_stmt(&mut self, stmt: &Stmt) {
        match &stmt.kind {
            StmtKind::LetElse { .. }
            | StmtKind::LetTuple { .. }
            | StmtKind::Assert { .. }
            | StmtKind::ChainAssign { .. }
            | StmtKind::Fun(_)
            | StmtKind::Yield(_)
            | StmtKind::With { .. }
            | StmtKind::Try { .. }
            | StmtKind::Raise(_)
            | StmtKind::Pass => {
                unreachable!("surface syntax is desugared after parsing")
            }
            StmtKind::Let {
                name,
                ty,
                init,
                mutable,
            } => {
                // A `const` local is immutable: record its binding key so a
                // later assignment to it is rejected.
                if !*mutable {
                    self.const_locals.insert(BindingKey::local(&stmt.span));
                }
                if init.as_ref().is_some_and(is_nested_generator) {
                    self.generator_locals.insert(BindingKey::local(&stmt.span));
                }
                let declared = match ty {
                    Some(t) => match self.resolve_ast_ty(t) {
                        Ok(d) => {
                            // An explicit annotation such as `let m: Map<K, V>`
                            // must satisfy the generic bounds it names, the same
                            // check the declared-type pass applies to fields and
                            // signatures.
                            if let Err(e) = super::wf::check_type(self.env, &d, &stmt.span) {
                                self.push_error(e);
                            }
                            Some(self.fill_bare_generics(d, &stmt.span))
                        }
                        Err(e) => {
                            self.push_error(e);
                            Some(Ty::Error)
                        }
                    },
                    None => None,
                };
                // While checking the initializer, expose the declared
                // element type so an empty `[]` literal can adopt it.
                let prev_hint = self.array_hint.take();
                if let Some(Ty::List(elem)) = &declared {
                    self.array_hint = Some((**elem).clone());
                }
                if let Some(d) = &declared {
                    self.expect_dyn(&d.clone());
                }
                let init_ty = init.as_ref().map(|e| self.check_expr_recover(e));
                self.array_hint = prev_hint;
                let final_ty = match (declared, init_ty) {
                    (Some(d), Some(i)) => {
                        self.unify_recover(&d, &i, &init.as_ref().unwrap().span);
                        d
                    }
                    (Some(d), None) => d,
                    (None, Some(i)) => i,
                    (None, None) => {
                        // Let with no type and no init: introduce a
                        // fresh inference variable to defer the type.
                        Ty::Var(self.infer.fresh(stmt.span.clone()))
                    }
                };
                let final_ty = match destructure_arity(name) {
                    Some(n) => self.check_destructure_arity(n, final_ty, &stmt.span),
                    None => final_ty,
                };
                self.locals
                    .insert(BindingKey::local(&stmt.span), final_ty.clone());
                self.record(&stmt.span, final_ty);
            }
            StmtKind::Return(e) => {
                let ret = self.return_ty.clone();
                let actual = match e {
                    Some(expr) => {
                        self.expect_dyn(&ret);
                        self.check_expr_recover(expr)
                    }
                    None => Ty::Unit,
                };
                // A coercion to a trait object is recorded where the value
                // is, so lowering wraps the returned value.
                let at = match e {
                    Some(expr) if self.infer.resolve(&ret).has_dyn() => &expr.span,
                    _ => &stmt.span,
                };
                self.unify_recover(&ret, &actual, at);
                self.diverges = true;
            }
            StmtKind::Break(e) => {
                match self.loop_kinds.last() {
                    None => self.errors.push(RavenError::ty(
                        TypeError::Custom("`break` is only valid inside a loop".to_string()),
                        stmt.span.clone(),
                    )),
                    // A value carried by `break` is only meaningful in a `loop`,
                    // which yields it; a `while`/`for` produces no value, so the
                    // operand would be silently dropped by lowering.
                    Some(false) if e.is_some() => self.errors.push(RavenError::ty(
                        TypeError::Custom(
                            "`break` with a value is only valid inside a `loop`, not a `while` or `for`"
                                .to_string(),
                        ),
                        stmt.span.clone(),
                    )),
                    _ => {}
                }
                let value_ty = e.as_ref().map(|expr| self.check_expr_recover(expr));
                if let Some(entry) = self.loop_breaks.last_mut() {
                    entry.0 = true;
                    let prev = entry.1.take();
                    let next = match (prev, value_ty) {
                        (None, v) => v.or(Some(Ty::Unit)),
                        (Some(p), v) => {
                            let v = v.unwrap_or(Ty::Unit);
                            self.unify_recover(&p, &v, &stmt.span);
                            Some(p)
                        }
                    };
                    if let Some(entry) = self.loop_breaks.last_mut() {
                        entry.1 = next;
                    }
                }
                self.diverges = true;
            }
            StmtKind::Continue => {
                if self.loop_kinds.is_empty() {
                    self.errors.push(RavenError::ty(
                        TypeError::Custom("`continue` is only valid inside a loop".to_string()),
                        stmt.span.clone(),
                    ));
                }
                self.diverges = true;
            }
            StmtKind::Defer(e) => {
                self.check_expr_recover(e);
            }
            StmtKind::Spawn(e) => {
                // The goroutine body must be a `fun() -> Unit` closure.
                let ty = self.check_expr_recover(e);
                let expected = Ty::Function {
                    params: Vec::new(),
                    ret: Box::new(Ty::Unit),
                };
                self.unify_recover(&expected, &ty, &e.span);
            }
            StmtKind::Assign { target, op, value } => {
                // Reassigning a `const` local is rejected: the binding is
                // immutable. Only a direct `name = ...` is guarded here.
                if let ExprKind::Ident { name, .. } = &target.kind {
                    let is_const = match self.resolved.binding(&target.span) {
                        Some(crate::resolve::Binding::Local(decl)) => {
                            self.const_locals.contains(&BindingKey::local(&decl))
                        }
                        Some(crate::resolve::Binding::Const(_)) => true,
                        Some(crate::resolve::Binding::Static(id)) => {
                            self.env.immutable_statics.contains(&id)
                                && !self.resolved.file.script_inits.contains(&target.span)
                        }
                        _ => false,
                    };
                    if is_const {
                        self.push_error(
                            RavenError::ty(
                                TypeError::Custom(format!(
                                    "cannot assign to `{name}`: it is declared with `let`"
                                )),
                                target.span.clone(),
                            )
                            .with_hint(format!("declare it with `var {name}` to reassign it")),
                        );
                    }
                }
                // `x.name = v` through a setter.
                if let ExprKind::Field { receiver, name } = &target.kind {
                    if let Some(setter) = self.property_setter(receiver, name) {
                        if *op != AssignOp::Assign {
                            self.push_error(RavenError::ty(
                                TypeError::Custom(format!(
                                    "`{name}` is a property; write `x.{name} = x.{name} op value`"
                                )),
                                stmt.span.clone(),
                            ));
                            return;
                        }
                        if let Err(e) = self.check_method_call(
                            receiver,
                            &setter,
                            &[],
                            std::slice::from_ref(value),
                            &stmt.span,
                        ) {
                            self.push_error(e);
                        }
                        self.types
                            .members
                            .insert(UseKey::from_span(&stmt.span), super::Member::Set(setter));
                        return;
                    }
                }
                let target_ty = self.check_expr_recover(target);
                if let ExprKind::Field { name, .. } = &target.kind {
                    let error = match self.types.members.get(&UseKey::from_span(&target.span)) {
                        Some(super::Member::Get(_)) => Some((
                            format!("cannot assign to `{name}`: it is a property without a setter"),
                            format!("add `set {name}(self, value)` to the class to allow it"),
                        )),
                        Some(super::Member::Bound(_) | super::Member::MethodRef { .. }) => Some((
                            format!("cannot assign to `{name}`: it is a method"),
                            "store the function in a field instead".to_string(),
                        )),
                        _ => None,
                    };
                    if let Some((message, hint)) = error {
                        self.push_error(ty_custom(&message, &target.span).with_hint(hint));
                        return;
                    }
                }
                if let ExprKind::Index { receiver, .. } = &target.kind {
                    let recv = self
                        .types
                        .lookup(&receiver.span)
                        .map(|t| self.infer.resolve(t));
                    if matches!(recv.as_ref().map(|t| t.strip_self()), Some(Ty::Str)) {
                        self.push_error(
                            RavenError::ty(
                                TypeError::Custom("cannot assign through an index into a `str`".into()),
                                target.span.clone(),
                            )
                            .with_hint("a str is immutable; build a new one, for example with slices and `+`"),
                        );
                        return;
                    }
                }
                if let ExprKind::Index { receiver, .. } = &target.kind {
                    let t = self
                        .types
                        .lookup(&receiver.span)
                        .map(|t| self.infer.resolve(t));
                    if let Some(Ty::Struct { name, args, .. }) = t.as_ref().map(|t| t.strip_self())
                    {
                        if tuple_arity(name) == Some(args.len()) {
                            self.push_error(
                                RavenError::ty(
                                    TypeError::Custom("cannot assign to an item of a tuple".into()),
                                    target.span.clone(),
                                )
                                .with_hint("build a new tuple, or use a list"),
                            );
                            return;
                        }
                    }
                }
                let class_receiver = match &target.kind {
                    ExprKind::Index { receiver, .. } => self
                        .types
                        .lookup(&receiver.span)
                        .map(|t| self.infer.resolve(t))
                        .filter(|t| {
                            matches!(t.strip_self(), Ty::Struct { .. } | Ty::Enum { .. })
                                && self.type_has_method(t.strip_self(), "set_index")
                        }),
                    _ => None,
                };
                if class_receiver.is_some() {
                    let call = crate::ast::set_index_call(target, *op, value, &stmt.span)
                        .expect("index target");
                    if let Err(e) = self.check_expr(&call) {
                        self.push_error(e);
                    }
                    self.types.record_operator(&stmt.span);
                    return;
                }
                // `v += w` on a class with `add` (and `s *= 3`, `xs += ys`)
                // calls the operator method, like `v = v + w`.
                // An item of a class receiver is only written through its
                // `set_index` (handled above), never as list storage.
                let list_or_place = match &target.kind {
                    ExprKind::Index { receiver, .. } => self
                        .types
                        .lookup(&receiver.span)
                        .map(|t| self.infer.resolve(t))
                        .is_some_and(|t| matches!(t.strip_self(), Ty::List(_))),
                    _ => true,
                };
                if *op != AssignOp::Assign && list_or_place {
                    let bin = compound_binary_op(*op);
                    let tr = self.infer.resolve(&target_ty);
                    if let Some(name) = bin.method_name() {
                        if operator_overloadable(tr.strip_self(), bin)
                            && self.type_has_method(tr.strip_self(), name)
                        {
                            match self.check_method_call(
                                target,
                                name,
                                &[],
                                std::slice::from_ref(value),
                                &stmt.span,
                            ) {
                                Ok(t) => {
                                    self.unify_recover(&target_ty, &t, &stmt.span);
                                    self.types.record_compound_method(&stmt.span, name);
                                }
                                Err(e) => self.push_error(e),
                            }
                            return;
                        }
                    }
                }
                let value_ty = self.check_expr_recover(value);
                match op {
                    AssignOp::Assign => {
                        self.unify_recover(&target_ty, &value_ty, &value.span);
                    }
                    _ => {
                        // Compound: target op= value behaves like
                        // target = target op value. Reuse the binary
                        // op checker to pin the rule down.
                        let bin = compound_binary_op(*op);
                        match self.binary(&target_ty, &value_ty, bin, &stmt.span) {
                            Ok(Ty::Float) if self.infer.resolve(&target_ty) == Ty::Int => {
                                let hint = if bin == BinaryOp::Div {
                                    "`/` always gives a float; write `x = x div n` for integer division"
                                } else {
                                    "convert the `float` with `.to_int()`, or make the target a `float`"
                                };
                                self.push_error(
                                    RavenError::ty(
                                        TypeError::TypeMismatch {
                                            expected: "int".into(),
                                            actual: "float".into(),
                                        },
                                        stmt.span.clone(),
                                    )
                                    .with_hint(hint),
                                );
                            }
                            Ok(_) => {}
                            Err(e) => self.push_error(e),
                        }
                    }
                }
            }
            StmtKind::Expr(e) => {
                self.discard_value = matches!(e.kind, ExprKind::If { .. } | ExprKind::Match { .. });
                self.check_expr_recover(e);
                self.discard_value = false;
            }
        }
    }

    fn check_expr(&mut self, expr: &Expr) -> Result<Ty, RavenError> {
        self.cur_hint = self.expect.take();
        let ty = crate::stack::guard(|| self.check_expr_inner(expr))?;
        self.record(&expr.span, ty.clone());
        Ok(ty)
    }

    /// Check a receiver or a callee, which may name a type.
    fn check_receiver(&mut self, expr: &Expr) -> Result<Ty, RavenError> {
        self.type_name_ok = true;
        let t = self.check_expr(expr);
        self.type_name_ok = false;
        t
    }

    /// Check a condition: a `bool`, or a value tested for truthiness.
    fn check_cond(&mut self, cond: &Expr) -> Result<(), RavenError> {
        self.in_cond = true;
        let t = self.check_expr(cond)?;
        self.in_cond = false;
        let r = self.infer.resolve(&t);
        let truthy = match r.strip_self() {
            Ty::List(_) | Ty::Str | Ty::Option(_) | Ty::Int | Ty::Float => true,
            Ty::Struct { name, .. } if name == "Map" || name == "Set" => true,
            Ty::Struct { id, .. } => self.env.impls_with_method("__bool__").iter().any(|&k| {
                let i = &self.env.impls[k];
                matches!(i.self_ty.strip_self(), Ty::Struct { id: j, .. } if j == id)
                    && i.methods.get("__bool__").is_some_and(|m| {
                        m.params.len() == 1 && m.generics.is_empty() && m.ret == Ty::Bool
                    })
            }),
            _ => false,
        };
        if truthy {
            self.types.record_truthy(&cond.span);
            return Ok(());
        }
        self.unify(&Ty::Bool, &t, &cond.span)
    }

    fn check_expr_inner(&mut self, expr: &Expr) -> Result<Ty, RavenError> {
        let in_cond = std::mem::take(&mut self.in_cond);
        let type_name_ok = std::mem::take(&mut self.type_name_ok);
        match &expr.kind {
            ExprKind::Paren(inner) if type_name_ok => return self.check_receiver(inner),
            ExprKind::Ident { name, .. } if !type_name_ok => {
                let hint = match self.resolved.binding(&expr.span) {
                    Some(Binding::Struct(_)) => Some(format!("make an object with `{name}(...)`")),
                    Some(Binding::Enum(_)) => Some(format!(
                        "name one of its variants, such as `{name}.Variant`"
                    )),
                    _ => None,
                };
                if let Some(hint) = hint {
                    return Err(
                        ty_custom(&format!("`{name}` is a type, not a value"), &expr.span)
                            .with_hint(hint),
                    );
                }
            }
            ExprKind::Paren(inner) if in_cond => {
                self.check_cond(inner)?;
                return Ok(Ty::Bool);
            }
            ExprKind::Binary {
                op: BinaryOp::And | BinaryOp::Or,
                lhs,
                rhs,
            } if in_cond => {
                self.check_cond(lhs)?;
                let before_rhs = self.diverges;
                self.check_cond(rhs)?;
                self.diverges = before_rhs;
                return Ok(Ty::Bool);
            }
            ExprKind::Unary {
                op: UnaryOp::Not,
                operand,
            } => {
                self.check_cond(operand)?;
                return Ok(Ty::Bool);
            }
            ExprKind::Binary {
                op: BinaryOp::Or,
                lhs,
                rhs,
            } => {
                let l = self.check_expr(lhs)?;
                if let Ty::Option(inner) = self.infer.resolve(&l).strip_self().clone() {
                    let before_rhs = self.diverges;
                    let r = self.check_expr(rhs)?;
                    self.diverges = before_rhs;
                    let rr = self.infer.resolve(&r);
                    if matches!(rr.strip_self(), Ty::Option(_)) {
                        self.unify(&l, &r, &rhs.span)?;
                        self.types.record_or_default(&expr.span, false);
                        return Ok(l);
                    }
                    self.unify(&inner, &r, &rhs.span)?;
                    self.types.record_or_default(&expr.span, true);
                    return Ok(*inner);
                }
                let before_rhs = self.diverges;
                let r = self.check_expr(rhs)?;
                self.diverges = before_rhs;
                return self.binary(&l, &r, BinaryOp::Or, &expr.span);
            }
            _ => {}
        }
        match &expr.kind {
            ExprKind::IfLet { .. }
            | ExprKind::WhileLet { .. }
            | ExprKind::LoopElse { .. }
            | ExprKind::Walrus { .. }
            | ExprKind::CompareChain { .. }
            | ExprKind::StepSlice { .. } => {
                unreachable!("surface syntax is desugared after parsing")
            }
            // Macros are expanded before type checking, so a call left here
            // names a macro this file neither defines nor imports.
            ExprKind::MacroCall(m) => Err(RavenError::ty(
                TypeError::Custom(format!(
                    "`{}!` is not a macro defined in or imported into this file",
                    m.name
                )),
                expr.span.clone(),
            )
            .with_hint(format!(
                "define `macro {0}` in this file, or import it from a local module with `from \"./module\" import {0}`",
                m.name
            ))),
            ExprKind::Int(_) => Ok(Ty::Int),
            ExprKind::Float(_) => Ok(Ty::Float),
            ExprKind::Bool(_) => Ok(Ty::Bool),
            ExprKind::Str(_) | ExprKind::BlockStr(_) => Ok(Ty::Str),
            // A `c"..."` literal is a C string: a pointer to a static
            // null-terminated byte buffer. It types as the FFI `CStr`
            // type so it can be passed where a C function expects one.
            ExprKind::CStr(_) => Ok(Ty::Ffi(FfiTy::CStr)),
            ExprKind::InterpolatedString(fragments) => self.check_interpolated_string(fragments),
            ExprKind::Char(_) => Ok(Ty::Char),
            ExprKind::SelfLower => Ok(self
                .self_ty
                .clone()
                .map(|t| Ty::SelfTy(Box::new(t)))
                .unwrap_or(Ty::Error)),
            ExprKind::SelfUpper => Ok(self
                .self_ty
                .clone()
                .map(|t| Ty::SelfTy(Box::new(t)))
                .unwrap_or(Ty::Error)),
            ExprKind::Cast { .. } | ExprKind::Comprehension { .. } => {
                unreachable!("surface syntax is desugared after parsing")
            }
            ExprKind::Paren(inner) => {
                self.expect = self.cur_hint.take();
                self.check_expr(inner)
            }
            ExprKind::NamedArg { value, .. } => self.check_expr(value),
            ExprKind::Ident { name, generics } => self.check_ident(name, generics, &expr.span),
            ExprKind::Array(items) => self.check_array(items, &expr.span),
            ExprKind::SetLit(items) => self.check_set_lit(items, &expr.span),
            ExprKind::MapLit(pairs) => self.check_map_lit(pairs, &expr.span),
            ExprKind::Tuple(_) => Err(RavenError::ty(
                TypeError::Custom("tuple expressions are not yet supported".into()),
                expr.span.clone(),
            )),
            ExprKind::Block(b) => self.check_block(b),
            ExprKind::Unary { op, operand } => self.check_unary(*op, operand, &expr.span),
            ExprKind::Binary { op, lhs, rhs } => {
                let l = self.check_expr(lhs)?;
                if let Some(name) = op.method_name() {
                    let lr = self.infer.resolve(&l);
                    let ord_param = match lr.strip_self() {
                        Ty::Param(p) => self
                            .param_bounds
                            .get(p)
                            .is_some_and(|b| b.iter().any(|(t, _)| t == "Ord")),
                        _ => false,
                    };
                    if operator_overloadable(lr.strip_self(), *op)
                        && (ord_param || self.type_has_method(lr.strip_self(), name))
                    {
                        let t = self.check_method_call(
                            lhs,
                            name,
                            &[],
                            std::slice::from_ref(&**rhs),
                            &expr.span,
                        )?;
                        self.types.record_operator(&expr.span);
                        return Ok(t);
                    }
                }
                let before_rhs = self.diverges;
                let r = self.check_expr(rhs)?;
                if matches!(op, BinaryOp::And | BinaryOp::Or) {
                    self.diverges = before_rhs;
                }
                // `3 * m` calls `m.rmul(3)` when the left operand has no `mul`.
                if let Some(name) = op.method_name().filter(|n| !matches!(*n, "lt" | "le" | "gt" | "ge")) {
                    let rr = self.infer.resolve(&r);
                    let reflected = format!("r{name}");
                    if matches!(rr.strip_self(), Ty::Struct { .. } | Ty::Enum { .. })
                        && self.type_has_method(rr.strip_self(), &reflected)
                    {
                        let t = self.check_method_call(
                            rhs,
                            &reflected,
                            &[],
                            std::slice::from_ref(&**lhs),
                            &expr.span,
                        )?;
                        self.types.members.insert(
                            UseKey::from_span(&expr.span),
                            super::Member::Reflected(reflected),
                        );
                        return Ok(t);
                    }
                }
                // Resolve both operands through the inference table so
                // arithmetic on `?N` after a generic call sees the
                // solved type when one is available.
                self.binary(&l, &r, *op, &expr.span)
            }
            ExprKind::Range { start, end, .. } => {
                let s = self.check_expr(start)?;
                let e = self.check_expr(end)?;
                // A bound from a generic call (`d.get(k).unwrap_or(0)`) can
                // still be an inference variable here; a range fixes it to int.
                let mut bounds = Vec::new();
                for (t, at) in [(&s, &start.span), (&e, &end.span)] {
                    let r = self.infer.resolve(t);
                    if let Ty::Var(_) = r {
                        self.unify_recover(&Ty::Int, &r, at);
                    }
                    bounds.push(self.infer.resolve(&r));
                }
                let (s, e) = (bounds[0].clone(), bounds[1].clone());
                if !assignable(&Ty::Int, &s) || !assignable(&Ty::Int, &e) {
                    return Err(RavenError::ty(
                        TypeError::Custom("range bounds must be `int`".into()),
                        expr.span.clone(),
                    ));
                }
                Ok(Ty::List(Box::new(Ty::Int)))
            }
            ExprKind::Call { callee, args } => self.check_call(callee, args, &expr.span),
            ExprKind::MethodChoice {
                receiver,
                name,
                generics,
                args,
                choices,
                positional,
            } => {
                let t = self.check_method_choice(
                    receiver,
                    name,
                    generics,
                    args,
                    choices,
                    *positional,
                    &expr.span,
                )?;
                if name == "to_string" && args.is_empty() {
                    self.warn_int_div_as_text(receiver);
                }
                Ok(t)
            }
            ExprKind::MethodCall {
                receiver,
                name,
                generics,
                args,
            } => {
                let t = self.check_method_call(receiver, name, generics, args, &expr.span)?;
                if name == "to_string" && args.is_empty() {
                    self.warn_int_div_as_text(receiver);
                }
                Ok(t)
            }
            ExprKind::Field { receiver, name } => self.check_field(receiver, name, &expr.span),
            ExprKind::Index { receiver, index } => self.check_index(receiver, index, &expr.span),
            ExprKind::Try(inner) => {
                let inner_ty = self.check_expr(inner)?;
                let resolved = self.infer.resolve(&inner_ty);
                match resolved {
                    Ty::Result(t, e) => {
                        // `?` propagates `Err(e)` to the caller, so the function
                        // must return a Result whose error type accepts `e`.
                        match self.infer.resolve(&self.return_ty) {
                            Ty::Result(_, ret_e) => {
                                self.unify(&ret_e, &e, &expr.span)?;
                            }
                            // A lambda whose return type is still being
                            // inferred: `?` makes it return a Result.
                            Ty::Var(_) => {
                                let ok = Ty::Var(self.infer.fresh(expr.span.clone()));
                                let want = Ty::Result(Box::new(ok), e.clone());
                                self.unify(&self.return_ty.clone(), &want, &expr.span)?;
                            }
                            Ty::Error => {}
                            Ty::Unit
                                if self.in_main
                                    && (matches!(self.infer.resolve(&e), Ty::Str)
                                        || self.type_has_method(
                                            &self.infer.resolve(&e),
                                            "to_string",
                                        )) =>
                            {
                                self.types.record_try_panic(&expr.span);
                            }
                            other => {
                                return Err(RavenError::ty(
                                    TypeError::Custom(format!(
                                        "`?` on a Result propagates an error, but the \
                                         enclosing function returns `{}`, not a Result",
                                        other
                                    )),
                                    expr.span.clone(),
                                ));
                            }
                        }
                        Ok(*t)
                    }
                    Ty::Option(t) => {
                        // `?` on an Option propagates `None`, so the function
                        // must return an Option.
                        match self.infer.resolve(&self.return_ty) {
                            Ty::Option(_) | Ty::Error => {}
                            Ty::Var(_) => {
                                let inner = Ty::Var(self.infer.fresh(expr.span.clone()));
                                let want = Ty::Option(Box::new(inner));
                                self.unify(&self.return_ty.clone(), &want, &expr.span)?;
                            }
                            Ty::Unit if self.in_main => {
                                self.types.record_try_panic(&expr.span);
                            }
                            other => {
                                return Err(RavenError::ty(
                                    TypeError::Custom(format!(
                                        "`?` on an Option propagates `None`, but the \
                                         enclosing function returns `{}`, not an Option",
                                        other
                                    )),
                                    expr.span.clone(),
                                ));
                            }
                        }
                        Ok(*t)
                    }
                    Ty::Error => Ok(Ty::Error),
                    other => Err(RavenError::ty(
                        TypeError::Custom(format!(
                            "`?` operator requires Result or Option, got `{}`",
                            other
                        )),
                        expr.span.clone(),
                    )),
                }
            }
            ExprKind::If {
                cond,
                then_branch,
                else_branch,
            } => self.check_if(cond, then_branch, else_branch.as_deref(), &expr.span),
            ExprKind::Match { scrutinee, arms } => self.check_match(scrutinee, arms, &expr.span),
            ExprKind::Loop(b) => {
                let outer = self.diverges;
                self.loop_kinds.push(true);
                self.loop_breaks.push((false, None));
                let r = self.check_block(b);
                self.loop_kinds.pop();
                let (broke, value) = self.loop_breaks.pop().unwrap_or((false, None));
                r?;
                if broke {
                    self.diverges = outer;
                    Ok(value.unwrap_or(Ty::Unit))
                } else {
                    self.diverges = true;
                    Ok(self.never_ty(&expr.span))
                }
            }
            ExprKind::While { cond, body } => {
                let outer = self.diverges;
                self.check_cond(cond)?;
                self.loop_kinds.push(false);
                self.loop_breaks.push((false, None));
                let r = self.check_block(body);
                self.loop_kinds.pop();
                let (broke, _) = self.loop_breaks.pop().unwrap_or((false, None));
                r?;
                if !broke && matches!(cond.kind, ExprKind::Bool(true)) {
                    self.diverges = true;
                    Ok(self.never_ty(&expr.span))
                } else {
                    self.diverges = outer;
                    Ok(Ty::Unit)
                }
            }
            ExprKind::For {
                pattern: pat,
                iter,
                body,
            } => {
                let iter_ty = match &iter.kind {
                    ExprKind::MethodCall {
                        receiver,
                        name,
                        args,
                        ..
                    } if name == "__for_iter" && args.is_empty() => {
                        let rt = self.check_receiver(receiver)?;
                        let r = self.infer.resolve(&rt);
                        if matches!(r.strip_self(), Ty::Struct { name, .. } if name == "Map")
                            && unpacks_pair(pat)
                        {
                            return Err(RavenError::ty(
                                TypeError::Custom(
                                    "iterating a dict yields its keys; write `for k, v in d.items()` for the pairs"
                                        .into(),
                                ),
                                pat.span.clone(),
                            ));
                        }
                        let direct =
                            matches!(r.strip_self(), Ty::List(_) | Ty::Param(_) | Ty::Error)
                                || self.iterator_elem_ty(r.strip_self(), &iter.span).is_some();
                        let t = if direct {
                            r
                        } else {
                            let t =
                                self.check_method_call(receiver, "iter", &[], &[], &iter.span)?;
                            self.types.record_for_iter(&iter.span);
                            self.infer.resolve(&t)
                        };
                        self.record(&iter.span, t.clone());
                        t
                    }
                    _ => self.check_expr(iter)?,
                };
                let resolved = self.infer.resolve(&iter_ty);
                let elem = match resolved.strip_self() {
                    Ty::List(t) => *t.clone(),
                    Ty::Error => Ty::Error,
                    // A generic parameter `S` bounded by `Iterator<T>`
                    // iterates at its bound's element type `T`. The loop is
                    // monomorphized once `S` is known at each call site.
                    Ty::Param(p) => match self.param_iterator_elem_ty(p) {
                        Some(t) => t,
                        None => {
                            return Err(RavenError::ty(
                                TypeError::Custom(format!(
                                    "cannot iterate over `{}`; add an `Iterator[T]` bound to it",
                                    p.name
                                )),
                                iter.span.clone(),
                            ));
                        }
                    },
                    other => {
                        // Any value whose type implements `Iterator<T>`
                        // (resolved by finding a `next` method returning
                        // `Option<T>`) can drive a `for` loop. The HIR
                        // desugars this to a `loop` that calls `next`.
                        match self.iterator_elem_ty(other, &iter.span) {
                            Some(t) => t,
                            None => {
                                return Err(RavenError::ty(
                                    TypeError::Custom(format!(
                                        "cannot iterate over `{}`; expected a `list[T]` or a type implementing `Iterator[T]`",
                                        other
                                    )),
                                    iter.span.clone(),
                                ));
                            }
                        }
                    }
                };
                let elem = self.infer.resolve(&elem);
                // Record the resolved element type at the pattern span so
                // HIR lowering can type the loop binding without redoing
                // method resolution (used by the iterator-driven path).
                self.record(&pat.span, elem.clone());
                pattern::bind(pat, &elem, self.env, &mut self.locals)?;
                let outer = self.diverges;
                self.loop_kinds.push(false);
                self.loop_breaks.push((false, None));
                let r = self.check_block(body);
                self.loop_kinds.pop();
                self.loop_breaks.pop();
                self.diverges = outer;
                r?;
                Ok(Ty::Unit)
            }
            ExprKind::Lambda {
                params,
                ret,
                body,
                params_inferred,
            } => self.check_lambda(params, ret.as_ref(), body, *params_inferred, &expr.span),
            ExprKind::StructLit {
                name,
                fields,
                generics,
            } => self.check_struct_lit(name, generics, fields, &expr.span),
        }
    }

    fn check_ident(
        &mut self,
        name: &str,
        generics: &[crate::ast::Type],
        span: &Span,
    ) -> Result<Ty, RavenError> {
        // A bare `None` carries an unknown element type. Use a fresh
        // inference variable so it unifies with whatever concrete
        // `Option<T>` the surrounding context fixes (for example the other
        // arm of a `match`). Typing it as `Option<Error>` would swallow the
        // unification and leave the element type unresolved. `Some`, `Ok`,
        // and `Err` reach the checker as calls, so `None` is the only bare
        // constructor identifier handled here. This is checked before the
        // binding lookup because `None` is a built-in constructor with no
        // user declaration to bind to.
        if name == "None" {
            let v = self.infer.fresh(span.clone());
            return Ok(Ty::Option(Box::new(Ty::Var(v))));
        }
        let binding = self.resolved.binding(span);
        // `Some`, `Ok` and `Err` used as values (`xs.map(Some)`) are
        // functions; HIR lowering wraps the constructor in a lambda.
        if binding.is_none() && matches!(name, "Some" | "Ok" | "Err") {
            let a = Ty::Var(self.infer.fresh(span.clone()));
            let ret = match name {
                "Some" => Ty::Option(Box::new(a.clone())),
                "Ok" => {
                    let e = Ty::Var(self.infer.fresh(span.clone()));
                    Ty::Result(Box::new(a.clone()), Box::new(e))
                }
                _ => {
                    let t = Ty::Var(self.infer.fresh(span.clone()));
                    Ty::Result(Box::new(t), Box::new(a.clone()))
                }
            };
            return Ok(Ty::Function {
                params: vec![a],
                ret: Box::new(ret),
            });
        }
        if let Some(binding) = binding {
            // Resolve any explicit type arguments first. We pass them
            // through to the instantiation step below.
            let mut explicit_args = Vec::with_capacity(generics.len());
            for g in generics {
                explicit_args.push(self.resolve_ast_ty(g)?);
            }
            // Record the resolved explicit type arguments at the use site so
            // MIR can bind a callee's generic parameters that the value
            // arguments do not pin down (a `f<T>()` with no argument carrying
            // `T`). Resolved here under the enclosing generic scope, so a
            // `T` argument stays a `Ty::Param` and grounds per monomorphization.
            if !explicit_args.is_empty() {
                self.record_type_args(span, explicit_args.clone());
            }
            self.type_of_binding(&binding, span, &explicit_args)
        } else {
            Err(RavenError::ty(
                TypeError::Custom(format!("identifier `{}` has no type binding", name)),
                span.clone(),
            ))
        }
    }

    fn type_of_binding(
        &mut self,
        binding: &Binding,
        span: &Span,
        explicit_args: &[Ty],
    ) -> Result<Ty, RavenError> {
        match binding {
            Binding::Function(id) => {
                let sig = self
                    .env
                    .functions
                    .get(id)
                    .cloned()
                    .ok_or_else(|| ty_custom("function signature missing", span))?;
                let (params, ret) = if sig.generics.is_empty() {
                    if !explicit_args.is_empty() {
                        return Err(RavenError::ty(
                            TypeError::GenericArityMismatch {
                                decl: sig.name.clone(),
                                expected: 0,
                                actual: explicit_args.len(),
                            },
                            span.clone(),
                        ));
                    }
                    (sig.params.clone(), sig.ret.clone())
                } else {
                    self.instantiate_fn(&sig, span, explicit_args)?
                };
                Ok(Ty::Function {
                    params,
                    ret: Box::new(ret),
                })
            }
            Binding::Extern {
                decl_id,
                item_index,
            } => {
                let sig = self
                    .env
                    .externs
                    .get(&(*decl_id, *item_index))
                    .ok_or_else(|| ty_custom("extern signature missing", span))?;
                Ok(Ty::Function {
                    params: sig.params.clone(),
                    ret: Box::new(sig.ret.clone()),
                })
            }
            Binding::Const(id) => Ok(self.env.consts.get(id).cloned().unwrap_or(Ty::Error)),
            Binding::Static(id) => Ok(self
                .script_vars
                .get(id)
                .or_else(|| self.env.statics.get(id))
                .cloned()
                .unwrap_or(Ty::Error)),
            Binding::Param(sp) => Ok(self
                .locals
                .get(&BindingKey::param(sp))
                .cloned()
                .unwrap_or(Ty::Error)),
            Binding::Local(sp) => Ok(self
                .locals
                .get(&BindingKey::local(sp))
                .cloned()
                .unwrap_or(Ty::Error)),
            Binding::PatternBinding(sp) => Ok(self
                .locals
                .get(&BindingKey::pattern(sp))
                .cloned()
                .unwrap_or(Ty::Error)),
            Binding::SelfValue => Ok(self
                .self_ty
                .clone()
                .map(|t| Ty::SelfTy(Box::new(t)))
                .unwrap_or(Ty::Error)),
            Binding::SelfType => Ok(self
                .self_ty
                .clone()
                .map(|t| Ty::SelfTy(Box::new(t)))
                .unwrap_or(Ty::Error)),
            Binding::Enum(id) => {
                let e = self
                    .env
                    .enums
                    .get(id)
                    .cloned()
                    .ok_or_else(|| ty_custom("enum signature missing", span))?;
                let args = self.instantiate_type_args(&e.generics, explicit_args, span, &e.name)?;
                Ok(Ty::Enum {
                    id: *id,
                    name: e.name.clone(),
                    args,
                })
            }
            Binding::Struct(id) => {
                let s = self
                    .env
                    .structs
                    .get(id)
                    .cloned()
                    .ok_or_else(|| ty_custom("struct signature missing", span))?;
                let args = self.instantiate_type_args(&s.generics, explicit_args, span, &s.name)?;
                Ok(Ty::Struct {
                    id: *id,
                    name: s.name.clone(),
                    args,
                })
            }
            Binding::Trait(_) => Err(ty_custom(
                "trait values are not first class without `dyn` (deferred to issue #66)",
                span,
            )),
            Binding::GenericParam { owner, name } => {
                // The use refers to a declared generic parameter. The
                // lexical scope built by `check_function` already keyed
                // ParamId via `resolve_ast_ty`. Reconstruct the
                // parameter id from the resolver binding here so a use
                // outside of `resolve_ast_ty` still works.
                if let Some(p) = self.generic_scope.lookup(name) {
                    return Ok(Ty::Param(p.clone()));
                }
                // Fallback: build a ParamId from the binding.
                Ok(Ty::Param(ParamId::new(owner, 0, name.clone())))
            }
            Binding::ImportedItem { .. } => Err(ty_custom(
                "this name is imported from a package that is not installed",
                span,
            )
            .with_hint(
                "add the package with `rvpm add github.com/<user>/<repo>@<version>`, then build with `rvpm build` or `rvpm run`",
            )),
            Binding::Variant { .. } | Binding::ImportAlias(_) => {
                Err(ty_custom("this name cannot be used as a value here", span))
            }
        }
    }

    /// Allocate fresh inference variables for each declared generic
    /// parameter, optionally unifying them with explicit type
    /// arguments supplied at the use site.
    fn instantiate_type_args(
        &mut self,
        generics: &[GenericParamSig],
        explicit: &[Ty],
        span: &Span,
        decl_name: &str,
    ) -> Result<Vec<Ty>, RavenError> {
        if generics.is_empty() {
            if !explicit.is_empty() {
                return Err(RavenError::ty(
                    TypeError::GenericArityMismatch {
                        decl: decl_name.to_string(),
                        expected: 0,
                        actual: explicit.len(),
                    },
                    span.clone(),
                ));
            }
            return Ok(Vec::new());
        }
        if !explicit.is_empty() && explicit.len() != generics.len() {
            return Err(RavenError::ty(
                TypeError::GenericArityMismatch {
                    decl: decl_name.to_string(),
                    expected: generics.len(),
                    actual: explicit.len(),
                },
                span.clone(),
            ));
        }
        let mut out = Vec::with_capacity(generics.len());
        for (i, p) in generics.iter().enumerate() {
            let v = self.infer.fresh(span.clone());
            for b in &p.bounds {
                self.infer.add_bound(v, b.clone(), span.clone());
            }
            let assigned = Ty::Var(v);
            if let Some(e) = explicit.get(i) {
                self.infer.unify(&assigned, e, span)?;
            }
            out.push(assigned);
        }
        Ok(out)
    }

    fn check_array(&mut self, items: &[Expr], span: &Span) -> Result<Ty, RavenError> {
        // The hint describes this literal only. Taking it here keeps it from
        // reaching an empty `[]` nested inside an element, such as a class
        // field's default inlined into `[Item(id: "a")]`.
        let hint = self.array_hint.take();
        let r = self.check_array_with(items, span, hint.clone());
        self.array_hint = hint;
        r
    }

    fn check_array_with(
        &mut self,
        items: &[Expr],
        span: &Span,
        hint: Option<Ty>,
    ) -> Result<Ty, RavenError> {
        if items.is_empty() {
            // An empty `[]` has no element to infer from. Adopt the
            // element type hint from the enclosing `let` binding's
            // declared `List<T>` type when one is present.
            if let Some(elem) = hint {
                return Ok(Ty::List(Box::new(elem)));
            }
            let v = self.infer.fresh(span.clone());
            return Ok(Ty::List(Box::new(Ty::Var(v))));
        }
        // Elements of a list of trait objects each convert on their own, so
        // `[Circle(1.0), Rect(2.0, 3.0)]` fits `list[Shape]`.
        if let Some(hint @ Ty::Dyn { .. }) = hint {
            for it in items {
                let t = self.check_expr(it)?;
                self.unify(&hint, &t, &it.span)?;
            }
            return Ok(Ty::List(Box::new(hint)));
        }
        if let Some(hint @ Ty::Struct { .. }) = &hint {
            if let Ty::Struct { id, .. } = hint {
                if self.env.is_subclassed(*id) {
                    for it in items {
                        let t = self.check_expr(it)?;
                        self.unify(hint, &t, &it.span)?;
                    }
                    return Ok(Ty::List(Box::new(hint.clone())));
                }
            }
        }
        let mut first = self.check_expr(&items[0])?;
        for it in &items[1..] {
            let t = self.check_expr(it)?;
            // Classes with a common base make a list of that base.
            if let Some(c) = self.class_join(&first, &t) {
                first = c;
                continue;
            }
            self.unify(&first, &t, &it.span)?;
        }
        Ok(Ty::List(Box::new(first)))
    }

    /// Find a struct declaration by its source name and build a fresh
    /// instantiation `Ty::Struct` whose type arguments are inference
    /// variables carrying the declaration's trait bounds. Used by the set
    /// and map literals, which name the bundled `Set` and `Map` types. A
    /// missing declaration means the collections module is not in scope.
    fn instantiate_named_struct(
        &mut self,
        name: &str,
        span: &Span,
    ) -> Result<(crate::resolve::DeclId, Vec<Ty>), RavenError> {
        let found = self
            .env
            .structs
            .iter()
            .find(|(_, s)| s.name == name)
            .map(|(id, s)| (*id, s.generics.clone()));
        let Some((id, generics)) = found else {
            return Err(RavenError::ty(
                TypeError::Custom(format!(
                    "`{}` literal requires the collections module; add `import std.collections`",
                    name
                )),
                span.clone(),
            ));
        };
        let args = self.instantiate_type_args(&generics, &[], span, name)?;
        Ok((id, args))
    }

    /// Check a set literal `{e1, e2, ...}`. The result is `Set<T>` where
    /// `T` unifies with every element type. The `Eq` bound on `Set`'s type
    /// parameter rides along on the fresh argument variable.
    fn check_set_lit(&mut self, items: &[Expr], span: &Span) -> Result<Ty, RavenError> {
        let (id, args) = self.instantiate_named_struct("Set", span)?;
        let elem = args.first().cloned().unwrap_or(Ty::Error);
        for it in items {
            let t = self.check_expr(it)?;
            self.unify(&elem, &t, &it.span)?;
        }
        Ok(Ty::Struct {
            id,
            name: "Set".to_string(),
            args,
        })
    }

    /// Check a dict literal `{k1: v1, ...}` (and the empty `{}`). The
    /// result is `dict[K, V]` where `K` unifies with every key type and `V`
    /// with every value type. The `Eq` bound on `Map`'s key parameter
    /// rides along on the fresh key argument variable.
    fn check_map_lit(&mut self, pairs: &[(Expr, Expr)], span: &Span) -> Result<Ty, RavenError> {
        let hint = self.cur_hint.take();
        let (id, args) = self.instantiate_named_struct("Map", span)?;
        if let Some(h) = hint {
            let lit = Ty::Struct {
                id,
                name: "Map".to_string(),
                args: args.clone(),
            };
            let _ = self.infer.unify(&h, &lit, span);
        }
        let key_ty = args.first().cloned().unwrap_or(Ty::Error);
        let val_ty = args.get(1).cloned().unwrap_or(Ty::Error);
        for (k, v) in pairs {
            let kt = self.check_arg(k, &key_ty)?;
            self.unify(&key_ty, &kt, &k.span)?;
            let vt = self.check_arg(v, &val_ty)?;
            self.unify(&val_ty, &vt, &v.span)?;
        }
        Ok(Ty::Struct {
            id,
            name: "Map".to_string(),
            args,
        })
    }

    fn check_unary(&mut self, op: UnaryOp, operand: &Expr, span: &Span) -> Result<Ty, RavenError> {
        let t = self.check_expr(operand)?;
        let t = self.infer.resolve(&t);
        let method = if op == UnaryOp::BitNot {
            "bitnot"
        } else {
            "neg"
        };
        if matches!(op, UnaryOp::Neg | UnaryOp::BitNot)
            && matches!(t.strip_self(), Ty::Struct { .. } | Ty::Enum { .. })
            && self.type_has_method(t.strip_self(), method)
        {
            let r = self.check_method_call(operand, method, &[], &[], span)?;
            self.types.record_operator(span);
            return Ok(r);
        }
        match op {
            UnaryOp::Neg => match t.strip_self() {
                Ty::Int => Ok(Ty::Int),
                Ty::Float => Ok(Ty::Float),
                Ty::Error => Ok(Ty::Error),
                other => Err(RavenError::ty(
                    TypeError::TypeMismatch {
                        expected: "int or float".into(),
                        actual: format!("{}", other),
                    },
                    operand.span.clone(),
                )),
            },
            UnaryOp::Not => {
                self.unify(&Ty::Bool, &t, &operand.span)?;
                Ok(Ty::Bool)
            }
            UnaryOp::BitNot => match t.strip_self() {
                Ty::Int => Ok(Ty::Int),
                Ty::Error => Ok(Ty::Error),
                other => Err(RavenError::ty(
                    TypeError::TypeMismatch {
                        expected: "int, or a class with `bitnot`".into(),
                        actual: format!("{}", other),
                    },
                    operand.span.clone(),
                )),
            },
            // Raven has no reference or pointer type, so there is nothing for an
            // address-of to produce. Accepting it silently (returning the operand
            // unchanged) made `&x` a misleading no-op, so reject it instead.
            UnaryOp::Ref => Err(RavenError::ty(
                TypeError::Custom(
                    "unary `&` (address-of) is not supported: Raven has no reference \
                     or pointer type for it to produce"
                        .into(),
                ),
                operand.span.clone(),
            )),
        }
    }

    fn check_call(&mut self, callee: &Expr, args: &[Expr], span: &Span) -> Result<Ty, RavenError> {
        let hint = self.cur_hint.take();
        // Special case: enum variant construction via a bare ident
        // resolved to an `Enum` binding plus a chained `.variant`
        // method shape would need path parsing. For our scope, the
        // only call form we recognize for variants is `Some(x)`,
        // `Ok(x)`, `Err(x)` which arrive as `Call { callee: Ident, .. }`
        // without a resolver binding.
        if let ExprKind::Ident { name, generics } = &callee.kind {
            if self.resolved.binding(&callee.span).is_none() {
                self.cur_hint = hint;
                return self.check_builtin_constructor_call(
                    name,
                    generics,
                    &callee.span,
                    args,
                    span,
                );
            }
        }

        let callee_ty = self.check_receiver(callee)?;
        let callee_ty = self.infer.resolve(&callee_ty);
        // `obj(args)` on a class with a `call` method.
        if matches!(callee_ty.strip_self(), Ty::Struct { .. })
            && self.type_has_method(callee_ty.strip_self(), "call")
        {
            let t = self.check_method_call(callee, "call", &[], args, span)?;
            self.types
                .members
                .insert(UseKey::from_span(span), super::Member::CallOp);
            return Ok(t);
        }
        let (params, ret) = match callee_ty.strip_self() {
            Ty::Function { params, ret } => (params.clone(), *ret.clone()),
            Ty::Error => (vec![], Ty::Error),
            other => {
                return Err(RavenError::ty(
                    TypeError::NotCallable(format!("{}", other)),
                    callee.span.clone(),
                ));
            }
        };
        // A generic result such as a tuple `(dyn Shape, int)`: bind its
        // type variables from the expected type first, so each argument
        // converts to `dyn Trait` where the parameter calls for it.
        if let Some(h) = hint {
            if self.infer.resolve(&ret).has_var() {
                let _ = self.infer.unify(&h, &ret, span);
            }
        }
        // A variadic `extern` C function accepts extra C-FFI arguments after
        // its fixed parameters; look the flag up from the callee's signature.
        let extern_variadic = match self.resolved.binding(&callee.span) {
            Some(Binding::Extern {
                decl_id,
                item_index,
            }) => self
                .env
                .externs
                .get(&(decl_id, item_index))
                .is_some_and(|s| s.variadic),
            _ => false,
        };
        let arity_ok = if extern_variadic {
            args.len() >= params.len()
        } else {
            args.len() == params.len()
        };
        if !arity_ok {
            return Err(RavenError::ty(
                TypeError::WrongArity {
                    func: describe_callee(callee),
                    expected: params.len(),
                    actual: args.len(),
                },
                span.clone(),
            ));
        }
        // The arguments beyond the fixed parameters of a variadic C function
        // must each be a C-FFI integer or pointer type. Floats are rejected:
        // the back end cannot set the System V `al` register or apply the
        // Windows x64 float-shadow rule, so a float vararg would miscompile.
        for arg in args.iter().skip(params.len()) {
            let a = self.check_expr(arg)?;
            let ra = self.infer.resolve(&a);
            if !is_variadic_ffi_arg(ra.strip_self()) {
                return Err(ty_custom(
                    &format!(
                        "a variadic C argument must be a C-FFI integer or pointer type (CInt, CLong, CSize, CStr, CPtr[T]) or a native int; got `{ra}`. float varargs are not supported (wrap the call in a C shim)"
                    ),
                    &arg.span,
                ));
            }
        }
        // Whether this call targets a foreign C function; only then is a
        // struct argument marshaled by value and required to be `@repr(C)`.
        let callee_is_extern = matches!(
            self.resolved.binding(&callee.span),
            Some(Binding::Extern { .. })
        );
        self.check_fixed_args(&params, args, callee_is_extern)?;
        if self.calls_generator(callee) {
            self.types.record_generator_call(span);
        }
        Ok(ret)
    }

    /// Whether `callee` names a function with `yield`. A function that only
    /// returns a generator may hand out one its caller also holds.
    fn calls_generator(&self, callee: &Expr) -> bool {
        let callee = match &callee.kind {
            // A nested function kept in a cell.
            ExprKind::Field { receiver, name } if name == "value" => receiver,
            _ => callee,
        };
        match self.resolved.binding(&callee.span) {
            Some(Binding::Function(id)) => self
                .env
                .functions
                .get(&id)
                .is_some_and(|f| is_generator_ty(&f.ret)),
            Some(Binding::Local(at)) => self.generator_locals.contains(&BindingKey::local(&at)),
            _ => false,
        }
    }

    /// Check call arguments against fixed parameters. A call to a C function
    /// accepts native ints and floats for C number types, functions for
    /// `CFnPtr`, and only `@repr(C)` structs.
    fn check_fixed_args(
        &mut self,
        params: &[Ty],
        args: &[Expr],
        callee_is_extern: bool,
    ) -> Result<(), RavenError> {
        for (param_ty, arg) in params.iter().zip(args.iter()) {
            let a = self.check_arg(arg, param_ty)?;
            // An integer C FFI parameter (`CInt`, `CLong`, `CSize`)
            // accepts a native `Int`, so an integer literal or expression
            // can be passed to a C function (for example `abs(-7)`). The
            // back end converts the i64 to the parameter's machine width
            // at the call. A `c"..."` literal is already typed `CStr`, so
            // it unifies directly with a `CStr` parameter. Any other
            // mismatch falls through to the normal unify diagnostic.
            let resolved_param = self.infer.resolve(param_ty);
            let resolved_arg = self.infer.resolve(&a);
            if is_int_ffi(resolved_param.strip_self())
                && matches!(resolved_arg.strip_self(), Ty::Int)
            {
                continue;
            }
            // A `CDouble` parameter is C `double` (f64), the same
            // representation a Raven `Float` uses, so a `Float` argument
            // passes directly with no conversion at the call. A `CFloat`
            // parameter is C `float` (f32); a `Float` argument is accepted
            // and the back end narrows it to f32 at the call boundary.
            if matches!(
                resolved_param.strip_self(),
                Ty::Ffi(FfiTy::CDouble) | Ty::Ffi(FfiTy::CFloat)
            ) && matches!(resolved_arg.strip_self(), Ty::Float)
            {
                continue;
            }
            // A `CFnPtr` parameter accepts a non-capturing top-level Raven
            // function whose parameters and return are all C-FFI types. The
            // function is passed as its C-ABI address; the signature match
            // is the programmer's responsibility, like C. A captured local
            // (a closure value) or a function with a non-FFI signature is
            // rejected. See `docs/specs/std-ffi.md`.
            if matches!(resolved_param.strip_self(), Ty::Ffi(FfiTy::CFnPtr)) {
                self.check_callback_arg(arg, resolved_arg.strip_self())?;
                continue;
            }
            // A closure value passed where a `CPtr` is expected is the
            // `userdata` pointer for a trampoline callback: the closure object
            // pointer is handed to C, which threads it back to the trampoline.
            if matches!(resolved_param.strip_self(), Ty::Ffi(FfiTy::CPtr(_)))
                && matches!(resolved_arg.strip_self(), Ty::Function { .. })
            {
                self.types.record_closure_userdata(&arg.span);
                continue;
            }
            // A struct argument may cross a C call only when it is a
            // `@repr(C)` struct: the back end marshals its fields by value
            // per the platform ABI. A plain heap struct (a GC pointer) is
            // rejected so it is never handed to C as if it had C layout.
            if let Ty::Struct { id, name, .. } = resolved_param.strip_self() {
                let is_repr_c = self.env.structs.get(id).is_some_and(|s| s.repr_c);
                if callee_is_extern && !is_repr_c {
                    return Err(ty_custom(
                        &format!(
                            "class `{name}` is passed to a C function but is not `@repr(C)`; mark it `@repr(C)` to cross the FFI by value"
                        ),
                        &arg.span,
                    ));
                }
            }
            self.unify(param_ty, &a, &arg.span)?;
        }
        Ok(())
    }

    /// Validate an argument passed where a `CFnPtr` is expected. The
    /// argument must be a bare name of a non-capturing top-level function
    /// (a resolver `Function` binding) whose parameters and return are all
    /// C-FFI scalar or pointer types, so the C ABI of the resulting
    /// function pointer is well defined. A closure value (a captured local
    /// of function type) or a function with a non-FFI signature is
    /// rejected. Capturing closures as callbacks are a follow-up.
    fn check_callback_arg(&mut self, arg: &Expr, arg_ty: &Ty) -> Result<(), RavenError> {
        let (params, ret) = match arg_ty {
            Ty::Function { params, ret } => (params, ret.as_ref()),
            other => {
                return Err(ty_custom(
                    &format!(
                        "a `CFnPtr` argument must be a top-level function, got `{}`",
                        other
                    ),
                    &arg.span,
                ));
            }
        };
        // Every callback parameter and the return must be a C-FFI type, so
        // the resulting function pointer has a well-defined C ABI.
        for p in params {
            let rp = self.infer.resolve(p);
            if !is_ffi_abi_ty(rp.strip_self()) {
                return Err(ty_custom(
                    &format!(
                        "a `CFnPtr` callback parameter must be a C-FFI type (CInt, CLong, CSize, CFloat, CDouble, CStr, CPtr[T]), got `{}`",
                        rp
                    ),
                    &arg.span,
                ));
            }
        }
        let rr = self.infer.resolve(ret);
        if !matches!(rr.strip_self(), Ty::Unit) && !is_ffi_abi_ty(rr.strip_self()) {
            return Err(ty_custom(
                &format!(
                    "a `CFnPtr` callback return must be a C-FFI type or Unit, got `{}`",
                    rr
                ),
                &arg.span,
            ));
        }
        // A bare name of a top-level function lowers to its raw C address,
        // callable by C directly. Any other function-typed value (a lambda or
        // a captured closure) lowers to a generated trampoline whose last
        // argument is a `userdata` pointer C threads back to it; the closure
        // itself must be passed to the C function's `userdata` slot (a
        // `CPtr<Unit>` parameter). See `docs/specs/std-ffi.md`.
        let is_top_level_fn = matches!(&arg.kind, ExprKind::Ident { .. })
            && matches!(self.resolved.binding(&arg.span), Some(Binding::Function(_)));
        if is_top_level_fn {
            self.types.record_callback_fn(&arg.span);
        } else {
            self.types.record_closure_callback(&arg.span);
        }
        Ok(())
    }

    fn check_builtin_constructor_call(
        &mut self,
        name: &str,
        generics: &[crate::ast::Type],
        callee_span: &Span,
        args: &[Expr],
        span: &Span,
    ) -> Result<Ty, RavenError> {
        let hint = self.cur_hint.take().map(|h| h.strip_self().clone());
        match name {
            "type_name"
            | "field_names"
            | "field_types"
            | "variant_names"
            | "variant_field_types" => {
                self.check_reflection_builtin(name, generics, callee_span, args, span)
            }
            "__ptr_alloc" | "__ptr_free" | "__ptr_load" | "__ptr_store" | "__ptr_offset"
            | "__ptr_is_null" | "__ptr_null" | "__ptr_keep" | "__ptr_release" => {
                self.check_ptr_builtin(name, generics, callee_span, args, span)
            }
            "to_any" | "cast" | "type_name_of" | "field_names_of" | "get_field" | "set_field"
            | "isinstance" | "__downcast" => {
                self.check_runtime_reflection_builtin(name, generics, callee_span, args, span)
            }
            "Some" => {
                if args.len() != 1 {
                    return Err(RavenError::ty(
                        TypeError::WrongArity {
                            func: "Some".into(),
                            expected: 1,
                            actual: args.len(),
                        },
                        span.clone(),
                    ));
                }
                if let Some(Ty::Option(want)) = hint {
                    let a = self.check_arg(&args[0], &want)?;
                    self.unify(&want, &a, &args[0].span)?;
                    return Ok(Ty::Option(want));
                }
                let inner = self.check_expr(&args[0])?;
                Ok(Ty::Option(Box::new(inner)))
            }
            "Ok" => {
                if args.len() != 1 {
                    return Err(RavenError::ty(
                        TypeError::WrongArity {
                            func: "Ok".into(),
                            expected: 1,
                            actual: args.len(),
                        },
                        span.clone(),
                    ));
                }
                if let Some(Ty::Result(want, e)) = hint {
                    let a = self.check_arg(&args[0], &want)?;
                    self.unify(&want, &a, &args[0].span)?;
                    return Ok(Ty::Result(want, e));
                }
                let t = self.check_expr(&args[0])?;
                let e = Ty::Var(self.infer.fresh(span.clone()));
                Ok(Ty::Result(Box::new(t), Box::new(e)))
            }
            "Err" => {
                if args.len() != 1 {
                    return Err(RavenError::ty(
                        TypeError::WrongArity {
                            func: "Err".into(),
                            expected: 1,
                            actual: args.len(),
                        },
                        span.clone(),
                    ));
                }
                if let Some(Ty::Result(t, want)) = hint {
                    let a = self.check_arg(&args[0], &want)?;
                    self.unify(&want, &a, &args[0].span)?;
                    return Ok(Ty::Result(t, want));
                }
                let e = self.check_expr(&args[0])?;
                let t = Ty::Var(self.infer.fresh(span.clone()));
                Ok(Ty::Result(Box::new(t), Box::new(e)))
            }
            "print" => {
                // The built-in `print` accepts any value whose type
                // implements `ToString`. A `String` is written directly
                // (the allocation-free literal fast path stays available);
                // any other `ToString` value is rendered through its
                // `to_string` method, inserted during HIR lowering. The
                // codegen back end recognizes the mangled `print` name and
                // emits the runtime's `raven_println_str` ABI call on the
                // resulting String.
                if args.len() != 1 {
                    return Err(RavenError::ty(
                        TypeError::WrongArity {
                            func: "print".into(),
                            expected: 1,
                            actual: args.len(),
                        },
                        span.clone(),
                    ));
                }
                let arg_ty = self.check_expr(&args[0])?;
                self.require_to_string(&arg_ty, &args[0].span)?;
                self.warn_int_div_as_text(&args[0]);
                Ok(Ty::Unit)
            }
            // Internal stdlib I/O intrinsics. The bundled `std/io` source
            // calls these to reach the runtime's byte-level output and
            // input symbols; the codegen back end recognizes the mangled
            // names and emits the matching runtime calls. They are not a
            // user-facing surface (the leading `__` marks them internal).
            "__io_print_str" | "__io_println_str" => {
                if args.len() != 1 {
                    return Err(RavenError::ty(
                        TypeError::WrongArity {
                            func: name.to_string(),
                            expected: 1,
                            actual: args.len(),
                        },
                        span.clone(),
                    ));
                }
                let arg_ty = self.check_expr(&args[0])?;
                self.unify(&Ty::Str, &arg_ty, &args[0].span)?;
                Ok(Ty::Unit)
            }
            "__panic" | "panic" => {
                self.check_intrinsic_arity(name, args, 1, span)?;
                let arg_ty = self.check_expr(&args[0])?;
                self.unify(&Ty::Str, &arg_ty, &args[0].span)?;
                self.diverges = true;
                Ok(self.never_ty(span))
            }
            "__io_read_line" => {
                if !args.is_empty() {
                    return Err(RavenError::ty(
                        TypeError::WrongArity {
                            func: name.to_string(),
                            expected: 0,
                            actual: args.len(),
                        },
                        span.clone(),
                    ));
                }
                Ok(Ty::Str)
            }
            // Internal stdlib string intrinsics. The bundled `std/string`
            // source calls these byte-level primitives; the codegen back
            // end recognizes the mangled names and emits the matching
            // runtime calls. The leading `__str_` marks them internal.
            "__str_len" => {
                self.check_intrinsic_arity(name, args, 1, span)?;
                let s = self.check_expr(&args[0])?;
                self.unify(&Ty::Str, &s, &args[0].span)?;
                Ok(Ty::Int)
            }
            "__str_byte_at" => {
                self.check_intrinsic_arity(name, args, 2, span)?;
                let s = self.check_expr(&args[0])?;
                self.unify(&Ty::Str, &s, &args[0].span)?;
                let i = self.check_expr(&args[1])?;
                self.unify(&Ty::Int, &i, &args[1].span)?;
                Ok(Ty::Int)
            }
            "__str_substring" => {
                self.check_intrinsic_arity(name, args, 3, span)?;
                let s = self.check_expr(&args[0])?;
                self.unify(&Ty::Str, &s, &args[0].span)?;
                let start = self.check_expr(&args[1])?;
                self.unify(&Ty::Int, &start, &args[1].span)?;
                let end = self.check_expr(&args[2])?;
                self.unify(&Ty::Int, &end, &args[2].span)?;
                Ok(Ty::Str)
            }
            "__str_from_byte" => {
                self.check_intrinsic_arity(name, args, 1, span)?;
                let b = self.check_expr(&args[0])?;
                self.unify(&Ty::Int, &b, &args[0].span)?;
                Ok(Ty::Str)
            }
            "__str_concat" => {
                self.check_intrinsic_arity(name, args, 2, span)?;
                let a = self.check_expr(&args[0])?;
                self.unify(&Ty::Str, &a, &args[0].span)?;
                let b = self.check_expr(&args[1])?;
                self.unify(&Ty::Str, &b, &args[1].span)?;
                Ok(Ty::Str)
            }
            other => Err(RavenError::ty(
                TypeError::Custom(format!("identifier `{}` has no type binding", other)),
                span.clone(),
            )),
        }
    }

    /// Check a compile-time reflection builtin (`type_name<T>()`,
    /// `field_names<T>()`, `field_types<T>()`, `variant_names<T>()`, or
    /// `variant_field_types<T>()`). Each takes exactly one
    /// type argument and no value
    /// arguments. The resolved type argument is recorded under the callee
    /// span so HIR lowering can carry it (a generic parameter `T` resolves
    /// to `Ty::Param`, grounded per monomorphization in MIR). See
    /// `docs/guide/language-reference.md`.
    fn check_reflection_builtin(
        &mut self,
        name: &str,
        generics: &[crate::ast::Type],
        callee_span: &Span,
        args: &[Expr],
        span: &Span,
    ) -> Result<Ty, RavenError> {
        if !args.is_empty() {
            return Err(RavenError::ty(
                TypeError::WrongArity {
                    func: name.to_string(),
                    expected: 0,
                    actual: args.len(),
                },
                span.clone(),
            ));
        }
        if generics.len() != 1 {
            return Err(RavenError::ty(
                TypeError::GenericArityMismatch {
                    decl: name.to_string(),
                    expected: 1,
                    actual: generics.len(),
                },
                span.clone(),
            ));
        }
        let arg_ty = self.resolve_ast_ty(&generics[0])?;
        if (name == "field_names" || name == "field_types")
            && !matches!(arg_ty.strip_self(), Ty::Struct { .. } | Ty::Param(_))
        {
            return Err(RavenError::ty(
                TypeError::Custom(format!(
                    "`{}` requires a class type, got `{}`",
                    name, arg_ty
                )),
                span.clone(),
            ));
        }
        if (name == "variant_names" || name == "variant_field_types")
            && !matches!(arg_ty.strip_self(), Ty::Enum { .. } | Ty::Param(_))
        {
            return Err(RavenError::ty(
                TypeError::Custom(format!(
                    "`{}` requires an enum type, got `{}`",
                    name, arg_ty
                )),
                span.clone(),
            ));
        }
        // Record the resolved type argument at the callee span. HIR lowering
        // reads it to build the reflection node; the call's own result span
        // keeps the result type (`String`, `List<String>`, or
        // `List<List<String>>`).
        self.record(callee_span, arg_ty);
        Ok(match name {
            "field_names" | "field_types" | "variant_names" => Ty::List(Box::new(Ty::Str)),
            "variant_field_types" => Ty::List(Box::new(Ty::List(Box::new(Ty::Str)))),
            _ => Ty::Str,
        })
    }

    /// Check a runtime reflection builtin (`to_any`, `cast`,
    /// `type_name_of`, `field_names_of`, `get_field`). `to_any<T>(v)` boxes
    /// a `T` into `Any`; `cast<T>(a)` is a checked downcast to `Option<T>`.
    /// Both carry the type argument `T` at the callee span so MIR grounds it
    /// per monomorphization (the box site knows the static tag, the cast site
    /// knows the tag to compare). The other three take an `Any` value and no
    /// type argument. See `docs/guide/language-reference.md`.
    fn check_runtime_reflection_builtin(
        &mut self,
        name: &str,
        generics: &[crate::ast::Type],
        callee_span: &Span,
        args: &[Expr],
        span: &Span,
    ) -> Result<Ty, RavenError> {
        let wrong_arity = |actual: usize, expected: usize| {
            RavenError::ty(
                TypeError::WrongArity {
                    func: name.to_string(),
                    expected,
                    actual,
                },
                span.clone(),
            )
        };
        let wrong_generics = |actual: usize, expected: usize| {
            RavenError::ty(
                TypeError::GenericArityMismatch {
                    decl: name.to_string(),
                    expected,
                    actual,
                },
                span.clone(),
            )
        };
        match name {
            "to_any" => {
                if generics.len() != 1 {
                    return Err(wrong_generics(generics.len(), 1));
                }
                if args.len() != 1 {
                    return Err(wrong_arity(args.len(), 1));
                }
                let declared = self.resolve_ast_ty(&generics[0])?;
                let actual = self.check_expr(&args[0])?;
                self.unify(&declared, &actual, &args[0].span)?;
                // Record the boxed type at the callee span so MIR grounds it
                // per monomorphization to pick the runtime type tag.
                self.record(callee_span, declared);
                Ok(Ty::Any)
            }
            "cast" => {
                if generics.len() != 1 {
                    return Err(wrong_generics(generics.len(), 1));
                }
                if args.len() != 1 {
                    return Err(wrong_arity(args.len(), 1));
                }
                let target = self.resolve_ast_ty(&generics[0])?;
                let a = self.check_expr(&args[0])?;
                // `cast[Circle](shape)` downcasts a trait object directly.
                let a = self.infer.resolve(&a);
                if let (Ty::Struct { id: from, .. }, Ty::Struct { id: to, .. }) =
                    (a.strip_self(), target.strip_self())
                {
                    if !self.env.is_subclass(*to, *from) {
                        return Err(RavenError::ty(
                            TypeError::Custom(format!(
                                "`{target}` does not extend `{a}`, so a `{a}` value is never a `{target}`"
                            )),
                            generics[0].span.clone(),
                        ));
                    }
                } else if let Ty::Dyn { .. } = a.strip_self() {
                    self.check_class_of(&target, a.strip_self(), &generics[0].span)?;
                } else {
                    self.unify(&Ty::Any, &a, &args[0].span)?;
                }
                self.record(callee_span, target.clone());
                Ok(Ty::Option(Box::new(target)))
            }
            "__downcast" => {
                if generics.len() != 1 {
                    return Err(wrong_generics(generics.len(), 1));
                }
                if args.len() != 1 {
                    return Err(wrong_arity(args.len(), 1));
                }
                let target = self.resolve_ast_ty(&generics[0])?;
                self.check_expr(&args[0])?;
                self.record(callee_span, target.clone());
                Ok(target)
            }
            "isinstance" => {
                if !generics.is_empty() {
                    return Err(wrong_generics(generics.len(), 0));
                }
                if args.len() != 2 {
                    return Err(wrong_arity(args.len(), 2));
                }
                let a = self.check_expr(&args[0])?;
                let a = self.infer.resolve(&a);
                let ExprKind::Ident { name: class, .. } = &args[1].kind else {
                    return Err(RavenError::ty(
                        TypeError::Custom(
                            "the second argument of `isinstance` must name a class".into(),
                        ),
                        args[1].span.clone(),
                    ));
                };
                // An imported alias (`Date as D`) names the class through its
                // binding.
                let bound = match self.resolved.binding(&args[1].span) {
                    Some(Binding::Struct(id)) => self
                        .env
                        .structs
                        .get(&id)
                        .filter(|s| s.generics.is_empty())
                        .map(|s| Ty::Struct {
                            id,
                            name: s.name.clone(),
                            args: Vec::new(),
                        }),
                    _ => None,
                };
                let target = match (bound, self.resolved.binding(&args[1].span)) {
                    (Some(t), _) => t,
                    (None, None) => self.class_named(class, &args[1].span)?,
                    (None, Some(_)) => {
                        return Err(RavenError::ty(
                            TypeError::Custom(format!(
                                "`{class}` here is not a class without type parameters"
                            )),
                            args[1].span.clone(),
                        ))
                    }
                };
                if let Ty::Dyn { .. } = a.strip_self() {
                    self.check_class_of(&target, a.strip_self(), &args[1].span)?;
                }
                self.record(callee_span, target);
                Ok(Ty::Bool)
            }
            "type_name_of" => {
                if !generics.is_empty() {
                    return Err(wrong_generics(generics.len(), 0));
                }
                if args.len() != 1 {
                    return Err(wrong_arity(args.len(), 1));
                }
                let a = self.check_expr(&args[0])?;
                self.unify(&Ty::Any, &a, &args[0].span)?;
                Ok(Ty::Str)
            }
            "field_names_of" => {
                if !generics.is_empty() {
                    return Err(wrong_generics(generics.len(), 0));
                }
                if args.len() != 1 {
                    return Err(wrong_arity(args.len(), 1));
                }
                let a = self.check_expr(&args[0])?;
                self.unify(&Ty::Any, &a, &args[0].span)?;
                Ok(Ty::List(Box::new(Ty::Str)))
            }
            "get_field" => {
                if !generics.is_empty() {
                    return Err(wrong_generics(generics.len(), 0));
                }
                if args.len() != 2 {
                    return Err(wrong_arity(args.len(), 2));
                }
                let a = self.check_expr(&args[0])?;
                self.unify(&Ty::Any, &a, &args[0].span)?;
                let n = self.check_expr(&args[1])?;
                self.unify(&Ty::Str, &n, &args[1].span)?;
                Ok(Ty::Option(Box::new(Ty::Any)))
            }
            "set_field" => {
                if !generics.is_empty() {
                    return Err(wrong_generics(generics.len(), 0));
                }
                if args.len() != 3 {
                    return Err(wrong_arity(args.len(), 3));
                }
                let a = self.check_expr(&args[0])?;
                self.unify(&Ty::Any, &a, &args[0].span)?;
                let n = self.check_expr(&args[1])?;
                self.unify(&Ty::Str, &n, &args[1].span)?;
                let v = self.check_expr(&args[2])?;
                self.unify(&Ty::Any, &v, &args[2].span)?;
                Ok(Ty::Unit)
            }
            _ => unreachable!("unhandled runtime reflection builtin {name}"),
        }
    }

    /// Check a raw-pointer FFI builtin (`__ptr_load`, `__ptr_store`,
    /// `__ptr_offset`, `__ptr_is_null`, `__ptr_null`, `__ptr_alloc`,
    /// `__ptr_free`). Each takes one type argument `T`, the pointee type,
    /// which must be a C scalar (`CInt`, `CLong`, `CSize`, `CFloat`,
    /// `CDouble`, `CStr`) or a native `Int`/`Float`; a generic parameter is
    /// allowed so `std/ffi` can wrap these in generic functions. The pointee
    /// is recorded at the callee span so HIR carries it; MIR grounds it per
    /// monomorphization to pick the load/store width.
    fn check_ptr_builtin(
        &mut self,
        name: &str,
        generics: &[crate::ast::Type],
        callee_span: &Span,
        args: &[Expr],
        span: &Span,
    ) -> Result<Ty, RavenError> {
        if generics.len() != 1 {
            return Err(RavenError::ty(
                TypeError::GenericArityMismatch {
                    decl: name.to_string(),
                    expected: 1,
                    actual: generics.len(),
                },
                span.clone(),
            ));
        }
        let pointee = self.resolve_ast_ty(&generics[0])?;
        let pins = matches!(name, "__ptr_keep" | "__ptr_release");
        if !pins && !is_ptr_pointee(pointee.strip_self()) {
            return Err(ty_custom(
                &format!(
                    "`{}` pointee must be a C scalar (CInt, CLong, CSize, CFloat, CDouble, CStr) or int/float, got `{}`",
                    name, pointee
                ),
                span,
            ));
        }
        let cptr = Ty::Ffi(FfiTy::CPtr(Box::new(pointee.clone())));
        let expected_args = match name {
            "__ptr_null" => 0,
            "__ptr_alloc" | "__ptr_free" | "__ptr_load" | "__ptr_is_null" | "__ptr_keep"
            | "__ptr_release" => 1,
            _ => 2, // __ptr_store, __ptr_offset
        };
        if args.len() != expected_args {
            return Err(RavenError::ty(
                TypeError::WrongArity {
                    func: name.to_string(),
                    expected: expected_args,
                    actual: args.len(),
                },
                span.clone(),
            ));
        }
        // Record the pointee at the callee span for HIR to carry.
        self.record(callee_span, pointee.clone());
        match name {
            "__ptr_null" => Ok(cptr),
            // Pin or unpin any value as a GC root; a value that is not a heap
            // object is left alone when the call is lowered.
            "__ptr_keep" | "__ptr_release" => {
                let v = self.check_expr(&args[0])?;
                self.unify(&pointee, &v, &args[0].span)?;
                Ok(Ty::Unit)
            }
            "__ptr_alloc" => {
                let n = self.check_expr(&args[0])?;
                self.unify(&Ty::Int, &n, &args[0].span)?;
                Ok(cptr)
            }
            "__ptr_free" => {
                let p = self.check_expr(&args[0])?;
                self.unify(&cptr, &p, &args[0].span)?;
                Ok(Ty::Unit)
            }
            "__ptr_is_null" => {
                let p = self.check_expr(&args[0])?;
                self.unify(&cptr, &p, &args[0].span)?;
                Ok(Ty::Bool)
            }
            "__ptr_load" => {
                let p = self.check_expr(&args[0])?;
                self.unify(&cptr, &p, &args[0].span)?;
                Ok(pointee)
            }
            "__ptr_offset" => {
                let p = self.check_expr(&args[0])?;
                self.unify(&cptr, &p, &args[0].span)?;
                let n = self.check_expr(&args[1])?;
                self.unify(&Ty::Int, &n, &args[1].span)?;
                Ok(cptr)
            }
            // __ptr_store
            _ => {
                let p = self.check_expr(&args[0])?;
                self.unify(&cptr, &p, &args[0].span)?;
                let v = self.check_expr(&args[1])?;
                let rv = self.infer.resolve(&v);
                // A native Int/Float is accepted where the pointee is an
                // integer/float C scalar, matching the call-site coercion.
                let ok = (is_int_ffi(pointee.strip_self()) && matches!(rv.strip_self(), Ty::Int))
                    || (is_float_ffi(pointee.strip_self()) && matches!(rv.strip_self(), Ty::Float));
                if !ok {
                    self.unify(&pointee, &v, &args[1].span)?;
                }
                Ok(Ty::Unit)
            }
        }
    }

    /// Reject a stdlib intrinsic call whose argument count differs from
    /// `expected`, with the same `WrongArity` diagnostic the other
    /// intrinsic arms use.
    fn check_intrinsic_arity(
        &self,
        name: &str,
        args: &[Expr],
        expected: usize,
        span: &Span,
    ) -> Result<(), RavenError> {
        if args.len() != expected {
            return Err(RavenError::ty(
                TypeError::WrongArity {
                    func: name.to_string(),
                    expected,
                    actual: args.len(),
                },
                span.clone(),
            ));
        }
        Ok(())
    }

    fn check_method_call(
        &mut self,
        receiver: &Expr,
        name: &str,
        generics: &[crate::ast::Type],
        args: &[Expr],
        span: &Span,
    ) -> Result<Ty, RavenError> {
        // `EnumName.Variant(args)` constructs a payload variant. The
        // parser shapes this as a method call, so it is recognized here
        // (before associated-function routing) when the receiver is an
        // enum name and the called name is one of its variants.
        if let Some(ctor_ty) = self.try_enum_variant_ctor(receiver, name, &receiver.span)? {
            let (params, ret) = match ctor_ty {
                Ty::Function { params, ret } => (params, *ret),
                // A unit variant called with arguments: report the arity.
                other => (Vec::new(), other),
            };
            if params.len() != args.len() {
                return Err(RavenError::ty(
                    TypeError::WrongArity {
                        func: format!("{}", ret),
                        expected: params.len(),
                        actual: args.len(),
                    },
                    span.clone(),
                ));
            }
            for (param_ty, arg) in params.iter().zip(args.iter()) {
                let a = self.check_arg(arg, param_ty)?;
                self.unify(param_ty, &a, &arg.span)?;
            }
            return Ok(ret);
        }

        // A `for` loop inside a generator steps through `x.__gen_iter()`: an
        // iterator is its own, other values get one from `std.builtins`.
        if name == "__gen_iter" && args.is_empty() {
            let t = self.check_receiver(receiver)?;
            let r = self.infer.resolve(&t);
            if self.iterator_elem_ty(r.strip_self(), span).is_some() {
                self.types.record_for_iter(span);
                return Ok(r);
            }
        }

        // Made by the lowering of `for` loops over generators.
        match (name, args) {
            ("__gen_src", [_]) => return self.check_receiver(receiver),
            ("__gen_close", [_]) => {
                self.check_receiver(receiver)?;
                return Ok(Ty::Unit);
            }
            ("__gen_scope" | "__gen_close_to", []) if matches!(receiver.kind, ExprKind::Int(_)) => {
                return Ok(Ty::Unit);
            }
            _ => {}
        }

        // The text of the error a test returned, for any type of error.
        if name == "__failure_text" && args.is_empty() {
            let t = self.check_expr(receiver)?;
            if self.require_to_string(&t, &receiver.span).is_err() {
                self.types.record_textless(span);
            }
            return Ok(Ty::Str);
        }

        // `"${x:8}"`: a prelude function, which picks the side by type.
        if name == "__fmt_width" && args.len() == 2 {
            let t = self.check_expr(receiver)?;
            let r = self.infer.resolve(&t);
            let known = r.strip_self();
            if r.has_var() {
                self.deferred_to_string.push((t, receiver.span.clone()));
            } else if !self.type_has_method(known, "to_string") {
                self.require_to_string(&t, &receiver.span)?;
            }
            // Only a generic type leaves the side to the prelude function.
            let func =
                match known {
                    Ty::Var(_) | Ty::Param(_) => "__fmt_width",
                    Ty::Int | Ty::Float => "__fmt_right",
                    t if is_int_ffi(t) || is_float_ffi(t) => "__fmt_right",
                    Ty::Struct { id, .. }
                        if self.env.structs.get(id).is_some_and(|s| {
                            s.span.file.as_os_str() == "<bundled>/std/bigint.rv"
                        }) =>
                    {
                        "__fmt_right"
                    }
                    _ => "__fmt_left",
                };
            for (arg, want) in args.iter().zip([Ty::Int, Ty::Str]) {
                let a = self.check_expr(arg)?;
                self.unify(&want, &a, &arg.span)?;
            }
            self.types.members.insert(
                UseKey::from_span(span),
                super::Member::IterAdapter(crate::resolve::stdlib::mangle_stdlib_fn(
                    "string", func,
                )),
            );
            return Ok(Ty::Str);
        }

        // `a is b` desugars to `a.__id() == b.__id()`.
        if name == "__id" && args.is_empty() {
            let t = self.check_expr(receiver)?;
            let t = self.infer.resolve(&t);
            return match t.strip_self() {
                Ty::Struct { .. } | Ty::List(_) | Ty::Error => Ok(Ty::Int),
                other => Err(RavenError::ty(
                    TypeError::Custom(format!(
                        "`is` compares object identity, which `{other}` values do not have"
                    )),
                    receiver.span.clone(),
                )
                .with_hint("compare the values with `==`, or test an option with `x is None`")),
            };
        }

        // `module.func(args)`: when the receiver is a stdlib import alias
        // (`import std/fs` then `fs.write(...)`), this is a call to the
        // module's namespaced free function, not an instance method.
        if let Some(ret) = self.check_module_qualified_call(receiver, name, args, span)? {
            return Ok(ret);
        }

        // `Type.func(args)`: when the receiver is a type name (a struct or
        // enum, or a built-in type), this is an associated function call,
        // not an instance method call. The named function on that type has
        // no `self`. Distinguished from an instance call by the receiver
        // being a bare type reference rather than a value.
        if let Some(type_ref) = self.type_ref_receiver(receiver)? {
            // Record the named type at the receiver span so HIR lowering
            // can read the concrete implementing type for the static call.
            self.record(&receiver.span, type_ref.clone());
            return self.check_assoc_fn_call(&type_ref, name, args, span);
        }

        let on_self = is_self(receiver);
        let recv_ty = self.check_receiver(receiver)?;
        self.check_method_on(recv_ty, on_self, name, generics, args, span)
    }

    /// `receiver.name(...)` where classes disagree on the parameters of
    /// `name`: take the argument layout of the receiver's class, or of the
    /// trait the call goes through.
    #[allow(clippy::too_many_arguments)]
    fn check_method_choice(
        &mut self,
        receiver: &Expr,
        name: &str,
        generics: &[crate::ast::Type],
        args: &[Expr],
        choices: &[(String, Vec<Expr>)],
        positional: bool,
        span: &Span,
    ) -> Result<Ty, RavenError> {
        // `Enum.Variant(x)`, `Type.f(x)`, `module.f(x)`: not a method of a
        // value, so the arguments go as written.
        let names_value = match &receiver.kind {
            ExprKind::Ident { .. } => matches!(
                self.resolved.binding(&receiver.span),
                Some(
                    Binding::Local(_)
                        | Binding::Param(_)
                        | Binding::PatternBinding(_)
                        | Binding::Static(_)
                        | Binding::Const(_)
                        | Binding::SelfValue
                ) | None
            ),
            _ => true,
        };
        if !names_value && positional {
            self.types.record_method_choice(span, usize::MAX);
            return self.check_method_call(receiver, name, generics, args, span);
        }
        let on_self = is_self(receiver);
        let recv_ty = self.check_receiver(receiver)?;
        let resolved = self.infer.resolve(&recv_ty);
        let trait_has = |t: &str| {
            self.env
                .traits
                .values()
                .any(|s| s.name == t && s.methods.contains_key(name))
        };
        let mut owners: Vec<String> = match resolved.strip_self() {
            Ty::Struct { name, .. } | Ty::Enum { name, .. } | Ty::Dyn { name, .. } => {
                vec![name.clone()]
            }
            // The first bound that declares the method is the one the call
            // dispatches through.
            Ty::Param(p) => self
                .param_bounds
                .get(p)
                .and_then(|b| b.iter().map(|(t, _)| t).find(|t| trait_has(t)))
                .cloned()
                .into_iter()
                .collect(),
            _ => Vec::new(),
        };
        // A class without its own method of this name for this receiver
        // (one from a trait, maybe a default copied in later) dispatches to
        // the trait's, so it takes that trait's layout.
        if let Ty::Struct { .. } | Ty::Enum { .. } = resolved.strip_self() {
            let impls = &self.env.impls;
            let own = impls.iter().any(|i| {
                i.trait_name.is_none()
                    && i.methods.contains_key(name)
                    && super::env::types_overlap(&i.self_ty, &resolved)
            });
            if !own {
                owners.clear();
                for imp in impls {
                    if let Some(t) = &imp.trait_name {
                        if imp.methods.contains_key(name)
                            && trait_has(t)
                            && super::env::types_overlap(&imp.self_ty, &resolved)
                            && !owners.contains(t)
                        {
                            owners.push(t.clone());
                        }
                    }
                }
            }
        }
        // `self.m()` in a trait default copied into an impl calls the trait's
        // method, so only the trait's layout applies.
        if let (true, Some(t), Some(own)) = (on_self, &self.default_of, &self.self_ty) {
            if super::env::tys_equal(own, &resolved) && trait_has(t) {
                owners = vec![t.clone()];
            }
        }
        let short = |n: &str| n.rsplit('.').next().unwrap_or(n).to_string();
        let pick = owners
            .iter()
            .find_map(|o| choices.iter().position(|(c, _)| c == o));
        let filled;
        let chosen = match pick {
            Some(i) => {
                self.types.record_method_choice(span, i);
                filled = Expr::fill_choice(&choices[i].1, args);
                &filled[..]
            }
            None if positional => {
                self.types.record_method_choice(span, usize::MAX);
                args
            }
            None => {
                if matches!(resolved.strip_self(), Ty::Error) {
                    return Ok(Ty::Error);
                }
                let mut classes: Vec<String> = choices.iter().map(|(c, _)| short(c)).collect();
                classes.sort();
                return Err(RavenError::ty(
                    TypeError::Custom(format!(
                        "named or default arguments on `.{name}()` need the receiver's class, but this receiver is `{}`",
                        resolved.strip_self()
                    )),
                    span.clone(),
                )
                .with_hint(format!(
                    "`{name}` takes named arguments on {}; pass the arguments by position here",
                    classes.join(", ")
                )));
            }
        };
        self.check_method_on(recv_ty, on_self, name, generics, chosen, span)
    }

    fn check_method_on(
        &mut self,
        recv_ty: Ty,
        on_self: bool,
        name: &str,
        generics: &[crate::ast::Type],
        args: &[Expr],
        span: &Span,
    ) -> Result<Ty, RavenError> {
        let recv_resolved = self.infer.resolve(&recv_ty);
        let recv_stripped = recv_resolved.strip_self().clone();
        // `x as int` and `x as float` on a C numeric value convert it.
        if (is_int_ffi(&recv_stripped) || is_float_ffi(&recv_stripped))
            && args.is_empty()
            && (name == "as_int" || name == "as_float")
        {
            return Ok(if name == "as_int" { Ty::Int } else { Ty::Float });
        }
        // `**` desugars to `pow`; an int mixed with a float promotes to
        // float, as for the other arithmetic operators. HIR lowering
        // inserts the conversion.
        if name == "pow"
            && args.len() == 1
            && matches!(recv_stripped, Ty::Int | Ty::Float)
            && !matches!(args[0].kind, ExprKind::Lambda { .. })
        {
            let a = self.check_expr(&args[0])?;
            let a = self.infer.resolve(&a);
            if matches!(
                (&recv_stripped, a.strip_self()),
                (Ty::Int, Ty::Float) | (Ty::Float, Ty::Int)
            ) {
                return Ok(Ty::Float);
            }
        }
        if matches!(recv_stripped, Ty::Error) {
            // Eat the cascade.
            for a in args {
                self.check_expr(a)?;
            }
            return Ok(Ty::Error);
        }

        // A `dyn Trait` receiver dispatches dynamically. The method must
        // be one of the trait's own methods; its signature comes from the
        // trait declaration with `Self` standing for the erased concrete
        // type. The return type is the trait method's return type.
        if let Ty::Dyn {
            name: trait_name,
            args: trait_args,
            ..
        } = &recv_stripped
        {
            let recv = recv_stripped.clone();
            return self.check_dyn_method_call(&recv, trait_name, trait_args, name, args, span);
        }

        // A receiver of generic-parameter type `T` dispatches through one
        // of `T`'s trait bounds. The method must be declared by a bound
        // trait; its signature is the template, with every `Self` (the
        // receiver and any `other: Self` parameter) substituted by `T`.
        // Monomorphization later resolves `T` to a concrete type at each
        // call site and rewrites the call to that type's impl symbol.
        if let Ty::Param(param) = &recv_stripped {
            return self.check_bound_method_call(param, name, args, span);
        }

        // User declared `impl` methods are searched first, including
        // impls on built in receiver types (`impl Int`, `impl String`,
        // `impl<T> List<T>`, ...). This is the same path that resolves
        // methods on user structs; built in receivers fall out of it
        // because their `self_ty` is the matching built in `Ty`.
        //
        // Precedence: a user `impl` method always wins over a hard coded
        // built in fast path method of the same name (the fall back at
        // the end of this function). This keeps the checked signature in
        // step with code generation, where a method call lowers to the
        // per type symbol `<RecvType>$<method>` and any user `impl`
        // method defines exactly that symbol.
        //
        // Gather candidate impls. For each impl, allocate fresh
        // inference variables for its declared generic parameters and
        // unify the substituted self_ty against the receiver type. An
        // impl is a candidate when unification succeeds and the method
        // name exists in its method table.
        let overload = if std::mem::take(&mut self.in_subscript) {
            None
        } else {
            self.overload(&recv_stripped, name, args)?
        };
        let name = match &overload {
            Some(alt) => {
                self.types.record_method_rename(span, alt);
                alt.as_str()
            }
            None => name,
        };
        if let Some(m) = (name.starts_with('_') && !name.starts_with("__"))
            .then(|| self.method_sig(&recv_stripped, name))
            .flatten()
        {
            self.check_private(name, &m.span, &format!("{recv_stripped}"), span)?;
        }
        let env = self.env;
        let impls_snapshot = &env.impls;
        let mut inherent_matches: Vec<(usize, FnSig, HashMap<ParamId, Ty>)> = Vec::new();
        let mut trait_matches: Vec<(usize, FnSig, HashMap<ParamId, Ty>, String)> = Vec::new();
        let recv_head = type_head(&self.infer.resolve(&recv_stripped));
        for &idx in env.impls_with_method(name) {
            let imp = &impls_snapshot[idx];
            if let (Some(want), Some(have)) = (recv_head, type_head(imp.self_ty.strip_self())) {
                if want != have {
                    continue;
                }
            }
            // Skip impls without this method before allocating inference
            // variables or unifying. A rejected impl whose self type still
            // unifies (for example `impl Eq for Map<K, V: Eq>`, which has no
            // `set`) would otherwise leak its bounds onto the receiver's type
            // variables.
            let Some(msig) = imp.methods.get(name) else {
                continue;
            };
            // Substitute fresh vars for impl generics.
            let mut subst: HashMap<ParamId, Ty> = HashMap::new();
            for p in &imp.generics {
                let v = self.infer.fresh(span.clone());
                for b in &p.bounds {
                    self.infer.add_bound(v, b.clone(), span.clone());
                }
                subst.insert(p.id.clone(), Ty::Var(v));
            }
            let impl_self = substitute(&imp.self_ty, &subst);
            // Try unifying receiver with this impl's self type.
            let probe = self.infer.unify(&impl_self, &recv_stripped, span);
            if probe.is_err() {
                continue;
            }
            if imp.trait_name.is_some() {
                trait_matches.push((
                    idx,
                    msig.clone(),
                    subst.clone(),
                    imp.trait_name.clone().unwrap_or_default(),
                ));
            } else {
                inherent_matches.push((idx, msig.clone(), subst.clone()));
            }
        }

        let total = inherent_matches.len() + trait_matches.len();
        if total == 0 {
            // No user `impl` method matched. Fall back to the hard coded
            // built in fast path methods (Option/Result/List/String).
            // These match directly against the resolved receiver shape;
            // their signatures already substitute the element type.
            if let Some((params, ret)) = builtin::lookup_method(&recv_stripped, name) {
                if params.len() != args.len() {
                    return Err(RavenError::ty(
                        TypeError::WrongArity {
                            func: name.to_string(),
                            expected: params.len(),
                            actual: args.len(),
                        },
                        span.clone(),
                    ));
                }
                for (pt, arg) in params.iter().zip(args.iter()) {
                    let a = self.check_arg(arg, pt)?;
                    self.unify(pt, &a, &arg.span)?;
                }
                return Ok(ret);
            }
            // `b.on_click(x)` calls a field that holds a function.
            if let Some(Ty::Function { params, ret }) = self.field_ty(&recv_stripped, name) {
                if params.len() != args.len() {
                    return Err(RavenError::ty(
                        TypeError::WrongArity {
                            func: name.to_string(),
                            expected: params.len(),
                            actual: args.len(),
                        },
                        span.clone(),
                    ));
                }
                for (pt, arg) in params.iter().zip(args.iter()) {
                    let a = self.check_arg(arg, pt)?;
                    self.unify(pt, &a, &arg.span)?;
                }
                self.types.members.insert(
                    UseKey::from_span(span),
                    super::Member::FieldCall(Ty::Function {
                        params: params.clone(),
                        ret: ret.clone(),
                    }),
                );
                return Ok(*ret);
            }
            // `len(t)` on any tuple is its item count.
            if let Ty::Struct {
                name: tn,
                args: targs,
                ..
            } = &recv_stripped
            {
                if name == "len" && args.is_empty() && tuple_arity(tn) == Some(targs.len()) {
                    self.types.members.insert(
                        UseKey::from_span(span),
                        super::Member::TupleLen(targs.len() as i64),
                    );
                    return Ok(Ty::Int);
                }
            }
            // The builtins over a string, set or dict work on its items.
            if generics.is_empty() {
                let items_only = matches!(name, "to_list" | "__items" | "iter");
                let found =
                    via_list(&recv_stripped, name).filter(|_| !items_only || args.is_empty());
                if let Some((convert, elem)) = found {
                    let list = Ty::List(Box::new(elem.clone()));
                    let t = if items_only {
                        list
                    } else {
                        self.check_method_on(list, false, name, generics, args, span)?
                    };
                    self.types.members.insert(
                        UseKey::from_span(span),
                        super::Member::ViaList {
                            convert: convert.to_string(),
                            elem,
                        },
                    );
                    return Ok(t);
                }
            }
            // The method forms take no explicit type arguments.
            let adapter = if generics.is_empty() {
                self.iter_adapter_call(&recv_stripped, name, args, span)?
            } else {
                None
            };
            if let Some(t) = adapter {
                return Ok(t);
            }
            return Err(RavenError::ty(
                TypeError::UndefinedMethod {
                    receiver_ty: format!("{}", recv_stripped),
                    method: name.to_string(),
                },
                span.clone(),
            ));
        }
        // Resolve explicit method type arguments (`recv.method<T>(...)`) once,
        // to bind the method's own generic parameters at the call site.
        let mut explicit: Vec<Ty> = Vec::with_capacity(generics.len());
        for g in generics {
            match self.resolve_ast_ty(g) {
                Ok(t) => explicit.push(t),
                Err(e) => {
                    self.push_error(e);
                    explicit.push(Ty::Error);
                }
            }
        }
        if let (Some(t), Some(own)) = (&self.default_of, &self.self_ty) {
            let supers = self
                .env
                .traits
                .values()
                .find(|s| &s.name == t)
                .map(|s| s.supers.clone())
                .unwrap_or_default();
            let pick = trait_matches
                .iter()
                .position(|(_, _, _, n)| n == t)
                .or_else(|| {
                    trait_matches
                        .iter()
                        .position(|(_, _, _, n)| supers.contains(n))
                });
            if let Some(r) = pick.filter(|_| {
                on_self
                    && !inherent_matches.is_empty()
                    && super::env::tys_equal(own, &recv_stripped)
            }) {
                let (idx, sig, subst, _) = trait_matches.swap_remove(r);
                self.env.demand_impl(idx);
                self.rename_shadowed(idx, name, span);
                return self.apply_method_call(&sig, &subst, args, name, span, &explicit);
            }
        }
        // Prefer inherent over trait if both exist.
        if !inherent_matches.is_empty() && inherent_matches.len() == 1 {
            let (idx, sig, subst) = inherent_matches.into_iter().next().unwrap();
            self.env.demand_impl(idx);
            return self.apply_method_call(&sig, &subst, args, name, span, &explicit);
        }
        if inherent_matches.is_empty() && trait_matches.len() == 1 {
            let (idx, sig, subst, _) = trait_matches.into_iter().next().unwrap();
            self.env.demand_impl(idx);
            self.rename_shadowed(idx, name, span);
            return self.apply_method_call(&sig, &subst, args, name, span, &explicit);
        }
        // The impls of a trait and of its supertraits share the method;
        // take the supertrait's.
        if inherent_matches.is_empty() && trait_matches.len() > 1 {
            let supers_of = |n: &str| {
                self.env
                    .traits
                    .values()
                    .find(|t| t.name == n)
                    .map(|t| t.supers.clone())
                    .unwrap_or_default()
            };
            let root = trait_matches.iter().position(|(_, _, _, t)| {
                trait_matches
                    .iter()
                    .all(|(_, _, _, o)| o == t || supers_of(o).contains(t))
            });
            if let Some(r) = root {
                let (idx, sig, subst, _) = trait_matches.swap_remove(r);
                self.env.demand_impl(idx);
                self.rename_shadowed(idx, name, span);
                return self.apply_method_call(&sig, &subst, args, name, span, &explicit);
            }
        }
        // Otherwise ambiguous.
        let mut names: Vec<String> = inherent_matches
            .iter()
            .map(|_| "<inherent>".to_string())
            .collect();
        names.extend(trait_matches.iter().map(|(_, _, _, t)| t.clone()));
        Err(RavenError::ty(
            TypeError::AmbiguousMethod {
                receiver_ty: format!("{}", recv_stripped),
                method: name.to_string(),
                candidates: names,
            },
            span.clone(),
        ))
    }

    /// A call that resolved to a trait method shadowed by an inherent one
    /// names the trait method's own symbol.
    fn rename_shadowed(&mut self, impl_idx: usize, name: &str, span: &Span) {
        if let Some(alt) = self.env.impl_method_name(impl_idx, name) {
            self.types.record_method_rename(span, &alt);
        }
    }

    /// If `receiver` is a bare reference to a type name (a struct or enum
    /// binding, or a built-in type identifier), resolve it to that type.
    /// This marks the call as an associated function call. A value
    /// receiver (a local, parameter, field, or any non-type expression)
    /// returns `None` so it stays an instance method call.
    /// Check a `module.func(args)` call where `module` is a stdlib import
    /// alias. Resolves the call to the module's namespaced free function
    /// (`std.<module>.<func>`, the same symbol a selective import binds) and
    /// checks the arguments against its signature. Returns `None` when the
    /// receiver is not a stdlib module alias, so ordinary method-call
    /// checking continues.
    fn check_module_qualified_call(
        &mut self,
        receiver: &Expr,
        name: &str,
        args: &[Expr],
        span: &Span,
    ) -> Result<Option<Ty>, RavenError> {
        let ExprKind::Ident {
            name: alias,
            generics,
        } = &receiver.kind
        else {
            return Ok(None);
        };
        if !generics.is_empty() {
            return Ok(None);
        }
        let Some(Binding::ImportAlias(import_id)) = self.resolved.binding(&receiver.span) else {
            return Ok(None);
        };
        let Some(import) = self.resolved.map.imports.get(import_id.0) else {
            return Ok(None);
        };
        // The expander merged this module's functions under `mangled_prefix`.
        // An alias call `alias.fn()` resolves to `<prefix>.fn`, the same symbol
        // a selective import of `fn` would bind. Works for std, local, and
        // external sources alike.
        let Some(prefix) = import.mangled_prefix.clone() else {
            return Ok(None);
        };
        let mangled = format!(
            "{}{}{}",
            prefix,
            crate::resolve::stdlib::NAMESPACE_SEP,
            name
        );
        let decl = self.env.function_named(&mangled);
        // A C function the module declares in `extern "C"` keeps its own
        // name: `import std.math` then `math.sqrt(x)`.
        let extern_ty = match decl {
            Some(_) => None,
            None if import.externs.iter().any(|e| e == name) => self
                .env
                .externs
                .values()
                .find(|s| s.name == name && !s.variadic)
                .map(|s| Ty::Function {
                    params: s.params.clone(),
                    ret: Box::new(s.ret.clone()),
                }),
            None => None,
        };
        let is_extern = extern_ty.is_some();
        let fn_ty = match (decl, extern_ty) {
            (Some(decl), _) => self.type_of_binding(&Binding::Function(decl), span, &[])?,
            (None, Some(t)) => t,
            (None, None) => {
                return Err(ty_custom(
                    &format!("module `{}` has no function `{}`", alias, name),
                    span,
                ))
            }
        };
        let Ty::Function { params, ret } = fn_ty else {
            return Ok(None);
        };
        if params.len() != args.len() {
            return Err(RavenError::ty(
                TypeError::WrongArity {
                    func: mangled,
                    expected: params.len(),
                    actual: args.len(),
                },
                span.clone(),
            ));
        }
        self.check_fixed_args(&params, args, is_extern)?;
        Ok(Some(*ret))
    }

    fn type_ref_receiver(&mut self, receiver: &Expr) -> Result<Option<Ty>, RavenError> {
        let ExprKind::Ident { name, generics } = &receiver.kind else {
            return Ok(None);
        };
        // A built-in type name with no resolver binding (`Int`, `String`,
        // `Array`, ...) resolves to its concrete type with the explicit
        // generic arguments applied.
        let Some(binding) = self.resolved.binding(&receiver.span) else {
            if let Some(ty) = self.builtin_type_ref(name, generics, &receiver.span)? {
                return Ok(Some(ty));
            }
            return Ok(None);
        };
        match binding {
            Binding::Struct(_) | Binding::Enum(_) => {
                let mut explicit = Vec::with_capacity(generics.len());
                for g in generics {
                    explicit.push(self.resolve_ast_ty(g)?);
                }
                Ok(Some(self.type_of_binding(
                    &binding,
                    &receiver.span,
                    &explicit,
                )?))
            }
            _ => Ok(None),
        }
    }

    /// Resolve a built-in type name to its `Ty` for an associated function
    /// receiver. Returns `None` for a name that is not a built-in type, so
    /// a value identifier still flows to instance dispatch.
    fn builtin_type_ref(
        &mut self,
        name: &str,
        generics: &[crate::ast::Type],
        span: &Span,
    ) -> Result<Option<Ty>, RavenError> {
        let mut args = Vec::with_capacity(generics.len());
        for g in generics {
            args.push(self.resolve_ast_ty(g)?);
        }
        let ty = match name {
            "Int" => Ty::Int,
            "Float" => Ty::Float,
            "Bool" => Ty::Bool,
            "String" => Ty::Str,
            "Char" => Ty::Char,
            "Unit" => Ty::Unit,
            "Array" | "List" | "Vec" => {
                let elem = args.into_iter().next().unwrap_or(Ty::Error);
                Ty::List(Box::new(elem))
            }
            _ => return Ok(None),
        };
        let _ = span;
        Ok(Some(ty))
    }

    /// Check an associated function call `Type.func(args)`. Finds an impl
    /// on the named type with a `name` function that has no `self`, checks
    /// the arguments against its parameters, and returns its declared
    /// return type with the impl's generic parameters instantiated.
    fn check_assoc_fn_call(
        &mut self,
        type_ty: &Ty,
        name: &str,
        args: &[Expr],
        span: &Span,
    ) -> Result<Ty, RavenError> {
        let env = self.env;
        let impls_snapshot = &env.impls;
        let mut matches: Vec<(FnSig, HashMap<ParamId, Ty>)> = Vec::new();
        for &idx in env.impls_with_method(name) {
            let imp = &impls_snapshot[idx];
            // Skip impls that do not provide this associated function before
            // allocating inference variables or unifying. A rejected impl whose
            // self type still unifies (for example `impl Eq for Map<K, V: Eq>`,
            // which has no `new`) would otherwise leak its bounds onto the
            // result's type variables.
            let Some(msig) = imp.methods.get(name) else {
                continue;
            };
            if msig.has_self {
                continue;
            }
            let mut subst: HashMap<ParamId, Ty> = HashMap::new();
            for p in &imp.generics {
                let v = self.infer.fresh(span.clone());
                for b in &p.bounds {
                    self.infer.add_bound(v, b.clone(), span.clone());
                }
                subst.insert(p.id.clone(), Ty::Var(v));
            }
            let impl_self = substitute(&imp.self_ty, &subst);
            if self.infer.unify(&impl_self, type_ty, span).is_err() {
                continue;
            }
            env.demand_impl(idx);
            matches.push((msig.clone(), subst));
        }
        match matches.len() {
            0 => Err(RavenError::ty(
                TypeError::UndefinedMethod {
                    receiver_ty: format!("{}", type_ty),
                    method: name.to_string(),
                },
                span.clone(),
            )
            .with_hint(format!(
                "no associated function `{}` on type `{}`",
                name, type_ty
            ))),
            1 => {
                let (sig, subst) = matches.into_iter().next().unwrap();
                self.apply_method_call(&sig, &subst, args, name, span, &[])
            }
            _ => Err(RavenError::ty(
                TypeError::AmbiguousMethod {
                    receiver_ty: format!("{}", type_ty),
                    method: name.to_string(),
                    candidates: vec!["<associated>".to_string()],
                },
                span.clone(),
            )),
        }
    }

    fn apply_method_call(
        &mut self,
        sig: &FnSig,
        subst: &HashMap<ParamId, Ty>,
        args: &[Expr],
        name: &str,
        span: &Span,
        explicit: &[Ty],
    ) -> Result<Ty, RavenError> {
        // Explicit type arguments (`recv.method<T>(...)`), when given, must
        // match the method's own generic arity and bind its parameters.
        if !explicit.is_empty() && explicit.len() != sig.generics.len() {
            return Err(RavenError::ty(
                TypeError::GenericArityMismatch {
                    decl: name.to_string(),
                    expected: sig.generics.len(),
                    actual: explicit.len(),
                },
                span.clone(),
            ));
        }
        // Build a per-call substitution: impl generics already in
        // `subst`, plus fresh variables for method generics. A fresh
        // variable is unified with its explicit type argument when one is
        // given, so a method parameter that appears only in the return type
        // is grounded at the call site.
        let mut full = subst.clone();
        for (i, p) in sig.generics.iter().enumerate() {
            let v = self.infer.fresh(span.clone());
            for b in &p.bounds {
                self.infer.add_bound(v, b.clone(), span.clone());
            }
            if let Some(arg) = explicit.get(i) {
                self.unify(&Ty::Var(v), arg, span)?;
            }
            full.insert(p.id.clone(), Ty::Var(v));
        }
        if is_generator_ty(&sig.ret) {
            self.types.record_generator_call(span);
        }
        let user_params: Vec<Ty> = sig
            .params
            .iter()
            .skip(usize::from(sig.has_self))
            .map(|t| substitute(t, &full))
            .collect();
        if user_params.len() != args.len() {
            return Err(RavenError::ty(
                TypeError::WrongArity {
                    func: name.to_string(),
                    expected: user_params.len(),
                    actual: args.len(),
                },
                span.clone(),
            ));
        }
        for (pt, arg) in user_params.iter().zip(args.iter()) {
            let a = self.check_arg(arg, pt)?;
            self.unify(pt, &a, &arg.span)?;
        }
        Ok(substitute(&sig.ret, &full))
    }

    /// Whether some impl for `ty`'s declared type has a method `name`.
    /// The overload a call of method `name` with `args` on `recv` resolves
    /// to. A type declares `__{name}_{n}` for a call with `n` arguments that
    /// `name` itself does not take (`s.split()`, `d.get(k, default)`), and
    /// `__{name}_on_{kind}` for one whose first argument is a `str`, a list,
    /// or a function where `name` takes something else (`s.index("x")`),
    /// with `__{name}_on_item` for any other first argument (`xs.count(x)`
    /// beside `xs.count(pred)`).
    fn overload(
        &mut self,
        recv: &Ty,
        name: &str,
        args: &[Expr],
    ) -> Result<Option<String>, RavenError> {
        if !self.env.has_overloads(name) {
            return Ok(None);
        }
        let by_count = format!("__{}_{}", name, args.len());
        if self.type_has_method(recv, &by_count) && !self.method_takes(recv, name, args.len()) {
            return Ok(Some(by_count));
        }
        let Some(first) = args.first() else {
            return Ok(None);
        };
        let by_kind = |k: &str| format!("__{name}_on_{k}");
        if !["str", "list", "fun", "item"]
            .iter()
            .any(|k| self.type_has_method(recv, &by_kind(k)))
        {
            return Ok(None);
        }
        let kind = if matches!(first.kind, ExprKind::Lambda { .. }) {
            Some("fun")
        } else {
            let t = self.check_expr(first)?;
            match self.infer.resolve(&t).strip_self() {
                Ty::Str => Some("str"),
                Ty::List(_) => Some("list"),
                Ty::Function { .. } => Some("fun"),
                _ => None,
            }
        };
        let alt = kind
            .map(by_kind)
            .filter(|alt| self.type_has_method(recv, alt));
        if alt.is_some() || kind == Some("fun") {
            return Ok(alt);
        }
        Ok(Some(by_kind("item")).filter(|alt| self.type_has_method(recv, alt)))
    }

    /// Whether some method `name` on `ty` takes `n` arguments.
    fn method_takes(&self, ty: &Ty, name: &str, n: usize) -> bool {
        if let Some((params, _)) = builtin::lookup_method(ty.strip_self(), name) {
            if params.len() == n {
                return true;
            }
        }
        let head = type_head(ty.strip_self());
        self.env.impls_with_method(name).iter().any(|&i| {
            let imp = &self.env.impls[i];
            let same = match (head, type_head(imp.self_ty.strip_self())) {
                (Some(a), Some(b)) => a == b,
                _ => true,
            };
            same && imp
                .methods
                .get(name)
                .is_some_and(|m| m.params.len() - usize::from(m.has_self) == n)
        })
    }

    fn type_has_method(&self, ty: &Ty, name: &str) -> bool {
        if matches!(ty.strip_self(), Ty::Str | Ty::List(_)) {
            let list = matches!(ty.strip_self(), Ty::List(_));
            return self.env.impls_with_method(name).iter().any(|&i| {
                match self.env.impls[i].self_ty.strip_self() {
                    Ty::List(_) => list,
                    Ty::Str => !list,
                    _ => false,
                }
            });
        }
        let head = |t: &Ty| match t.strip_self() {
            Ty::Struct { id, .. } => Some((0, *id)),
            Ty::Enum { id, .. } => Some((1, *id)),
            _ => None,
        };
        let Some(want) = head(ty) else {
            return false;
        };
        self.env
            .impls_with_method(name)
            .iter()
            .any(|&i| head(&self.env.impls[i].self_ty) == Some(want))
    }

    /// If `recv` has a `next(self) -> Option<T>` method (from any impl,
    /// trait or inherent), return the element type `T`. This is how a
    /// `for` loop discovers that an arbitrary value is iterable: the
    /// `Iterator<T>` trait declares exactly that method, and concrete
    /// adapter structs implement it. Returns `None` when no matching
    /// `next` method resolves to an `Option`.
    fn iterator_elem_ty(&mut self, recv: &Ty, span: &Span) -> Option<Ty> {
        if let Ty::Dyn { name, args, .. } = recv {
            if name.rsplit('.').next() == Some("Iterator") && args.len() == 1 {
                return Some(args[0].clone());
            }
        }
        let env = self.env;
        let impls_snapshot = &env.impls;
        for &idx in env.impls_with_method("next") {
            let imp = &impls_snapshot[idx];
            let Some(msig) = imp.methods.get("next") else {
                continue;
            };
            // Substitute fresh inference vars for the impl's generics, then
            // unify the impl's self type against the receiver. A successful
            // unification fixes those vars, so the substituted return type
            // becomes concrete.
            let mut subst: HashMap<ParamId, Ty> = HashMap::new();
            for p in &imp.generics {
                let v = self.infer.fresh(span.clone());
                subst.insert(p.id.clone(), Ty::Var(v));
            }
            let impl_self = substitute(&imp.self_ty, &subst);
            if self.infer.unify(&impl_self, recv, span).is_err() {
                continue;
            }
            let ret = self.infer.resolve(&substitute(&msig.ret, &subst));
            if let Ty::Option(elem) = ret.strip_self() {
                return Some((**elem).clone());
            }
        }
        None
    }

    /// `it.map(f)`, `it.to_list()`, ... on an iterator whose class has no
    /// such method: a call of the `std.iter` function for it, with the
    /// receiver first. `None` when that does not apply.
    fn iter_adapter_call(
        &mut self,
        recv: &Ty,
        name: &str,
        args: &[Expr],
        span: &Span,
    ) -> Result<Option<Ty>, RavenError> {
        let func = match name {
            "map" | "filter" | "take" | "skip" | "enumerate" | "zip" | "chain" | "take_while"
            | "flat_map" | "sorted" | "reversed" | "sorted_by_key" | "min_by_key"
            | "max_by_key" => {
                format!("__{name}")
            }
            "__enumerate_from" | "__sorted_by_key_desc" => name.to_string(),
            "to_list" | "collect" => "collect".to_string(),
            "count" | "fold" | "any" | "all" | "find" | "for_each" | "sum" | "product" | "min"
            | "max" | "position" | "nth" | "last" => name.to_string(),
            _ => return Ok(None),
        };
        let mangled = crate::resolve::stdlib::mangle_stdlib_fn("iter", &func);
        let Some(decl) = self
            .env
            .functions
            .iter()
            .find(|(_, s)| s.name == mangled)
            .map(|(d, _)| *d)
        else {
            return Ok(None);
        };
        let Some(elem) = self.iterator_elem_ty(recv, span) else {
            return Ok(None);
        };
        let Ty::Function { params, ret } =
            self.type_of_binding(&Binding::Function(decl), span, &[])?
        else {
            return Ok(None);
        };
        if params.len() != args.len() + 1 {
            return Err(RavenError::ty(
                TypeError::WrongArity {
                    func: name.to_string(),
                    expected: params.len() - 1,
                    actual: args.len(),
                },
                span.clone(),
            ));
        }
        self.unify(&params[0], recv, span)?;
        // The adapter's element type comes from the receiver now, so a
        // lambda argument and the result type see it.
        let source = self.infer.resolve(recv);
        self.infer
            .solve_iterator_links(&|t: &Ty| (*t == source).then(|| elem.clone()))?;
        self.check_fixed_args(&params[1..], args, false)?;
        self.types
            .members
            .insert(UseKey::from_span(span), super::Member::IterAdapter(mangled));
        Ok(Some(*ret))
    }

    /// Element type for a generic parameter bounded by `Iterator<T>`.
    /// Reads the parameter's recorded bounds and returns the type argument
    /// of an `Iterator` bound, which is the element type the `for` loop and
    /// `next()` calls produce once the parameter is grounded.
    fn param_iterator_elem_ty(&self, param: &ParamId) -> Option<Ty> {
        let bounds = self.param_bounds.get(param)?;
        for (name, args) in bounds {
            if name == "Iterator" {
                return args.first().cloned();
            }
        }
        None
    }

    /// Check a method call whose receiver is a `dyn Trait` value. The
    /// method must belong to the trait. Argument types are checked against
    /// the trait method's declared parameter types (with `Self` left
    /// abstract, which is sound because object-safe methods never use
    /// `Self` outside the receiver). The result is the method's return
    /// type, with any `Self` return collapsed to the trait object type so
    /// the value stays usable.
    fn check_dyn_method_call(
        &mut self,
        recv: &Ty,
        trait_name: &str,
        trait_args: &[Ty],
        method: &str,
        args: &[Expr],
        span: &Span,
    ) -> Result<Ty, RavenError> {
        // `dyn Source[int]`: the trait's own parameters take the object's
        // type arguments in the method signature.
        let sig = self
            .env
            .traits
            .values()
            .find(|t| t.name == trait_name)
            .and_then(|t| {
                let subst: HashMap<ParamId, Ty> = t
                    .generics
                    .iter()
                    .zip(trait_args.iter())
                    .map(|(p, a)| (p.id.clone(), a.clone()))
                    .collect();
                t.methods.get(method).map(|m| FnSig {
                    params: m.params.iter().map(|p| substitute(p, &subst)).collect(),
                    ret: substitute(&m.ret, &subst),
                    ..m.clone()
                })
            });
        // Every trait object prints, compares, and hashes through its
        // concrete type, whatever the trait declares.
        let sig = sig.or_else(|| {
            let (params, ret) = match method {
                "to_string" | "repr" => (vec![recv.clone()], Ty::Str),
                "equals" => (vec![recv.clone(), recv.clone()], Ty::Bool),
                "hash" => (vec![recv.clone()], Ty::Int),
                _ => return None,
            };
            Some(FnSig {
                name: method.to_string(),
                generics: Vec::new(),
                params,
                ret,
                span: span.clone(),
                has_self: true,
                variadic: false,
            })
        });
        let Some(sig) = sig else {
            if let Some(t) = self.iter_adapter_call(recv, method, args, span)? {
                return Ok(t);
            }
            return Err(RavenError::ty(
                TypeError::UndefinedMethod {
                    receiver_ty: format!("dyn {}", trait_name),
                    method: method.to_string(),
                },
                span.clone(),
            ));
        };
        let user_params: Vec<Ty> = sig
            .params
            .iter()
            .skip(usize::from(sig.has_self))
            .cloned()
            .collect();
        if user_params.len() != args.len() {
            return Err(RavenError::ty(
                TypeError::WrongArity {
                    func: method.to_string(),
                    expected: user_params.len(),
                    actual: args.len(),
                },
                span.clone(),
            ));
        }
        for (pt, arg) in user_params.iter().zip(args.iter()) {
            let a = self.check_arg(arg, pt)?;
            self.unify(pt, &a, &arg.span)?;
        }
        if is_generator_ty(&sig.ret) {
            self.types.record_generator_call(span);
        }
        Ok(sig.ret.clone())
    }

    /// Resolve a method call whose receiver has generic-parameter type
    /// `param` (for example `x.to_string()` where `x: T` and `T:
    /// ToString`). The method must be declared by one of `param`'s trait
    /// bounds. The trait method signature is the template: every `Self`
    /// (the `self` receiver and any `Self`-typed parameter or return) is
    /// substituted by `Ty::Param(param)` so argument and result types
    /// stay tied to the type parameter. The concrete impl is selected
    /// during monomorphization once `param` is known at each call site.
    fn check_bound_method_call(
        &mut self,
        param: &ParamId,
        name: &str,
        args: &[Expr],
        span: &Span,
    ) -> Result<Ty, RavenError> {
        let recv_ty = Ty::Param(param.clone());
        let bounds = self.param_bounds.get(param).cloned().unwrap_or_default();
        // Find a bound trait whose declaration carries the called method.
        // Alongside the method signature, build a substitution that maps
        // the trait's own generic parameters to the type arguments named
        // in the bound. For a bound `S: Iterator<Int>` calling `next`,
        // `Iterator`'s declared `T` maps to `Int`, so the method's return
        // `Option<T>` resolves to `Option<Int>` instead of staying
        // abstract. Without this, the trait parameter leaks out as a fresh
        // `Param` that cannot unify with the concrete element type.
        let mut found: Option<FnSig> = None;
        let mut via = String::new();
        let mut trait_subst: HashMap<ParamId, Ty> = HashMap::new();
        for (trait_name, bound_args) in &bounds {
            let trait_sig = self
                .env
                .traits
                .values()
                .find(|t| &t.name == trait_name)
                .cloned();
            let Some(trait_sig) = trait_sig else {
                continue;
            };
            let Some(msig) = trait_sig.methods.get(name).cloned() else {
                continue;
            };
            for (tp, arg) in trait_sig.generics.iter().zip(bound_args.iter()) {
                if !matches!(arg, Ty::Error) {
                    trait_subst.insert(tp.id.clone(), arg.clone());
                }
            }
            found = Some(msig);
            via = trait_name.clone();
            break;
        }
        let Some(sig) = found else {
            // The method is on no bound trait. If the parameter has no
            // bounds at all the message points at the missing bound;
            // otherwise it is a genuine "no such method" on the bounds.
            let hint = if bounds.is_empty() {
                format!(
                    "`{}` has no trait bound; add a bound such as `{}: ToString` to call methods on it",
                    param.name,
                    param.name
                )
            } else {
                let names: Vec<&str> = bounds.iter().map(|(n, _)| n.as_str()).collect();
                format!(
                    "none of the bounds `{}` on `{}` declare a method `{}`",
                    names.join(" + "),
                    param.name,
                    name
                )
            };
            return Err(RavenError::ty(
                TypeError::UndefinedMethod {
                    receiver_ty: param.name.to_string(),
                    method: name.to_string(),
                },
                span.clone(),
            )
            .with_hint(hint));
        };

        // Drop the leading `self` receiver positionally, then substitute
        // every remaining `Self` (for example the `other: Self` of
        // `equals`) with the receiver's parameter type and the trait's own
        // generic parameters with the bound's type arguments. Filtering by
        // `Self` type instead would also drop a real `Self`-typed argument.
        let rest = if sig.has_self && !sig.params.is_empty() {
            &sig.params[1..]
        } else {
            &sig.params[..]
        };
        let user_params: Vec<Ty> = rest
            .iter()
            .map(|t| substitute(&substitute_self(t, &recv_ty), &trait_subst))
            .collect();
        if user_params.len() != args.len() {
            return Err(RavenError::ty(
                TypeError::WrongArity {
                    func: name.to_string(),
                    expected: user_params.len(),
                    actual: args.len(),
                },
                span.clone(),
            ));
        }
        for (pt, arg) in user_params.iter().zip(args.iter()) {
            let a = self.check_arg(arg, pt)?;
            self.unify(pt, &a, &arg.span)?;
        }
        if is_generator_ty(&sig.ret) {
            self.types.record_generator_call(span);
        }
        if self.env.trait_method_shadowed(&via, name) {
            let alt = super::env::trait_method_name(name, &via);
            self.types.record_method_rename(span, &alt);
        }
        Ok(substitute(
            &substitute_self(&sig.ret, &recv_ty),
            &trait_subst,
        ))
    }

    /// `C.K` where `K` is a field of class `C`: a field belongs to each
    /// instance, so this is an error rather than a read.
    fn class_field_read(&self, class: &Ty, name: &str, span: &Span) -> Result<(), RavenError> {
        let Ty::Struct {
            id, name: sname, ..
        } = class
        else {
            return Ok(());
        };
        let Some((_, fty)) = self.env.structs.get(id).and_then(|s| s.field(name)) else {
            return Ok(());
        };
        Err(RavenError::ty(
            TypeError::Custom(format!(
                "`{name}` is a field of `{sname}`, so it belongs to each instance and cannot be read as `{sname}.{name}`"
            )),
            span.clone(),
        )
        .with_hint(format!(
            "for a class constant, declare it with `let`: `let {name}: {fty} = ...`"
        )))
    }

    fn check_field(&mut self, receiver: &Expr, name: &str, span: &Span) -> Result<Ty, RavenError> {
        // `EnumName.Variant` constructs a variant. Intercept before
        // checking the receiver as a value: a bare enum name is a type,
        // not a value, so `check_expr(receiver)` cannot type it.
        if let Some(ty) = self.try_enum_variant_ctor(receiver, name, span)? {
            return Ok(ty);
        }
        // `Type.method` as a value.
        if let Some(type_ref) = self.type_ref_receiver(receiver)? {
            if let Some(sig) = self.method_sig(&type_ref, name) {
                self.record(&receiver.span, type_ref.clone());
                let has_self = sig.has_self;
                self.types.members.insert(
                    UseKey::from_span(span),
                    super::Member::MethodRef {
                        method: name.to_string(),
                        self_ty: type_ref.clone(),
                        has_self,
                    },
                );
                let mut params = sig.params.clone();
                if has_self {
                    params[0] = type_ref;
                }
                return Ok(Ty::Function {
                    params,
                    ret: Box::new(sig.ret),
                });
            }
            self.class_field_read(&type_ref, name, span)?;
        } else {
            let mut inner = receiver;
            while let ExprKind::Paren(e) = &inner.kind {
                inner = e;
            }
            let class = match &inner.kind {
                ExprKind::SelfUpper => self.self_ty.clone(),
                ExprKind::Ident { .. } if !std::ptr::eq(inner, receiver) => {
                    self.type_ref_receiver(inner)?
                }
                _ => None,
            };
            if let Some(class) = class {
                self.class_field_read(&class, name, span)?;
            }
        }
        let recv = self.check_receiver(receiver)?;
        let recv_resolved = self.infer.resolve(&recv);
        let stripped = recv_resolved.strip_self().clone();
        let whole = stripped.clone();
        match stripped {
            Ty::Struct {
                id,
                name: sname,
                args,
            } => {
                let sig = self
                    .env
                    .structs
                    .get(&id)
                    .cloned()
                    .ok_or_else(|| ty_custom("struct signature missing", span))?;
                // Build substitution from declared generics to args.
                let mut subst: HashMap<ParamId, Ty> = HashMap::new();
                for (p, a) in sig.generics.iter().zip(args.iter()) {
                    subst.insert(p.id.clone(), a.clone());
                }
                self.check_private(name, &sig.span, &sname, span)?;
                match sig.field(name) {
                    Some((_, ty)) => Ok(substitute(ty, &subst)),
                    None => {
                        let getter = format!("__getter_{name}");
                        if let Some(g) = self.method_sig(&whole, &getter) {
                            self.types
                                .members
                                .insert(UseKey::from_span(span), super::Member::Get(getter));
                            return Ok(g.ret);
                        }
                        if let Some(m) = self.method_sig(&whole, name).filter(|m| m.has_self) {
                            self.types.members.insert(
                                UseKey::from_span(span),
                                super::Member::Bound(name.to_string()),
                            );
                            return Ok(Ty::Function {
                                params: m.params[1..].to_vec(),
                                ret: Box::new(m.ret),
                            });
                        }
                        Err(RavenError::ty(
                            TypeError::UndefinedField {
                                struct_name: sname,
                                field: name.to_string(),
                            },
                            span.clone(),
                        ))
                    }
                }
            }
            Ty::Enum { name: ename, .. } => Err(RavenError::ty(
                TypeError::Custom(format!(
                    "enum variant access `{}.{}` is parsed but not yet supported as field syntax; use a `match`",
                    ename, name
                )),
                span.clone(),
            )),
            Ty::Error => Ok(Ty::Error),
            Ty::List(elem) => {
                let arity = match &receiver.kind {
                    ExprKind::Ident { name: tmp, .. } => destructure_arity(tmp),
                    _ => None,
                };
                let index = name.strip_prefix('_').and_then(|i| i.parse::<i64>().ok());
                match (arity, index) {
                    (Some(n), Some(index)) => {
                        self.types.members.insert(
                            UseKey::from_span(span),
                            super::Member::ListItem {
                                index,
                                check: (index == 0).then_some(n as i64),
                            },
                        );
                        Ok(*elem)
                    }
                    _ => Err(RavenError::ty(
                        TypeError::Custom(format!(
                            "type `{}` has no field `{}`",
                            Ty::List(elem),
                            name
                        )),
                        span.clone(),
                    )),
                }
            }
            other => Err(RavenError::ty(
                TypeError::UndefinedField {
                    struct_name: other.to_string(),
                    field: name.to_string(),
                },
                span.clone(),
            )),
        }
    }

    /// The setter method for `receiver.name = v`, when the receiver's class
    /// has no field `name` but a `set name` accessor.
    fn property_setter(&mut self, receiver: &Expr, name: &str) -> Option<String> {
        let t = self.check_receiver(receiver).ok()?;
        let t = self.infer.resolve(&t);
        if !matches!(t.strip_self(), Ty::Struct { .. }) || self.field_ty(&t, name).is_some() {
            return None;
        }
        let setter = format!("__setter_{name}");
        self.method_sig(&t, &setter).map(|_| setter)
    }

    /// The type of field `name` on the class value type `recv`.
    fn field_ty(&self, recv: &Ty, name: &str) -> Option<Ty> {
        let Ty::Struct { id, args, .. } = recv.strip_self() else {
            return None;
        };
        let sig = self.env.structs.get(id)?;
        let subst: HashMap<ParamId, Ty> = sig
            .generics
            .iter()
            .zip(args.iter())
            .map(|(p, a)| (p.id.clone(), a.clone()))
            .collect();
        sig.field(name).map(|(_, t)| substitute(t, &subst))
    }

    /// The signature of method `name` on type `recv` (impl type parameters
    /// bound from `recv`), when one impl has it.
    pub(crate) fn method_sig(&self, recv: &Ty, name: &str) -> Option<FnSig> {
        let recv = recv.strip_self();
        let mut found: Option<FnSig> = None;
        for &idx in self.env.impls_with_method(name) {
            let imp = &self.env.impls[idx];
            let params: Vec<&ParamId> = imp.generics.iter().map(|g| &g.id).collect();
            let mut subst: HashMap<ParamId, Ty> = HashMap::new();
            if !match_impl_ty(imp.self_ty.strip_self(), recv, &params, &mut subst) {
                continue;
            }
            let m = &imp.methods[name];
            if !m.generics.is_empty() {
                return None;
            }
            self.env.demand_impl(idx);
            let sig = FnSig {
                params: m.params.iter().map(|p| substitute(p, &subst)).collect(),
                ret: substitute(&m.ret, &subst),
                ..m.clone()
            };
            if found.is_none() {
                found = Some(sig);
            }
        }
        found
    }

    /// A field or method whose name starts with one `_` is private to the
    /// module that declares the class.
    fn check_private(
        &self,
        name: &str,
        decl: &Span,
        class: &str,
        span: &Span,
    ) -> Result<(), RavenError> {
        if !name.starts_with('_') || name.starts_with("__") {
            return Ok(());
        }
        let file = |s: &Span| match s.interpolation_origin() {
            Some((f, _)) => f,
            None => (*s.file).clone(),
        };
        let (here, there) = (file(span), file(decl));
        let generated = |f: &std::path::PathBuf| f.to_string_lossy().starts_with('<');
        // Code the compiler writes into a user's file may reach into the
        // standard library; the user's own code may not.
        let tuple = class
            .strip_prefix("Tuple")
            .is_some_and(|n| n.parse::<u8>().is_ok());
        let lowered =
            there.to_string_lossy().starts_with("<bundled>") && (tuple || span.copy_id() != 0);
        let derived = generated(&there) && !there.to_string_lossy().starts_with("<bundled>");
        if generated(&here) || lowered || derived || here == there {
            return Ok(());
        }
        let shown = match class.rsplit('.').next().unwrap_or(class) {
            "Map" => "dict",
            "Set" => "set",
            c => c,
        };
        Err(RavenError::ty(
            TypeError::Custom(format!(
                "`{name}` is private to the module that declares `{shown}`"
            )),
            span.clone(),
        )
        .with_hint("a name that starts with `_` is only visible in its own module"))
    }

    /// A private field given a value by a constructor call written in
    /// another module, including a standard library class's.
    fn check_private_init(
        &self,
        field: &str,
        value: &Span,
        decl: &Span,
        class: &str,
    ) -> Result<(), RavenError> {
        // Tuple items are the fields `_0`, `_1`, ...
        let tuple_item = class
            .strip_prefix("Tuple")
            .is_some_and(|n| n.parse::<u8>().is_ok());
        if !field.starts_with('_') || field.starts_with("__") || tuple_item {
            return Ok(());
        }
        let file = |s: &Span| match s.interpolation_origin() {
            Some((f, _)) => f,
            None => (*s.file).clone(),
        };
        let (here, there) = (file(value), file(decl));
        if here.to_string_lossy().starts_with('<') || here == there {
            return Ok(());
        }
        Err(RavenError::ty(
            TypeError::Custom(format!(
                "`{field}` is private to the module that declares `{}`",
                class.rsplit('.').next().unwrap_or(class)
            )),
            value.clone(),
        )
        .with_hint("a field that starts with `_` can only be set in its own module; build the value with a function from that module, or leave the field out if it has a default"))
    }

    /// If `receiver` is a bare enum name and `name` is one of its
    /// variants, return the type produced by constructing it.
    ///
    /// A unit variant yields the enum type directly. A payload variant
    /// yields a function type whose parameters are the payload types and
    /// whose result is the enum type, so the surrounding `check_call`
    /// applies the arguments. For a generic enum the declared generic
    /// parameters become fresh inference variables, solved by unification
    /// against the argument types and the surrounding expected type.
    ///
    /// Returns `None` when the receiver is not an enum name, so ordinary
    /// struct field access is left untouched.
    fn try_enum_variant_ctor(
        &mut self,
        receiver: &Expr,
        name: &str,
        span: &Span,
    ) -> Result<Option<Ty>, RavenError> {
        let ExprKind::Ident { .. } = &receiver.kind else {
            return Ok(None);
        };
        let Some(Binding::Enum(id)) = self.resolved.binding(&receiver.span) else {
            return Ok(None);
        };
        let sig = self
            .env
            .enums
            .get(&id)
            .cloned()
            .ok_or_else(|| ty_custom("enum signature missing", span))?;
        let Some((_, variant)) = sig.variant(name) else {
            // Not a variant: this may be an associated function call on the
            // enum (for example a derived `Shape.from_json(j)`). Fall through
            // so associated-function resolution can try; it reports its own
            // error if no such function exists.
            return Ok(None);
        };
        // Fresh inference variables for the enum's generic parameters.
        let args = self.instantiate_type_args(&sig.generics, &[], span, &sig.name)?;
        let mut subst: HashMap<ParamId, Ty> = HashMap::new();
        for (p, a) in sig.generics.iter().zip(args.iter()) {
            subst.insert(p.id.clone(), a.clone());
        }
        let enum_ty = Ty::Enum {
            id,
            name: sig.name.clone(),
            args,
        };
        match &variant.payload {
            VariantPayloadSig::Unit => Ok(Some(enum_ty)),
            VariantPayloadSig::Tuple(tys) => {
                let params = tys.iter().map(|t| substitute(t, &subst)).collect();
                Ok(Some(Ty::Function {
                    params,
                    ret: Box::new(enum_ty),
                }))
            }
            VariantPayloadSig::Struct(_) => Err(RavenError::ty(
                TypeError::Custom(format!(
                    "variant `{}` has named fields; construct it with positional arguments in field order",
                    name
                )),
                span.clone(),
            )),
        }
    }

    fn check_index(
        &mut self,
        receiver: &Expr,
        index: &Expr,
        span: &Span,
    ) -> Result<Ty, RavenError> {
        let recv = self.check_receiver(receiver)?;
        let rt = self.infer.resolve(&recv);
        // `t[0]` and `t[-1]` on a tuple read the item at that position.
        if let Ty::Struct { name, args, .. } = rt.strip_self() {
            let arity = name
                .strip_prefix("Tuple")
                .and_then(|n| n.parse::<usize>().ok());
            let literal = match &index.kind {
                ExprKind::Int(i) => Some(*i),
                ExprKind::Unary {
                    op: crate::ast::UnaryOp::Neg,
                    operand,
                } => match operand.kind {
                    ExprKind::Int(i) => Some(-i),
                    _ => None,
                },
                _ => None,
            };
            if let (Some(n), Some(i)) = (arity.filter(|&n| n == args.len()), literal) {
                let at = if i < 0 { i + n as i64 } else { i };
                if at < 0 || at >= n as i64 {
                    return Err(RavenError::ty(
                        TypeError::Custom(format!(
                            "index {i} is out of range for a tuple of {n} items"
                        )),
                        index.span.clone(),
                    ));
                }
                self.record(&index.span, Ty::Int);
                self.types.members.insert(
                    UseKey::from_span(span),
                    super::Member::TupleItem(format!("_{at}")),
                );
                return Ok(args[at as usize].clone());
            }
            let same = args
                .iter()
                .all(|a| self.infer.resolve(a) == self.infer.resolve(&args[0]));
            if arity.is_some() && same {
                let idx = self.check_expr(index)?;
                self.unify(&Ty::Int, &idx, &index.span)?;
                self.types.members.insert(
                    UseKey::from_span(span),
                    super::Member::ViaList {
                        convert: "__fields".into(),
                        elem: args[0].clone(),
                    },
                );
                return Ok(args[0].clone());
            }
            if arity.is_some() && !same {
                return Err(RavenError::ty(
                    TypeError::Custom(format!("cannot index into `{}` with a computed position", rt)),
                    index.span.clone(),
                )
                .with_hint("a tuple's items can have different types, so the position must be a number written out, like `t[0]`"));
            }
        }
        // `s[i]` on a `str` is the `index` method from std.string, which
        // counts characters.
        if matches!(
            rt.strip_self(),
            Ty::Struct { .. } | Ty::Enum { .. } | Ty::Str
        ) && self.type_has_method(rt.strip_self(), "index")
        {
            self.in_subscript = true;
            let t =
                self.check_method_call(receiver, "index", &[], std::slice::from_ref(index), span);
            self.in_subscript = false;
            let t = t?;
            self.types.record_operator(span);
            return Ok(t);
        }
        let idx = self.check_expr(index)?;
        self.unify(&Ty::Int, &idx, &index.span)?;
        let recv_resolved = self.infer.resolve(&recv);
        match recv_resolved.strip_self() {
            Ty::List(t) => Ok(*t.clone()),
            Ty::Str => Err(RavenError::ty(
                TypeError::Custom("cannot index into a `str`".to_string()),
                span.clone(),
            )
            .with_hint("`s[i]` needs std.string, which provides `str.index`")),
            Ty::Error => Ok(Ty::Error),
            Ty::Var(_) => {
                // Unify the receiver with a list of fresh element type.
                let elem = Ty::Var(self.infer.fresh(span.clone()));
                let list_ty = Ty::List(Box::new(elem.clone()));
                self.unify(&list_ty, &recv, &receiver.span)?;
                Ok(elem)
            }
            other => Err(RavenError::ty(
                TypeError::Custom(format!("cannot index into `{}`", other)),
                span.clone(),
            )),
        }
    }

    fn check_if(
        &mut self,
        cond: &Expr,
        then_branch: &Block,
        else_branch: Option<&ElseBranch>,
        span: &Span,
    ) -> Result<Ty, RavenError> {
        let discard = std::mem::take(&mut self.discard_value);
        self.check_cond(cond)?;
        let outer = std::mem::take(&mut self.diverges);
        let t = self.check_block(then_branch)?;
        let then_div = std::mem::take(&mut self.diverges);
        let e = match else_branch {
            // An `if` without `else` cannot produce a value on every path, so
            // it is a unit expression. The then branch is still checked and
            // evaluated for side effects, but its trailing value is discarded.
            None => {
                self.diverges = outer;
                return Ok(Ty::Unit);
            }
            Some(ElseBranch::If(expr)) => {
                // An `else if` chain is a statement all the way down.
                self.discard_value = discard;
                self.check_expr(expr)?
            }
            Some(ElseBranch::Block(b)) => self.check_block(b)?,
        };
        let else_div = self.diverges;
        self.diverges = outer || (then_div && else_div);
        // A branch with no value (an `else if` chain without a final `else`,
        // or an empty block) makes the whole `if` a unit expression.
        let unit_branch = matches!(self.infer.resolve(&t), Ty::Unit)
            || matches!(self.infer.resolve(&e), Ty::Unit);
        if discard || unit_branch {
            self.link_branches(&[t, e], span);
            return Ok(Ty::Unit);
        }
        if let Some(c) = self.class_join(&t, &e) {
            return Ok(c);
        }
        self.unify(&t, &e, span)?;
        Ok(self.infer.resolve(&t))
    }

    /// The nearest common base class of two different class types.
    fn class_join(&self, a: &Ty, b: &Ty) -> Option<Ty> {
        let (Ty::Struct { id: x, .. }, Ty::Struct { id: y, .. }) = (
            self.infer.resolve(a).strip_self().clone(),
            self.infer.resolve(b).strip_self().clone(),
        ) else {
            return None;
        };
        if x == y {
            return None;
        }
        let c = self.env.common_base(x, y)?;
        Some(Ty::Struct {
            id: c,
            name: self.env.structs[&c].name.clone(),
            args: Vec::new(),
        })
    }

    /// Connect the types of branches whose value is not used where they are
    /// compatible, so `Some(1)` in one branch still types a `None` in another,
    /// while incompatible branches are allowed. Unit branches are skipped.
    fn link_branches(&mut self, tys: &[Ty], span: &Span) {
        let mut first: Option<Ty> = None;
        for t in tys {
            if matches!(self.infer.resolve(t), Ty::Unit) {
                continue;
            }
            match &first {
                None => first = Some(t.clone()),
                Some(f) => {
                    let f = f.clone();
                    let _ = self.unify(&f, t, span);
                }
            }
        }
    }

    fn check_match(
        &mut self,
        scrutinee: &Expr,
        arms: &[crate::ast::MatchArm],
        span: &Span,
    ) -> Result<Ty, RavenError> {
        let discard = std::mem::take(&mut self.discard_value);
        let scrut_ty = self.check_expr(scrutinee)?;
        // Resolve the scrutinee type up front. A nested match binds its
        // scrutinee to an inference variable that is already solved by the time
        // the inner match runs (the inner `v` of `match opt { Some(v) -> match v
        // { ... } }`). Without resolving, the patterns are bound against the
        // bare variable, so a payload binding like `Str(s)` gets a fresh
        // variable instead of its real type and the arms fail to infer, and the
        // exhaustiveness check finds no constructors and wrongly flags the first
        // arm as a catch-all that shadows the rest.
        let scrut_stripped = self.infer.resolve(scrut_ty.strip_self());

        let mut arm_tys: Vec<(Ty, Span)> = Vec::new();
        let outer = std::mem::take(&mut self.diverges);
        let mut all_div = !arms.is_empty();

        for arm in arms {
            // Each arm gets its own pattern bindings.
            let mut arm_locals = self.locals.clone();
            pattern::bind(&arm.pattern, &scrut_stripped, self.env, &mut arm_locals)?;
            let saved_locals = std::mem::replace(&mut self.locals, arm_locals);

            if let Some(g) = &arm.guard {
                let gt = self.check_expr(g)?;
                self.unify(&Ty::Bool, &gt, &g.span)?;
            }

            self.diverges = false;
            let body_ty = self.check_expr(&arm.body)?;
            all_div &= self.diverges;
            self.locals = saved_locals;

            arm_tys.push((body_ty, arm.span.clone()));
        }

        self.diverges = outer || all_div;
        // A guarded arm only matches when its guard holds, so it does not
        // cover its pattern; it can still be unreachable.
        let checked: Vec<super::match_check::Arm> = arms
            .iter()
            .map(|a| super::match_check::Arm {
                pattern: &a.pattern,
                guarded: a.guard.is_some(),
            })
            .collect();
        let scrut = self.infer.resolve(&scrut_stripped);
        super::match_check::check(&scrut, &checked, span, self.env)?;
        // A statement match discards its value, and an arm with no value makes
        // the whole match unit wherever that arm sits; either way the other
        // arms are still linked where compatible. Otherwise every arm must
        // agree.
        let any_unit = arm_tys
            .iter()
            .any(|(t, _)| matches!(self.infer.resolve(t), Ty::Unit));
        if discard || any_unit {
            let tys: Vec<Ty> = arm_tys.iter().map(|(t, _)| t.clone()).collect();
            self.link_branches(&tys, span);
            return Ok(Ty::Unit);
        }
        let mut result: Option<Ty> = None;
        for (t, at) in &arm_tys {
            result = Some(match result.take() {
                None => t.clone(),
                Some(prev) => {
                    if let Some(c) = self.class_join(&prev, t) {
                        c
                    } else {
                        self.unify(&prev, t, at)?;
                        self.infer.resolve(&prev)
                    }
                }
            });
        }
        Ok(result.unwrap_or(Ty::Unit))
    }

    fn check_lambda(
        &mut self,
        params: &[crate::ast::LambdaParam],
        ret: Option<&crate::ast::Type>,
        body: &LambdaBody,
        params_inferred: bool,
        _span: &Span,
    ) -> Result<Ty, RavenError> {
        let _ = params_inferred;
        let hint = self.lambda_hint.take().filter(|h| h.len() == params.len());
        let mut param_tys = Vec::with_capacity(params.len());
        for (i, p) in params.iter().enumerate() {
            let t = match &p.ty {
                Some(t) => self.resolve_ast_ty(t)?,
                None => match hint.as_ref().map(|h| self.infer.resolve(&h[i])) {
                    Some(h) => h,
                    None => Ty::Var(self.infer.fresh(p.span.clone())),
                },
            };
            self.locals.insert(BindingKey::param(&p.span), t.clone());
            param_tys.push(t);
        }
        let declared_ret = match ret {
            Some(t) => Some(self.resolve_ast_ty(t)?),
            None => None,
        };
        // A lambda is its own function: an enclosing loop does not extend into
        // it, so `break`/`continue` in the body are outside any loop. Check the
        // body with a fresh loop stack, then restore the caller's.
        let saved_loops = std::mem::take(&mut self.loop_kinds);
        let saved_breaks = std::mem::take(&mut self.loop_breaks);
        let saved_div = std::mem::take(&mut self.diverges);
        let ret_ty = match &declared_ret {
            Some(d) => d.clone(),
            None => Ty::Var(self.infer.fresh(_span.clone())),
        };
        let saved_ret = std::mem::replace(&mut self.return_ty, ret_ty.clone());
        let body_ty = match body {
            LambdaBody::Block(b) => self.check_block(b),
            LambdaBody::Expr(e) => self.check_expr(e),
        };
        self.loop_kinds = saved_loops;
        self.loop_breaks = saved_breaks;
        self.return_ty = saved_ret;
        let body_div = std::mem::replace(&mut self.diverges, saved_div);
        let body_ty = body_ty?;
        let body_span = match body {
            LambdaBody::Block(b) => &b.span,
            LambdaBody::Expr(e) => &e.span,
        };
        let block_without_tail = matches!(body, LambdaBody::Block(b) if b.trailing.is_none());
        let unit_block = matches!(body, LambdaBody::Block(_))
            && matches!(
                declared_ret.as_ref().map(|d| d.strip_self()),
                Some(Ty::Unit)
            );
        if !unit_block {
            let unit_tail = matches!(body, LambdaBody::Block(_))
                && matches!(self.infer.resolve(&body_ty), Ty::Unit);
            if (block_without_tail || unit_tail) && !body_div {
                let resolved = self.infer.resolve(&ret_ty);
                if !matches!(resolved, Ty::Unit | Ty::Var(_) | Ty::Error) {
                    self.errors.push(missing_return(&resolved, body_span));
                } else {
                    self.unify(&ret_ty, &Ty::Unit, body_span)?;
                }
            } else {
                self.unify(&ret_ty, &body_ty, body_span)?;
            }
        }
        let final_ret = self.infer.resolve(&ret_ty);
        Ok(Ty::Function {
            params: param_tys,
            ret: Box::new(final_ret),
        })
    }

    fn check_struct_lit(
        &mut self,
        name: &str,
        generics: &[crate::ast::Type],
        fields: &[FieldInit],
        span: &Span,
    ) -> Result<Ty, RavenError> {
        let hint = self.cur_hint.take();
        // Look up the struct binding the resolver recorded under the
        // literal's span (resolver binds the literal's whole span to
        // the struct decl).
        let binding = self.resolved.binding(span).ok_or_else(|| {
            RavenError::ty(
                TypeError::Custom(format!("class `{}` is not in scope", name)),
                span.clone(),
            )
        })?;
        let id = match binding {
            Binding::Struct(id) => id,
            _ => {
                return Err(RavenError::ty(
                    TypeError::Custom(format!("`{}` is not a class", name)),
                    span.clone(),
                ));
            }
        };
        let sig = self
            .env
            .structs
            .get(&id)
            .cloned()
            .ok_or_else(|| ty_custom("struct signature missing", span))?;
        if !sig.abstract_methods.is_empty() {
            let list: Vec<String> = sig
                .abstract_methods
                .iter()
                .map(|m| format!("`{m}`"))
                .collect();
            return Err(RavenError::ty(
                TypeError::Custom(format!(
                    "`{}` is abstract (no body for {}), so it cannot be built",
                    sig.name.rsplit('.').next().unwrap_or(&sig.name),
                    list.join(", ")
                )),
                span.clone(),
            )
            .with_hint("build a subclass that implements every abstract method"));
        }

        // Instantiate the struct's generic parameters with fresh
        // inference variables, so each field type can be substituted.
        let mut subst: HashMap<ParamId, Ty> = HashMap::new();
        for p in &sig.generics {
            let v = self.infer.fresh(span.clone());
            for b in &p.bounds {
                self.infer.add_bound(v, b.clone(), span.clone());
            }
            subst.insert(p.id.clone(), Ty::Var(v));
        }
        if !generics.is_empty() {
            if generics.len() != sig.generics.len() {
                return Err(ty_custom(
                    &format!(
                        "`{}` takes {} type argument(s), found {}",
                        sig.name.rsplit('.').next().unwrap_or(&sig.name),
                        sig.generics.len(),
                        generics.len()
                    ),
                    span,
                ));
            }
            for (p, g) in sig.generics.iter().zip(generics) {
                let t = self.resolve_ast_ty(g)?;
                if let Some(v) = subst.get(&p.id).cloned() {
                    self.infer.unify(&t, &v, span)?;
                }
            }
        }
        // An expected `(dyn Shape, int)` fixes the type arguments up front,
        // so a field value converts to the trait object.
        if let Some(Ty::Struct { id: hid, args, .. }) = hint.as_ref().map(|h| h.strip_self()) {
            if *hid == id && args.len() == sig.generics.len() {
                for (p, a) in sig.generics.iter().zip(args) {
                    if let Some(v) = subst.get(&p.id) {
                        let _ = self.infer.unify(a, v, span);
                    }
                }
            }
        }

        let mut seen = std::collections::HashSet::new();
        for fi in fields {
            self.check_private_init(&fi.name, &fi.value.span, &sig.span, &sig.name)?;
            let (_, field_ty) = sig.field(&fi.name).ok_or_else(|| {
                RavenError::ty(
                    TypeError::UndefinedField {
                        struct_name: sig.name.clone(),
                        field: fi.name.clone(),
                    },
                    fi.span.clone(),
                )
            })?;
            let field_ty_inst = substitute(field_ty, &subst);
            let value_ty = self.check_arg(&fi.value, &field_ty_inst)?;
            // An integer-class C FFI field (`CInt`, `CLong`, `CSize`)
            // accepts a native `Int` literal, the same coercion a C call
            // applies, so a `@repr(C)` struct can be built with plain
            // integer literals (`Point { x: 3, y: 4 }`). The back end
            // reduces the i64 to the field's C width at the boundary.
            let resolved_field = self.infer.resolve(&field_ty_inst);
            let resolved_value = self.infer.resolve(&value_ty);
            if is_int_ffi(resolved_field.strip_self())
                && matches!(resolved_value.strip_self(), Ty::Int)
            {
                seen.insert(fi.name.clone());
                continue;
            }
            // A floating C FFI field (`CFloat`, `CDouble`) accepts a native
            // `Float` literal, the same coercion a C call applies. The back
            // end narrows an f64 to f32 for a `CFloat` field at the boundary.
            if is_float_ffi(resolved_field.strip_self())
                && matches!(resolved_value.strip_self(), Ty::Float)
            {
                seen.insert(fi.name.clone());
                continue;
            }
            self.unify(&field_ty_inst, &value_ty, &fi.value.span)?;
            seen.insert(fi.name.clone());
        }
        let missing: Vec<&str> = sig
            .fields
            .iter()
            .filter_map(|f| {
                if seen.contains(&f.name) {
                    None
                } else {
                    Some(f.name.as_str())
                }
            })
            .collect();
        if !missing.is_empty() {
            return Err(RavenError::ty(
                TypeError::Custom(format!(
                    "class `{}` is missing field(s): {}",
                    sig.name,
                    missing.join(", ")
                )),
                span.clone(),
            ));
        }
        // Build the type with the inference variables in the args list.
        let args: Vec<Ty> = sig
            .generics
            .iter()
            .map(|p| subst.get(&p.id).cloned().unwrap_or(Ty::Error))
            .collect();
        Ok(Ty::Struct {
            id,
            name: sig.name.clone(),
            args,
        })
    }

    /// Warn when `e` is `int / int` used only as text: since 3.9 `/` gives a
    /// float there, so code written for the old integer result prints
    /// `2.5` or `3.0` without any type error.
    fn warn_int_div_as_text(&mut self, e: &Expr) {
        let mut e = e;
        while let ExprKind::Paren(inner) = &e.kind {
            e = inner;
        }
        let ExprKind::Binary {
            op: BinaryOp::Div,
            lhs,
            rhs,
        } = &e.kind
        else {
            return;
        };
        if e.span.file.starts_with("<bundled>") {
            return;
        }
        let is_int = |s: &Self, x: &Expr| {
            s.types
                .types
                .get(&UseKey::from_span(&x.span))
                .is_some_and(|t| matches!(s.infer.resolve(t).strip_self(), Ty::Int))
        };
        if is_int(self, lhs) && is_int(self, rhs) {
            crate::error::warn(crate::error::Warning::new(
                "`/` on two ints gives a float, so this shows a decimal point",
                e.span.clone(),
                "use `a div b` for integer division, or `a.as_float() / b` to keep the float",
            ));
        }
    }

    fn record(&mut self, span: &Span, ty: Ty) {
        let key = UseKey::from_span(span);
        self.recorded.push(key.clone());
        self.types.types.insert(key, ty);
    }

    fn record_type_args(&mut self, span: &Span, args: Vec<Ty>) {
        self.types.record_type_args(span, args);
    }

    /// Type an interpolated string literal. The whole literal has type
    /// `String`. Every embedded `${expr}` must resolve to a type that can
    /// be converted to a string. The built-in scalars (`String`, `Int`,
    /// `Bool`, `Float`, `Char`) convert through their per-type runtime
    /// rendering; any other type converts through its `ToString` impl, so
    /// a user struct that implements `ToString` interpolates. A type with
    /// neither is rejected with a hint to implement `ToString`.
    ///
    /// Each embedded expression is checked through `check_expr`, which
    /// records its resolved type under its (synthetic, per-fragment)
    /// span so HIR lowering can pick the right conversion.
    fn check_interpolated_string(&mut self, fragments: &[StrFragment]) -> Result<Ty, RavenError> {
        for frag in fragments {
            let StrFragment::Expr(e) = frag else {
                continue;
            };
            let ty = self.check_expr(e)?;
            self.warn_int_div_as_text(e);
            let resolved = self.infer.resolve(&ty);
            let stripped = resolved.strip_self();
            if matches!(stripped, Ty::Error) {
                // Eat the cascade; an earlier error was already reported.
                continue;
            }
            // The built-in scalars convert through their dedicated runtime
            // rendering. Any other type must implement `ToString`.
            if is_interpolatable(stripped) {
                continue;
            }
            // The integer C FFI types widen to `Int` and render through the
            // `Int` to-string path (HIR lowering inserts the cast). The
            // float C FFI types render through the `Float` path.
            if is_int_ffi(stripped) || is_float_ffi(stripped) {
                continue;
            }
            if let Ty::Param(p) = stripped {
                let ok = self
                    .param_bounds
                    .get(p)
                    .map(|bs| bs.iter().any(|(name, _)| name == "ToString"))
                    .unwrap_or(false);
                if ok {
                    continue;
                }
            } else if self.implements_trait(stripped, "ToString") {
                continue;
            } else if stripped.has_var() {
                self.deferred_to_string
                    .push((resolved.clone(), e.span.clone()));
                continue;
            }
            return Err(RavenError::ty(
                TypeError::Custom(format!(
                    "values of type `{}` cannot be interpolated into a string",
                    resolved
                )),
                e.span.clone(),
            )
            .with_hint(format!(
                "implement `ToString` for `{}` to interpolate it, or convert it to a `str` first",
                resolved
            )));
        }
        Ok(Ty::Str)
    }
}

/// True when a value of type `ty` can be interpolated into a string via
/// a known per-type conversion. The set is kept in sync with the runtime
/// `raven_*_to_string` conversions wired up in codegen.
/// `self`, maybe in parentheses.
fn is_self(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::SelfLower => true,
        ExprKind::Paren(inner) => is_self(inner),
        _ => false,
    }
}

fn is_interpolatable(ty: &Ty) -> bool {
    matches!(ty, Ty::Str | Ty::Int | Ty::Bool | Ty::Float | Ty::Char)
}

/// Replace every `Self` placeholder in `ty` with `target`. Used when a
/// trait method signature is applied to a generic-parameter receiver: a
/// `Self`-typed parameter or return becomes the receiver's type. Walks
/// the type structurally so a `Self` nested in `Option<Self>` and the
/// like is substituted too.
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
        other => other.clone(),
    }
}

/// Type rules for binary operators. Exposed so the assignment helper
/// can reuse the table.
pub fn check_binary(l: &Ty, r: &Ty, op: BinaryOp, span: &Span) -> Result<Ty, RavenError> {
    use BinaryOp::*;
    if l.is_error() || r.is_error() {
        return Ok(Ty::Error);
    }
    let ls = l.strip_self();
    let rs = r.strip_self();
    match op {
        In | NotIn | Is | IsNot | Pow => {
            unreachable!("membership, `is`, and `**` are desugared after parsing")
        }
        // `/` is true division: it gives a float even for two ints. An int
        // mixed with a float is promoted to float, as in Python.
        Div => match (ls, rs) {
            (Ty::Int | Ty::Float, Ty::Int | Ty::Float) => Ok(Ty::Float),
            (a, b) if is_int_ffi(a) && (a == b || *b == Ty::Int) => Ok(Ty::Float),
            (Ty::Int, b) if is_int_ffi(b) => Ok(Ty::Float),
            (a, Ty::Float) | (Ty::Float, a) if is_float_ffi(a) => Ok(Ty::Float),
            _ => Err(binary_op_error(
                op,
                ls,
                rs,
                "int, float, and two matching C integer types",
                span,
            )),
        },
        Add | Sub | Mul | FloorDiv | Mod => match (ls, rs) {
            (Ty::Int, Ty::Int) => Ok(Ty::Int),
            (Ty::Str, Ty::Str) if op == Add => Ok(Ty::Str),
            (Ty::Float, Ty::Float) | (Ty::Int, Ty::Float) | (Ty::Float, Ty::Int) => Ok(Ty::Float),
            // Arithmetic on two equal integer C FFI types stays in that
            // type (the back end emits the op at the type's machine
            // width). This lets an FFI callback such as a `qsort`
            // comparator compute `load<CInt>(a) - load<CInt>(b)` directly.
            (a, b) if is_int_ffi(a) && a == b => Ok(a.clone()),
            // A C number mixed with a native one widens to the native type.
            (a, Ty::Int) | (Ty::Int, a) if is_int_ffi(a) => Ok(Ty::Int),
            (a, Ty::Float) | (Ty::Float, a) if is_float_ffi(a) => Ok(Ty::Float),
            _ => Err(binary_op_error(
                op,
                ls,
                rs,
                "int, float, and two matching C integer types",
                span,
            )),
        },
        Eq | Ne => {
            let mixed_c = |a: &Ty, b: &Ty| {
                (is_int_ffi(a) && *b == Ty::Int)
                    || (is_float_ffi(a) && *b == Ty::Float)
                    || (*a == Ty::Int && *b == Ty::Float)
            };
            if assignable(ls, rs) || assignable(rs, ls) || mixed_c(ls, rs) || mixed_c(rs, ls) {
                Ok(Ty::Bool)
            } else {
                Err(RavenError::ty(
                    TypeError::TypeMismatch {
                        expected: format!("{}", ls),
                        actual: format!("{}", rs),
                    },
                    span.clone(),
                ))
            }
        }
        Lt | Le | Gt | Ge => match (ls, rs) {
            (Ty::Int | Ty::Float, Ty::Int | Ty::Float)
            | (Ty::Char, Ty::Char)
            | (Ty::Str, Ty::Str) => Ok(Ty::Bool),
            (a, b) if is_int_ffi(a) && (a == b || *b == Ty::Int) => Ok(Ty::Bool),
            (Ty::Int, b) if is_int_ffi(b) => Ok(Ty::Bool),
            (a, b) if is_float_ffi(a) && (a == b || *b == Ty::Float) => Ok(Ty::Bool),
            (Ty::Float, b) if is_float_ffi(b) => Ok(Ty::Bool),
            _ => Err(binary_op_error(
                op,
                ls,
                rs,
                "int, float, char, and str",
                span,
            )),
        },
        And | Or => match (ls, rs) {
            (Ty::Bool, Ty::Bool) => Ok(Ty::Bool),
            _ => Err(binary_op_error(op, ls, rs, "bool", span)),
        },
        BitAnd | BitOr | BitXor | Shl | Shr => match (ls, rs) {
            (Ty::Int, Ty::Int) => Ok(Ty::Int),
            _ => Err(binary_op_error(op, ls, rs, "int", span)),
        },
    }
}

/// Build the diagnostic for a binary operator applied to operand types it
/// does not accept. `accepts` describes the operator's domain, for the
/// `note:` line.
///
/// This is deliberately not a [`TypeError::TypeMismatch`]: that variant
/// renders "this should be X, but it's Y" plus a note about implicit
/// conversions, which is the wrong advice when the operator does not exist
/// for the type at all. Building `expected` from the left operand twice also
/// made the two halves identical whenever both operands shared a type, so
/// `V + V` reported "this should be `V and V`, but it's `V and V`".
fn binary_op_error(op: BinaryOp, ls: &Ty, rs: &Ty, accepts: &str, span: &Span) -> RavenError {
    use BinaryOp::*;
    let err = RavenError::ty(
        TypeError::BinaryOpUnsupported {
            op: op.symbol().to_string(),
            left: format!("{}", ls),
            right: format!("{}", rs),
            accepts: accepts.to_string(),
        },
        span.clone(),
    );
    match (ls, rs) {
        // Arithmetic promotes an int mixed with a float, so only the bitwise
        // family can reject the pair. The logical operators want `Bool`, so no
        // numeric conversion helps there.
        (Ty::Int, Ty::Float) | (Ty::Float, Ty::Int) => match op {
            BitAnd | BitOr | BitXor | Shl | Shr => {
                err.with_hint("convert the `float` with `.to_int()` so both sides are `int`")
            }
            _ => err,
        },
        // Two values of the same user-declared type. There is no operator to
        // overload, so the way through is a named method.
        (a, b) if a == b && matches!(a, Ty::Struct { .. } | Ty::Enum { .. }) => {
            err.with_hint(user_type_operator_hint(op, a))
        }
        (Ty::Param(p), Ty::Param(q)) if p == q && matches!(op, Lt | Le | Gt | Ge) => {
            err.with_hint(format!(
                "add a bound so `{}` can be compared: `[{}: Ord]`",
                p.name, p.name
            ))
        }
        _ => err,
    }
}

/// Advice for an operator applied to two values of a user-declared type
/// that does not overload it: the method that would.
fn user_type_operator_hint(op: BinaryOp, ty: &Ty) -> String {
    use BinaryOp::*;
    match op {
        // `Ord` already models comparison and is derivable, so point at it
        // rather than asking for a hand-written method.
        Lt | Le | Gt | Ge => format!(
            "implement `Ord` for `{}` (its `compare` method, or `@derive(Ord)`) to use `{}`",
            ty,
            op.symbol()
        ),
        Add | Sub | Mul | Div | FloorDiv | Mod => {
            let method = op.method_name().unwrap_or("mod");
            format!(
                "define `fun {}(self, other: {}) -> {}` on `{}` to use `{}`",
                method,
                ty,
                ty,
                ty,
                op.symbol()
            )
        }
        _ => format!("`{}` does not support `{}`", ty, op.symbol()),
    }
}

/// Whether `op` on a value of type `t` may call an operator method.
/// A `for` pattern that unpacks each item, as `for k, v in d` would.
fn unpacks_pair(p: &crate::ast::Pattern) -> bool {
    use crate::ast::PatternKind;
    match &p.kind {
        PatternKind::Ident(n) => n.starts_with("__item$"),
        PatternKind::Tuple { name: None, .. } => true,
        PatternKind::Struct { name, .. } => name.starts_with("Tuple"),
        PatternKind::As { pattern, .. } => unpacks_pair(pattern),
        _ => false,
    }
}

fn operator_overloadable(t: &Ty, op: BinaryOp) -> bool {
    match t {
        Ty::Struct { .. } | Ty::Enum { .. } => true,
        // A `T: Ord` compares through the bound's `lt`, `le`, `gt` and `ge`.
        Ty::Param(_) => matches!(
            op,
            BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge
        ),
        Ty::Str => op == BinaryOp::Mul,
        Ty::List(_) => matches!(
            op,
            BinaryOp::Add
                | BinaryOp::Mul
                | BinaryOp::Lt
                | BinaryOp::Le
                | BinaryOp::Gt
                | BinaryOp::Ge
        ),
        _ => false,
    }
}

fn compound_binary_op(op: AssignOp) -> BinaryOp {
    match op {
        AssignOp::Add => BinaryOp::Add,
        AssignOp::Sub => BinaryOp::Sub,
        AssignOp::Mul => BinaryOp::Mul,
        AssignOp::Div => BinaryOp::Div,
        AssignOp::Mod => BinaryOp::Mod,
        AssignOp::BitAnd => BinaryOp::BitAnd,
        AssignOp::BitOr => BinaryOp::BitOr,
        AssignOp::BitXor => BinaryOp::BitXor,
        AssignOp::Shl => BinaryOp::Shl,
        AssignOp::Shr => BinaryOp::Shr,
        AssignOp::Pow => BinaryOp::Pow,
        AssignOp::Assign => BinaryOp::Add, // unreachable in callers
    }
}

/// Whether a type mentions a generic parameter anywhere.
fn ty_mentions_param(ty: &Ty) -> bool {
    match ty {
        Ty::Param(_) => true,
        Ty::Option(t) | Ty::List(t) | Ty::SelfTy(t) => ty_mentions_param(t),
        Ty::Result(a, b) => ty_mentions_param(a) || ty_mentions_param(b),
        Ty::Struct { args, .. } | Ty::Enum { args, .. } | Ty::Dyn { args, .. } => {
            args.iter().any(ty_mentions_param)
        }
        Ty::Function { params, ret } => {
            params.iter().any(ty_mentions_param) || ty_mentions_param(ret)
        }
        _ => false,
    }
}

/// Whether `ty` is a non-simple, fully concrete type: a generic container or a
/// struct/enum with type arguments, with no inference variable or generic
/// parameter inside. These are exactly the instantiations the eager,
/// simple-only bound check deferred.
fn is_nonsimple_concrete(ty: &Ty) -> bool {
    if ty.has_var() || ty_mentions_param(ty) {
        return false;
    }
    match ty {
        Ty::List(_) | Ty::Option(_) | Ty::Result(_, _) | Ty::Function { .. } => true,
        Ty::Struct { args, .. } | Ty::Enum { args, .. } => !args.is_empty(),
        _ => false,
    }
}

fn describe_callee(expr: &Expr) -> String {
    match &expr.kind {
        ExprKind::Ident { name, .. } => name.clone(),
        _ => "<expression>".to_string(),
    }
}

/// True for the integer C FFI types (`CInt`, `CLong`, `CSize`). A native
/// `Int` may be passed where one of these is expected at a C call.
fn is_int_ffi(ty: &Ty) -> bool {
    matches!(
        ty,
        Ty::Ffi(FfiTy::CInt) | Ty::Ffi(FfiTy::CLong) | Ty::Ffi(FfiTy::CSize)
    )
}

fn is_float_ffi(ty: &Ty) -> bool {
    matches!(ty, Ty::Ffi(FfiTy::CFloat) | Ty::Ffi(FfiTy::CDouble))
}

/// True for a type allowed as a variadic C argument: a C-FFI integer or
/// pointer, or a native `Int`. Floats are excluded because the back end
/// cannot honor the variadic float ABI (the System V `al` count and the
/// Windows x64 float-shadow rule).
fn is_variadic_ffi_arg(ty: &Ty) -> bool {
    matches!(
        ty,
        Ty::Int
            | Ty::Ffi(FfiTy::CInt)
            | Ty::Ffi(FfiTy::CLong)
            | Ty::Ffi(FfiTy::CSize)
            | Ty::Ffi(FfiTy::CStr)
            | Ty::Ffi(FfiTy::CPtr(_))
    )
}

/// True for a C-FFI scalar or pointer type with a well-defined C ABI:
/// `CInt`, `CLong`, `CSize`, `CFloat`, `CDouble`, `CStr`, `CPtr<T>`, or
/// `CFnPtr`. Used to validate that a function passed as a `CFnPtr`
/// callback has a signature C can call.
fn is_ffi_abi_ty(ty: &Ty) -> bool {
    is_int_ffi(ty)
        || is_float_ffi(ty)
        || matches!(
            ty,
            Ty::Ffi(FfiTy::CStr) | Ty::Ffi(FfiTy::CPtr(_)) | Ty::Ffi(FfiTy::CFnPtr)
        )
}

/// True if `ty` is a valid pointee for the raw-pointer FFI builtins: a C
/// scalar, a native `Int`/`Float`, or a generic parameter (resolved per
/// monomorphization). The pointer load/store width is the Cranelift type of
/// this pointee.
fn is_ptr_pointee(ty: &Ty) -> bool {
    is_int_ffi(ty)
        || is_float_ffi(ty)
        || matches!(
            ty,
            Ty::Ffi(FfiTy::CStr) | Ty::Int | Ty::Float | Ty::Param(_)
        )
}

pub(crate) fn ty_custom(msg: &str, span: &Span) -> RavenError {
    RavenError::ty(TypeError::Custom(msg.into()), span.clone())
}

/// Find the `Iterator` element type of a fully concrete type by matching
/// it against the `next` method of every impl. The impl's `self_ty`
/// (which carries `Ty::Param`s) is structurally matched against the
/// concrete type to bind those parameters, and the bound substitution is
/// applied to `next`'s `Option<T>` return. Pure: it allocates no
/// inference variables, so it is safe to call from `finalize`.
fn iterator_elem_concrete(impls: &[super::env::ImplSig], ty: &Ty) -> Option<Ty> {
    if let Ty::Dyn { name, args, .. } = ty.strip_self() {
        if name.rsplit('.').next() == Some("Iterator") && args.len() == 1 && !args[0].has_var() {
            return Some(args[0].clone());
        }
    }
    for imp in impls {
        let Some(msig) = imp.methods.get("next") else {
            continue;
        };
        let mut subst: HashMap<ParamId, Ty> = HashMap::new();
        if !structural_match(&imp.self_ty, ty, &mut subst) {
            continue;
        }
        let ret = substitute(&msig.ret, &subst);
        if let Ty::Option(elem) = ret.strip_self() {
            if !elem.has_var() {
                return Some((**elem).clone());
            }
        }
    }
    None
}

/// Structurally match a declared type (which may contain `Ty::Param`)
/// against a concrete type, recording each parameter's binding. Returns
/// false on a shape mismatch. Used to ground an impl's parameters from a
/// concrete receiver without the inference machinery.
fn structural_match(decl: &Ty, concrete: &Ty, out: &mut HashMap<ParamId, Ty>) -> bool {
    match (decl, concrete) {
        (Ty::Param(p), c) => {
            out.insert(p.clone(), c.clone());
            true
        }
        (Ty::Option(a), Ty::Option(b))
        | (Ty::List(a), Ty::List(b))
        | (Ty::SelfTy(a), Ty::SelfTy(b)) => structural_match(a, b, out),
        (Ty::Result(a1, a2), Ty::Result(b1, b2)) => {
            structural_match(a1, b1, out) && structural_match(a2, b2, out)
        }
        (
            Ty::Struct {
                id: ia, args: a, ..
            },
            Ty::Struct {
                id: ib, args: b, ..
            },
        )
        | (
            Ty::Enum {
                id: ia, args: a, ..
            },
            Ty::Enum {
                id: ib, args: b, ..
            },
        ) => {
            ia == ib
                && a.len() == b.len()
                && a.iter()
                    .zip(b.iter())
                    .all(|(x, y)| structural_match(x, y, out))
        }
        (
            Ty::Function {
                params: ap,
                ret: ar,
            },
            Ty::Function {
                params: bp,
                ret: br,
            },
        ) => {
            ap.len() == bp.len()
                && ap
                    .iter()
                    .zip(bp.iter())
                    .all(|(x, y)| structural_match(x, y, out))
                && structural_match(ar, br, out)
        }
        (a, b) => a == b,
    }
}

/// For a builtin's method on a string, set or dict that only lists have:
/// the method that lists the items, and their type.
fn via_list(recv: &Ty, method: &str) -> Option<(&'static str, Ty)> {
    let builtin = matches!(
        method,
        "sorted"
            | "min"
            | "max"
            | "sum"
            | "reversed"
            | "enumerate"
            | "__enumerate_from"
            | "zip"
            | "sorted_by_key"
            | "__sorted_by_key_desc"
            | "min_by_key"
            | "max_by_key"
            | "fold"
            | "map"
            | "filter"
            | "to_list"
            | "__items"
    );
    match recv {
        Ty::Str if builtin => Some(("to_list", Ty::Str)),
        Ty::Struct { name, args, .. } if name == "Set" && args.len() == 1 && builtin => {
            Some(("to_list", args[0].clone()))
        }
        Ty::Struct { name, args, .. } if name == "Map" && args.len() == 2 && builtin => {
            Some(("keys", args[0].clone()))
        }
        // A tuple whose items share one type is also a sequence.
        Ty::Struct { name, args, .. }
            if tuple_arity(name) == Some(args.len())
                && args.iter().all(|a| a == &args[0])
                && (builtin || matches!(method, "iter" | "contains")) =>
        {
            Some(("__fields", args[0].clone()))
        }
        _ => None,
    }
}

/// The item count of a tuple class name (`Tuple3` is 3).
fn tuple_arity(name: &str) -> Option<usize> {
    name.strip_prefix("Tuple")?.parse().ok()
}

/// The element count of a tuple-destructuring temporary (`__tuple$<id>$<n>`,
/// minted by the desugarer), or `None` for any other name.
fn destructure_arity(name: &str) -> Option<usize> {
    let rest = name.strip_prefix("__tuple$")?;
    rest.rsplit_once('$')?.1.parse().ok()
}

fn missing_return(ret: &Ty, span: &Span) -> RavenError {
    RavenError::ty(
        TypeError::Custom(format!(
            "this function must return `{ret}`, but control can reach the end without a `return`"
        )),
        span.clone(),
    )
    .with_hint("add a `return` on every path, or end the body with a value")
}

/// Whether `ty` is what a function with `yield` returns.
pub(crate) fn is_generator_ty(ty: &Ty) -> bool {
    matches!(ty.strip_self(), Ty::Struct { name, .. } if name.ends_with("__Gen"))
}

/// Whether `init` is what a nested function with `yield` lowers to: a lambda,
/// or a cell with one. Only the generator lowering writes `__Gen` as a type.
fn is_nested_generator(init: &Expr) -> bool {
    match &init.kind {
        ExprKind::Lambda { ret: Some(t), .. } => matches!(
            &t.kind,
            crate::ast::TypeKind::Path(p)
                if p.segments.last().is_some_and(|s| s.name.ends_with("__Gen"))
        ),
        ExprKind::StructLit { name, fields, .. } if name.ends_with("__Cell") => {
            fields.iter().any(|f| is_nested_generator(&f.value))
        }
        _ => false,
    }
}

/// Whether some impl of `trait_name` covers `concrete`, binding the impl's
/// type parameters and checking their bounds in turn.
pub(crate) fn implements_trait_in(
    env: &TypeEnv,
    concrete: &Ty,
    trait_name: &str,
    depth: u32,
) -> bool {
    let concrete = concrete.strip_self();
    if concrete.is_error() || depth > 16 {
        return true;
    }
    if super::ty::dyn_satisfies(concrete, trait_name) {
        return true;
    }
    let found = env.impls_of_trait(trait_name).iter().copied().find(|&idx| {
        let imp = &env.impls[idx];
        let params: Vec<&ParamId> = imp.generics.iter().map(|g| &g.id).collect();
        let mut subst: HashMap<ParamId, Ty> = HashMap::new();
        if !match_impl_ty(imp.self_ty.strip_self(), concrete, &params, &mut subst) {
            return false;
        }
        imp.generics.iter().all(|g| match subst.get(&g.id) {
            Some(t) => g
                .bounds
                .iter()
                .all(|b| implements_trait_in(env, t, b, depth + 1)),
            None => true,
        })
    });
    if let Some(idx) = found {
        env.demand_impl(idx);
    }
    found.is_some()
}

fn match_impl_ty(pat: &Ty, ty: &Ty, params: &[&ParamId], subst: &mut HashMap<ParamId, Ty>) -> bool {
    match (pat, ty) {
        (Ty::Param(p), _) if params.contains(&p) => match subst.get(p) {
            Some(bound) => super::env::tys_equal(bound, ty),
            None => {
                subst.insert(p.clone(), ty.clone());
                true
            }
        },
        (Ty::SelfTy(a), b) => match_impl_ty(a, b, params, subst),
        (a, Ty::SelfTy(b)) => match_impl_ty(a, b, params, subst),
        (Ty::Option(a), Ty::Option(b)) | (Ty::List(a), Ty::List(b)) => {
            match_impl_ty(a, b, params, subst)
        }
        (Ty::Result(a1, b1), Ty::Result(a2, b2)) => {
            match_impl_ty(a1, a2, params, subst) && match_impl_ty(b1, b2, params, subst)
        }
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
        ) => {
            i1 == i2
                && a1.len() == a2.len()
                && a1
                    .iter()
                    .zip(a2)
                    .all(|(x, y)| match_impl_ty(x, y, params, subst))
        }
        _ => super::env::tys_equal(pat, ty),
    }
}

/// The outermost type constructor of a concrete type, used to skip impls
/// that cannot match a receiver without unifying. `None` for a type that
/// could match anything (a parameter or an unsolved variable).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Head {
    Prim(u8),
    Decl(crate::resolve::DeclId),
}

fn type_head(t: &Ty) -> Option<Head> {
    Some(match t {
        Ty::Unit => Head::Prim(0),
        Ty::Bool => Head::Prim(1),
        Ty::Int => Head::Prim(2),
        Ty::Float => Head::Prim(3),
        Ty::Char => Head::Prim(4),
        Ty::Str => Head::Prim(5),
        Ty::Option(_) => Head::Prim(6),
        Ty::Result(..) => Head::Prim(7),
        Ty::List(_) => Head::Prim(8),
        Ty::Function { .. } => Head::Prim(9),
        Ty::Any => Head::Prim(10),
        Ty::Struct { id, .. } | Ty::Enum { id, .. } => Head::Decl(*id),
        Ty::SelfTy(inner) => return type_head(inner),
        _ => return None,
    })
}

/// Whether a function's signature names `Self`.
fn mentions_self(f: &crate::ast::Function) -> bool {
    fn ty(t: &crate::ast::Type) -> bool {
        use crate::ast::TypeKind;
        match &t.kind {
            TypeKind::Path(p) | TypeKind::Dyn(p) => p
                .segments
                .iter()
                .any(|s| s.name == "Self" || s.generics.iter().any(ty)),
            TypeKind::Optional(i) => ty(i),
            TypeKind::Function { params, ret } => params.iter().any(ty) || ty(ret),
            TypeKind::Unit => false,
        }
    }
    f.params.iter().any(|p| ty(&p.ty)) || f.ret.as_ref().is_some_and(ty)
}
