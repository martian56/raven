//! Rewording of type errors after checking: did-you-mean hints for methods
//! and fields, and messages that name the likely fix for common mistakes.
//! Only runs when the checker reported errors.

use std::collections::{HashMap, HashSet};

use crate::ast::{visit, AssignOp, BinaryOp, Block, DeclKind, Expr, ExprKind, StmtKind, UnaryOp};
use crate::error::{closest_match, RavenError, TypeError};
use crate::format::expr_text;
use crate::resolve::ResolvedFile;
use crate::span::Span;

use super::env::TypeEnv;

type Key = (std::path::PathBuf, usize, usize);

fn key(s: &Span) -> Key {
    ((*s.file).clone(), s.start, s.end)
}

/// What the error's span points at, as far as the hints care.
enum Site {
    Div(String, String),
    IntLit(i64),
    StrLit,
    StrOp(String, String),
    If(Option<&'static str>, Option<&'static str>),
    NoneCompare(String),
    Other(String),
}

#[derive(Clone, Copy, PartialEq)]
enum Made {
    Builtin,
    For,
    IsNone,
}

/// What the parser made the call `e` from, if the user did not write it as a
/// method call: a builtin's call starts before the value it is on.
fn made_from(e: &Expr) -> Option<(Made, String)> {
    let ExprKind::MethodCall { receiver, name, .. } = &e.kind else {
        return None;
    };
    let made = match name.as_str() {
        "__for_iter" => Made::For,
        "__items" => Made::Builtin,
        "is_none" | "is_some" => Made::IsNone,
        _ if e.span.file == receiver.span.file
            && e.span.source_start() < receiver.span.source_start() =>
        {
            Made::Builtin
        }
        _ => return None,
    };
    Some((made, expr_text(receiver)))
}

/// The builtin whose call becomes the method `m`.
fn builtin_of(m: &str) -> Option<&'static str> {
    Some(match m {
        "len" => "len",
        "sorted" | "sorted_by_key" | "__sorted_by_key_desc" => "sorted",
        "min" | "min_by_key" => "min",
        "max" | "max_by_key" => "max",
        "sum" | "fold" => "sum",
        "reversed" => "reversed",
        "enumerate" | "__enumerate_from" => "enumerate",
        "zip" => "zip",
        "map" => "map",
        "filter" => "filter",
        "to_list" => "list",
        "__to_set" => "set",
        "__to_dict" => "dict",
        "as_int" => "int",
        "as_float" => "float",
        "abs" => "abs",
        "round" | "__round_to" => "round",
        "hash" => "hash",
        _ => return None,
    })
}

/// "`int` has no method `len`" in terms of the `len(5)` the user wrote.
fn made_call_error(
    made: Made,
    on: &str,
    ty: &str,
    method: &str,
) -> Option<(TypeError, Option<String>)> {
    let head = ty.split('[').next().unwrap_or(ty);
    let iterable = matches!(head, "str" | "list" | "dict" | "set" | "Iterator");
    let class_hint =
        || "a class can be iterated when it has `iter(self)` or `next(self)`".to_string();
    let scalar = matches!(
        head,
        "int" | "float" | "bool" | "char" | "Option" | "Result" | "()"
    );
    let (msg, hint) = match made {
        Made::For => (
            format!("`{ty}` is not iterable"),
            match ty {
                "int" => Some(format!("did you mean `range({on})`?")),
                _ if scalar => None,
                _ => Some(class_hint()),
            },
        ),
        Made::IsNone => (
            format!("`{on}` is `{ty}`, not an `Option`, so it is never `None`"),
            Some("drop the test, or make the value an `Option`".into()),
        ),
        Made::Builtin if method == "__items" => (
            format!("this should be a list, set, dict or str, but it's `{ty}`"),
            (head == "Iterator").then(|| format!("read it into a list first: `list({on})`")),
        ),
        Made::Builtin => {
            let b = builtin_of(method)?;
            match b {
                "len" => (
                    format!("`len()` needs a str, list, dict, set or a class with a `len` method, but got `{ty}`"),
                    None,
                ),
                "int" | "float" | "abs" | "round" | "hash" => {
                    (format!("`{b}()` does not take a value of type `{ty}`"), None)
                }
                _ if iterable => (
                    format!("`{b}()` does not work on a `{ty}`"),
                    (b == "sum" && ty == "list[str]")
                        .then(|| format!("join strings with `\"\".join({on})`")),
                ),
                _ => (
                    format!("`{b}()` needs an iterable, but got `{ty}`"),
                    (!scalar).then(class_hint),
                ),
            }
        }
    };
    Some((TypeError::Custom(msg), hint))
}

