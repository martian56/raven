//! Pattern checking and binding extraction.
//!
//! Patterns appear in `match` arms, `for` heads, and `let` bindings.
//! This module validates that a pattern is compatible with the
//! scrutinee's type and binds the names the pattern introduces.

use std::collections::HashMap;

use crate::ast::{LiteralPattern, Pattern, PatternKind};
use crate::error::{RavenError, TypeError};

use super::env::{TypeEnv, VariantPayloadSig};
use super::expr::BindingKey;
use super::infer::substitute;
use super::ty::{ParamId, Ty};

/// Bind every name introduced by `pat` into `locals`, using `scrut_ty`
/// as the scrutinee's type.
///
/// The function checks that literal patterns and constructor patterns
/// are compatible with the scrutinee's type and surfaces a
/// `TypeMismatch` if they are not.
pub fn bind(
    pat: &Pattern,
    scrut_ty: &Ty,
    env: &TypeEnv,
    locals: &mut rustc_hash::FxHashMap<BindingKey, Ty>,
) -> Result<(), RavenError> {
    match &pat.kind {
        PatternKind::Wildcard => Ok(()),
        PatternKind::Literal(lit) => {
            let lit_ty = literal_type(lit);
            if !super::unify::assignable(scrut_ty, &lit_ty) && !scrut_ty.is_error() {
                return Err(RavenError::ty(
                    TypeError::TypeMismatch {
                        expected: format!("{}", scrut_ty),
                        actual: format!("{}", lit_ty),
                    },
                    pat.span.clone(),
                ));
            }
            Ok(())
        }
        PatternKind::Range { .. } => {
            if !matches!(scrut_ty.strip_self(), Ty::Int | Ty::Error) {
                return Err(RavenError::ty(
                    TypeError::TypeMismatch {
                        expected: format!("{}", scrut_ty),
                        actual: "int range".into(),
                    },
                    pat.span.clone(),
                ));
            }
            Ok(())
        }
        PatternKind::Ident(name) => {
            // Bare identifier: a nullary constructor when the scrutinee
            // is an enum with a unit variant by that name, otherwise a
            // fresh binding.
            if is_nullary_constructor(name, scrut_ty, env) {
                return Ok(());
            }
            check_not_constructor_typo(name, scrut_ty, env, &pat.span)?;
            locals.insert(BindingKey::pattern(&pat.span), scrut_ty.clone());
            Ok(())
        }
        PatternKind::As {
            pattern,
            name_span,
            ..
        } => {
            bind(pattern, scrut_ty, env, locals)?;
            let narrowed = narrowed_type(pattern, scrut_ty, env).unwrap_or_else(|| scrut_ty.clone());
            locals.insert(BindingKey::pattern(name_span), narrowed);
            Ok(())
        }
        PatternKind::Tuple {
            name: Some(n),
            elements,
        } if is_class_pattern(n, scrut_ty, env) => {
            let class = class_type(n, scrut_ty, env, &pat.span)?;
            bind_positional(n, elements, &class, env, locals, &pat.span)
        }
        PatternKind::Struct { name, .. }
            if matches!(scrut_ty.strip_self(), Ty::Dyn { .. })
                || subclass_named(name, scrut_ty, env).is_some() =>
        {
            let class = class_type(name, scrut_ty, env, &pat.span)?;
            bind(pat, &class, env, locals)
        }
        PatternKind::Tuple { name, elements } => match (name.as_deref(), scrut_ty.strip_self()) {
            (Some("Some"), Ty::Option(t)) => {
                ensure_arity(name.as_deref().unwrap(), 1, elements.len(), &pat.span)?;
                bind(&elements[0], t, env, locals)
            }
            (Some("Ok"), Ty::Result(t, _)) => {
                ensure_arity(name.as_deref().unwrap(), 1, elements.len(), &pat.span)?;
                bind(&elements[0], t, env, locals)
            }
            (Some("Err"), Ty::Result(_, e)) => {
                ensure_arity(name.as_deref().unwrap(), 1, elements.len(), &pat.span)?;
                bind(&elements[0], e, env, locals)
            }
            (Some(variant), Ty::Enum { id, args, .. }) => {
                let sig = env.enums.get(id).ok_or_else(|| {
                    RavenError::ty(
                        TypeError::Custom("enum signature missing".into()),
                        pat.span.clone(),
                    )
                })?;
                // Build a substitution from declared params to args.
                let mut subst: HashMap<ParamId, Ty> = HashMap::new();
                for (p, a) in sig.generics.iter().zip(args.iter()) {
                    subst.insert(p.id.clone(), a.clone());
                }
                let (_, v) = sig.variant(variant).ok_or_else(|| {
                    RavenError::ty(
                        TypeError::Custom(format!(
                            "enum `{}` has no variant `{}`",
                            sig.name, variant
                        )),
                        pat.span.clone(),
                    )
                })?;
                match &v.payload {
                    VariantPayloadSig::Tuple(tys) => {
                        if tys.len() != elements.len() {
                            return Err(RavenError::ty(
                                TypeError::Custom(format!(
                                    "variant `{}` expects {} payload(s), got {}",
                                    variant,
                                    tys.len(),
                                    elements.len()
                                )),
                                pat.span.clone(),
                            ));
                        }
                        for (sub_pat, sub_ty) in elements.iter().zip(tys.iter()) {
                            let substituted = substitute(sub_ty, &subst);
                            bind(sub_pat, &substituted, env, locals)?;
                        }
                        Ok(())
                    }
                    VariantPayloadSig::Unit => {
                        if !elements.is_empty() {
                            return Err(RavenError::ty(
                                TypeError::Custom(format!("variant `{}` has no payload", variant)),
                                pat.span.clone(),
                            ));
                        }
                        Ok(())
                    }
                    VariantPayloadSig::Struct(_) => Err(RavenError::ty(
                        TypeError::Custom(format!(
                            "variant `{}` has named fields; match them by position, as in `case V(a, b)`",
                            variant
                        )),
                        pat.span.clone(),
                    )),
                }
            }
            // Suppress a cascade: a constructor pattern over an already-failed
            // scrutinee binds its parts to Error without a second diagnostic.
            (Some(_), Ty::Error) => {
                for sub_pat in elements {
                    bind(sub_pat, &Ty::Error, env, locals)?;
                }
                Ok(())
            }
            // A named constructor pattern (`Nope(x)`) over a non-enum value (an
            // `Int`, a `List`, ...) is a type error, not a silent Error binding
            // that would otherwise reach codegen and crash Cranelift.
            (Some(ctor), other) => Err(RavenError::ty(
                TypeError::Custom(format!(
                    "`{}` is not a constructor of `{}`; a constructor pattern needs an enum, Option, or Result value",
                    ctor, other
                )),
                pat.span.clone(),
            )),
            _ => {
                // A nameless tuple pattern; bind sub patterns as Error to
                // suppress cascading errors.
                for sub_pat in elements {
                    bind(sub_pat, &Ty::Error, env, locals)?;
                }
                Ok(())
            }
        },
        PatternKind::Or(alts) => {
            let mut first: Option<Vec<(String, Ty)>> = None;
            for alt in alts {
                let mut alt_locals = rustc_hash::FxHashMap::default();
                bind(alt, scrut_ty, env, &mut alt_locals)?;
                let mut names: Vec<(String, Ty)> = Vec::new();
                pattern_idents(alt, &mut |name, span| {
                    if let Some(t) = alt_locals.get(&BindingKey::pattern(span)) {
                        names.push((name.to_string(), t.clone()));
                    }
                });
                names.sort_by(|a, b| a.0.cmp(&b.0));
                match &first {
                    None => first = Some(names),
                    Some(want) => {
                        let same = want.len() == names.len()
                            && want.iter().zip(names.iter()).all(|(a, b)| {
                                a.0 == b.0
                                    && super::unify::assignable(&a.1, &b.1)
                                    && super::unify::assignable(&b.1, &a.1)
                            });
                        if !same {
                            let list = |v: &[(String, Ty)]| {
                                if v.is_empty() {
                                    "nothing".to_string()
                                } else {
                                    v.iter()
                                        .map(|(n, t)| format!("`{n}: {t}`"))
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                }
                            };
                            return Err(RavenError::ty(
                                TypeError::Custom(format!(
                                    "every alternative of an or-pattern must bind the same names with the same types: the first binds {}, this one binds {}",
                                    list(want),
                                    list(&names)
                                )),
                                alt.span.clone(),
                            ));
                        }
                    }
                }
                locals.extend(alt_locals);
            }
            Ok(())
        }
        PatternKind::List {
            prefix,
            rest,
            suffix,
        } => {
            let elem = match scrut_ty.strip_self() {
                Ty::List(t) => (**t).clone(),
                Ty::Error => Ty::Error,
                other => {
                    return Err(RavenError::ty(
                        TypeError::TypeMismatch {
                            expected: format!("{}", other),
                            actual: "a list pattern".into(),
                        },
                        pat.span.clone(),
                    ))
                }
            };
            for p in prefix.iter().chain(suffix.iter()) {
                bind(p, &elem, env, locals)?;
            }
            if let Some(r) = rest {
                if let PatternKind::Ident(_) = r.kind {
                    locals.insert(BindingKey::pattern(&r.span), Ty::List(Box::new(elem)));
                }
            }
            Ok(())
        }
        PatternKind::Struct { name, fields } => {
            if let Ty::Struct { id, args, .. } = scrut_ty.strip_self() {
                if let Some(sig) = env.structs.get(id) {
                    let subst: HashMap<ParamId, Ty> = sig
                        .generics
                        .iter()
                        .zip(args.iter())
                        .map(|(p, a)| (p.id.clone(), a.clone()))
                        .collect();
                    // A class from another module keeps its namespaced name;
                    // the pattern spells it as imported.
                    // Only when no class has the pattern's exact name and
                    // the short name picks one class.
                    let short = sig.name.rsplit('.').next() == Some(name.as_str())
                        && !env.structs.values().any(|s| s.name == *name)
                        && env
                            .structs
                            .values()
                            .filter(|s| s.name.rsplit('.').next() == Some(name.as_str()))
                            .count()
                            == 1;
                    if sig.name != *name && !short {
                        return Err(RavenError::ty(
                            TypeError::TypeMismatch {
                                expected: sig.name.clone(),
                                actual: name.clone(),
                            },
                            pat.span.clone(),
                        ));
                    }
                    for fpat in fields {
                        let field_ty =
                            sig.field(&fpat.name)
                                .map(|(_, t)| substitute(t, &subst))
                                .ok_or_else(|| {
                                    RavenError::ty(
                                        TypeError::UndefinedField {
                                            struct_name: sig.name.clone(),
                                            field: fpat.name.clone(),
                                        },
                                        fpat.span.clone(),
                                    )
                                })?;
                        if let Some(p) = &fpat.pattern {
                            bind(p, &field_ty, env, locals)?;
                        } else {
                            locals.insert(BindingKey::pattern(&fpat.span), field_ty);
                        }
                    }
                    return Ok(());
                }
            }
            // A struct pattern whose scrutinee is an enum is a named-field
            // variant match (`Point { x, y }`). Struct-variants are only
            // partially implemented (construction is rejected too), and the MIR
            // path crashes Cranelift on this pattern, so reject it up front with
            // a diagnostic instead of binding fields to Error and reaching
            // codegen. (Matching by position with `Point(x, y)` works.)
            if let Ty::Enum { id, .. } = scrut_ty.strip_self() {
                if env.enums.contains_key(id) {
                    return Err(RavenError::ty(
                        TypeError::Custom(format!(
                            "matching the named-field variant `{}` with `{{ ... }}` is not yet supported; match it positionally as `{}(...)`",
                            name, name
                        )),
                        pat.span.clone(),
                    ));
                }
            }
            // Fallthrough (for example an already-failed scrutinee): bind to
            // Error to suppress a cascade.
            for fpat in fields {
                if let Some(p) = &fpat.pattern {
                    bind(p, &Ty::Error, env, locals)?;
                }
            }
            Ok(())
        }
    }
}

