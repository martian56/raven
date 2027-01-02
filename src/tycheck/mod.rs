//! Type checker for the Raven monomorphic core.
//!
//! Given a [`ResolvedFile`](crate::resolve::ResolvedFile) produced by
//! `src/resolve`, the type checker validates every expression and
//! declaration, assigns a [`Ty`] to each expression site, and
//! produces a [`TypedFile`].
//!
//! The implementation is split into sub modules:
//!
//! * `ty` defines the internal type representation.
//! * `env` defines the declaration signature environment.
//! * `unify` defines type equality and assignability.
//! * `builtin` defines the built in `Option`, `Result`, `List`
//!   signatures and their inherent methods.
//! * `collect` runs the first pass that populates the `TypeEnv`.
//! * `expr` and `stmt` run the body checking pass.
//! * `pattern` and `match_check` validate pattern matching and
//!   exhaustiveness.

pub mod builtin;
pub mod collect;
pub mod env;
pub mod expr;
mod hints;
pub mod infer;
pub mod match_check;
pub mod pattern;
pub mod stmt;
pub mod ty;
pub mod unify;
pub mod wf;

#[cfg(test)]
mod tests;

use std::collections::HashSet;

use crate::ast::File;
use crate::error::RavenError;
use crate::resolve::{ResolvedFile, UseKey};
use crate::span::Span;

pub use env::{
    EnumSig, FieldSig, FnSig, GenericParamSig, ImplSig, StructSig, TraitSig, TypeEnv,
    VariantPayloadSig, VariantSig,
};
pub(crate) use hints::{is_operator_method, tidy};
pub use ty::{FfiTy, Ty};

/// One recorded `dyn Trait` unsizing coercion.
///
/// The type checker inserts an entry whenever a concrete value is used
/// where a `dyn Trait` is expected (a `let` with a `dyn` annotation, an
/// argument to a `dyn` parameter, or a `return` of a `dyn` value). The
/// HIR lowering reads the entry, keyed by the coerced expression's span,
/// and materializes the fat pointer construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DynCoercion {
    /// The target trait's short name.
    pub trait_name: String,
    /// The trait's method names in declaration order (the vtable slot
    /// order). Carried so the back end can lay out and dispatch through
    /// the vtable without re-reading the trait declaration.
    pub methods: Vec<String>,
    /// The trait's type arguments.
    pub args: Vec<Ty>,
    /// The source concrete type being coerced. Used by the back end to
    /// select the `(concrete_type, trait)` vtable.
    pub concrete_ty: Ty,
}

/// Per file type checking output.
#[derive(Debug, Clone, Default)]
pub struct TypeMap {
    /// Inferred type for each expression site, keyed by the resolver's
    /// `UseKey` (file path plus byte range). Statements that introduce
    /// a binding store the binding's type under the introducing span as
    /// well so downstream passes can look it up.
    pub types: rustc_hash::FxHashMap<UseKey, Ty>,
    /// `dyn Trait` coercions keyed by the coerced expression's span.
    pub coercions: rustc_hash::FxHashMap<UseKey, DynCoercion>,
    /// Resolved explicit type arguments of a generic call, keyed by the
    /// callee's span. Recorded only when a call writes them (`f<Int>()`).
    /// MIR uses them to bind a callee's generic parameters that the value
    /// arguments and result type do not pin down (for example a
    /// `type_name<T>()` inside a generic body, or any `f<T>()` with no
    /// argument carrying `T`).
    pub type_args: rustc_hash::FxHashMap<UseKey, Vec<Ty>>,
    /// Spans of top-level function names passed where a `CFnPtr` is
    /// expected (a C-FFI callback). Such a name lowers to the function's
    /// raw C address rather than a Raven closure object. Every other
    /// function-typed name used as a value is a Raven closure value.
    pub callback_fns: HashSet<UseKey>,
    /// `for` heads that iterate through the value's `iter()` method rather
    /// than the value itself.
    pub for_iter_calls: HashSet<UseKey>,
    /// Calls to a function with `yield`: each makes a generator nothing else
    /// holds.
    pub generator_calls: HashSet<UseKey>,
    /// Values shown in a failure message whose type has no text form.
    pub textless: HashSet<UseKey>,
    /// Operators on class values that call the class's operator method.
    pub operator_calls: HashSet<UseKey>,
    /// Compound assignments (`v += w`) whose operator calls the target's
    /// operator method, keyed by the statement span.
    pub compound_methods: rustc_hash::FxHashMap<UseKey, String>,
    /// `?` sites in `main` with nowhere to propagate to: an `Err` or `None`
    /// stops the program with a message instead, like an uncaught error.
    pub try_panics: HashSet<UseKey>,
    /// Spans of closure values passed where a `CFnPtr` is expected. The site
    /// lowers to a generated trampoline (userdata-last) the closure is
    /// invoked through, rather than the closure object pointer.
    pub closure_callbacks: HashSet<UseKey>,
    /// Spans of closure values passed where a `CPtr` is expected: the closure
    /// object pointer is handed to C as the trampoline's `userdata`.
    pub closure_userdata: HashSet<UseKey>,
    /// Method calls resolved to an overload (`s.split()` to `__split_0`),
    /// keyed by the call's span.
    pub method_renames: rustc_hash::FxHashMap<UseKey, String>,
    /// For a method call laid out per class, which layout the receiver's
    /// class takes, keyed by the call's span.
    pub method_choices: rustc_hash::FxHashMap<UseKey, usize>,
    /// Non-`bool` values used as conditions, tested for truthiness (a
    /// collection or string is true when non-empty, a number when non-zero,
    /// an `Option` when `Some`).
    pub truthy: HashSet<UseKey>,
    /// `opt or default` sites, keyed by the `or`; the value is true when the
    /// default is a plain value rather than another `Option`.
    pub or_defaults: rustc_hash::FxHashMap<UseKey, bool>,
    /// Member accesses that are not plain field reads or method calls,
    /// keyed by the access's span (the statement's for a property set).
    pub members: rustc_hash::FxHashMap<UseKey, Member>,
}