/// The type and method names in a message as the user knows them: an
/// inference variable (`?16`) is `_`, a generator is an `Iterator`.
pub(crate) fn tidy(s: &str) -> String {
    hide_vars(s).replace("__Gen[", "Iterator[")
}

#[derive(Default)]
struct Facts {
    sites: HashMap<Key, Site>,
    negated: HashSet<Key>,
    returns: HashSet<Key>,
    compound: HashMap<Key, String>,
    /// Method calls the parser made from a builtin (`len(x)`), a `for` loop
    /// or a test for `None`, with the text of the value they are on.
    made: HashMap<Key, (Made, String)>,
    /// `(span, name, declared return type)` for every function and method.
    functions: Vec<(Span, String, Option<String>)>,
}

impl Facts {
    fn collect(resolved: &ResolvedFile) -> Facts {
        let mut f = Facts::default();
        let mut items = resolved.file.items.clone();
        for decl in &items {
            let fns: Vec<&crate::ast::Function> = match &decl.kind {
                DeclKind::Function(func) => vec![func],
                DeclKind::Impl(i) => i.items.iter().collect(),
                DeclKind::Struct(s) => s.methods.iter().collect(),
                _ => Vec::new(),
            };
            for func in fns {
                let ret = func.ret.as_ref().map(crate::format::type_text);
                f.functions
                    .push((func.span.clone(), func.name.clone(), ret));
            }
        }
        let mut sites = HashMap::new();
        let mut negated = HashSet::new();
        let mut returns = HashSet::new();
        let mut compound = HashMap::new();
        let mut made = HashMap::new();
        for decl in &mut items {
            visit::walk_decl(
                decl,
                &mut |e: &mut Expr| {
                    if let Some(m) = made_from(e) {
                        made.insert(key(&e.span), m);
                    }
                    let site = match &e.kind {
                        ExprKind::Binary {
                            op: BinaryOp::Div,
                            lhs,
                            rhs,
                        } => Site::Div(expr_text(lhs), expr_text(rhs)),
                        ExprKind::Binary {
                            op: BinaryOp::Eq | BinaryOp::Ne,
                            lhs,
                            rhs,
                        } if matches!(&rhs.kind, ExprKind::Ident { name, .. } if name == "None") => {
                            Site::NoneCompare(expr_text(lhs))
                        }
                        ExprKind::Binary {
                            op: BinaryOp::Add | BinaryOp::Mod,
                            lhs,
                            rhs,
                        } => match &lhs.kind {
                            ExprKind::Str(s) => Site::StrOp(s.clone(), expr_text(rhs)),
                            _ => Site::Other(expr_text(e)),
                        },
                        ExprKind::Int(n) => Site::IntLit(*n),
                        ExprKind::Str(_) => Site::StrLit,
                        ExprKind::If {
                            then_branch,
                            else_branch: Some(eb),
                            ..
                        } => {
                            let other = match &**eb {
                                crate::ast::ElseBranch::Block(b) => literal_ty(b),
                                crate::ast::ElseBranch::If(_) => None,
                            };
                            Site::If(literal_ty(then_branch), other)
                        }
                        ExprKind::Unary {
                            op: UnaryOp::Not,
                            operand,
                        } => {
                            negated.insert(key(&operand.span));
                            Site::Other(expr_text(e))
                        }
                        _ => Site::Other(expr_text(e)),
                    };
                    sites.insert(key(&e.span), site);
                },
                &mut |b: &mut Block| {
                    for s in &b.stmts {
                        match &s.kind {
                            StmtKind::Return(Some(_)) => {
                                returns.insert(key(&s.span));
                            }
                            StmtKind::Assign { target, op, .. } if *op != AssignOp::Assign => {
                                compound.insert(key(&s.span), expr_text(target));
                            }
                            _ => {}
                        }
                    }
                },
            );
        }
        f.sites = sites;
        f.negated = negated;
        f.returns = returns;
        f.compound = compound;
        f.made = made;
        f
    }