/// Whether `Name(...)` over `scrut` is a class pattern: the scrutinee is a
/// trait object, or the struct named `Name` itself.
fn is_class_pattern(name: &str, scrut: &Ty, env: &TypeEnv) -> bool {
    match scrut.strip_self() {
        Ty::Dyn { .. } => true,
        Ty::Struct { id, .. } => {
            env.structs.get(id).is_some_and(|s| s.name == name)
                || subclass_named(name, scrut, env).is_some()
        }
        _ => false,
    }
}

/// The class named `name` when it extends the class `scrut` (a class
/// pattern over a base class value).
pub(crate) fn subclass_named(name: &str, scrut: &Ty, env: &TypeEnv) -> Option<Ty> {
    let Ty::Struct { id: base, .. } = scrut.strip_self() else {
        return None;
    };
    let mut found = env.structs.iter().filter(|(id, s)| {
        *id != base
            && (s.name == name || s.name.rsplit('.').next() == Some(name))
            && env.is_subclass(**id, *base)
    });
    match (found.next(), found.next()) {
        (Some((id, s)), None) => Some(Ty::Struct {
            id: *id,
            name: s.name.clone(),
            args: Vec::new(),
        }),
        _ => None,
    }
}

/// The class a class pattern names. Over a trait object the class must
/// implement the trait, or the pattern could never match.
fn class_type(
    name: &str,
    scrut: &Ty,
    env: &TypeEnv,
    span: &crate::span::Span,
) -> Result<Ty, RavenError> {
    let scrut = scrut.strip_self();
    if let Some(sub) = subclass_named(name, scrut, env) {
        return Ok(sub);
    }
    let Ty::Dyn {
        name: trait_name, ..
    } = scrut
    else {
        return Ok(scrut.clone());
    };
    let found = env
        .structs
        .iter()
        .filter(|(_, s)| s.name == name)
        .min_by_key(|(_, s)| s.generics.len());
    let Some((id, sig)) = found else {
        return Err(RavenError::ty(
            TypeError::Custom(format!("`{name}` is not a class")),
            span.clone(),
        ));
    };
    if !sig.generics.is_empty() {
        return Err(RavenError::ty(
            TypeError::Custom(format!(
                "`{name}` is generic; a class pattern on a trait object needs a class without type parameters"
            )),
            span.clone(),
        ));
    }
    let ty = Ty::Struct {
        id: *id,
        name: sig.name.clone(),
        args: Vec::new(),
    };
    if !super::expr::implements_trait_in(env, &ty, trait_name, 0) {
        return Err(RavenError::ty(
            TypeError::Custom(format!(
                "`{name}` does not implement `{trait_name}`, so a `{scrut}` value is never a `{name}`"
            )),
            span.clone(),
        ));
    }
    Ok(ty)
}