/// How a `x.name` or `x.name(...)` site resolved when `name` is not a plain
/// field or method of the expected kind.
#[derive(Debug, Clone)]
pub enum Member {
    /// `x.f(args)` where `f` is a field holding a function of this type.
    FieldCall(Ty),
    /// `x.name` read through the getter method.
    Get(String),
    /// `x.name = v` written through the setter method.
    Set(String),
    /// `x.method` as a value: a closure bound to `x`.
    Bound(String),
    /// `a op b` calling the right operand's reflected method (`rmul`).
    Reflected(String),
    /// `obj(args)` calling the class's `call` method.
    CallOp,
    /// `let a, b = xs` on a list: item `index`, and on the first item the
    /// length check against the number of names.
    ListItem { index: i64, check: Option<i64> },
    /// `t[0]` on a tuple: its field.
    TupleItem(String),
    /// `sorted(s)` on a str, set, dict or one-type tuple: the list method on
    /// the value's items, which `convert` (`to_list`, `keys`, or `__fields`
    /// for a tuple's fields) produces.
    ViaList { convert: String, elem: Ty },
    /// `len(t)` on a tuple: its item count.
    TupleLen(i64),
    /// `it.map(f)` on an iterator without its own `map`: a call of this
    /// `std.iter` function with the receiver first.
    IterAdapter(String),
    /// `Type.method` as a value; `has_self` when it takes the receiver as
    /// its first argument.
    MethodRef {
        method: String,
        self_ty: Ty,
        has_self: bool,
    },
}

impl TypeMap {
    /// Construct an empty type map.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record `ty` as the inferred type of the expression at `span`.
    pub fn record(&mut self, span: &Span, ty: Ty) {
        self.types.insert(UseKey::from_span(span), ty);
    }

    /// Look up the type recorded at `span`, if any.
    pub fn lookup(&self, span: &Span) -> Option<&Ty> {
        self.types.get(&UseKey::from_span(span))
    }

    /// Record the resolved explicit type arguments of a call at the
    /// callee's `span`.
    pub fn record_type_args(&mut self, span: &Span, args: Vec<Ty>) {
        self.type_args.insert(UseKey::from_span(span), args);
    }

    /// Look up the explicit type arguments recorded at `span`, if any.
    pub fn lookup_type_args(&self, span: &Span) -> Option<&Vec<Ty>> {
        self.type_args.get(&UseKey::from_span(span))
    }

    /// Record a `dyn Trait` coercion at `span` (the coerced expression).
    pub fn record_coercion(&mut self, span: &Span, coercion: DynCoercion) {
        self.coercions.insert(UseKey::from_span(span), coercion);
    }

    /// Look up a `dyn Trait` coercion recorded at `span`, if any.
    pub fn lookup_coercion(&self, span: &Span) -> Option<&DynCoercion> {
        self.coercions.get(&UseKey::from_span(span))
    }

    /// Record that the method call at `span` calls `method` instead.
    pub fn record_method_rename(&mut self, span: &Span, method: &str) {
        self.method_renames
            .insert(UseKey::from_span(span), method.to_string());
    }

    pub fn record_method_choice(&mut self, span: &Span, choice: usize) {
        self.method_choices.insert(UseKey::from_span(span), choice);
    }

    pub fn method_choice(&self, span: &Span) -> Option<usize> {
        self.method_choices.get(&UseKey::from_span(span)).copied()
    }