    /// The innermost function whose body holds `span`.
    fn function_at(&self, span: &Span) -> Option<&(Span, String, Option<String>)> {
        self.functions
            .iter()
            .filter(|(s, ..)| s.file == span.file && s.start <= span.start && span.end <= s.end)
            .min_by_key(|(s, ..)| s.end - s.start)
    }
}

/// Reword `errors` where a better message or hint is known.
pub(super) fn improve(
    errors: Vec<RavenError>,
    resolved: &ResolvedFile,
    env: &TypeEnv,
) -> Vec<RavenError> {
    let facts = Facts::collect(resolved);
    let mut option_mismatch: Vec<Span> = Vec::new();
    let mut out: Vec<RavenError> = errors
        .into_iter()
        .map(|e| match e {
            RavenError::Type(te, span, hint) => {
                let (te, hint) = improve_one(*te, &span, hint, &facts, env);
                if matches!(&te, TypeError::TypeMismatch { expected, actual }
                    if (expected.contains("Option[_]") || actual.contains("Option[_]")))
                {
                    option_mismatch.push(span.clone());
                }
                let e = RavenError::ty(te, span);
                match hint {
                    Some(h) => e.with_hint(h),
                    None => e,
                }
            }
            other => other,
        })
        .collect();
    // An option compared with `None` also leaves the `None` uninferred; the
    // mismatch already says what is wrong.
    out.retain(|e| match e {
        RavenError::Type(te, span, _) if matches!(**te, TypeError::CannotInferType) => {
            !option_mismatch
                .iter()
                .any(|m| m.file == span.file && m.start <= span.start && span.end <= m.end)
        }
        _ => true,
    });
    out
}

/// `?3` inference variables print as `_`.
fn hide_vars(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '?' && chars.peek().is_some_and(|d| d.is_ascii_digit()) {
            while chars.peek().is_some_and(|d| d.is_ascii_digit()) {
                chars.next();
            }
            out.push('_');
        } else {
            out.push(c);
        }
    }
    out
}