/// Bind `Name(p1, p2)` against the fields of `class` in declaration order.
fn bind_positional(
    name: &str,
    elements: &[Pattern],
    class: &Ty,
    env: &TypeEnv,
    locals: &mut rustc_hash::FxHashMap<BindingKey, Ty>,
    span: &crate::span::Span,
) -> Result<(), RavenError> {
    let Ty::Struct { id, args, .. } = class else {
        return Ok(());
    };
    let Some(sig) = env.structs.get(id) else {
        return Ok(());
    };
    if elements.len() > sig.fields.len() {
        return Err(RavenError::ty(
            TypeError::Custom(format!(
                "`{name}` has {} field(s), but the pattern lists {}",
                sig.fields.len(),
                elements.len()
            )),
            span.clone(),
        ));
    }
    let subst: HashMap<ParamId, Ty> = sig
        .generics
        .iter()
        .zip(args.iter())
        .map(|(p, a)| (p.id.clone(), a.clone()))
        .collect();
    for (sub, field) in elements.iter().zip(sig.fields.iter()) {
        bind(sub, &substitute(&field.ty, &subst), env, locals)?;
    }
    Ok(())
}

/// The type a pattern proves its value has: a class pattern over a trait
/// object narrows to the class.
pub(crate) fn narrowed_type(pat: &Pattern, scrut: &Ty, env: &TypeEnv) -> Option<Ty> {
    if !matches!(scrut.strip_self(), Ty::Dyn { .. }) {
        return match &pat.kind {
            PatternKind::Tuple { name: Some(n), .. } | PatternKind::Struct { name: n, .. } => {
                subclass_named(n, scrut, env)
            }
            PatternKind::As { pattern, .. } => narrowed_type(pattern, scrut, env),
            _ => None,
        };
    }
    match &pat.kind {
        PatternKind::Tuple { name: Some(n), .. } | PatternKind::Struct { name: n, .. } => {
            class_type(n, scrut, env, &pat.span).ok()
        }
        PatternKind::As { pattern, .. } => narrowed_type(pattern, scrut, env),
        _ => None,
    }
}