    /// The overload the method call at `span` resolved to, if any.
    pub fn method_rename(&self, span: &Span) -> Option<&str> {
        self.method_renames
            .get(&UseKey::from_span(span))
            .map(String::as_str)
    }

    /// Record that the operator at `span` calls its operand's method.
    pub fn record_operator(&mut self, span: &Span) {
        self.operator_calls.insert(UseKey::from_span(span));
    }

    /// Record that the compound assignment at `span` calls `method`.
    pub fn record_compound_method(&mut self, span: &Span, method: &str) {
        self.compound_methods
            .insert(UseKey::from_span(span), method.to_string());
    }

    /// The operator method the compound assignment at `span` calls, if any.
    pub fn compound_method(&self, span: &Span) -> Option<&str> {
        self.compound_methods
            .get(&UseKey::from_span(span))
            .map(String::as_str)
    }

    /// True when the operator at `span` calls its operand's method.
    pub fn record_truthy(&mut self, span: &Span) {
        self.truthy.insert(UseKey::from_span(span));
    }

    pub fn is_truthy(&self, span: &Span) -> bool {
        self.truthy.contains(&UseKey::from_span(span))
    }

    pub fn record_or_default(&mut self, span: &Span, unwraps: bool) {
        self.or_defaults.insert(UseKey::from_span(span), unwraps);
    }

    pub fn or_default(&self, span: &Span) -> Option<bool> {
        self.or_defaults.get(&UseKey::from_span(span)).copied()
    }

    pub fn is_operator(&self, span: &Span) -> bool {
        self.operator_calls.contains(&UseKey::from_span(span))
    }

    /// Record that the `?` at `span` panics instead of propagating.
    pub fn record_try_panic(&mut self, span: &Span) {
        self.try_panics.insert(UseKey::from_span(span));
    }

    /// True when the `?` at `span` panics instead of propagating.
    pub fn is_try_panic(&self, span: &Span) -> bool {
        self.try_panics.contains(&UseKey::from_span(span))
    }

    /// Record that the `for` head at `span` calls `iter()`.
    pub fn record_for_iter(&mut self, span: &Span) {
        self.for_iter_calls.insert(UseKey::from_span(span));
    }

    pub fn record_generator_call(&mut self, span: &Span) {
        self.generator_calls.insert(UseKey::from_span(span));
    }

    pub fn is_generator_call(&self, span: &Span) -> bool {
        self.generator_calls.contains(&UseKey::from_span(span))
    }

    pub fn record_textless(&mut self, span: &Span) {
        self.textless.insert(UseKey::from_span(span));
    }

    pub fn is_textless(&self, span: &Span) -> bool {
        self.textless.contains(&UseKey::from_span(span))
    }

    /// True when the `for` head at `span` calls `iter()`.
    pub fn is_for_iter(&self, span: &Span) -> bool {
        self.for_iter_calls.contains(&UseKey::from_span(span))
    }

    /// Record that the function name at `span` is a C-FFI callback (passed
    /// where a `CFnPtr` is expected), so it lowers to a raw C address.
    pub fn record_callback_fn(&mut self, span: &Span) {
        self.callback_fns.insert(UseKey::from_span(span));
    }

    /// True when the function name at `span` was recorded as a C-FFI
    /// callback.
    pub fn is_callback_fn(&self, span: &Span) -> bool {
        self.callback_fns.contains(&UseKey::from_span(span))
    }

    /// Record that the closure at `span` is passed where a `CFnPtr` is
    /// expected, so it lowers to a trampoline.
    pub fn record_closure_callback(&mut self, span: &Span) {
        self.closure_callbacks.insert(UseKey::from_span(span));
    }

    /// True when the closure at `span` is a `CFnPtr` callback (a trampoline).
    pub fn is_closure_callback(&self, span: &Span) -> bool {
        self.closure_callbacks.contains(&UseKey::from_span(span))
    }

    /// Record that the closure at `span` is passed as a callback's `userdata`
    /// pointer.
    pub fn record_closure_userdata(&mut self, span: &Span) {
        self.closure_userdata.insert(UseKey::from_span(span));
    }

    /// True when the closure at `span` is a callback's `userdata` pointer.
    pub fn is_closure_userdata(&self, span: &Span) -> bool {
        self.closure_userdata.contains(&UseKey::from_span(span))
    }

    /// Iterator yielding `(key, ty)` pairs sorted by file and offset
    /// for stable diagnostic output.
    pub fn sorted_iter(&self) -> Vec<(&UseKey, &Ty)> {
        let mut pairs: Vec<_> = self.types.iter().collect();
        pairs.sort_by(|a, b| {
            let pa = a.0.file.display().to_string();
            let pb = b.0.file.display().to_string();
            (pa, a.0.start, a.0.end).cmp(&(pb, b.0.start, b.0.end))
        });
        pairs
    }
}