fn improve_one(
    te: TypeError,
    span: &Span,
    hint: Option<String>,
    facts: &Facts,
    env: &TypeEnv,
) -> (TypeError, Option<String>) {
    let site = facts.sites.get(&key(span));
    match te {
        TypeError::TypeMismatch { expected, actual } => {
            let (expected, actual) = (tidy(&expected), tidy(&actual));
            let k = key(span);
            if let Some(target) = facts.compound.get(&k) {
                if expected == "int" && actual == "float" {
                    return (
                        TypeError::Custom(format!(
                            "cannot store a `float` in `{target}`, which is an `int`"
                        )),
                        Some(format!(
                            "start `{target}` as a float, such as `0.0`, or convert the value with `.to_int()`"
                        )),
                    );
                }
            }
            if facts.returns.contains(&k) {
                if let Some((_, name, ret)) = facts.function_at(span) {
                    if ret.is_none() && expected == "()" {
                        return (
                            TypeError::Custom(format!(
                                "`{name}` has no return type, so it cannot return a value"
                            )),
                            Some(format!("add `-> {actual}` to its signature")),
                        );
                    }
                    if let (Some(ret), None) = (ret, &hint) {
                        let h = format!("`{name}` is declared to return `{ret}`");
                        return (TypeError::TypeMismatch { expected, actual }, Some(h));
                    }
                }
            }
            let new_hint = match site {
                Some(Site::Div(l, r)) if expected == "int" && actual == "float" => Some(format!(
                    "`/` always gives a `float`; use `{l} div {r}` for integer division"
                )),
                Some(Site::IntLit(n)) if expected == "float" && actual == "int" => {
                    Some(format!("write the literal as `{n}.0`"))
                }
                Some(Site::If(Some(t), Some(o))) if *t == expected && *o == actual => {
                    return (
                        TypeError::Custom("the `if` and `else` branches have different types".into()),
                        Some(format!("one branch is `{expected}` and the other is `{actual}`")),
                    )
                }
                Some(Site::NoneCompare(x)) if actual.contains("Option") => Some(format!(
                    "test an option with `{x}.is_some()` or `{x}.is_none()`, or match it with `if let Some(v) = {x}`"
                )),
                Some(site) if expected == "bool" => truthiness(site, &actual, facts.negated.contains(&k)),
                _ => None,
            };
            (
                TypeError::TypeMismatch { expected, actual },
                new_hint.or(hint),
            )
        }
        TypeError::BinaryOpUnsupported {
            op,
            left,
            right,
            accepts,
        } if left == "str" && (op == "+" || op == "%") => {
            let h = match site {
                Some(Site::StrOp(lit, value)) if op == "+" => {
                    format!("interpolate instead: \"{lit}${{{value}}}\"")
                }
                Some(Site::StrOp(lit, value)) => {
                    let mut text = lit.clone();
                    for spec in ["%d", "%s", "%f", "%i", "%r"] {
                        if let Some(at) = text.find(spec) {
                            text.replace_range(at..at + 2, &format!("${{{value}}}"));
                            break;
                        }
                    }
                    format!("Raven strings interpolate: \"{text}\"")
                }
                _ => "Raven strings interpolate: \"...${value}\"".into(),
            };
            let te = TypeError::BinaryOpUnsupported {
                op,
                left,
                right,
                accepts,
            };
            (te, Some(h))
        }
        TypeError::UndefinedMethod {
            receiver_ty,
            method,
        } => {
            let receiver_ty = tidy(&receiver_ty);
            if let Some((made, on)) = facts.made.get(&key(span)) {
                if let Some(better) = made_call_error(*made, on, &receiver_ty, &method) {
                    return better;
                }
            }
            let h = if receiver_ty == "str" && method == "format" {
                Some("`str.format` takes one to six arguments; for more, interpolate: \"${a} and ${b}\"".to_string())
            } else {
                // `le` or `add` is never what someone meant by another name.
                let names: Vec<String> = methods_of(env, &receiver_ty)
                    .into_iter()
                    .filter(|n| !n.starts_with('_') && !is_operator_method(n))
                    .collect();
                closest_match(&method, names.iter().map(String::as_str))
                    .map(|m| format!("did you mean `{m}`?"))
            };
            let te = TypeError::UndefinedMethod {
                receiver_ty,
                method,
            };
            (te, h.or(hint))
        }
        TypeError::UndefinedField { struct_name, field } => {
            let methods = methods_of(env, &struct_name);
            let h = if methods.contains(&field) {
                let call = match site {
                    Some(Site::Other(text)) => format!("{text}()"),
                    _ => format!("{field}()"),
                };
                Some(format!("`{field}` is a method; call it with `{call}`"))
            } else {
                let head = struct_name.split('[').next().unwrap_or(&struct_name);
                let fields: Vec<String> = env
                    .structs
                    .values()
                    .filter(|s| s.name == head)
                    .flat_map(|s| s.fields.iter().map(|f| f.name.clone()))
                    .collect();
                closest_match(&field, fields.iter().map(String::as_str))
                    .map(|f| format!("did you mean `{f}`?"))
                    .or_else(|| {
                        (!fields.is_empty() && fields.len() <= 8).then(|| {
                            let list: Vec<String> =
                                fields.iter().map(|f| format!("`{f}`")).collect();
                            format!("`{head}` has fields {}", list.join(", "))
                        })
                    })
            };
            (TypeError::UndefinedField { struct_name, field }, h.or(hint))
        }
        TypeError::Custom(msg) => (TypeError::Custom(tidy(&msg)), hint),
        TypeError::BoundNotSatisfied { ty, trait_name } => (
            TypeError::BoundNotSatisfied {
                ty: tidy(&ty),
                trait_name,
            },
            hint,
        ),
        TypeError::NotCallable(ty) => (TypeError::NotCallable(tidy(&ty)), hint),
        other => (other, hint),
    }
}