/// Visit every identifier a pattern could bind, with its span.
fn pattern_idents(pat: &Pattern, f: &mut dyn FnMut(&str, &crate::span::Span)) {
    match &pat.kind {
        PatternKind::Ident(n) => f(n, &pat.span),
        PatternKind::Tuple { elements, .. } => {
            for e in elements {
                pattern_idents(e, f);
            }
        }
        PatternKind::Or(alts) => {
            if let Some(a) = alts.first() {
                pattern_idents(a, f);
            }
        }
        PatternKind::As {
            pattern,
            name,
            name_span,
        } => {
            pattern_idents(pattern, f);
            f(name, name_span);
        }
        PatternKind::List {
            prefix,
            rest,
            suffix,
        } => {
            for e in prefix.iter().chain(rest.as_deref()).chain(suffix.iter()) {
                pattern_idents(e, f);
            }
        }
        PatternKind::Struct { fields, .. } => {
            for fp in fields {
                match &fp.pattern {
                    Some(p) => pattern_idents(p, f),
                    None => f(&fp.name, &fp.span),
                }
            }
        }
        PatternKind::Wildcard | PatternKind::Literal(_) | PatternKind::Range { .. } => {}
    }
}

fn ensure_arity(
    ctor: &str,
    expected: usize,
    actual: usize,
    span: &crate::span::Span,
) -> Result<(), RavenError> {
    if expected == actual {
        Ok(())
    } else {
        Err(RavenError::ty(
            TypeError::Custom(format!(
                "`{}` expects {} payload(s), got {}",
                ctor, expected, actual
            )),
            span.clone(),
        ))
    }
}