/// The result of type checking one file.
#[derive(Debug, Clone)]
pub struct TypedFile<'a> {
    pub file: &'a File,
    pub resolved: &'a ResolvedFile<'a>,
    pub env: TypeEnv,
    pub types: TypeMap,
    /// Warnings found while checking; they never fail the build.
    pub warnings: Vec<crate::error::Warning>,
}

/// Run the type checker on `resolved` and return either a `TypedFile`
/// or every [`RavenError::Type`] the body pass recovered from.
///
/// The function runs two passes: a declared type collection pass that
/// populates `TypeEnv` and a body check pass that fills the `TypeMap`. The
/// collection pass is fail-fast (a malformed signature stops it, since later
/// items depend on collected signatures); the body pass recovers at item and
/// statement boundaries so one compile reports many independent errors.
pub fn check_file_all<'a>(
    resolved: &'a ResolvedFile<'a>,
) -> Result<TypedFile<'a>, Vec<RavenError>> {
    check_file_with(resolved, false)
}

/// Like [`check_file_all`], but checks the body of an implicitly derived
/// `Eq`, `Hash` or `ToString` impl only when checked code needs it. The
/// impls nothing needs are listed in `env.skipped_implicit` and left out of
/// HIR. A use only HIR or MIR introduces shows up as a call to a skipped
/// impl, and the driver then checks everything again eagerly.
pub fn check_file_lazy<'a>(
    resolved: &'a ResolvedFile<'a>,
) -> Result<TypedFile<'a>, Vec<RavenError>> {
    check_file_with(resolved, true)
}

fn check_file_with<'a>(
    resolved: &'a ResolvedFile<'a>,
    lazy_implicit: bool,
) -> Result<TypedFile<'a>, Vec<RavenError>> {
    let (typed, errors) = check_file_partial_with(resolved, lazy_implicit)?;
    if errors.is_empty() {
        Ok(typed)
    } else {
        Err(errors)
    }
}

/// Type check every body and return what was inferred alongside the errors
/// the body pass recovered from. Fails outright only when collecting the
/// declarations or checking the declared types fails.
pub fn check_file_partial<'a>(
    resolved: &'a ResolvedFile<'a>,
) -> Result<(TypedFile<'a>, Vec<RavenError>), Vec<RavenError>> {
    check_file_partial_with(resolved, false)
}

fn check_file_partial_with<'a>(
    resolved: &'a ResolvedFile<'a>,
    lazy_implicit: bool,
) -> Result<(TypedFile<'a>, Vec<RavenError>), Vec<RavenError>> {
    let t0 = std::time::Instant::now();
    crate::error::reset_warnings();
    let mut env = TypeEnv::new();
    collect::collect_declarations(resolved, &mut env).map_err(|e| vec![e])?;
    if std::env::var_os("RAVEN_TIMINGS").is_some() {
        eprintln!("  (collect {:.1} ms)", t0.elapsed().as_secs_f64() * 1000.0);
    }
    // Reject declared types whose generic arguments do not satisfy the
    // declaration's bounds (for example a `Map<K, V>` key without `Hash`), with
    // a clear error here rather than an unresolved callee at codegen.
    let mut wf_errors = wf::check_declared_types(&env);
    if !wf_errors.is_empty() {
        // Declarations are visited in hash order; report in source order.
        wf_errors.sort_by(|a, b| {
            let (sa, sb) = (a.span(), b.span());
            (&sa.file, sa.start).cmp(&(&sb.file, sb.start))
        });
        return Err(wf_errors);
    }
    let mut types = TypeMap::new();
    let t1 = std::time::Instant::now();
    let errors = match expr::check_bodies(resolved, &mut env, &mut types, lazy_implicit) {
        Ok(()) => Vec::new(),
        Err(es) => hints::improve(es, resolved, &env),
    };
    if std::env::var_os("RAVEN_TIMINGS").is_some() {
        eprintln!("  (bodies {:.1} ms)", t1.elapsed().as_secs_f64() * 1000.0);
    }
    Ok((
        TypedFile {
            file: resolved.file,
            resolved,
            env,
            types,
            warnings: crate::error::take_warnings(),
        },
        errors,
    ))
}

/// Run the type checker and return either a `TypedFile` or the first
/// [`RavenError::Type`] encountered. A thin wrapper over [`check_file_all`]
/// for callers that only surface one error (tests, golden harnesses).
pub fn check_file<'a>(resolved: &'a ResolvedFile<'a>) -> Result<TypedFile<'a>, RavenError> {
    check_file_all(resolved).map_err(|mut es| es.remove(0))
}