/// Methods that exist for an operator or a subscript, not to be called.
pub(crate) fn is_operator_method(name: &str) -> bool {
    matches!(
        name,
        "add"
            | "sub"
            | "mul"
            | "div"
            | "floordiv"
            | "mod"
            | "neg"
            | "pow"
            | "radd"
            | "rsub"
            | "rmul"
            | "rdiv"
            | "rfloordiv"
            | "rmod"
            | "lt"
            | "le"
            | "gt"
            | "ge"
            | "eq"
            | "equals"
            | "compare"
            | "bitor"
            | "bitand"
            | "bitxor"
            | "bitnot"
            | "shl"
            | "shr"
            | "index"
            | "set_index"
    )
}

/// `if n` on a non-bool: name the comparison Raven wants.
fn truthiness(site: &Site, actual: &str, negated: bool) -> Option<String> {
    let text = match site {
        Site::Other(t) => t.clone(),
        Site::IntLit(n) => n.to_string(),
        Site::StrLit | Site::StrOp(..) | Site::Div(..) | Site::If(..) | Site::NoneCompare(_) => {
            return None
        }
    };
    let head = actual.split('[').next().unwrap_or(actual);
    let test = match (head, negated) {
        ("int", false) => format!("{text} != 0"),
        ("int", true) => format!("{text} == 0"),
        ("float", false) => format!("{text} != 0.0"),
        ("float", true) => format!("{text} == 0.0"),
        ("str", false) => format!("{text} != \"\""),
        ("str", true) => format!("{text} == \"\""),
        ("list" | "dict" | "set", false) => format!("len({text}) > 0"),
        ("list" | "dict" | "set", true) => format!("len({text}) == 0"),
        ("Option", false) => format!("{text}.is_some()"),
        ("Option", true) => format!("{text}.is_none()"),
        _ => return None,
    };
    let test = if negated {
        format!("`{test}` in place of `not {text}`")
    } else {
        format!("`{test}`")
    };
    Some(format!("Raven has no truthiness; write {test}"))
}

/// The type of a block whose value is a plain literal.
fn literal_ty(b: &Block) -> Option<&'static str> {
    match &b.trailing.as_ref()?.kind {
        ExprKind::Int(_) => Some("int"),
        ExprKind::Float(_) => Some("float"),
        ExprKind::Str(_) => Some("str"),
        ExprKind::Bool(_) => Some("bool"),
        ExprKind::Char(_) => Some("char"),
        _ => None,
    }
}

/// Method names declared for the type printed as `ty`.
fn methods_of(env: &TypeEnv, ty: &str) -> Vec<String> {
    let head = ty.split('[').next().unwrap_or(ty);
    env.impls
        .iter()
        .filter(|i| {
            let shown = format!("{}", i.self_ty);
            shown.split('[').next() == Some(head)
        })
        .flat_map(|i| i.methods.keys().cloned())
        .collect()
}