fn literal_type(lit: &LiteralPattern) -> Ty {
    match lit {
        LiteralPattern::Int(_) => Ty::Int,
        LiteralPattern::Float(_) => Ty::Float,
        LiteralPattern::Bool(_) => Ty::Bool,
        LiteralPattern::String(_) => Ty::Str,
        LiteralPattern::Char(_) => Ty::Char,
    }
}

fn is_nullary_constructor(name: &str, scrut_ty: &Ty, env: &TypeEnv) -> bool {
    if name == "None" && matches!(scrut_ty.strip_self(), Ty::Option(_)) {
        return true;
    }
    if let Ty::Enum { id, .. } = scrut_ty.strip_self() {
        if let Some(sig) = env.enums.get(id) {
            if let Some((_, v)) = sig.variant(name) {
                return matches!(v.payload, VariantPayloadSig::Unit);
            }
        }
    }
    false
}

/// A capitalized pattern name must be a unit variant, not a new binding.
fn check_not_constructor_typo(
    name: &str,
    scrut_ty: &Ty,
    env: &TypeEnv,
    span: &crate::span::Span,
) -> Result<(), RavenError> {
    if !name.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
        return Ok(());
    }
    let (type_name, variants): (String, Vec<(String, usize)>) = match scrut_ty.strip_self() {
        Ty::Option(_) => (
            "Option".into(),
            vec![("Some".into(), 1), ("None".into(), 0)],
        ),
        Ty::Result(_, _) => ("Result".into(), vec![("Ok".into(), 1), ("Err".into(), 1)]),
        Ty::Enum { id, .. } => match env.enums.get(id) {
            Some(sig) => (
                sig.name.clone(),
                sig.variants
                    .iter()
                    .map(|v| {
                        let n = match &v.payload {
                            VariantPayloadSig::Unit => 0,
                            VariantPayloadSig::Tuple(t) => t.len(),
                            VariantPayloadSig::Struct(f) => f.len(),
                        };
                        (v.name.clone(), n)
                    })
                    .collect(),
            ),
            None => return Ok(()),
        },
        _ => return Ok(()),
    };
    if let Some((_, n)) = variants.iter().find(|(v, _)| v == name) {
        let holes = vec!["_"; *n].join(", ");
        return Err(RavenError::ty(
            TypeError::Custom(format!(
                "variant `{name}` carries a payload; match it as `{name}({holes})`"
            )),
            span.clone(),
        ));
    }
    let mut err = RavenError::ty(
        TypeError::Custom(format!("`{type_name}` has no variant `{name}`")),
        span.clone(),
    );
    if let Some(s) = crate::error::closest_match(name, variants.iter().map(|(v, _)| v.as_str())) {
        err = err.with_hint(format!("did you mean `{s}`?"));
    }
    Err(err)
}
