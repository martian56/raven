//! Match exhaustiveness and redundancy.
//!
//! This is the usefulness algorithm over a pattern matrix (Maranget,
//! "Warnings for pattern matching"). A column whose rows name no
//! constructor is not split: it goes straight to the default matrix, so the
//! work is bounded by the size of the patterns, not by the depth of a
//! recursive type.

use std::collections::HashMap;

use crate::ast::{LiteralPattern, Pattern, PatternKind};
use crate::error::{RavenError, TypeError};
use crate::span::Span;

use super::env::{TypeEnv, VariantPayloadSig};
use super::ty::Ty;

/// One arm as the checker sees it.
pub struct Arm<'a> {
    pub pattern: &'a Pattern,
    pub guarded: bool,
}

/// Report an unreachable arm or a value no arm matches.
pub fn check(scrut: &Ty, arms: &[Arm<'_>], span: &Span, env: &TypeEnv) -> Result<(), RavenError> {
    if scrut.is_error() {
        return Ok(());
    }
    let cx = Cx { env };
    let tys = vec![scrut.strip_self().clone()];
    let mut rows: Vec<Row> = Vec::new();
    let open = matches!(cx.shape(&tys[0]), Shape::Open);
    let mut literals = Literals::default();
    for arm in arms {
        let q = vec![Pat::Ast(arm.pattern)];
        // A trailing `case _` after arms that already cover every value is
        // allowed; it is only unreachable when a catch-all came before it.
        let catch_all = matches!(cx.head(&q[0], &cx.shape(&tys[0])), Head::Wild);
        let shadowed = if catch_all {
            rows.iter()
                .any(|r| matches!(cx.head(&r[0], &cx.shape(&tys[0])), Head::Wild))
        } else if open {
            !literals.useful(&cx, arm.pattern)
        } else {
            !cx.useful(&rows, &q, &tys)
        };
        if shadowed {
            return Err(RavenError::ty(
                TypeError::RedundantPattern,
                arm.pattern.span.clone(),
            ));
        }
        if !arm.guarded {
            if open {
                literals.add(&cx, arm.pattern);
            }
            rows.push(q);
        }
    }
    let mut missing = Vec::new();
    cx.witnesses(&rows, &tys, &mut missing, 6);
    if missing.is_empty() {
        return Ok(());
    }
    let missing = missing
        .into_iter()
        .map(|mut w| w.pop().unwrap_or_else(|| "_".into()))
        .collect();
    Err(RavenError::ty(
        TypeError::NonExhaustiveMatch { missing },
        span.clone(),
    ))
}

/// The values covered so far in a match on numbers, strings or chars. Such a
/// pattern has no parts, so a set answers whether an arm adds anything, and a
/// match with thousands of literal arms checks in linear time.
#[derive(Default)]
struct Literals {
    seen: std::collections::HashSet<Ctor>,
    wild: bool,
}

impl Literals {
    fn useful(&self, cx: &Cx<'_>, p: &Pattern) -> bool {
        !self.wild
            && match cx.head(&Pat::Ast(p), &Shape::Open) {
                Head::Or(alts) => alts.iter().any(|a| self.useful(cx, a)),
                Head::Ctor(c) => !self.seen.contains(&c),
                _ => true,
            }
    }

    fn add(&mut self, cx: &Cx<'_>, p: &Pattern) {
        match cx.head(&Pat::Ast(p), &Shape::Open) {
            Head::Or(alts) => alts.iter().for_each(|a| self.add(cx, a)),
            Head::Ctor(c) => {
                self.seen.insert(c);
            }
            Head::Wild => self.wild = true,
            _ => {}
        }
    }
}

#[derive(Clone, Copy)]
enum Pat<'a> {
    Ast(&'a Pattern),
    Wild,
}

type Row<'a> = Vec<Pat<'a>>;

/// The constructor space of a type.
enum Shape {
    /// A closed set of constructors with their payload types.
    Variants(Vec<(String, Vec<Ty>)>),
    /// A struct: one constructor whose parts are the fields.
    Struct(Vec<(String, Ty)>),
    List(Ty),
    /// A trait object: open, split by the class behind it.
    Dyn,
    /// Infinitely many values (numbers, strings, unknown types).
    Open,
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
enum Ctor {
    Variant(usize),
    Struct,
    /// A class behind a trait object.
    Class(String),
    Int(i64),
    Str(String),
    Char(char),
    /// A list of exactly this many elements.
    Len(usize),
    /// A list of at least `len` elements, seen as `prefix` leading and
    /// `len - prefix` trailing positions.
    AtLeast {
        len: usize,
        prefix: usize,
    },
}

enum Head<'a> {
    Wild,
    Or(&'a [Pattern]),
    Ctor(Ctor),
    /// A list pattern with a `*rest`: every length from `min` up.
    ListVar {
        prefix: usize,
        suffix: usize,
    },
    /// A pattern the checker does not split on (a float or a range): it
    /// matches some values of the column, but never covers it.
    Opaque,
}

struct Cx<'e> {
    env: &'e TypeEnv,
}

impl<'e> Cx<'e> {
    fn shape(&self, ty: &Ty) -> Shape {
        match ty.strip_self() {
            Ty::Bool => Shape::Variants(vec![("true".into(), vec![]), ("false".into(), vec![])]),
            Ty::Option(t) => Shape::Variants(vec![
                ("Some".into(), vec![(**t).clone()]),
                ("None".into(), vec![]),
            ]),
            Ty::Result(t, e) => Shape::Variants(vec![
                ("Ok".into(), vec![(**t).clone()]),
                ("Err".into(), vec![(**e).clone()]),
            ]),
            Ty::Enum { id, args, .. } => {
                let Some(sig) = self.env.enums.get(id) else {
                    return Shape::Open;
                };
                let subst: HashMap<_, _> = sig
                    .generics
                    .iter()
                    .zip(args.iter())
                    .map(|(p, a)| (p.id.clone(), a.clone()))
                    .collect();
                Shape::Variants(
                    sig.variants
                        .iter()
                        .map(|v| {
                            let tys = match &v.payload {
                                VariantPayloadSig::Unit => vec![],
                                VariantPayloadSig::Tuple(ts) => ts
                                    .iter()
                                    .map(|t| super::infer::substitute(t, &subst))
                                    .collect(),
                                VariantPayloadSig::Struct(fs) => fs
                                    .iter()
                                    .map(|f| super::infer::substitute(&f.ty, &subst))
                                    .collect(),
                            };
                            (v.name.clone(), tys)
                        })
                        .collect(),
                )
            }
            Ty::Struct { id, args, .. } => {
                let Some(sig) = self.env.structs.get(id) else {
                    return Shape::Open;
                };
                // A class with subclasses is open, like a trait object.
                if self.env.is_subclassed(*id) {
                    return Shape::Dyn;
                }
                let subst: HashMap<_, _> = sig
                    .generics
                    .iter()
                    .zip(args.iter())
                    .map(|(p, a)| (p.id.clone(), a.clone()))
                    .collect();
                Shape::Struct(
                    sig.fields
                        .iter()
                        .map(|f| (f.name.clone(), super::infer::substitute(&f.ty, &subst)))
                        .collect(),
                )
            }
            Ty::List(t) => Shape::List((**t).clone()),
            Ty::Dyn { .. } => Shape::Dyn,
            _ => Shape::Open,
        }
    }

    fn head<'a>(&self, p: &Pat<'a>, shape: &Shape) -> Head<'a> {
        let Pat::Ast(p) = p else {
            return Head::Wild;
        };
        let p = peel(p);
        if let (
            Shape::Dyn,
            PatternKind::Tuple { name: Some(n), .. } | PatternKind::Struct { name: n, .. },
        ) = (shape, &p.kind)
        {
            return Head::Ctor(Ctor::Class(n.clone()));
        }
        let variant = |name: &str| match shape {
            Shape::Variants(vs) => vs.iter().position(|(n, _)| n == name),
            _ => None,
        };
        match &p.kind {
            PatternKind::Wildcard => Head::Wild,
            PatternKind::Ident(n) => match variant(n) {
                Some(i) => Head::Ctor(Ctor::Variant(i)),
                None => Head::Wild,
            },
            PatternKind::Tuple { name: Some(n), .. } => match (shape, variant(n)) {
                (_, Some(i)) => Head::Ctor(Ctor::Variant(i)),
                (Shape::Struct(_), None) => Head::Ctor(Ctor::Struct),
                _ => Head::Opaque,
            },
            PatternKind::Tuple { name: None, .. } => Head::Opaque,
            PatternKind::Struct { name, .. } => match (shape, variant(name)) {
                (_, Some(i)) => Head::Ctor(Ctor::Variant(i)),
                (Shape::Struct(_), None) => Head::Ctor(Ctor::Struct),
                _ => Head::Opaque,
            },
            PatternKind::Literal(lit) => match lit {
                LiteralPattern::Bool(b) => match variant(if *b { "true" } else { "false" }) {
                    Some(i) => Head::Ctor(Ctor::Variant(i)),
                    None => Head::Opaque,
                },
                LiteralPattern::Int(i) => Head::Ctor(Ctor::Int(*i)),
                LiteralPattern::String(s) => Head::Ctor(Ctor::Str(s.clone())),
                LiteralPattern::Char(c) => Head::Ctor(Ctor::Char(*c)),
                LiteralPattern::Float(_) => Head::Opaque,
            },
            PatternKind::Range { .. } => Head::Opaque,
            PatternKind::Or(alts) => Head::Or(alts),
            PatternKind::As { .. } => Head::Wild,
            PatternKind::List {
                prefix,
                rest,
                suffix,
            } => {
                if !matches!(shape, Shape::List(_)) {
                    Head::Opaque
                } else if rest.is_some() {
                    Head::ListVar {
                        prefix: prefix.len(),
                        suffix: suffix.len(),
                    }
                } else {
                    Head::Ctor(Ctor::Len(prefix.len() + suffix.len()))
                }
            }
        }
    }

    /// Replace every row whose first pattern is an or-pattern with one row
    /// per alternative.
    fn expand<'a>(&self, rows: &[Row<'a>]) -> Vec<Row<'a>> {
        let mut out = Vec::with_capacity(rows.len());
        let mut stack: Vec<Row<'a>> = rows.iter().rev().cloned().collect();
        while let Some(row) = stack.pop() {
            match row.first().map(|p| match p {
                Pat::Ast(a) => Some(&peel(a).kind),
                Pat::Wild => None,
            }) {
                Some(Some(PatternKind::Or(alts))) => {
                    for a in alts.iter().rev() {
                        let mut r = Vec::with_capacity(row.len());
                        r.push(Pat::Ast(a));
                        r.extend_from_slice(&row[1..]);
                        stack.push(r);
                    }
                }
                _ => out.push(row),
            }
        }
        out
    }

    /// The part types of constructor `c` in `shape`.
    fn arity_tys(&self, shape: &Shape, c: &Ctor) -> Vec<Ty> {
        match (shape, c) {
            (Shape::Variants(vs), Ctor::Variant(i)) => vs[*i].1.clone(),
            (Shape::Struct(fs), Ctor::Struct) => fs.iter().map(|(_, t)| t.clone()).collect(),
            (Shape::List(t), Ctor::Len(n)) => vec![t.clone(); *n],
            (Shape::List(t), Ctor::AtLeast { len, .. }) => vec![t.clone(); *len],
            (Shape::Dyn, Ctor::Class(n)) => {
                self.class_fields(n).into_iter().map(|(_, t)| t).collect()
            }
            _ => Vec::new(),
        }
    }

    /// The fields of the non-generic class named `name`.
    fn class_fields(&self, name: &str) -> Vec<(String, Ty)> {
        self.env
            .structs
            .values()
            .find(|s| s.name == name && s.generics.is_empty())
            .map(|s| {
                s.fields
                    .iter()
                    .map(|f| (f.name.clone(), f.ty.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The parts of `p` when the value is built by `c`, or `None` when `p`
    /// cannot match such a value.
    fn specialize<'a>(
        &self,
        p: &Pat<'a>,
        shape: &Shape,
        c: &Ctor,
        arity: usize,
    ) -> Option<Row<'a>> {
        let wilds = || vec![Pat::Wild; arity];
        let Pat::Ast(ast) = p else {
            return Some(wilds());
        };
        let ast = peel(ast);
        match self.head(p, shape) {
            Head::Wild => Some(wilds()),
            Head::Or(_) | Head::Opaque => None,
            Head::Ctor(pc) => match (&pc, c) {
                (Ctor::Len(n), Ctor::Len(m)) if n == m => match &ast.kind {
                    PatternKind::List { prefix, .. } => Some(prefix.iter().map(Pat::Ast).collect()),
                    _ => None,
                },
                _ if pc == *c => Some(match (&ast.kind, shape) {
                    (PatternKind::Tuple { elements, .. }, _) if elements.len() <= arity => {
                        let mut parts = wilds();
                        for (i, e) in elements.iter().enumerate() {
                            parts[i] = Pat::Ast(e);
                        }
                        parts
                    }
                    (PatternKind::Struct { fields, .. }, Shape::Struct(_) | Shape::Dyn) => {
                        let names: Vec<String> = match (shape, c) {
                            (Shape::Struct(fs), _) => fs.iter().map(|(n, _)| n.clone()).collect(),
                            (_, Ctor::Class(n)) => {
                                self.class_fields(n).into_iter().map(|(n, _)| n).collect()
                            }
                            _ => Vec::new(),
                        };
                        let mut parts = wilds();
                        for f in fields {
                            if let (Some(i), Some(sub)) =
                                (names.iter().position(|n| *n == f.name), f.pattern.as_ref())
                            {
                                parts[i] = Pat::Ast(sub);
                            }
                        }
                        parts
                    }
                    _ => wilds(),
                }),
                _ => None,
            },
            Head::ListVar {
                prefix: p_len,
                suffix: s_len,
            } => {
                let PatternKind::List { prefix, suffix, .. } = &ast.kind else {
                    return None;
                };
                let (len, split) = match c {
                    Ctor::Len(n) => (*n, *n - s_len.min(*n)),
                    Ctor::AtLeast { len, prefix } => (*len, *prefix),
                    _ => return None,
                };
                if p_len > split || s_len > len - split {
                    return None;
                }
                let mut parts = wilds();
                for (i, sub) in prefix.iter().enumerate() {
                    parts[i] = Pat::Ast(sub);
                }
                for (i, sub) in suffix.iter().enumerate() {
                    parts[len - s_len + i] = Pat::Ast(sub);
                }
                Some(parts)
            }
        }
    }

    fn spec_rows<'a>(
        &self,
        rows: &[Row<'a>],
        shape: &Shape,
        c: &Ctor,
        arity: usize,
    ) -> Vec<Row<'a>> {
        rows.iter()
            .filter_map(|r| {
                let mut parts = self.specialize(&r[0], shape, c, arity)?;
                parts.extend_from_slice(&r[1..]);
                Some(parts)
            })
            .collect()
    }

    fn default_rows<'a>(&self, rows: &[Row<'a>], shape: &Shape) -> Vec<Row<'a>> {
        rows.iter()
            .filter(|r| matches!(self.head(&r[0], shape), Head::Wild))
            .map(|r| r[1..].to_vec())
            .collect()
    }

    /// The list constructors that split a column holding list patterns, or
    /// `None` when no row is a list pattern.
    fn list_ctors(&self, heads: &[Head<'_>]) -> Option<Vec<Ctor>> {
        let mut any = false;
        let mut max_exact = 0usize;
        let mut max_prefix = 0usize;
        let mut max_suffix = 0usize;
        for h in heads {
            match h {
                Head::Ctor(Ctor::Len(n)) => {
                    any = true;
                    max_exact = max_exact.max(*n);
                }
                Head::ListVar { prefix, suffix } => {
                    any = true;
                    max_prefix = max_prefix.max(*prefix);
                    max_suffix = max_suffix.max(*suffix);
                }
                _ => {}
            }
        }
        if !any {
            return None;
        }
        let len = (max_exact + 1).max(max_prefix + max_suffix);
        let mut out: Vec<Ctor> = (0..len).map(Ctor::Len).collect();
        out.push(Ctor::AtLeast {
            len,
            prefix: len - max_suffix,
        });
        Some(out)
    }

    /// Every constructor of the column when the rows name all of them (so
    /// the column must be split), or `None` when some constructor is
    /// missing and the default matrix decides.
    fn complete(&self, shape: &Shape, heads: &[Head<'_>]) -> Option<Vec<Ctor>> {
        match shape {
            Shape::Variants(vs) => {
                let all: Vec<Ctor> = (0..vs.len()).map(Ctor::Variant).collect();
                let named = |c: &Ctor| heads.iter().any(|h| matches!(h, Head::Ctor(x) if x == c));
                if !all.is_empty() && all.iter().all(named) {
                    Some(all)
                } else {
                    None
                }
            }
            Shape::Struct(_) => heads
                .iter()
                .any(|h| matches!(h, Head::Ctor(Ctor::Struct)))
                .then(|| vec![Ctor::Struct]),
            Shape::List(_) => self.list_ctors(heads),
            Shape::Open | Shape::Dyn => None,
        }
    }

    /// Whether some value matches `q` but no row of `rows`.
    fn useful(&self, rows: &[Row<'_>], q: &[Pat<'_>], tys: &[Ty]) -> bool {
        if q.is_empty() {
            return rows.is_empty();
        }
        let rows = self.expand(rows);
        let shape = self.shape(&tys[0]);
        let rest_tys = &tys[1..];
        let recurse = |c: &Ctor| {
            let sub = self.arity_tys(&shape, c);
            let Some(mut q2) = self.specialize(&q[0], &shape, c, sub.len()) else {
                return false;
            };
            q2.extend_from_slice(&q[1..]);
            let mut tys2 = sub.clone();
            tys2.extend_from_slice(rest_tys);
            self.useful(&self.spec_rows(&rows, &shape, c, sub.len()), &q2, &tys2)
        };
        match self.head(&q[0], &shape) {
            Head::Or(alts) => alts.iter().any(|a| {
                let mut q2 = vec![Pat::Ast(a)];
                q2.extend_from_slice(&q[1..]);
                self.useful(&rows, &q2, tys)
            }),
            Head::Ctor(c) => recurse(&c),
            h @ Head::ListVar { .. } => {
                let mut heads: Vec<Head> = rows.iter().map(|r| self.head(&r[0], &shape)).collect();
                heads.push(h);
                let ctors = self.list_ctors(&heads).unwrap_or_default();
                ctors.iter().any(recurse)
            }
            Head::Opaque => self.useful(&self.default_rows(&rows, &shape), &q[1..], rest_tys),
            Head::Wild => {
                let heads: Vec<Head> = rows.iter().map(|r| self.head(&r[0], &shape)).collect();
                match self.complete(&shape, &heads) {
                    Some(ctors) => ctors.iter().any(recurse),
                    None => self.useful(&self.default_rows(&rows, &shape), &q[1..], rest_tys),
                }
            }
        }
    }

    /// Collect up to `limit` example values (one string per column) that no
    /// row matches.
    fn witnesses(&self, rows: &[Row<'_>], tys: &[Ty], out: &mut Vec<Vec<String>>, limit: usize) {
        if out.len() >= limit {
            return;
        }
        if tys.is_empty() {
            if rows.is_empty() {
                out.push(Vec::new());
            }
            return;
        }
        let rows = self.expand(rows);
        let shape = self.shape(&tys[0]);
        let heads: Vec<Head> = rows.iter().map(|r| self.head(&r[0], &shape)).collect();
        match self.complete(&shape, &heads) {
            Some(ctors) => {
                for c in &ctors {
                    let sub = self.arity_tys(&shape, c);
                    let mut tys2 = sub.clone();
                    tys2.extend_from_slice(&tys[1..]);
                    let mut found = Vec::new();
                    self.witnesses(
                        &self.spec_rows(&rows, &shape, c, sub.len()),
                        &tys2,
                        &mut found,
                        limit - out.len(),
                    );
                    for mut w in found {
                        let parts = w.split_off(w.len() - sub.len());
                        w.push(render(&shape, c, &parts));
                        out.push(w);
                    }
                    if out.len() >= limit {
                        return;
                    }
                }
            }
            None => {
                let mut found = Vec::new();
                self.witnesses(
                    &self.default_rows(&rows, &shape),
                    &tys[1..],
                    &mut found,
                    limit - out.len(),
                );
                if found.is_empty() {
                    return;
                }
                let named_any = heads.iter().any(|h| matches!(h, Head::Ctor(_)));
                let heads_missing: Vec<String> = match &shape {
                    Shape::Variants(vs) if named_any => (0..vs.len())
                        .map(Ctor::Variant)
                        .filter(|c| !heads.iter().any(|h| matches!(h, Head::Ctor(x) if x == c)))
                        .map(|c| {
                            let n = self.arity_tys(&shape, &c).len();
                            render(&shape, &c, &vec!["_".to_string(); n])
                        })
                        .collect(),
                    _ => vec!["_".to_string()],
                };
                for w in found {
                    for h in &heads_missing {
                        if out.len() >= limit {
                            return;
                        }
                        let mut full = w.clone();
                        full.push(h.clone());
                        out.push(full);
                    }
                }
            }
        }
    }
}

/// The pattern under any `as name` wrappers.
fn peel(mut p: &Pattern) -> &Pattern {
    while let PatternKind::As { pattern, .. } = &p.kind {
        p = pattern;
    }
    p
}

/// Witness rows are built back to front: the last element is the first
/// column. `parts` is in column order.
fn render(shape: &Shape, c: &Ctor, parts: &[String]) -> String {
    let parts: Vec<String> = parts.iter().rev().cloned().collect();
    match (shape, c) {
        (Shape::Variants(vs), Ctor::Variant(i)) => {
            let name = &vs[*i].0;
            if parts.is_empty() {
                name.clone()
            } else {
                format!("{}({})", name, parts.join(", "))
            }
        }
        (Shape::Struct(fs), Ctor::Struct) => {
            let inner: Vec<String> = fs
                .iter()
                .zip(parts.iter())
                .filter(|(_, p)| p.as_str() != "_")
                .map(|((n, _), p)| format!("{n}: {p}"))
                .collect();
            if inner.is_empty() {
                "_".into()
            } else {
                format!("{{ {} }}", inner.join(", "))
            }
        }
        (_, Ctor::Len(_)) => format!("[{}]", parts.join(", ")),
        (_, Ctor::AtLeast { prefix, .. }) => {
            let mut items: Vec<String> = parts[..*prefix].to_vec();
            items.push("*_".into());
            items.extend_from_slice(&parts[*prefix..]);
            format!("[{}]", items.join(", "))
        }
        _ => "_".into(),
    }
}
